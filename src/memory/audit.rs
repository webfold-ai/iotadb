//! `memoryfold::audit` — the `webfold.agent_usage.v1` audit store.
//!
//! Per the Webfold agent-observability plan (Phase 6.1,
//! `~/projects/webfold/drafts/agent-observability-stack/README.md`).
//! `memoryfold` is the canonical sink for agent-usage rows emitted
//! by `conduit`, `webfold-mcp-sdk`, and `aim-broker`. This module
//! provides:
//!
//! - [`AgentUsageSink`] — the trait memoryfold exposes to consumers
//!   (`conduit::federation`, `webfold-mcp-sdk`, etc.).
//! - [`LorelakeAuditSink`] — the production sink, backed by
//!   iotadb's Lorelake (one count + one note coordinate per row).
//! - [`InMemoryAuditSink`] — testing sink (clone-and-inspect).
//! - [`ClickHouseSink`] — feature `clickhouse`, behind a flag.
//!
//! ## Schema mapping (webfold.agent_usage.v1 → Lorelake coordinates)
//!
//! One event maps to two Lorelake entries:
//!
//! 1. A `note` (string blob) with the full JSON event, keyed by
//!    `trace_id`. Query: `read_note("webfold.agent_usage.v1", trace_id)`.
//! 2. A `count` (B/U fold) on each rollup dimension. The eight
//!    metrics in [`quadrant_metrics`] are derived from these
//!    folds via [`UsageRollup::quadrant_metrics`].
pub mod quadrant;
pub mod sink;

pub use quadrant::{
    Quadrant, QuadrantMetrics, QUADRANT_DIM_AGENT, QUADRANT_DIM_CLIENT_FAMILY,
    QUADRANT_DIM_POLICY_DECISION, QUADRANT_DIM_STATUS, QUADRANT_DIM_TOOL_NAME,
};
pub use sink::{AgentUsageSink, InMemoryAuditSink, LorelakeAuditSink};
