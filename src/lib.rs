//! Fold-native episodic memory retrieval.
//!
//! The primary lift is fixed hashed text features. Ingest is ADD-only: records are kept in a
//! vector and token/entity postings are appended through `hashtrinity::Table`. Retrieval reads
//! only the postings touched by the query, then fuses lexical, hashed-semantic, entity, and
//! temporal signals. A caller may replace the fixed weights with a closed-form ridge head trained
//! on held-out relevance pairs.

use hashtrinity::Table;
use serde_json::Value;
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
    /// Fixed entity lift: capitalized or numeric tokens.
    pub entities: Vec<String>,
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
            entities: extract_entities(&text),
            tokens: tokenize(&text),
            text,
        }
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

/// A ranked memory hit and its four signal coordinates.
#[derive(Clone, Debug)]
pub struct Hit {
    /// Source record id.
    pub id: usize,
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
        for i in 0..5 {
            normal[i][i] += ridge;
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
        for col in pivot..6 {
            matrix[pivot][col] /= divisor;
        }
        for row in 0..5 {
            if row == pivot {
                continue;
            }
            let factor = matrix[row][pivot];
            for col in pivot..6 {
                matrix[row][col] -= factor * matrix[pivot][col];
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

/// Case-local ADD-only memory store.
#[derive(Debug)]
pub struct MemoryStore {
    records: Vec<MemoryRecord>,
    tokens: Table<String, Vec<usize>>,
    entities: Table<String, Vec<usize>>,
    average_length: f32,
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
            average_length: 1.0,
        };
        for record in records {
            store.add(record);
        }
        store
    }

    /// Append one memory record and its postings.
    pub fn add(&mut self, mut record: MemoryRecord) {
        record.id = self.records.len();
        let id = record.id;
        let mut seen = Vec::new();
        for token in &record.tokens {
            if !seen.contains(token) {
                self.tokens.push(token.clone(), id);
                seen.push(token.clone());
            }
        }
        let mut seen_entities = Vec::new();
        for entity in &record.entities {
            if !seen_entities.contains(entity) {
                self.entities.push(entity.clone(), id);
                seen_entities.push(entity.clone());
            }
        }
        self.records.push(record);
        let total: usize = self.records.iter().map(|r| r.tokens.len()).sum();
        self.average_length = total as f32 / self.records.len().max(1) as f32;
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
        let q_tokens = tokenize(query);
        let mut candidates = Vec::new();
        for token in &q_tokens {
            for &id in self.tokens.neighbors(token) {
                if !candidates.contains(&id) {
                    candidates.push(id);
                }
            }
        }
        if candidates.is_empty() {
            candidates.extend(0..self.records.len());
        }
        candidates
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
        let q_tokens = tokenize(query);
        let q_entities = extract_entities(query);
        let candidates = self.candidates(query);
        let mut hits = candidates
            .into_iter()
            .map(|id| {
                let record = &self.records[id];
                let lexical = lexical_score(
                    &q_tokens,
                    record,
                    &self.tokens,
                    self.records.len(),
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
        let idf = (((corpus_size as f32 - df + 0.5) / (df + 0.5)) + 1.0).ln();
        let norm = 1.0 - b + b * record.tokens.len() as f32 / average_length.max(1.0);
        score += idf * tf * (k1 + 1.0) / (tf + k1 * norm);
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

fn hashed_cosine(a: &str, b: &str) -> f32 {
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
    for token in tokenize(text) {
        let hash = hash_bytes(token.as_bytes());
        let slot = (hash as usize) & 63;
        out[slot] += 1.0;
        let second = ((hash >> 7) as usize) & 63;
        out[second] += 0.5;
    }
    out
}

fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for c in text.chars() {
        if c.is_alphanumeric() {
            current.push(c.to_ascii_lowercase());
        } else if !current.is_empty() {
            if current.len() > 1 {
                out.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
        }
    }
    if current.len() > 1 {
        out.push(current);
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
            serde_json::from_str(trimmed).map_err(|e| format!("parse {path}: {e}"))?;
        if let Some(items) = value.as_array() {
            for (group_id, item) in items.iter().enumerate() {
                extend_cases(item, &mut cases, group_id as u64);
            }
        }
    } else if trimmed.starts_with('{') {
        let value: Value =
            serde_json::from_str(trimmed).map_err(|e| format!("parse {path}: {e}"))?;
        extend_cases(&value, &mut cases, 0);
    } else {
        for (group_id, line) in text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .enumerate()
        {
            let value: Value =
                serde_json::from_str(line).map_err(|e| format!("parse JSONL: {e}"))?;
            extend_cases(&value, &mut cases, group_id as u64);
        }
    }
    Ok(cases)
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
    if let Some(object) = value.as_object() {
        for key in keys {
            if let Some(text) = object.get(*key).and_then(Value::as_str) {
                return Some(text.to_string());
            }
        }
        for child in object.values() {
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
    if let Some(object) = value.as_object() {
        for key in ["answer", "target", "gold"] {
            if let Some(candidate) = object.get(key) {
                if let Some(text) = scalar_text(candidate) {
                    return Some(text);
                }
            }
        }
        for child in object.values() {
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
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(boolean) => Some(boolean.to_string()),
        _ => None,
    }
}

fn collect_messages(value: &Value, session: usize, out: &mut Vec<MemoryRecord>) {
    match value {
        Value::Array(items) => {
            let nested_sessions = items.iter().any(Value::is_array);
            for (index, item) in items.iter().enumerate() {
                let child_session = if nested_sessions {
                    session + index
                } else {
                    session
                };
                collect_messages(item, child_session, out);
            }
        }
        Value::Object(object) => {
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
                for (key, child) in object {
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
        _ => {}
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
    let answer_tokens = tokenize(answer);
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
    let mut stores = Vec::new();
    let mut store_ids: Table<u64, usize> = Table::with_capacity(cases.len().min(64));
    for case in cases {
        let store_index = if let Some(index) = store_ids.get(&case.group_id) {
            *index
        } else {
            let index = stores.len();
            stores.push(MemoryStore::from_records(case.memories.clone()));
            store_ids.put(case.group_id, index);
            unique_token_total += stores[index]
                .records
                .iter()
                .map(|record| record.tokens.len())
                .sum::<usize>();
            unique_store_total += stores[index].len();
            index
        };
        let store = &stores[store_index];
        let candidates = store.candidates(&case.question);
        candidate_total += candidates.len();
        store_total += store.len();
        let has_ground_truth = !case.evidence.is_empty()
            || case.memories.iter().any(|memory| memory.gold)
            || case.memories.iter().any(|memory| answer_supported(&case.answer, memory));
        if !has_ground_truth {
            continue;
        }
        ground_truth_cases += 1;
        let admitted = candidates
            .iter()
            .any(|&id| store.record(id).is_some_and(|record| relevant(case, record)));
        if admitted {
            candidate_hits += 1;
        } else {
            candidate_misses += 1;
        }
        if store
            .search(&case.question, case.question_session, k, &lexical)
            .iter()
            .any(|hit| store.record(hit.id).is_some_and(|record| relevant(case, record)))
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

/// Evaluate a case slice with one fusion model.
#[must_use]
pub fn evaluate(cases: &[BenchmarkCase], k: usize, fusion: &FusionModel) -> Evaluation {
    let mut supported = 0usize;
    let mut evidence_supported = 0usize;
    let mut evidence_cases = 0usize;
    let mut reciprocal = 0.0;
    let mut memories = 0usize;
    let mut search_nanos = 0u128;
    let mut index_nanos = 0u128;
    let mut stores = Vec::new();
    let mut store_ids: Table<u64, usize> = Table::with_capacity(cases.len().min(64));
    for case in cases {
        let store_index = if let Some(index) = store_ids.get(&case.group_id) {
            *index
        } else {
            let index_started = Instant::now();
            let index = stores.len();
            stores.push(MemoryStore::from_records(case.memories.clone()));
            index_nanos += index_started.elapsed().as_nanos();
            store_ids.put(case.group_id, index);
            memories += stores[index].len();
            index
        };
        let store = &stores[store_index];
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
        let value = serde_json::json!({
            "question": "Where does Alice work?",
            "answer": "Acme",
            "haystack_sessions": [[{"role":"user","content":"Alice works at Acme"}]]
        });
        let case = case_from_json(&value).expect("case");
        assert_eq!(case.memories.len(), 1);
        assert!(answer_supported(&case.answer, &case.memories[0]));
    }
}
