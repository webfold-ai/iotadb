//! Multi-resolution, lossless-first, window-budgeted context packer.
//!
//! Webfold episodic context compaction. Packs ranked retrieval hits and their
//! conversational neighbors into an anchor-annotated, citation-preserving prompt
//! context respecting model token budgets.
//!
//! Compression law:
//! 1. Seed from ranked retrieval hits + optional 1-hop ontology neighbors.
//! 2. Expand ±neighbor_radius within the same session.
//! 3. Deduplicate and order chronologically by `(session_id, turn_idx)`.
//! 4. Format each emitted unit with a replayable anchor: `[S{session} | {date} | {turn}] {text}`.
//! 5. Lossless-first: when within budget, emit 100% verbatim text. When exceeding budget,
//!    preserve top-ranked seed hits and progressively collapse peripheral turns using
//!    multi-resolution pyramid views (32 -> 16 -> 8 -> 4 -> 2 terms), emitting expansion handles.
//! 6. Zero mid-string truncation. Exact byte-range provenance for every rendered turn.

use crate::memory::citation::quote_digest;
use crate::memory::pyramid::Pyramid;
use crate::memory::{Hit, MemoryRecord, MemoryStore};
use crate::ontology::Relationships;
use std::collections::{HashMap, HashSet};

/// Integer window budget for compaction thresholds.
///
/// Follows the telos-window law:
/// `floor(min(context_tokens * ratio_permille / 1000, context_tokens - reserved_output_tokens - headroom_tokens))`
/// computed with saturating arithmetic and `u128` intermediate multiplication.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowBudget {
    /// Total context window capacity in tokens.
    pub context_tokens: u64,
    /// Permille ratio of context window allowed for prompt/input (e.g. 800 for 80%).
    pub ratio_permille: u32,
    /// Tokens reserved for model generation output.
    pub reserved_output_tokens: u64,
    /// Headroom safety buffer tokens.
    pub headroom_tokens: u64,
}

impl Default for WindowBudget {
    fn default() -> Self {
        Self {
            context_tokens: 8192,
            ratio_permille: 800,
            reserved_output_tokens: 1024,
            headroom_tokens: 512,
        }
    }
}

impl WindowBudget {
    /// Create a new window budget specification.
    #[must_use]
    pub const fn new(
        context_tokens: u64,
        ratio_permille: u32,
        reserved_output_tokens: u64,
        headroom_tokens: u64,
    ) -> Self {
        Self {
            context_tokens,
            ratio_permille,
            reserved_output_tokens,
            headroom_tokens,
        }
    }

    /// Compute the integer compaction threshold in tokens.
    #[must_use]
    pub fn compaction_threshold(
        context_tokens: u64,
        ratio_permille: u32,
        reserved_output_tokens: u64,
        headroom_tokens: u64,
    ) -> u64 {
        let ratio_part =
            (((context_tokens as u128).saturating_mul(ratio_permille as u128)) / 1000) as u64;
        let headroom_part = context_tokens
            .saturating_sub(reserved_output_tokens)
            .saturating_sub(headroom_tokens);
        ratio_part.min(headroom_part)
    }

    /// The compaction threshold for this budget instance.
    #[must_use]
    pub fn threshold(&self) -> u64 {
        Self::compaction_threshold(
            self.context_tokens,
            self.ratio_permille,
            self.reserved_output_tokens,
            self.headroom_tokens,
        )
    }
}

/// Configuration for context packing and budget resolution.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextPackConfig {
    /// Distance in turns to expand adjacent to each seed hit within the same session.
    pub neighbor_radius: usize,
    /// Whether to include 1-hop associative neighbors from the ontology relation graph.
    pub include_ontology_hops: bool,
    /// Maximum extra turns admitted from ontology associative hops.
    pub max_ontology_extras: usize,
    /// Window token budget configuration.
    pub budget: WindowBudget,
    /// Character-to-token heuristic ratio (default 4 chars per token).
    pub chars_per_token: usize,
    /// Whether to annotate turns with resolved calendar dates.
    pub annotate_resolved_dates: bool,
}

impl Default for ContextPackConfig {
    fn default() -> Self {
        Self {
            neighbor_radius: 2,
            include_ontology_hops: true,
            max_ontology_extras: 32,
            budget: WindowBudget::default(),
            chars_per_token: 4,
            annotate_resolved_dates: false,
        }
    }
}

impl ContextPackConfig {
    /// Estimate token count for a text slice given character count.
    #[must_use]
    pub fn estimate_tokens(&self, char_count: usize) -> u64 {
        if char_count == 0 {
            0
        } else {
            (char_count as u64).div_ceil(self.chars_per_token.max(1) as u64)
        }
    }
}

/// One episodic conversation turn available for packing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpisodeTurn {
    /// Conversation / session coordinate.
    pub session_id: usize,
    /// Chronological index of the turn within the session.
    pub turn_idx: usize,
    /// External turn identifier (e.g. `D3:14` or `T4`).
    pub turn_id: String,
    /// Optional session date string (e.g. `2026-10-01`).
    pub session_date: Option<String>,
    /// Turn text content.
    pub text: String,
    /// Optional resolved date string for this turn.
    pub resolved_date: Option<String>,
    /// Entities or capitalized terms associated with this turn.
    pub entities: Vec<String>,
}

impl EpisodeTurn {
    /// Create a new turn directly.
    #[must_use]
    pub fn new(
        session_id: usize,
        turn_idx: usize,
        turn_id: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            session_id,
            turn_idx,
            turn_id: turn_id.into(),
            session_date: None,
            text: text.into(),
            resolved_date: None,
            entities: Vec::new(),
        }
    }

    /// Lift an existing [`MemoryRecord`] into an [`EpisodeTurn`].
    #[must_use]
    pub fn from_record(record: &MemoryRecord) -> Self {
        let turn_id = record
            .source_id
            .clone()
            .unwrap_or_else(|| format!("T{}", record.turn));
        let session_date = record
            .metadata
            .iter()
            .find(|(k, _)| k == "date" || k == "session_date")
            .map(|(_, v)| v.clone());
        let resolved_date = record
            .metadata
            .iter()
            .find(|(k, _)| k == "resolved_date")
            .map(|(_, v)| v.clone());
        Self {
            session_id: record.session,
            turn_idx: record.turn,
            turn_id,
            session_date,
            text: record.text.clone(),
            resolved_date,
            entities: record.entities.clone(),
        }
    }
}

/// Provenance byte-range for a rendered turn inside the packed context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedSpan {
    /// External turn identifier.
    pub turn_id: String,
    /// Session identifier.
    pub session_id: usize,
    /// Byte start offset inside `PackedContext::text`.
    pub byte_start: usize,
    /// Byte end offset inside `PackedContext::text`.
    pub byte_end: usize,
    /// Zoom level if compressed via pyramid view (e.g. `Some(16)`), or `None` if verbatim.
    pub zoom_level: Option<usize>,
    /// Whether this turn was an anchor seed from ranking retrieval.
    pub is_seed: bool,
}

impl RenderedSpan {
    /// Whether this turn was rendered with 100% full verbatim text.
    #[must_use]
    pub fn is_verbatim(&self) -> bool {
        self.zoom_level.is_none()
    }
}

/// On-demand expansion handle for a turn collapsed to a lower-resolution view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpansionHandle {
    /// External turn identifier.
    pub turn_id: String,
    /// Session identifier.
    pub session_id: usize,
    /// Active extractive zoom level (e.g. 32, 16, 8, 4, 2).
    pub zoom_level: usize,
    /// Byte range `(start, end)` of the rendered turn inside `PackedContext::text`.
    pub rendered_byte_range: (usize, usize),
    /// Length in bytes of the original uncompressed text.
    pub source_byte_len: usize,
    /// Cryptographic digest (BLAKE2b-128 hex) of the full uncompressed text.
    pub full_text_digest: String,
}

/// Output of the multi-resolution context packer.
#[derive(Clone, Debug, PartialEq)]
pub struct PackedContext {
    /// Formatted replayable context string with anchors.
    pub text: String,
    /// Byte range provenance for every turn rendered.
    pub spans: Vec<RenderedSpan>,
    /// Expansion handles for turns that were compressed under budget pressure.
    pub expansion_handles: Vec<ExpansionHandle>,
    /// Estimated token count of `text`.
    pub estimated_tokens: u64,
    /// Turn IDs of the seed hits that originated this context.
    pub seed_turn_ids: Vec<String>,
    /// Total count of turns included in this pack.
    pub total_turns: usize,
}

impl PackedContext {
    /// Estimated token count.
    #[must_use]
    pub fn estimated_tokens(&self) -> u64 {
        self.estimated_tokens
    }
}

/// Internal representation of a candidate turn during packing.
#[derive(Clone, Debug)]
struct CandidateTurn {
    turn: EpisodeTurn,
    is_seed: bool,
    seed_priority: usize,
    neighbor_distance: usize,
}

/// Multi-resolution pyramid zoom levels, stepping downwards.
const PYRAMID_STEPS: [usize; 5] = [32, 16, 8, 4, 2];

/// Pack episodic conversation context from retrieval hits and candidate turns.
#[must_use]
pub fn pack_context(
    hits: &[Hit],
    turns: &[EpisodeTurn],
    ontology: Option<&Relationships>,
    config: &ContextPackConfig,
) -> PackedContext {
    if turns.is_empty() {
        return PackedContext {
            text: String::new(),
            spans: Vec::new(),
            expansion_handles: Vec::new(),
            estimated_tokens: 0,
            seed_turn_ids: Vec::new(),
            total_turns: 0,
        };
    }

    // Index turns by (session_id, turn_idx) and by turn_id for O(1) lookup.
    let mut by_coord: HashMap<(usize, usize), usize> = HashMap::with_capacity(turns.len());
    let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(turns.len());
    for (i, t) in turns.iter().enumerate() {
        by_coord.insert((t.session_id, t.turn_idx), i);
        by_id.insert(&t.turn_id, i);
    }

    // 1. Seed from ranked retrieval hits.
    let mut seed_indices = Vec::new();
    let mut seed_turn_ids = Vec::new();
    let mut seed_entities = HashSet::new();

    for (rank, hit) in hits.iter().enumerate() {
        let found_idx = if let Some(ref sid) = hit.source_id {
            by_id.get(sid.as_str()).copied()
        } else {
            None
        }
        .or({
            if hit.id < turns.len() {
                Some(hit.id)
            } else {
                None
            }
        });

        if let Some(idx) = found_idx {
            if !seed_indices.iter().any(|(i, _)| *i == idx) {
                seed_indices.push((idx, rank));
                seed_turn_ids.push(turns[idx].turn_id.clone());
                for ent in &turns[idx].entities {
                    seed_entities.insert(ent.clone());
                }
            }
        }
    }

    // Optional 1-hop ontology associative neighbors.
    let mut ontology_extra_indices = Vec::new();
    if config.include_ontology_hops {
        if let Some(rel) = ontology {
            let mut neighbor_entities = HashSet::new();
            for tuple in rel.tuples() {
                if !tuple.holds_now() {
                    continue;
                }
                if seed_entities.contains(&tuple.subject) {
                    neighbor_entities.insert(tuple.object.clone());
                }
                if seed_entities.contains(&tuple.object) {
                    neighbor_entities.insert(tuple.subject.clone());
                }
            }

            if !neighbor_entities.is_empty() {
                for (i, t) in turns.iter().enumerate() {
                    if seed_indices.iter().any(|(s, _)| *s == i) {
                        continue;
                    }
                    let touches_entity = t.entities.iter().any(|e| neighbor_entities.contains(e));
                    if touches_entity {
                        ontology_extra_indices.push(i);
                        if ontology_extra_indices.len() >= config.max_ontology_extras {
                            break;
                        }
                    }
                }
            }
        }
    }

    // 2. Expand each seed hit by ±neighbor_radius within the same session.
    let mut candidates: HashMap<(usize, usize), CandidateTurn> = HashMap::new();

    for &(s_idx, rank) in &seed_indices {
        let seed_turn = &turns[s_idx];
        candidates.insert(
            (seed_turn.session_id, seed_turn.turn_idx),
            CandidateTurn {
                turn: seed_turn.clone(),
                is_seed: true,
                seed_priority: rank,
                neighbor_distance: 0,
            },
        );

        let radius = config.neighbor_radius;
        for dist in 1..=radius {
            // Previous turn within session
            if let Some(prev_idx) = seed_turn.turn_idx.checked_sub(dist) {
                if let Some(&turn_pos) = by_coord.get(&(seed_turn.session_id, prev_idx)) {
                    let entry = candidates
                        .entry((seed_turn.session_id, prev_idx))
                        .or_insert_with(|| CandidateTurn {
                            turn: turns[turn_pos].clone(),
                            is_seed: false,
                            seed_priority: rank + 100,
                            neighbor_distance: dist,
                        });
                    if !entry.is_seed {
                        entry.neighbor_distance = entry.neighbor_distance.min(dist);
                        entry.seed_priority = entry.seed_priority.min(rank + 100);
                    }
                }
            }

            // Next turn within session
            let next_idx = seed_turn.turn_idx.saturating_add(dist);
            if let Some(&turn_pos) = by_coord.get(&(seed_turn.session_id, next_idx)) {
                let entry = candidates
                    .entry((seed_turn.session_id, next_idx))
                    .or_insert_with(|| CandidateTurn {
                        turn: turns[turn_pos].clone(),
                        is_seed: false,
                        seed_priority: rank + 100,
                        neighbor_distance: dist,
                    });
                if !entry.is_seed {
                    entry.neighbor_distance = entry.neighbor_distance.min(dist);
                    entry.seed_priority = entry.seed_priority.min(rank + 100);
                }
            }
        }
    }

    // Add ontology extras if not already present.
    for ont_idx in ontology_extra_indices {
        let t = &turns[ont_idx];
        candidates
            .entry((t.session_id, t.turn_idx))
            .or_insert_with(|| CandidateTurn {
                turn: t.clone(),
                is_seed: false,
                seed_priority: 9999,
                neighbor_distance: config.neighbor_radius + 1,
            });
    }

    // 3. Deduplicate and sort chronologically by (session_id, turn_idx).
    let mut ordered: Vec<CandidateTurn> = candidates.into_values().collect();
    ordered.sort_by_key(|c| (c.turn.session_id, c.turn.turn_idx));

    // 4. Lossless-first adaptive budgeting.
    let budget_threshold = config.budget.threshold();
    let mut zoom_levels: Vec<Option<usize>> = vec![None; ordered.len()];

    // Helper to render candidate turns with their current zoom levels.
    fn render_units(
        ordered: &[CandidateTurn],
        zoom_levels: &[Option<usize>],
        config: &ContextPackConfig,
    ) -> (String, Vec<RenderedSpan>, Vec<ExpansionHandle>, u64) {
        let mut full_text = String::new();
        let mut spans = Vec::with_capacity(ordered.len());
        let mut handles = Vec::new();

        for (i, cand) in ordered.iter().enumerate() {
            let s_date = cand.turn.session_date.as_deref().unwrap_or("unknown");
            let anchor = if config.annotate_resolved_dates {
                if let Some(ref res_date) = cand.turn.resolved_date {
                    format!(
                        "[S{} | {} | {}] [resolved: {}]",
                        cand.turn.session_id, s_date, cand.turn.turn_id, res_date
                    )
                } else {
                    format!(
                        "[S{} | {} | {}]",
                        cand.turn.session_id, s_date, cand.turn.turn_id
                    )
                }
            } else {
                format!(
                    "[S{} | {} | {}]",
                    cand.turn.session_id, s_date, cand.turn.turn_id
                )
            };

            let body_text = match zoom_levels[i] {
                None => cand.turn.text.clone(),
                Some(level) => {
                    let pyr = Pyramid::build(&cand.turn.text);
                    let v = pyr.view(level);
                    if v.is_empty() {
                        cand.turn.text.clone()
                    } else {
                        v
                    }
                }
            };

            let unit = format!("{anchor} {body_text}");
            if i > 0 {
                full_text.push('\n');
            }

            let byte_start = full_text.len();
            full_text.push_str(&unit);
            let byte_end = full_text.len();

            if let Some(level) = zoom_levels[i] {
                handles.push(ExpansionHandle {
                    turn_id: cand.turn.turn_id.clone(),
                    session_id: cand.turn.session_id,
                    zoom_level: level,
                    rendered_byte_range: (byte_start, byte_end),
                    source_byte_len: cand.turn.text.len(),
                    full_text_digest: quote_digest(&cand.turn.text),
                });
            }

            spans.push(RenderedSpan {
                turn_id: cand.turn.turn_id.clone(),
                session_id: cand.turn.session_id,
                byte_start,
                byte_end,
                zoom_level: zoom_levels[i],
                is_seed: cand.is_seed,
            });
        }

        let est_tokens = config.estimate_tokens(full_text.len());
        (full_text, spans, handles, est_tokens)
    }

    // Step A: check if full verbatim fits in budget.
    let (mut text, mut spans, mut handles, mut est_tokens) =
        render_units(&ordered, &zoom_levels, config);

    if est_tokens <= budget_threshold {
        let total_turns = ordered.len();
        return PackedContext {
            text,
            spans,
            expansion_handles: handles,
            estimated_tokens: est_tokens,
            seed_turn_ids,
            total_turns,
        };
    }

    // Step B: Exceeding budget!
    // Progressively collapse peripheral turns (non-seeds) stepping 32 -> 16 -> 8 -> 4 -> 2.
    // Order peripheral turns by lowest priority (greatest neighbor_distance, highest seed_priority).
    let mut peripheral_indices: Vec<usize> = (0..ordered.len())
        .filter(|&i| !ordered[i].is_seed)
        .collect();
    peripheral_indices.sort_by(|&a, &b| {
        ordered[b]
            .neighbor_distance
            .cmp(&ordered[a].neighbor_distance)
            .then_with(|| ordered[b].seed_priority.cmp(&ordered[a].seed_priority))
    });

    let mut fits = false;
    for &level in &PYRAMID_STEPS {
        for &idx in &peripheral_indices {
            zoom_levels[idx] = Some(level);
            let (t, s, h, e) = render_units(&ordered, &zoom_levels, config);
            text = t;
            spans = s;
            handles = h;
            est_tokens = e;
            if est_tokens <= budget_threshold {
                fits = true;
                break;
            }
        }
        if fits {
            break;
        }
    }

    // Step C: If still exceeding budget, collapse lower-priority seed turns (preserve rank 0 seed).
    if !fits {
        let mut seed_turn_order: Vec<usize> = (0..ordered.len())
            .filter(|&i| ordered[i].is_seed && ordered[i].seed_priority > 0)
            .collect();
        seed_turn_order.sort_by(|&a, &b| ordered[b].seed_priority.cmp(&ordered[a].seed_priority));

        for &level in &PYRAMID_STEPS {
            for &idx in &seed_turn_order {
                zoom_levels[idx] = Some(level);
                let (t, s, h, e) = render_units(&ordered, &zoom_levels, config);
                text = t;
                spans = s;
                handles = h;
                est_tokens = e;
                if est_tokens <= budget_threshold {
                    fits = true;
                    break;
                }
            }
            if fits {
                break;
            }
        }
    }

    let total_turns = ordered.len();
    PackedContext {
        text,
        spans,
        expansion_handles: handles,
        estimated_tokens: est_tokens,
        seed_turn_ids,
        total_turns,
    }
}

/// Pack episodic context from raw [`MemoryRecord`]s.
#[must_use]
pub fn pack_from_records(
    hits: &[Hit],
    records: &[MemoryRecord],
    ontology: Option<&Relationships>,
    config: &ContextPackConfig,
) -> PackedContext {
    let turns: Vec<EpisodeTurn> = records.iter().map(EpisodeTurn::from_record).collect();
    pack_context(hits, &turns, ontology, config)
}

/// Pack episodic context from a [`MemoryStore`].
#[must_use]
pub fn pack_from_store(
    hits: &[Hit],
    store: &MemoryStore,
    ontology: Option<&Relationships>,
    config: &ContextPackConfig,
) -> PackedContext {
    let turns: Vec<EpisodeTurn> = (0..store.len())
        .filter_map(|id| store.record(id))
        .map(EpisodeTurn::from_record)
        .collect();
    pack_context(hits, &turns, ontology, config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_window_budget_compaction_threshold() {
        // Ratio permille: 800 / 1000 = 80%.
        // context = 8192, reserved = 1024, headroom = 512.
        // ratio_part = 8192 * 800 / 1000 = 6553.
        // headroom_part = 8192 - 1024 - 512 = 6656.
        // min(6553, 6656) = 6553.
        let budget = WindowBudget::new(8192, 800, 1024, 512);
        assert_eq!(budget.threshold(), 6553);

        // When reserved + headroom dominates:
        // context = 4000, reserved = 2000, headroom = 500 => headroom_part = 1500.
        // ratio_part = 4000 * 900 / 1000 = 3600.
        // min(3600, 1500) = 1500.
        let budget2 = WindowBudget::new(4000, 900, 2000, 500);
        assert_eq!(budget2.threshold(), 1500);

        // Saturating subtraction on extreme values:
        let budget_zero = WindowBudget::new(100, 800, 500, 500);
        assert_eq!(budget_zero.threshold(), 0);
    }

    #[test]
    fn test_verbatim_under_budget_and_roundtrip_spans() {
        let turns = vec![
            EpisodeTurn::new(1, 0, "D1:0", "Alice arrived at the laboratory."),
            EpisodeTurn::new(1, 1, "D1:1", "Bob handed Alice the keycard."),
            EpisodeTurn::new(1, 2, "D1:2", "Alice unlocked room 402 with Bob's keycard."),
            EpisodeTurn::new(1, 3, "D1:3", "The server rack was blinking green."),
        ];

        let hits = vec![Hit {
            id: 2,
            source_id: Some("D1:2".to_string()),
            metadata: Vec::new(),
            score: 0.95,
            lexical: 0.9,
            semantic: 0.8,
            entity: 0.5,
            temporal: 0.1,
        }];

        let config = ContextPackConfig {
            neighbor_radius: 1,
            budget: WindowBudget::new(10000, 900, 100, 50),
            ..ContextPackConfig::default()
        };

        let packed = pack_context(&hits, &turns, None, &config);

        // Should include turns 1, 2, 3 (radius 1 around turn 2).
        assert_eq!(packed.total_turns, 3);
        assert!(packed.expansion_handles.is_empty());

        // Verify round-trip byte spans on every rendered turn.
        for span in &packed.spans {
            assert!(span.is_verbatim());
            let slice = &packed.text[span.byte_start..span.byte_end];
            assert!(slice.starts_with(&format!("[S{} |", span.session_id)));
            assert!(slice.contains(&span.turn_id));
        }

        // Chronological order verified: D1:1 before D1:2 before D1:3.
        assert_eq!(packed.spans[0].turn_id, "D1:1");
        assert_eq!(packed.spans[1].turn_id, "D1:2");
        assert_eq!(packed.spans[2].turn_id, "D1:3");
        assert!(!packed.spans[0].is_seed);
        assert!(packed.spans[1].is_seed);
        assert!(!packed.spans[2].is_seed);
    }

    #[test]
    fn test_adaptive_budget_collapse_and_expansion_handles() {
        let turns = vec![
            EpisodeTurn::new(
                1,
                0,
                "D1:0",
                "Alice works in Berlin at the central payments office managing transactions and infrastructure.",
            ),
            EpisodeTurn::new(
                1,
                1,
                "D1:1",
                "Bob shipped the invoice pipeline update to staging yesterday afternoon without errors.",
            ),
            EpisodeTurn::new(
                1,
                2,
                "D1:2",
                "Charlie verified the database replication status across Europe and North America.",
            ),
        ];

        let hits = vec![Hit {
            id: 1,
            source_id: Some("D1:1".to_string()),
            metadata: Vec::new(),
            score: 0.98,
            lexical: 0.9,
            semantic: 0.9,
            entity: 0.8,
            temporal: 0.0,
        }];

        // Extremely tight budget forcing compression of peripheral turns.
        let config = ContextPackConfig {
            neighbor_radius: 1,
            chars_per_token: 4,
            // Budget threshold set to 40 tokens (~160 chars).
            budget: WindowBudget::new(50, 800, 5, 5),
            ..ContextPackConfig::default()
        };

        let packed = pack_context(&hits, &turns, None, &config);

        // The seed turn (D1:1) should remain verbatim.
        let seed_span = packed
            .spans
            .iter()
            .find(|s| s.turn_id == "D1:1")
            .expect("seed span");
        assert!(seed_span.is_seed);
        assert!(seed_span.is_verbatim());

        // At least one peripheral turn should be collapsed with an ExpansionHandle.
        assert!(!packed.expansion_handles.is_empty());
        for handle in &packed.expansion_handles {
            assert!(PYRAMID_STEPS.contains(&handle.zoom_level));
            assert_eq!(handle.full_text_digest.len(), 32);
            let slice = &packed.text[handle.rendered_byte_range.0..handle.rendered_byte_range.1];
            assert!(slice.contains(&handle.turn_id));
        }

        // All spans still round-trip cleanly!
        for span in &packed.spans {
            let slice = &packed.text[span.byte_start..span.byte_end];
            assert!(slice.contains(&span.turn_id));
        }
    }

    #[test]
    fn test_ontology_associative_neighbors() {
        let mut rel = Relationships::new();
        rel.relate("Alice", "collaborates_with", "Bob");

        let mut turn0 = EpisodeTurn::new(1, 0, "D1:0", "Alice presented the research findings.");
        turn0.entities = vec!["Alice".to_string()];

        let mut turn1 = EpisodeTurn::new(2, 0, "D2:0", "Bob reviewed the pull request.");
        turn1.entities = vec!["Bob".to_string()];

        let turns = vec![turn0, turn1];

        // Seed only mentions Alice
        let hits = vec![Hit {
            id: 0,
            source_id: Some("D1:0".to_string()),
            metadata: Vec::new(),
            score: 0.9,
            lexical: 0.9,
            semantic: 0.8,
            entity: 0.5,
            temporal: 0.0,
        }];

        let config = ContextPackConfig {
            neighbor_radius: 0,
            include_ontology_hops: true,
            ..ContextPackConfig::default()
        };

        let packed = pack_context(&hits, &turns, Some(&rel), &config);

        // Bob's turn should be pulled in via 1-hop ontology association.
        assert_eq!(packed.total_turns, 2);
        assert!(packed.spans.iter().any(|s| s.turn_id == "D2:0"));
    }

    #[test]
    fn test_annotate_resolved_dates() {
        let mut turn = EpisodeTurn::new(1, 0, "D1:0", "Discussion occurred.");
        turn.session_date = Some("2026-11-28".to_string());
        turn.resolved_date = Some("2026-11-28T14:00:00Z".to_string());

        let hits = vec![Hit {
            id: 0,
            source_id: Some("D1:0".to_string()),
            metadata: Vec::new(),
            score: 0.9,
            lexical: 0.9,
            semantic: 0.8,
            entity: 0.5,
            temporal: 0.0,
        }];

        let config = ContextPackConfig {
            annotate_resolved_dates: true,
            ..ContextPackConfig::default()
        };

        let packed = pack_context(&hits, &[turn], None, &config);
        assert!(packed.text.contains("[resolved: 2026-11-28T14:00:00Z]"));
    }
}
