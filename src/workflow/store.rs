//! **The durable store — the engine's persistence, as a `Web` on the `.kvlog`.** (native only)
//!
//! `service/history` reaches for Cassandra/SQL drivers, shard controllers, a mutable-state cache —
//! tens of thousands of LOC. Read through `HashTrinity` + `Web`, the whole durable store is **one
//! structure and under eight operations**:
//!
//! * The store **is a `Web`** (`os/Substrate/Algebra/Web.lean`): `node : wf → event-log` (each
//!   workflow's history) and `adj : wf → [wf]` (parent→child, the **4th/graph face**). Nothing else.
//! * Persistence **is the same fold, one level down.** sangdb's collection is an append-only
//!   `.kvlog` — `S\t{key}\t{value}\n` records, replayed last-write-wins into a map on open
//!   (`SangDb.lean §3`, `kvReplay`/`kvSet`). That replay is `HashTrinity.insertWith` folded over the
//!   log; the event history is *itself* an append-only log. So the event log and its persistence are
//!   the **same operation** — `recover` folds the `.kvlog` to rebuild the histories, then `replay`
//!   folds each history to rebuild the state. Event-sourcing is the fold all the way down.
//! * **Crash-survival is free** because of the engine invariant `state == replay(history)`: the disk
//!   holds only the log; the state is never persisted, always re-folded. A torn mid-append (crash
//!   between the bytes and the `\n`) drops exactly that one record — durable to the last intact
//!   commit (Redis-AOF `aof-load-truncated`, `kvReplay`'s WAL rule), test-verified below.
//!
//! The eight (here seven) bindings — every one a `HashTrinity`/`Web` face:
//!   `open` (kvReplay fold) · `append` (insertWith + `kvSet`) · `history` (getNode) ·
//!   `state` (getNode▸replay) · `link`/`children` (addEdge/neighbors, 4th face) · `workflows`
//!   (the keys = the `preduce`/visibility scan). No driver, no cache, no shard manager.
//!
//! Binds to the *real* format: `sang db kv` reads this store's `.kvlog` and vice versa.

use super::replay::{replay, Event, EventType, MutableState};
use std::collections::BTreeMap;
use std::fs::{create_dir_all, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// A workflow id.
pub type WfId = String;

/// The durable store: a `Web` (node = per-workflow event log, adj = parent→child) over a `.kvlog`.
/// `BTreeMap` keeps the visibility scan and replay order *structural* (no Go-map random order).
pub struct DurableStore {
    node: BTreeMap<WfId, Vec<Event>>, // the Web's node HMap — each workflow's history
    adj: BTreeMap<WfId, Vec<WfId>>,   // the Web's adj HMap — the 4th/graph face
    log_path: PathBuf,
    handle: File, // append-only kvlog handle (the one cut to disk)
}

// ── the wire: an event ⇄ a kvlog value (no tab/newline; the .kvlog splits on those) ──────────────
fn encode(e: &Event) -> String {
    // event_id rides in the key; value = tag|ref_id|timer_id
    format!("{}|{}|{}", e.kind.tag(), e.ref_id, e.timer_id)
}
fn decode(event_id: i64, v: &str) -> Option<Event> {
    let mut it = v.splitn(3, '|');
    let tag: u8 = it.next()?.parse().ok()?;
    let ref_id: i64 = it.next()?.parse().ok()?;
    let timer_id = it.next()?.to_string(); // may contain '|', faithfully kept
    Some(Event { event_id, kind: EventType::from_tag(tag)?, ref_id, timer_id })
}

impl DurableStore {
    /// **`open` — the kvReplay fold.** Read the `.kvlog`, replay its intact records (dropping a torn
    /// trailing fragment, the WAL rule) into the node map. The whole store rebuilt by one fold.
    pub fn open(log_path: impl AsRef<Path>) -> std::io::Result<Self> {
        let log_path = log_path.as_ref().to_path_buf();
        if let Some(dir) = log_path.parent() {
            if !dir.as_os_str().is_empty() {
                create_dir_all(dir)?;
            }
        }
        let mut node: BTreeMap<WfId, Vec<Event>> = BTreeMap::new();
        let mut adj: BTreeMap<WfId, Vec<WfId>> = BTreeMap::new();

        if log_path.exists() {
            let mut txt = String::new();
            File::open(&log_path)?.read_to_string(&mut txt)?;
            // WAL recovery: only newline-terminated records are intact; a trailing fragment is torn.
            let mut recs: Vec<&str> = txt.split('\n').collect();
            if txt.ends_with('\n') {
                recs.pop(); // the empty tail after the final '\n'
            } else {
                recs.pop(); // the torn, un-terminated final record — never folded
            }
            for line in recs {
                let mut f = line.split('\t');
                match f.next() {
                    Some("S") => {
                        let (Some(key), Some(val)) = (f.next(), f.next()) else { continue };
                        if let Some(parent) = key.strip_prefix("@edge:") {
                            // adjacency record (the 4th/graph face) → child is the value
                            adj.entry(parent.to_string()).or_default().push(val.to_string());
                        } else if let Some(cut) = key.rfind(':') {
                            // event record "{wf}:{eid}" (split on the LAST ':', so wf may contain ':')
                            let wf = key[..cut].to_string();
                            if let Ok(eid) = key[cut + 1..].parse::<i64>() {
                                if let Some(ev) = decode(eid, val) {
                                    node.entry(wf).or_default().push(ev);
                                }
                            }
                        }
                    }
                    _ => {} // 'D' unused for an append-only event log; ignore unknown
                }
            }
            // events were appended in order, but recovery groups them — sort each log by event id
            for log in node.values_mut() {
                log.sort_by_key(|e| e.event_id);
            }
        }

        let handle = OpenOptions::new().create(true).append(true).open(&log_path)?;
        Ok(Self { node, adj, log_path, handle })
    }

    fn append_line(&mut self, line: &str) -> std::io::Result<()> {
        self.handle.write_all(line.as_bytes())?;
        self.handle.write_all(b"\n")?;
        Ok(())
    }

    /// **`append` — insertWith + kvSet.** Push the event onto the workflow's log (the accumulator/4th
    /// face) and append its `S\t{wf}:{eid}\t{enc}` record to the `.kvlog`. The one durable write.
    pub fn append(&mut self, wf: &str, event: Event) -> std::io::Result<()> {
        self.append_line(&format!("S\t{}:{}\t{}", wf, event.event_id, encode(&event)))?;
        self.node.entry(wf.to_string()).or_default().push(event);
        Ok(())
    }

    /// **`history` — getNode.** The workflow's event log (the durable truth).
    pub fn history(&self, wf: &str) -> &[Event] {
        self.node.get(wf).map(Vec::as_slice).unwrap_or(&[])
    }

    /// **`state` — getNode ▸ replay.** The mutable state, re-folded from the log. Never stored,
    /// always the replay — which is exactly why a restart loses nothing.
    pub fn state(&self, wf: &str) -> MutableState {
        replay(self.history(wf))
    }

    /// **`link` — addEdge (4th face).** Record a parent→child edge, durably.
    pub fn link(&mut self, parent: &str, child: &str) -> std::io::Result<()> {
        self.append_line(&format!("S\t@edge:{}\t{}", parent, child))?;
        self.adj.entry(parent.to_string()).or_default().push(child.to_string());
        Ok(())
    }

    /// **`children` — neighbors.** A workflow's child executions.
    pub fn children(&self, parent: &str) -> &[WfId] {
        self.adj.get(parent).map(Vec::as_slice).unwrap_or(&[])
    }

    /// **`workflows` — the keys = the preduce/visibility scan.** Every execution, deterministically
    /// ordered (the parallel `Web` reduce over the node map).
    pub fn workflows(&self) -> Vec<WfId> {
        self.node.keys().cloned().collect()
    }

    /// The path this store persists to (for re-opening — the crash-restart).
    pub fn path(&self) -> &Path {
        &self.log_path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::engine::{Command, WorkflowExecution};

    fn scratch(name: &str) -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        p.push(name);
        let _ = std::fs::remove_file(&p);
        p
    }

    /// **Durability**: drive a workflow into the store, drop it, re-open from disk — the recovered
    /// state equals the live replay byte for byte. State survives a restart because the log does and
    /// recovery is the fold.
    #[test]
    fn state_survives_restart() {
        let path = scratch("restart.kvlog");
        // run a workflow through the engine, persisting every produced event
        let mut e = WorkflowExecution::start();
        e.start_workflow_task();
        e.complete_workflow_task(&[Command::ScheduleActivity, Command::StartTimer { timer_id: "t".into() }]);
        let act = *e.state.pending_activities.keys().next().unwrap();
        e.complete_activity(act);
        let live = e.state.clone();

        {
            let mut s = DurableStore::open(&path).unwrap();
            for ev in &e.history {
                s.append("wf-1", ev.clone()).unwrap();
            }
            assert_eq!(s.state("wf-1"), live);
        } // store dropped — handle closed, nothing else persisted

        // reopen from disk alone
        let s2 = DurableStore::open(&path).unwrap();
        assert_eq!(s2.state("wf-1"), live, "recovered state must equal the live replay");
        assert_eq!(s2.history("wf-1").len(), e.history.len());
        assert_eq!(s2.workflows(), vec!["wf-1".to_string()]);
        std::fs::remove_file(&path).ok();
    }

    /// **The 4th face survives too** — parent→child edges persist and reload.
    #[test]
    fn graph_survives_restart() {
        let path = scratch("graph.kvlog");
        {
            let mut s = DurableStore::open(&path).unwrap();
            s.append("parent", Event::new(1, EventType::WorkflowExecutionStarted)).unwrap();
            s.append("child", Event::new(1, EventType::WorkflowExecutionStarted)).unwrap();
            s.link("parent", "child").unwrap();
        }
        let s2 = DurableStore::open(&path).unwrap();
        assert_eq!(s2.children("parent"), &["child".to_string()]);
        assert_eq!(s2.workflows().len(), 2);
        std::fs::remove_file(&path).ok();
    }

    /// **WAL torn-write recovery** (sangdb's `aof-load-truncated`): a crash mid-append leaves an
    /// un-terminated final record. Recovery drops exactly that one and keeps every intact commit.
    #[test]
    fn torn_final_record_is_truncated() {
        let path = scratch("torn.kvlog");
        {
            let mut s = DurableStore::open(&path).unwrap();
            s.append("wf", Event::new(1, EventType::WorkflowExecutionStarted)).unwrap();
            s.append("wf", Event::new(2, EventType::WorkflowTaskScheduled)).unwrap();
        }
        // simulate a torn append: a record with no trailing newline
        {
            let mut h = OpenOptions::new().append(true).open(&path).unwrap();
            h.write_all(b"S\twf:3\t99|0|").unwrap(); // garbage tag, no '\n' — torn
        }
        let s2 = DurableStore::open(&path).unwrap();
        assert_eq!(s2.history("wf").len(), 2, "torn record dropped, intact prefix kept");
        std::fs::remove_file(&path).ok();
    }
}
