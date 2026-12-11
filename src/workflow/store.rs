//! **The durable store — the engine's persistence, as a `Web` on the `.kvlog`.** (native only)
//!
//! `service/history` reaches for Cassandra/SQL drivers, shard controllers, a mutable-state cache —
//! tens of thousands of LOC. Read through `HashTrinity` + `Web`, the whole durable store is **one
//! structure and under eight operations**:
//!
//! * The store **is a `Web`** (`os/Substrate/Algebra/Web.lean`): `node : wf → event-log` (each
//!   workflow's history) and `adj : wf → [wf]` (parent→child, the **4th/graph face**). Nothing else.
//! * Persistence **is the same fold, one level down.** iotadb's collection is an append-only
//!   `.kvlog` — `S\t{key}\t{value}\n` records, replayed last-write-wins into a map on open
//!   (`Iotadb.lean §3`, `kvReplay`/`kvSet`). That replay is `HashTrinity.insertWith` folded over the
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
//! ## On-disk format (g3 integration)
//!
//! As of this branch the `.kvlog` file is **a [`iotadb_log`] framed log** under the same path:
//! every record carries a `[len: u32 BE][crc32: u32 BE][payload]` header, and the payload is a
//! raw `.kvlog` line WITHOUT the trailing newline (the frame header handles byte separation).
//! A reader that wants the legacy `.kvlog` line layout (e.g. `reference-cli db kv`) calls
//! [`DurableStore::export_kvlog_lines`] to dump the same lines back out.
//!
//! The Lean-spec byte format (`Iotadb.lean §3`) is **preserved** for an `S\t{key}\t{value}\n` line —
//! every line the old store wrote is still a line the new store produces. The only thing that
//! changed is the wrapping: lines now live inside frames, so torn-tail detection, CRC validation
//! and a configurable fsync policy come for free.
//!
//! ## Migration
//!
//! Opening an existing legacy `.kvlog` (plain `S\|…` / `D\|…` text) replays the lines via
//! [`iotadb_log::compat::KvlogReader`], atomically rewrites the file in the new format, and
//! returns a [`DurableStore`] pointing at the rewritten file. After this one-time migration the
//! file is in new format forever. Subsequent opens go straight to the framed path.
//!
//! ## Fsync policy
//!
//! `GroupCommit { max_records: 256, max_bytes: 1 MiB, max_delay: 100 ms }`
//! ([`STORE_FSYNC_POLICY`]). The old path never `fsync`'d, which silently dropped events on a
//! power loss. Per-record `fsync` is too expensive for a workflow engine that takes thousands of
//! events/sec under load; group-commit gives at-most-one-fsync-per-256-records. The count/byte
//! thresholds alone left a hole (G14): on a quiet store the last acknowledged events stayed
//! un-synced *forever*, because nothing ever closed the group. `max_delay` closes it:
//!
//! * **Guarantee:** an event acknowledged by [`DurableStore::append`]/[`DurableStore::link`] more
//!   than 100 ms ago is fsynced, provided the owner calls [`DurableStore::flush_due`] or another
//!   `append`/`link` happens (which syncs first when the oldest un-synced event is >= 100 ms old).
//! * **Residual window:** there is no background thread. A store whose owner neither calls
//!   `flush_due` nor appends again keeps its last events un-synced exactly as before; an owner loop
//!   that calls `flush_due` every `p` ms bounds the age at `100 + p` ms (+ fsync latency). Events
//!   younger than 100 ms may be lost by a power failure. A *process* crash loses nothing that was
//!   written (the bytes are in the page cache); only a power loss / kernel panic can.
//!
//! Documented here, not in a separate header, so the choice is in the same file the policy is
//! enforced. The full contract is on [`iotadb_log::FsyncPolicy::GroupCommit`].
//!
//! Binds to the *real* format: `reference-cli db kv` reads this store's `.kvlog` via
//! [`DurableStore::export_kvlog_lines`] and vice versa.

use super::replay::{replay, Event, EventType, MutableState};
use iotadb_log::{
    compat::{KvlogLine, KvlogReader},
    frame::{decode_at, HEADER_LEN, MAX_LEN},
    reader::open_chunked_reader_at,
    FileWriter, FsyncPolicy, Log,
};
use std::collections::BTreeMap;
use std::fs::{create_dir_all, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// A workflow id.
pub type WfId = String;

/// Time bound on un-synced events, in [`iotadb_log::TICKS_PER_SECOND`] ticks (1 tick = 1 ms):
/// **100 ms**. Derived from the clock's unit, never a bare number, so a ms-vs-µs mismatch cannot
/// silently scale the guarantee. 100 ms caps the steady-trickle cost at ~10 fsyncs/s while keeping
/// the power-loss window at a tenth of a second (+ the owner's `flush_due` period, see
/// [`DurableStore::flush_due`]).
pub const STORE_MAX_DELAY_TICKS: u64 = 100 * iotadb_log::TICKS_PER_SECOND / 1000;

/// The fsync policy this store uses. `GroupCommit` is the production choice (see module-level
/// rustdoc for the rationale), now with a time bound ([`STORE_MAX_DELAY_TICKS`]) so the last
/// acknowledged events of a quiet store are not left un-synced forever. Mutating this on a
/// per-instance basis would require re-plumbing the `Log`; tests that need a different policy
/// construct a `DurableStore::open_with_policy`.
pub const STORE_FSYNC_POLICY: FsyncPolicy = FsyncPolicy::GroupCommit {
    max_records: 256,
    max_bytes: 1024 * 1024,
    max_delay: Some(STORE_MAX_DELAY_TICKS),
};

/// The durable store: a `Web` (node = per-workflow event log, adj = parent→child) over a `.kvlog`.
/// `BTreeMap` keeps the visibility scan and replay order *structural* (no Go-map random order).
pub struct DurableStore {
    node: BTreeMap<WfId, Vec<Event>>, // the Web's node HMap — each workflow's history
    adj: BTreeMap<WfId, Vec<WfId>>,   // the Web's adj HMap — the 4th/graph face
    /// Path of the on-disk file — held alongside the [`Log`] so the public `path()` method
    /// does not need to peek into the log's internals (the field is private to `iotadb_log`).
    log_path: PathBuf,
    /// The framed `.kvlog` log — bytes on disk, CRC-validated, fsync-group-committed.
    /// Always `Some` after `open` returns. `Option` is only there so `drop` can release the
    /// writer handle deterministically without moving fields in the public API.
    log: Option<Log<FileWriter>>,
}

impl DurableStore {
    /// **`open` — the kvReplay fold over the framed log.**
    ///
    /// On a fresh path: create the file (and parent dir), start with empty maps.
    ///
    /// On an existing framed log (g3+ format): walk the records, parse each payload as a
    /// `.kvlog` line (without the trailing `\n`, since the frame handles byte separation),
    /// and rebuild the maps exactly as the old code did.
    ///
    /// On an existing legacy `.kvlog` (plain `S\|…` / `D\|…` text): read it via
    /// [`iotadb_log::compat::KvlogReader`], rebuild the maps, then **atomically rewrite the
    /// file in the new framed format** so subsequent opens go straight to the fast path.
    pub fn open(log_path: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::open_with_policy(log_path, STORE_FSYNC_POLICY)
    }

    /// Same as [`open`] but lets the caller pick the [`FsyncPolicy`]. Exposed for tests
    /// that want `Manual` (fastest) or `EveryRecord` (strictest); production uses
    /// `open` directly with the module-level constant.
    pub fn open_with_policy(
        log_path: impl AsRef<Path>,
        policy: FsyncPolicy,
    ) -> std::io::Result<Self> {
        let path = log_path.as_ref().to_path_buf();
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                create_dir_all(dir)?;
            }
        }

        // ── Detect format and migrate if legacy ────────────────────────────────
        // Read the first frame's worth of bytes; if `decode_at` accepts them as a
        // valid framed record, the file is already in the new format. Otherwise
        // it's a legacy `.kvlog` and we migrate it before opening the framed log.
        let framed_present = is_framed_log(&path)?;
        if !framed_present {
            migrate_legacy_kvlog_to_framed(&path)?;
        }

        // ── Open the framed log ─────────────────────────────────────────────────
        let writer = FileWriter::open_append(&path)?;
        // Use [`Log::open_at_hot`]: if a CRC-protected checkpoint sidecar exists
        // AND the K-tail window verifies, the recovery skips the 0..checkpoint
        // scan. The cold scan is the fallback when no checkpoint has ever been
        // written (e.g. on the very first open after migration). After the
        // migration sync, the checkpoint is created and subsequent opens use
        // the HOT path.
        let (log, _report) = Log::open_at_hot(writer, path.clone(), policy)?;

        // ── Replay the (now framed) log into the in-memory maps ───────────────
        // We use [`open_chunked_reader_at`] directly rather than the public
        // [`Log::read_from`] iterator: `read_from` walks records via the
        // per-record `read_into` path (one open+seek+read per record — the
        // syscall storm the g3 follow-up documented). The `ChunkedFileReader`
        // opens the file once and uses a 64 KiB in-memory buffer — the same
        // path the recovery scan uses internally.
        let mut node: BTreeMap<WfId, Vec<Event>> = BTreeMap::new();
        let mut adj: BTreeMap<WfId, Vec<WfId>> = BTreeMap::new();
        if path.exists() {
            if let Ok(mut reader) = open_chunked_reader_at(&path, 0) {
                while let Ok(Some(frame)) = reader.next_frame() {
                    ingest_line_payload(&frame.payload, &mut node, &mut adj);
                }
            }
        }
        // Events were appended in order, but recovery groups them — sort each log by event id
        // (same rule as the old code).
        for log in node.values_mut() {
            log.sort_by_key(|e| e.event_id);
        }

        Ok(Self {
            node,
            adj,
            log_path: path,
            log: Some(log),
        })
    }

    /// **`append` — insertWith + kvSet.** Push the event onto the workflow's log (the
    /// accumulator/4th face) and append its `S\t{wf}:{eid}\t{enc}` line into the framed log.
    /// The one durable write. Trailing newline is omitted — the frame header handles
    /// byte separation.
    pub fn append(&mut self, wf: &str, event: Event) -> std::io::Result<()> {
        let mut line = Vec::with_capacity(64);
        line.extend_from_slice(b"S\t");
        line.extend_from_slice(wf.as_bytes());
        line.push(b':');
        line.extend_from_slice(event.event_id.to_string().as_bytes());
        line.push(b'\t');
        line.extend_from_slice(encode(&event).as_bytes());
        let log = self
            .log
            .as_mut()
            .expect("log always present while store is alive");
        log.append(&line).map_err(io_err_from_writer)?;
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
        let mut line = Vec::with_capacity(64);
        line.extend_from_slice(b"S\t@edge:");
        line.extend_from_slice(parent.as_bytes());
        line.push(b'\t');
        line.extend_from_slice(child.as_bytes());
        let log = self
            .log
            .as_mut()
            .expect("log always present while store is alive");
        log.append(&line).map_err(io_err_from_writer)?;
        self.adj
            .entry(parent.to_string())
            .or_default()
            .push(child.to_string());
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

    /// **`flush_due` — the owner's half of the time bound.** Fsyncs the log iff the oldest
    /// un-synced event is at least [`STORE_MAX_DELAY_TICKS`] (100 ms) old; returns `true` if it
    /// did. The store has no background thread, so the *owner's loop must call this* (at least
    /// every `p` ms; worst-case age of an acknowledged-but-unsynced event is then `100 + p` ms) —
    /// otherwise the last events of a quiet store stay un-synced until the next `append`/`link`.
    /// A no-op (no fsync) when nothing is pending. See the module docs for the exact guarantee.
    pub fn flush_due(&mut self) -> std::io::Result<bool> {
        let log = self
            .log
            .as_mut()
            .expect("log always present while store is alive");
        log.flush_due().map_err(io_err_from_writer)
    }

    /// Milliseconds until [`flush_due`](Self::flush_due) would sync (`Some(0)` = due now, `None` =
    /// nothing pending): lets the owner loop sleep to the next deadline instead of polling.
    pub fn flush_due_in_ms(&self) -> Option<u64> {
        self.log
            .as_ref()
            .expect("log always present while store is alive")
            .due_in()
    }

    /// Force an fsync now (clean shutdown, or a caller that needs an event durable *before* it
    /// acknowledges something outward). Also refreshes the checkpoint sidecar.
    pub fn sync(&mut self) -> std::io::Result<()> {
        let log = self
            .log
            .as_mut()
            .expect("log always present while store is alive");
        log.sync().map_err(io_err_from_writer)
    }

    /// The path this store persists to (for re-opening — the crash-restart).
    pub fn path(&self) -> &Path {
        &self.log_path
    }

    /// **Export the framed log back to legacy `.kvlog` line format.**
    ///
    /// Walks every record (via the in-memory log), writes its payload + a trailing `\n` to
    /// `out_path`. This is the read path for `reference-cli db kv` against this store's `.kvlog`:
    /// the on-disk format is framed, the export is plain.
    ///
    /// Lines that already end in `\n` are written as-is (with a `\n` appended if missing) —
    /// the typical case is "frame payload is exactly the line, no trailing newline".
    ///
    /// Returns the number of records exported.
    pub fn export_kvlog_lines(&self, out_path: impl AsRef<Path>) -> std::io::Result<u64> {
        let log = self
            .log
            .as_ref()
            .expect("log always present while store is alive");
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(out_path.as_ref())?;
        let mut count: u64 = 0;
        for rec in log.read_from(0) {
            let rec = rec.map_err(io_err_from_iter)?;
            f.write_all(&rec.payload)?;
            // Ensure a trailing newline (frame payload never carries one — that's
            // the framing's job; legacy `.kvlog` lines always end with `\n`).
            if !rec.payload.ends_with(b"\n") {
                f.write_all(b"\n")?;
            }
            count += 1;
        }
        f.sync_all()?;
        Ok(count)
    }
}

// ── helpers (private) ─────────────────────────────────────────────────────────

/// One `.kvlog` line in raw bytes (NO trailing newline — the frame handles byte separation).
///
/// Value form: `tag|ref_id|timer_id|payload`. The payload field is appended last and may be empty
/// (every pre-retry record was `tag|ref_id|timer_id`, which still decodes: a missing fourth field
/// reads as the empty payload).
fn encode(e: &Event) -> String {
    // event_id rides in the key; value = tag|ref_id|timer_id|payload
    format!("{}|{}|{}|{}", e.kind.tag(), e.ref_id, e.timer_id, e.payload)
}

fn decode(event_id: i64, v: &str) -> Option<Event> {
    let mut it = v.splitn(4, '|');
    let tag: u8 = it.next()?.parse().ok()?;
    let ref_id: i64 = it.next()?.parse().ok()?;
    let timer_id = it.next()?.to_string();
    let payload = it.next().unwrap_or("").to_string();
    Some(Event {
        event_id,
        kind: EventType::from_tag(tag)?,
        ref_id,
        timer_id,
        payload,
    })
}

/// Apply one framed-log payload (a legacy `.kvlog` line WITHOUT trailing newline) to the
/// in-memory maps. Same parse rules as the old code's per-line loop. Used by the cold-recovery
/// scan that walks frames via the [`iotadb_log::reader::ChunkedFileReader`] (avoids the
/// per-record `read_into` syscall storm in the public `read_from` iterator).
fn ingest_line_payload(
    payload: &[u8],
    node: &mut BTreeMap<WfId, Vec<Event>>,
    adj: &mut BTreeMap<WfId, Vec<WfId>>,
) {
    let line = match std::str::from_utf8(payload) {
        Ok(s) => s,
        Err(_) => return, // malformed line — keep going
    };
    // The framed-payload lines never carry the trailing newline; if they do (a
    // hand-rolled record that included it), trim once.
    let line = line.strip_suffix('\n').unwrap_or(line);
    let mut f = line.split('\t');
    if let Some("S") = f.next() {
        let (Some(key), Some(val)) = (f.next(), f.next()) else {
            return;
        };
        if let Some(parent) = key.strip_prefix("@edge:") {
            // adjacency record (the 4th/graph face) → child is the value
            adj.entry(parent.to_string())
                .or_default()
                .push(val.to_string());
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
    // 'D' unused for an append-only event log; ignore unknown tags.
}

/// `true` if the file at `path` starts with a valid iotadb-log frame header.
///
/// "Valid" here means: the length field is `1..=MAX_LEN` and the CRC over the payload matches.
/// A real back-compat reader would also need to ensure the payload is a valid `.kvlog` line,
/// but a CRC-passing record is enough to call the file "framed" and avoid falling into the
/// compat reader on a fresh file.
///
/// **Only the first frame is read** — we don't `read_to_end` the file here, because the
/// [`iotadb_log::Log::open`] call right after this does its own buffered read. The first
/// frame's CRC-pass is the single bit that distinguishes "framed" from "legacy"; reading
/// the whole file would double every open.
fn is_framed_log(path: &Path) -> std::io::Result<bool> {
    if !path.exists() {
        return Ok(false); // fresh file: not framed, not legacy — fresh
    }
    let mut f = File::open(path)?;
    let file_len = f.metadata()?.len();
    if file_len < HEADER_LEN as u64 {
        return Ok(false);
    }
    // Read just the first header.
    let mut header = [0u8; HEADER_LEN];
    f.read_exact(&mut header)?;
    let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    if len == 0 || len > MAX_LEN {
        return Ok(false);
    }
    let need = HEADER_LEN + len as usize;
    if (file_len as usize) < need {
        // Less than one frame: either a partial legacy line (no records) or a
        // torn frame. The legacy code would have treated this as "valid prefix
        // empty"; we do the same — call it legacy and let the migration
        // re-process the bytes via the compat reader (which handles trailing
        // fragments by dropping them).
        return Ok(false);
    }
    // Read the payload bytes to validate the CRC.
    let mut payload = vec![0u8; len as usize];
    f.read_exact(&mut payload)?;
    let mut buf = [0u8; HEADER_LEN];
    buf.copy_from_slice(&header);
    let mut frame = Vec::with_capacity(need);
    frame.extend_from_slice(&header);
    frame.extend_from_slice(&payload);
    match decode_at(&frame, 0) {
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

/// One-time legacy→framed migration. Reads the existing `.kvlog` text, writes each line into
/// the new file as a framed record, atomically swaps.
///
/// Safe because:
/// - reads the file first (no concurrent writes — we're a single-process engine)
/// - writes to `<path>.migrate.tmp` and fsyncs it
/// - renames the original to `<path>.bak` (best-effort cleanup of any prior .bak)
/// - renames the tmp file onto the original
/// - fsyncs the parent directory so the rename survives a power loss
fn migrate_legacy_kvlog_to_framed(path: &Path) -> std::io::Result<()> {
    // Read the whole legacy file (it's bounded by WAL rule: any line without a trailing
    // newline is a torn fragment and is dropped by the compat reader).
    let bytes = if path.exists() {
        let mut buf = Vec::new();
        File::open(path)?.read_to_end(&mut buf)?;
        buf
    } else {
        Vec::new()
    };

    let tmp_path = tmp_sibling(path, "migrate");
    let bak_path = path.with_extension("bak");
    let _ = std::fs::remove_file(&tmp_path); // best-effort clear

    // Write framed records into the tmp file.
    {
        let writer = FileWriter::open_append(&tmp_path)?;
        let (mut log, _report) = Log::open(writer, tmp_path.clone(), FsyncPolicy::Manual)?;
        if !bytes.is_empty() {
            let reader = KvlogReader::new(&bytes);
            for line in reader {
                let line = match line {
                    Ok(l) => l,
                    Err(_) => continue, // malformed legacy line — skip, same as old code
                };
                let payload = match line {
                    KvlogLine::Set { key, value } => {
                        let mut v = Vec::with_capacity(2 + key.len() + value.len());
                        v.extend_from_slice(b"S\t");
                        v.extend_from_slice(&key);
                        v.push(b'\t');
                        v.extend_from_slice(&value);
                        v
                    }
                    KvlogLine::Del { key } => {
                        let mut v = Vec::with_capacity(2 + key.len());
                        v.extend_from_slice(b"D\t");
                        v.extend_from_slice(&key);
                        v
                    }
                };
                log.append(&payload).map_err(io_err_from_writer)?;
            }
            log.sync().map_err(io_err_from_writer)?;
        }
    }

    // Atomic swap: old → .bak, tmp → path.
    let _ = std::fs::remove_file(&bak_path); // clear any stale .bak
    if path.exists() {
        std::fs::rename(path, &bak_path)?;
    }
    std::fs::rename(&tmp_path, path)?;

    // Parent dir fsync so the rename itself survives a power loss.
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }
    }

    // Best-effort cleanup of the .bak.
    let _ = std::fs::remove_file(&bak_path);
    Ok(())
}

fn tmp_sibling(current: &Path, label: &str) -> PathBuf {
    let parent = current.parent().unwrap_or_else(|| Path::new("."));
    let stem = current
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("kvlog");
    parent.join(format!(".{stem}.{label}.tmp"))
}

fn io_err_from_writer(e: iotadb_log::WriterError) -> std::io::Error {
    use iotadb_log::WriterError;
    match e {
        WriterError::Io(e) => e,
        WriterError::SimulatedCrash => std::io::Error::other("simulated crash"),
    }
}

fn io_err_from_iter(e: iotadb_log::log::FrameReadErr) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{e}"))
}

// iotadb_log::Log doesn't expose a `.path()` getter; we hold the path separately on the
// store so the public `path()` method doesn't need to peek at the Log's private field.

#[cfg(test)]
mod tests {
    use super::super::engine::{Command, WorkflowExecution};
    use super::*;
    use crate::workflow::replay::RetryPolicy;

    fn scratch(name: &str) -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        p.push(name);
        let _ = std::fs::remove_file(&p);
        p
    }

    /// **G14 guard**: the production policy is a *bounded* group commit. If someone drops the
    /// `max_delay` (re-opening the idle-log hole) or edits it with the wrong unit, this fails.
    #[test]
    fn store_fsync_policy_has_a_bounded_delay() {
        assert_eq!(STORE_MAX_DELAY_TICKS, 100, "100 ms in 1-tick-per-ms units");
        match STORE_FSYNC_POLICY {
            FsyncPolicy::GroupCommit {
                max_records,
                max_bytes,
                max_delay,
            } => {
                assert_eq!(max_records, 256);
                assert_eq!(max_bytes, 1024 * 1024);
                assert_eq!(max_delay, Some(STORE_MAX_DELAY_TICKS));
            }
            other => panic!("DurableStore must use a bounded GroupCommit, got {other:?}"),
        }
    }

    /// **G14, store level (real clock)**: on a quiet store the last acknowledged event becomes
    /// durable once `max_delay` has passed and the owner calls `flush_due`; `flush_due` is a
    /// no-op when nothing is pending. Only the sleep-then-sync direction is asserted (the "younger
    /// than max_delay may be lost" side is pinned deterministically at the `Log` level with a
    /// `ManualClock`, `iotadb-log/src/properties.rs`).
    #[test]
    fn flush_due_makes_the_last_event_of_a_quiet_store_durable() {
        let path = scratch("flush_due.kvlog");
        let mut s = DurableStore::open(&path).unwrap();
        assert!(!s.flush_due().unwrap(), "empty store: nothing pending");
        assert_eq!(s.flush_due_in_ms(), None);
        s.append("wf-q", Event::new(1, EventType::WorkflowExecutionStarted))
            .unwrap();
        assert!(
            s.flush_due_in_ms().is_some(),
            "an acknowledged, un-synced event is pending"
        );
        std::thread::sleep(std::time::Duration::from_millis(STORE_MAX_DELAY_TICKS + 50));
        assert_eq!(s.flush_due_in_ms(), Some(0), "past max_delay: due now");
        assert!(
            s.flush_due().unwrap(),
            "flush_due must fsync the quiet store's last event"
        );
        assert!(!s.flush_due().unwrap(), "and then be a no-op");
        assert_eq!(s.flush_due_in_ms(), None);
        drop(s);
        let s2 = DurableStore::open(&path).unwrap();
        assert_eq!(s2.history("wf-q").len(), 1);
        std::fs::remove_file(&path).ok();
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
        e.complete_workflow_task(&[
            Command::ScheduleActivity {
                policy: RetryPolicy::default(),
            },
            Command::StartTimer {
                timer_id: "t".into(),
            },
        ]);
        let act = *e.state.pending_activities.keys().next().unwrap();
        e.complete_activity(act);
        let live = e.state.clone();

        {
            let mut s = DurableStore::open(&path).unwrap();
            for ev in &e.history {
                s.append("wf-1", ev.clone()).unwrap();
            }
            assert_eq!(s.state("wf-1"), live);
        } // store dropped — log flushed, nothing else persisted

        // reopen from disk alone
        let s2 = DurableStore::open(&path).unwrap();
        assert_eq!(
            s2.state("wf-1"),
            live,
            "recovered state must equal the live replay"
        );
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
            s.append("parent", Event::new(1, EventType::WorkflowExecutionStarted))
                .unwrap();
            s.append("child", Event::new(1, EventType::WorkflowExecutionStarted))
                .unwrap();
            s.link("parent", "child").unwrap();
        }
        let s2 = DurableStore::open(&path).unwrap();
        assert_eq!(s2.children("parent"), &["child".to_string()]);
        assert_eq!(s2.workflows().len(), 2);
        std::fs::remove_file(&path).ok();
    }

    /// **WAL torn-write recovery** (iotadb's `aof-load-truncated`): a crash mid-append leaves an
    /// un-terminated final record. Recovery drops exactly that one and keeps every intact commit.
    #[test]
    fn torn_final_record_is_truncated() {
        let path = scratch("torn.kvlog");
        {
            let mut s = DurableStore::open(&path).unwrap();
            s.append("wf", Event::new(1, EventType::WorkflowExecutionStarted))
                .unwrap();
            s.append("wf", Event::new(2, EventType::WorkflowTaskScheduled))
                .unwrap();
        }
        // simulate a torn append: a frame header that's a valid length but a CRC mismatch
        // (equivalent of a torn mid-write — the recovery scan stops at the first bad CRC).
        {
            let mut h = OpenOptions::new().append(true).open(&path).unwrap();
            // 8-byte header: length=3, crc32=0xDEADBEEF, then 3 bytes of garbage payload.
            // Recovery stops here: the CRC doesn't match → file truncated to the last valid prefix.
            h.write_all(&3u32.to_be_bytes()).unwrap();
            h.write_all(&0xDEAD_BEEFu32.to_be_bytes()).unwrap();
            h.write_all(b"abc").unwrap();
        }
        let s2 = DurableStore::open(&path).unwrap();
        assert_eq!(
            s2.history("wf").len(),
            2,
            "torn record dropped, intact prefix kept"
        );
        std::fs::remove_file(&path).ok();
    }

    /// **Legacy migration**: an existing legacy `.kvlog` opens and rewrites itself in framed format.
    /// After this one-time migration the file is in new format forever and the in-memory state
    /// matches what the legacy reader would have produced.
    #[test]
    fn legacy_kvlog_migrates_to_framed() {
        let path = scratch("legacy_migrate.kvlog");
        // Hand-write a legacy `.kvlog` (S\t…\n lines, no framing). Use the wire format the
        // engine actually writes: `tag|ref|timer` where `tag` is the EventType index.
        //   0 = WorkflowExecutionStarted; 1 = WorkflowTaskScheduled.
        {
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.write_all(b"S\twf-1:1\t0|0|\n").unwrap();
            f.write_all(b"S\twf-2:1\t1|0|\n").unwrap();
            f.write_all(b"S\t@edge:wf-1\tchrg\n").unwrap();
            f.sync_all().unwrap();
        }
        // Open it: migration runs.
        let s = DurableStore::open(&path).unwrap();
        assert_eq!(s.workflows().len(), 2);
        assert_eq!(s.children("wf-1"), &["chrg".to_string()]);
        assert_eq!(s.history("wf-1").len(), 1);
        assert_eq!(s.history("wf-2").len(), 1);
        drop(s);

        // Reopen: it's now framed; the maps rebuild identically.
        let s2 = DurableStore::open(&path).unwrap();
        assert_eq!(s2.workflows().len(), 2);
        assert_eq!(s2.children("wf-1"), &["chrg".to_string()]);
        assert_eq!(s2.history("wf-1").len(), 1);
        assert_eq!(s2.history("wf-2").len(), 1);

        // Sanity: the file now starts with a framed header (length+CRC), not a 'S' byte.
        let mut head = [0u8; 1];
        File::open(&path).unwrap().read_exact(&mut head).unwrap();
        assert_ne!(
            head[0], b'S',
            "file rewritten in framed format, first byte is no longer 'S'"
        );
        // First 4 bytes = length (any non-zero value), 5..8 = CRC.
        let mut header = [0u8; 8];
        File::open(&path).unwrap().read_exact(&mut header).unwrap();
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        assert!(len > 0 && len <= MAX_LEN, "framed length in [1, MAX_LEN]");

        std::fs::remove_file(&path).ok();
    }

    /// **Export back to legacy `.kvlog` line format** — `reference-cli db kv` compat is preserved via
    /// [`DurableStore::export_kvlog_lines`].
    #[test]
    fn export_kvlog_lines_round_trips() {
        let path = scratch("export.kvlog");
        let out_path = scratch("export_dump.kvlog");
        {
            let mut s = DurableStore::open(&path).unwrap();
            s.append("wf-1", Event::new(1, EventType::WorkflowExecutionStarted))
                .unwrap();
            s.append("wf-1", Event::new(2, EventType::WorkflowTaskScheduled))
                .unwrap();
            s.link("parent", "child").unwrap();
        }
        let s = DurableStore::open(&path).unwrap();
        let count = s.export_kvlog_lines(&out_path).unwrap();
        assert_eq!(count, 3);

        // The dump is plain kvlog lines (one per record, trailing newlines).
        let dump = std::fs::read(&out_path).unwrap();
        let s_str = std::str::from_utf8(&dump).unwrap();
        assert_eq!(
            s_str.matches('\n').count(),
            3,
            "every exported line ends in \\n"
        );
        assert!(s_str.contains("S\twf-1:1\t"));
        assert!(s_str.contains("S\twf-1:2\t"));
        assert!(s_str.contains("S\t@edge:parent\tchild\n"));

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&out_path).ok();
    }

    /// **The payload field survives the durable round-trip** — a retry policy or error text written
    /// to the log is what replay reads after a restart.
    #[test]
    fn event_payload_survives_restart() {
        let path = scratch("payload.kvlog");
        {
            let mut s = DurableStore::open(&path).unwrap();
            s.append("wf", Event::new(1, EventType::WorkflowExecutionStarted))
                .unwrap();
            s.append(
                "wf",
                Event::new(2, EventType::ActivityTaskScheduled).payload("3:30:1"),
            )
            .unwrap();
        }
        let s2 = DurableStore::open(&path).unwrap();
        assert_eq!(s2.history("wf")[1].payload, "3:30:1");
        std::fs::remove_file(&path).ok();
    }
}
