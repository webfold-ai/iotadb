//! Cross-source conflict resolution with citations, at the retrieval assembler.
//!
//! Design: `docs/design/conflict-resolution.md` (Orca item 362, slice 1). This module is the
//! first code slice: the citation-bearing wrapper over the ontology's existing detector
//! ([`crate::ontology::detect_conflicts`]) plus the tie-aware resolver and the answer assembly.
//!
//! The layering rule the design pins: detection stays in `src/ontology/conflicts.rs` (the
//! lowest layer that already holds a conflict record and its tested detector); the *cited*
//! record lives here because this is the lowest layer holding both sides' record ids, citations,
//! metadata, temporal coordinates and the query at once. No second detector is written.
//!
//! Nothing is persisted. The conflict set is recomputed from the live hit list on every query,
//! so removing a side (retract / supersede / a replayed log without it) removes the record.

use crate::lex_bm25::lex_bm25_tokenize;
use crate::memory::citation::{cite_range, quote_digest, Citation, SourceInfo};
use crate::memory::qa::{self, answer_span, AnswerSpan};
use crate::memory::{Hit, MemoryRecord, MemoryStore};
use crate::ontology::{detect_conflicts, Entity, Property, PropertyValue};

/// Metadata key carrying the claim subject both sides assert (e.g. `beacon.charge_time`).
pub const CLAIM_SUBJECT_KEY: &str = "claim.subject";
/// Metadata key carrying the claim value a side asserts (e.g. `2 hours`).
pub const CLAIM_VALUE_KEY: &str = "claim.value";

/// The property name the adapter gives the ontology entity. One side asserts one value, so one
/// property is enough; the claim key itself is the entity id.
const CLAIM_PROPERTY: &str = "claim.value";

/// A named ordering rule. The rule set is policy data ([`ConflictPolicy`]), not a hard-coded
/// chain: which rule should win is an owner policy question this slice does not freeze.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolutionRule {
    /// Order by `(session, turn)` from the record. The only rule whose inputs every record
    /// already carries, so it is the only one shipped in this slice.
    Recency,
    /// Order by a per-source authority rank. Needs the source-authority model of the second
    /// slice; absent here, so a policy naming it skips it.
    Authority,
    /// Order by query-relative span distance. Both sides are retrieved for the same query, so
    /// it cannot discriminate between them; kept for the multi-hop case.
    Proximity,
}

impl ResolutionRule {
    /// The ordering key this rule reads from a side, or `None` when the rule's input does not
    /// exist yet (an absent rule is skipped, never guessed).
    fn key(self, side: &CitedSide) -> Option<(usize, usize)> {
        match self {
            Self::Recency => Some(side.recency),
            Self::Authority | Self::Proximity => None,
        }
    }

    /// Stable wire name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Recency => "recency",
            Self::Authority => "authority",
            Self::Proximity => "proximity",
        }
    }
}

/// What the resolver decided about one conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// A rule strictly ordered the pair; `sides[0]` is the winner.
    Resolved(ResolutionRule),
    /// No rule ordered the pair. Every side is reported; none is chosen.
    Unresolved,
}

/// One cited side of a conflict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CitedSide {
    /// `MemoryRecord::id` - the removal key.
    pub record_id: usize,
    /// `record.source_id`, or `rec:<id>` when the record carries none.
    pub source_id: String,
    /// The claim value this side asserts.
    pub value: String,
    /// A verifiable byte-range citation into the record's own text.
    pub citation: Citation,
    /// `(record.session, record.turn)` - the recency rule's input, never `id` (an id tie-break
    /// would make a genuine tie impossible to express).
    pub recency: (usize, usize),
}

/// A conflict between cited retrieval sides, carrying the ontology's own record.
#[derive(Clone, Debug, PartialEq)]
pub struct CitedConflict {
    /// Content-addressed over the sides' quote digests (order-independent), so the same
    /// disagreement keeps the same id across queries.
    pub id: String,
    /// The claim subject both sides assert.
    pub subject: String,
    /// The ontology's conflict record - reused, not redefined.
    pub detected: crate::ontology::Conflict,
    /// Winner first when resolved; record-id order when unresolved.
    pub sides: Vec<CitedSide>,
    /// What the resolver decided.
    pub verdict: Verdict,
}

impl CitedConflict {
    /// The winning side, when a rule resolved the conflict.
    #[must_use]
    pub fn winner(&self) -> Option<&CitedSide> {
        match self.verdict {
            Verdict::Resolved(_) => self.sides.first(),
            Verdict::Unresolved => None,
        }
    }

    /// The losing side, when a rule resolved the conflict.
    #[must_use]
    pub fn loser(&self) -> Option<&CitedSide> {
        match self.verdict {
            Verdict::Resolved(_) => self.sides.get(1),
            Verdict::Unresolved => None,
        }
    }

    /// The rule that decided, if any.
    #[must_use]
    pub fn rule(&self) -> Option<ResolutionRule> {
        match self.verdict {
            Verdict::Resolved(rule) => Some(rule),
            Verdict::Unresolved => None,
        }
    }

    /// Every side's citation, in side order - both sides, always.
    #[must_use]
    pub fn citations(&self) -> Vec<&Citation> {
        self.sides.iter().map(|side| &side.citation).collect()
    }
}

/// The ordered rule set. `Authority` and `Proximity` are recognised names with no input in this
/// slice; they are skipped, not ignored silently.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictPolicy {
    /// Rules in priority order; the first that strictly orders decides.
    pub rules: Vec<ResolutionRule>,
}

impl Default for ConflictPolicy {
    /// The design's order with this slice's inputs: `[Recency]` only.
    fn default() -> Self {
        Self {
            rules: vec![ResolutionRule::Recency],
        }
    }
}

impl ConflictPolicy {
    /// A policy with the given rule order.
    #[must_use]
    pub fn new(rules: Vec<ResolutionRule>) -> Self {
        Self { rules }
    }
}

/// The one answer a query gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// A sentence from the winning record, with its coordinates.
    Span(AnswerSpan),
    /// No rule ordered a disagreement: an explicit statement naming both sources. It is never
    /// one side's sentence - that is exactly the silent pick this variant exists to prevent.
    Unresolved(String),
    /// Nothing retrieved an answering sentence.
    None,
}

impl Answer {
    /// The answer as text, whichever variant carries it.
    #[must_use]
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Span(span) => Some(&span.answer),
            Self::Unresolved(statement) => Some(statement),
            Self::None => None,
        }
    }
}

/// What the answer path returns: one answer, both sides' citations, and the conflict records.
#[derive(Clone, Debug, PartialEq)]
pub struct AnswerReport {
    /// The one answer.
    pub answer: Answer,
    /// Every cited side's citation (winner first when resolved), or the answer's own when there
    /// is no conflict. Never one citation of a pair.
    pub citations: Vec<Citation>,
    /// One record per diverging claim subject.
    pub conflicts: Vec<CitedConflict>,
}

impl AnswerReport {
    /// The answer as text, whichever variant carries it.
    #[must_use]
    pub fn answer_text(&self) -> Option<&str> {
        self.answer.text()
    }
}

/// Resolve `sides` under `policy`, reordering them winner-first when a rule decides.
///
/// The tie rule is computed explicitly - take the maximum, then check whether any other side
/// shares it - rather than through `Iterator::max_by_key`, which silently keeps the *last*
/// maximal element on a tie (`crate::ontology::resolve_by_max` documents that behaviour and is
/// right to for CRDT convergence; it is wrong for an answer that must never pick silently).
/// A rule that ties is not a decision: the next rule is tried, and if none strictly orders the
/// pair the verdict is [`Verdict::Unresolved`] and the sides keep their input order.
#[must_use]
pub fn resolve_sides(sides: &mut [CitedSide], policy: &ConflictPolicy) -> Verdict {
    for rule in &policy.rules {
        let keys: Option<Vec<(usize, usize)>> = sides.iter().map(|side| rule.key(side)).collect();
        let Some(keys) = keys else { continue };
        let Some(max) = keys.iter().copied().max() else {
            continue;
        };
        let winners: Vec<usize> = keys
            .iter()
            .enumerate()
            .filter(|(_, key)| **key == max)
            .map(|(index, _)| index)
            .collect();
        if winners.len() == 1 {
            let winner = winners[0];
            if winner != 0 {
                sides.swap(0, winner);
            }
            return Verdict::Resolved(*rule);
        }
        // Two or more sides share the maximum: this rule does not order them.
    }
    Verdict::Unresolved
}

/// The byte range of the sentence a side's citation quotes: the sentence carrying the claim
/// value, preferring the one that shares the most query tokens; else the best query sentence;
/// else the whole trimmed text.
fn quote_range(text: &str, query: &str, value: &str) -> (usize, usize) {
    let sentences = qa::sentences_with_offsets(text);
    if sentences.is_empty() {
        let trimmed = text.trim();
        let start = text.len() - text.trim_start().len();
        return (start, start + trimmed.len());
    }
    let query_tokens = lex_bm25_tokenize(query);
    let rank = |sentence: &str| -> (usize, usize) {
        let tokens = lex_bm25_tokenize(sentence);
        let overlap = query_tokens
            .iter()
            .filter(|token| tokens.contains(token))
            .count();
        (overlap, usize::MAX - tokens.len())
    };
    let carrying: Vec<&(usize, &str)> = sentences
        .iter()
        .filter(|(_, sentence)| sentence.contains(value))
        .collect();
    let pool: Vec<&(usize, &str)> = if carrying.is_empty() {
        sentences.iter().collect()
    } else {
        carrying
    };
    let (offset, sentence) = pool
        .into_iter()
        .max_by(|a, b| rank(a.1).cmp(&rank(b.1)).then_with(|| b.0.cmp(&a.0)))
        .map(|(offset, sentence)| (*offset, *sentence))
        .unwrap_or((0, text));
    (offset, offset + sentence.len())
}

/// One cited side from a live hit and its record. `None` when the hit carries no claim value.
fn side_from_hit(hit: &Hit, record: &MemoryRecord, query: &str) -> Option<CitedSide> {
    let value = hit.metadata_get(CLAIM_VALUE_KEY)?.to_string();
    let source_id = record
        .source_id
        .clone()
        .unwrap_or_else(|| format!("rec:{}", record.id));
    let (start, end) = quote_range(&record.text, query, &value);
    let citation = cite_range(
        &record.text,
        &SourceInfo::new(source_id.clone()),
        (start, end),
        Vec::new(),
    )
    .ok()?;
    Some(CitedSide {
        record_id: record.id,
        source_id,
        value,
        citation,
        recency: (record.session, record.turn),
    })
}

/// The adapter the design names: one ontology `Entity` per side, episode id `rec:<record_id>`.
/// Kept separate so the detector is exercised with the same input the assembly uses.
fn claim_assertions<'a>(
    store: &MemoryStore,
    hits: impl IntoIterator<Item = &'a Hit>,
) -> Vec<(String, Entity)> {
    hits.into_iter()
        .filter_map(|hit| {
            let record = store.record(hit.id)?;
            let value = hit.metadata_get(CLAIM_VALUE_KEY)?;
            let subject = hit.metadata_get(CLAIM_SUBJECT_KEY)?;
            Some((
                format!("rec:{}", hit.id),
                Entity {
                    entity_id: subject.to_string(),
                    schema_id: "memory.claim".into(),
                    source_id: record.source_id.clone().unwrap_or_default(),
                    properties: vec![Property::new(
                        CLAIM_PROPERTY,
                        PropertyValue::String(value.to_string()),
                    )],
                    confidence: 1.0,
                    extracted_at: String::new(),
                },
            ))
        })
        .collect()
}

/// Group the live hits by claim subject and assemble one [`CitedConflict`] per diverging
/// subject, reusing the ontology detector for the disagreement decision.
#[must_use]
pub fn assemble_conflicts(
    store: &MemoryStore,
    hits: &[Hit],
    query: &str,
    policy: &ConflictPolicy,
) -> Vec<CitedConflict> {
    // Group by subject by hand: a few hits, and the crate's rule is no raw HashMap entry.
    let mut groups: Vec<(String, Vec<&Hit>)> = Vec::new();
    for hit in hits {
        let Some(subject) = hit.metadata_get(CLAIM_SUBJECT_KEY) else {
            continue;
        };
        if hit.metadata_get(CLAIM_VALUE_KEY).is_none() {
            continue;
        }
        match groups.iter_mut().find(|(name, _)| name == subject) {
            Some((_, group)) => group.push(hit),
            None => groups.push((subject.to_string(), vec![hit])),
        }
    }

    let mut conflicts = Vec::new();
    for (subject, group) in groups {
        if group.len() < 2 {
            continue;
        }
        let assertions: Vec<(String, Entity)> = claim_assertions(store, group.iter().copied());
        let sides: Vec<CitedSide> = group
            .iter()
            .filter_map(|hit| {
                let record = store.record(hit.id)?;
                side_from_hit(hit, record, query)
            })
            .collect();
        for detected in detect_conflicts(&assertions) {
            let competing: Vec<usize> = detected
                .competing
                .iter()
                .filter_map(|(episode, _)| episode.strip_prefix("rec:")?.parse().ok())
                .collect();
            let mut cited: Vec<CitedSide> = sides
                .iter()
                .filter(|side| competing.contains(&side.record_id))
                .cloned()
                .collect();
            if cited.len() < 2 {
                continue;
            }
            let verdict = resolve_sides(&mut cited, policy);
            if verdict == Verdict::Unresolved {
                cited.sort_by_key(|side| side.record_id);
            }
            let mut digests: Vec<&str> = cited
                .iter()
                .map(|side| side.citation.quote_sha.as_str())
                .collect();
            digests.sort_unstable();
            conflicts.push(CitedConflict {
                id: format!("c:{}", quote_digest(&digests.join("|"))),
                subject: subject.clone(),
                detected,
                sides: cited,
                verdict,
            });
        }
    }
    conflicts
}

/// The explicit statement an unresolved conflict answers with: both sources, both values, and
/// that no rule orders them. Never one side's sentence.
fn unresolved_statement(conflict: &CitedConflict) -> String {
    let named: Vec<String> = conflict
        .sides
        .iter()
        .map(|side| format!("{} ({})", side.source_id, side.value))
        .collect();
    format!(
        "The sources disagree on {}: {} - and no rule orders them, so neither is chosen.",
        conflict.subject,
        named.join(" vs ")
    )
}

/// The whole answer path over an already-ranked hit list: conflicts first, then the one answer.
#[must_use]
pub fn assemble_answer(
    store: &MemoryStore,
    hits: &[Hit],
    query: &str,
    policy: &ConflictPolicy,
) -> AnswerReport {
    let conflicts = assemble_conflicts(store, hits, query, policy);
    let citations: Vec<Citation> = if conflicts.is_empty() {
        answer_span(query, hits, store)
            .and_then(|span| span_citation(store, &span))
            .into_iter()
            .collect()
    } else {
        conflicts
            .iter()
            .flat_map(|conflict| conflict.citations().into_iter().cloned())
            .collect()
    };

    let unresolved: Vec<String> = conflicts
        .iter()
        .filter(|conflict| conflict.verdict == Verdict::Unresolved)
        .map(unresolved_statement)
        .collect();
    if !unresolved.is_empty() {
        return AnswerReport {
            answer: Answer::Unresolved(unresolved.join(" ")),
            citations,
            conflicts,
        };
    }

    let winner_ids: Vec<usize> = conflicts
        .iter()
        .filter_map(|conflict| conflict.winner().map(|side| side.record_id))
        .collect();
    let span = if winner_ids.is_empty() {
        answer_span(query, hits, store)
    } else {
        let winner_hits: Vec<Hit> = hits
            .iter()
            .filter(|hit| winner_ids.contains(&hit.id))
            .cloned()
            .collect();
        answer_span(query, &winner_hits, store).or_else(|| answer_span(query, hits, store))
    };
    AnswerReport {
        answer: span.map_or(Answer::None, Answer::Span),
        citations,
        conflicts,
    }
}

/// The citation of an answer span, when the span names the record it came from.
fn span_citation(store: &MemoryStore, span: &AnswerSpan) -> Option<Citation> {
    let record = store.record(span.record_id?)?;
    let source_id = record
        .source_id
        .clone()
        .unwrap_or_else(|| format!("rec:{}", record.id));
    cite_range(
        &record.text,
        &SourceInfo::new(source_id),
        span.byte_range,
        Vec::new(),
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{FusionModel, MemoryRecord};

    fn record(id: usize, source: &str, text: &str, value: &str) -> MemoryRecord {
        MemoryRecord::from_text(id, id + 1, 1, Some(source.into()), false, text)
            .with_metadata(CLAIM_SUBJECT_KEY, "beacon.charge_time")
            .with_metadata(CLAIM_VALUE_KEY, value)
    }

    fn side(record_id: usize, text: &str, recency: (usize, usize)) -> CitedSide {
        let citation = cite_range(
            text,
            &SourceInfo::new(format!("doc:{record_id}")),
            (0, text.len()),
            Vec::new(),
        )
        .expect("citation over the record text");
        CitedSide {
            record_id,
            source_id: format!("doc:{record_id}"),
            value: text.to_string(),
            citation,
            recency,
        }
    }

    /// T5: two documents asserting the same value agree - the detector and the assembly both
    /// say so. Mutation it pins: dropping `diverges` in the ontology detector reports agreement
    /// as a conflict.
    #[test]
    fn agreement_across_documents_is_not_a_conflict() {
        let store = MemoryStore::from_records(vec![
            record(0, "a.md", "The beacon charges in two hours.", "2 hours"),
            record(
                1,
                "b.md",
                "The beacon also charges in two hours.",
                "2 hours",
            ),
        ]);
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            "beacon charge",
            0,
            10,
            &FusionModel::default(),
        );
        assert!(
            claim_assertions(&store, hits.iter()).len() >= 2,
            "both sides reach the adapter"
        );
        assert!(
            detect_conflicts(&claim_assertions(&store, hits.iter())).is_empty(),
            "same value on both sides is agreement, not a conflict"
        );
        assert!(
            assemble_conflicts(&store, &hits, "beacon charge", &ConflictPolicy::default())
                .is_empty()
        );
    }

    /// T7: equal order keys are reported unresolved, never silently picked. Mutation it pins:
    /// replacing the max-then-check with `max_by_key` returns the last maximal element.
    #[test]
    fn resolve_reports_unresolved_on_equal_order_keys() {
        let mut tied = vec![
            side(0, "thirty seconds", (3, 2)),
            side(1, "sixty seconds", (3, 2)),
        ];
        assert_eq!(
            resolve_sides(&mut tied, &ConflictPolicy::default()),
            Verdict::Unresolved,
            "a shared maximum is not an order"
        );

        let mut ordered = vec![side(1, "two hours", (1, 4)), side(2, "90 minutes", (2, 1))];
        assert_eq!(
            resolve_sides(&mut ordered, &ConflictPolicy::default()),
            Verdict::Resolved(ResolutionRule::Recency)
        );
        assert_eq!(ordered[0].record_id, 2, "winner first");
    }
}
