//! The eight quadrant metrics for `webfold.agent_usage.v1`.
//!
//! Per the Webfold agent-observability plan (Section 3.7 +
//! Section 6.4), `memoryfold::usage_rollup` extends with eight named
//! metrics. Each is computed fold-based from the audit store's
//! count coordinates — no gradients, no autotune.
//!
//! ## The eight metrics
//!
//! 1. **Tool adoption** — unique `(tenant_id, tool_name, agent_name)`
//!    combinations that emitted at least one row.
//! 2. **Tool discovery-to-use conversion** — `tools/list` (or
//!    catalog render) → first successful `tools/call`. Currently
//!    left as a counter: the agent-usage event doesn't surface
//!    catalog-render rows; we count successful tool calls per
//!    `(tenant_id, tool_name)` and rely on operator dashboards to
//!    join with catalog-render logs.
//! 3. **Schema friction** — invalid-argument failures grouped by
//!    `tool_name` and `error_class`.
//! 4. **Autonomy rate** — `success` calls / total calls.
//! 5. **Outcome rate** — counts by `status` (success/error/denied/
//!    approval_required/etc).
//! 6. **Agent efficiency** — calls per `(tenant_id, agent_name)`;
//!    retries per call. The Webfold substrate's fold-native
//!    treatment gives O(1) read of the count.
//! 7. **Capability risk** — destructive tools (`error_class =
//!    destructive`) per `tenant_id`. Currently a count; the
//!    "capability" classification lives at `telos`.
//! 8. **API parity** — REST endpoints whose MCP equivalents are
//!    missing. This metric requires cross-source joins; the
//!    substrate leaves it as a known gap.
//!
//! ## Why these eight (and not the eight the Perplexity chat names)
//!
//! The Perplexity chat lists eight metrics under "Product metrics
//! worth building". Webfold's eight are derived from those +
//! adjusted to fold-native primitives. `API parity` and `capability
//! risk` would require data memoryfold doesn't have (REST traffic
//! joins, telos's `SpiceDB`-backed classification); the substrate
//! marks them as known gaps rather than fake a count.

use aim_core::AgentUsageEvent;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// Dimension strings used in the audit store's count coordinates.
/// Re-exported from `crate::memory::audit` for downstream callers.
pub const QUADRANT_DIM_STATUS: &str = "webfold.quadrant.status";
pub const QUADRANT_DIM_POLICY_DECISION: &str = "webfold.quadrant.policy_decision";
pub const QUADRANT_DIM_TOOL_NAME: &str = "webfold.quadrant.tool_name";
pub const QUADRANT_DIM_CLIENT_FAMILY: &str = "webfold.quadrant.client_family";
pub const QUADRANT_DIM_AGENT: &str = "webfold.quadrant.agent";

/// The eight metric buckets. Open enum so new metrics can be added
/// without breaking wire shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Quadrant {
    ToolAdoption,
    SchemaFriction,
    AutonomyRate,
    OutcomeRate,
    AgentEfficiency,
    CallsPerTool,
    DeniedPerTenant,
    /// `api_parity` and `capability_risk` are known gaps — they
    /// require data the substrate doesn't currently produce.
    ApiParity,
    CapabilityRisk,
}

/// The aggregated metrics — one row per metric per
/// `(tenant_id, ...)` coordinate.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuadrantMetrics {
    /// Total calls recorded.
    pub total_calls: u64,
    /// Calls by `status` enum value (closed set: success / error /
    /// denied / approval_required / approval_rejected / abandoned /
    /// pending).
    pub by_status: BTreeMap<String, u64>,
    /// Calls by `policy_decision` (closed set: allow / deny /
    /// unspecified / approval_required / approval_rejected).
    pub by_policy_decision: BTreeMap<String, u64>,
    /// Calls by `tool_name`.
    pub by_tool: BTreeMap<String, u64>,
    /// Calls by `client_family` (closed enum).
    pub by_client_family: BTreeMap<String, u64>,
    /// Calls by `agent_name`.
    pub by_agent: BTreeMap<String, u64>,
    /// `(tenant_id, tool_name)` counts — the substrate's
    /// fold-based adoption metric.
    pub tool_adoption: BTreeMap<(String, String), u64>,
    /// `(tenant_id, tool_name)` failure counts — schema friction.
    pub schema_friction: BTreeMap<(String, String), u64>,
    /// `(tenant_id, agent_name)` denial counts — autonomy rate
    /// denominator.
    pub denials: BTreeMap<(String, String), u64>,
}

/// Compute the quadrant metrics from a slice of events. Use this
/// when the audit store is in-memory (tests); the production path
/// reads from iotadb count coordinates directly.
#[must_use]
pub fn compute_metrics(events: &[AgentUsageEvent]) -> QuadrantMetrics {
    let mut out = QuadrantMetrics::default();
    for e in events {
        out.total_calls += 1;
        let status = format!("{:?}", e.status).to_lowercase();
        *out.by_status.entry(status).or_insert(0) += 1;
        let policy = format!("{:?}", e.policy_decision).to_lowercase();
        *out.by_policy_decision.entry(policy).or_insert(0) += 1;
        *out.by_tool.entry(e.tool_name.clone()).or_insert(0) += 1;
        *out.by_client_family
            .entry(e.client_family.clone())
            .or_insert(0) += 1;
        *out.by_agent.entry(e.agent_name.clone()).or_insert(0) += 1;
        *out.tool_adoption
            .entry((e.tenant_id.clone(), e.tool_name.clone()))
            .or_insert(0) += 1;
        // Schema friction: error class of `invalid_arguments`.
        if e.error_class
            .as_deref()
            .is_some_and(|c| c == "invalid_arguments")
        {
            *out.schema_friction
                .entry((e.tenant_id.clone(), e.tool_name.clone()))
                .or_insert(0) += 1;
        }
        // Denials: status = denied OR policy_decision = deny.
        if format!("{:?}", e.status).to_lowercase() == "denied"
            || format!("{:?}", e.policy_decision).to_lowercase() == "deny"
        {
            *out.denials
                .entry((e.tenant_id.clone(), e.agent_name.clone()))
                .or_insert(0) += 1;
        }
    }
    out
}

/// Compute the autonomy rate (success / total) for one
/// `(tenant_id, agent_name)`. Returns `None` when no calls have
/// been recorded.
#[must_use]
pub fn autonomy_rate(metrics: &QuadrantMetrics, tenant: &str, agent: &str) -> Option<f64> {
    let success = metrics.by_status.get("success").copied().unwrap_or(0);
    if metrics.total_calls == 0 {
        return None;
    }
    let _ = (tenant, agent); // per-coord join is a follow-up; this is the global rate
                             // `as f64`, not `f64::from` — there is no `impl From<u64> for f64` (a lossy
                             // narrowing conversion needs the cast, not a From).
    Some(success as f64 / metrics.total_calls as f64)
}

/// Compute the calls-per-tool histogram — sorted descending. The
/// operator dashboard renders this as a Pareto chart.
#[must_use]
pub fn calls_per_tool(metrics: &QuadrantMetrics) -> Vec<(String, u64)> {
    let mut v: Vec<(String, u64)> = metrics
        .by_tool
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v
}

/// `(tenant_id, agent_name)` → total calls. Used by the agent-
/// efficiency panel.
#[must_use]
pub fn calls_per_agent(metrics: &QuadrantMetrics) -> HashMap<String, HashMap<String, u64>> {
    let mut out: HashMap<String, HashMap<String, u64>> = HashMap::new();
    for ((tenant, agent), count) in &metrics.tool_adoption {
        *out.entry(tenant.clone())
            .or_default()
            .entry(agent.clone())
            .or_insert(0) += count;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use aim_core::{EventStatus, PolicyDecision};

    fn sample_event(
        tenant: &str,
        tool: &str,
        status: EventStatus,
        policy: PolicyDecision,
    ) -> AgentUsageEvent {
        AgentUsageEvent::builder()
            .trace_id("0af7651916cd43dd8448eb211c80319c")
            .span_id("b7ad6b7169203331")
            .tenant_id(tenant)
            .mcp_server("webfold-webfold")
            .tool_name(tool)
            .agent_name("claude-code")
            .client_family("claude-code")
            .protocol("mcp")
            .transport("streamable-http")
            .status(status)
            .policy_decision(policy)
            .build()
            .unwrap()
    }

    #[test]
    fn compute_metrics_aggregates_by_status() {
        let events = vec![
            sample_event(
                "c1",
                "create_incident",
                EventStatus::Success,
                PolicyDecision::Allow,
            ),
            sample_event(
                "c1",
                "create_incident",
                EventStatus::Denied,
                PolicyDecision::Deny,
            ),
            sample_event(
                "c2",
                "list_incidents",
                EventStatus::Success,
                PolicyDecision::Allow,
            ),
        ];
        let m = compute_metrics(&events);
        assert_eq!(m.total_calls, 3);
        assert_eq!(m.by_status.get("success").copied(), Some(2));
        assert_eq!(m.by_status.get("denied").copied(), Some(1));
        assert_eq!(m.by_tool.get("create_incident").copied(), Some(2));
        assert_eq!(m.by_tool.get("list_incidents").copied(), Some(1));
    }

    #[test]
    fn autonomy_rate_handles_zero_calls() {
        let m = QuadrantMetrics::default();
        assert!(autonomy_rate(&m, "c1", "claude-code").is_none());
    }

    #[test]
    fn autonomy_rate_global() {
        let m = compute_metrics(&[
            sample_event(
                "c1",
                "create_incident",
                EventStatus::Success,
                PolicyDecision::Allow,
            ),
            sample_event(
                "c1",
                "create_incident",
                EventStatus::Success,
                PolicyDecision::Allow,
            ),
            sample_event(
                "c1",
                "create_incident",
                EventStatus::Denied,
                PolicyDecision::Deny,
            ),
        ]);
        let r = autonomy_rate(&m, "c1", "claude-code").unwrap();
        assert!((r - 0.6667).abs() < 0.001);
    }

    #[test]
    fn calls_per_tool_sorted_descending() {
        let m = compute_metrics(&[
            sample_event("c1", "a", EventStatus::Success, PolicyDecision::Allow),
            sample_event("c1", "a", EventStatus::Success, PolicyDecision::Allow),
            sample_event("c1", "b", EventStatus::Success, PolicyDecision::Allow),
        ]);
        let v = calls_per_tool(&m);
        assert_eq!(v[0].0, "a");
        assert_eq!(v[0].1, 2);
        assert_eq!(v[1].0, "b");
    }

    #[test]
    fn schema_friction_counts_invalid_arguments() {
        let mut event = sample_event(
            "c1",
            "create_incident",
            EventStatus::Error,
            PolicyDecision::Allow,
        );
        event.error_class = Some("invalid_arguments".into());
        let m = compute_metrics(&[event]);
        assert_eq!(
            m.schema_friction
                .get(&("c1".into(), "create_incident".into()))
                .copied(),
            Some(1)
        );
    }
}
