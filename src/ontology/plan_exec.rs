//! Executing a recorded plan: a run ledger, an executor seam, and effect write-back.
//!
//! A run takes a plan id that is already recorded and approved, and walks its steps. Nothing
//! here performs an action itself; an [`ActionExecutor`] does that, and this module decides
//! whether it may, records that it did, and writes the declared effects into the store.
//!
//! Guarantees:
//! - **A run starts only from the exact state that was planned.** `start_run` plans again,
//!   strictly, and requires the new plan id to equal the requested one. A changed fact, spec
//!   or goal changes the id, so an old plan or an old approval cannot be replayed.
//! - **Every step is checked again at the moment it runs**: its preconditions must hold in
//!   the current state, and a gated action must still have its grant.
//! - **Intent is recorded before the action, the result after.** A `started` row exists
//!   before the executor is called. If the process dies in between, the run stays
//!   `step_in_flight` and nothing continues it: the operator sees it and calls
//!   [`abandon_run`]. The action may or may not have happened, and the ledger says so
//!   rather than guessing.
//! - **A failed step writes no effects and ends the run.** There is no automatic retry and
//!   no rollback; the executor may have changed the outside world, and only a person knows
//!   what to do about that.
//! - **Effects are written only after the executor reports success, and all or nothing.**
//!   Every effect is resolved against the store before the first write, so a spec whose
//!   effects cannot be placed leaves the store untouched.
//! - **One run per plan at a time.**
//!
//! # How a fact becomes a write
//!
//! State facts are `(entity, property, value)` for scalar properties and `(from, type, to)`
//! for edges (see `state_facts`). The inverse, per effect:
//! - a retracted fact removes the entity's property if it holds that value, else the edge of
//!   that type between the two ids, else nothing (a delete of an absent fact is a no-op, as
//!   in PDDL);
//! - an added fact replaces the property if the entity already has one of that name, else
//!   creates an edge when the value is the id of an entity in the store, else creates a
//!   property. It is refused when the subject is not an entity and the value is not one
//!   either, or when the predicate is the schema predicate.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::plan::{ActionSpec, Approval, Fact};
use super::plan_store::{
    action_specs, grants_for, plan_incident_as, records_for, state_facts, KIND_PREFIX,
    SCHEMA_PREDICATE,
};
use super::{Entity, Property, PropertyValue, Relationship};
use crate::Lorelake;

pub const KIND_RUN: &str = "plan:run";
pub const KIND_STEP: &str = "plan:step";

/// What an executor is told about the step it is running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepContext {
    pub plan_id: String,
    pub run_id: String,
    pub step_index: usize,
    pub action_type_id: String,
    /// The authenticated principal that started the run.
    pub principal: String,
    /// Stable for this step of this run. An executor that talks to another system should
    /// pass it along so a repeated delivery does not repeat the action.
    pub idempotency_key: String,
}

/// Performs one action. It must not touch the ontology store; effects are written back by
/// [`finish_step`] once it returns `Ok`.
pub trait ActionExecutor: Send + Sync {
    /// # Errors
    ///
    /// A message describing why the action did not complete. The run ends at this step.
    fn execute(&self, ctx: &StepContext) -> Result<(), String>;

    /// Whether this executor can run the action at all. A run is refused up front when any of
    /// its steps cannot be run, rather than failing half way through.
    fn handles(&self, _action_type_id: &str) -> bool {
        true
    }
}

/// One run of one plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct RunRecord {
    pub run_id: String,
    pub plan_id: String,
    pub incident_kind: String,
    pub principal: String,
    /// The action ids to run, in order.
    pub steps: Vec<String>,
    /// Index of the next step to start.
    pub next_step: i64,
    /// A step has started and has not reported yet.
    pub step_in_flight: bool,
    /// `running`, `succeeded`, `failed` or `abandoned`.
    pub status: String,
    pub detail: String,
    pub started_at_millis: i64,
    pub updated_at_millis: i64,
}

/// One step of a run, immutable once written. `started` is replaced in place by its outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct StepRecord {
    pub run_id: String,
    pub plan_id: String,
    pub step_index: i64,
    pub action_type_id: String,
    pub principal: String,
    /// `started`, `succeeded` or `failed`.
    pub status: String,
    pub detail: String,
    pub at_millis: i64,
}

/// Why a run operation was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecError {
    /// No recorded plan has this id.
    UnknownPlan(String),
    UnknownRun(String),
    /// The state, specs or goal changed since the plan was recorded.
    Stale {
        requested: String,
        current: String,
    },
    /// The plan as it stands cannot run: no steps, no plan, or a step still lacks approval.
    NotRunnable(String),
    /// An unfinished run already exists for this plan.
    AlreadyRunning(String),
    /// The run is not `running`.
    NotRunning {
        run_id: String,
        status: String,
    },
    /// A step has started and not reported; it must report or the run must be abandoned.
    StepInFlight(String),
    /// `finish_step` with no step in flight.
    NoStepInFlight(String),
    Store(String),
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownPlan(p) => write!(f, "no recorded plan {p}"),
            Self::UnknownRun(r) => write!(f, "no run {r}"),
            Self::Stale { requested, current } => write!(
                f,
                "plan {requested} is stale: the same inputs now give plan {current}"
            ),
            Self::NotRunnable(why) => write!(f, "plan cannot run: {why}"),
            Self::AlreadyRunning(r) => write!(f, "run {r} is still active for this plan"),
            Self::NotRunning { run_id, status } => write!(f, "run {run_id} is {status}"),
            Self::StepInFlight(r) => write!(f, "run {r} has a step in flight"),
            Self::NoStepInFlight(r) => write!(f, "run {r} has no step in flight"),
            Self::Store(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for ExecError {}

/// The next thing to do in a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Next {
    /// Call the executor, then [`finish_step`].
    Step(StepContext),
    /// Every step has run.
    Done,
}

fn run_row(store: &Lorelake, run_id: &str) -> Result<RunRecord, ExecError> {
    store
        .get_row::<RunRecord>(KIND_RUN, run_id)
        .ok_or_else(|| ExecError::UnknownRun(run_id.to_string()))
}

/// A run by id.
pub fn run(store: &Lorelake, run_id: &str) -> Option<RunRecord> {
    store.get_row::<RunRecord>(KIND_RUN, run_id)
}

/// Every run of a plan, oldest first.
pub fn runs_for(store: &Lorelake, plan_id: &str) -> Vec<RunRecord> {
    let prefix = format!("{plan_id}~");
    let mut ids: Vec<String> = store
        .rows
        .iter()
        .filter(|((kind, id), _)| kind == KIND_RUN && id.starts_with(&prefix))
        .map(|((_, id), _)| id.clone())
        .collect();
    ids.sort();
    ids.iter()
        .filter_map(|id| store.get_row::<RunRecord>(KIND_RUN, id))
        .collect()
}

/// The step rows of a run, in step order.
pub fn steps_of(store: &Lorelake, run_id: &str) -> Vec<StepRecord> {
    let prefix = format!("{run_id}#");
    let mut ids: Vec<String> = store
        .rows
        .iter()
        .filter(|((kind, id), _)| kind == KIND_STEP && id.starts_with(&prefix))
        .map(|((_, id), _)| id.clone())
        .collect();
    ids.sort();
    ids.iter()
        .filter_map(|id| store.get_row::<StepRecord>(KIND_STEP, id))
        .collect()
}

fn step_id(run_id: &str, index: i64) -> String {
    format!("{run_id}#{index:06}")
}

fn put_step(
    store: &mut Lorelake,
    run: &RunRecord,
    index: i64,
    status: &str,
    detail: &str,
    at: i64,
) {
    let action = usize::try_from(index)
        .ok()
        .and_then(|i| run.steps.get(i))
        .cloned()
        .unwrap_or_default();
    let rec = StepRecord {
        run_id: run.run_id.clone(),
        plan_id: run.plan_id.clone(),
        step_index: index,
        action_type_id: action,
        principal: run.principal.clone(),
        status: status.to_string(),
        detail: detail.to_string(),
        at_millis: at,
    };
    store.put_row(KIND_STEP, &step_id(&run.run_id, index), &rec);
}

fn put_run(store: &mut Lorelake, run: &RunRecord) {
    store.put_row(KIND_RUN, &run.run_id, run);
}

/// Starts a run of a recorded plan.
///
/// Plans again, strictly, as `principal`, and requires the result to be the same plan with
/// every step approved. That re-plan is itself recorded.
///
/// # Errors
///
/// `UnknownPlan`, `Stale`, `NotRunnable`, `AlreadyRunning`.
pub fn start_run(
    store: &mut Lorelake,
    plan_id: &str,
    principal: &str,
    now: i64,
) -> Result<RunRecord, ExecError> {
    if principal.trim().is_empty() {
        return Err(ExecError::Store("a run needs a named principal".into()));
    }
    let kind = records_for(store, plan_id)
        .last()
        .map(|r| r.incident_kind.clone())
        .ok_or_else(|| ExecError::UnknownPlan(plan_id.to_string()))?;
    if let Some(active) = runs_for(store, plan_id)
        .into_iter()
        .find(|r| r.status == "running")
    {
        return Err(ExecError::AlreadyRunning(active.run_id));
    }
    let fresh = plan_incident_as(store, &kind, true, principal, now)
        .map_err(|e| ExecError::Store(e.to_string()))?;
    if fresh.plan_id != plan_id {
        return Err(ExecError::Stale {
            requested: plan_id.to_string(),
            current: fresh.plan_id,
        });
    }
    if fresh.outcome != "planned" {
        let why = if fresh.outcome == "needs_approval" {
            format!(
                "approval still needed for {}",
                fresh.pending_approvals.join(", ")
            )
        } else {
            format!("outcome is {}: {}", fresh.outcome, fresh.detail)
        };
        return Err(ExecError::NotRunnable(why));
    }
    if fresh.steps.is_empty() {
        return Err(ExecError::NotRunnable("the goal already holds".into()));
    }
    if fresh.steps.iter().any(|s| s.deferred) {
        return Err(ExecError::NotRunnable("a step is still deferred".into()));
    }
    let record = RunRecord {
        run_id: format!("{plan_id}~{now:020}"),
        plan_id: plan_id.to_string(),
        incident_kind: kind,
        principal: principal.to_string(),
        steps: fresh
            .steps
            .iter()
            .map(|s| s.action_type_id.clone())
            .collect(),
        next_step: 0,
        step_in_flight: false,
        status: "running".into(),
        detail: String::new(),
        started_at_millis: now,
        updated_at_millis: now,
    };
    put_run(store, &record);
    Ok(record)
}

fn fail_run(store: &mut Lorelake, mut run: RunRecord, status: &str, detail: &str, now: i64) {
    run.status = status.to_string();
    run.detail = detail.to_string();
    run.step_in_flight = false;
    run.updated_at_millis = now;
    put_run(store, &run);
}

/// Checks the next step and records that it is starting.
///
/// # Errors
///
/// `NotRunning`, `StepInFlight`, and `NotRunnable` when the step's precondition no longer
/// holds or its grant is gone; the run is marked failed in that case.
pub fn begin_step(store: &mut Lorelake, run_id: &str, now: i64) -> Result<Next, ExecError> {
    let mut run = run_row(store, run_id)?;
    if run.status != "running" {
        return Err(ExecError::NotRunning {
            run_id: run_id.to_string(),
            status: run.status,
        });
    }
    if run.step_in_flight {
        return Err(ExecError::StepInFlight(run_id.to_string()));
    }
    let index = run.next_step;
    let Some(action) = usize::try_from(index)
        .ok()
        .and_then(|i| run.steps.get(i))
        .cloned()
    else {
        run.status = "succeeded".into();
        run.updated_at_millis = now;
        put_run(store, &run);
        return Ok(Next::Done);
    };
    let Some(spec) = action_specs(store)
        .into_iter()
        .find(|s| s.action_type_id == action)
    else {
        put_step(store, &run, index, "failed", "action spec is gone", now);
        fail_run(store, run, "failed", "action spec is gone", now);
        return Err(ExecError::NotRunnable(format!("no spec for {action}")));
    };
    let state = state_facts(store);
    if let Some(missing) = spec.preconditions.iter().find(|f| !state.contains(*f)) {
        let why = format!(
            "precondition ({} {} {}) no longer holds",
            missing.subject, missing.predicate, missing.object
        );
        put_step(store, &run, index, "failed", &why, now);
        fail_run(store, run, "failed", &why, now);
        return Err(ExecError::NotRunnable(why));
    }
    if spec.approval == Approval::Required
        && !grants_for(store, &run.plan_id)
            .iter()
            .any(|g| g.action_type_id == action)
    {
        let why = format!("approval for {action} is gone");
        put_step(store, &run, index, "failed", &why, now);
        fail_run(store, run, "failed", &why, now);
        return Err(ExecError::NotRunnable(why));
    }
    put_step(store, &run, index, "started", "", now);
    run.step_in_flight = true;
    run.updated_at_millis = now;
    put_run(store, &run);
    Ok(Next::Step(StepContext {
        plan_id: run.plan_id.clone(),
        run_id: run.run_id.clone(),
        step_index: usize::try_from(index).unwrap_or(0),
        action_type_id: action,
        principal: run.principal.clone(),
        idempotency_key: format!("{}#{index}", run.run_id),
    }))
}

/// Records the executor's result for the step in flight. On `Ok` the step's effects are
/// written; on `Err` nothing is written and the run ends.
///
/// # Errors
///
/// `NoStepInFlight`, `NotRunning`. If the executor succeeded but its effects cannot be
/// placed, the run is marked `failed` and the error says the action did run.
pub fn finish_step(
    store: &mut Lorelake,
    run_id: &str,
    result: Result<(), String>,
    now: i64,
) -> Result<RunRecord, ExecError> {
    let mut run = run_row(store, run_id)?;
    if run.status != "running" {
        return Err(ExecError::NotRunning {
            run_id: run_id.to_string(),
            status: run.status,
        });
    }
    if !run.step_in_flight {
        return Err(ExecError::NoStepInFlight(run_id.to_string()));
    }
    let index = run.next_step;
    let action = usize::try_from(index)
        .ok()
        .and_then(|i| run.steps.get(i))
        .cloned()
        .unwrap_or_default();
    match result {
        Err(msg) => {
            put_step(store, &run, index, "failed", &msg, now);
            fail_run(store, run.clone(), "failed", &msg, now);
        }
        Ok(()) => {
            let spec = action_specs(store)
                .into_iter()
                .find(|s| s.action_type_id == action);
            let applied = match spec {
                Some(spec) => apply_effects(store, &spec),
                None => Err("action spec is gone".to_string()),
            };
            match applied {
                Err(msg) => {
                    let why = format!("the action ran but its effects were not written: {msg}");
                    put_step(store, &run, index, "failed", &why, now);
                    fail_run(store, run, "failed", &why, now);
                    return Err(ExecError::Store(why));
                }
                Ok(()) => {
                    put_step(store, &run, index, "succeeded", "", now);
                    run.next_step += 1;
                    run.step_in_flight = false;
                    run.updated_at_millis = now;
                    if usize::try_from(run.next_step).map_or(true, |n| n >= run.steps.len()) {
                        run.status = "succeeded".into();
                    }
                    put_run(store, &run);
                }
            }
        }
    }
    run_row(store, run_id)
}

/// Ends a run that cannot continue, typically one stuck with a step in flight after a crash.
/// The step's `started` row stays as it is: whether the action happened is unknown.
///
/// # Errors
///
/// `UnknownRun`, `NotRunning`.
pub fn abandon_run(
    store: &mut Lorelake,
    run_id: &str,
    principal: &str,
    reason: &str,
    now: i64,
) -> Result<RunRecord, ExecError> {
    let run = run_row(store, run_id)?;
    if run.status != "running" {
        return Err(ExecError::NotRunning {
            run_id: run_id.to_string(),
            status: run.status,
        });
    }
    let detail = format!("abandoned by {principal}: {reason}");
    fail_run(store, run, "abandoned", &detail, now);
    run_row(store, run_id)
}

/// Starts a run and drives it to the end on the calling thread.
///
/// # Errors
///
/// Whatever [`start_run`] or [`begin_step`] refuse. A step the executor fails is not an
/// error here: the returned record has status `failed`.
pub fn run_plan(
    store: &mut Lorelake,
    plan_id: &str,
    principal: &str,
    executor: &dyn ActionExecutor,
    now: impl Fn() -> i64,
) -> Result<RunRecord, ExecError> {
    let started = start_run(store, plan_id, principal, now())?;
    loop {
        match begin_step(store, &started.run_id, now())? {
            Next::Done => return run_row(store, &started.run_id),
            Next::Step(ctx) => {
                let result = executor.execute(&ctx);
                let after = finish_step(store, &started.run_id, result, now())?;
                if after.status != "running" {
                    return Ok(after);
                }
            }
        }
    }
}

type RowKey = (String, String);

fn locate(store: &Lorelake, id: &str) -> Result<Option<RowKey>, String> {
    let mut found: Option<RowKey> = None;
    for ((kind, row_id), _) in store.rows.iter() {
        if kind.starts_with(KIND_PREFIX) || row_id != id {
            continue;
        }
        if found.is_some() {
            return Err(format!("entity id {id} is in more than one kind"));
        }
        found = Some((kind.clone(), row_id.clone()));
    }
    Ok(found)
}

fn scalar_of(v: &PropertyValue) -> Option<String> {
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

fn typed_like(old: &PropertyValue, text: &str) -> Result<PropertyValue, String> {
    Ok(match old {
        PropertyValue::String(_) => PropertyValue::String(text.to_string()),
        PropertyValue::Date(_) => PropertyValue::Date(text.to_string()),
        PropertyValue::Url(_) => PropertyValue::Url(text.to_string()),
        PropertyValue::Email(_) => PropertyValue::Email(text.to_string()),
        PropertyValue::Phone(_) => PropertyValue::Phone(text.to_string()),
        PropertyValue::Text(_) => PropertyValue::Text(text.to_string()),
        PropertyValue::Enum(_) => PropertyValue::Enum(text.to_string()),
        PropertyValue::Number(_) => PropertyValue::Number(
            text.parse::<f64>()
                .map_err(|_| format!("{text:?} is not a number"))?,
        ),
        PropertyValue::Boolean(_) => PropertyValue::Boolean(
            text.parse::<bool>()
                .map_err(|_| format!("{text:?} is not a boolean"))?,
        ),
        PropertyValue::Object(_) | PropertyValue::Array(_) | PropertyValue::Null => {
            return Err("the property is not a scalar".into())
        }
    })
}

/// Writes a spec's retractions then additions into the store, or nothing at all.
///
/// # Errors
///
/// The first effect that cannot be placed (see the module doc). The store is not touched.
pub fn apply_effects(store: &mut Lorelake, spec: &ActionSpec) -> Result<(), String> {
    let mut ents: BTreeMap<RowKey, Entity> = BTreeMap::new();
    let mut edge_puts: BTreeMap<(String, String), Relationship> = BTreeMap::new();
    let mut edge_dels: BTreeSet<(String, String)> = BTreeSet::new();
    // Properties removed by a retraction, so an addition of the same name keeps the type.
    let mut removed: BTreeMap<(RowKey, String), PropertyValue> = BTreeMap::new();

    fn load<'a>(
        store: &Lorelake,
        ents: &'a mut BTreeMap<RowKey, Entity>,
        id: &str,
    ) -> Result<Option<(&'a mut Entity, RowKey)>, String> {
        let Some(key) = locate(store, id)? else {
            return Ok(None);
        };
        if !ents.contains_key(&key) {
            let e = store
                .get_row::<Entity>(&key.0, &key.1)
                .ok_or_else(|| format!("row {}/{} is not an entity", key.0, key.1))?;
            ents.insert(key.clone(), e);
        }
        Ok(ents.get_mut(&key).map(|e| (e, key)))
    }

    for Fact {
        subject,
        predicate,
        object,
    } in &spec.retracts
    {
        if predicate == SCHEMA_PREDICATE {
            return Err(format!("cannot retract the schema of {subject}"));
        }
        if let Some((entity, key)) = load(store, &mut ents, subject)? {
            if let Some(at) = entity.properties.iter().position(|p| {
                p.name == *predicate && scalar_of(&p.value).as_deref() == Some(object.as_str())
            }) {
                let gone = entity.properties.remove(at);
                removed.insert((key, predicate.clone()), gone.value);
                continue;
            }
        }
        let key = (subject.clone(), object.clone());
        let live = edge_puts.contains_key(&key)
            || (!edge_dels.contains(&key)
                && store
                    .edges
                    .get(&key)
                    .is_some_and(|r| r.relationship_type == *predicate));
        if live {
            edge_puts.remove(&key);
            edge_dels.insert(key);
        }
    }

    for Fact {
        subject,
        predicate,
        object,
    } in &spec.adds
    {
        if predicate == SCHEMA_PREDICATE {
            return Err(format!("cannot set the schema of {subject}"));
        }
        let object_is_entity = locate(store, object)?.is_some();
        if let Some((entity, key)) = load(store, &mut ents, subject)? {
            if let Some(p) = entity.properties.iter_mut().find(|p| p.name == *predicate) {
                if let Some(old) = scalar_of(&p.value) {
                    if old != *object {
                        return Err(format!(
                            "({subject} {predicate} {object}) replaces ({subject} {predicate} {old}), which the action does not retract; the plan was built on a model where both hold"
                        ));
                    }
                }
                p.value = typed_like(&p.value, object)
                    .map_err(|e| format!("({subject} {predicate} {object}): {e}"))?;
                continue;
            }
            if !object_is_entity {
                let value = match removed.get(&(key, predicate.clone())) {
                    Some(old) => typed_like(old, object)
                        .map_err(|e| format!("({subject} {predicate} {object}): {e}"))?,
                    None => PropertyValue::String(object.clone()),
                };
                entity
                    .properties
                    .push(Property::new(predicate.clone(), value));
                continue;
            }
        } else if !object_is_entity {
            return Err(format!(
                "({subject} {predicate} {object}): neither {subject} nor {object} is an entity in the store"
            ));
        }
        let key = (subject.clone(), object.clone());
        edge_dels.remove(&key);
        edge_puts.insert(
            key,
            Relationship {
                relationship_id: format!("{subject}|{predicate}|{object}"),
                from_entity_id: subject.clone(),
                to_entity_id: object.clone(),
                relationship_type: predicate.clone(),
                properties: vec![],
            },
        );
    }

    for ((kind, id), entity) in &ents {
        store.put_row(kind, id, entity);
    }
    for key in &edge_dels {
        store.edges.remove(key);
    }
    for rel in edge_puts.into_values() {
        store.put_relationship(rel);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::plan_store::{
        grant_approval, plan_incident_at, put_action_spec, put_incident_goal, IncidentGoal,
    };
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

    fn scenario() -> Lorelake {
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
        s.put_relationship(Relationship {
            relationship_id: "r1".into(),
            from_entity_id: "deploy:v2_4_1".into(),
            to_entity_id: "deploy:v2_4_0".into(),
            relationship_type: "has_rollback_target".into(),
            properties: vec![],
        });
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
                    Fact::new("deploy:v2_4_1", "has_rollback_target", "deploy:v2_4_0"),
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

    /// A store with the plan recorded and the gated step granted by someone else.
    fn approved() -> (Lorelake, String) {
        let mut s = scenario();
        let rec = plan_incident_as(&mut s, "HighLatencySpike", false, "agent:planner", 10).unwrap();
        grant_approval(
            &mut s,
            &rec.plan_id,
            "action_rollback_deployment",
            "human:oncall",
            11,
        )
        .unwrap();
        (s, rec.plan_id)
    }

    #[derive(Default)]
    struct Recorder {
        calls: Mutex<Vec<StepContext>>,
        fail_on: Option<&'static str>,
    }

    impl ActionExecutor for Recorder {
        fn execute(&self, ctx: &StepContext) -> Result<(), String> {
            self.calls.lock().unwrap().push(ctx.clone());
            if self.fail_on == Some(ctx.action_type_id.as_str()) {
                return Err("upstream refused".into());
            }
            Ok(())
        }
    }

    fn clock() -> impl Fn() -> i64 {
        let n = std::sync::atomic::AtomicI64::new(100);
        move || n.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    }

    fn prop_of(s: &Lorelake, name: &str) -> Option<String> {
        s.get_row::<Entity>("Service", SVC).and_then(|e| {
            e.properties
                .iter()
                .find(|p| p.name == name)
                .and_then(|p| scalar_of(&p.value))
        })
    }

    #[test]
    fn a_run_executes_every_step_and_writes_the_effects_back() {
        let (mut s, id) = approved();
        let ex = Recorder::default();
        let run = run_plan(&mut s, &id, "human:oncall2", &ex, clock()).unwrap();
        assert_eq!(run.status, "succeeded");
        assert_eq!(ex.calls.lock().unwrap().len(), 2);
        assert_eq!(prop_of(&s, "status").as_deref(), Some("healthy"));
        assert_eq!(
            prop_of(&s, "has_deployment").as_deref(),
            Some("deploy:v2_4_0")
        );
        assert_eq!(
            prop_of(&s, "egress_rate").as_deref(),
            Some("throttled_50pct")
        );
        assert!(
            s.edges
                .get(&("deploy:v2_4_1".to_string(), "deploy:v2_4_0".to_string()))
                .is_none(),
            "the retracted edge is gone"
        );
        let steps = steps_of(&s, &run.run_id);
        assert_eq!(steps.len(), 2);
        assert!(steps
            .iter()
            .all(|r| r.status == "succeeded" && r.principal == "human:oncall2"));
        // The goal now holds: planning again needs no steps.
        let again = plan_incident_at(&mut s, "HighLatencySpike", false, 900).unwrap();
        assert_eq!(again.outcome, "planned");
        assert!(again.steps.is_empty());
    }

    #[test]
    fn a_plan_that_still_needs_approval_does_not_run() {
        let mut s = scenario();
        let rec = plan_incident_as(&mut s, "HighLatencySpike", false, "agent:planner", 10).unwrap();
        let ex = Recorder::default();
        let err = run_plan(&mut s, &rec.plan_id, "p", &ex, clock()).unwrap_err();
        assert!(matches!(err, ExecError::NotRunnable(_)), "{err}");
        assert!(ex.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_changed_fact_makes_the_approved_plan_stale() {
        let (mut s, id) = approved();
        let mut e = s.get_row::<Entity>("Service", SVC).unwrap();
        e.properties.push(prop("region", "ap-southeast-2"));
        s.put_row("Service", SVC, &e);
        let ex = Recorder::default();
        let err = run_plan(&mut s, &id, "p", &ex, clock()).unwrap_err();
        assert!(matches!(err, ExecError::Stale { .. }), "{err}");
        assert!(ex.calls.lock().unwrap().is_empty(), "nothing ran");
    }

    #[test]
    fn a_failed_step_writes_no_effects_and_ends_the_run() {
        let (mut s, id) = approved();
        let ex = Recorder {
            fail_on: Some("action_rollback_deployment"),
            ..Recorder::default()
        };
        let run = run_plan(&mut s, &id, "p", &ex, clock()).unwrap();
        assert_eq!(run.status, "failed");
        assert_eq!(run.detail, "upstream refused");
        // The rollback's effects were not written.
        assert_eq!(prop_of(&s, "status").as_deref(), Some("degraded"));
        assert_eq!(
            prop_of(&s, "has_deployment").as_deref(),
            Some("deploy:v2_4_1")
        );
        let steps = steps_of(&s, &run.run_id);
        assert_eq!(steps.last().map(|r| r.status.as_str()), Some("failed"));
        // And the run cannot be continued.
        assert!(matches!(
            begin_step(&mut s, &run.run_id, 999),
            Err(ExecError::NotRunning { .. })
        ));
    }

    #[test]
    fn a_plan_cannot_be_run_twice() {
        let (mut s, id) = approved();
        let ex = Recorder::default();
        run_plan(&mut s, &id, "p", &ex, clock()).unwrap();
        let before = ex.calls.lock().unwrap().len();
        let err = run_plan(&mut s, &id, "p", &ex, clock()).unwrap_err();
        assert!(matches!(err, ExecError::Stale { .. }), "{err}");
        assert_eq!(ex.calls.lock().unwrap().len(), before);
    }

    #[test]
    fn only_one_run_is_active_and_a_step_in_flight_blocks_the_next() {
        let (mut s, id) = approved();
        let run = start_run(&mut s, &id, "p", 200).unwrap();
        assert!(matches!(
            start_run(&mut s, &id, "p", 201),
            Err(ExecError::AlreadyRunning(_))
        ));
        let Next::Step(ctx) = begin_step(&mut s, &run.run_id, 202).unwrap() else {
            panic!("a step")
        };
        assert_eq!(ctx.idempotency_key, format!("{}#0", run.run_id));
        assert!(matches!(
            begin_step(&mut s, &run.run_id, 203),
            Err(ExecError::StepInFlight(_))
        ));
        // A crash here leaves the run stuck; abandoning it is explicit and keeps the started row.
        let ended = abandon_run(&mut s, &run.run_id, "human:oncall", "process died", 204).unwrap();
        assert_eq!(ended.status, "abandoned");
        assert_eq!(steps_of(&s, &run.run_id)[0].status, "started");
    }

    #[test]
    fn a_grant_withdrawn_mid_run_stops_the_gated_step() {
        let (mut s, id) = approved();
        let run = start_run(&mut s, &id, "p", 200).unwrap();
        // Run the first step normally.
        let Next::Step(first) = begin_step(&mut s, &run.run_id, 201).unwrap() else {
            panic!()
        };
        finish_step(&mut s, &run.run_id, Ok(()), 202).unwrap();
        // Remove the grant by deleting its row, then try the next step.
        let key = (
            super::super::plan_store::KIND_GRANT.to_string(),
            format!("{id}:action_rollback_deployment"),
        );
        s.rows.remove(&key);
        assert_eq!(
            first.action_type_id, "action_throttle_egress",
            "the planner orders the autonomous step first"
        );
        let err = begin_step(&mut s, &run.run_id, 203).unwrap_err();
        assert!(matches!(err, ExecError::NotRunnable(_)), "{err}");
        assert_eq!(run_row(&s, &run.run_id).unwrap().status, "failed");
    }

    #[test]
    fn effects_that_cannot_be_placed_leave_the_store_untouched() {
        let mut s = scenario();
        let before = state_facts(&s);
        let spec = ActionSpec {
            action_type_id: "bad".into(),
            preconditions: vec![],
            adds: vec![
                Fact::new(SVC, "status", "healthy"),
                Fact::new("ghost:a", "links_to", "ghost:b"),
            ],
            retracts: vec![],
            approval: Approval::Autonomous,
        };
        assert!(apply_effects(&mut s, &spec).is_err());
        assert_eq!(state_facts(&s), before, "the first effect was not written");
    }

    #[test]
    fn edges_are_added_and_retracted() {
        let mut s = scenario();
        s.put_row(
            "Service",
            "service:b",
            &entity("service:b", "Service", vec![prop("status", "up")]),
        );
        let add = ActionSpec {
            action_type_id: "link".into(),
            preconditions: vec![],
            adds: vec![Fact::new(SVC, "depends_on", "service:b")],
            retracts: vec![],
            approval: Approval::Autonomous,
        };
        apply_effects(&mut s, &add).unwrap();
        assert!(state_facts(&s).contains(&Fact::new(SVC, "depends_on", "service:b")));
        let del = ActionSpec {
            adds: vec![],
            retracts: add.adds.clone(),
            ..add
        };
        apply_effects(&mut s, &del).unwrap();
        assert!(!state_facts(&s).contains(&Fact::new(SVC, "depends_on", "service:b")));
    }

    #[test]
    fn a_number_property_keeps_its_type() {
        let mut s = Lorelake::default();
        s.put_row(
            "Service",
            "service:c",
            &entity(
                "service:c",
                "Service",
                vec![Property::new("replicas", PropertyValue::Number(2.0))],
            ),
        );
        let spec = ActionSpec {
            action_type_id: "scale".into(),
            preconditions: vec![],
            adds: vec![Fact::new("service:c", "replicas", "4")],
            retracts: vec![Fact::new("service:c", "replicas", "2")],
            approval: Approval::Autonomous,
        };
        apply_effects(&mut s, &spec).unwrap();
        let e = s.get_row::<Entity>("Service", "service:c").unwrap();
        assert_eq!(e.properties[0].value, PropertyValue::Number(4.0));
        let bad = ActionSpec {
            adds: vec![Fact::new("service:c", "replicas", "many")],
            retracts: vec![Fact::new("service:c", "replicas", "4")],
            ..spec.clone()
        };
        assert!(apply_effects(&mut s, &bad).is_err());
        // Replacing a value without retracting it is refused: the planner modelled both as true.
        let silent = ActionSpec {
            adds: vec![Fact::new("service:c", "replicas", "9")],
            retracts: vec![],
            ..spec
        };
        let err = apply_effects(&mut s, &silent).unwrap_err();
        assert!(err.contains("does not retract"), "{err}");
    }
}
