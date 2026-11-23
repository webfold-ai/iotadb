//! Ontology action planning: a real PDDL solve in place of a hardcoded remediation list.
//!
//! An [`ActionSpec`] is the planning face of a Foundry `ActionType` (`foundry.rs`): the
//! ground facts it requires, the facts it adds and the facts it retracts. The ontology
//! store's facts are the initial state, the incident's resolved facts are the goal, and
//! `ferroplan` searches for the action sequence. Each action maps one-to-one onto a PDDL
//! action over a single predicate `(holds subject predicate object)`.
//!
//! Guarantees:
//! - **No identifier reaches PDDL text.** Every subject, predicate, object and action id
//!   is interned to a generated symbol (`o0`, `a0`, ...), so an id with `)` or a newline in
//!   it cannot alter the domain.
//! - **Deterministic.** Specs are sorted by id and symbols are numbered in first-seen
//!   order over sorted inputs; the solver is pinned to one thread. The same inputs give the
//!   same plan.
//! - **Approval is a precondition fact.** An action marked [`Approval::Required`] needs the
//!   fact `(<action id> iotadb:approval granted)`. [`ApprovalMode::Optimistic`] assumes it
//!   (plan now, flag the step `deferred`, ask later); [`ApprovalMode::Strict`] only trusts
//!   the grants it is given and reports [`PlanError::NeedsApproval`] when a plan exists
//!   that those grants do not cover.
//! - **A missing precondition changes or fails the plan.** Nothing is assumed about the
//!   store; a fact that is not in the state is not true.
//!
//! Deliberately not here: executing actions, writing effects back to the store, durable
//! approval tokens, and the schema change that would put preconditions on the stored
//! `ActionType` itself (that type has only type-level effects and string rules, so this
//! module is a sidecar keyed by `action_type_id` and leaves the codec untouched).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// A ground statement: subject, predicate, object.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, wirefold::Term)]
pub struct Fact {
    pub subject: String,
    pub predicate: String,
    pub object: String,
}

impl Fact {
    pub fn new(
        subject: impl Into<String>,
        predicate: impl Into<String>,
        object: impl Into<String>,
    ) -> Self {
        Self {
            subject: subject.into(),
            predicate: predicate.into(),
            object: object.into(),
        }
    }
}

/// The predicate under which approval grants are recorded.
pub const APPROVAL_PREDICATE: &str = "iotadb:approval";
/// The object of a granted approval fact.
pub const APPROVAL_GRANTED: &str = "granted";

/// Whether an action may run without a human.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub enum Approval {
    Autonomous,
    Required,
}

/// The planning face of one action type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct ActionSpec {
    /// The `action_type_id` of the Foundry action this describes.
    pub action_type_id: String,
    /// Facts that must hold before the action runs.
    pub preconditions: Vec<Fact>,
    /// Facts the action makes true.
    pub adds: Vec<Fact>,
    /// Facts the action makes false.
    pub retracts: Vec<Fact>,
    pub approval: Approval,
}

/// How approval-gated actions are treated while planning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalMode {
    /// Assume every approval will be granted; gated steps come back `deferred`.
    Optimistic,
    /// Only the listed action ids are approved.
    Strict { granted: BTreeSet<String> },
}

/// One step of a plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct PlanStep {
    pub action_type_id: String,
    /// True when the step needs an approval that has not been granted.
    pub deferred: bool,
}

/// An ordered plan. Empty when the goal already holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub steps: Vec<PlanStep>,
}

impl Plan {
    /// The action ids, in order.
    pub fn ids(&self) -> Vec<&str> {
        self.steps
            .iter()
            .map(|s| s.action_type_id.as_str())
            .collect()
    }
}

/// Why no plan was returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanError {
    /// The inputs could not be compiled (empty id, duplicate action, no effects, ...).
    Compile(String),
    /// The solver refused or failed.
    Solver(String),
    /// No sequence of the known actions reaches the goal from this state.
    NoPlan,
    /// A plan exists, but only with these approvals, which were not granted.
    NeedsApproval(Vec<String>),
    /// The incident kind has no goal registered.
    UnknownIncident(String),
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Compile(m) => write!(f, "cannot compile planning problem: {m}"),
            Self::Solver(m) => write!(f, "planner error: {m}"),
            Self::NoPlan => write!(f, "no plan reaches the goal from the current state"),
            Self::NeedsApproval(ids) => {
                write!(
                    f,
                    "a plan exists but needs approval for: {}",
                    ids.join(", ")
                )
            }
            Self::UnknownIncident(k) => write!(f, "no goal registered for incident {k:?}"),
        }
    }
}

impl std::error::Error for PlanError {}

fn approval_fact(action_id: &str) -> Fact {
    Fact::new(action_id, APPROVAL_PREDICATE, APPROVAL_GRANTED)
}

/// Maps arbitrary strings to generated PDDL symbols, numbered in first-seen order.
#[derive(Default)]
struct Symbols {
    ids: BTreeMap<String, usize>,
}

impl Symbols {
    fn of(&mut self, s: &str) -> String {
        let next = self.ids.len();
        let n = *self.ids.entry(s.to_string()).or_insert(next);
        format!("o{n}")
    }
    fn holds(&mut self, f: &Fact) -> String {
        format!(
            "(holds {} {} {})",
            self.of(&f.subject),
            self.of(&f.predicate),
            self.of(&f.object)
        )
    }
}

fn check_fact(f: &Fact, what: &str) -> Result<(), PlanError> {
    if f.subject.is_empty() || f.predicate.is_empty() || f.object.is_empty() {
        return Err(PlanError::Compile(format!("{what} has an empty component")));
    }
    Ok(())
}

/// Compiles the problem to PDDL text: `(domain, problem)`.
fn compile(
    specs: &[&ActionSpec],
    init: &BTreeSet<Fact>,
    goal: &[Fact],
) -> Result<(String, String), PlanError> {
    let mut sym = Symbols::default();
    let mut actions = String::new();
    for (i, a) in specs.iter().enumerate() {
        if a.action_type_id.is_empty() {
            return Err(PlanError::Compile("empty action_type_id".into()));
        }
        if a.adds.is_empty() && a.retracts.is_empty() {
            return Err(PlanError::Compile(format!(
                "action {:?} has no effects",
                a.action_type_id
            )));
        }
        let mut pre: Vec<Fact> = a.preconditions.clone();
        if a.approval == Approval::Required {
            pre.push(approval_fact(&a.action_type_id));
        }
        let mut pre_txt = Vec::new();
        for f in &pre {
            check_fact(f, "precondition")?;
            pre_txt.push(sym.holds(f));
        }
        let mut eff_txt = Vec::new();
        for f in &a.adds {
            check_fact(f, "add effect")?;
            eff_txt.push(sym.holds(f));
        }
        for f in &a.retracts {
            check_fact(f, "retract effect")?;
            eff_txt.push(format!("(not {})", sym.holds(f)));
        }
        let pre_clause = if pre_txt.is_empty() {
            String::new()
        } else {
            format!(":precondition (and {}) ", pre_txt.join(" "))
        };
        actions.push_str(&format!(
            "  (:action a{i} :parameters () {pre_clause}:effect (and {}))\n",
            eff_txt.join(" ")
        ));
    }
    let mut init_txt = Vec::new();
    for f in init {
        check_fact(f, "state fact")?;
        init_txt.push(sym.holds(f));
    }
    let mut goal_txt = Vec::new();
    for f in goal {
        check_fact(f, "goal fact")?;
        goal_txt.push(sym.holds(f));
    }
    let mut names: Vec<(&String, &usize)> = sym.ids.iter().collect();
    names.sort_by_key(|(_, n)| **n);
    let consts: Vec<String> = names.iter().map(|(_, n)| format!("o{n}")).collect();
    let domain = format!(
        "(define (domain iotadb-ops)\n  (:requirements :strips)\n  (:predicates (holds ?s ?p ?o))\n  (:constants {})\n{actions})\n",
        consts.join(" ")
    );
    let problem = format!(
        "(define (problem incident) (:domain iotadb-ops)\n  (:init {})\n  (:goal (and {})))\n",
        init_txt.join(" "),
        goal_txt.join(" ")
    );
    Ok((domain, problem))
}

/// Solves once with the given approval facts present in the initial state.
fn solve_with(
    specs: &[&ActionSpec],
    state: &BTreeSet<Fact>,
    goal: &[Fact],
    approved: &BTreeSet<String>,
) -> Result<Option<Vec<usize>>, PlanError> {
    let mut init = state.clone();
    for id in approved {
        init.insert(approval_fact(id));
    }
    let (domain, problem) = compile(specs, &init, goal)?;
    let opts = ferroplan::Options {
        threads: 1,
        ..ferroplan::Options::default()
    };
    let solution =
        ferroplan::solve(&domain, &problem, &opts).map_err(|e| PlanError::Solver(e.to_string()))?;
    let Some(plan) = solution.plan.filter(|_| solution.solved) else {
        return Ok(None);
    };
    let mut out = Vec::with_capacity(plan.steps.len());
    for step in &plan.steps {
        let idx = step
            .action
            .to_ascii_lowercase()
            .strip_prefix('a')
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|n| *n < specs.len())
            .ok_or_else(|| PlanError::Solver(format!("unknown plan step {:?}", step.action)))?;
        out.push(idx);
    }
    Ok(Some(out))
}

/// Plans from `state` to `goal` using `specs`.
///
/// A goal that already holds returns an empty plan without calling the solver.
///
/// # Errors
///
/// [`PlanError::NoPlan`] when no action sequence reaches the goal, and
/// [`PlanError::NeedsApproval`] in strict mode when approvals are the only thing missing.
pub fn plan(
    specs: &[ActionSpec],
    state: &BTreeSet<Fact>,
    goal: &[Fact],
    mode: &ApprovalMode,
) -> Result<Plan, PlanError> {
    for f in goal {
        check_fact(f, "goal fact")?;
    }
    if goal.iter().all(|f| state.contains(f)) {
        return Ok(Plan { steps: Vec::new() });
    }
    let mut sorted: Vec<&ActionSpec> = specs.iter().collect();
    sorted.sort_by(|a, b| a.action_type_id.cmp(&b.action_type_id));
    if sorted
        .windows(2)
        .any(|w| w[0].action_type_id == w[1].action_type_id)
    {
        return Err(PlanError::Compile("duplicate action_type_id".into()));
    }
    let gated: BTreeSet<String> = sorted
        .iter()
        .filter(|a| a.approval == Approval::Required)
        .map(|a| a.action_type_id.clone())
        .collect();
    let (approved, granted) = match mode {
        ApprovalMode::Optimistic => (gated.clone(), BTreeSet::new()),
        ApprovalMode::Strict { granted } => (granted.clone(), granted.clone()),
    };
    match solve_with(&sorted, state, goal, &approved)? {
        Some(idx) => Ok(Plan {
            steps: idx
                .into_iter()
                .map(|i| {
                    let id = sorted[i].action_type_id.clone();
                    let deferred = gated.contains(&id) && !granted.contains(&id);
                    PlanStep {
                        action_type_id: id,
                        deferred,
                    }
                })
                .collect(),
        }),
        None => {
            if matches!(mode, ApprovalMode::Strict { .. }) {
                if let Some(idx) = solve_with(&sorted, state, goal, &gated)? {
                    let need: Vec<String> = idx
                        .into_iter()
                        .map(|i| sorted[i].action_type_id.clone())
                        .filter(|id| gated.contains(id) && !granted.contains(id))
                        .collect();
                    return Err(PlanError::NeedsApproval(need));
                }
            }
            Err(PlanError::NoPlan)
        }
    }
}

/// Plans for a named incident: looks the goal up, then calls [`plan`].
pub fn plan_incident(
    goals: &BTreeMap<String, Vec<Fact>>,
    kind: &str,
    specs: &[ActionSpec],
    state: &BTreeSet<Fact>,
    mode: &ApprovalMode,
) -> Result<Plan, PlanError> {
    let goal = goals
        .get(kind)
        .ok_or_else(|| PlanError::UnknownIncident(kind.to_string()))?;
    plan(specs, state, goal, mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(s: &str, p: &str, o: &str) -> Fact {
        Fact::new(s, p, o)
    }
    const SVC: &str = "service:search_indexer";

    fn catalog() -> Vec<ActionSpec> {
        vec![
            ActionSpec {
                action_type_id: "action_throttle_egress".into(),
                preconditions: vec![f(SVC, "status", "degraded")],
                adds: vec![f(SVC, "egress_rate", "throttled_50pct")],
                retracts: vec![],
                approval: Approval::Autonomous,
            },
            ActionSpec {
                action_type_id: "action_rollback_deployment".into(),
                preconditions: vec![
                    f(SVC, "has_deployment", "deploy:v2_4_1"),
                    f("deploy:v2_4_1", "has_rollback_target", "deploy:v2_4_0"),
                ],
                adds: vec![
                    f(SVC, "has_deployment", "deploy:v2_4_0"),
                    f(SVC, "status", "healthy"),
                ],
                retracts: vec![
                    f(SVC, "has_deployment", "deploy:v2_4_1"),
                    f(SVC, "status", "degraded"),
                ],
                approval: Approval::Required,
            },
        ]
    }

    fn state() -> BTreeSet<Fact> {
        [
            f(SVC, "status", "degraded"),
            f(SVC, "has_deployment", "deploy:v2_4_1"),
            f("deploy:v2_4_1", "has_rollback_target", "deploy:v2_4_0"),
            f(SVC, "hosted_in", "region:sydney_dc"),
        ]
        .into_iter()
        .collect()
    }

    fn goals() -> BTreeMap<String, Vec<Fact>> {
        let mut g = BTreeMap::new();
        g.insert(
            "HighLatencySpike".to_string(),
            vec![
                f(SVC, "status", "healthy"),
                f(SVC, "egress_rate", "throttled_50pct"),
            ],
        );
        g
    }

    /// The baseline: the list the hardcoded `plan_remediation` returned.
    const HARDCODED: [&str; 2] = ["action_throttle_egress", "action_rollback_deployment"];

    #[test]
    fn solver_reproduces_the_hardcoded_plan_and_defers_the_gated_step() {
        let p = plan_incident(
            &goals(),
            "HighLatencySpike",
            &catalog(),
            &state(),
            &ApprovalMode::Optimistic,
        )
        .expect("plan");
        assert_eq!(p.ids(), HARDCODED);
        assert!(!p.steps[0].deferred);
        assert!(p.steps[1].deferred);
    }

    #[test]
    fn deleting_a_precondition_fact_fails_the_plan() {
        let mut s = state();
        assert!(s.remove(&f("deploy:v2_4_1", "has_rollback_target", "deploy:v2_4_0")));
        let r = plan_incident(
            &goals(),
            "HighLatencySpike",
            &catalog(),
            &s,
            &ApprovalMode::Optimistic,
        );
        assert_eq!(r, Err(PlanError::NoPlan));
    }

    #[test]
    fn deleting_the_throttle_precondition_changes_the_plan() {
        // Without "degraded" the throttle cannot run, so the egress goal is unreachable.
        let mut s = state();
        s.remove(&f(SVC, "status", "degraded"));
        let r = plan_incident(
            &goals(),
            "HighLatencySpike",
            &catalog(),
            &s,
            &ApprovalMode::Optimistic,
        );
        assert_eq!(r, Err(PlanError::NoPlan));
    }

    #[test]
    fn strict_mode_reports_the_missing_approval_then_plans_when_granted() {
        let strict = ApprovalMode::Strict {
            granted: BTreeSet::new(),
        };
        let r = plan_incident(&goals(), "HighLatencySpike", &catalog(), &state(), &strict);
        assert_eq!(
            r,
            Err(PlanError::NeedsApproval(vec![
                "action_rollback_deployment".into()
            ]))
        );
        let granted = ApprovalMode::Strict {
            granted: ["action_rollback_deployment".to_string()]
                .into_iter()
                .collect(),
        };
        let p = plan_incident(&goals(), "HighLatencySpike", &catalog(), &state(), &granted)
            .expect("plan");
        assert_eq!(p.ids(), HARDCODED);
        assert!(p.steps.iter().all(|s| !s.deferred));
    }

    // SYNTHETIC incidents: not from a real tenant. They exist to show the planner handles
    // incident types the hardcoded match rejected, including a chain it must order itself.
    #[test]
    fn a_new_incident_type_is_planned_in_dependency_order() {
        let mut specs = catalog();
        specs.push(ActionSpec {
            action_type_id: "action_renew_cert".into(),
            preconditions: vec![f("gateway:edge", "cert", "expired")],
            adds: vec![f("gateway:edge", "cert", "renewed")],
            retracts: vec![f("gateway:edge", "cert", "expired")],
            approval: Approval::Required,
        });
        specs.push(ActionSpec {
            action_type_id: "action_reload_gateway".into(),
            preconditions: vec![f("gateway:edge", "cert", "renewed")],
            adds: vec![f("gateway:edge", "tls", "valid")],
            retracts: vec![],
            approval: Approval::Autonomous,
        });
        let mut st = state();
        st.insert(f("gateway:edge", "cert", "expired"));
        let mut g = goals();
        g.insert(
            "CertExpired".into(),
            vec![f("gateway:edge", "tls", "valid")],
        );
        let p =
            plan_incident(&g, "CertExpired", &specs, &st, &ApprovalMode::Optimistic).expect("plan");
        assert_eq!(p.ids(), ["action_renew_cert", "action_reload_gateway"]);
        assert!(p.steps[0].deferred && !p.steps[1].deferred);
    }

    #[test]
    fn unknown_incident_and_satisfied_goal() {
        let r = plan_incident(
            &goals(),
            "Nope",
            &catalog(),
            &state(),
            &ApprovalMode::Optimistic,
        );
        assert_eq!(r, Err(PlanError::UnknownIncident("Nope".into())));
        let done = plan(
            &catalog(),
            &state(),
            &[f(SVC, "status", "degraded")],
            &ApprovalMode::Optimistic,
        )
        .expect("already true");
        assert!(done.steps.is_empty());
    }

    #[test]
    fn hostile_identifiers_cannot_alter_the_domain() {
        let evil = ") (:action pwn :parameters () :effect (and))";
        let specs = vec![ActionSpec {
            action_type_id: evil.into(),
            preconditions: vec![f(evil, "x", "y")],
            adds: vec![f("a", "b", evil)],
            retracts: vec![],
            approval: Approval::Autonomous,
        }];
        let st: BTreeSet<Fact> = [f(evil, "x", "y")].into_iter().collect();
        let p = plan(&specs, &st, &[f("a", "b", evil)], &ApprovalMode::Optimistic).expect("plan");
        assert_eq!(p.ids(), [evil]);
    }

    #[test]
    fn same_inputs_give_the_same_plan() {
        let a = plan_incident(
            &goals(),
            "HighLatencySpike",
            &catalog(),
            &state(),
            &ApprovalMode::Optimistic,
        );
        let b = plan_incident(
            &goals(),
            "HighLatencySpike",
            &catalog(),
            &state(),
            &ApprovalMode::Optimistic,
        );
        assert_eq!(a, b);
    }

    #[test]
    fn malformed_input_is_a_compile_error_not_a_panic() {
        let mut specs = catalog();
        specs.push(specs[0].clone());
        let r = plan_incident(
            &goals(),
            "HighLatencySpike",
            &specs,
            &state(),
            &ApprovalMode::Optimistic,
        );
        assert!(matches!(r, Err(PlanError::Compile(_))));
        let empty = vec![ActionSpec {
            action_type_id: "x".into(),
            preconditions: vec![],
            adds: vec![],
            retracts: vec![],
            approval: Approval::Autonomous,
        }];
        let r = plan(
            &empty,
            &state(),
            &[f("q", "r", "s")],
            &ApprovalMode::Optimistic,
        );
        assert!(matches!(r, Err(PlanError::Compile(_))));
    }
}
