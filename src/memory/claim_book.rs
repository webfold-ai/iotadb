//! The claim chains in a journal, rebuilt by replay: one place, shared by the memory server and `iotadb-paper`.
//!
//! A claim is an ordinary record whose metadata carries the `claim.*` keys ([`super::claims::keys`]). The first
//! record of a claim is its id; every later record supersedes the one before it. The status of a claim is never read
//! from a stored key: it is [`status_after`] of the evidence log, recomputed here on every replay.
//!
//! A chain step is one of two things, and nothing else is honoured:
//! - **evidence**: the log grows by exactly one entry (an agent's own conclusion is one such entry and never promotes);
//! - **publication**: the log is unchanged and the record carries a published-claim key or the withdrawal key
//!   ([`super::claims_published`]). This is how approved wording, confidence and a withdrawal reach the store without
//!   moving the status.

use std::collections::BTreeMap;

use super::claims::{
    keys, parse_log, status_after, triple_from_metadata, Evidence, Status, Triple,
};
use super::claims_published::keys as pkeys;
use super::journal::{JournalEvent, RecordDecision};

/// One claim: its chain, its evidence and the metadata of the record that stands for it.
#[derive(Clone, Debug)]
pub struct ClaimState {
    /// Id of the record currently standing for the claim.
    pub current: usize,
    pub triple: Triple,
    pub source_id: Option<String>,
    /// Evidence in order. The status is always `status_after(log)`.
    pub log: Vec<Evidence>,
    /// Record ids, first to last.
    pub chain: Vec<usize>,
    pub retracted: bool,
    /// Metadata of the standing record, `claim.*` keys included.
    pub metadata: Vec<(String, String)>,
    /// The `claim.note` of each record in the chain that has one: receipt paths, citations, commands.
    pub notes: Vec<String>,
}

impl ClaimState {
    #[must_use]
    pub fn status(&self) -> Status {
        status_after(&self.log)
    }

    /// The published-claim and withdrawal keys of the standing record. A record that adds evidence carries
    /// these forward, so a later run cannot silently drop approved wording or a withdrawal.
    #[must_use]
    pub fn publication_metadata(&self) -> Vec<(String, String)> {
        self.metadata
            .iter()
            .filter(|(k, _)| is_publication_key(k))
            .cloned()
            .collect()
    }
}

/// `subject \x01 relation \x01 object`, the key a claim is looked up by.
#[must_use]
pub fn triple_key(t: &Triple) -> String {
    format!("{}\x01{}\x01{}", t.subject, t.relation, t.object)
}

fn get<'a>(md: &'a [(String, String)], key: &str) -> Option<&'a str> {
    md.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn is_publication_key(k: &str) -> bool {
    k == pkeys::WITHDRAWN
        || [
            pkeys::CONFIDENCE,
            pkeys::LIKELIHOOD,
            pkeys::RECHECK_TRIGGERS,
            pkeys::WORDING_TECHNICAL,
            pkeys::WORDING_PUBLIC,
            pkeys::CONDITIONS,
        ]
        .contains(&k)
}

/// The claim chains of a journal. Built only by [`ClaimBook::replay`] or by feeding events in journal order.
#[derive(Clone, Debug, Default)]
pub struct ClaimBook {
    claims: BTreeMap<usize, ClaimState>,
    claim_of: BTreeMap<usize, usize>,
    by_triple: BTreeMap<String, usize>,
}

impl ClaimBook {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Every claim of a journal, by replaying its events in order.
    #[must_use]
    pub fn replay(events: &[JournalEvent]) -> Self {
        let mut book = Self::new();
        for ev in events {
            book.apply_event(ev);
        }
        book
    }

    /// Apply one journal event. Events that are not claim records are ignored.
    pub fn apply_event(&mut self, ev: &JournalEvent) {
        match ev {
            JournalEvent::Record {
                id,
                decision,
                metadata,
                source,
                ..
            } => {
                if !matches!(decision, RecordDecision::Noop { .. }) {
                    self.apply_record(*id, metadata, source);
                }
            }
            JournalEvent::Forget { id } => self.retract(*id),
            JournalEvent::Doc { .. } | JournalEvent::Ledger(_) => {}
        }
    }

    /// Update the chains from one record. A record that breaks the chain rules is ignored.
    pub fn apply_record(
        &mut self,
        id: usize,
        metadata: &[(String, String)],
        source: &Option<String>,
    ) {
        let Some(root) = get(metadata, keys::ROOT).and_then(|r| r.parse::<usize>().ok()) else {
            return;
        };
        let Some(triple) = triple_from_metadata(metadata) else {
            return;
        };
        let log = parse_log(get(metadata, keys::LOG).unwrap_or(""));
        let note = get(metadata, "claim.note").map(str::to_string);
        if root == id {
            if self.claims.contains_key(&root) {
                return;
            }
            // A creation record carries no evidence: whatever it says, the status starts at `suggested`.
            let state = ClaimState {
                current: id,
                triple: triple.clone(),
                source_id: source.clone(),
                log: Vec::new(),
                chain: vec![id],
                retracted: false,
                metadata: metadata.to_vec(),
                notes: note.into_iter().collect(),
            };
            self.claims.insert(root, state);
            self.claim_of.insert(id, root);
            self.by_triple.insert(triple_key(&triple), root);
        } else if let Some(c) = self.claims.get_mut(&root) {
            let prev = get(metadata, keys::PREV).and_then(|p| p.parse::<usize>().ok());
            if prev != Some(c.current) {
                return;
            }
            let evidence_step = log.len() == c.log.len() + 1 && log[..c.log.len()] == c.log[..];
            let publication_step =
                log == c.log && metadata.iter().any(|(k, _)| is_publication_key(k));
            if !(evidence_step || publication_step) {
                return;
            }
            c.current = id;
            c.log = log;
            c.chain.push(id);
            c.metadata = metadata.to_vec();
            c.notes.extend(note);
            self.claim_of.insert(id, root);
        }
    }

    /// A forgotten record retracts its claim when it is the one standing for it.
    pub fn retract(&mut self, id: usize) {
        if let Some(root) = self.claim_of.get(&id).copied() {
            if let Some(c) = self.claims.get_mut(&root) {
                if c.current == id {
                    c.retracted = true;
                }
            }
        }
    }

    /// The claim id for any record id in a claim's chain.
    #[must_use]
    pub fn root_of(&self, record_id: usize) -> Option<usize> {
        self.claim_of.get(&record_id).copied()
    }

    #[must_use]
    pub fn get(&self, root: usize) -> Option<&ClaimState> {
        self.claims.get(&root)
    }

    /// The claim for a triple, when one exists.
    #[must_use]
    pub fn by_triple(&self, t: &Triple) -> Option<(usize, &ClaimState)> {
        let root = *self.by_triple.get(&triple_key(t))?;
        self.claims.get(&root).map(|c| (root, c))
    }

    /// Claims in claim-id order.
    pub fn iter(&self) -> impl Iterator<Item = (usize, &ClaimState)> {
        self.claims.iter().map(|(r, c)| (*r, c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md(
        root: usize,
        prev: Option<usize>,
        log: &[Evidence],
        extra: &[(&str, &str)],
    ) -> Vec<(String, String)> {
        let mut m = vec![
            (keys::ROOT.to_string(), root.to_string()),
            (keys::SUBJECT.to_string(), "A".into()),
            (keys::RELATION.to_string(), "beats".into()),
            (keys::OBJECT.to_string(), "B".into()),
            (keys::VALID_TIME.to_string(), "2026".into()),
            (
                keys::LOG.to_string(),
                log.iter().map(|e| e.encode()).collect::<Vec<_>>().join(";"),
            ),
        ];
        if let Some(p) = prev {
            m.push((keys::PREV.to_string(), p.to_string()));
        }
        m.extend(
            extra
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
        );
        m
    }

    fn rec(id: usize, metadata: Vec<(String, String)>) -> JournalEvent {
        JournalEvent::Record {
            id,
            decision: if id == 0 {
                RecordDecision::Add
            } else {
                RecordDecision::Supersede { supersedes: id - 1 }
            },
            text: "A beats B".into(),
            scope: "claims".into(),
            source: None,
            session: 0,
            metadata,
            access: crate::memory::access::Access::default(),
        }
    }

    const RUN: Evidence = Evidence::Run {
        baseline: true,
        controls: true,
    };

    #[test]
    fn evidence_climbs_and_the_standing_record_is_the_last() {
        let book = ClaimBook::replay(&[
            rec(0, md(0, None, &[], &[])),
            rec(
                1,
                md(
                    0,
                    Some(0),
                    &[Evidence::Source { in_context: true }],
                    &[("claim.note", "p.3")],
                ),
            ),
            rec(
                2,
                md(
                    0,
                    Some(1),
                    &[Evidence::Source { in_context: true }, RUN],
                    &[("claim.note", "run-7")],
                ),
            ),
        ]);
        let c = book.get(0).unwrap();
        assert_eq!((c.current, c.status()), (2, Status::Tested));
        assert_eq!(c.chain, vec![0, 1, 2]);
        assert_eq!(c.notes, vec!["p.3", "run-7"]);
        assert_eq!(book.root_of(1), Some(0));
    }

    #[test]
    fn a_publication_step_keeps_the_status_and_carries_the_wording() {
        let book = ClaimBook::replay(&[
            rec(0, md(0, None, &[], &[])),
            rec(1, md(0, Some(0), &[RUN], &[])),
            rec(2, md(0, Some(1), &[RUN], &[(pkeys::CONFIDENCE, "HIGH")])),
        ]);
        let c = book.get(0).unwrap();
        assert_eq!(c.current, 2);
        assert_eq!(
            c.status(),
            status_after(&[RUN]),
            "publishing never moves the status"
        );
        assert_eq!(get(&c.metadata, pkeys::CONFIDENCE), Some("HIGH"));
    }

    #[test]
    fn a_same_log_record_with_no_publication_key_is_ignored() {
        let book = ClaimBook::replay(&[
            rec(0, md(0, None, &[], &[])),
            rec(1, md(0, Some(0), &[RUN], &[])),
            rec(2, md(0, Some(1), &[RUN], &[("claim.note", "noise")])),
        ]);
        assert_eq!(book.get(0).unwrap().current, 1);
    }

    #[test]
    fn a_step_that_skips_evidence_or_rewrites_it_is_ignored() {
        // two entries at once
        let two = ClaimBook::replay(&[
            rec(0, md(0, None, &[], &[])),
            rec(1, md(0, Some(0), &[RUN, Evidence::Replication], &[])),
        ]);
        assert_eq!(two.get(0).unwrap().current, 0);
        // a prefix that differs from the standing log
        let rewritten = ClaimBook::replay(&[
            rec(0, md(0, None, &[], &[])),
            rec(1, md(0, Some(0), &[RUN], &[])),
            rec(2, md(0, Some(1), &[Evidence::Replication, RUN], &[])),
        ]);
        assert_eq!(rewritten.get(0).unwrap().current, 1);
        // a record that supersedes something other than the standing record
        let wrong_prev = ClaimBook::replay(&[
            rec(0, md(0, None, &[], &[])),
            rec(1, md(0, Some(0), &[RUN], &[])),
            rec(2, md(0, Some(0), &[RUN, Evidence::Replication], &[])),
        ]);
        assert_eq!(wrong_prev.get(0).unwrap().current, 1);
    }

    #[test]
    fn a_creation_record_cannot_claim_a_status_and_a_duplicate_root_is_ignored() {
        let mut m0 = md(0, None, &[RUN], &[(keys::STATUS, "established")]);
        m0.push(("claim.note".into(), "first".into()));
        let book = ClaimBook::replay(&[
            rec(0, m0),
            rec(5, md(0, None, &[], &[("claim.note", "dup")])),
        ]);
        let c = book.get(0).unwrap();
        assert_eq!(c.status(), Status::Suggested);
        assert_eq!(c.notes, vec!["first"]);
    }

    #[test]
    fn forgetting_the_standing_record_retracts_and_forgetting_an_old_one_does_not() {
        let mut events = vec![
            rec(0, md(0, None, &[], &[])),
            rec(1, md(0, Some(0), &[RUN], &[])),
        ];
        events.push(JournalEvent::Forget { id: 0 });
        assert!(!ClaimBook::replay(&events).get(0).unwrap().retracted);
        events.push(JournalEvent::Forget { id: 1 });
        assert!(ClaimBook::replay(&events).get(0).unwrap().retracted);
    }

    #[test]
    fn a_noop_record_changes_nothing_and_lookup_by_triple_works() {
        let mut events = vec![rec(0, md(0, None, &[], &[]))];
        events.push(JournalEvent::Record {
            id: 1,
            decision: RecordDecision::Noop { duplicate_of: 0 },
            text: "A beats B".into(),
            scope: "claims".into(),
            source: None,
            session: 0,
            metadata: md(0, Some(0), &[RUN], &[]),
            access: crate::memory::access::Access::default(),
        });
        let book = ClaimBook::replay(&events);
        assert_eq!(book.get(0).unwrap().current, 0);
        let t = Triple {
            subject: "A".into(),
            relation: "beats".into(),
            object: "B".into(),
            time: 0,
        };
        assert_eq!(book.by_triple(&t).map(|(r, _)| r), Some(0));
        assert_eq!(book.iter().count(), 1);
    }
}
