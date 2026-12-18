//! Fold-native MemOS isomorph.
//!
//! MemOS names four runtime concerns: MemCube (scoped memory), MemOperator (write/read
//! operations), MemLifecycle (state transitions), and MemScheduler (next-scene activation).
//! This module keeps those concerns as projections over `MemoryStore` and `wirefold::Table`.
//! It does not add SQLite, Neo4j, an embedding service, or a second memory truth.

use crate::memory::{FusionModel, Hit, MemOpsPolicy, MemoryOp, MemoryRecord, MemoryStore};
use wirefold::Table;

/// MemOS's typed plaintext-memory categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryKind {
    /// General textual memory.
    Text,
    /// Durable user or agent attributes.
    Persona,
    /// A time-bound event.
    Event,
    /// A relationship between subjects.
    Relationship,
    /// A preference used for personalization.
    Preference,
    /// A reusable procedure or skill.
    Skill,
}

/// Lifecycle state for one memory id. History is retained in the underlying store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    /// Eligible for normal recall.
    Active,
    /// Replaced by a later assertion; kept for temporal inspection.
    Superseded,
    /// Retained but excluded from normal recall.
    Archived,
    /// Outside its validity window; retained for audit.
    Expired,
}

/// One ordered dialogue turn offered to the MemOS-compatible reader.
#[derive(Clone, Debug)]
pub struct SessionTurn {
    /// Session coordinate.
    pub session: usize,
    /// Turn coordinate within the session.
    pub turn: usize,
    /// Source role, retained in provenance.
    pub role: String,
    /// Turn content.
    pub content: String,
    /// Source timestamp when available.
    pub timestamp: Option<String>,
}

/// Counts emitted by one session ingestion pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IngestStats {
    /// New memories appended.
    pub added: usize,
    /// Near-duplicates suppressed.
    pub noops: usize,
    /// Later assertions that superseded an earlier one.
    pub superseded: usize,
    /// Records rejected by the trust and safety screen.
    pub rejected: usize,
}

/// Scoped MemCube configuration. A cube is a projection boundary, not a second database.
#[derive(Clone, Debug)]
pub struct MemCubeConfig {
    /// Stable cube identifier.
    pub cube_id: String,
    /// Owning user or agent principal.
    pub owner_id: String,
    /// Maximum memory classification admitted by this cube.
    pub classification: String,
}

/// The PII normalizer a cube applies to every record text before it is stored. The database
/// holds no PII engine of its own: the owning service (the one that runs the PII detector)
/// supplies it, and a cube cannot be built without one, so no write path skips redaction.
pub type PiiRedactor = std::sync::Arc<dyn Fn(&str) -> String + Send + Sync>;

/// A Fold-native MemCube: typed, scoped, provenance-preserving plaintext memory plus lifecycle
/// and scheduler projections. Activation/parameter memory remain optional adapters outside this
/// crate; a plaintext cube never pretends to contain them.
pub struct MemCube {
    /// Public cube identity and owner boundary.
    pub config: MemCubeConfig,
    store: MemoryStore,
    kinds: Table<usize, MemoryKind>,
    lifecycle: Table<usize, Lifecycle>,
    importance: Table<usize, i64>,
    readers: Table<String, bool>,
    transitions: Table<String, i64>,
    redact_pii: PiiRedactor,
    /// Whether superseded records remain available to `search_history`.
    pub include_history: bool,
}

impl MemCube {
    /// Create an empty cube. The owner is granted read access automatically. `redact_pii`
    /// normalizes every record's text on [`MemCube::add`].
    #[must_use]
    pub fn new(config: MemCubeConfig, redact_pii: PiiRedactor) -> Self {
        let mut readers: Table<String, bool> = Table::with_capacity(4);
        readers.mark(config.owner_id.clone());
        Self {
            config,
            store: MemoryStore::from_records(Vec::new()),
            kinds: Table::with_capacity(64),
            lifecycle: Table::with_capacity(64),
            importance: Table::with_capacity(64),
            readers,
            transitions: Table::with_capacity(32),
            redact_pii,
            include_history: false,
        }
    }

    /// Grant a principal read access to this cube.
    pub fn grant_reader(&mut self, principal: impl Into<String>) {
        self.readers.mark(principal.into());
    }

    /// Check the cube's read boundary.
    #[must_use]
    pub fn can_read(&self, principal: &str) -> bool {
        self.readers.has(&principal.to_string())
    }

    /// Number of stored record slots, including historical records.
    #[must_use]
    pub fn len(&self) -> usize {
        self.store.len()
    }

    /// Whether the cube has no record slots.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.store.is_empty()
    }

    /// Add one memory through the MemOS lifecycle. PII is normalized by the cube's redactor; secrets and
    /// prompt injections are rejected by the screen law before the record enters the store.
    pub fn add(
        &mut self,
        record: MemoryRecord,
        kind: MemoryKind,
        policy: &MemOpsPolicy,
    ) -> Result<MemoryOp, &'static str> {
        if !self.can_read(&self.config.owner_id) {
            return Err("cube owner lost access");
        }
        if !matches!(
            crate::memory::screen::probe(&record, crate::memory::screen::DEFAULT_LAWS),
            crate::memory::screen::Verdict::Pass
        ) {
            return Err("memory rejected by trust and safety law");
        }
        let safe_text = (self.redact_pii)(&record.text);
        let safe = MemoryRecord::from_text(
            record.id,
            record.session,
            record.turn,
            record.source_id.clone(),
            record.gold,
            safe_text,
        );
        let op = self.store.ingest(safe, policy);
        match op {
            MemoryOp::Add => {
                let id = self.store.len().saturating_sub(1);
                self.kinds.put(id, kind);
                self.lifecycle.put(id, Lifecycle::Active);
                self.importance.put(id, 1);
            }
            MemoryOp::Supersede { supersedes } => {
                let id = self.store.len().saturating_sub(1);
                self.kinds.put(id, kind);
                self.lifecycle.put(id, Lifecycle::Active);
                self.lifecycle.put(supersedes, Lifecycle::Superseded);
                self.importance.put(id, 1);
            }
            MemoryOp::Noop { .. } => {}
        }
        Ok(op)
    }

    /// Ingest a session through the MemOS reader/operator/lifecycle path without a model call.
    /// The fixed reader lifts each dialogue turn into sentence memory points, screens and
    /// redacts them, then sends them through the existing typed writer. MemOS's LLM reader is
    /// the replaceable lift; this deterministic lift is the benchmarkable Fold baseline.
    pub fn ingest_session(
        &mut self,
        turns: &[SessionTurn],
        kind: MemoryKind,
        policy: &MemOpsPolicy,
    ) -> IngestStats {
        let mut stats = IngestStats::default();
        for turn in turns {
            for (sentence_index, sentence) in split_sentences(&turn.content).iter().enumerate() {
                if sentence.split_whitespace().count() < 3 {
                    continue;
                }
                let source_id = format!(
                    "session:{}:turn:{}:sentence:{}",
                    turn.session, turn.turn, sentence_index
                );
                let record = MemoryRecord::from_text(
                    self.store.len(),
                    turn.session,
                    turn.turn,
                    Some(source_id),
                    false,
                    format!("{}: {}", turn.role, sentence),
                );
                match self.add(record, kind, policy) {
                    Ok(MemoryOp::Add) => stats.added += 1,
                    Ok(MemoryOp::Noop { .. }) => stats.noops += 1,
                    Ok(MemoryOp::Supersede { .. }) => stats.superseded += 1,
                    Err(_) => stats.rejected += 1,
                }
            }
        }
        stats
    }

    /// Recall active memories through the existing posting-routed search. `user_id` is checked
    /// before the query enters the store, preserving MemOS cube isolation.
    pub fn search(
        &self,
        user_id: &str,
        query: &str,
        session: usize,
        limit: usize,
        fusion: &FusionModel,
    ) -> Result<Vec<Hit>, &'static str> {
        if !self.can_read(user_id) {
            return Err("principal cannot read cube");
        }
        let ctx = crate::memory::access::QueryContext::from_launch_env();
        let hits = self
            .store
            .search(&ctx, query, session, limit.saturating_mul(4), fusion);
        let mut active = Vec::with_capacity(limit);
        for hit in hits {
            let state = self
                .lifecycle
                .get(&hit.id)
                .copied()
                .unwrap_or(Lifecycle::Active);
            if self.include_history || state == Lifecycle::Active {
                active.push(hit);
            }
            if active.len() == limit {
                break;
            }
        }
        Ok(active)
    }

    /// Return memory text for operation-level evaluation and audit. This is an explicit read
    /// projection; callers choose whether historical lifecycle states are visible.
    #[must_use]
    pub fn memory_texts(&self, include_history: bool) -> Vec<String> {
        (0..self.store.len())
            .filter_map(|id| {
                let state = self
                    .lifecycle
                    .get(&id)
                    .copied()
                    .unwrap_or(Lifecycle::Active);
                if include_history || state == Lifecycle::Active {
                    self.store.record(id).map(|record| record.text.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Read one memory's text without exposing the backing store.
    #[must_use]
    pub fn memory_text(&self, memory_id: usize) -> Option<&str> {
        self.store
            .record(memory_id)
            .map(|record| record.text.as_str())
    }

    /// Run the existing closed-form answerer against this cube's scoped search result.
    pub fn answer(
        &self,
        user_id: &str,
        query: &str,
        session: usize,
        limit: usize,
        fusion: &FusionModel,
    ) -> Result<Option<String>, &'static str> {
        let hits = self.search(user_id, query, session, limit, fusion)?;
        Ok(crate::memory::qa::answer(query, &hits, &self.store))
    }

    /// Record feedback as a monotone importance update, the closed-form substitute for a
    /// learned scheduler reward. Positive feedback increments; negative feedback decrements.
    pub fn feedback(&mut self, memory_id: usize, positive: bool) -> bool {
        if self.store.record(memory_id).is_none() {
            return false;
        }
        let delta = if positive { 1 } else { -1 };
        let current = self.importance.get(&memory_id).copied().unwrap_or(0);
        self.importance
            .put(memory_id, current.saturating_add(delta));
        true
    }

    /// Archive a memory without deleting its history.
    pub fn archive(&mut self, memory_id: usize) -> bool {
        if self.store.record(memory_id).is_none() {
            return false;
        }
        self.lifecycle.put(memory_id, Lifecycle::Archived);
        true
    }

    /// Expire a memory without deleting its history.
    pub fn expire(&mut self, memory_id: usize) -> bool {
        if self.store.record(memory_id).is_none() {
            return false;
        }
        self.lifecycle.put(memory_id, Lifecycle::Expired);
        true
    }

    /// Read lifecycle state for audit and temporal queries.
    #[must_use]
    pub fn lifecycle(&self, memory_id: usize) -> Option<Lifecycle> {
        self.lifecycle.get(&memory_id).copied()
    }

    /// Observe a transition between memory categories. This is the scheduler's folded state.
    pub fn observe_transition(&mut self, from: MemoryKind, to: MemoryKind) {
        let key = format!("{from:?}->{to:?}");
        self.transitions.add(key, 1);
    }

    /// Return the highest-count next memory categories for a current category. The scheduler is
    /// bounded and deterministic; it does not run an asynchronous queue or a model call.
    #[must_use]
    pub fn schedule_next(&self, from: MemoryKind, limit: usize) -> Vec<MemoryKind> {
        let kinds = [
            MemoryKind::Text,
            MemoryKind::Persona,
            MemoryKind::Event,
            MemoryKind::Relationship,
            MemoryKind::Preference,
            MemoryKind::Skill,
        ];
        let mut ranked: Vec<(MemoryKind, i64)> = kinds
            .iter()
            .map(|kind| {
                let key = format!("{from:?}->{kind:?}");
                (*kind, self.transitions.get(&key).copied().unwrap_or(0))
            })
            .collect();
        ranked.sort_by_key(|&(_, n)| std::cmp::Reverse(n));
        ranked
            .into_iter()
            .take(limit)
            .map(|(kind, _)| kind)
            .collect()
    }
}

fn split_sentences(content: &str) -> Vec<&str> {
    content
        .split(['.', '!', '?'])
        .map(str::trim)
        .filter(|sentence| !sentence.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube() -> MemCube {
        MemCube::new(
            MemCubeConfig {
                cube_id: "cube-alice".to_string(),
                owner_id: "alice".to_string(),
                classification: "internal".to_string(),
            },
            std::sync::Arc::new(|text: &str| {
                text.replace("bob@corp.example.com", "[EMAIL_ADDRESS]")
            }),
        )
    }

    #[test]
    fn cube_scopes_reads_and_preserves_lifecycle() {
        let mut cube = cube();
        let policy = MemOpsPolicy::default();
        let op = cube
            .add(
                MemoryRecord::from_text(0, 0, 0, None, false, "Alice prefers in-person classes"),
                MemoryKind::Preference,
                &policy,
            )
            .expect("clean memory");
        assert_eq!(op, MemoryOp::Add);
        assert!(cube.can_read("alice"));
        assert!(!cube.can_read("bob"));
        assert!(cube.archive(0));
        assert_eq!(cube.lifecycle(0), Some(Lifecycle::Archived));
        assert!(cube
            .search("alice", "classes", 0, 5, &FusionModel::default())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn cube_rejects_secrets_and_redacts_pii() {
        let mut cube = cube();
        let policy = MemOpsPolicy::default();
        let secret = cube.add(
            MemoryRecord::from_text(0, 0, 0, None, false, "key sk-proj-abcdef12345678901234"),
            MemoryKind::Text,
            &policy,
        );
        assert_eq!(secret, Err("memory rejected by trust and safety law"));
        let clean = cube
            .add(
                MemoryRecord::from_text(
                    0,
                    0,
                    0,
                    None,
                    false,
                    "email bob@corp.example.com about invoices",
                ),
                MemoryKind::Text,
                &policy,
            )
            .expect("PII is normalized");
        assert_eq!(clean, MemoryOp::Add);
        assert!(cube
            .store
            .record(0)
            .unwrap()
            .text
            .contains("[EMAIL_ADDRESS]"));
        assert!(!cube
            .store
            .record(0)
            .unwrap()
            .text
            .contains("bob@corp.example.com"));
    }

    #[test]
    fn scheduler_folds_transitions() {
        let mut cube = cube();
        cube.observe_transition(MemoryKind::Persona, MemoryKind::Preference);
        cube.observe_transition(MemoryKind::Persona, MemoryKind::Preference);
        cube.observe_transition(MemoryKind::Persona, MemoryKind::Event);
        assert_eq!(
            cube.schedule_next(MemoryKind::Persona, 1),
            vec![MemoryKind::Preference]
        );
    }

    #[test]
    fn session_reader_preserves_provenance_and_updates() {
        let mut cube = cube();
        let policy = MemOpsPolicy::default();
        let stats = cube.ingest_session(
            &[
                SessionTurn {
                    session: 0,
                    turn: 0,
                    role: "user".to_string(),
                    content: "Alice lives in Paris with Bob.".to_string(),
                    timestamp: Some("2025-01-01".to_string()),
                },
                SessionTurn {
                    session: 1,
                    turn: 0,
                    role: "user".to_string(),
                    content: "Alice lives in Berlin with Bob.".to_string(),
                    timestamp: Some("2025-01-02".to_string()),
                },
            ],
            MemoryKind::Persona,
            &policy,
        );
        assert_eq!(stats.added, 1);
        assert_eq!(
            stats.superseded, 1,
            "later same-subject assertion supersedes the prior one"
        );
        assert!(cube
            .store
            .record(0)
            .unwrap()
            .source_id
            .as_deref()
            .unwrap()
            .contains("session:0:turn:0"));
    }

    #[test]
    fn a_rejected_secret_never_reaches_the_redactor_and_every_stored_text_went_through_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let mut cube = MemCube::new(
            MemCubeConfig {
                cube_id: "c".to_string(),
                owner_id: "alice".to_string(),
                classification: "internal".to_string(),
            },
            Arc::new(move |text: &str| {
                seen.fetch_add(1, Ordering::SeqCst);
                format!("<redacted>{text}")
            }),
        );
        let policy = MemOpsPolicy::default();
        let secret = cube.add(
            MemoryRecord::from_text(0, 0, 0, None, false, "key sk-proj-abcdef12345678901234"),
            MemoryKind::Text,
            &policy,
        );
        assert_eq!(secret, Err("memory rejected by trust and safety law"));
        assert_eq!(calls.load(Ordering::SeqCst), 0, "rejected before redaction");
        cube.add(
            MemoryRecord::from_text(0, 0, 0, None, false, "plain note about invoices"),
            MemoryKind::Text,
            &policy,
        )
        .expect("clean text is stored");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(cube.store.record(0).unwrap().text.starts_with("<redacted>"));
    }
}
