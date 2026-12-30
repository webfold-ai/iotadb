//! **The determinism/replay core** — Temporal's `service/history` essence, re-derived from its `.s`.
//!
//! `service/history` is ~100k LOC, but `mutable_state_rebuilder.go::ApplyEvents` (775 LOC) is the
//! thing that makes Temporal *a workflow engine* rather than a job queue: **deterministic replay**.
//! Its shape, read off the `.s`, is one sentence —
//!
//! ```text
//! ApplyEvents = foldl applyEvent  ∅  history
//! applyEvent state event = match event.kind { …49 cases… mutate state }
//! ```
//!
//! That is the **B/U accumulator** (the third HashTrinity face, `HashTrinityCore`): a left-fold of a
//! merge over a stream. The 775 LOC of Go is the 49-case dispatch table (`mutable_state_rebuilder.go`
//! lines 154–679) + locking + persistence plumbing; the *essence* is the fold. The 49 event types are
//! the **α** (`Axiom XX`: one fold, parameterized by the event type — never a per-event code path).
//!
//! **Determinism — Temporal's entire value — is "the fold is pure."** Same event sequence ⇒ same
//! state, with no side channel: no clock, no random, and (the subtle one) **no map-iteration-order
//! dependence**. We make that *structural* by keying the pending collections in `BTreeMap` (ordered),
//! where Go's randomized map order is a determinism hazard the SDK has to police by hand.
//!
//! **The streaming law** (`Substrate/Collapse.streaming_law`): the mutable state IS the certified rest
//! state of the event log. You never re-fold history from scratch — you keep the rest state and apply
//! each new event *at its coordinate* (its event id). `replay(a ++ b) == apply_all(replay(a), b)` is
//! that law, test-verified (`streaming_law` below). This is why a 114k-event history doesn't re-scan
//! on every task: the fold is incremental by construction.
//!
//! Pure logic, `alloc`-only (`BTreeMap`/`String`) — wasm / embedded safe, like the matcher core.

use std::collections::BTreeMap;

// ─────────────────────────────────────────────────────────────────────────────
// §0. THE RETRY POLICY — a step's budget and backoff (the runner's `retry_after_seconds`)
// ─────────────────────────────────────────────────────────────────────────────

/// Prefix of the engine-owned backoff timer for a step (`retry:<scheduled event id>`).
/// One timer id per pending retry, so the fold can find the step from the timer alone.
pub const RETRY_TIMER_PREFIX: &str = "retry:";

/// The backoff timer id for a scheduled activity (the step).
pub fn retry_timer_id(scheduled_id: i64) -> String {
    format!("{RETRY_TIMER_PREFIX}{scheduled_id}")
}

/// The step a backoff timer id belongs to, or `None` for an ordinary user timer.
pub fn parse_retry_timer_id(timer_id: &str) -> Option<i64> {
    timer_id.strip_prefix(RETRY_TIMER_PREFIX)?.parse().ok()
}

/// **The retry policy of one workflow step** (an activity is the step model here). A failure is
/// not retried by a busy loop: it schedules the engine's backoff timer for at least
/// [`retry_after_seconds`](Self::retry_after_seconds), and a step that exhausts
/// [`max_attempts`](Self::max_attempts) is parked in the dead-letter queue instead of failing
/// forever.
///
/// The defaults are the engine's policy, never zero: three attempts in total (the first plus two
/// retries). A step may narrow or widen that per step. `dead_letter_retryable` decides whether an
/// explicit operator retry may re-run a parked step.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RetryPolicy {
    /// Total attempts allowed, the first included. `1` = no retry. Clamped to at least one.
    pub max_attempts: u32,
    /// The minimum delay before a retry, in seconds (the runner's `retry_after_seconds`).
    pub retry_after_seconds: u64,
    /// Whether a step parked in the dead-letter queue may be re-run explicitly.
    pub dead_letter_retryable: bool,
}

impl RetryPolicy {
    /// The engine default: three attempts in total.
    pub const ENGINE_DEFAULT_MAX_ATTEMPTS: u32 = 3;

    pub const fn new(max_attempts: u32, retry_after_seconds: u64) -> Self {
        Self {
            max_attempts,
            retry_after_seconds,
            dead_letter_retryable: true,
        }
    }

    /// A policy that keeps the default budget but honours a step's declared backoff.
    pub const fn with_retry_after(retry_after_seconds: u64) -> Self {
        Self::new(Self::ENGINE_DEFAULT_MAX_ATTEMPTS, retry_after_seconds)
    }

    /// Whether one more attempt is allowed after `attempts` failed attempts.
    pub fn retries_left(&self, attempts: u32) -> bool {
        attempts < self.effective_max_attempts()
    }

    /// `max_attempts`, clamped so a misconfigured zero still makes one attempt.
    pub fn effective_max_attempts(&self) -> u32 {
        self.max_attempts.max(1)
    }

    /// The wire form carried by an `ActivityTaskScheduled` event's payload.
    pub fn encode(&self) -> String {
        format!(
            "{}:{}:{}",
            self.max_attempts, self.retry_after_seconds, self.dead_letter_retryable as u8
        )
    }

    /// Read the wire form; an empty payload (an older history, or the plain `ScheduleActivity`
    /// command) is the engine default.
    pub fn decode(s: &str) -> Option<Self> {
        if s.is_empty() {
            return Some(Self::default());
        }
        let mut it = s.split(':');
        let max_attempts = it.next()?.parse().ok()?;
        let retry_after_seconds = it.next()?.parse().ok()?;
        let dead_letter_retryable = !matches!(it.next(), Some("0"));
        Some(Self {
            max_attempts,
            retry_after_seconds,
            dead_letter_retryable,
        })
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self::new(Self::ENGINE_DEFAULT_MAX_ATTEMPTS, 0)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// §1. THE EVENT — the α of the fold (mutable_state_rebuilder.go:153 `switch`)
// ─────────────────────────────────────────────────────────────────────────────

/// The 49 history event types — the dispatch α. Faithful to the `switch event.GetEventType()` cases
/// (`mutable_state_rebuilder.go` 154–679). The ones that drive the modeled state (lifecycle + the
/// three pending collections) mutate; the rest are *recorded* (they advance `next_event_id` but touch
/// fields we don't model — buffered events, search attributes, update registry — and are honest no-ops
/// here, exactly as a faithful subset, not silently dropped).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EventType {
    WorkflowExecutionStarted,
    WorkflowTaskScheduled,
    WorkflowTaskStarted,
    WorkflowTaskCompleted,
    WorkflowTaskTimedOut,
    WorkflowTaskFailed,
    ActivityTaskScheduled,
    ActivityTaskStarted,
    ActivityTaskCompleted,
    ActivityTaskFailed,
    ActivityTaskTimedOut,
    ActivityTaskCancelRequested,
    ActivityTaskCanceled,
    TimerStarted,
    TimerFired,
    TimerCanceled,
    StartChildWorkflowExecutionInitiated,
    StartChildWorkflowExecutionFailed,
    ChildWorkflowExecutionStarted,
    ChildWorkflowExecutionCompleted,
    ChildWorkflowExecutionFailed,
    ChildWorkflowExecutionCanceled,
    ChildWorkflowExecutionTimedOut,
    ChildWorkflowExecutionTerminated,
    WorkflowExecutionSignaled,
    WorkflowExecutionCancelRequested,
    MarkerRecorded,
    UpsertWorkflowSearchAttributes,
    WorkflowPropertiesModified,
    WorkflowExecutionCompleted,
    WorkflowExecutionFailed,
    WorkflowExecutionTimedOut,
    WorkflowExecutionCanceled,
    WorkflowExecutionTerminated,
    WorkflowExecutionContinuedAsNew,
    /// Catch-all for the remaining recorded-only cases (external signal/cancel, update lifecycle,
    /// options/pause). Faithful: they advance the event stream without touching modeled state.
    OtherRecorded,
    /// A failed attempt whose retry was scheduled; the backoff `TimerStarted` follows it.
    ActivityTaskRetryScheduled,
    /// The step exhausted its retry budget and is parked in the dead-letter queue.
    ActivityTaskDeadLettered,
    /// An explicit operator retry re-ran a dead-lettered step.
    DeadLetterRetried,
}

impl EventType {
    /// Every type in declaration order — the wire tag is its index (the proto enum is an int too).
    /// One list: `tag` is the position, `from_tag` the lookup. No double match to drift out of sync.
    pub const ALL: &'static [EventType] = {
        use EventType::*;
        &[
            WorkflowExecutionStarted,
            WorkflowTaskScheduled,
            WorkflowTaskStarted,
            WorkflowTaskCompleted,
            WorkflowTaskTimedOut,
            WorkflowTaskFailed,
            ActivityTaskScheduled,
            ActivityTaskStarted,
            ActivityTaskCompleted,
            ActivityTaskFailed,
            ActivityTaskTimedOut,
            ActivityTaskCancelRequested,
            ActivityTaskCanceled,
            TimerStarted,
            TimerFired,
            TimerCanceled,
            StartChildWorkflowExecutionInitiated,
            StartChildWorkflowExecutionFailed,
            ChildWorkflowExecutionStarted,
            ChildWorkflowExecutionCompleted,
            ChildWorkflowExecutionFailed,
            ChildWorkflowExecutionCanceled,
            ChildWorkflowExecutionTimedOut,
            ChildWorkflowExecutionTerminated,
            WorkflowExecutionSignaled,
            WorkflowExecutionCancelRequested,
            MarkerRecorded,
            UpsertWorkflowSearchAttributes,
            WorkflowPropertiesModified,
            WorkflowExecutionCompleted,
            WorkflowExecutionFailed,
            WorkflowExecutionTimedOut,
            WorkflowExecutionCanceled,
            WorkflowExecutionTerminated,
            WorkflowExecutionContinuedAsNew,
            OtherRecorded,
            ActivityTaskRetryScheduled,
            ActivityTaskDeadLettered,
            DeadLetterRetried,
        ]
    };
    pub fn tag(self) -> u8 {
        Self::ALL.iter().position(|&e| e == self).unwrap() as u8
    }
    pub fn from_tag(t: u8) -> Option<EventType> {
        Self::ALL.get(t as usize).copied()
    }
}

/// One history event. `ref_id` is the *referenced* prior event id (the scheduled/initiated event a
/// completion closes); `timer_id` keys timers (Temporal keys timers by user id, activities/children by
/// their scheduled/initiated event id — the natural HashTrinity Map keys). `payload` carries the
/// event's small data (a failure's error text, a step's encoded [`RetryPolicy`], a backoff deadline) —
/// it is part of the durable history, so replay sees exactly what the engine recorded.
#[derive(Clone, Debug)]
pub struct Event {
    pub event_id: i64,
    pub kind: EventType,
    pub ref_id: i64,
    pub timer_id: String,
    pub payload: String,
}

impl Event {
    pub fn new(event_id: i64, kind: EventType) -> Self {
        Self {
            event_id,
            kind,
            ref_id: 0,
            timer_id: String::new(),
            payload: String::new(),
        }
    }
    pub fn refer(mut self, ref_id: i64) -> Self {
        self.ref_id = ref_id;
        self
    }
    pub fn timer(mut self, id: &str) -> Self {
        self.timer_id = String::from(id);
        self
    }
    pub fn payload(mut self, payload: &str) -> Self {
        self.payload = String::from(payload);
        self
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// §2. THE MUTABLE STATE — the accumulator (interfaces/mutable_state.go)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum WfStatus {
    #[default]
    Created,
    Running,
    Completed,
    Failed,
    TimedOut,
    Canceled,
    Terminated,
    ContinuedAsNew,
}

impl WfStatus {
    /// A terminal status is a closed boundary — the fold has reached the workflow's floor.
    pub fn is_terminal(self) -> bool {
        !matches!(self, WfStatus::Created | WfStatus::Running)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WfTask {
    Scheduled { event_id: i64 },
    Started { scheduled_id: i64, started_id: i64 },
}

/// One scheduled step (activity) and its retry state. `attempts` counts failed attempts;
/// `awaiting_retry` means the backoff timer is pending and the step must NOT be handed to a worker
/// again until it fires; `retry_deadline` is the absolute second the backoff ends.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ActivityInfo {
    pub scheduled_id: i64,
    pub started: bool,
    pub attempts: u32,
    pub policy: RetryPolicy,
    pub last_error: Option<String>,
    pub awaiting_retry: bool,
    pub retry_deadline: Option<i64>,
}

/// A step parked after exhausting its retry budget: the error is recorded (observable through the
/// state/query surface), the workflow continues around it, and an explicit retry may re-run it when
/// its policy allows.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DeadLetter {
    pub scheduled_id: i64,
    pub attempts: u32,
    pub error: String,
    /// The event that recorded the dead-letter (its place in the durable history).
    pub event_id: i64,
    pub policy: RetryPolicy,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ChildInfo {
    pub initiated_id: i64,
    pub started: bool,
}

/// The workflow's mutable state — the accumulator the fold builds. The three pending collections are
/// the HashTrinity **Map** face (keyed insert/remove); `signal_count` is the **B/U accumulator** face
/// (`+`). Everything is ordered (`BTreeMap`) so replay order is structural, not policed.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct MutableState {
    pub status: WfStatus,
    pub next_event_id: i64,
    pub task_queue: String, // carried by the start event — lets pending tasks re-derive on restart
    pub workflow_task: Option<WfTask>,
    pub pending_activities: BTreeMap<i64, ActivityInfo>,
    pub pending_timers: BTreeMap<String, i64>, // timer_id → started event id
    pub pending_children: BTreeMap<i64, ChildInfo>,
    /// Steps parked after exhausting their retry budget, keyed by their scheduled event id. Part of
    /// the folded state, so a dead-letter is durable and queryable, never a log line.
    pub dead_letters: BTreeMap<i64, DeadLetter>,
    pub signal_count: i64,
    pub completion_event_id: i64, // the event that closed the run (0 while open)
}

impl MutableState {
    pub fn new() -> Self {
        Self {
            next_event_id: 1,
            ..Default::default()
        }
    }

    /// The earliest pending backoff deadline, if any retry is waiting.
    pub fn next_retry_deadline(&self) -> Option<i64> {
        self.pending_activities
            .values()
            .filter_map(|a| a.retry_deadline)
            .min()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// §3. THE FOLD — applyEvent (the 49-case transition), then replay = foldl
// ─────────────────────────────────────────────────────────────────────────────

/// `applyEvent` — one step of the fold. Pure: it reads only `state` and `event`. This is the merge of
/// the B/U accumulator; the `match` is the α-dispatch. Faithful to `mutable_state_rebuilder.go`'s
/// per-type mutations for the lifecycle + pending collections.
pub fn apply_event(state: &mut MutableState, event: &Event) {
    use EventType::*;
    match event.kind {
        WorkflowExecutionStarted => {
            state.status = WfStatus::Running;
            state.task_queue = event.timer_id.clone(); // the start event carries the task queue
        }

        // ── workflow task (the decision loop) ────────────────────────────────
        WorkflowTaskScheduled => {
            state.workflow_task = Some(WfTask::Scheduled {
                event_id: event.event_id,
            });
        }
        WorkflowTaskStarted => {
            if let Some(WfTask::Scheduled { event_id: sched }) = state.workflow_task {
                state.workflow_task = Some(WfTask::Started {
                    scheduled_id: sched,
                    started_id: event.event_id,
                });
            }
        }
        WorkflowTaskCompleted | WorkflowTaskTimedOut | WorkflowTaskFailed => {
            state.workflow_task = None;
        }

        // ── activities (pending = HashTrinity Map face, keyed by scheduled id) ─
        ActivityTaskScheduled => {
            let policy = RetryPolicy::decode(&event.payload).unwrap_or_default();
            state.pending_activities.insert(
                event.event_id,
                ActivityInfo {
                    scheduled_id: event.event_id,
                    started: false,
                    attempts: 0,
                    policy,
                    last_error: None,
                    awaiting_retry: false,
                    retry_deadline: None,
                },
            );
        }
        ActivityTaskStarted => {
            if let Some(a) = state.pending_activities.get_mut(&event.ref_id) {
                // A new lease after expiry counts as a failed prior attempt.
                if event.timer_id == "lease-v1" && a.started {
                    a.attempts = a.attempts.saturating_add(1);
                }
                a.started = true;
            }
        }
        ActivityTaskCompleted
        | ActivityTaskFailed
        | ActivityTaskTimedOut
        | ActivityTaskCanceled => {
            state.pending_activities.remove(&event.ref_id);
            // Fenced evidence and the next decision are one durable frame.
            // A scheduled (not yet started) decision will read the receipt.
            if event.kind == ActivityTaskCompleted && event.timer_id == "lease-result-v1" &&
                !state.status.is_terminal() && state.workflow_task.is_none() {
                state.workflow_task = Some(WfTask::Scheduled { event_id: event.event_id });
            }
        }
        ActivityTaskCancelRequested => { /* recorded; cancel-requested doesn't close the activity */
        }
        ActivityTaskRetryScheduled => {
            // a failed attempt that still has budget: keep the step pending, but out of the
            // worker's reach until its backoff timer fires
            if let Some(a) = state.pending_activities.get_mut(&event.ref_id) {
                a.attempts += 1;
                a.started = false;
                a.last_error = Some(event.payload.clone());
                a.awaiting_retry = true;
            }
        }
        ActivityTaskDeadLettered => {
            // the budget is exhausted: park the step with its error; the workflow carries on
            let attempts = state
                .pending_activities
                .get(&event.ref_id)
                .map(|a| a.attempts + 1)
                .unwrap_or(1);
            let policy = state
                .pending_activities
                .get(&event.ref_id)
                .map(|a| a.policy)
                .unwrap_or_default();
            state.pending_activities.remove(&event.ref_id);
            state.dead_letters.insert(
                event.ref_id,
                DeadLetter {
                    scheduled_id: event.ref_id,
                    attempts,
                    error: event.payload.clone(),
                    event_id: event.event_id,
                    policy,
                },
            );
            if event.timer_id == "lease-expired-v1" && !state.status.is_terminal()
                && state.workflow_task.is_none() {
                state.workflow_task = Some(WfTask::Scheduled { event_id: event.event_id });
            }
        }
        DeadLetterRetried => {
            if let Some(dl) = state.dead_letters.remove(&event.ref_id) {
                state.pending_activities.insert(
                    event.ref_id,
                    ActivityInfo {
                        scheduled_id: event.ref_id,
                        started: false,
                        attempts: 0,
                        policy: dl.policy,
                        last_error: None,
                        awaiting_retry: false,
                        retry_deadline: None,
                    },
                );
            }
        }

        // ── timers (keyed by user timer id) ──────────────────────────────────
        TimerStarted => {
            state
                .pending_timers
                .insert(event.timer_id.clone(), event.event_id);
            if let Some(id) = parse_retry_timer_id(&event.timer_id) {
                if let Some(a) = state.pending_activities.get_mut(&id) {
                    a.retry_deadline = event.payload.parse().ok();
                }
            }
        }
        TimerFired | TimerCanceled => {
            state.pending_timers.remove(&event.timer_id);
            if let Some(id) = parse_retry_timer_id(&event.timer_id) {
                // the backoff is over (or was cancelled deliberately): the step is available again
                if let Some(a) = state.pending_activities.get_mut(&id) {
                    a.awaiting_retry = false;
                    a.retry_deadline = None;
                    a.started = false;
                }
            }
        }

        // ── child workflows (pending = Map face, keyed by initiated id) ──────
        StartChildWorkflowExecutionInitiated => {
            state.pending_children.insert(
                event.event_id,
                ChildInfo {
                    initiated_id: event.event_id,
                    started: false,
                },
            );
        }
        ChildWorkflowExecutionStarted => {
            if let Some(c) = state.pending_children.get_mut(&event.ref_id) {
                c.started = true;
            }
        }
        StartChildWorkflowExecutionFailed
        | ChildWorkflowExecutionCompleted
        | ChildWorkflowExecutionFailed
        | ChildWorkflowExecutionCanceled
        | ChildWorkflowExecutionTimedOut
        | ChildWorkflowExecutionTerminated => {
            state.pending_children.remove(&event.ref_id);
        }

        // ── signals (B/U accumulator face — `+`) ─────────────────────────────
        WorkflowExecutionSignaled => {
            state.signal_count += 1;
        }

        // ── terminal (the closed boundary) ───────────────────────────────────
        WorkflowExecutionCompleted => terminate(state, WfStatus::Completed, event.event_id),
        WorkflowExecutionFailed => terminate(state, WfStatus::Failed, event.event_id),
        WorkflowExecutionTimedOut => terminate(state, WfStatus::TimedOut, event.event_id),
        WorkflowExecutionCanceled => terminate(state, WfStatus::Canceled, event.event_id),
        WorkflowExecutionTerminated => terminate(state, WfStatus::Terminated, event.event_id),
        WorkflowExecutionContinuedAsNew => {
            terminate(state, WfStatus::ContinuedAsNew, event.event_id)
        }

        // ── recorded-only (advance the stream; modeled fields untouched) ─────
        WorkflowExecutionCancelRequested
        | MarkerRecorded
        | UpsertWorkflowSearchAttributes
        | WorkflowPropertiesModified
        | OtherRecorded => {}
    }
    // every applied event advances the log coordinate — next id is last + 1
    state.next_event_id = event.event_id + 1;
}

#[inline]
fn terminate(state: &mut MutableState, status: WfStatus, event_id: i64) {
    state.status = status;
    state.workflow_task = None;
    state.completion_event_id = event_id;
}

/// **Deterministic replay** = `foldl applyEvent (MutableState::new()) history`. A pure function of the
/// event sequence — the engine's `/`.
pub fn replay(history: &[Event]) -> MutableState {
    let mut state = MutableState::new();
    for event in history {
        apply_event(&mut state, event);
    }
    state
}

/// The streaming-law form: continue the fold from a *certified rest state* — never re-scan history.
/// `apply_all(replay(prefix), suffix) == replay(prefix ++ suffix)` (the `streaming_law` test).
pub fn apply_all(state: &mut MutableState, suffix: &[Event]) {
    for event in suffix {
        apply_event(state, event);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// §4. The properties that ARE the determinism guarantee
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::EventType::*;
    use super::*;

    /// A realistic lifecycle: start → workflow-task → schedule 2 activities + a timer → complete one
    /// activity, fire the timer → signal → start a child → complete the workflow.
    fn lifecycle() -> Vec<Event> {
        vec![
            Event::new(1, WorkflowExecutionStarted),
            Event::new(2, WorkflowTaskScheduled),
            Event::new(3, WorkflowTaskStarted),
            Event::new(4, WorkflowTaskCompleted).refer(2),
            Event::new(5, ActivityTaskScheduled),
            Event::new(6, ActivityTaskScheduled),
            Event::new(7, TimerStarted).timer("t1"),
            Event::new(8, ActivityTaskStarted).refer(5),
            Event::new(9, ActivityTaskCompleted).refer(5),
            Event::new(10, TimerFired).timer("t1"),
            Event::new(11, WorkflowExecutionSignaled),
            Event::new(12, StartChildWorkflowExecutionInitiated),
            Event::new(13, ChildWorkflowExecutionStarted).refer(12),
            Event::new(14, WorkflowExecutionCompleted),
        ]
    }

    #[test]
    fn lifecycle_produces_expected_state() {
        let s = replay(&lifecycle());
        assert_eq!(s.status, WfStatus::Completed);
        assert_eq!(s.next_event_id, 15);
        assert_eq!(s.completion_event_id, 14);
        assert_eq!(s.workflow_task, None); // cleared by terminate
                                           // activity 5 completed (removed), activity 6 still pending
        assert_eq!(s.pending_activities.len(), 1);
        assert!(s.pending_activities.contains_key(&6));
        // timer t1 fired → removed
        assert!(s.pending_timers.is_empty());
        // child 12 started, still pending
        assert_eq!(s.pending_children.len(), 1);
        assert!(s.pending_children[&12].started);
        assert_eq!(s.signal_count, 1);
    }

    /// **Determinism**: replay is a pure function of the sequence — same events, same state, every
    /// time. (Temporal's whole guarantee, in one assert.)
    #[test]
    fn replay_is_deterministic() {
        let h = lifecycle();
        assert_eq!(replay(&h), replay(&h));
    }

    /// **The streaming law** (`Substrate/Collapse.streaming_law`): the mutable state is the certified
    /// rest state of the log. Folding a prefix then continuing equals folding the whole — you NEVER
    /// re-scan history. This is why a long history is O(Δ) per new event, not O(N).
    #[test]
    fn streaming_law() {
        let h = lifecycle();
        for split in 0..=h.len() {
            let (prefix, suffix) = h.split_at(split);
            let mut incremental = replay(prefix);
            apply_all(&mut incremental, suffix);
            assert_eq!(
                incremental,
                replay(&h),
                "streaming law broke at split {split}"
            );
        }
    }

    /// Determinism is **order-structural**: the pending collections are ordered, so two replays that
    /// open the same activities in any interleaving converge to byte-identical state (no Go-map
    /// random-order hazard). Open 3 activities, close them in a different order — same residue.
    #[test]
    fn pending_order_is_structural() {
        let open = vec![
            Event::new(1, WorkflowExecutionStarted),
            Event::new(2, ActivityTaskScheduled),
            Event::new(3, ActivityTaskScheduled),
            Event::new(4, ActivityTaskScheduled),
        ];
        let mut a = replay(&open);
        let mut b = replay(&open);
        // close 2 then 4 vs 4 then 2 — the surviving pending set (just 3) must be identical
        apply_all(
            &mut a,
            &[
                Event::new(5, ActivityTaskCompleted).refer(2),
                Event::new(6, ActivityTaskCompleted).refer(4),
            ],
        );
        apply_all(
            &mut b,
            &[
                Event::new(5, ActivityTaskCompleted).refer(4),
                Event::new(6, ActivityTaskCompleted).refer(2),
            ],
        );
        assert_eq!(a.pending_activities, b.pending_activities);
        assert_eq!(a.pending_activities.len(), 1);
        assert!(a.pending_activities.contains_key(&3));
    }

    /// Unknown/recorded-only events still advance the log coordinate (faithful: they're not dropped).
    #[test]
    fn recorded_events_advance_the_stream() {
        let h = vec![
            Event::new(1, WorkflowExecutionStarted),
            Event::new(2, MarkerRecorded),
            Event::new(3, UpsertWorkflowSearchAttributes),
            Event::new(4, OtherRecorded),
        ];
        let s = replay(&h);
        assert_eq!(s.next_event_id, 5);
        assert_eq!(s.status, WfStatus::Running);
    }
}
