//! **The workflow execution loop** — the producing half, dual to `replay`'s consuming half.
//!
//! `replay` folds events → state. This is the other direction: a worker returns **commands**, and
//! `respondworkflowtaskcompleted/workflow_task_completed_handler.go` (1613 LOC) translates each into a
//! history **event**, appends it, and applies it. Read off the `.s`, that handler is `handleCommands`
//! → a `switch command.CommandType` over ~16 commands (lines 290–333), each recording its initiating
//! event. That is **`fromTerm` / Axiom XX**: one translation, parameterized by the command α —
//! *translation IS application* (`UniversalTranslation`). A command is the same Term as its event,
//! read under the event applicative.
//!
//! The two halves close a loop, and the loop has **one invariant that is the whole engine**:
//!
//! ```text
//! execution.state  ==  replay(execution.history)     — at every step, always
//! ```
//!
//! The live mutable state is *always exactly* the replay of the history the engine produced. That is
//! event-sourcing + deterministic replay, end to end — and it holds **by construction**, because
//! `record` applies the very `apply_event` that `replay` folds. The invariant is test-verified across
//! a full drive (`live_state_is_always_the_replay`). A crash anywhere loses nothing: reload the
//! history, fold it, you are exactly where you were. That is durability's precondition (the iotadb
//! binding then just persists `history`).
//!
//! The decision loop, faithful: `start` opens the run and schedules the first workflow task; the
//! worker polls (the **matcher**, `lib.rs`), starts the task, runs workflow code, returns commands;
//! `complete_workflow_task` records them. A new workflow task is scheduled only when the outside world
//! gives the workflow something to react to — an activity completes, a timer fires, a signal arrives —
//! never on a spin (`schedule_workflow_task`'s `is_none` gate, the buffering rule).

use super::replay::{
    apply_event, parse_retry_timer_id, replay, retry_timer_id, Event, EventType, MutableState,
    RetryPolicy, WfTask,
};

/// The worker's decisions — the command α (`workflow_task_completed_handler.go` 290–333). Each maps to
/// exactly one initiating history event. Payloads carry only what the event keys on (the rest is the
/// Go ceremony the `.s` reads as drag).
#[derive(Clone, Debug)]
pub enum Command {
    /// Schedule a step with its retry policy (the budget and the minimum backoff).
    ScheduleActivity {
        policy: RetryPolicy,
    },
    RequestCancelActivity {
        scheduled_id: i64,
    },
    StartTimer {
        timer_id: String,
    },
    CancelTimer {
        timer_id: String,
    },
    RecordMarker,
    StartChildWorkflow,
    SignalExternalWorkflow,
    RequestCancelExternalWorkflow,
    UpsertSearchAttributes,
    ModifyProperties,
    CompleteWorkflow,
    FailWorkflow,
    CancelWorkflow,
    ContinueAsNew,
}

/// What a failed attempt did: retried through the backoff timer, parked forever, or unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActivityFailure {
    Retried {
        timer_id: String,
        retry_after_seconds: u64,
        retry_at: i64,
    },
    DeadLettered {
        attempts: u32,
    },
    Unknown,
}

/// One workflow execution: the durable **event history** and the **mutable state** that is its fold.
/// The invariant `state == replay(&history)` is maintained by every method.
#[derive(Clone, Debug, Default)]
pub struct WorkflowExecution {
    pub history: Vec<Event>,
    pub state: MutableState,
}

impl WorkflowExecution {
    /// Append one event (allocating its id from the fold), apply it, return its event id. This is the
    /// single point where producing and consuming meet — `apply_event` is `replay`'s own step, so the
    /// invariant can never drift.
    fn record(&mut self, kind: EventType, ref_id: i64, timer_id: &str, payload: &str) -> i64 {
        let event_id = self.state.next_event_id;
        let ev = Event {
            event_id,
            kind,
            ref_id,
            timer_id: String::from(timer_id),
            payload: String::from(payload),
        };
        apply_event(&mut self.state, &ev);
        self.history.push(ev);
        event_id
    }

    /// Open a run on the default task queue.
    pub fn start() -> Self {
        Self::start_on("default")
    }

    /// Open a run on `task_queue`: `WorkflowExecutionStarted` (carrying the queue) + the first
    /// `WorkflowTaskScheduled`. The queue rides in the start event so it survives replay/restart.
    pub fn start_on(task_queue: &str) -> Self {
        let mut e = Self {
            history: Vec::new(),
            state: MutableState::new(),
        };
        e.record(EventType::WorkflowExecutionStarted, 0, task_queue, "");
        e.record(EventType::WorkflowTaskScheduled, 0, "", "");
        e
    }

    /// A worker polled the scheduled task and began executing (`WorkflowTaskStarted`).
    pub fn start_workflow_task(&mut self) {
        if let Some(WfTask::Scheduled { .. }) = self.state.workflow_task {
            self.record(EventType::WorkflowTaskStarted, 0, "", "");
        }
    }

    /// The worker returned its commands. Close the task (`WorkflowTaskCompleted`), then translate each
    /// command to its event — stopping at the first terminal command (Temporal's rule: a
    /// Complete/Fail/Cancel/ContinueAsNew command must be last). No auto-rescheduling: the workflow now
    /// waits on the outside world.
    pub fn complete_workflow_task(&mut self, commands: &[Command]) {
        let Some(WfTask::Started { scheduled_id, .. }) = self.state.workflow_task else {
            return; // no task in flight
        };
        self.record(EventType::WorkflowTaskCompleted, scheduled_id, "", "");
        for c in commands {
            if self.state.status.is_terminal() {
                break;
            }
            self.apply_command(c);
        }
    }

    fn apply_command(&mut self, c: &Command) -> i64 {
        use Command::*;
        use EventType as E;
        match c {
            ScheduleActivity { policy } => {
                self.record(E::ActivityTaskScheduled, 0, "", &policy.encode())
            }
            RequestCancelActivity { scheduled_id } => {
                self.record(E::ActivityTaskCancelRequested, *scheduled_id, "", "")
            }
            StartTimer { timer_id } => self.record(E::TimerStarted, 0, timer_id, ""),
            CancelTimer { timer_id } => self.record(E::TimerCanceled, 0, timer_id, ""),
            RecordMarker => self.record(E::MarkerRecorded, 0, "", ""),
            StartChildWorkflow => self.record(E::StartChildWorkflowExecutionInitiated, 0, "", ""),
            SignalExternalWorkflow => self.record(E::OtherRecorded, 0, "", ""),
            RequestCancelExternalWorkflow => self.record(E::OtherRecorded, 0, "", ""),
            UpsertSearchAttributes => self.record(E::UpsertWorkflowSearchAttributes, 0, "", ""),
            ModifyProperties => self.record(E::WorkflowPropertiesModified, 0, "", ""),
            CompleteWorkflow => self.record(E::WorkflowExecutionCompleted, 0, "", ""),
            FailWorkflow => self.record(E::WorkflowExecutionFailed, 0, "", ""),
            CancelWorkflow => self.record(E::WorkflowExecutionCanceled, 0, "", ""),
            ContinueAsNew => self.record(E::WorkflowExecutionContinuedAsNew, 0, "", ""),
        }
    }

    /// An activity worker polled and began the activity (`RespondActivityTaskCompleted`'s start half /
    /// the poll): `ActivityTaskStarted`.
    pub fn start_activity(&mut self, scheduled_id: i64) {
        self.record(EventType::ActivityTaskStarted, scheduled_id, "", "");
    }

    /// Record an expiring claim. The start event ID is the replay-stable fencing token.
    pub(super) fn start_fenced_activity(&mut self, scheduled_id: i64, expires_at: i64) -> i64 {
        self.record(EventType::ActivityTaskStarted, scheduled_id, "lease-v1", &expires_at.to_string())
    }

    /// A single frame contains both the receipt and the implicit workflow wake.
    pub(super) fn complete_fenced_activity(&mut self, scheduled_id: i64, receipt: &str) {
        self.record(EventType::ActivityTaskCompleted, scheduled_id, "lease-result-v1", receipt);
    }

    pub(super) fn expire_fenced_activity(&mut self, scheduled_id: i64) {
        self.record(EventType::ActivityTaskDeadLettered, scheduled_id, "lease-expired-v1", "activity lease expired");
    }

    /// An activity worker reported success: `ActivityTaskCompleted`, then wake the workflow.
    pub fn complete_activity(&mut self, scheduled_id: i64) {
        self.record(EventType::ActivityTaskCompleted, scheduled_id, "", "");
        self.schedule_workflow_task();
    }

    /// An activity attempt failed. Under budget: record the failure and schedule the backoff timer
    /// (the step stays pending but is not handed out until the timer fires). Over budget: park the
    /// step in the dead-letter queue and wake the workflow so it can continue around the poison.
    /// `now_secs` is the caller's clock, recorded in the timer event so replay is exact.
    pub fn fail_activity(
        &mut self,
        scheduled_id: i64,
        error: &str,
        now_secs: i64,
    ) -> ActivityFailure {
        let Some(info) = self.state.pending_activities.get(&scheduled_id).cloned() else {
            return ActivityFailure::Unknown;
        };
        let attempts = info.attempts + 1;
        if info.policy.retries_left(attempts) {
            let timer_id = retry_timer_id(scheduled_id);
            let retry_at = now_secs.saturating_add(info.policy.retry_after_seconds as i64);
            self.record(
                EventType::ActivityTaskRetryScheduled,
                scheduled_id,
                &timer_id,
                error,
            );
            self.record(EventType::TimerStarted, 0, &timer_id, &retry_at.to_string());
            ActivityFailure::Retried {
                timer_id,
                retry_after_seconds: info.policy.retry_after_seconds,
                retry_at,
            }
        } else {
            self.record(EventType::ActivityTaskDeadLettered, scheduled_id, "", error);
            self.schedule_workflow_task();
            ActivityFailure::DeadLettered { attempts }
        }
    }

    /// Re-run a dead-lettered step when its policy allows it. The dead letter is removed and the
    /// step returns to the queue with a fresh attempt budget.
    pub fn retry_dead_letter(&mut self, scheduled_id: i64) -> bool {
        let Some(dl) = self.state.dead_letters.get(&scheduled_id) else {
            return false;
        };
        if !dl.policy.dead_letter_retryable {
            return false;
        }
        self.record(EventType::DeadLetterRetried, scheduled_id, "", "");
        true
    }

    /// The timer queue fired a due timer (`TimerFired`); wake the workflow for a user timer. A
    /// retry timer only makes its step available again — the workflow itself has nothing to decide.
    pub fn fire_timer(&mut self, timer_id: &str) {
        self.record(EventType::TimerFired, 0, timer_id, "");
        if parse_retry_timer_id(timer_id).is_none() {
            self.schedule_workflow_task();
        }
    }

    /// An external signal arrived (`SignalWorkflowExecution`); wake the workflow.
    pub fn signal(&mut self) {
        self.record(EventType::WorkflowExecutionSignaled, 0, "", "");
        self.schedule_workflow_task();
    }

    /// Schedule a workflow task iff the run is live and none is outstanding (the buffering rule —
    /// events queue behind the in-flight task instead of spawning a second).
    fn schedule_workflow_task(&mut self) {
        if !self.state.status.is_terminal() && self.state.workflow_task.is_none() {
            self.record(EventType::WorkflowTaskScheduled, 0, "", "");
        }
    }

    /// The durability precondition: drop the live state, recover it from history alone. Equal by the
    /// engine invariant — this is what survives a crash (`replay` is the only recovery path needed).
    pub fn recover(history: &[Event]) -> MutableState {
        replay(history)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::replay::WfStatus;

    /// Assert the engine invariant: the live state is exactly the replay of the produced history.
    fn check_invariant(e: &WorkflowExecution) {
        assert_eq!(
            e.state,
            replay(&e.history),
            "live state diverged from history replay"
        );
    }

    /// Drive a complete workflow — start → activity → timer → complete — and assert at **every step**
    /// that the live state equals the replay of the history. This is event-sourcing + determinism end
    /// to end: the engine never holds state the history can't reconstruct.
    #[test]
    fn live_state_is_always_the_replay() {
        let mut e = WorkflowExecution::start();
        check_invariant(&e);

        // first decision: schedule an activity
        e.start_workflow_task();
        check_invariant(&e);
        e.complete_workflow_task(&[Command::ScheduleActivity {
            policy: RetryPolicy::default(),
        }]);
        check_invariant(&e);
        assert_eq!(e.state.pending_activities.len(), 1);
        assert!(
            e.state.workflow_task.is_none(),
            "workflow waits on the activity, no task spinning"
        );

        // activity completes → wakes a new task
        let act_id = *e.state.pending_activities.keys().next().unwrap();
        e.complete_activity(act_id);
        check_invariant(&e);
        assert!(e.state.pending_activities.is_empty());
        assert!(matches!(
            e.state.workflow_task,
            Some(WfTask::Scheduled { .. })
        ));

        // second decision: start a timer
        e.start_workflow_task();
        e.complete_workflow_task(&[Command::StartTimer {
            timer_id: "t1".into(),
        }]);
        check_invariant(&e);
        assert_eq!(e.state.pending_timers.len(), 1);

        // timer fires → wakes a new task
        e.fire_timer("t1");
        check_invariant(&e);
        assert!(e.state.pending_timers.is_empty());

        // final decision: complete the workflow
        e.start_workflow_task();
        e.complete_workflow_task(&[Command::CompleteWorkflow]);
        check_invariant(&e);
        assert_eq!(e.state.status, WfStatus::Completed);
    }

    /// A terminal command ends the batch — commands after `CompleteWorkflow` are dropped (faithful to
    /// the handler's stop-processing rule). The history still replays to the terminal state.
    #[test]
    fn terminal_command_stops_the_batch() {
        let mut e = WorkflowExecution::start();
        e.start_workflow_task();
        e.complete_workflow_task(&[
            Command::CompleteWorkflow,
            Command::ScheduleActivity {
                policy: RetryPolicy::default(),
            },
            Command::StartTimer {
                timer_id: "x".into(),
            },
        ]);
        check_invariant(&e);
        assert_eq!(e.state.status, WfStatus::Completed);
        assert!(
            e.state.pending_activities.is_empty(),
            "post-terminal commands ignored"
        );
        assert!(e.state.pending_timers.is_empty());
    }

    /// **Durability precondition**: recovering from history alone reproduces the live state byte for
    /// byte. This is what a crash-restart does — the whole point of the event-sourced engine.
    #[test]
    fn recover_from_history_equals_live() {
        let mut e = WorkflowExecution::start();
        e.start_workflow_task();
        e.complete_workflow_task(&[
            Command::ScheduleActivity {
                policy: RetryPolicy::default(),
            },
            Command::RecordMarker,
        ]);
        e.signal();
        let recovered = WorkflowExecution::recover(&e.history);
        assert_eq!(recovered, e.state);
    }

    /// A failed attempt is retried through the backoff timer, never immediately: the step stays
    /// pending but unavailable, and the timer records the declared `retry_after_seconds` as a
    /// deadline (`now + delay`). Firing it makes the step available again without waking the
    /// workflow.
    #[test]
    fn retry_is_scheduled_through_the_backoff_timer() {
        let mut e = WorkflowExecution::start();
        e.start_workflow_task();
        e.complete_workflow_task(&[Command::ScheduleActivity {
            policy: RetryPolicy::new(3, 30),
        }]);
        let id = *e.state.pending_activities.keys().next().unwrap();
        e.start_activity(id);

        let out = e.fail_activity(id, "boom", 1_000);
        assert_eq!(
            out,
            ActivityFailure::Retried {
                timer_id: retry_timer_id(id),
                retry_after_seconds: 30,
                retry_at: 1_030
            }
        );
        check_invariant(&e);
        let a = &e.state.pending_activities[&id];
        assert_eq!(a.attempts, 1);
        assert!(
            a.awaiting_retry,
            "the step waits for its backoff, it is not handed out again"
        );
        assert_eq!(
            a.retry_deadline,
            Some(1_030),
            "retry at or after now + retry_after_seconds"
        );
        assert_eq!(a.policy.retry_after_seconds, 30);
        assert_eq!(a.last_error.as_deref(), Some("boom"));
        assert!(e.state.pending_timers.contains_key(&retry_timer_id(id)));
        assert!(
            e.state.workflow_task.is_none(),
            "a retry is the step's business, not the workflow's"
        );

        e.fire_timer(&retry_timer_id(id));
        check_invariant(&e);
        assert!(!e.state.pending_activities[&id].awaiting_retry);
        assert_eq!(e.state.pending_activities[&id].retry_deadline, None);
        assert!(e.state.workflow_task.is_none());
    }

    /// A step that keeps failing is parked in the dead-letter queue (its error recorded), the
    /// workflow is woken to continue around it, and the dead letter survives recovery.
    #[test]
    fn poisoned_activity_is_dead_lettered() {
        let mut e = WorkflowExecution::start();
        e.start_workflow_task();
        e.complete_workflow_task(&[Command::ScheduleActivity {
            policy: RetryPolicy::new(2, 0),
        }]);
        let id = *e.state.pending_activities.keys().next().unwrap();

        e.start_activity(id);
        assert!(matches!(
            e.fail_activity(id, "first", 0),
            ActivityFailure::Retried { .. }
        ));
        e.fire_timer(&retry_timer_id(id));
        e.start_activity(id);
        assert_eq!(
            e.fail_activity(id, "poison", 0),
            ActivityFailure::DeadLettered { attempts: 2 }
        );
        check_invariant(&e);
        assert!(!e.state.pending_activities.contains_key(&id));
        assert_eq!(e.state.dead_letters[&id].error, "poison");
        assert_eq!(e.state.dead_letters[&id].attempts, 2);
        assert!(
            matches!(e.state.workflow_task, Some(WfTask::Scheduled { .. })),
            "the workflow wakes to continue"
        );
        assert_eq!(
            WorkflowExecution::recover(&e.history).dead_letters[&id].error,
            "poison"
        );

        assert!(
            e.retry_dead_letter(id),
            "the default policy allows an explicit retry"
        );
        check_invariant(&e);
        assert!(e.state.dead_letters.is_empty());
        assert!(e.state.pending_activities.contains_key(&id));
    }

    /// A policy may refuse the explicit retry of a dead letter; nothing is re-queued then.
    #[test]
    fn dead_letter_retry_respects_the_policy() {
        let policy = RetryPolicy {
            max_attempts: 1,
            retry_after_seconds: 0,
            dead_letter_retryable: false,
        };
        let mut e = WorkflowExecution::start();
        e.start_workflow_task();
        e.complete_workflow_task(&[Command::ScheduleActivity { policy }]);
        let id = *e.state.pending_activities.keys().next().unwrap();
        e.start_activity(id);
        assert!(matches!(
            e.fail_activity(id, "no", 0),
            ActivityFailure::DeadLettered { .. }
        ));
        assert!(!e.retry_dead_letter(id));
        assert!(e.state.dead_letters.contains_key(&id));
    }
}
