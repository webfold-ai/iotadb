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

use super::engine::{Command, WorkflowExecution};
use super::replay::{replay, Event, EventType, MutableState, WfStatus, WfTask};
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
        let mut svc = Self { store, wf_tasks: BTreeMap::new(), act_tasks: BTreeMap::new() };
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
            self.wf_tasks.entry(tq.clone()).or_default().push_back(wf.to_string());
        }
        for (sched, info) in &st.pending_activities {
            if !info.started {
                self.act_tasks
                    .entry(tq.clone())
                    .or_default()
                    .push_back(ActivityTask { wf_id: wf.to_string(), scheduled_id: *sched });
            }
        }
    }

    // ── the shared spine: load (replay) → step → persist the delta → dispatch ──────────────────────
    fn load(&self, wf: &str) -> WorkflowExecution {
        let history = self.store.history(wf).to_vec();
        WorkflowExecution { state: replay(&history), history }
    }

    fn persist_delta(&mut self, wf: &str, e: &WorkflowExecution, before: usize) -> std::io::Result<()> {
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
                    self.wf_tasks.entry(tq.to_string()).or_default().push_back(wf.to_string());
                }
                EventType::ActivityTaskScheduled => {
                    self.act_tasks
                        .entry(tq.to_string())
                        .or_default()
                        .push_back(ActivityTask { wf_id: wf.to_string(), scheduled_id: ev.event_id });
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
        Some(WorkflowTask { wf_id: wf, history: e.history })
    }

    /// `RespondWorkflowTaskCompleted` — apply the worker's commands as events; the transfer-queue rule
    /// enqueues any activity tasks they scheduled.
    pub fn respond_workflow_task_completed(&mut self, wf_id: &str, commands: &[Command]) -> std::io::Result<()> {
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
    pub fn respond_activity_task_completed(&mut self, wf_id: &str, scheduled_id: i64) -> std::io::Result<()> {
        let mut e = self.load(wf_id);
        let tq = e.state.task_queue.clone();
        let before = e.history.len();
        e.complete_activity(scheduled_id);
        self.persist_delta(wf_id, &e, before)?;
        let delta = e.history[before..].to_vec();
        self.dispatch(wf_id, &tq, &delta);
        Ok(())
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
            assert_eq!(t.history.first().map(|e| e.kind), Some(EventType::WorkflowExecutionStarted));
            svc.respond_workflow_task_completed("order-1", &[Command::ScheduleActivity]).unwrap();
            assert_eq!(svc.describe_workflow("order-1").pending_activities, 1);

            // the activity worker runs it
            let a = svc.poll_activity_task("tq").expect("an activity task");
            svc.respond_activity_task_completed("order-1", a.scheduled_id).unwrap();
            assert_eq!(svc.describe_workflow("order-1").pending_activities, 0);

            // decision 2: the activity completion woke a new task; the worker completes the workflow
            let t2 = svc.poll_workflow_task("tq").expect("a second workflow task");
            assert_eq!(t2.wf_id, "order-1");
            svc.respond_workflow_task_completed("order-1", &[Command::CompleteWorkflow]).unwrap();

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
        let t = svc2.poll_workflow_task("q").expect("the scheduled task re-derived after restart");
        assert_eq!(t.wf_id, "wf");
        // and it can be driven to completion post-restart
        svc2.respond_workflow_task_completed("wf", &[Command::CompleteWorkflow]).unwrap();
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
        let t = svc.poll_workflow_task("q").expect("signal scheduled a task");
        assert_eq!(t.wf_id, "wf");
        assert_eq!(svc.query_workflow("wf").signal_count, 1);
        std::fs::remove_file(&path).ok();
    }
}
