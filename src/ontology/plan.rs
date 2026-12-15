//! Ontology action planning: a real STRIPS search in place of a hardcoded remediation list.
//!
//! An [`ActionSpec`] is the planning face of a Foundry `ActionType` (`foundry.rs`): the
//! ground facts it requires, the facts it adds and the facts it retracts. The ontology
//! store's facts are the initial state, the incident's resolved facts are the goal, and
//! a breadth-first search over the reachable fact sets finds the shortest action sequence. Each
//! action is a ground STRIPS operator over the predicate `(subject, predicate, object)`.
//!
//! Guarantees:
//! - **No identifier is parsed or formatted.** Every fact is interned to an index, so an id
//!   with `)` or a newline in it cannot alter the problem.
//! - **Deterministic.** Specs are sorted by id and symbols are numbered in first-seen
//!   order over sorted inputs; the search is single-threaded. The same inputs give the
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

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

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
    /// The search gave up (it generated more than the state limit).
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

fn check_fact(f: &Fact, what: &str) -> Result<(), PlanError> {
    if f.subject.is_empty() || f.predicate.is_empty() || f.object.is_empty() {
        return Err(PlanError::Compile(format!("{what} has an empty component")));
    }
    Ok(())
}

/// The most states one search may generate before it gives up with [`PlanError::Solver`].
const MAX_STATES: usize = 200_000;

/// One action over interned fact indices.
struct Compiled {
    pre: Vec<usize>,
    add: Vec<usize>,
    del: Vec<usize>,
}

/// A state is a bitset over the interned facts.
type Bits = Vec<u64>;

fn holds(bits: &[u64], i: usize) -> bool {
    bits[i / 64] & (1u64 << (i % 64)) != 0
}

fn set(bits: &mut [u64], i: usize) {
    bits[i / 64] |= 1u64 << (i % 64);
}

fn clear(bits: &mut [u64], i: usize) {
    bits[i / 64] &= !(1u64 << (i % 64));
}

/// Interns every fact once, in first-seen order over sorted inputs, and validates the problem.
/// Nothing is formatted or parsed, so no identifier can alter the search.
struct Problem {
    actions: Vec<Compiled>,
    init: Bits,
    goal: Vec<usize>,
}

fn compile(
    specs: &[&ActionSpec],
    init: &BTreeSet<Fact>,
    goal: &[Fact],
) -> Result<Problem, PlanError> {
    let mut ids: BTreeMap<Fact, usize> = BTreeMap::new();
    let mut intern = |f: &Fact| -> usize {
        let next = ids.len();
        *ids.entry(f.clone()).or_insert(next)
    };
    let mut actions = Vec::with_capacity(specs.len());
    for a in specs {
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
        let mut compiled = Compiled {
            pre: Vec::new(),
            add: Vec::new(),
            del: Vec::new(),
        };
        for f in &pre {
            check_fact(f, "precondition")?;
            compiled.pre.push(intern(f));
        }
        for f in &a.adds {
            check_fact(f, "add effect")?;
            compiled.add.push(intern(f));
        }
        for f in &a.retracts {
            check_fact(f, "retract effect")?;
            compiled.del.push(intern(f));
        }
        actions.push(compiled);
    }
    let mut init_ix = Vec::with_capacity(init.len());
    for f in init {
        check_fact(f, "state fact")?;
        init_ix.push(intern(f));
    }
    let mut goal_ix = Vec::with_capacity(goal.len());
    for f in goal {
        check_fact(f, "goal fact")?;
        goal_ix.push(intern(f));
    }
    let mut bits = vec![0u64; ids.len().div_ceil(64).max(1)];
    for i in init_ix {
        set(&mut bits, i);
    }
    Ok(Problem {
        actions,
        init: bits,
        goal: goal_ix,
    })
}

/// Solves once with the given approval facts present in the initial state. Breadth-first over
/// the reachable states, actions tried in id order, so the plan is a shortest one and the same
/// inputs always give the same plan. A retract is applied before an add, as in STRIPS.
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
    let problem = compile(specs, &init, goal)?;
    let reached = |b: &[u64]| problem.goal.iter().all(|&g| holds(b, g));
    if reached(&problem.init) {
        return Ok(Some(Vec::new()));
    }
    // state -> (parent state, action taken)
    let mut parent: HashMap<Bits, Option<(Bits, usize)>> = HashMap::new();
    parent.insert(problem.init.clone(), None);
    let mut queue: VecDeque<Bits> = VecDeque::from([problem.init.clone()]);
    while let Some(cur) = queue.pop_front() {
        for (i, a) in problem.actions.iter().enumerate() {
            if !a.pre.iter().all(|&p| holds(&cur, p)) {
                continue;
            }
            let mut next = cur.clone();
            for &d in &a.del {
                clear(&mut next, d);
            }
            for &x in &a.add {
                set(&mut next, x);
            }
            if next == cur || parent.contains_key(&next) {
                continue;
            }
            parent.insert(next.clone(), Some((cur.clone(), i)));
            if reached(&next) {
                let mut steps = Vec::new();
                let mut at = next;
                while let Some(Some((prev, action))) = parent.get(&at) {
                    steps.push(*action);
                    at = prev.clone();
                }
                steps.reverse();
                return Ok(Some(steps));
            }
            if parent.len() > MAX_STATES {
                return Err(PlanError::Solver(format!(
                    "search exceeded {MAX_STATES} states"
                )));
            }
            queue.push_back(next);
        }
    }
    Ok(None)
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
    fn hostile_identifiers_cannot_alter_the_problem() {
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

    #[test]
    fn a_search_that_exceeds_the_state_limit_is_a_solver_error_not_a_hang() {
        // 20 independent one-fact actions and an unreachable goal: every subset of them is a
        // distinct reachable state (2^20), far past MAX_STATES, so the search must give up.
        let specs: Vec<ActionSpec> = (0..20)
            .map(|i| ActionSpec {
                action_type_id: format!("a{i:02}"),
                preconditions: vec![],
                adds: vec![f("s", "has", &format!("x{i}"))],
                retracts: vec![],
                approval: Approval::Autonomous,
            })
            .collect();
        let r = plan(
            &specs,
            &BTreeSet::new(),
            &[f("s", "has", "unreachable")],
            &ApprovalMode::Optimistic,
        );
        assert!(
            matches!(&r, Err(PlanError::Solver(m)) if m.contains("exceeded")),
            "{r:?}"
        );
    }

    #[test]
    fn a_plan_is_a_shortest_one_and_retract_applies_before_add() {
        // Two routes to the goal: a one-step action and a two-step chain. The one-step wins.
        let specs = vec![
            ActionSpec {
                action_type_id: "direct".into(),
                preconditions: vec![],
                adds: vec![f("g", "is", "done")],
                retracts: vec![],
                approval: Approval::Autonomous,
            },
            ActionSpec {
                action_type_id: "first".into(),
                preconditions: vec![],
                adds: vec![f("g", "is", "half")],
                retracts: vec![],
                approval: Approval::Autonomous,
            },
            ActionSpec {
                action_type_id: "second".into(),
                preconditions: vec![f("g", "is", "half")],
                adds: vec![f("g", "is", "done")],
                retracts: vec![],
                approval: Approval::Autonomous,
            },
        ];
        let p = plan(
            &specs,
            &BTreeSet::new(),
            &[f("g", "is", "done")],
            &ApprovalMode::Optimistic,
        )
        .expect("plan");
        assert_eq!(p.ids(), ["direct"]);
        // An action that retracts and adds the same fact leaves it true (retract first).
        let flip = vec![ActionSpec {
            action_type_id: "flip".into(),
            preconditions: vec![],
            adds: vec![f("g", "is", "done")],
            retracts: vec![f("g", "is", "done")],
            approval: Approval::Autonomous,
        }];
        let p = plan(
            &flip,
            &BTreeSet::new(),
            &[f("g", "is", "done")],
            &ApprovalMode::Optimistic,
        )
        .expect("plan");
        assert_eq!(p.ids(), ["flip"]);
    }
}
