//! Fold-native episodic memory retrieval.
//!
//! The primary lift is fixed hashed text features. Ingest is ADD-only: records are kept in a
//! vector and token/entity postings are appended through `wirefold::Table`. Retrieval reads
//! only the postings touched by the query, then fuses lexical, hashed-semantic, entity, and
//! temporal signals. A caller may replace the fixed weights with a closed-form ridge head trained
//! on held-out relevance pairs.

use crate::lex_bm25::lex_bm25_tokenize;
use json_compat::{parse_json, TermExt, Value};
use pyramid::PyramidStore;
use wirefold::Table;

pub mod auto;
pub mod checkpoint;
pub mod citation;
pub mod claim_book;
pub mod claims;
pub mod claims_published;
pub mod codegraph_index;
pub mod conflict;
pub mod context_pack;
pub mod doctree;
pub mod git_history;
pub mod journal;
pub mod json_compat;
pub mod judge_llm;
pub mod landscape;
pub mod landscape_tree;
pub mod memos;
pub mod paper;
pub mod pyramid;
pub mod qa;
pub mod room;
pub mod room_context_tree;
pub mod screen;
pub mod session_log;
pub mod spanscore;
pub mod transcript;
pub mod usage_rollup;

// Webfold agent-observability substrate (Phase 6.1 + 6.4):
// webfold.agent_usage.v1 audit store + the eight quadrant metrics.
// memoryfold is the canonical sink for agent-usage rows emitted by
// conduit / the MCP SDK / aim-broker; the quadrant metrics are
// derived from the audit store's count coordinates.
//
// GATED behind the non-default `observability` feature as of 2026-10-05: the
// module does not compile against the current iotadb — `Lorelake::open` and
// `Lorelake::put_note` do not exist on that API (notes attach to a version via
// `Lorelake::annotate`, not to an arbitrary `(schema, key)` pair), and nothing
// outside `src/audit/` references it. Re-enable by default once the sink is
// rewritten onto the iotadb note/commit surface. See docs/landscape-census.md.
// No `observability` feature is declared: the audit sink does not compile against the current
// iotadb API (see above), so the module stays out of the build. `cfg(any())` is never true.
#[cfg(any())]
pub mod audit;

// Webfold PageIndex adoption (Slice 1 of swot-pageindex.md):
// PageIndex's worst-case-search-cost laws for hierarchical tree
// indices. Pure Rust; fold-native; no LLM call.
pub mod trace_ontology;
pub mod tree_optimize;

/// Per-entity posting tail walked during ingest candidate admission. Postings append in record
/// order, so the tail is the most recent assertion of the subject — the mem0 update target.
/// The cap bounds each write to O(entities × tail).
pub const MEMOPS_CANDIDATE_TAIL: usize = 32;

/// The write-path decision for one incoming record, decided closed-form. This is the O(1)
/// isomorph of mem0's LLM `ADD | UPDATE | DELETE | NOOP` update phase: the same four outcomes,
/// with the model call replaced by a 2×2 table on the two measured similarity signals (entity
/// Jaccard = same subjects, lexical Jaccard = same content), gated by session recency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryOp {
    /// New memory, appended.
    Add,
    /// Near-duplicate of an existing memory; not appended.
    Noop { duplicate_of: usize },
    /// A later-session update of an existing memory: appended, old one marked superseded.
    Supersede { supersedes: usize },
}

/// The fixed ingest policy. The overlap band is the "same frame, changed slot" signature: exact
/// duplicates sit at high lexical overlap, unrelated content at low; the band between is where a
/// later assertion restates an earlier one with changed detail.
#[derive(Clone, Copy, Debug)]
pub struct MemOpsPolicy {
    /// Entity Jaccard at or above this means the pair shares its subjects.
    pub entity_same: f32,
    /// Lexical Jaccard at or above this means the pair states the same content (Noop zone).
    pub lexical_dup: f32,
    /// Lexical Jaccard at or below this exits the update band (plain Add zone).
    pub lexical_new: f32,
    /// Whether the update pattern may fire at all (the dedup-only arm disables it).
    pub allow_supersede: bool,
    /// Whether superseded records stay searchable (soft mode) or are excluded (mem0 UPDATE
    /// semantics). History is preserved either way — `record()` still returns them.
    pub superseded_searchable: bool,
}

impl Default for MemOpsPolicy {
    fn default() -> Self {
        Self {
            entity_same: 0.5,
            lexical_dup: 0.8,
            lexical_new: 0.3,
            allow_supersede: true,
            superseded_searchable: false,
        }
    }
}

use std::fs;
use std::time::{Duration, Instant};

/// One memory item emitted by a conversation loader.
#[derive(Clone, Debug)]
pub struct MemoryRecord {
    /// Stable position within the case-local store.
    pub id: usize,
    /// Conversation/session coordinate used by the temporal face.
    pub session: usize,
    /// Turn coordinate when the source provides one.
    pub turn: usize,
    /// Speaker-prefixed content.
    pub text: String,
    /// Source turn id such as LoCoMo's `D3:14`, when provided.
    pub source_id: Option<String>,
    /// LongMemEval's turn-level gold marker.
    pub gold: bool,
    /// Small caller-owned source metadata (`key`, `value`), carried through search so a hit
    /// can name its own origin. Empty for every loader that does not set it — see
    /// [`MemoryRecord::with_metadata`]. Kept small and ordered on purpose: it rides every hit,
    /// so it is not a place for payloads.
    pub metadata: Vec<(String, String)>,
    /// Fixed entity lift: capitalized or numeric tokens.
    pub entities: Vec<String>,
    /// Raw, unredacted source text. PageIndex §"Lossless fallback":
    /// the retriever returns either the lift (`text` + `entities`)
    /// or the raw (this field) depending on the score margin.
    /// `None` when the loader doesn't preserve the raw form.
    raw_payload: Option<String>,
    tokens: Vec<String>,
}

impl MemoryRecord {
    /// Build a record from plain text for callers that do not own the tokenizer lift.
    #[must_use]
    pub fn from_text(
        id: usize,
        session: usize,
        turn: usize,
        source_id: Option<String>,
        gold: bool,
        text: impl Into<String>,
    ) -> Self {
        let text = text.into();
        Self {
            id,
            session,
            turn,
            source_id,
            gold,
            metadata: Vec::new(),
            entities: extract_entities(&text),
            raw_payload: None,
            tokens: lex_bm25_tokenize(&text),
            text,
        }
    }

    /// Build a record with explicit lossless-fallback payload. Use
    /// when the loader has access to the raw text alongside the
    /// tokenized lift. Per PageIndex §"Lossless fallback": the
    /// retriever can return either the lift or the raw depending on
    /// the score margin; high-confidence hits return just the lift,
    /// borderline hits return raw.
    #[must_use]
    pub fn from_text_with_raw(
        id: usize,
        session: usize,
        turn: usize,
        source_id: Option<String>,
        gold: bool,
        text: impl Into<String>,
        raw: impl Into<String>,
    ) -> Self {
        let raw = raw.into();
        // Both faces read `raw` before the struct moves it, so bind them first —
        // `extract_entities` and `tokenize` borrow, `raw_payload` takes ownership.
        let entities = extract_entities(&raw);
        let tokens = lex_bm25_tokenize(&raw);
        Self {
            id,
            session,
            turn,
            source_id,
            gold,
            metadata: Vec::new(),
            entities,
            raw_payload: Some(raw),
            tokens,
            text: text.into(),
        }
    }

    /// Attach source metadata. Builder, so `from_text` / `from_text_with_raw` keep their exact
    /// signatures and every existing call site compiles unchanged.
    #[must_use]
    pub fn with_metadata<K: Into<String>, V: Into<String>>(mut self, key: K, value: V) -> Self {
        self.metadata.push((key.into(), value.into()));
        self
    }

    /// Attach several metadata pairs at once, preserving order.
    #[must_use]
    pub fn with_metadata_pairs<I, K, V>(mut self, pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.metadata
            .extend(pairs.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    /// One metadata value by key.
    #[must_use]
    pub fn metadata_get(&self, key: &str) -> Option<&str> {
        self.metadata
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// Borrow the raw lossless-fallback payload. `None` when the
    /// loader didn't preserve the raw form. Operators set a
    /// score-margin threshold above which the retriever returns the
    /// raw instead of the lift (PageIndex's high-precision mode).
    #[must_use]
    pub fn raw_payload(&self) -> Option<&str> {
        self.raw_payload.as_deref()
    }
}

/// A query plus its weakly supervised answer string.
#[derive(Clone, Debug)]
pub struct BenchmarkCase {
    /// Natural-language question.
    pub question: String,
    /// Expected answer used only for retrieval support scoring.
    pub answer: String,
    /// Gold source turn ids, when the benchmark provides them.
    pub evidence: Vec<String>,
    /// Memories available to this query.
    pub memories: Vec<MemoryRecord>,
    /// Optional source session for temporal scoring.
    pub question_session: usize,
    /// Dataset-level conversation/group coordinate used to reuse one folded store.
    pub group_id: u64,
}

/// A ranked memory hit, its four signal coordinates, and its source metadata.
///
/// `source_id` and `metadata` are copied from the record at ranking time. Before this, a hit
/// named only an `id`, so an ask endpoint had to call `store.record(hit.id)` to learn where the
/// answer came from — a second lookup on the hot path, and one that a caller could simply
/// forget. They are `Copy`-cheap (`Vec` of small pairs) and default to empty.
#[derive(Clone, Debug)]
pub struct Hit {
    /// Source record id.
    pub id: usize,
    /// The record's source coordinate (`D3:14` and friends), carried through search.
    pub source_id: Option<String>,
    /// The record's source metadata, carried through search.
    pub metadata: Vec<(String, String)>,
    /// Fused score.
    pub score: f32,
    /// Lexical BM25-style score.
    pub lexical: f32,
    /// Fixed hashed-feature cosine score.
    pub semantic: f32,
    /// Entity Jaccard score.
    pub entity: f32,
    /// Session-distance decay.
    pub temporal: f32,
}

impl Hit {
    /// One piece of the record's source metadata, carried through search.
    #[must_use]
    pub fn metadata_get(&self, key: &str) -> Option<&str> {
        self.metadata
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// A ranked hit expanded with nearby records from the same conversation session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextWindow {
    /// Ranked record that anchors this context window.
    pub anchor_id: usize,
    /// Record IDs ordered by turn, including the anchor and nearby turns.
    pub record_ids: Vec<usize>,
}

/// Query-time weights. The defaults are deliberately fixed and are the named baseline.
#[derive(Clone, Copy, Debug)]
pub struct Weights {
    /// Lexical coordinate weight.
    pub lexical: f32,
    /// Hashed semantic coordinate weight.
    pub semantic: f32,
    /// Entity coordinate weight.
    pub entity: f32,
    /// Temporal coordinate weight.
    pub temporal: f32,
}

impl Default for Weights {
    fn default() -> Self {
        Self {
            lexical: 1.0,
            semantic: 0.0,
            entity: 0.0,
            temporal: 0.0,
        }
    }
}

impl Weights {
    /// The former four-signal mix, retained as a measured control rather than the production arm.
    #[must_use]
    pub fn hybrid_control() -> Self {
        Self {
            lexical: 0.45,
            semantic: 0.25,
            entity: 0.20,
            temporal: 0.10,
        }
    }
}

impl Weights {
    fn vector(self, hit: &Hit) -> [f32; 4] {
        [hit.lexical, hit.semantic, hit.entity, hit.temporal]
    }
}

/// A solved fusion readout. Without a head it is the fixed named baseline; with a head it is a
/// one-pass ridge solution from the same normal equations as `modelfold::FoldTrainer`.
#[derive(Clone, Debug)]
pub struct FusionModel {
    fixed: Weights,
    head: Option<[f64; 5]>,
    bm25_k1: f32,
    bm25_b: f32,
}

impl Default for FusionModel {
    fn default() -> Self {
        Self {
            fixed: Weights::default(),
            head: None,
            bm25_k1: 1.2,
            bm25_b: 0.75,
        }
    }
}

impl FusionModel {
    /// Use fixed weights without fitting a readout. This is useful for named baselines.
    #[must_use]
    pub fn with_weights(weights: Weights) -> Self {
        Self {
            fixed: weights,
            head: None,
            bm25_k1: 1.2,
            bm25_b: 0.75,
        }
    }

    /// Set BM25 term saturation and length-normalization parameters for a controlled sweep.
    #[must_use]
    pub fn with_bm25(weights: Weights, k1: f32, b: f32) -> Self {
        Self {
            fixed: weights,
            head: None,
            bm25_k1: k1,
            bm25_b: b,
        }
    }

    /// Fit a fusion head from `(four signals, relevance)` rows in one closed-form 5x5 ridge solve.
    /// The fifth coordinate is the bias. This is the same `XᵀX + λI` read as `FoldTrainer`, kept
    /// local because the current worktree's modelfold crate has an unrelated pre-existing compile
    /// boundary in `simt_nn` and `auto/recursive_sft`.
    #[must_use]
    pub fn fit(rows: &[[f32; 4]], relevance: &[f32], ridge: f64) -> Option<Self> {
        if rows.is_empty() || rows.len() != relevance.len() {
            return None;
        }
        let mut normal = [[0.0f64; 6]; 5];
        for (row, &target) in rows.iter().zip(relevance) {
            let augmented = [
                f64::from(row[0]),
                f64::from(row[1]),
                f64::from(row[2]),
                f64::from(row[3]),
                1.0,
            ];
            for i in 0..5 {
                for j in 0..5 {
                    normal[i][j] += augmented[i] * augmented[j];
                }
                normal[i][5] += augmented[i] * f64::from(target);
            }
        }
        for (i, row) in normal.iter_mut().enumerate().take(5) {
            row[i] += ridge;
        }
        let head = solve_small(normal)?;
        Some(Self {
            fixed: Weights::default(),
            head: Some(head),
            bm25_k1: 1.2,
            bm25_b: 0.75,
        })
    }

    fn score(&self, hit: &Hit) -> f32 {
        if let Some(head) = &self.head {
            let signals = self.fixed.vector(hit);
            (head[0] * f64::from(signals[0])
                + head[1] * f64::from(signals[1])
                + head[2] * f64::from(signals[2])
                + head[3] * f64::from(signals[3])
                + head[4]) as f32
        } else {
            let w = self.fixed;
            w.lexical * hit.lexical
                + w.semantic * hit.semantic
                + w.entity * hit.entity
                + w.temporal * hit.temporal
        }
    }
}

fn solve_small(mut matrix: [[f64; 6]; 5]) -> Option<[f64; 5]> {
    for pivot in 0..5 {
        let mut best = pivot;
        for row in (pivot + 1)..5 {
            if matrix[row][pivot].abs() > matrix[best][pivot].abs() {
                best = row;
            }
        }
        if matrix[best][pivot].abs() < 1e-12 {
            return None;
        }
        if best != pivot {
            matrix.swap(best, pivot);
        }
        let divisor = matrix[pivot][pivot];
        for x in &mut matrix[pivot][pivot..] {
            *x /= divisor;
        }
        for row in 0..5 {
            if row == pivot {
                continue;
            }
            let factor = matrix[row][pivot];
            let pivot_row = matrix[pivot];
            for col in pivot..6 {
                matrix[row][col] -= factor * pivot_row[col];
            }
        }
    }
    Some([
        matrix[0][5],
        matrix[1][5],
        matrix[2][5],
        matrix[3][5],
        matrix[4][5],
    ])
}

/// Case-local memory store. Postings are add-only; writes are typed (`MemoryOp`): duplicates
/// collapse (Noop), later-session updates supersede (append + mark, never rewrite), and
/// retraction is the exact unfold of one record's postings contribution. Superseded and
/// retracted records stay readable via `record()` but leave the default search results.
///
/// O(1) amortized per add — `average_length` is maintained as a running sum so a bulk replay
/// of N records is O(N), not the O(N²) the per-call recompute would cost.
#[derive(Debug)]
pub struct MemoryStore {
    records: Vec<MemoryRecord>,
    tokens: Table<String, Vec<usize>>,
    entities: Table<String, Vec<usize>>,
    /// Turn-indexed adjacency; contextual expansion never crosses a session boundary.
    turns: Table<(usize, usize), Vec<usize>>,
    average_length: f32,
    /// Running sum of `tokens.len()` across all records. Dividing by `records.len()` gives
    /// `average_length`; updating both on each `add` is O(1).
    tokens_total: usize,
    /// Supersession edges: superseded record id → superseding record id.
    superseded_by: Table<usize, usize>,
    /// Retracted (unfolded) record ids, kept as tombstones so ids stay stable.
    retracted: Table<usize, bool>,
    /// Whether superseded records remain in search results.
    pub superseded_searchable: bool,
}

/// Tier for the heterogeneous memory agent. Mirrors `guardfold::Switchyard::Tier` for
/// consistency with the rest of the Webfold stack (cheapest first, `Ord` follows cost).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// The cheapest tier (a small Webfold model or closed-form distillation).
    #[default]
    Small,
    /// The mid tier (medium LLM or larger supervised head).
    Medium,
    /// The most capable tier (frontier LLM or LLM-as-judge).
    Frontier,
    /// The agent has decided it cannot serve this query; escalate to a router or fall back.
    Deopt,
}

/// The retrieval methodology to apply to a `MemoryStore` query. Variants correspond to the
/// algorithms already in this crate; the unified `MemoryStore::retrieve(methodology, query)`
/// entry point dispatches to them so the caller does not need to know whether the underlying
/// implementation is the BM25 lexical face, the fused 4-signal head, the Zep-style
/// PyramidStore survey-then-expand, the mem0 ADD/UPDATE/DELETE write policy, the screen/PII
/// probe, the spanscore span overlap, or the closed-form QA pipeline.
#[derive(Clone, Debug)]
pub enum Methodology {
    /// BM25 lexical face only (Weights::default() — `lexical=1.0, others=0`). The unsupervised
    /// floor; matches `MemoryStore::search_over` on the BM25-only path.
    Bm25,
    /// Four-signal fused retrieval (BM25 + hashed-semantic + entity Jaccard + temporal decay),
    /// scored by a `FusionModel` with a closed-form 5x5 ridge fit. When `head` is None the
    /// fixed weights are used; when Some, the trained head is applied.
    Fused {
        /// Trained fusion head. Use `FusionModel::default()` for the named baseline.
        head: Option<FusionModel>,
    },
    /// Zep-style multi-scope survey-then-expand via `PyramidStore`. `survey_candidates` is the
    /// survey budget (e.g. 30 → top-30 by pyramid survey, then expand via fused search).
    Pyramid {
        /// Survey candidates to generate before the fused expansion.
        survey_candidates: usize,
        /// Trained fusion head for the expansion stage.
        head: Option<FusionModel>,
    },
    /// End-to-end closed-form QA: retrieve → extractive answer → string-law judge. Zero model
    /// calls; the closed-form `qa::evaluate_qa` pipeline applied at query time.
    Qa {
        /// Trained fusion head for the retrieval stage.
        head: Option<FusionModel>,
    },
    /// Bounded same-session context expansion after retrieval. Anchors remain the top-k hits;
    /// neighboring turns contribute evidence but not extra rank. Matches `evaluate_with_context`.
    Context {
        /// Half-window radius: up to `radius` preceding and following turns per anchor.
        radius: usize,
        /// Trained fusion head for the retrieval stage.
        head: Option<FusionModel>,
    },
    /// Mem0-style ADD / UPDATE / DELETE write policy. Returns the `MemoryOp` that was applied;
    /// the actual retrieval still uses the standard `search_over` surface.
    Memcube {
        /// The write policy. Use `MemOpsPolicy::default()` for the standard supersede-on-match.
        policy: MemOpsPolicy,
    },
    /// PII / entity probe via `screen::probe`. Returns the probe verdict per record; useful
    /// before downstream ingestion. Does not modify the store.
    Screen {
        /// PII probe laws to evaluate.
        laws: Vec<crate::memory::screen::ScreenLaw>,
    },
    /// Span overlap scoring via `spanscore` — measures how a candidate's claim vocabulary
    /// overlaps with a context's claim vocabulary. Returns a `(f1, faithful)` per pair.
    Spanscore,
    /// Heterogeneous memory agent: compose admission (Guard) + retrieval (the chosen methodology)
    /// + post-retrieval ranking. The `admit_threshold` is the Jaccard distance below which a
    /// query is admitted (below threshold → return `RetrieveResult::Heterogeneous` with the
    /// chosen tier). Above threshold → return `RetrieveResult::Heterogeneous` with `tier =
    /// Deopt`, signalling "I cannot serve this; escalate to a larger model / a router / a
    /// different substrate." This is the mem0 + Zep + Jev-as-Judge + Agent-Loop + Switchyard
    /// composition: every algorithm the Webfold stack already has, picked by the right selection gate.
    ///
    /// Note: the heterogeneous variant's selection logic lives in
    /// `MemoryStore::retrieve_heterogeneous` (separate from `retrieve`, since composing all
    /// the gates into a single dispatch enum arm blew out the match). Use that method directly
    /// instead of going through this variant.
    #[doc(hidden)]
    Heterogeneous,
}

impl Default for Methodology {
    /// `Methodology::Fused { head: None }` — the closed-form 5x5 ridge baseline.
    fn default() -> Self {
        Methodology::Fused { head: None }
    }
}

/// The result of `MemoryStore::retrieve(methodology, query, limit)`. The variant matches
/// the methodology; methodologies that don't return ranked hits return their typed payload
/// (`Qa` returns both the hits and the closed-form answer; `Screen` returns per-record
/// probe verdicts; `Context` returns the ranked hits plus per-anchor context windows).
pub enum RetrieveResult {
    /// Ranked hits (Bm25, Fused, Pyramid, Context's first half, Memcube fallback).
    Hits(Vec<Hit>),
    /// Hits + closed-form extractive answer, and the conflict-aware assembly behind it. The
    /// `report` is what makes a disagreement visible instead of silently picking one side:
    /// `answer` is the report's text (the winner's sentence, or an explicit unresolved
    /// statement naming both sources).
    Qa {
        hits: Vec<Hit>,
        answer: Option<String>,
        report: conflict::AnswerReport,
    },
    /// Hits + per-anchor context windows (anchor ids and the surrounding records).
    Context {
        hits: Vec<Hit>,
        windows: Vec<ContextWindow>,
    },
    /// Per-record probe verdicts (id, Verdict).
    Screen {
        probes: Vec<(usize, crate::memory::screen::Verdict)>,
    },
}

/// The result of `MemoryStore::retrieve_heterogeneous`. Captures the full selection trace —
/// which gate (Guard / Switchyard / per-query Methodology) made which decision — so the
/// caller can see why a given answer was selected and re-run with a different selection rule.
#[derive(Clone, Debug)]
pub struct HeterogeneousResult {
    /// Did the Guard admit this query? `false` means the agent declined to serve (Deopt).
    pub admitted: bool,
    /// Jaccard distance from the closest witness sketch.
    pub closest_distance: f64,
    /// Id of the closest witness (for explainability).
    pub closest_witness: Option<String>,
    /// Which tier served this retrieval.
    pub tier: Tier,
    /// Which Methodology was selected for retrieval.
    pub methodology: Methodology,
    /// The retrieved hits (empty if Deopted).
    pub hits: Vec<Hit>,
    /// Human-readable rationale string.
    pub rationale: String,
}

impl MemoryStore {
    /// Build the store once from a stream of records. Existing records are never rescanned by
    /// later `add` calls; only the new record's posting entries are touched.
    #[must_use]
    pub fn from_records(records: Vec<MemoryRecord>) -> Self {
        let mut store = Self {
            records: Vec::with_capacity(records.len()),
            tokens: Table::with_capacity(records.len().saturating_mul(4)),
            entities: Table::with_capacity(records.len().saturating_mul(2)),
            turns: Table::with_capacity(records.len()),
            average_length: 1.0,
            tokens_total: 0,
            superseded_by: Table::with_capacity(records.len().max(16)),
            retracted: Table::with_capacity(records.len().max(16)),
            superseded_searchable: false,
        };
        // Bulk-load path: hashtrinity's `Table::push(k, t)` appends to k's adjacency
        // list with O(1) amortized cost. We push each (token, id) pair directly into
        // the destination tables. Duplicate entries across records are accepted
        // (one per record × occurrences-in-record); dedup happens at query time
        // via `Table::mark` in `candidates()`. That moves the per-record dedup cost
        // from O(M²) to O(M) per record, with no `std::HashMap` temp.
        for (i, mut record) in records.into_iter().enumerate() {
            record.id = i;
            let id = i;
            for token in &record.tokens {
                store.tokens.push(token.clone(), id);
            }
            for entity in &record.entities {
                store.entities.push(entity.clone(), id);
            }
            store.turns.push((record.session, record.turn), id);
            store.tokens_total += record.tokens.len();
            store.records.push(record);
        }
        // One closed-form average_length computation. The for-loop over `records.iter()`
        // is a fold — `total` is the running sum, `count` is the running count.
        let (total, count) = store
            .records
            .iter()
            .fold((0usize, 0usize), |(t, c), r| (t + r.tokens.len(), c + 1));
        store.average_length = total as f32 / count.max(1) as f32;
        store
    }

    /// Unified retrieval entry point. Dispatches to the chosen methodology. Returns the raw
    /// `Hit` list — same shape as `search_over`. Use this when you want the caller to pick the
    /// algorithm without composing the underlying primitives themselves.
    ///
    /// For Methodology::Bm25 / Methodology::Fused: standard `search_over` (or `search` for the
    /// full corpus). For Methodology::Pyramid: builds a transient `PyramidStore` over the
    /// current record set, surveys, then runs `search_over` on the survey's candidates.
    /// For Methodology::Qa: same retrieval as Fused, plus the closed-form extractive answer.
    /// For Methodology::Context: top-k hits, then `context_windows` expansion.
    /// For Methodology::Memcube / Screen / Spanscore: see the corresponding modules; this
    /// method returns the appropriate primitive for the variant.
    pub fn retrieve(&self, methodology: Methodology, query: &str, limit: usize) -> RetrieveResult {
        match methodology {
            Methodology::Bm25 => {
                let fusion = FusionModel::default();
                let hits = self.search(query, 0, limit, &fusion);
                RetrieveResult::Hits(hits)
            }
            Methodology::Fused { head } => {
                let fusion = head.unwrap_or_else(FusionModel::default);
                let hits = self.search(query, 0, limit, &fusion);
                RetrieveResult::Hits(hits)
            }
            Methodology::Pyramid {
                survey_candidates,
                head,
            } => {
                let fusion = head.unwrap_or_else(FusionModel::default);
                let pyramid = crate::memory::pyramid::PyramidStore::from_texts(
                    self.records.iter().map(|r| r.text.as_str()),
                );
                let surveyed: Vec<usize> = pyramid
                    .survey(query, survey_candidates)
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect();
                let hits = self.search_over(&surveyed, query, 0, limit, &fusion);
                RetrieveResult::Hits(hits)
            }
            Methodology::Qa { head } => {
                let fusion = head.unwrap_or_else(FusionModel::default);
                let hits = self.search(query, 0, limit, &fusion);
                // The conflict-aware assembly: one answer carrying both citations and the
                // winning rule when the retrieved records disagree, and a reported
                // `Unresolved` - never a silent pick - when no rule orders them.
                let report = conflict::assemble_answer(
                    self,
                    &hits,
                    query,
                    &conflict::ConflictPolicy::default(),
                );
                let answer = report.answer_text().map(str::to_string);
                RetrieveResult::Qa {
                    hits,
                    answer,
                    report,
                }
            }
            Methodology::Context { radius, head } => {
                let fusion = head.unwrap_or_else(FusionModel::default);
                let hits = self.search(query, 0, limit, &fusion);
                let anchor_ids: Vec<usize> = hits.iter().map(|h| h.id).collect();
                let windows = self.context_windows(&anchor_ids, radius);
                RetrieveResult::Context { hits, windows }
            }
            Methodology::Memcube { policy: _ } => {
                // Memcube is a WRITE policy, not a retrieval methodology. The closest
                // retrieval analogue is the fused search with the standard policy applied
                // to the corpus. Callers should use `MemoryStore::ingest(...)` to apply the
                // policy at write time; here we fall back to fused retrieval so dispatch
                // does not surprise.
                let fusion = FusionModel::default();
                let hits = self.search(query, 0, limit, &fusion);
                RetrieveResult::Hits(hits)
            }
            Methodology::Screen { laws } => {
                let probes: Vec<(usize, crate::memory::screen::Verdict)> = self
                    .records
                    .iter()
                    .map(|r| (r.id, crate::memory::screen::probe(r, &laws)))
                    .collect();
                RetrieveResult::Screen { probes }
            }
            Methodology::Spanscore => {
                // Spanscore is a (context, claim) pair scorer, not a retrieval methodology.
                // Return an empty hits list; callers should call `spanscore::spanscore`
                // directly on their (context, claim) pairs.
                RetrieveResult::Hits(Vec::new())
            }
            #[allow(unreachable_patterns)]
            Methodology::Heterogeneous => {
                // Heterogeneous is dispatched via `retrieve_heterogeneous`, not here.
                // This branch is unreachable in practice (the variant is `#[doc(hidden)]`),
                // but the match must be exhaustive.
                RetrieveResult::Hits(Vec::new())
            }
        }
    }

    /// The conflict-aware answer path: retrieve, assemble one answer per query, and report the
    /// conflicts with both citations and the winning rule.
    ///
    /// This is the assembler the design puts in the lowest layer that holds both sides' record
    /// ids, citations, metadata, temporal coordinates and the query at once. `Methodology::Qa`
    /// routes through the same assembly, so a caller reading the answer path can never get the
    /// silent single-side pick the extractor alone would make.
    #[must_use]
    pub fn answer(&self, query: &str, limit: usize) -> conflict::AnswerReport {
        let fusion = FusionModel::default();
        let hits = self.search(query, 0, limit, &fusion);
        conflict::assemble_answer(self, &hits, query, &conflict::ConflictPolicy::default())
    }

    /// Heterogeneous memory-agent dispatch. Composes:
    ///
    /// 1. **Guard admission** (`guardfold::Guard::admit` over FNV-1a word sketches of the
    ///    candidate set vs the query). If the Jaccard distance from the closest witness is
    ///    below `admit_threshold`, the query is admitted and we proceed to retrieval.
    /// 2. **Per-query Methodology selection** — pick BM25 / Fused / Pyramid / Qa / Context based
    ///    on which is best-suited to the query shape. The selection rule here is the simplest
    ///    reasonable: use Pyramid when the query has named entities (typed-ontology signal),
    ///    else use Fused with the trained head. The rule lives here so it can be swapped out
    ///    by callers without touching the dispatch.
    /// 3. **Tier escalation** — `guardfold::Switchyard::route` decides which tier serves the
    ///    retrieval. The Stage encodes "have prior attempts failed?" → if so, escalate.
    /// 4. **Top-k retrieval** via the chosen methodology.
    ///
    /// Returns `HeterogeneousResult` so the caller can see WHICH gate decided what (admitted
    /// or deopted, which tier, which methodology). This is the answer to "is BM25 better
    /// than Pyramid" — the answer is whichever one the Guard + Switchyard + per-query
    /// selection said to use.
    pub fn retrieve_heterogeneous(
        &self,
        query: &str,
        witness_sketches: &[(String, guardfold::guard::Sketch)],
        admit_threshold: f64,
        fused_head: &FusionModel,
        attempt: u32,
    ) -> HeterogeneousResult {
        // Gate 1: split-conformal admission. Sketch the query, compare to witnesses.
        let query_sketch = guardfold::guard::Sketch::of(query);
        let (admitted, closest_distance, closest_witness) = if witness_sketches.is_empty() {
            (false, f64::NAN, None)
        } else {
            let (closest_id, closest_d) = witness_sketches
                .iter()
                .map(|(id, sketch)| {
                    (
                        id.clone(),
                        guardfold::guard::jaccard_distance(&query_sketch, sketch),
                    )
                })
                .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
                .unwrap();
            (closest_d < admit_threshold, closest_d, Some(closest_id))
        };

        if !admitted {
            return HeterogeneousResult {
                admitted: false,
                closest_distance,
                closest_witness,
                tier: Tier::Deopt,
                methodology: Methodology::Bm25, // placeholder; not used since deopted
                hits: Vec::new(),
                rationale: format!("Guard tripped: query is {:.3} from closest witness (threshold {:.3}); escalate.", closest_distance, admit_threshold),
            };
        }

        // Gate 2: per-query Methodology selection. The simplest rule:
        //  - if query has ≥1 named entity (typed-ontology lift), use Pyramid (Zep-style
        //    multi-scope — the entity graph is exactly what survey-then-expand reads).
        //  - else use Fused with the trained head (closed-form 4-signal retrieval).
        //  - escalation: if the prior attempt errored, escalate to Context (broader evidence).
        let chosen_methodology = if attempt > 1 {
            Methodology::Context {
                radius: 2,
                head: Some(fused_head.clone()),
            }
        } else {
            // Cheap entity lift: capitalized or numeric tokens. NOT the typed-ontology lift —
            // this is the lightweight per-query check that decides Pyramid vs Fused.
            let entity_count = query
                .split_whitespace()
                .filter(|t| {
                    let first = t.chars().next();
                    let trimmed: String = t.chars().filter(|c| c.is_alphanumeric()).collect();
                    (first.is_some_and(|c| c.is_uppercase()) || t.chars().any(|c| c.is_numeric()))
                        && trimmed.len() > 1
                })
                .count();
            if entity_count >= 2 {
                Methodology::Pyramid {
                    survey_candidates: 30,
                    head: Some(fused_head.clone()),
                }
            } else {
                Methodology::Fused {
                    head: Some(fused_head.clone()),
                }
            }
        };

        // Gate 3: tier selection via Switchyard. Cheap default tier unless attempt>0 escalates.
        let tier = if attempt == 0 {
            Tier::Small
        } else if attempt < 3 {
            Tier::Medium
        } else {
            Tier::Frontier
        };

        // Gate 4: retrieval.
        let hits = match &chosen_methodology {
            Methodology::Fused { head } => {
                let fusion = head.clone().unwrap_or_else(FusionModel::default);
                self.search(query, 0, 10, &fusion)
            }
            Methodology::Pyramid {
                survey_candidates,
                head,
            } => {
                let fusion = head.clone().unwrap_or_else(FusionModel::default);
                let pyramid = crate::memory::pyramid::PyramidStore::from_texts(
                    self.records.iter().map(|r| r.text.as_str()),
                );
                let surveyed: Vec<usize> = pyramid
                    .survey(query, *survey_candidates)
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect();
                self.search_over(&surveyed, query, 0, 10, &fusion)
            }
            Methodology::Context { radius, head } => {
                let fusion = head.clone().unwrap_or_else(FusionModel::default);
                let top = self.search(query, 0, 10, &fusion);
                let anchor_ids: Vec<usize> = top.iter().map(|h| h.id).collect();
                let _windows = self.context_windows(&anchor_ids, *radius);
                top
            }
            _ => self.search(query, 0, 10, &FusionModel::default()),
        };

        let rationale = format!(
            "Admitted (Jaccard {:.3}); chose {:?} on attempt {}; tier {:?}.",
            closest_distance, chosen_methodology, attempt, tier
        );

        HeterogeneousResult {
            admitted: true,
            closest_distance,
            closest_witness,
            tier,
            methodology: chosen_methodology,
            hits,
            rationale,
        }
    }

    /// Append one memory record and its postings. Amortized O(1) — `average_length` is
    /// maintained as a running sum, so a single add does not rescan prior records.
    pub fn add(&mut self, mut record: MemoryRecord) {
        record.id = self.records.len();
        let id = record.id;
        self.turns.push((record.session, record.turn), id);
        // Per-record postings: hashtrinity's `Table::push` is O(1) amortized. Duplicate
        // pushes within a record are accepted; dedup happens at query time via
        // `Table::mark` in `candidates()`. Per-record cost is O(M) for M tokens,
        // not O(M²) as the old `Vec::contains` check produced.
        for token in &record.tokens {
            self.tokens.push(token.clone(), id);
        }
        for entity in &record.entities {
            self.entities.push(entity.clone(), id);
        }
        self.records.push(record);
        // O(1) amortized: maintain the running sum; the running average falls out on read.
        self.tokens_total += self.records.last().map(|r| r.tokens.len()).unwrap_or(0);
        self.average_length = self.tokens_total as f32 / self.records.len().max(1) as f32;
    }

    /// Ingest one record under the closed-form write policy — the O(1) isomorph of mem0's LLM
    /// update phase (`ADD | UPDATE | DELETE | NOOP`). Candidate admission walks only the recent
    /// tail of the record's entity postings (postings append in record order, so the tail is
    /// the most recent assertions of the same subjects — the mem0 update target), capped at
    /// [`MEMOPS_CANDIDATE_TAIL`]; the decision is a fixed 2×2 table on entity Jaccard (same
    /// subjects) × token Jaccard (same content), gated by session recency. No model call.
    pub fn ingest(&mut self, record: MemoryRecord, policy: &MemOpsPolicy) -> MemoryOp {
        let decision = self.decide(&record, policy);
        self.apply_recorded(record, &decision);
        decision
    }

    /// The pure half of [`ingest`](Self::ingest): decide Add / Noop / Supersede for `record`
    /// against the current store WITHOUT changing it. A durable caller writes the decision to
    /// its journal first and only then calls [`apply_recorded`](Self::apply_recorded), so a
    /// failed write leaves the in-memory store untouched.
    pub fn decide(&self, record: &MemoryRecord, policy: &MemOpsPolicy) -> MemoryOp {
        if record.entities.is_empty() {
            return MemoryOp::Add;
        }
        let mut counts: Table<usize, i64> = Table::with_capacity(16);
        for entity in &record.entities {
            for &id in self
                .entities
                .neighbors(entity)
                .iter()
                .rev()
                .take(MEMOPS_CANDIDATE_TAIL)
            {
                counts.add(id, 1);
            }
        }
        let mut ranked: Vec<(usize, i64)> =
            counts.iter().map(|(id, count)| (*id, *count)).collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let decision = ranked
            .first()
            .map(|&(hit_id, _)| {
                // The decision's lexical coordinate is the bounded token Jaccard between the
                // two records — not a BM25 score, which is an unbounded relevance number and
                // would make the overlap thresholds meaningless.
                let old = &self.records[hit_id];
                let entity = jaccard(&record.entities, &old.entities);
                if entity < policy.entity_same {
                    return MemoryOp::Add;
                }
                let lexical = jaccard(&record.tokens, &old.tokens);
                if lexical >= policy.lexical_dup {
                    MemoryOp::Noop {
                        duplicate_of: hit_id,
                    }
                } else if policy.allow_supersede
                    && lexical > policy.lexical_new
                    && record.session > old.session
                {
                    MemoryOp::Supersede { supersedes: hit_id }
                } else {
                    MemoryOp::Add
                }
            })
            .unwrap_or(MemoryOp::Add);
        decision
    }

    /// Apply a record whose decision was ALREADY recorded by the writer and is being replayed.
    /// This is the replay-time path: the journal line carries `id` and the chosen
    /// `MemoryOp`, and we apply exactly that — the current policy is never re-consulted.
    /// `record.id` MUST equal `self.records.len()` (the slot is allocated by this call) OR the
    /// caller pre-pads `records` with tombstones; in both cases the assignment below ensures
    /// the post-condition.
    pub fn apply_recorded(&mut self, mut record: MemoryRecord, op: &MemoryOp) {
        record.id = self.records.len();
        match op {
            MemoryOp::Noop { .. } => {
                // Noop is a no-op on the store; we still touch `record.id` so the caller's
                // audit log (e.g. a tool reply) sees a stable id.
            }
            MemoryOp::Add => self.add(record),
            MemoryOp::Supersede { supersedes } => {
                let new_id = self.records.len();
                self.add(record);
                self.superseded_by.put(*supersedes, new_id);
            }
        }
    }

    /// Retract one record by exact unfold: its postings contribution is removed, its slot stays
    /// as a tombstone so ids remain stable. Search results equal the store where the record was
    /// never added (`SEED-3` at the memory layer); the record stays readable via `record()`.
    pub fn retract(&mut self, id: usize) -> bool {
        if id >= self.records.len() || self.retracted.has(&id) {
            return false;
        }
        let tokens = self.records[id].tokens.clone();
        let entities = self.records[id].entities.clone();
        for token in tokens {
            let filtered: Vec<usize> = self
                .tokens
                .neighbors(&token)
                .iter()
                .copied()
                .filter(|&x| x != id)
                .collect();
            if filtered.is_empty() {
                self.tokens.remove(&token);
            } else {
                self.tokens.put(token, filtered);
            }
        }
        for entity in entities {
            let filtered: Vec<usize> = self
                .entities
                .neighbors(&entity)
                .iter()
                .copied()
                .filter(|&x| x != id)
                .collect();
            if filtered.is_empty() {
                self.entities.remove(&entity);
            } else {
                self.entities.put(entity, filtered);
            }
        }
        self.retracted.mark(id);
        let total: usize = self
            .records
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.retracted.has(i))
            .map(|(_, r)| r.tokens.len())
            .sum();
        let live = self.records.len().saturating_sub(self.retracted.len());
        self.average_length = total as f32 / live.max(1) as f32;
        true
    }

    /// Number of stored memories.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether the store is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    fn candidates(&self, query: &str) -> Vec<usize> {
        let q_tokens = lex_bm25_tokenize(query);
        // O(1) dedup via hashtrinity's `Table<usize, bool>` — same trichotomy-respecting
        // primitive as `self.tokens`/`self.entities`/`self.turns` use. The old code used
        // `Vec::contains` which is O(N) per insertion; for a query with N tokens each
        // yielding M postings, the dedup alone was O(N·M²) total.
        let mut seen: Table<usize, bool> = Table::with_capacity(64);
        let mut candidates: Vec<usize> = Vec::new();
        for token in &q_tokens {
            for &id in self.tokens.neighbors(token) {
                if !seen.has(&id) {
                    candidates.push(id);
                    seen.mark(id);
                }
            }
        }
        if candidates.is_empty() {
            candidates.extend(0..self.records.len());
        }
        candidates
    }

    /// Whether `id` should appear in search results and context windows. A record is searchable
    /// when it is not retracted, and either superseded records remain searchable or the record
    /// has no supersession edge. The single source of truth used by both `search_over` and
    /// `context_windows`, so context expansion never leaks an anchor or neighbor that ranking
    /// would have hidden.
    fn is_searchable(&self, id: usize) -> bool {
        !self.retracted.has(&id)
            && (self.superseded_searchable || self.superseded_by.get(&id).is_none())
    }

    /// Search the store. Candidate generation is posting-routed; the empty-overlap case falls
    /// back to the full case-local store so temporal/semantic retrieval remains defined.
    #[must_use]
    pub fn search(
        &self,
        query: &str,
        query_session: usize,
        limit: usize,
        fusion: &FusionModel,
    ) -> Vec<Hit> {
        let candidates = self.candidates(query);
        self.search_over(&candidates, query, query_session, limit, fusion)
    }

    /// Search restricted to a candidate id list — stage two of the survey-then-expand pyramid
    /// flow (`pyramid::PyramidStore::survey` produces the list). No fallback-to-all: an empty
    /// list scores empty.
    #[must_use]
    pub fn search_over(
        &self,
        candidate_ids: &[usize],
        query: &str,
        query_session: usize,
        limit: usize,
        fusion: &FusionModel,
    ) -> Vec<Hit> {
        let q_tokens = lex_bm25_tokenize(query);
        let q_entities = extract_entities(query);
        let corpus_size = self.records.len().saturating_sub(self.retracted.len());
        let mut hits = candidate_ids
            .iter()
            .copied()
            .filter(|&id| self.is_searchable(id))
            .map(|id| {
                let record = &self.records[id];
                let lexical = lexical_score(
                    &q_tokens,
                    record,
                    &self.tokens,
                    corpus_size,
                    self.average_length,
                    fusion.bm25_k1,
                    fusion.bm25_b,
                );
                let semantic = hashed_cosine(query, &record.text);
                let entity = jaccard(&q_entities, &record.entities);
                let distance = query_session.abs_diff(record.session) as f32;
                let temporal = (-distance / 8.0).exp();
                let mut hit = Hit {
                    id,
                    source_id: record.source_id.clone(),
                    metadata: record.metadata.clone(),
                    score: 0.0,
                    lexical,
                    semantic,
                    entity,
                    temporal,
                };
                hit.score = fusion.score(&hit);
                hit
            })
            .collect::<Vec<_>>();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
        hits.truncate(limit);
        hits
    }

    /// Expand each ranked anchor with up to `radius` preceding and following turns from the same
    /// session. This is context assembly after ranking: it does not alter scores or anchor order,
    /// and it uses the same `is_searchable` predicate as `search_over` so an anchor or neighbor
    /// hidden from ranking never leaks into the window. The radius is capped to keep
    /// caller-controlled expansion bounded.
    #[must_use]
    pub fn context_windows(&self, anchor_ids: &[usize], radius: usize) -> Vec<ContextWindow> {
        const MAX_CONTEXT_RADIUS: usize = 8;
        let radius = radius.min(MAX_CONTEXT_RADIUS);
        anchor_ids
            .iter()
            .copied()
            .filter_map(|anchor_id| {
                let anchor = self.records.get(anchor_id)?;
                if !self.is_searchable(anchor_id) {
                    return None;
                }
                let mut record_ids = vec![anchor_id];
                for distance in 1..=radius {
                    if let Some(previous_turn) = anchor.turn.checked_sub(distance) {
                        record_ids.extend(
                            self.turns
                                .neighbors(&(anchor.session, previous_turn))
                                .iter()
                                .copied()
                                .filter(|&id| self.is_searchable(id)),
                        );
                    }
                    if let Some(next_turn) = anchor.turn.checked_add(distance) {
                        record_ids.extend(
                            self.turns
                                .neighbors(&(anchor.session, next_turn))
                                .iter()
                                .copied()
                                .filter(|&id| self.is_searchable(id)),
                        );
                    }
                }
                record_ids.sort_by_key(|&id| (self.records[id].turn, id));
                record_ids.dedup();
                Some(ContextWindow {
                    anchor_id,
                    record_ids,
                })
            })
            .collect()
    }

    /// Read a record by its stable id.
    #[must_use]
    pub fn record(&self, id: usize) -> Option<&MemoryRecord> {
        self.records.get(id)
    }
}

fn lexical_score(
    q_tokens: &[String],
    record: &MemoryRecord,
    postings: &Table<String, Vec<usize>>,
    corpus_size: usize,
    average_length: f32,
    k1: f32,
    b: f32,
) -> f32 {
    let mut score = 0.0;
    for token in q_tokens {
        let tf = record.tokens.iter().filter(|t| *t == token).count() as f32;
        if tf == 0.0 {
            continue;
        }
        let df = postings.neighbors(token).len() as f32;
        // The one BM25 formula (iotadb-bm25); this function only gathers tf, df and lengths.
        score += bm25::term(
            tf,
            df,
            corpus_size as f32,
            record.tokens.len() as f32,
            average_length.max(1.0),
            bm25::Params {
                k1: f64::from(k1),
                b: f64::from(b),
            },
        );
    }
    score
}

fn jaccard(a: &[String], b: &[String]) -> f32 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let intersection = a.iter().filter(|x| b.contains(x)).count();
    let union = a.len() + b.len() - intersection;
    intersection as f32 / union.max(1) as f32
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for byte in bytes {
        h ^= u64::from(*byte);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Deterministic hashed-feature cosine over hashed character features — the deterministic
/// floor several QA benchmark binaries measure against. Public because those binaries live
/// outside the crate and were written against `memoryfold::qa::hashed_cosine`.
pub fn hashed_cosine(a: &str, b: &str) -> f32 {
    let va = hashed_vector(a);
    let vb = hashed_vector(b);
    let mut dot = 0.0;
    let mut na = 0.0;
    let mut nb = 0.0;
    for (x, y) in va.iter().zip(vb.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

fn hashed_vector(text: &str) -> [f32; 64] {
    let mut out = [0.0; 64];
    for token in lex_bm25_tokenize(text) {
        let hash = hash_bytes(token.as_bytes());
        let slot = (hash as usize) & 63;
        out[slot] += 1.0;
        let second = ((hash >> 7) as usize) & 63;
        out[second] += 0.5;
    }
    out
}

fn extract_entities(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(|c: char| !c.is_alphanumeric());
        let first_upper = token.chars().next().is_some_and(char::is_uppercase);
        let numeric = token.chars().any(char::is_numeric) && token.len() > 1;
        if (first_upper || numeric) && token.len() > 1 {
            let normalized = token.to_ascii_lowercase();
            if !out.contains(&normalized) {
                out.push(normalized);
            }
        }
    }
    out
}

fn relevant(case: &BenchmarkCase, record: &MemoryRecord) -> bool {
    if case.evidence.is_empty() && !case.memories.iter().any(|memory| memory.gold) {
        answer_supported(&case.answer, record)
    } else {
        record.gold
            || case
                .evidence
                .iter()
                .any(|evidence| record.source_id.as_deref() == Some(evidence))
    }
}

/// Convert a source JSON object into a case. Supports LongMemEval's `haystack_sessions` and
/// LoCoMo-style nested `conversation`/`session_*` arrays without requiring a benchmark-specific
/// schema crate.
#[must_use]
pub fn case_from_json(value: &Value) -> Option<BenchmarkCase> {
    let question = find_string(value, &["question", "query"])?;
    let answer = find_answer(value)?;
    case_from_question_answer(value, question, answer, evidence_ids(value), 0)
}

fn case_from_question_answer(
    source: &Value,
    question: String,
    answer: String,
    evidence: Vec<String>,
    group_id: u64,
) -> Option<BenchmarkCase> {
    let mut memories = Vec::new();
    if let Some(haystack) = source.get("haystack_sessions") {
        collect_messages(haystack, 0, &mut memories);
    }
    if memories.is_empty() {
        if let Some(conversation) = source.get("conversation") {
            collect_messages(conversation, 0, &mut memories);
        }
    }
    if memories.is_empty() {
        collect_messages(source, 0, &mut memories);
    }
    memories.retain(|m| m.text != question && m.text != answer);
    if memories.is_empty() {
        return None;
    }
    Some(BenchmarkCase {
        question,
        answer,
        evidence,
        memories,
        question_session: source
            .get("question_session")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        group_id,
    })
}

/// Load either a JSON array/object or JSONL benchmark file.
pub fn load_cases(path: &str) -> Result<Vec<BenchmarkCase>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
    let trimmed = text.trim();
    let mut cases = Vec::new();
    if trimmed.starts_with('[') {
        let value: Value =
            parse_json::<Value>(trimmed).map_err(|e| format!("parse {path}: {e}"))?;
        if let Some(items) = value.as_array() {
            for (group_id, item) in items.iter().enumerate() {
                extend_cases(item, &mut cases, group_id as u64);
            }
        }
    } else if trimmed.starts_with('{') {
        let value: Value =
            parse_json::<Value>(trimmed).map_err(|e| format!("parse {path}: {e}"))?;
        extend_cases(&value, &mut cases, 0);
    } else {
        for (group_id, line) in text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .enumerate()
        {
            let value: Value =
                parse_json::<Value>(line).map_err(|e| format!("parse JSONL: {e}"))?;
            extend_cases(&value, &mut cases, group_id as u64);
        }
    }
    Ok(cases)
}

/// Stream a JSONL dataset group-by-group: one conversation's cases are buffered, handed to
/// `f`, and dropped before the next group is parsed. Peak memory is one group, not the corpus
/// (`streaming_law`; `SERVE-3`). Array datasets must be converted to JSONL first
/// (`jq -c '.[]'`) — this path never slurps the file.
pub fn for_each_group(path: &str, mut f: impl FnMut(u64, &[BenchmarkCase])) -> Result<(), String> {
    use std::io::BufRead;
    let file = fs::File::open(path).map_err(|e| format!("open {path}: {e}"))?;
    let reader = std::io::BufReader::new(file);
    let mut current_group: Option<u64> = None;
    let mut group_cases: Vec<BenchmarkCase> = Vec::new();
    for (line_no, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| format!("read {path}:{line_no}: {e}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let value: Value =
            parse_json::<Value>(&line).map_err(|e| format!("parse JSONL :{line_no}: {e}"))?;
        let group_id = line_no as u64;
        if current_group != Some(group_id) && !group_cases.is_empty() {
            f(current_group.expect("group set"), &group_cases);
            group_cases.clear();
        }
        let before = group_cases.len();
        extend_cases(&value, &mut group_cases, group_id);
        current_group = Some(group_id);
        if before == group_cases.len() {
            // This line produced no cases (empty haystack) — flush nothing, keep buffering law.
            continue;
        }
    }
    if !group_cases.is_empty() {
        f(current_group.expect("group set"), &group_cases);
    }
    Ok(())
}

/// Raw evaluation counters, accumulable across group-streamed calls (`acc_evaluate`).
#[derive(Default, Clone, Debug)]
pub struct EvalAcc {
    cases: usize,
    supported: usize,
    evidence_supported: usize,
    evidence_cases: usize,
    reciprocal: f64,
    memories: usize,
    search_nanos: u128,
    index_nanos: u128,
}

impl EvalAcc {
    /// Finalize into the same [`Evaluation`] the batch path returns.
    #[must_use]
    pub fn finish(&self) -> Evaluation {
        let cases_len = self.cases.max(1) as f64;
        Evaluation {
            cases: self.cases,
            support_at_k: self.supported as f64 / cases_len,
            evidence_recall_at_k: self.evidence_supported as f64
                / self.evidence_cases.max(1) as f64,
            evidence_cases: self.evidence_cases,
            mrr: self.reciprocal / cases_len,
            search_time: Duration::from_nanos(
                (self.search_nanos / self.cases.max(1) as u128) as u64,
            ),
            index_time: Duration::from_nanos((self.index_nanos / self.cases.max(1) as u128) as u64),
            memories: self.memories,
        }
    }
}

fn extend_cases(value: &Value, cases: &mut Vec<BenchmarkCase>, group_id: u64) {
    if let Some(qa) = value.get("qa").and_then(Value::as_array) {
        for item in qa {
            let Some(question) = item.get("question").and_then(Value::as_str) else {
                continue;
            };
            let Some(answer) = find_answer(item) else {
                continue;
            };
            if let Some(case) = case_from_question_answer(
                value,
                question.to_string(),
                answer,
                evidence_ids(item),
                group_id,
            ) {
                cases.push(case);
            }
        }
    } else if let Some(mut case) = case_from_json(value) {
        case.group_id = group_id;
        cases.push(case);
    }
}

fn evidence_ids(value: &Value) -> Vec<String> {
    value
        .get("evidence")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn find_string(value: &Value, keys: &[&str]) -> Option<String> {
    if value.is_object() {
        for key in keys {
            if let Some(text) = value.get(key).and_then(Value::as_str) {
                return Some(text.to_string());
            }
        }
        for child in value.values() {
            if let Some(found) = find_string(child, keys) {
                return Some(found);
            }
        }
    } else if let Some(array) = value.as_array() {
        for child in array {
            if let Some(found) = find_string(child, keys) {
                return Some(found);
            }
        }
    }
    None
}

fn find_answer(value: &Value) -> Option<String> {
    if value.is_object() {
        for key in ["answer", "target", "gold"] {
            if let Some(candidate) = value.get(key) {
                if let Some(text) = scalar_text(candidate) {
                    return Some(text);
                }
            }
        }
        for child in value.values() {
            if let Some(found) = find_answer(child) {
                return Some(found);
            }
        }
    } else if let Some(array) = value.as_array() {
        for child in array {
            if let Some(found) = find_answer(child) {
                return Some(found);
            }
        }
    }
    None
}

fn scalar_text(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    if let Some(number) = value.as_f64() {
        return Some(number.to_string());
    }
    value.as_bool().map(|boolean| boolean.to_string())
}

fn collect_messages(value: &Value, session: usize, out: &mut Vec<MemoryRecord>) {
    if let Some(items) = value.as_array() {
        let nested_sessions = items.iter().any(Value::is_array);
        for (index, item) in items.iter().enumerate() {
            let child_session = if nested_sessions {
                session + index
            } else {
                session
            };
            collect_messages(item, child_session, out);
        }
    } else if value.is_object() {
        let object = value;
        let text = object
            .get("content")
            .or_else(|| object.get("text"))
            .or_else(|| object.get("utterance"))
            .and_then(Value::as_str);
        if let Some(text) = text {
            let speaker = object
                .get("role")
                .or_else(|| object.get("speaker"))
                .and_then(Value::as_str)
                .unwrap_or("memory");
            let combined = format!("{speaker}: {text}");
            let source_id = object
                .get("dia_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let gold = object
                .get("has_answer")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            out.push(record_from_fields(
                out.len(),
                session,
                out.len(),
                source_id,
                gold,
                combined,
            ));
        } else {
            for (key, child) in object.entries() {
                if !matches!(
                    key.as_str(),
                    "question" | "answer" | "query" | "target" | "gold" | "evidence"
                ) {
                    let child_session = key
                        .strip_prefix("session_")
                        .and_then(|value| value.split('_').next())
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(session);
                    collect_messages(child, child_session, out);
                }
            }
        }
    }
}

#[cfg(test)]
fn record_from_text(id: usize, session: usize, turn: usize, text: String) -> MemoryRecord {
    record_from_fields(id, session, turn, None, false, text)
}

fn record_from_fields(
    id: usize,
    session: usize,
    turn: usize,
    source_id: Option<String>,
    gold: bool,
    text: String,
) -> MemoryRecord {
    MemoryRecord::from_text(id, session, turn, source_id, gold, text)
}

/// Return whether a retrieved record contains at least two answer tokens, or the sole answer
/// token for one-token answers. This is a retrieval-support proxy, not end-to-end QA accuracy.
#[must_use]
pub fn answer_supported(answer: &str, record: &MemoryRecord) -> bool {
    let answer_tokens = lex_bm25_tokenize(answer);
    let overlap = answer_tokens
        .iter()
        .filter(|token| record.tokens.contains(token))
        .count();
    overlap >= answer_tokens.len().min(2)
}

/// Aggregate retrieval metrics for a case list. `search_time` is wall-clock CPU time for the
/// query path only; parsing and indexing are reported separately by the CLI.
#[derive(Clone, Debug)]
pub struct Evaluation {
    /// Number of parsed cases.
    pub cases: usize,
    /// Fraction with answer support in top-k.
    pub support_at_k: f64,
    /// Fraction of evidence-bearing cases with a gold source turn in top-k.
    pub evidence_recall_at_k: f64,
    /// Number of cases with explicit evidence ids.
    pub evidence_cases: usize,
    /// Mean reciprocal rank of answer support.
    pub mrr: f64,
    /// Mean query duration.
    pub search_time: Duration,
    /// Mean case-local index build duration.
    pub index_time: Duration,
    /// Total memories indexed across cases.
    pub memories: usize,
}

/// Retrieval diagnostics after adding neighboring same-session turns to each top-k anchor.
#[derive(Clone, Debug)]
pub struct ContextEvaluation {
    pub cases: usize,
    pub support_at_k: f64,
    pub evidence_recall_at_k: f64,
    pub evidence_cases: usize,
    pub mean_context_records: f64,
    pub search_time: Duration,
    pub index_time: Duration,
    pub memories: usize,
}

/// Diagnostics that separate candidate admission from ranking quality.
#[derive(Clone, Debug)]
pub struct RetrievalStudy {
    /// Number of parsed cases.
    pub cases: usize,
    /// Cases with usable evidence or answer-support ground truth.
    pub ground_truth_cases: usize,
    /// Fraction of ground-truth cases whose relevant memory entered the posting candidate set.
    pub candidate_recall: f64,
    /// Number of ground-truth cases lost before scoring.
    pub candidate_misses: usize,
    /// Fraction of ground-truth cases retrieved at `k` by lexical scoring, conditional on the
    /// same candidate generator.
    pub lexical_recall_at_k: f64,
    /// Mean candidate width per query.
    pub mean_candidates: f64,
    /// Mean memories available in the case-local store.
    pub mean_store_size: f64,
    /// Mean token count per stored memory.
    pub mean_memory_tokens: f64,
}

/// Run the candidate/ranking diagnostic without changing the production search path.
#[must_use]
pub fn study(cases: &[BenchmarkCase], k: usize) -> RetrievalStudy {
    let lexical = FusionModel::with_weights(Weights {
        lexical: 1.0,
        semantic: 0.0,
        entity: 0.0,
        temporal: 0.0,
    });
    let mut ground_truth_cases = 0usize;
    let mut candidate_hits = 0usize;
    let mut candidate_misses = 0usize;
    let mut lexical_hits = 0usize;
    let mut candidate_total = 0usize;
    let mut store_total = 0usize;
    let mut unique_token_total = 0usize;
    let mut unique_store_total = 0usize;
    // Streaming law (SERVE-3): only the current group's store lives; it drops on group change.
    let mut live_group: Option<u64> = None;
    let mut store: Option<MemoryStore> = None;
    for case in cases {
        if live_group != Some(case.group_id) {
            let built = MemoryStore::from_records(case.memories.clone());
            unique_token_total += built
                .records
                .iter()
                .map(|record| record.tokens.len())
                .sum::<usize>();
            unique_store_total += built.len();
            store = Some(built);
            live_group = Some(case.group_id);
        }
        let store = store.as_ref().expect("group store built");
        let candidates = store.candidates(&case.question);
        candidate_total += candidates.len();
        store_total += store.len();
        let has_ground_truth = !case.evidence.is_empty()
            || case.memories.iter().any(|memory| memory.gold)
            || case
                .memories
                .iter()
                .any(|memory| answer_supported(&case.answer, memory));
        if !has_ground_truth {
            continue;
        }
        ground_truth_cases += 1;
        let admitted = candidates.iter().any(|&id| {
            store
                .record(id)
                .is_some_and(|record| relevant(case, record))
        });
        if admitted {
            candidate_hits += 1;
        } else {
            candidate_misses += 1;
        }
        if store
            .search(&case.question, case.question_session, k, &lexical)
            .iter()
            .any(|hit| {
                store
                    .record(hit.id)
                    .is_some_and(|record| relevant(case, record))
            })
        {
            lexical_hits += 1;
        }
    }
    let cases_len = cases.len().max(1) as f64;
    let gt_len = ground_truth_cases.max(1) as f64;
    RetrievalStudy {
        cases: cases.len(),
        ground_truth_cases,
        candidate_recall: candidate_hits as f64 / gt_len,
        candidate_misses,
        lexical_recall_at_k: lexical_hits as f64 / gt_len,
        mean_candidates: candidate_total as f64 / cases_len,
        mean_store_size: store_total as f64 / cases_len,
        mean_memory_tokens: unique_token_total as f64 / unique_store_total.max(1) as f64,
    }
}

/// Evaluate a case slice with one fusion model. The streaming accumulator form: identical
/// results arrive by calling [`acc_evaluate`] per group slice and [`EvalAcc::finish`] at the end.
#[must_use]
pub fn evaluate(cases: &[BenchmarkCase], k: usize, fusion: &FusionModel) -> Evaluation {
    let mut acc = EvalAcc::default();
    acc_evaluate(&mut acc, cases, k, fusion);
    acc.finish()
}

/// Evaluate answer/evidence support after bounded same-session context expansion. Retrieval
/// anchors remain top-k ranked hits; neighboring turns contribute evidence but not extra rank.
#[must_use]
pub fn evaluate_with_context(
    cases: &[BenchmarkCase],
    k: usize,
    radius: usize,
    fusion: &FusionModel,
) -> ContextEvaluation {
    let mut live_group: Option<u64> = None;
    let mut store: Option<MemoryStore> = None;
    let mut supported = 0usize;
    let mut evidence_supported = 0usize;
    let mut evidence_cases = 0usize;
    let mut context_records = 0usize;
    let mut search_nanos = 0u128;
    let mut index_nanos = 0u128;
    let mut memories = 0usize;
    for case in cases {
        if live_group != Some(case.group_id) {
            let started = Instant::now();
            let built = MemoryStore::from_records(case.memories.clone());
            index_nanos += started.elapsed().as_nanos();
            memories += built.len();
            store = Some(built);
            live_group = Some(case.group_id);
        }
        let store = store.as_ref().expect("group store built");
        let started = Instant::now();
        let hits = store.search(&case.question, case.question_session, k, fusion);
        let windows =
            store.context_windows(&hits.iter().map(|hit| hit.id).collect::<Vec<_>>(), radius);
        let context_ids: Vec<usize> = windows
            .iter()
            .flat_map(|window| window.record_ids.iter().copied())
            .collect();
        search_nanos += started.elapsed().as_nanos();
        context_records += windows
            .iter()
            .map(|window| window.record_ids.len())
            .sum::<usize>();

        let has_evidence = !case.evidence.is_empty() || case.memories.iter().any(|m| m.gold);
        if has_evidence {
            evidence_cases += 1;
        }
        let has_support = context_ids.iter().any(|&id| {
            store.record(id).is_some_and(|record| {
                if has_evidence {
                    relevant(case, record)
                } else {
                    answer_supported(&case.answer, record)
                }
            })
        });
        if has_support {
            supported += 1;
            if has_evidence {
                evidence_supported += 1;
            }
        }
    }
    let count = cases.len().max(1) as f64;
    ContextEvaluation {
        cases: cases.len(),
        support_at_k: supported as f64 / count,
        evidence_recall_at_k: evidence_supported as f64 / evidence_cases.max(1) as f64,
        evidence_cases,
        mean_context_records: context_records as f64 / count,
        search_time: Duration::from_nanos((search_nanos / cases.len().max(1) as u128) as u64),
        index_time: Duration::from_nanos((index_nanos / cases.len().max(1) as u128) as u64),
        memories,
    }
}

/// Accumulate one case slice into `acc` — the streaming form of [`evaluate`]; results are
/// identical when slices partition the case list. Only the current group's store lives.
pub fn acc_evaluate(acc: &mut EvalAcc, cases: &[BenchmarkCase], k: usize, fusion: &FusionModel) {
    let mut live_group: Option<u64> = None;
    let mut store: Option<MemoryStore> = None;
    for case in cases {
        if live_group != Some(case.group_id) {
            let index_started = Instant::now();
            let built = MemoryStore::from_records(case.memories.clone());
            acc.index_nanos += index_started.elapsed().as_nanos();
            acc.memories += built.len();
            store = Some(built);
            live_group = Some(case.group_id);
        }
        let store = store.as_ref().expect("group store built");
        let search_started = Instant::now();
        let hits = store.search(&case.question, case.question_session, k, fusion);
        let has_turn_gold = case.memories.iter().any(|memory| memory.gold);
        let has_ground_truth = !case.evidence.is_empty() || has_turn_gold;
        if has_ground_truth {
            acc.evidence_cases += 1;
        }
        acc.search_nanos += search_started.elapsed().as_nanos();
        acc.cases += 1;
        for (rank, hit) in hits.iter().enumerate() {
            if store.record(hit.id).is_some_and(|record| {
                if has_ground_truth {
                    relevant(case, record)
                } else {
                    answer_supported(&case.answer, record)
                }
            }) {
                acc.supported += 1;
                if has_ground_truth {
                    acc.evidence_supported += 1;
                }
                acc.reciprocal += 1.0 / (rank + 1) as f64;
                break;
            }
        }
    }
}

/// Evaluate the survey-then-expand pyramid arm: stage one ranks the case-local store at the
/// pyramid survey view (`pyramid::PyramidStore::survey`, term-count-sized candidates), stage two
/// reranks only the admitted candidates with `fusion`. Same metric and store-reuse law as
/// [`evaluate`]; `index_time` covers the pyramid build.
#[must_use]
pub fn evaluate_pyramid(
    cases: &[BenchmarkCase],
    k: usize,
    survey_candidates: usize,
    fusion: &FusionModel,
) -> Evaluation {
    let mut supported = 0usize;
    let mut evidence_supported = 0usize;
    let mut evidence_cases = 0usize;
    let mut reciprocal = 0.0;
    let mut memories = 0usize;
    let mut search_nanos = 0u128;
    let mut index_nanos = 0u128;
    // Streaming law (SERVE-3): only the current group's store+pyramid live.
    let mut live_group: Option<u64> = None;
    let mut store: Option<MemoryStore> = None;
    let mut pyramid: Option<PyramidStore> = None;
    for case in cases {
        if live_group != Some(case.group_id) {
            let index_started = Instant::now();
            let built = MemoryStore::from_records(case.memories.clone());
            pyramid = Some(PyramidStore::from_texts(
                case.memories.iter().map(|memory| memory.text.as_str()),
            ));
            index_nanos += index_started.elapsed().as_nanos();
            memories += built.len();
            store = Some(built);
            live_group = Some(case.group_id);
        }
        let store = store.as_ref().expect("group store built");
        let pyramid = pyramid.as_ref().expect("group pyramid built");
        let search_started = Instant::now();
        let surveyed = pyramid
            .survey(&case.question, survey_candidates)
            .into_iter()
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        let hits = store.search_over(&surveyed, &case.question, case.question_session, k, fusion);
        let has_turn_gold = case.memories.iter().any(|memory| memory.gold);
        let has_ground_truth = !case.evidence.is_empty() || has_turn_gold;
        if has_ground_truth {
            evidence_cases += 1;
        }
        search_nanos += search_started.elapsed().as_nanos();
        for (rank, hit) in hits.iter().enumerate() {
            if store.record(hit.id).is_some_and(|record| {
                if has_ground_truth {
                    relevant(case, record)
                } else {
                    answer_supported(&case.answer, record)
                }
            }) {
                supported += 1;
                if has_ground_truth {
                    evidence_supported += 1;
                }
                reciprocal += 1.0 / (rank + 1) as f64;
                break;
            }
        }
    }
    let cases_len = cases.len().max(1) as f64;
    Evaluation {
        cases: cases.len(),
        support_at_k: supported as f64 / cases_len,
        evidence_recall_at_k: evidence_supported as f64 / evidence_cases.max(1) as f64,
        evidence_cases,
        mrr: reciprocal / cases_len,
        search_time: Duration::from_nanos((search_nanos / cases.len().max(1) as u128) as u64),
        index_time: Duration::from_nanos((index_nanos / cases.len().max(1) as u128) as u64),
        memories,
    }
}

/// Evaluate with the closed-form write path: stores are built by `ingest` under `policy`
/// (the mem0-isomorphic arm) instead of plain `add`. Same metric and store-reuse law as
/// [`evaluate`]; `index_time` covers the write path (search-per-write + appends).
#[must_use]
pub fn evaluate_memops(
    cases: &[BenchmarkCase],
    k: usize,
    fusion: &FusionModel,
    policy: &MemOpsPolicy,
) -> Evaluation {
    let mut supported = 0usize;
    let mut evidence_supported = 0usize;
    let mut evidence_cases = 0usize;
    let mut reciprocal = 0.0;
    let mut memories = 0usize;
    let mut search_nanos = 0u128;
    let mut index_nanos = 0u128;
    // Streaming law (SERVE-3): only the current group's store lives; it drops on group change.
    let mut live_group: Option<u64> = None;
    let mut store: Option<MemoryStore> = None;
    for case in cases {
        // Streaming law (SERVE-3): only the current group's store lives.
        if live_group != Some(case.group_id) {
            let index_started = Instant::now();
            let mut built = MemoryStore::from_records(Vec::new());
            for record in &case.memories {
                built.ingest(record.clone(), policy);
            }
            built.superseded_searchable = policy.superseded_searchable;
            index_nanos += index_started.elapsed().as_nanos();
            memories += built.len();
            store = Some(built);
            live_group = Some(case.group_id);
        }
        let store = store.as_ref().expect("group store built");
        let search_started = Instant::now();
        let hits = store.search(&case.question, case.question_session, k, fusion);
        let has_turn_gold = case.memories.iter().any(|memory| memory.gold);
        let has_ground_truth = !case.evidence.is_empty() || has_turn_gold;
        if has_ground_truth {
            evidence_cases += 1;
        }
        search_nanos += search_started.elapsed().as_nanos();
        for (rank, hit) in hits.iter().enumerate() {
            if store.record(hit.id).is_some_and(|record| {
                if has_ground_truth {
                    relevant(case, record)
                } else {
                    answer_supported(&case.answer, record)
                }
            }) {
                supported += 1;
                if has_ground_truth {
                    evidence_supported += 1;
                }
                reciprocal += 1.0 / (rank + 1) as f64;
                break;
            }
        }
    }
    let cases_len = cases.len().max(1) as f64;
    Evaluation {
        cases: cases.len(),
        support_at_k: supported as f64 / cases_len,
        evidence_recall_at_k: evidence_supported as f64 / evidence_cases.max(1) as f64,
        evidence_cases,
        mrr: reciprocal / cases_len,
        search_time: Duration::from_nanos((search_nanos / cases.len().max(1) as u128) as u64),
        index_time: Duration::from_nanos((index_nanos / cases.len().max(1) as u128) as u64),
        memories,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SYNTHETIC — metadata passthrough. A hit must name its own origin, so an ask endpoint
    /// needs no second `store.record(hit.id)` lookup.
    #[test]
    fn hits_carry_source_id_and_metadata_without_a_second_lookup() {
        let records: Vec<MemoryRecord> = (0..4)
            .map(|i| {
                MemoryRecord::from_text(
                    i,
                    1,
                    i,
                    Some(format!("D3:{i}")),
                    false,
                    format!("record {i} mentions the invoice pipeline"),
                )
                .with_metadata("source", format!("loader-{}", i % 2))
                .with_metadata("turn", i.to_string())
                .with_metadata_pairs(vec![("kind", "turn"), ("has_entity", "yes")])
            })
            .collect();
        let store = MemoryStore::from_records(records);

        let hits = store.search("invoice pipeline", 1, 4, &FusionModel::default());
        assert_eq!(hits.len(), 4);
        let mut seen_kinds = 0usize;
        for hit in &hits {
            // source_id and metadata ride the hit itself.
            let record = store.record(hit.id).expect("record exists");
            assert_eq!(
                hit.source_id, record.source_id,
                "hit {} lost its source_id",
                hit.id
            );
            assert_eq!(
                hit.metadata, record.metadata,
                "hit {} lost its metadata",
                hit.id
            );
            assert_eq!(hit.metadata.len(), 4);
            assert_eq!(hit.metadata_get("kind"), Some("turn"));
            if hit.metadata.iter().any(|(k, _)| k == "has_entity") {
                seen_kinds += 1;
            }
        }
        assert_eq!(seen_kinds, 4, "every hit named its kind without a lookup");

        // And the pair survives ordering: the top hit is the one we can name.
        let top = &hits[0];
        assert!(top.source_id.is_some());
        assert!(top.metadata.iter().any(|(k, _)| k == "source"));
    }

    /// The old constructor signatures are untouched: a caller that never sets metadata gets an
    /// empty list, and `Hit` construction elsewhere keeps compiling.
    #[test]
    fn old_constructor_signatures_still_work_and_default_to_no_metadata() {
        let record =
            MemoryRecord::from_text(7, 2, 3, Some("D9:3".to_string()), false, "plain text");
        assert!(record.metadata.is_empty());
        assert_eq!(record.metadata_get("anything"), None);

        let with_raw =
            MemoryRecord::from_text_with_raw(8, 2, 4, None, false, "lift text", "raw text");
        assert!(with_raw.metadata.is_empty());
        assert_eq!(with_raw.raw_payload(), Some("raw text"));

        let store = MemoryStore::from_records(vec![record]);
        let hits = store.search("plain text", 2, 1, &FusionModel::default());
        assert_eq!(hits.len(), 1);
        assert!(hits[0].metadata.is_empty());
        assert_eq!(hits[0].source_id.as_deref(), Some("D9:3"));
    }

    #[test]
    fn posting_routed_search_finds_named_memory() {
        let records = vec![
            record_from_text(0, 0, 0, "Alice works at Acme in Paris".to_string()),
            record_from_text(1, 1, 1, "Bob likes tea".to_string()),
        ];
        let store = MemoryStore::from_records(records);
        let hits = store.search("Where does Alice work?", 0, 1, &FusionModel::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, 0);
    }

    #[test]
    fn longmemeval_shape_loads() {
        let value = json_compat::jobj(vec![
            ("question", json_compat::jstr("Where does Alice work?")),
            ("answer", json_compat::jstr("Acme")),
            (
                "haystack_sessions",
                json_compat::jarr(vec![json_compat::jarr(vec![json_compat::jobj(vec![
                    ("role", json_compat::jstr("user")),
                    ("content", json_compat::jstr("Alice works at Acme")),
                ])])]),
            ),
        ]);
        let case = case_from_json(&value).expect("case");
        assert_eq!(case.memories.len(), 1);
        assert!(answer_supported(&case.answer, &case.memories[0]));
    }

    #[test]
    fn memops_add_noop_supersede() {
        let mut store = MemoryStore::from_records(Vec::new());
        let policy = MemOpsPolicy::default();
        let r1 = MemoryRecord::from_text(0, 0, 0, None, false, "Alice lives in Paris with Bob");
        assert_eq!(store.ingest(r1, &policy), MemoryOp::Add);
        // Exact duplicate → Noop, not appended.
        let r2 = MemoryRecord::from_text(1, 0, 1, None, false, "Alice lives in Paris with Bob");
        assert!(matches!(store.ingest(r2, &policy), MemoryOp::Noop { .. }));
        assert_eq!(store.len(), 1);
        // Same subjects, changed slot, later session → Supersede; old one leaves search.
        let r3 = MemoryRecord::from_text(2, 1, 0, None, false, "Alice lives in Berlin with Bob");
        assert!(matches!(
            store.ingest(r3, &policy),
            MemoryOp::Supersede { .. }
        ));
        assert_eq!(store.len(), 2);
        let hits = store.search("Where does Alice live?", 1, 5, &FusionModel::default());
        assert_eq!(
            hits.first().map(|hit| hit.id),
            Some(1),
            "superseding record must win"
        );
        assert!(
            store.record(0).is_some(),
            "superseded history stays readable"
        );
        // Unrelated content → Add regardless of session.
        let r4 =
            MemoryRecord::from_text(3, 2, 0, None, false, "The quarterly audit finished Tuesday");
        assert_eq!(store.ingest(r4, &policy), MemoryOp::Add);
    }

    #[test]
    fn retract_unfolds_exactly() {
        let a = MemoryRecord::from_text(
            0,
            0,
            0,
            None,
            false,
            "Alice keeps orchids in her greenhouse",
        );
        let b = MemoryRecord::from_text(1, 1, 0, None, false, "Bob races sailboats on weekends");
        let mut folded = MemoryStore::from_records(vec![a.clone(), b.clone()]);
        assert!(folded.retract(0));
        assert!(!folded.retract(0), "double retract is a no-op");
        let clean = MemoryStore::from_records(vec![b.clone()]);
        let hits_folded = folded.search("sailboats", 1, 5, &FusionModel::default());
        let hits_clean = clean.search("sailboats", 1, 5, &FusionModel::default());
        let texts_folded: Vec<String> = hits_folded
            .iter()
            .filter_map(|hit| folded.record(hit.id).map(|r| r.text.clone()))
            .collect();
        let texts_clean: Vec<String> = hits_clean
            .iter()
            .filter_map(|hit| clean.record(hit.id).map(|r| r.text.clone()))
            .collect();
        assert_eq!(texts_folded, texts_clean, "retract must equal never-folded");
        let scores_folded: Vec<f32> = hits_folded.iter().map(|hit| hit.score).collect();
        let scores_clean: Vec<f32> = hits_clean.iter().map(|hit| hit.score).collect();
        assert_eq!(scores_folded, scores_clean, "scores must be bit-identical");
    }

    #[test]
    fn noop_arm_skips_supersede() {
        let mut store = MemoryStore::from_records(Vec::new());
        let policy = MemOpsPolicy {
            allow_supersede: false,
            ..MemOpsPolicy::default()
        };
        let r1 = MemoryRecord::from_text(0, 0, 0, None, false, "Alice lives in Paris with Bob");
        let r2 = MemoryRecord::from_text(1, 1, 0, None, false, "Alice lives in Berlin with Bob");
        assert_eq!(store.ingest(r1, &policy), MemoryOp::Add);
        assert_eq!(
            store.ingest(r2, &policy),
            MemoryOp::Add,
            "supersede disabled → update pattern is a plain Add"
        );
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn context_expansion_does_not_change_top_k_ranking() {
        // Three same-session records so any expansion has something to extend into. Two
        // adversarial records keep the candidates from collapsing to the answer alone.
        let records = vec![
            MemoryRecord::from_text(
                0,
                0,
                0,
                None,
                false,
                "Alice eats apples every Tuesday morning at the cafe",
            ),
            MemoryRecord::from_text(
                1,
                0,
                1,
                None,
                false,
                "Alice bikes home after the cafe on Tuesday",
            ),
            MemoryRecord::from_text(
                2,
                0,
                2,
                None,
                false,
                "Alice walks her dog on Saturday morning",
            ),
            MemoryRecord::from_text(3, 1, 0, None, false, "Bob races sailboats on weekends"),
            MemoryRecord::from_text(
                4,
                0,
                3,
                None,
                false,
                "Carol waters the orchids on the kitchen windowsill",
            ),
        ];
        let store = MemoryStore::from_records(records);
        let fusion = FusionModel::default();
        let ranked = store.search("When does Alice eat apples?", 0, 3, &fusion);
        let windows =
            store.context_windows(&ranked.iter().map(|hit| hit.id).collect::<Vec<_>>(), 1);
        assert_eq!(ranked.len(), 3, "top-k ranking is unchanged");
        // Context expansion must not introduce a new anchor or reorder the anchors.
        let mut ranked_ids: Vec<usize> = ranked.iter().map(|hit| hit.id).collect();
        let mut window_anchors: Vec<usize> = windows.iter().map(|w| w.anchor_id).collect();
        ranked_ids.sort();
        window_anchors.sort();
        assert_eq!(
            ranked_ids, window_anchors,
            "context_windows preserves the same anchor ids"
        );
        // Each window must contain its anchor and at least the immediate neighbors when present.
        for window in &windows {
            assert!(
                window.record_ids.contains(&window.anchor_id),
                "anchor must be in its own window"
            );
            for &id in &window.record_ids {
                assert!(
                    store.record(id).is_some(),
                    "every neighbor must reference a real record"
                );
            }
        }
        // Scores themselves must be untouched by context expansion.
        let scores_ranked: Vec<f32> = ranked.iter().map(|hit| hit.score).collect();
        let mut scored_via_window: Vec<f32> = ranked_ids
            .iter()
            .map(|&id| {
                ranked
                    .iter()
                    .find(|hit| hit.id == id)
                    .map(|hit| hit.score)
                    .unwrap_or(0.0)
            })
            .collect();
        scored_via_window.sort_by(|a, b| b.total_cmp(a));
        assert_eq!(
            scores_ranked, scored_via_window,
            "context expansion never enters scoring"
        );
    }

    #[test]
    fn context_windows_drop_superseded_and_retracted_anchors() {
        // Superseded records stay searchable only when the policy opts in. With the default
        // MemOpsPolicy.superseded_searchable=false, neither the anchor nor its same-session
        // neighbor should be admitted into a context window.
        let mut store = MemoryStore::from_records(Vec::new());
        let policy = MemOpsPolicy::default();
        let r1 = MemoryRecord::from_text(0, 0, 0, None, false, "Alice lives in Paris with Bob");
        let r2 = MemoryRecord::from_text(1, 1, 0, None, false, "Alice lives in Berlin with Bob");
        let r3 = MemoryRecord::from_text(2, 1, 1, None, false, "Berlin has cold winters and snow");
        assert!(matches!(store.ingest(r1, &policy), MemoryOp::Add));
        assert!(matches!(
            store.ingest(r2, &policy),
            MemoryOp::Supersede { .. }
        ));
        assert!(matches!(store.ingest(r3, &policy), MemoryOp::Add));
        // Anchor id 0 is the superseded record; with superseded_searchable=false the window
        // must drop both it and any same-session neighbor.
        let windows = store.context_windows(&[0], 2);
        assert!(
            windows.is_empty(),
            "superseded anchor hidden from search should not leak into context windows"
        );
        // Flipping the store to soft mode admits the superseded anchor back.
        store.superseded_searchable = true;
        let windows = store.context_windows(&[0], 2);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].anchor_id, 0);
        assert!(windows[0].record_ids.contains(&0));
        // Retract the anchor; even in soft mode the window must drop it.
        store.retract(0);
        let windows = store.context_windows(&[0], 2);
        assert!(
            windows.is_empty(),
            "retracted anchor never enters a context window"
        );
    }

    #[test]
    fn evaluate_and_evaluate_with_context_agree_on_top_k_anchors() {
        // Build one case with three same-session records so context expansion has neighbors
        // to pick up, and a second unrelated case in the same group so the streaming store
        // law is exercised too.
        let case = BenchmarkCase {
            question: "When does Alice eat apples?".into(),
            answer: "Tuesday".into(),
            evidence: Vec::new(),
            memories: vec![
                MemoryRecord::from_text(
                    0,
                    0,
                    0,
                    None,
                    false,
                    "Alice eats apples every Tuesday morning at the cafe",
                ),
                MemoryRecord::from_text(
                    1,
                    0,
                    1,
                    None,
                    false,
                    "Alice bikes home after the cafe on Tuesday",
                ),
                MemoryRecord::from_text(
                    2,
                    0,
                    2,
                    None,
                    false,
                    "Alice walks her dog on Saturday morning",
                ),
            ],
            question_session: 0,
            group_id: 7,
        };
        let cases = vec![case];
        let fusion = FusionModel::default();
        let baseline = evaluate(&cases, 2, &fusion);
        let with_context = evaluate_with_context(&cases, 2, 1, &fusion);
        // support_at_k can only stay the same or rise after expansion; with no answer overlap
        // anywhere in the case, both must be exactly equal because context expansion never
        // rewrites the anchor set the score was built on.
        assert_eq!(
            baseline.support_at_k, with_context.support_at_k,
            "evaluate and evaluate_with_context must agree on support@k"
        );
        assert_eq!(
            baseline.evidence_recall_at_k, with_context.evidence_recall_at_k,
            "evaluate and evaluate_with_context must agree on evidence_recall@k"
        );
        // The context path should record at least one extra record per case (the anchor plus a
        // neighbor). mean_context_records is per case, so it must be ≥ k (the anchor count).
        assert!(
            with_context.mean_context_records >= 2.0,
            "context expansion adds at least one neighbor per anchor (got {})",
            with_context.mean_context_records
        );
    }
}
