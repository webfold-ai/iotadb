//! **The frontend — the workflow RPC surface**, thin handlers over engine + store + matcher.
//!
//! Temporal's frontend exposes ~40 RPCs; the workflow lifecycle collapses to eight: start / signal /
//! query / describe, and poll / respond for each of {workflow, activity}. Each is a few lines over the
//! pieces already built — `engine` (produce events), `store` (persist + replay), task queues (dispatch
//! to workers). There is **no new mechanism**: every method loads the execution (replay the durable
//! log), runs an engine step, persists the delta, and lets the *transfer-queue rule* enqueue tasks.
//!
//! **The transfer-queue rule** (`dispatch`): the API never enqueues a task by hand — it *reacts to the
//! event stream*. A `WorkflowTaskScheduled` event enqueues a workflow task; an `ActivityTaskScheduled`
//! enqueues an activity task. One uniform rule, exactly Temporal's transfer-task processor: read the
//! new events, push the matching tasks. This is why the queues rebuild from durable state on restart —
//! `Service::open` replays each execution and re-derives its outstanding tasks (`requeue_from_state`).
//! A crash mid-workflow resumes: the pending decision is back in the queue, re-folded from the log.
//!
//! Task queues are the in-memory matching layer (FIFO here — the priority/forwarding `Matcher` in
//! `lib.rs`/`o1.rs` is the same face when there's a backlog of concurrent pollers). The durable truth
//! is the event log; the queues are derived and disposable.

use super::engine::ActivityFailure;
use super::engine::{Command, WorkflowExecution};
use super::replay::{
    parse_retry_timer_id, replay, retry_timer_id, Event, EventType, MutableState, WfStatus, WfTask,
};
use super::store::{DurableStore, WfId};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;

/// A workflow task handed to a worker — the id and the full history to replay and decide from.
#[derive(Clone, Debug)]
pub struct WorkflowTask {
    pub wf_id: WfId,
    pub history: Vec<Event>,
}

/// An activity task handed to an activity worker.
#[derive(Clone, Debug)]
pub struct ActivityTask {
    pub wf_id: WfId,
    pub scheduled_id: i64,
}

/// A describe summary (the metadata RPC).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkflowInfo {
    pub status: WfStatus,
    pub pending_activities: usize,
    pub pending_timers: usize,
    pub history_length: usize,
}

/// The single-node workflow service: durable store + the derived task queues.
pub struct Service {
    store: DurableStore,
    wf_tasks: BTreeMap<String, VecDeque<WfId>>,
    act_tasks: BTreeMap<String, VecDeque<ActivityTask>>,
}

impl Service {
    /// Open (recover) the service from disk. Replays the durable log (the store's kvReplay fold), then
    /// **re-derives every outstanding task** from the recovered state — the transfer queue rebuilt, so
    /// in-flight workflows resume.
    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let store = DurableStore::open(path)?;
        let mut svc = Self {
            store,
            wf_tasks: BTreeMap::new(),
            act_tasks: BTreeMap::new(),
        };
        for wf in svc.store.workflows() {
            let st = svc.store.state(&wf);
            svc.requeue_from_state(&wf, &st);
        }
        Ok(svc)
    }

    /// Rebuild the pending tasks for one execution from its durable state (restart resume).
    fn requeue_from_state(&mut self, wf: &str, st: &MutableState) {
        if st.status.is_terminal() {
            return;
        }
        let tq = st.task_queue.clone();
        if let Some(WfTask::Scheduled { .. }) = st.workflow_task {
            self.wf_tasks
                .entry(tq.clone())
                .or_default()
                .push_back(wf.to_string());
        }
        for (sched, info) in &st.pending_activities {
            if !info.started && !info.awaiting_retry {
                self.act_tasks
                    .entry(tq.clone())
                    .or_default()
                    .push_back(ActivityTask {
                        wf_id: wf.to_string(),
                        scheduled_id: *sched,
                    });
            }
        }
    }

    // ── the shared spine: load (replay) → step → persist the delta → dispatch ──────────────────────
    fn load(&self, wf: &str) -> WorkflowExecution {
        let history = self.store.history(wf).to_vec();
        WorkflowExecution {
            state: replay(&history),
            history,
        }
    }

    fn persist_delta(
        &mut self,
        wf: &str,
        e: &WorkflowExecution,
        before: usize,
    ) -> std::io::Result<()> {
        for ev in &e.history[before..] {
            self.store.append(wf, ev.clone())?;
        }
        Ok(())
    }

    /// The transfer-queue rule: enqueue tasks by *reacting to the new events*, never by hand.
    fn dispatch(&mut self, wf: &str, tq: &str, delta: &[Event]) {
        for ev in delta {
            match ev.kind {
                EventType::WorkflowTaskScheduled => {
                    self.wf_tasks
                        .entry(tq.to_string())
                        .or_default()
                        .push_back(wf.to_string());
                }
                EventType::ActivityTaskScheduled => {
                    self.act_tasks
                        .entry(tq.to_string())
                        .or_default()
                        .push_back(ActivityTask {
                            wf_id: wf.to_string(),
                            scheduled_id: ev.event_id,
                        });
                }
                // a backoff that ended, or a dead letter re-run: the step is available again
                EventType::TimerFired | EventType::DeadLetterRetried => {
                    let scheduled_id = match ev.kind {
                        EventType::TimerFired => parse_retry_timer_id(&ev.timer_id),
                        _ => Some(ev.ref_id),
                    };
                    if let Some(scheduled_id) = scheduled_id {
                        self.act_tasks
                            .entry(tq.to_string())
                            .or_default()
                            .push_back(ActivityTask {
                                wf_id: wf.to_string(),
                                scheduled_id,
                            });
                    }
                }
                _ => {}
            }
        }
    }

    // ── the eight RPCs ─────────────────────────────────────────────────────────────────────────────

    /// `StartWorkflowExecution` — open a run on `task_queue` and enqueue its first workflow task.
    pub fn start_workflow(&mut self, wf_id: &str, task_queue: &str) -> std::io::Result<()> {
        let e = WorkflowExecution::start_on(task_queue);
        for ev in &e.history {
            self.store.append(wf_id, ev.clone())?;
        }
        self.dispatch(wf_id, task_queue, &e.history);
        Ok(())
    }

    /// `SignalWorkflowExecution` — append a signal and wake the workflow with a task.
    pub fn signal_workflow(&mut self, wf_id: &str) -> std::io::Result<()> {
        let mut e = self.load(wf_id);
        let tq = e.state.task_queue.clone();
        let before = e.history.len();
        e.signal();
        self.persist_delta(wf_id, &e, before)?;
        let delta = e.history[before..].to_vec();
        self.dispatch(wf_id, &tq, &delta);
        Ok(())
    }

    /// `PollWorkflowTaskQueue` — a worker takes the next workflow task; records `WorkflowTaskStarted`
    /// and returns the history to replay.
    pub fn poll_workflow_task(&mut self, task_queue: &str) -> Option<WorkflowTask> {
        let wf = self.wf_tasks.get_mut(task_queue)?.pop_front()?;
        let mut e = self.load(&wf);
        let before = e.history.len();
        e.start_workflow_task();
        self.persist_delta(&wf, &e, before).ok()?;
        Some(WorkflowTask {
            wf_id: wf,
            history: e.history,
        })
    }

    /// `RespondWorkflowTaskCompleted` — apply the worker's commands as events; the transfer-queue rule
    /// enqueues any activity tasks they scheduled.
    pub fn respond_workflow_task_completed(
        &mut self,
        wf_id: &str,
        commands: &[Command],
    ) -> std::io::Result<()> {
        let mut e = self.load(wf_id);
        let tq = e.state.task_queue.clone();
        let before = e.history.len();
        e.complete_workflow_task(commands);
        self.persist_delta(wf_id, &e, before)?;
        let delta = e.history[before..].to_vec();
        self.dispatch(wf_id, &tq, &delta);
        Ok(())
    }

    /// `PollActivityTaskQueue` — an activity worker takes the next activity task (records
    /// `ActivityTaskStarted`).
    pub fn poll_activity_task(&mut self, task_queue: &str) -> Option<ActivityTask> {
        let task = self.act_tasks.get_mut(task_queue)?.pop_front()?;
        let mut e = self.load(&task.wf_id);
        let before = e.history.len();
        e.start_activity(task.scheduled_id);
        self.persist_delta(&task.wf_id, &e, before).ok()?;
        Some(task)
    }

    /// `RespondActivityTaskCompleted` — record the completion and wake the workflow.
    pub fn respond_activity_task_completed(
        &mut self,
        wf_id: &str,
        scheduled_id: i64,
    ) -> std::io::Result<()> {
        let mut e = self.load(wf_id);
        let tq = e.state.task_queue.clone();
        let before = e.history.len();
        e.complete_activity(scheduled_id);
        self.persist_delta(wf_id, &e, before)?;
        let delta = e.history[before..].to_vec();
        self.dispatch(wf_id, &tq, &delta);
        Ok(())
    }

    /// `RespondActivityTaskFailed` with the retry policy applied: the step is retried through the
    /// backoff timer, or dead-lettered once its budget is spent. `now_secs` is the caller's clock and
    /// is recorded with the timer, so the backoff deadline is exact under replay.
    pub fn fail_activity_task(
        &mut self,
        wf_id: &str,
        scheduled_id: i64,
        error: &str,
        now_secs: i64,
    ) -> std::io::Result<ActivityFailure> {
        let mut e = self.load(wf_id);
        let tq = e.state.task_queue.clone();
        let before = e.history.len();
        let outcome = e.fail_activity(scheduled_id, error, now_secs);
        self.persist_delta(wf_id, &e, before)?;
        let delta = e.history[before..].to_vec();
        self.dispatch(wf_id, &tq, &delta);
        Ok(outcome)
    }

    /// Fire every retry timer whose backoff deadline is at or before `now_secs`; returns how many
    /// fired. A retry is never handed out before its deadline (the schedule is the policy, not a
    /// busy loop).
    pub fn fire_due_retries(&mut self, now_secs: i64) -> std::io::Result<usize> {
        let due: Vec<(String, String)> = self
            .store
            .workflows()
            .into_iter()
            .flat_map(|wf| {
                let st = self.store.state(&wf);
                st.pending_activities
                    .values()
                    .filter(|a| a.awaiting_retry && a.retry_deadline.is_some_and(|d| d <= now_secs))
                    .map(|a| (wf.clone(), retry_timer_id(a.scheduled_id)))
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut fired = 0;
        for (wf, timer_id) in due {
            let mut e = self.load(&wf);
            let tq = e.state.task_queue.clone();
            let before = e.history.len();
            e.fire_timer(&timer_id);
            self.persist_delta(&wf, &e, before)?;
            let delta = e.history[before..].to_vec();
            self.dispatch(&wf, &tq, &delta);
            fired += 1;
        }
        Ok(fired)
    }

    /// Re-run a dead-lettered step when its policy allows it. `Ok(true)` = re-queued, `Ok(false)` =
    /// no such dead letter or its policy forbids it.
    pub fn retry_dead_letter(&mut self, wf_id: &str, scheduled_id: i64) -> std::io::Result<bool> {
        let mut e = self.load(wf_id);
        let tq = e.state.task_queue.clone();
        let before = e.history.len();
        let queued = e.retry_dead_letter(scheduled_id);
        if !queued {
            return Ok(false);
        }
        self.persist_delta(wf_id, &e, before)?;
        let delta = e.history[before..].to_vec();
        self.dispatch(wf_id, &tq, &delta);
        Ok(true)
    }

    /// The dead letters of one execution (durable, folded from the log).
    pub fn dead_letters(&self, wf_id: &str) -> BTreeMap<i64, super::replay::DeadLetter> {
        self.store.state(wf_id).dead_letters
    }

    /// `QueryWorkflow` — the current state, re-folded from the durable log (read-only).
    pub fn query_workflow(&self, wf_id: &str) -> MutableState {
        self.store.state(wf_id)
    }

    /// `DescribeWorkflowExecution` — the metadata summary.
    pub fn describe_workflow(&self, wf_id: &str) -> WorkflowInfo {
        let st = self.store.state(wf_id);
        WorkflowInfo {
            status: st.status,
            pending_activities: st.pending_activities.len(),
            pending_timers: st.pending_timers.len(),
            history_length: self.store.history(wf_id).len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::replay::RetryPolicy;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        p.push(name);
        let _ = std::fs::remove_file(&p);
        p
    }

    /// **A complete workflow driven entirely through the RPC surface** — no direct engine calls. Start
    /// → decide(schedule activity) → activity worker → decide(complete). Then prove durability through
    /// the API: reopen from disk, the workflow is still Completed.
    #[test]
    fn full_workflow_through_the_api() {
        let path = scratch("api.kvlog");
        {
            let mut svc = Service::open(&path).unwrap();
            svc.start_workflow("order-1", "tq").unwrap();

            // decision 1: the worker schedules an activity
            let t = svc.poll_workflow_task("tq").expect("a workflow task");
            assert_eq!(t.wf_id, "order-1");
            assert_eq!(
                t.history.first().map(|e| e.kind),
                Some(EventType::WorkflowExecutionStarted)
            );
            svc.respond_workflow_task_completed(
                "order-1",
                &[Command::ScheduleActivity {
                    policy: RetryPolicy::default(),
                }],
            )
            .unwrap();
            assert_eq!(svc.describe_workflow("order-1").pending_activities, 1);

            // the activity worker runs it
            let a = svc.poll_activity_task("tq").expect("an activity task");
            svc.respond_activity_task_completed("order-1", a.scheduled_id)
                .unwrap();
            assert_eq!(svc.describe_workflow("order-1").pending_activities, 0);

            // decision 2: the activity completion woke a new task; the worker completes the workflow
            let t2 = svc
                .poll_workflow_task("tq")
                .expect("a second workflow task");
            assert_eq!(t2.wf_id, "order-1");
            svc.respond_workflow_task_completed("order-1", &[Command::CompleteWorkflow])
                .unwrap();

            assert_eq!(svc.describe_workflow("order-1").status, WfStatus::Completed);
            assert!(svc.poll_workflow_task("tq").is_none(), "no tasks left");
        }
        // durability through the API
        let svc2 = Service::open(&path).unwrap();
        assert_eq!(svc2.query_workflow("order-1").status, WfStatus::Completed);
        std::fs::remove_file(&path).ok();
    }

    /// **Resume after restart**: start a workflow, leave its first task un-polled, drop the service.
    /// Reopen — the pending task is re-derived from durable state and a worker can pick it up.
    #[test]
    fn pending_task_resumes_after_restart() {
        let path = scratch("resume.kvlog");
        {
            let mut svc = Service::open(&path).unwrap();
            svc.start_workflow("wf", "q").unwrap();
            // leave the scheduled workflow task un-polled — it's only in the in-memory queue + the log
        }
        let mut svc2 = Service::open(&path).unwrap();
        let t = svc2
            .poll_workflow_task("q")
            .expect("the scheduled task re-derived after restart");
        assert_eq!(t.wf_id, "wf");
        // and it can be driven to completion post-restart
        svc2.respond_workflow_task_completed("wf", &[Command::CompleteWorkflow])
            .unwrap();
        assert_eq!(svc2.query_workflow("wf").status, WfStatus::Completed);
        std::fs::remove_file(&path).ok();
    }

    /// **Signal wakes a waiting workflow** through the API.
    #[test]
    fn signal_wakes_the_workflow() {
        let path = scratch("signal.kvlog");
        let mut svc = Service::open(&path).unwrap();
        svc.start_workflow("wf", "q").unwrap();
        // drain the initial task without scheduling anything — the workflow now waits
        svc.poll_workflow_task("q").unwrap();
        svc.respond_workflow_task_completed("wf", &[]).unwrap();
        assert!(svc.poll_workflow_task("q").is_none(), "nothing to do");
        // a signal arrives → a new task appears
        svc.signal_workflow("wf").unwrap();
        let t = svc
            .poll_workflow_task("q")
            .expect("signal scheduled a task");
        assert_eq!(t.wf_id, "wf");
        assert_eq!(svc.query_workflow("wf").signal_count, 1);
        std::fs::remove_file(&path).ok();
    }

    /// **`retry_after_seconds` is honoured as scheduled backoff.** A failed step is not handed out
    /// again immediately: its backoff timer carries the declared delay, nothing can be polled before
    /// the deadline, and the step becomes available exactly at it.
    #[test]
    fn retry_honours_retry_after_seconds() {
        let path = scratch("retry-backoff.kvlog");
        let mut svc = Service::open(&path).unwrap();
        svc.start_workflow("wf", "q").unwrap();
        svc.poll_workflow_task("q").unwrap();
        svc.respond_workflow_task_completed(
            "wf",
            &[Command::ScheduleActivity {
                policy: RetryPolicy::new(3, 30),
            }],
        )
        .unwrap();
        let a = svc.poll_activity_task("q").unwrap();

        let out = svc
            .fail_activity_task("wf", a.scheduled_id, "boom", 1_000)
            .unwrap();
        assert_eq!(
            out,
            ActivityFailure::Retried {
                timer_id: retry_timer_id(a.scheduled_id),
                retry_after_seconds: 30,
                retry_at: 1_030,
            }
        );
        assert!(svc.poll_activity_task("q").is_none(), "no busy retry");
        assert_eq!(svc.query_workflow("wf").next_retry_deadline(), Some(1_030));
        assert_eq!(svc.fire_due_retries(1_029).unwrap(), 0);
        assert!(
            svc.poll_activity_task("q").is_none(),
            "before the deadline nothing is available"
        );
        assert_eq!(svc.fire_due_retries(1_030).unwrap(), 1);
        let again = svc
            .poll_activity_task("q")
            .expect("the retry at the deadline");
        assert_eq!(again.scheduled_id, a.scheduled_id);
        assert_eq!(
            svc.query_workflow("wf").pending_activities[&a.scheduled_id].attempts,
            1
        );
        std::fs::remove_file(&path).ok();
    }

    /// **A poisoned step is dead-lettered and the workflow proceeds.** The step is parked with its
    /// error, the other activity completes, the workflow is woken and finishes, and the dead letter
    /// is still there after a restart (durable state, not a log line).
    #[test]
    fn poisoned_step_is_dead_lettered_and_other_steps_proceed() {
        let path = scratch("dead-letter.kvlog");
        let mut svc = Service::open(&path).unwrap();
        svc.start_workflow("wf", "q").unwrap();
        svc.poll_workflow_task("q").unwrap();
        svc.respond_workflow_task_completed(
            "wf",
            &[
                Command::ScheduleActivity {
                    policy: RetryPolicy::new(2, 0),
                },
                Command::ScheduleActivity {
                    policy: RetryPolicy::default(),
                },
            ],
        )
        .unwrap();
        let a = svc.poll_activity_task("q").unwrap();
        let b = svc.poll_activity_task("q").unwrap();
        assert_ne!(a.scheduled_id, b.scheduled_id);

        assert!(matches!(
            svc.fail_activity_task("wf", a.scheduled_id, "flaky", 0)
                .unwrap(),
            ActivityFailure::Retried { .. }
        ));
        svc.fire_due_retries(0).unwrap();
        let a2 = svc.poll_activity_task("q").unwrap();
        assert_eq!(a2.scheduled_id, a.scheduled_id);
        assert_eq!(
            svc.fail_activity_task("wf", a2.scheduled_id, "poison", 0)
                .unwrap(),
            ActivityFailure::DeadLettered { attempts: 2 }
        );
        assert_eq!(svc.dead_letters("wf")[&a.scheduled_id].error, "poison");

        // the other step is untouched and completes; the workflow then finishes around the poison
        svc.respond_activity_task_completed("wf", b.scheduled_id)
            .unwrap();
        svc.poll_workflow_task("q").unwrap();
        svc.respond_workflow_task_completed("wf", &[Command::CompleteWorkflow])
            .unwrap();
        assert_eq!(svc.describe_workflow("wf").status, WfStatus::Completed);

        drop(svc);
        let svc2 = Service::open(&path).unwrap();
        assert_eq!(svc2.dead_letters("wf")[&a.scheduled_id].error, "poison");
        std::fs::remove_file(&path).ok();
    }

    /// **A dead-lettered step is re-runnable when the policy allows it**: the explicit retry puts it
    /// back on the activity queue; a policy that forbids it refuses.
    #[test]
    fn dead_letter_is_rerunnable_when_the_policy_allows() {
        let path = scratch("dead-letter-rerun.kvlog");
        let mut svc = Service::open(&path).unwrap();
        svc.start_workflow("wf", "q").unwrap();
        svc.poll_workflow_task("q").unwrap();
        svc.respond_workflow_task_completed(
            "wf",
            &[
                Command::ScheduleActivity {
                    policy: RetryPolicy {
                        max_attempts: 1,
                        retry_after_seconds: 0,
                        dead_letter_retryable: false,
                    },
                },
                Command::ScheduleActivity {
                    policy: RetryPolicy::new(1, 0),
                },
            ],
        )
        .unwrap();
        let closed = svc.poll_activity_task("q").unwrap();
        let rerunnable = svc.poll_activity_task("q").unwrap();
        assert!(matches!(
            svc.fail_activity_task("wf", closed.scheduled_id, "locked", 0)
                .unwrap(),
            ActivityFailure::DeadLettered { .. }
        ));
        assert!(matches!(
            svc.fail_activity_task("wf", rerunnable.scheduled_id, "temporary", 0)
                .unwrap(),
            ActivityFailure::DeadLettered { .. }
        ));
        assert!(
            !svc.retry_dead_letter("wf", closed.scheduled_id).unwrap(),
            "the policy forbids it"
        );
        assert!(svc.poll_activity_task("q").is_none());
        assert!(svc
            .retry_dead_letter("wf", rerunnable.scheduled_id)
            .unwrap());
        let again = svc.poll_activity_task("q").expect("the re-run step");
        assert_eq!(again.scheduled_id, rerunnable.scheduled_id);
        assert_eq!(
            svc.query_workflow("wf").pending_activities[&rerunnable.scheduled_id].attempts,
            0
        );
        assert!(svc.dead_letters("wf").contains_key(&closed.scheduled_id));
        std::fs::remove_file(&path).ok();
    }
}
