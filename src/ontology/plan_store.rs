//! The planner over the real store: facts read from the ontology, specs and goals kept in it,
//! and every planning decision and approval recorded durably.
//!
//! The initial state is the store's own facts: each entity's scalar properties, its schema,
//! and every edge, as `(subject, predicate, object)`. Action specs and incident goals are rows
//! in the same store, so they seal, load and replicate with it. Nothing about the plan lives in
//! memory only.
//!
//! Guarantees:
//! - **Every planning call leaves a record**, including the ones that fail. A `PlanRecord`
//!   names the content hashes (BLAKE3, from the chunk face) of the exact catalog, state and
//!   goal it planned from, so the inputs behind any plan can be read back and the plan re-run.
//! - **An approval is bound to the exact inputs.** The `plan_id` is the hash of catalog, state
//!   and goal. Change one fact and the id changes, so an old approval grants nothing against
//!   the new state.
//! - **An approval needs a pending step.** A grant is refused unless a recorded plan with that
//!   id has a deferred step for that action, and the approver is named.
//! - **Planner rows are never state.** Kinds under `plan:` are skipped when reading facts.
//!
//! Deliberately not here: executing actions or writing their effects into the store, expiring
//! approvals, or authenticating the approver (the caller supplies a verified identity).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::plan::{self, ActionSpec, ApprovalMode, Fact, PlanError, PlanStep};
use super::{Entity, PropertyValue};
use crate::Lorelake;

/// Row kinds owned by the planner. Reading facts skips every kind with this prefix.
pub const KIND_PREFIX: &str = "plan:";
pub const KIND_ACTION_SPEC: &str = "plan:action_spec";
pub const KIND_INCIDENT_GOAL: &str = "plan:incident_goal";
pub const KIND_RECORD: &str = "plan:record";
pub const KIND_GRANT: &str = "plan:grant";
/// Predicate carrying an entity's schema id as a fact.
pub const SCHEMA_PREDICATE: &str = "iotadb:schema";
/// What produced the plan, written into every record.
pub const PLANNER: &str = "iotadb strips-bfs 1";

/// The facts that must hold for an incident to count as resolved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct IncidentGoal {
    pub incident_kind: String,
    pub goal: Vec<Fact>,
}

/// One planning decision, immutable once written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct PlanRecord {
    /// Hash of catalog, state and goal. Approvals are keyed by this.
    pub plan_id: String,
    pub incident_kind: String,
    /// `optimistic` or `strict`.
    pub mode: String,
    pub catalog_digest: String,
    pub state_digest: String,
    pub goal_digest: String,
    /// `planned`, `needs_approval`, `no_plan` or `error`.
    pub outcome: String,
    pub steps: Vec<PlanStep>,
    /// Actions that still need a grant (strict mode, `needs_approval`).
    pub pending_approvals: Vec<String>,
    pub detail: String,
    pub planner: String,
    /// The authenticated principal that asked for this plan. Empty only for library callers
    /// that have no identity. A principal may not approve a step of a plan it requested.
    pub requested_by: String,
    pub at_millis: i64,
}

/// A named human's approval of one deferred step of one plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct ApprovalGrant {
    pub plan_id: String,
    pub action_type_id: String,
    pub approver: String,
    pub at_millis: i64,
}

/// Why a store operation was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    Plan(PlanError),
    BadInput(String),
    /// No recorded plan with this id has a deferred step for this action.
    NotPending {
        plan_id: String,
        action: String,
    },
    /// The approver is the principal that requested the plan.
    SelfApproval(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plan(e) => write!(f, "{e}"),
            Self::BadInput(m) => write!(f, "bad input: {m}"),
            Self::SelfApproval(p) => write!(f, "{p} requested this plan and may not approve it"),
            Self::NotPending { plan_id, action } => {
                write!(
                    f,
                    "plan {plan_id} has no pending step {action:?} to approve"
                )
            }
        }
    }
}

impl std::error::Error for StoreError {}

impl From<PlanError> for StoreError {
    fn from(e: PlanError) -> Self {
        Self::Plan(e)
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn scalar(v: &PropertyValue) -> Option<String> {
    match v {
        PropertyValue::String(s)
        | PropertyValue::Date(s)
        | PropertyValue::Url(s)
        | PropertyValue::Email(s)
        | PropertyValue::Phone(s)
        | PropertyValue::Text(s)
        | PropertyValue::Enum(s) => Some(s.clone()),
        PropertyValue::Number(n) => Some(format!("{n}")),
        PropertyValue::Boolean(b) => Some(b.to_string()),
        PropertyValue::Object(_) | PropertyValue::Array(_) | PropertyValue::Null => None,
    }
}

fn check_text(what: &str, s: &str) -> Result<(), StoreError> {
    if s.trim().is_empty() || s.len() > 512 {
        return Err(StoreError::BadInput(format!(
            "{what} must be 1 to 512 bytes"
        )));
    }
    Ok(())
}

/// The store's facts: entity schemas and scalar properties, and every edge.
pub fn state_facts(store: &Lorelake) -> BTreeSet<Fact> {
    let mut facts = BTreeSet::new();
    let keys: Vec<(String, String)> = store
        .rows
        .iter()
        .filter(|((kind, _), _)| !kind.starts_with(KIND_PREFIX))
        .map(|((kind, id), _)| (kind.clone(), id.clone()))
        .collect();
    for (kind, id) in keys {
        let Some(entity) = store.get_row::<Entity>(&kind, &id) else {
            continue;
        };
        facts.insert(Fact::new(
            entity.entity_id.clone(),
            SCHEMA_PREDICATE,
            entity.schema_id.clone(),
        ));
        for p in &entity.properties {
            if let Some(v) = scalar(&p.value) {
                facts.insert(Fact::new(entity.entity_id.clone(), p.name.clone(), v));
            }
        }
    }
    for ((from, to), rel) in store.edges.iter() {
        facts.insert(Fact::new(
            from.clone(),
            rel.relationship_type.clone(),
            to.clone(),
        ));
    }
    facts
}

/// Stores (or replaces) one action spec.
pub fn put_action_spec(store: &mut Lorelake, spec: &ActionSpec) -> Result<(), StoreError> {
    check_text("action_type_id", &spec.action_type_id)?;
    store.put_row(KIND_ACTION_SPEC, &spec.action_type_id, spec);
    Ok(())
}

/// Every stored action spec, ordered by id.
pub fn action_specs(store: &Lorelake) -> Vec<ActionSpec> {
    let mut ids: Vec<String> = store
        .rows
        .iter()
        .filter(|((kind, _), _)| kind == KIND_ACTION_SPEC)
        .map(|((_, id), _)| id.clone())
        .collect();
    ids.sort();
    ids.iter()
        .filter_map(|id| store.get_row::<ActionSpec>(KIND_ACTION_SPEC, id))
        .collect()
}

/// Stores (or replaces) the goal for an incident kind.
pub fn put_incident_goal(store: &mut Lorelake, goal: &IncidentGoal) -> Result<(), StoreError> {
    check_text("incident_kind", &goal.incident_kind)?;
    if goal.goal.is_empty() {
        return Err(StoreError::BadInput("goal has no facts".into()));
    }
    store.put_row(KIND_INCIDENT_GOAL, &goal.incident_kind, goal);
    Ok(())
}

pub fn incident_goal(store: &Lorelake, kind: &str) -> Option<IncidentGoal> {
    store.get_row::<IncidentGoal>(KIND_INCIDENT_GOAL, kind)
}

fn digest<T: Serialize>(store: &mut Lorelake, v: &T) -> Result<String, StoreError> {
    let bytes = serde_json::to_vec(v).map_err(|e| StoreError::BadInput(e.to_string()))?;
    Ok(store.chunks.put_chunk(&bytes))
}

/// The approvals granted for a plan id.
pub fn grants_for(store: &Lorelake, plan_id: &str) -> Vec<ApprovalGrant> {
    let prefix = format!("{plan_id}:");
    let mut ids: Vec<String> = store
        .rows
        .iter()
        .filter(|((kind, id), _)| kind == KIND_GRANT && id.starts_with(&prefix))
        .map(|((_, id), _)| id.clone())
        .collect();
    ids.sort();
    ids.iter()
        .filter_map(|id| store.get_row::<ApprovalGrant>(KIND_GRANT, id))
        .collect()
}

/// Every record written for a plan id, oldest first.
pub fn records_for(store: &Lorelake, plan_id: &str) -> Vec<PlanRecord> {
    let prefix = format!("{plan_id}@");
    let mut ids: Vec<String> = store
        .rows
        .iter()
        .filter(|((kind, id), _)| kind == KIND_RECORD && id.starts_with(&prefix))
        .map(|((_, id), _)| id.clone())
        .collect();
    ids.sort();
    ids.iter()
        .filter_map(|id| store.get_row::<PlanRecord>(KIND_RECORD, id))
        .collect()
}

/// Plans for an incident from the store's current facts, specs and goal, and records the
/// outcome. `strict` plans with only the approvals granted for these exact inputs; otherwise
/// every gated step is assumed and comes back deferred.
///
/// # Errors
///
/// Only when there is nothing to plan from: no goal for the incident, or no action specs.
/// A planner failure or an unreachable goal is returned as a record with that outcome.
pub fn plan_incident(
    store: &mut Lorelake,
    incident_kind: &str,
    strict: bool,
) -> Result<PlanRecord, StoreError> {
    plan_incident_at(store, incident_kind, strict, now_millis())
}

/// [`plan_incident`] with an explicit clock, so tests and replays are exact.
pub fn plan_incident_at(
    store: &mut Lorelake,
    incident_kind: &str,
    strict: bool,
    at_millis: i64,
) -> Result<PlanRecord, StoreError> {
    plan_incident_as(store, incident_kind, strict, "", at_millis)
}

/// [`plan_incident_at`] recording who asked.
pub fn plan_incident_as(
    store: &mut Lorelake,
    incident_kind: &str,
    strict: bool,
    requested_by: &str,
    at_millis: i64,
) -> Result<PlanRecord, StoreError> {
    let goal = incident_goal(store, incident_kind)
        .ok_or_else(|| PlanError::UnknownIncident(incident_kind.to_string()))?;
    let specs = action_specs(store);
    if specs.is_empty() {
        return Err(StoreError::BadInput("no action specs are stored".into()));
    }
    let state = state_facts(store);
    let catalog_digest = digest(store, &specs)?;
    let state_digest = digest(store, &state)?;
    let goal_digest = digest(store, &goal)?;
    let plan_id = digest(
        store,
        &(&catalog_digest, &state_digest, &goal_digest, incident_kind),
    )?;
    let mode = if strict {
        ApprovalMode::Strict {
            granted: grants_for(store, &plan_id)
                .into_iter()
                .map(|g| g.action_type_id)
                .collect(),
        }
    } else {
        ApprovalMode::Optimistic
    };
    let mut record = PlanRecord {
        plan_id: plan_id.clone(),
        incident_kind: incident_kind.to_string(),
        mode: if strict { "strict" } else { "optimistic" }.to_string(),
        catalog_digest,
        state_digest,
        goal_digest,
        outcome: String::new(),
        steps: Vec::new(),
        pending_approvals: Vec::new(),
        detail: String::new(),
        planner: PLANNER.to_string(),
        requested_by: requested_by.to_string(),
        at_millis,
    };
    match plan::plan(&specs, &state, &goal.goal, &mode) {
        Ok(p) => {
            record.outcome = "planned".into();
            record.steps = p.steps;
        }
        Err(PlanError::NeedsApproval(ids)) => {
            record.outcome = "needs_approval".into();
            record.pending_approvals = ids;
        }
        Err(PlanError::NoPlan) => {
            record.outcome = "no_plan".into();
            record.detail = PlanError::NoPlan.to_string();
        }
        Err(e) => {
            record.outcome = "error".into();
            record.detail = e.to_string();
        }
    }
    let id = format!("{plan_id}@{at_millis:020}");
    store.put_row(KIND_RECORD, &id, &record);
    Ok(record)
}

/// Records a named approver's grant for one deferred step of a recorded plan.
///
/// # Errors
///
/// `BadInput` for a blank approver, `NotPending` unless a recorded plan with this id has a
/// deferred step for the action.
pub fn grant_approval(
    store: &mut Lorelake,
    plan_id: &str,
    action_type_id: &str,
    approver: &str,
    at_millis: i64,
) -> Result<ApprovalGrant, StoreError> {
    check_text("approver", approver)?;
    if records_for(store, plan_id)
        .iter()
        .any(|r| !r.requested_by.is_empty() && r.requested_by == approver)
    {
        return Err(StoreError::SelfApproval(approver.to_string()));
    }
    let pending = records_for(store, plan_id).iter().any(|r| {
        r.steps
            .iter()
            .any(|s| s.deferred && s.action_type_id == action_type_id)
            || r.pending_approvals.iter().any(|a| a == action_type_id)
    });
    if !pending {
        return Err(StoreError::NotPending {
            plan_id: plan_id.to_string(),
            action: action_type_id.to_string(),
        });
    }
    let grant = ApprovalGrant {
        plan_id: plan_id.to_string(),
        action_type_id: action_type_id.to_string(),
        approver: approver.to_string(),
        at_millis,
    };
    store.put_row(KIND_GRANT, &format!("{plan_id}:{action_type_id}"), &grant);
    Ok(grant)
}

#[cfg(test)]
mod tests {
    use super::super::plan::Approval;
    use super::super::{Property, Relationship};
    use super::*;

    const SVC: &str = "service:search_indexer";

    fn entity(id: &str, schema: &str, props: Vec<Property>) -> Entity {
        Entity {
            entity_id: id.into(),
            schema_id: schema.into(),
            source_id: "test".into(),
            properties: props,
            confidence: 1.0,
            extracted_at: "2026-11-22T00:00:00Z".into(),
        }
    }

    fn prop(name: &str, v: &str) -> Property {
        Property::new(name, PropertyValue::Enum(v.into()))
    }

    /// A store holding the incident scenario. `with_target` controls the one fact the
    /// rollback depends on, so the negative control is the same store minus that fact.
    fn scenario(with_target: bool) -> Lorelake {
        let mut s = Lorelake::default();
        s.put_row(
            "Service",
            SVC,
            &entity(
                SVC,
                "Service",
                vec![
                    prop("status", "degraded"),
                    prop("has_deployment", "deploy:v2_4_1"),
                ],
            ),
        );
        if with_target {
            s.put_relationship(Relationship {
                relationship_id: "r1".into(),
                from_entity_id: "deploy:v2_4_1".into(),
                to_entity_id: "deploy:v2_4_0".into(),
                relationship_type: "has_rollback_target".into(),
                properties: vec![],
            });
        }
        for spec in [
            ActionSpec {
                action_type_id: "action_throttle_egress".into(),
                preconditions: vec![Fact::new(SVC, "status", "degraded")],
                adds: vec![Fact::new(SVC, "egress_rate", "throttled_50pct")],
                retracts: vec![],
                approval: Approval::Autonomous,
            },
            ActionSpec {
                action_type_id: "action_rollback_deployment".into(),
                preconditions: vec![
                    Fact::new(SVC, "has_deployment", "deploy:v2_4_1"),
                    Fact::new("deploy:v2_4_1", "has_rollback_target", "deploy:v2_4_0"),
                ],
                adds: vec![
                    Fact::new(SVC, "has_deployment", "deploy:v2_4_0"),
                    Fact::new(SVC, "status", "healthy"),
                ],
                retracts: vec![
                    Fact::new(SVC, "has_deployment", "deploy:v2_4_1"),
                    Fact::new(SVC, "status", "degraded"),
                ],
                approval: Approval::Required,
            },
        ] {
            put_action_spec(&mut s, &spec).expect("spec");
        }
        put_incident_goal(
            &mut s,
            &IncidentGoal {
                incident_kind: "HighLatencySpike".into(),
                goal: vec![
                    Fact::new(SVC, "status", "healthy"),
                    Fact::new(SVC, "egress_rate", "throttled_50pct"),
                ],
            },
        )
        .expect("goal");
        s
    }

    fn ids(r: &PlanRecord) -> Vec<&str> {
        r.steps.iter().map(|s| s.action_type_id.as_str()).collect()
    }

    #[test]
    fn facts_come_from_the_store_and_planner_rows_are_not_state() {
        let s = scenario(true);
        let facts = state_facts(&s);
        assert!(facts.contains(&Fact::new(SVC, "status", "degraded")));
        assert!(facts.contains(&Fact::new(SVC, SCHEMA_PREDICATE, "Service")));
        assert!(facts.contains(&Fact::new(
            "deploy:v2_4_1",
            "has_rollback_target",
            "deploy:v2_4_0"
        )));
        assert!(facts.iter().all(|f| !f.subject.starts_with(KIND_PREFIX)));
        assert_eq!(facts.len(), 4);
    }

    #[test]
    fn a_plan_is_recorded_with_the_hashes_of_its_inputs() {
        let mut s = scenario(true);
        let r = plan_incident_at(&mut s, "HighLatencySpike", false, 1).expect("plan");
        assert_eq!(r.outcome, "planned");
        assert_eq!(
            ids(&r),
            ["action_throttle_egress", "action_rollback_deployment"]
        );
        assert!(r.steps[1].deferred);
        for h in [
            &r.catalog_digest,
            &r.state_digest,
            &r.goal_digest,
            &r.plan_id,
        ] {
            assert_eq!(h.len(), 64, "blake3 hex");
        }
        // the exact inputs are retrievable by hash
        let bytes = s.chunks.get_chunk(&r.state_digest).expect("state chunk");
        let facts: BTreeSet<Fact> = serde_json::from_slice(bytes).expect("state json");
        assert_eq!(facts, state_facts(&s));
        assert_eq!(records_for(&s, &r.plan_id), vec![r]);
    }

    #[test]
    fn approval_flows_from_pending_to_granted_and_is_bound_to_the_state() {
        let mut s = scenario(true);
        let optimistic = plan_incident_at(&mut s, "HighLatencySpike", false, 1).expect("plan");
        let strict = plan_incident_at(&mut s, "HighLatencySpike", true, 2).expect("strict");
        assert_eq!(strict.outcome, "needs_approval");
        assert_eq!(strict.pending_approvals, ["action_rollback_deployment"]);
        assert_eq!(strict.plan_id, optimistic.plan_id);

        grant_approval(
            &mut s,
            &optimistic.plan_id,
            "action_rollback_deployment",
            "ops@example",
            3,
        )
        .expect("grant");
        let after = plan_incident_at(&mut s, "HighLatencySpike", true, 4).expect("strict");
        assert_eq!(after.outcome, "planned");
        assert!(after.steps.iter().all(|st| !st.deferred));

        // one fact changes: the id changes and the old grant no longer applies
        s.put_row(
            "Service",
            SVC,
            &entity(
                SVC,
                "Service",
                vec![
                    prop("status", "degraded"),
                    prop("has_deployment", "deploy:v2_4_1"),
                    prop("region", "syd"),
                ],
            ),
        );
        let moved = plan_incident_at(&mut s, "HighLatencySpike", true, 5).expect("strict");
        assert_ne!(moved.plan_id, optimistic.plan_id);
        assert_eq!(moved.outcome, "needs_approval");
    }

    #[test]
    fn a_grant_needs_a_named_approver_and_a_pending_step() {
        let mut s = scenario(true);
        let r = plan_incident_at(&mut s, "HighLatencySpike", false, 1).expect("plan");
        assert!(matches!(
            grant_approval(&mut s, &r.plan_id, "action_rollback_deployment", "  ", 2),
            Err(StoreError::BadInput(_))
        ));
        // an autonomous step is not pending
        assert!(matches!(
            grant_approval(&mut s, &r.plan_id, "action_throttle_egress", "ops", 2),
            Err(StoreError::NotPending { .. })
        ));
        // a plan id that was never recorded
        assert!(matches!(
            grant_approval(
                &mut s,
                "0".repeat(64).as_str(),
                "action_rollback_deployment",
                "ops",
                2
            ),
            Err(StoreError::NotPending { .. })
        ));
        assert!(grants_for(&s, &r.plan_id).is_empty());
    }

    #[test]
    fn removing_the_rollback_target_fact_ends_in_a_recorded_no_plan() {
        let mut s = scenario(false);
        let r = plan_incident_at(&mut s, "HighLatencySpike", false, 1).expect("record");
        assert_eq!(r.outcome, "no_plan");
        assert!(r.steps.is_empty());
        assert_eq!(records_for(&s, &r.plan_id).len(), 1);
    }

    #[test]
    fn nothing_to_plan_from_is_an_error_not_a_record() {
        let mut s = scenario(true);
        assert_eq!(
            plan_incident_at(&mut s, "Unregistered", false, 1),
            Err(StoreError::Plan(PlanError::UnknownIncident(
                "Unregistered".into()
            )))
        );
        let mut empty = Lorelake::default();
        assert!(matches!(
            plan_incident_at(&mut empty, "X", false, 1),
            Err(StoreError::Plan(PlanError::UnknownIncident(_)))
        ));
    }

    #[test]
    fn specs_goals_records_and_grants_survive_seal_and_load() {
        let mut s = scenario(true);
        let r = plan_incident_at(&mut s, "HighLatencySpike", false, 1).expect("plan");
        grant_approval(
            &mut s,
            &r.plan_id,
            "action_rollback_deployment",
            "ops@example",
            2,
        )
        .expect("grant");
        let dir = tempfile::tempdir().expect("tempdir");
        crate::seal_to_dir(&s, dir.path()).expect("seal");
        let (a, b, c) = s.chunk_size;
        let mut back = crate::load_from_dir(a, b, c, dir.path())
            .expect("load")
            .expect("a sealed store");
        assert_eq!(action_specs(&back), action_specs(&s));
        assert_eq!(
            incident_goal(&back, "HighLatencySpike"),
            incident_goal(&s, "HighLatencySpike")
        );
        assert_eq!(records_for(&back, &r.plan_id), vec![r.clone()]);
        assert_eq!(grants_for(&back, &r.plan_id).len(), 1);
        let again = plan_incident_at(&mut back, "HighLatencySpike", true, 3).expect("strict");
        assert_eq!(again.plan_id, r.plan_id);
        assert_eq!(again.outcome, "planned");
    }
}
