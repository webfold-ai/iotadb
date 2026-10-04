//! `webfold.agent_usage.v1` audit sink trait + reference impls.
//!
//! Three implementations:
//!
//! - [`InMemoryAuditSink`] — testing / dev. Cloned; inner `Vec` is
//!   `Arc`-shared.
//! - [`LorelakeAuditSink`] — production. Backed by sangdb's
//!   `Lorelake` (fold-native count + note face).
//! - [`ClickHouseSink`] — behind the `clickhouse` feature flag;
//!   typed Insert for high-volume commercial SaaS audit.
//!
//! ## Why `AgentUsageEvent` (from `aim-core`)
//!
//! Webfold substrate: the wire shape is the canonical
//! `webfold.agent_usage.v1` row. Every emitter in the ecosystem
//! (`conduit`, `webfold-mcp-sdk`, `aim-broker`) constructs the row
//! via `aim_core::AgentUsageEvent::builder()` and emits to a sink
//! that accepts the typed record. memoryfold IS one such sink.

use crate::session_log::UsageRecord;
use aim_core::AgentUsageEvent;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The audit-row sink trait. Mirrors the trait in `aim-broker::audit`
/// and `webfold-mcp-sdk::audit` so a single `dyn`-compatible trait
/// could in principle unify them — for now, three distinct traits
/// is fine because the consumers live in different repos and the
/// Webfold standard-library directive prefers narrow crates over
/// shared deps.
pub trait AgentUsageSink: Send + Sync {
    /// Record one event.
    fn record(&self, event: &AgentUsageEvent);

    /// Snapshot the recorded events. Default impl returns empty
    /// (production sinks don't support snapshot).
    fn events(&self) -> Vec<AgentUsageEvent> {
        Vec::new()
    }
}

/// In-memory test sink.
#[derive(Clone, Debug, Default)]
pub struct InMemoryAuditSink {
    inner: Arc<std::sync::Mutex<Vec<AgentUsageEvent>>>,
}

impl InMemoryAuditSink {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&self) -> Vec<AgentUsageEvent> {
        self.inner
            .lock()
            .expect("memoryfold: in-memory audit sink poisoned")
            .clone()
    }

    pub fn clear(&self) {
        self.inner
            .lock()
            .expect("memoryfold: in-memory audit sink poisoned")
            .clear();
    }
}

impl AgentUsageSink for InMemoryAuditSink {
    fn record(&self, event: &AgentUsageEvent) {
        self.inner
            .lock()
            .expect("memoryfold: in-memory audit sink poisoned")
            .push(event.clone());
    }

    fn events(&self) -> Vec<AgentUsageEvent> {
        Self::events(self)
    }
}

/// Production sink backed by sangdb's `Lorelake`.
///
/// One event becomes:
/// 1. A commit on the [`AUDIT_REF`] ref carrying the full event JSON, with
///    `(schema, tenant_id, trace_id)` as the commit note.
/// 2. Count coordinates on the four rollup dimensions
///    (`status`, `policy_decision`, `tool_name`, `client_family`).
///
/// The `Lorelake` trait is satisfied by `sangdb::Lorelake` —
/// memoryfold already depends on sangdb, so no new edge.
pub struct LorelakeAuditSink {
    store: std::sync::Arc<std::sync::Mutex<sangdb::Lorelake>>,
}

/// Chunk sizing for the audit store — the same defaults sangdb's
/// `Lorelake::with_ontology_defaults` uses, and the same ones `UsageRollup::open`
/// passes to `load_from_dir`.
const AUDIT_CHUNK_MIN: usize = 64 * 1024;
const AUDIT_CHUNK_AVG: usize = 256 * 1024;
const AUDIT_CHUNK_MAX: usize = 1024 * 1024;

/// The ref the audit stream commits under. One commit per event, so the ref head
/// is the most recent event and `log(ref)` is the audit trail.
pub const AUDIT_REF: &str = "webfold.agent_usage.v1";

impl LorelakeAuditSink {
    /// Open or create the audit store at `dir`. The store is created on
    /// first write if absent.
    ///
    /// # API note (2026-10)
    ///
    /// sangdb's `Lorelake` no longer has an associated `open(path)` — it is
    /// constructed by the module-level `load_from_dir(min, avg, max, dir)`
    /// (or `open(...)`) and otherwise by `Lorelake::with_ontology_defaults`.
    /// This follows `UsageRollup::open`, which opens the sibling count store
    /// the same way, so both audit faces agree on the on-disk layout.
    ///
    /// # Errors
    /// I/O error creating or reading the store directory.
    pub fn open(dir: impl AsRef<std::path::Path>) -> Result<Self, String> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir).map_err(|e| format!("memoryfold::audit: mkdir: {e}"))?;
        let lorelake = match sangdb::load_from_dir(AUDIT_CHUNK_MIN, AUDIT_CHUNK_AVG, AUDIT_CHUNK_MAX, dir) {
            Ok(Some(store)) => store,
            Ok(None) => sangdb::Lorelake::with_ontology_defaults(),
            Err(e) => return Err(format!("memoryfold::audit: open: {e}")),
        };
        Ok(Self {
            store: std::sync::Arc::new(std::sync::Mutex::new(lorelake)),
        })
    }
}

impl AgentUsageSink for LorelakeAuditSink {
    fn record(&self, event: &AgentUsageEvent) {
        let mut guard = self
            .store
            .lock()
            .expect("memoryfold: lorelake audit sink poisoned");

        // Event blob: the full event JSON committed under the audit ref, with the
        // `(schema, tenant, trace_id)` key carried as the commit's note. sangdb dropped
        // `put_note`; `commit_with` is its blob-write face now — it returns the version
        // hash and leaves the event in the ref's log, so the audit trail is
        // `Lorelake::log(AUDIT_REF)`.
        if let Ok(json) = serde_json::to_vec(event) {
            let key = format!(
                "{}:{}:{}",
                event.schema, event.tenant_id, event.trace_id
            );
            let _version = guard.commit_with(AUDIT_REF, &json, sangdb::Note::new(key));
        }

        // Count coordinates on the four rollup dimensions.
        let status = format!("{:?}", event.status).to_lowercase();
        let policy = format!("{:?}", event.policy_decision).to_lowercase();
        let tool_name = event.tool_name.clone();
        let client_family = event.client_family.clone();
        let _ = guard.fold_count(crate::audit::QUADRANT_DIM_STATUS, &status, 1.0);
        let _ = guard.fold_count(
            crate::audit::QUADRANT_DIM_POLICY_DECISION,
            &policy,
            1.0,
        );
        let _ = guard.fold_count(
            crate::audit::QUADRANT_DIM_TOOL_NAME,
            &tool_name,
            1.0,
        );
        let _ = guard.fold_count(
            crate::audit::QUADRANT_DIM_CLIENT_FAMILY,
            &client_family,
            1.0,
        );
        let _ = guard.fold_count(
            crate::audit::QUADRANT_DIM_AGENT,
            &event.agent_name,
            1.0,
        );
    }
}

/// Compact row representation for ClickHouse inserts (one row per
/// event, the schema is flat — no nested arrays). Behind the
/// `clickhouse` feature flag.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClickHouseRow {
    pub timestamp_unix_ms: u64,
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub tenant_id: String,
    pub realm: String,
    pub agent_name: String,
    pub agent_version: Option<String>,
    pub client_family: String,
    pub protocol: String,
    pub transport: String,
    pub mcp_server: String,
    pub tool_name: String,
    pub tool_schema_version: Option<String>,
    pub request_shape_hash: String,
    pub argument_bytes: u32,
    pub policy_decision: String,
    pub status: String,
    pub duration_ms: u32,
    pub result_bytes: u32,
    pub retry_count: u32,
    pub error_class: Option<String>,
}

impl From<&AgentUsageEvent> for ClickHouseRow {
    fn from(e: &AgentUsageEvent) -> Self {
        Self {
            timestamp_unix_ms: e.timestamp_unix_ms,
            trace_id: e.trace_id.clone(),
            span_id: e.span_id.clone(),
            parent_span_id: e.parent_span_id.clone(),
            tenant_id: e.tenant_id.clone(),
            realm: format!("{:?}", e.realm).to_lowercase(),
            agent_name: e.agent_name.clone(),
            agent_version: e.agent_version.clone(),
            client_family: e.client_family.clone(),
            protocol: e.protocol.clone(),
            transport: e.transport.clone(),
            mcp_server: e.mcp_server.clone(),
            tool_name: e.tool_name.clone(),
            tool_schema_version: e.tool_schema_version.clone(),
            request_shape_hash: e.request_shape_hash.clone(),
            argument_bytes: e.argument_bytes,
            policy_decision: format!("{:?}", e.policy_decision).to_lowercase(),
            status: format!("{:?}", e.status).to_lowercase(),
            duration_ms: e.duration_ms,
            result_bytes: e.result_bytes,
            retry_count: e.retry_count,
            error_class: e.error_class.clone(),
        }
    }
}

/// Lightweight wrapper for the ClickHouse sink. The actual
/// `clickhouse` crate integration lives behind the `clickhouse`
/// feature flag (this struct's HTTP body building is feature-free;
/// the network insert requires the feature).
#[derive(Clone, Debug, Default)]
pub struct ClickHouseSink {
    buffer: Arc<std::sync::Mutex<Vec<ClickHouseRow>>>,
}

impl ClickHouseSink {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot the buffered rows. Tests use this; production code
    /// should enable the `clickhouse` feature and use [`flush_to`].
    pub fn rows(&self) -> Vec<ClickHouseRow> {
        self.buffer
            .lock()
            .expect("memoryfold: clickhouse sink poisoned")
            .clone()
    }

    /// Drain the buffer and return the rows (for the `clickhouse`
    /// feature's async insert to consume).
    pub fn drain(&self) -> Vec<ClickHouseRow> {
        let mut guard = self
            .buffer
            .lock()
            .expect("memoryfold: clickhouse sink poisoned");
        std::mem::take(&mut *guard)
    }

    #[cfg(feature = "clickhouse")]
    /// Flush the buffered rows to a ClickHouse HTTP endpoint. The
    /// `clickhouse` feature enables this path; without it, callers
    /// use [`drain`] and send themselves.
    pub async fn flush_to(&self, endpoint: &str, table: &str) -> Result<(), String> {
        let rows = self.drain();
        let body = serde_json::to_string(&rows).map_err(|e| format!("serialize: {e}"))?;
        let url = format!("{endpoint}?query=INSERT INTO {table} FORMAT JSONEachRow");
        let client = reqwest::Client::new();
        let resp = client
            .post(&url)
            .header("content-type", "application/x-ndjson")
            .body(body)
            .send()
            .await
            .map_err(|e| format!("http: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("clickhouse returned {}", resp.status()));
        }
        Ok(())
    }
}

impl AgentUsageSink for ClickHouseSink {
    fn record(&self, event: &AgentUsageEvent) {
        let row = ClickHouseRow::from(event);
        self.buffer
            .lock()
            .expect("memoryfold: clickhouse sink poisoned")
            .push(row);
    }
}

/// Re-export for backward compatibility (the original memoryfold
/// `UsageRecord` is the substrate's token/cost record shape — not
/// the agent-usage event shape).
pub type _UsageRecordAlias = UsageRecord;

#[cfg(test)]
mod tests {
    use super::*;
    use aim_core::{EventStatus, PolicyDecision};

    #[test]
    fn in_memory_sink_round_trip() {
        let sink = InMemoryAuditSink::new();
        let event = AgentUsageEvent::builder()
            .trace_id("0af7651916cd43dd8448eb211c80319c")
            .span_id("b7ad6b7169203331")
            .tenant_id("customer_123")
            .mcp_server("webfold-webfold")
            .tool_name("create_incident")
            .agent_name("claude-code")
            .protocol("mcp")
            .transport("streamable-http")
            .status(EventStatus::Success)
            .policy_decision(PolicyDecision::Allow)
            .build()
            .unwrap();
        sink.record(&event);
        assert_eq!(sink.events().len(), 1);
        assert_eq!(sink.events()[0].tool_name, "create_incident");
    }

    #[test]
    fn clickhouse_row_conversion_is_lossless_for_string_fields() {
        let event = AgentUsageEvent::builder()
            .trace_id("0af7651916cd43dd8448eb211c80319c")
            .span_id("b7ad6b7169203331")
            .tenant_id("customer_123")
            .mcp_server("webfold-webfold")
            .tool_name("create_incident")
            .agent_name("claude-code")
            .protocol("mcp")
            .transport("streamable-http")
            .status(EventStatus::Denied)
            .policy_decision(PolicyDecision::Deny)
            .duration_ms(284)
            .result_bytes(1832)
            .build()
            .unwrap();
        let row = ClickHouseRow::from(&event);
        assert_eq!(row.tool_name, "create_incident");
        assert_eq!(row.status, "denied");
        assert_eq!(row.policy_decision, "deny");
        assert_eq!(row.duration_ms, 284);
        assert_eq!(row.tenant_id, "customer_123");
    }

    #[test]
    fn clickhouse_sink_drain_clears() {
        let sink = ClickHouseSink::new();
        let event = AgentUsageEvent::builder()
            .trace_id("0af7651916cd43dd8448eb211c80319c")
            .span_id("b7ad6b7169203331")
            .tenant_id("customer_123")
            .mcp_server("webfold-webfold")
            .tool_name("create_incident")
            .agent_name("claude-code")
            .protocol("mcp")
            .transport("streamable-http")
            .status(EventStatus::Success)
            .build()
            .unwrap();
        sink.record(&event);
        assert_eq!(sink.rows().len(), 1);
        let drained = sink.drain();
        assert_eq!(drained.len(), 1);
        assert_eq!(sink.rows().len(), 0);
    }
}
