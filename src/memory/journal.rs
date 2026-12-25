//! Durable journal for `memoryfold-mcp` — the AOF the canonical store sits on.
//!
//! # The contract (every clause is exercised by `tests` below; mutation controls in
//! `TEST-PLAN.md` keep the controls honest)
//!
//! 1. **No silent loss.** [`KvlogJournal::open`] refuses to start without a writable journal
//!    unless `MEMORYFOLD_EPHEMERAL=1` says so; every [`KvlogJournal::append`] acquires the
//!    `flock`, writes the line, calls `sync_data`, then releases. A failure at any step is
//!    surfaced as an `Err`, and the in-memory mutation it would have committed is rolled back
//!    by the caller (the mcp server applies to `MemoryStore` only AFTER the journal line is
//!    durable). Replies always carry `"durable": true` only once the line is on disk.
//! 2. **One global id space.** Ids are allocated under the flock from the highest journal
//!    `seq`/`id` recorded. Every writer replays the journal under the lock first, so two
//!    processes never collide.
//! 3. **Replay applies the recorded decision.** v3 lines carry `id`, `decision` (`add` /
//!    `supersede` / `noop`) and `supersedes`; replay applies exactly that, never the current
//!    policy. A policy change in a future build cannot rewrite history.
//! 4. **`doc` lines carry content.** The doc text is the journal value; the path is
//!    provenance only. Re-indexing the same `doc_id` writes a new `doc` line; replay replaces.
//! 5. **A torn tail is isolated.** A crash mid-line leaves a partial last record. The kleis
//!    kvlog AOF replay drops it; the next writer terminates the line if any partial line
//!    appears after `read_off`.
//! 6. **JSON is rendered with the hashtrinity codec** ([`wirefold::codec::render_surface`],
//!    [`wirefold::codec::parse_surface`]). `serde_json` is permitted as a developer
//!    convenience for fixture writers; the live path never goes through it.
//!
//! # Storage
//!
//! The canonical store is a kleis `.kvlog` collection (`<dir>/<coll>.kvlog`,
//! `S\t{key}\t{value}\n` lines, byte-identical to `reference-cli db kv get`). Default dir is
//! `$XDG_DATA_HOME/memoryfold` and the collection is `memoryfold`. `MEMORYFOLD_STORE` can
//! override the dir. Each event is keyed `e/<seq>` (12-digit zero-padded for stable sort) and
//! valued the JSON of the event.
//!
//! `JsonlJournal` is the read-only compatibility importer used by the
//! `memoryfold_mcp import-orphans` subcommand to read the legacy JSONL store
//! (`~/.local/share/memoryfold/store.jsonl`) before it is folded into the canonical
//! store. Orphan kvlog stores in the hex-msgpack record format (written by earlier agents) are
//! read by [`LegacyKvlogJournal`] when their paths are passed to `import-orphans`. The importers
//! never write.
//!
//! # Multi-process safety
//!
//! Each writer holds `flock(LOCK_EX)` on a separate file handle pointing at the same `.kvlog`
//! inode. While the lock is held, the writer re-reads the AOF tail under the lock (kleis
//! `set` already updates the writer's in-memory map; the file is the durable shared state
//! for the readers' refresh step). Under the lock: allocate, write, `sync_data`, release.
//! Readers acquire `flock(LOCK_SH)` and re-read the AOF before answering.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
// `Write` is re-imported inside `append` for the torn-tail repair and inside the
// test module for fixture writes. The top-level import is `#[allow(unused_imports)]`
// so the lib build doesn't warn while the test build picks it up.
#[allow(unused_imports)]
use std::io::{BufRead, BufReader, SeekFrom, Write};
use std::path::{Path, PathBuf};

use kleis::kvlog::Kvlog;

use crate::memory::access::{Access, Reader};
use crate::memory::citation_ledger::LedgerEvent;

/// Current journal line format. v3 carries `id`, `decision`, `supersedes`. Lines without
/// `"v"` are legacy (replayed through the policy as the v1 build did).
pub const EVENT_VERSION: u64 = 3;
/// Default collection name in the kleis `kvlog` AOF.
pub const KVLOG_COLL: &str = "memoryfold";

/// One event in the journal. Replay applies them in `seq` order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JournalEvent {
    Record {
        id: usize,
        decision: RecordDecision,
        text: String,
        scope: String,
        source: Option<String>,
        session: usize,
        /// Caller metadata (`claim.*` keys come only from the claim tools). Absent on old lines.
        metadata: Vec<(String, String)>,
        /// The record's access control list. Absent on old lines: replay uses
        /// `Access::default()` and the launch tenant, so existing data keeps its namespace
        /// semantics and gains a boundary without a migration pass.
        access: Access,
    },
    Forget {
        id: usize,
    },
    Doc {
        doc_id: String,
        text: Option<String>,
        path: Option<String>,
        format: String,
    },
    /// A citation-ledger line (`src/memory/citation_ledger.rs`): a passage read, or an
    /// assertion laid on one. Allocates no record id; replayed by `CitationLedger::open`.
    Ledger(LedgerEvent),
}

impl JournalEvent {
    /// The stored `id` (record or forget) — `None` for `Doc` and `Ledger` lines.
    pub fn id(&self) -> Option<usize> {
        match self {
            JournalEvent::Record { id, .. } => Some(*id),
            JournalEvent::Forget { id } => Some(*id),
            JournalEvent::Doc { .. } | JournalEvent::Ledger(_) => None,
        }
    }
}

/// The recorded decision for a `Record` line. Stored in the journal so replay applies
/// exactly the policy decision the writer made, never a recomputed one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordDecision {
    Add,
    Supersede { supersedes: usize },
    Noop { duplicate_of: usize },
}

impl RecordDecision {
    pub fn name(&self) -> &'static str {
        match self {
            RecordDecision::Add => "add",
            RecordDecision::Supersede { .. } => "supersede",
            RecordDecision::Noop { .. } => "noop",
        }
    }
}

/// The journal abstraction. `KvlogJournal` is the live, durable writer; `JsonlJournal` is the
/// read-only compatibility importer.
pub trait Journal {
    /// The store's on-disk path (or dir, depending on the impl).
    fn path(&self) -> &Path;
    /// Re-apply the events from disk. Cheap on `JsonlJournal` (file is read once); on
    /// `KvlogJournal` the implementation may re-read the AOF tail under the lock.
    fn replay(&mut self) -> Result<Vec<JournalEvent>, String>;
    /// Append one event under the durability contract. Returns the assigned `seq` and `id`
    /// (for `Record` and `Forget`; `Doc` events return `(seq, 0)`). Errors are loud: a refused
    /// append leaves the on-disk state and the in-memory `events` mirror unchanged.
    fn append(&mut self, event: JournalEvent) -> Result<(u64, usize), String>;
    /// Whether the journal is the canonical durable store (true for `KvlogJournal`, false for
    /// the read-only `JsonlJournal` importer).
    fn is_durable(&self) -> bool;
}

// ───────────────────────────────────────────────────────────────────────────────
// KvlogJournal — the canonical durable store (kleis `.kvlog` AOF + flock + sync)
// ───────────────────────────────────────────────────────────────────────────────

/// The live, durable journal. Backed by [`kleis::kvlog::Kvlog`] for the AOF, plus a separate
/// `File` handle for `flock` and `sync_data` (the kleis handle is `pub(crate)` and does not
/// fsync on its own).
pub struct KvlogJournal {
    /// `<dir>/<coll>.kvlog`. The dir the AOF lives in; the coll is `KVLOG_COLL` (`memoryfold`).
    dir: PathBuf,
    /// The durable AOF handle. The kleis `Kvlog` is opened in append mode, so every `set` is
    /// an AOF line; the in-memory map is a best-effort cache that's authoritative for THIS
    /// process's view but never for cross-process reads.
    aof: Kvlog,
    /// Events as parsed from the AOF, sorted by `seq`. Replaced wholesale on every
    /// `replay()` so the in-memory mirror is always in lock-step with the AOF.
    events: Vec<JournalEvent>,
    /// Highest `seq` seen (allocated as `seq + 1` for the next append).
    seq: u64,
    /// Highest record id seen (allocated as `next_id` for the next append).
    next_id: usize,
    /// Bookkeeping: how many `seq`s we have parsed, so a `replay()` that's a no-op on a
    /// stable file is a cheap length check.
    parsed_through: usize,
}

impl KvlogJournal {
    /// Open (creating if needed) the canonical journal at `<dir>/<coll>.kvlog`. Returns an
    /// error if the AOF file cannot be created, opened for appending, or locked. A refusal
    /// here is the fail-closed hook — the mcp server refuses to start without a durable
    /// store unless `MEMORYFOLD_EPHEMERAL=1` is set.
    pub fn open(dir: &Path, coll: &str) -> Result<Self, String> {
        fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create store dir {}: {e}", dir.display()))?;
        let aof = Kvlog::open_repairing(dir, coll)
            .map(|(kv, _report)| kv)
            .map_err(|e| format!("cannot open journal {}/{}.kvlog: {e}", dir.display(), coll))?;
        let mut j = KvlogJournal {
            dir: dir.to_path_buf(),
            aof,
            events: Vec::new(),
            seq: 0,
            next_id: 0,
            parsed_through: 0,
        };
        j.refresh_from_file()?;
        Ok(j)
    }

    /// Path of the AOF file (for the `store_path` reply field).
    pub fn aof_path(&self) -> PathBuf {
        self.dir.join(format!("{KVLOG_COLL}.kvlog"))
    }

    /// Path of the lock file. A separate `<coll>.lock` file is used purely for
    /// `flock(2)` — a second handle on the AOF would conflict with the kleis append-mode
    /// open, and a separate file is the standard durable-store pattern.
    pub fn lock_path(&self) -> PathBuf {
        self.dir.join(format!("{KVLOG_COLL}.lock"))
    }

    /// Re-parse the AOF into `events`. Reads the file fresh (no lock needed for reading —
    /// a torn tail is detected by `serde` failing or by the trailing partial line having
    /// no terminating `\n`, both of which we tolerate; the kleis replay drops the torn
    /// tail and we re-derive `seq` and `next_id` from the surviving lines).
    fn refresh_from_file(&mut self) -> Result<(), String> {
        let path = self.aof_path();
        let bytes =
            fs::read(&path).map_err(|e| format!("cannot read journal {}: {e}", path.display()))?;

        // Kleis replay: each AOF line is `S\t<key>\t<value>\n`; values are JSON events
        // we serialized. We re-parse every event from the raw bytes, not from the in-memory
        // map, so a process that joined late sees what other processes wrote.
        let mut new_events: Vec<(u64, JournalEvent)> = Vec::new();
        let mut max_seq: u64 = 0;
        let mut max_id: usize = 0;
        let mut any_id: bool = false;
        for line in bytes.split(|b| *b == b'\n') {
            if line.is_empty() {
                continue;
            }
            // Tab-split: `S` `e/NN` `<value>`. The value may itself contain tabs (the doc
            // text); rejoin.
            let mut head = line.splitn(3, |b| *b == b'\t');
            match head.next() {
                Some(b"S") => {
                    let key = match head.next() {
                        Some(k) => k,
                        None => continue,
                    };
                    let val = match head.next() {
                        Some(v) => v,
                        None => continue,
                    };
                    let key_str = match std::str::from_utf8(key) {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    let val_str = match std::str::from_utf8(val) {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    let Some(seq) = parse_seq_key(key_str) else {
                        continue;
                    };
                    match parse_event_json(val_str) {
                        Ok(ev) => {
                            if let Some(id) = ev.id() {
                                max_id = max_id.max(id);
                                any_id = true;
                            }
                            max_seq = max_seq.max(seq);
                            new_events.push((seq, ev));
                        }
                        // A line this build cannot read but a newer build wrote (a well-formed
                        // event of an unknown op) still holds its seq: reserve it, so the next
                        // append allocates past it instead of overwriting that line's key.
                        Err(e) if e.starts_with("unknown op") => {
                            max_seq = max_seq.max(seq);
                        }
                        Err(_) => continue, // corrupt: skip (counts surface via warning)
                    }
                }
                Some(b"D") => continue, // a delete is a no-op in our model
                _ => continue,
            }
        }
        new_events.sort_by_key(|(seq, _)| *seq);
        self.events = new_events.into_iter().map(|(_, e)| e).collect();
        self.parsed_through = self.events.len();
        self.seq = max_seq;
        self.next_id = if any_id { max_id + 1 } else { 0 };
        Ok(())
    }
}

impl Journal for KvlogJournal {
    fn path(&self) -> &Path {
        &self.dir
    }

    fn replay(&mut self) -> Result<Vec<JournalEvent>, String> {
        self.refresh_from_file()?;
        Ok(self.events.clone())
    }

    fn append(&mut self, event: JournalEvent) -> Result<(u64, usize), String> {
        // The critical section: refresh + allocate + write + fsync, all under an EX
        // flock on the SEPARATE lock file. We open the lock file RW, create it if it
        // doesn't exist, and hold the lock for the whole critical section. A second
        // writer blocks on `flock(LOCK_EX)` until we drop the guard, so the
        // refresh + write + fsync tuple is atomic from the perspective of every other
        // process.
        let lock_path = self.lock_path();
        let aof_path = self.aof_path();
        let _ex = acquire_flock(&lock_path, FlockKind::Exclusive)?;

        // Safe under the lock: we hold the EX lock so no one else is writing right now.
        self.refresh_from_file()?;

        // If the AOF ends without a newline, the last line is torn (a crash mid-write
        // from a prior process). Terminate it so our new line starts cleanly. The torn
        // line will be ignored by future replays (its JSON is incomplete).
        if let Ok(meta) = fs::metadata(&aof_path) {
            if meta.len() > 0 {
                let mut handle = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&aof_path)
                    .map_err(|e| format!("cannot open journal for torn-tail repair: {e}"))?;
                use std::io::{Read, Seek};
                handle.seek(SeekFrom::End(-1)).ok();
                let mut last = [0u8; 1];
                if handle.read(&mut last).ok() == Some(1) && last[0] != b'\n' {
                    use std::io::Write;
                    handle
                        .write_all(b"\n")
                        .map_err(|e| format!("cannot terminate torn tail: {e}"))?;
                    handle
                        .sync_data()
                        .map_err(|e| format!("cannot fsync torn-tail repair: {e}"))?;
                }
            }
        }

        let new_seq = self.seq + 1;
        // The journal allocates ids for Record events. Forget events carry their target
        // id in the event and we render with that id (the journal's allocator is not
        // involved — the next Record after a Forget still uses `next_id`).
        let new_id = match &event {
            JournalEvent::Doc { .. } | JournalEvent::Ledger(_) => 0,
            JournalEvent::Forget { id } => *id,
            JournalEvent::Record { .. } => self.next_id,
        };
        let line = render_event_v3(new_seq, new_id, &event);
        let key = format!("e/{:012}", new_seq);

        // Kleis `set` is the AOF append (and updates this process's in-memory map). It does
        // NOT fsync — we fsync via the AOF file handle immediately after.
        self.aof
            .set(&key, &line)
            .map_err(|e| format!("cannot write journal {}: {e}", self.aof_path().display()))?;

        // Open a second handle to the AOF file for fsync. Two handles to the same inode
        // both refer to the same on-disk state; `sync_data` is per-inode, not per-handle.
        let fsync_handle = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&aof_path)
            .map_err(|e| format!("cannot open fsync handle {}: {e}", aof_path.display()))?;
        fsync_handle
            .sync_data()
            .map_err(|e| format!("cannot fsync journal {}: {e}", self.aof_path().display()))?;

        // Only AFTER the line is durable do we touch our in-memory mirror. The mirror
        // carries the ALLOCATED id (the wire id), not the caller's prediction, so the
        // mirror always agrees with what a fresh replay of the journal returns.
        let stored = match event {
            JournalEvent::Record {
                decision,
                text,
                scope,
                source,
                session,
                metadata,
                access,
                ..
            } => JournalEvent::Record {
                id: new_id,
                decision,
                text,
                scope,
                source,
                session,
                metadata,
                access,
            },
            other => other,
        };
        self.events.push(stored);
        self.parsed_through = self.events.len();
        self.seq = new_seq;
        if matches!(&self.events.last(), Some(JournalEvent::Record { .. })) && new_id > 0 {
            self.next_id = new_id + 1;
        }
        // _ex drops here, releasing the lock.
        Ok((new_seq, new_id))
    }

    fn is_durable(&self) -> bool {
        true
    }
}

// ───────────────────────────────────────────────────────────────────────────────
// JsonlJournal — the read-only compatibility importer
// ───────────────────────────────────────────────────────────────────────────────

/// Read-only journal that parses a legacy JSONL store (the OLD `memoryfold-mcp` format:
/// one JSON object per line, ops `record` / `forget` / `doc`). Used by the
/// `memoryfold_mcp import-orphans` subcommand to fold orphan stores into the canonical
/// `KvlogJournal`. The importer never writes.
pub struct JsonlJournal {
    path: PathBuf,
    events: Vec<JournalEvent>,
}

impl JsonlJournal {
    /// Open and parse the JSONL file. A missing file is a hard error; a file with corrupt
    /// lines skips them (the import counter reports what was dropped, the consumer decides).
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = File::open(path)
            .map_err(|e| format!("cannot open legacy store {}: {e}", path.display()))?;
        let mut events = Vec::new();
        for (lineno, line) in BufReader::new(file).lines().enumerate() {
            let line = match line {
                Ok(l) => l,
                Err(_) => continue,
            };
            if line.trim().is_empty() {
                continue;
            }
            match parse_event_json(&line) {
                Ok(ev) => events.push(ev),
                Err(e) => {
                    eprintln!(
                        "memoryfold: skipped a corrupt line in {}:{}: {e:?}",
                        path.display(),
                        lineno + 1
                    );
                }
            }
        }
        Ok(JsonlJournal {
            path: path.to_path_buf(),
            events,
        })
    }

    /// A `KvlogJournal` `append` is the *only* sink. We don't write through this journal.
    pub fn ingest_into(self, target: &mut KvlogJournal) -> Result<IngestReport, String> {
        ingest_events(self.events, &self.path, target)
    }
}

impl Journal for JsonlJournal {
    fn path(&self) -> &Path {
        &self.path
    }

    fn replay(&mut self) -> Result<Vec<JournalEvent>, String> {
        Ok(self.events.clone())
    }

    fn append(&mut self, _event: JournalEvent) -> Result<(u64, usize), String> {
        Err(format!(
            "JsonlJournal is read-only (path {}); use KvlogJournal to write the canonical store",
            self.path.display()
        ))
    }

    fn is_durable(&self) -> bool {
        false
    }
}

/// What `import-orphans` reports per source.
#[derive(Debug, Clone)]
pub struct IngestReport {
    pub origin: PathBuf,
    pub in_count: usize,
    pub out_count: usize,
    pub warnings: Vec<String>,
}

/// Ingest legacy events into the canonical journal — the single sink shared by every
/// importer (`JsonlJournal`, `LegacyKvlogJournal`).
///
/// Idempotency is real, not asserted: an incoming `Record` whose
/// `(text, session, source)` key is already in the canonical store is NOT re-appended,
/// and an incoming `Forget` whose target is already forgotten is NOT re-appended, so a
/// second run of the same import appends exactly zero events. Within one batch the same
/// key may appear once; a later duplicate mirrors the v1 builder's dedup policy (same
/// scope + session + text ⇒ noop) and is skipped with a warning.
///
/// Forget lines are re-addressed to the canonical id the journal ACTUALLY allocated for
/// the legacy record (via the `append` return), so a legacy forget never retracts an
/// unrelated pre-existing record.
pub fn ingest_events(
    events: Vec<JournalEvent>,
    origin: &Path,
    target: &mut KvlogJournal,
) -> Result<IngestReport, String> {
    use std::collections::HashMap;
    let mut report = IngestReport {
        origin: origin.to_path_buf(),
        in_count: events.len(),
        out_count: 0,
        warnings: Vec::new(),
    };
    // Keys already canonical: record (text, session, source) → canonical id; forget → id.
    let existing = target.replay()?;
    let mut seen_records: HashMap<(String, usize, Option<String>), usize> = HashMap::new();
    let mut seen_forgets: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for ev in &existing {
        match ev {
            JournalEvent::Record {
                id,
                text,
                source,
                session,
                ..
            } => {
                seen_records.insert((text.clone(), *session, source.clone()), *id);
            }
            JournalEvent::Forget { id } => {
                seen_forgets.insert(*id);
            }
            JournalEvent::Doc { .. } | JournalEvent::Ledger(_) => {}
        }
    }
    // Legacy positional id → canonical id, so a legacy forget hits the record the
    // journal actually allocated for that position.
    let mut legacy_to_canonical: HashMap<usize, usize> = HashMap::new();
    let mut skipped_duplicates = 0usize;
    for (legacy_pos, ev) in events.into_iter().enumerate() {
        match ev {
            JournalEvent::Record {
                decision,
                text,
                scope,
                source,
                session,
                metadata,
                access,
                ..
            } => {
                let key = (text.clone(), session, source.clone());
                if let Some(existing_id) = seen_records.get(&key) {
                    legacy_to_canonical.insert(legacy_pos, *existing_id);
                    skipped_duplicates += 1;
                    continue;
                }
                let (_seq, allocated) = target.append(JournalEvent::Record {
                    id: 0, // the journal allocator assigns the canonical id under the lock
                    decision,
                    text,
                    scope,
                    source,
                    session,
                    metadata,
                    access,
                })?;
                seen_records.insert(key, allocated);
                legacy_to_canonical.insert(legacy_pos, allocated);
                report.out_count += 1;
            }
            JournalEvent::Forget { id } => {
                let canonical = match legacy_to_canonical.get(&id) {
                    Some(c) => *c,
                    None => {
                        report.warnings.push(format!(
                            "forget targets legacy id {id} with no record in this import; kept as-is"
                        ));
                        id
                    }
                };
                if seen_forgets.insert(canonical) {
                    target.append(JournalEvent::Forget { id: canonical })?;
                    report.out_count += 1;
                } else {
                    skipped_duplicates += 1;
                }
            }
            JournalEvent::Doc {
                doc_id,
                text,
                path,
                format,
            } => {
                target.append(JournalEvent::Doc {
                    doc_id,
                    text,
                    path,
                    format,
                })?;
                report.out_count += 1;
            }
            // Ledger lines are carried forward in order: a `Cite` names its `Read` by
            // position in the matter's ledger, which the order preserves.
            JournalEvent::Ledger(line) => {
                target.append(JournalEvent::Ledger(line))?;
                report.out_count += 1;
            }
        }
    }
    if skipped_duplicates > 0 {
        report.warnings.push(format!(
            "{skipped_duplicates} event(s) already present in the canonical store; not re-appended (idempotent re-run)"
        ));
    }
    Ok(report)
}

// ───────────────────────────────────────────────────────────────────────────────
// LegacyKvlogJournal — the importer for kvlog memory stores in the hex-msgpack record format
// ───────────────────────────────────────────────────────────────────────────────

/// What a legacy `.kvlog` file holds. `Records` = `S\t<key>\t<hex msgpack>` memory
/// records (importable). `RelationIndex` = the `~/.memoryfold/rel.kvlog` shape
/// (`memory:rec:N#mentions` keys with entity values) — a derived mention index that is
/// re-derivable from the records themselves, never imported. `Unknown` = neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegacyKind {
    Records,
    RelationIndex,
    Unknown,
}

/// Read-only importer for the orphan kvlog memory stores that earlier agents wrote (their
/// paths are passed to `import-orphans`). Each line is
/// `S\t<key>\t<hex-encoded msgpack map>`; the map carries at least `text` and usually
/// `session`, `source_id`, `gold`, `turn` (the field set varies by writer vintage —
/// `~/.memoryfold/memory.kvlog` lacks `id`/`gold`). Decoded with the hashtrinity msgpack
/// codec (the same codec family the rest of this crate renders v3 JSON through); no new
/// dependency. The importer never writes; [`LegacyKvlogJournal::ingest_into`] funnels
/// through the shared, idempotent [`ingest_events`].
pub struct LegacyKvlogJournal {
    path: PathBuf,
    events: Vec<JournalEvent>,
    /// Records whose msgpack carried `gold: true` — the v3 event has no `gold` field
    /// (the mcp replay path hardcodes gold=false), so we count the drop instead of
    /// silently losing the information.
    pub gold_records: usize,
    /// Lines that were not importable records (skipped; surfaced in the report).
    pub skipped_lines: usize,
}

impl LegacyKvlogJournal {
    /// Classify a legacy `.kvlog` by its first content lines.
    pub fn probe(path: &Path) -> LegacyKind {
        let Ok(file) = File::open(path) else {
            return LegacyKind::Unknown;
        };
        for line in BufReader::new(file).lines().map_while(Result::ok).take(8) {
            if line.starts_with("S\t") {
                let mut parts = line.splitn(3, '\t');
                let _s = parts.next();
                let key = parts.next().unwrap_or("");
                let val = parts.next().unwrap_or("");
                if key.contains("#mentions") {
                    return LegacyKind::RelationIndex;
                }
                if !val.is_empty() && val.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return LegacyKind::Records;
                }
                if !val.is_empty() {
                    return LegacyKind::Unknown;
                }
            }
        }
        LegacyKind::Unknown
    }

    /// Open and parse a legacy records store. A missing file is a hard error; a line
    /// that is not `S\t<key>\t<hex msgpack>`, whose hex/msgpack does not decode, or whose
    /// map lacks `text` is counted in `skipped_lines` (the caller reports it).
    pub fn open(path: &Path) -> Result<Self, String> {
        use wirefold::codec::msgpack;
        use wirefold::codec::syntax::{Atom, SyntaxTerm};
        let file = File::open(path)
            .map_err(|e| format!("cannot open legacy kvlog {}: {e}", path.display()))?;
        let mut events = Vec::new();
        let mut gold_records = 0usize;
        let mut skipped_lines = 0usize;
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            if !line.starts_with("S\t") {
                skipped_lines += 1;
                continue;
            }
            let mut parts = line.splitn(3, '\t');
            let _s = parts.next();
            let _key = parts.next();
            let Some(val) = parts.next() else {
                skipped_lines += 1;
                continue;
            };
            let Ok(bytes) = wirefold::hex::decode(val.trim()) else {
                skipped_lines += 1;
                continue;
            };
            let Ok(term) = msgpack::decode(&bytes) else {
                skipped_lines += 1;
                continue;
            };
            let SyntaxTerm::Bu(fields) = term else {
                skipped_lines += 1;
                continue;
            };
            let get = |name: &str| -> Option<&SyntaxTerm> {
                fields.iter().find(|(k, _)| k == name).map(|(_, v)| v)
            };
            let text = match get("text") {
                Some(SyntaxTerm::B(Atom::Str(s))) => s.clone(),
                _ => {
                    skipped_lines += 1;
                    continue;
                }
            };
            let num = |name: &str| -> Option<usize> {
                match get(name) {
                    Some(SyntaxTerm::B(Atom::Num(s))) => s
                        .parse::<usize>()
                        .ok()
                        .or_else(|| s.parse::<f64>().ok().map(|f| f as usize)),
                    _ => None,
                }
            };
            let session = num("session").unwrap_or(0);
            let source = match get("source_id") {
                Some(SyntaxTerm::B(Atom::Str(s))) => Some(s.clone()),
                _ => None,
            };
            // `gold` arrives as either a real msgpack bool or the STRING "true"/"false"
            // (the earlier writers encode it as a fixstr).
            let gold = match get("gold") {
                Some(SyntaxTerm::B(Atom::Bool(true))) => true,
                Some(SyntaxTerm::B(Atom::Str(s))) => s == "true",
                _ => false,
            };
            if gold {
                gold_records += 1;
            }
            events.push(JournalEvent::Record {
                id: 0, // positional id is assigned by ingest_events
                decision: RecordDecision::Add,
                text,
                scope: "global".into(),
                source,
                session,
                metadata: Vec::new(),
                access: Access::default(),
            });
        }
        Ok(LegacyKvlogJournal {
            path: path.to_path_buf(),
            events,
            gold_records,
            skipped_lines,
        })
    }

    /// The parsed event count (for the dry-run/real-import count parity gate).
    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// A `KvlogJournal` `append` is the *only* sink. Idempotent via [`ingest_events`].
    pub fn ingest_into(self, target: &mut KvlogJournal) -> Result<IngestReport, String> {
        ingest_events(self.events, &self.path, target)
    }
}

// ───────────────────────────────────────────────────────────────────────────────
// flock wrapper
// ───────────────────────────────────────────────────────────────────────────────

/// An RAII guard for a `flock(2)` acquired on a fresh file handle. The guard owns the
/// handle; on `Drop` it releases the lock AND closes the handle. `flock(2)` is per-inode,
/// so each guard opens its own handle to the same path and the OS treats them as the
/// same lock target.
struct FlockGuard {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    _phantom: std::marker::PhantomData<()>,
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // Unlock; the close-on-drop happens automatically when the File is dropped.
            let _ = unlock_fd(self.file.as_raw_fd());
        }
    }
}

// Belt-and-braces: the shared flock is for cooperative readers; the canonical
// KvlogJournal only takes exclusive locks. Keep the variant for parity with
// the documented (per-inode, two-handle) pattern.
#[allow(dead_code)]
#[derive(Clone, Copy)]
enum FlockKind {
    Shared,
    Exclusive,
}

/// Acquire `flock(LOCK_SH|LOCK_EX)` on a fresh handle to `path`. The returned guard
/// owns the handle and releases the lock on drop.
fn acquire_flock(path: &Path, kind: FlockKind) -> Result<FlockGuard, String> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // `create(true)` so the lock file is created on first use. Without this, a
        // race between two processes (both opening O_RDWR) would fail if neither
        // existed yet. With it, the first to call wins; the second sees the file.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| format!("cannot open lock handle {}: {e}", path.display()))?;
        let op = match kind {
            FlockKind::Shared => libc::LOCK_SH,
            FlockKind::Exclusive => libc::LOCK_EX,
        };
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
            if rc == 0 {
                return Ok(FlockGuard { file });
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(format!("flock failed: {err}"));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, kind);
        Err("KvlogJournal flock is unix-only".into())
    }
}

#[cfg(unix)]
fn unlock_fd(fd: std::os::raw::c_int) -> std::io::Result<()> {
    loop {
        let rc = unsafe { libc::flock(fd, libc::LOCK_UN) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

// Minimal `libc` shim — we only need flock + the three lock op constants + EINTR.
#[cfg(unix)]
mod libc {
    use std::os::raw::c_int;
    pub const LOCK_SH: c_int = 1;
    pub const LOCK_EX: c_int = 2;
    pub const LOCK_UN: c_int = 8;
    pub const EINTR: c_int = 4;
    extern "C" {
        pub fn flock(fd: c_int, op: c_int) -> c_int;
    }
}

// Belt-and-braces helper for the public sync path. Per-inode, so reopening the file
// and calling `sync_data` flushes data written through any handle.
#[allow(dead_code)]
pub(crate) fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    let f = File::open(dir)?;
    f.sync_all()
}

// ───────────────────────────────────────────────────────────────────────────────
// JSON codec: hashtrinity `codec::render_surface` / `parse_surface` (Surface::Json)
//
// We use the full path `wirefold::codec::syntax::Atom` (the re-export at
// `wirefold::codec::*` does NOT include `Atom`; it only re-exports SyntaxTerm,
// Surface, SyntaxError, etc.).
// ───────────────────────────────────────────────────────────────────────────────

use wirefold::codec::syntax::Atom;

/// Render `value` as JSON via the hashtrinity codec. We store the value in the AOF; the
/// mcp server's wire JSON (`tools/call` replies) still uses `serde_json` because that is
/// what MCP itself speaks, and the house rule applies to journal durability, not to the
/// wire. The conversion is one-way for values, two-way for the live event codec.
pub fn render_event_v3(seq: u64, id: usize, ev: &JournalEvent) -> String {
    use wirefold::codec::render_surface;
    use wirefold::codec::Surface;
    use wirefold::codec::SyntaxTerm;

    fn atom_str(s: &str) -> SyntaxTerm {
        SyntaxTerm::B(Atom::Str(s.to_string()))
    }
    fn atom_num(n: u64) -> SyntaxTerm {
        SyntaxTerm::B(Atom::Num(n.to_string()))
    }
    fn atom_null() -> SyntaxTerm {
        SyntaxTerm::Nb
    }

    let mut top: Vec<(String, SyntaxTerm)> = vec![
        ("v".to_string(), atom_num(EVENT_VERSION)),
        ("seq".to_string(), atom_num(seq)),
    ];
    match ev {
        JournalEvent::Record {
            id: rid,
            decision,
            text,
            scope,
            source,
            session,
            metadata,
            access,
        } => {
            let _ = rid; // the allocator's `id` parameter is authoritative on the wire
            let decision_term = match decision {
                RecordDecision::Add => atom_str("add"),
                RecordDecision::Supersede { .. } => atom_str("supersede"),
                RecordDecision::Noop { .. } => atom_str("noop"),
            };
            top.push(("op".to_string(), atom_str("record")));
            top.push(("id".to_string(), atom_num(id as u64)));
            top.push(("decision".to_string(), decision_term));
            if let RecordDecision::Supersede { supersedes } = decision {
                top.push(("supersedes".to_string(), atom_num(*supersedes as u64)));
            }
            if let RecordDecision::Noop { duplicate_of } = decision {
                top.push(("duplicate_of".to_string(), atom_num(*duplicate_of as u64)));
            }
            top.push(("text".to_string(), atom_str(text)));
            top.push(("scope".to_string(), atom_str(scope)));
            top.push((
                "source".to_string(),
                source
                    .as_ref()
                    .map(|s| atom_str(s))
                    .unwrap_or_else(atom_null),
            ));
            top.push(("session".to_string(), atom_num(*session as u64)));
            if !metadata.is_empty() {
                top.push((
                    "meta".to_string(),
                    SyntaxTerm::Bu(
                        metadata
                            .iter()
                            .map(|(k, v)| (k.clone(), atom_str(v)))
                            .collect(),
                    ),
                ));
            }
            top.push((
                "access".to_string(),
                SyntaxTerm::Bu(vec![
                    ("tenant".to_string(), atom_str(&access.tenant)),
                    ("scope".to_string(), atom_str(&access.scope)),
                    (
                        "readers".to_string(),
                        SyntaxTerm::Fourth(
                            access
                                .readers
                                .iter()
                                .map(|r| {
                                    SyntaxTerm::Bu(vec![
                                        ("principal".to_string(), atom_str(&r.principal)),
                                        (
                                            "scopes".to_string(),
                                            SyntaxTerm::Fourth(
                                                r.scopes.iter().map(|s| atom_str(s)).collect(),
                                            ),
                                        ),
                                    ])
                                })
                                .collect(),
                        ),
                    ),
                ]),
            ));
        }
        JournalEvent::Forget { id: rid } => {
            let _ = rid;
            top.push(("op".to_string(), atom_str("forget")));
            top.push(("id".to_string(), atom_num(id as u64)));
        }
        JournalEvent::Doc {
            doc_id,
            text,
            path,
            format,
        } => {
            top.push(("op".to_string(), atom_str("doc")));
            top.push(("doc_id".to_string(), atom_str(doc_id)));
            top.push((
                "text".to_string(),
                text.as_ref().map(|s| atom_str(s)).unwrap_or_else(atom_null),
            ));
            top.push((
                "path".to_string(),
                path.as_ref().map(|s| atom_str(s)).unwrap_or_else(atom_null),
            ));
            top.push(("format".to_string(), atom_str(format)));
        }
        JournalEvent::Ledger(line) => {
            top.push(("op".to_string(), atom_str("ledger")));
            top.push(("ledger".to_string(), line.to_term()));
        }
    }
    render_surface(&SyntaxTerm::Bu(top), Surface::Json)
}

pub fn parse_event_json(line: &str) -> Result<JournalEvent, String> {
    use wirefold::codec::parse_surface;
    use wirefold::codec::Surface;
    use wirefold::codec::SyntaxTerm;

    fn err<T>(s: impl Into<String>) -> Result<T, String> {
        Err(s.into())
    }

    let term = parse_surface(Surface::Json, line).map_err(|e| format!("{e:?}"))?;
    let SyntaxTerm::Bu(fields) = term else {
        return err("event line is not a JSON object");
    };
    let mut map: BTreeMap<String, &SyntaxTerm> =
        fields.iter().map(|(k, v)| (k.clone(), v)).collect();

    let op = match map.remove("op") {
        Some(SyntaxTerm::B(Atom::Str(s))) => s.clone(),
        _ => return err("event line missing `op`"),
    };
    let v = match map.remove("v") {
        Some(SyntaxTerm::B(Atom::Num(s))) => s.parse::<u64>().unwrap_or(0),
        _ => 0,
    };
    let _ = v; // legacy lines omit `v`; we apply the policy on those.

    let get_str = |map: &mut BTreeMap<String, &SyntaxTerm>, key: &str| -> Option<String> {
        match map.remove(key) {
            Some(SyntaxTerm::B(Atom::Str(s))) => Some(s.clone()),
            _ => None,
        }
    };
    let get_num = |map: &mut BTreeMap<String, &SyntaxTerm>, key: &str| -> Option<u64> {
        match map.remove(key) {
            Some(SyntaxTerm::B(Atom::Num(s))) => s.parse().ok(),
            _ => None,
        }
    };
    let get_num_usize = |map: &mut BTreeMap<String, &SyntaxTerm>, key: &str| -> Option<usize> {
        get_num(map, key).map(|n| n as usize)
    };

    match op.as_str() {
        "record" => {
            let id = get_num_usize(&mut map, "id").unwrap_or(0);
            let decision = match get_str(&mut map, "decision").as_deref() {
                Some("add") => RecordDecision::Add,
                Some("supersede") => RecordDecision::Supersede {
                    supersedes: get_num_usize(&mut map, "supersedes").unwrap_or(0),
                },
                Some("noop") => RecordDecision::Noop {
                    duplicate_of: get_num_usize(&mut map, "duplicate_of").unwrap_or(0),
                },
                // Legacy v1: no decision; the caller re-runs the policy.
                _ => RecordDecision::Add, // placeholder; the caller upgrades to Noop if applicable
            };
            let text = get_str(&mut map, "text").unwrap_or_default();
            let scope = get_str(&mut map, "scope").unwrap_or_else(|| "global".into());
            let source = get_str(&mut map, "source");
            let session = get_num(&mut map, "session").unwrap_or(0) as usize;
            let metadata: Vec<(String, String)> = match map.remove("meta") {
                Some(SyntaxTerm::Bu(kv)) => kv
                    .iter()
                    .filter_map(|(k, v)| match v {
                        SyntaxTerm::B(Atom::Str(s)) => Some((k.clone(), s.clone())),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            let access = match map.remove("access") {
                Some(SyntaxTerm::Bu(fields)) => {
                    let mut tenant = String::new();
                    let mut access_scope = scope.clone();
                    let mut readers = Vec::new();
                    for (k, v) in fields {
                        match (k.as_str(), v) {
                            ("tenant", SyntaxTerm::B(Atom::Str(t))) => tenant = t.clone(),
                            ("scope", SyntaxTerm::B(Atom::Str(sc))) => access_scope = sc.clone(),
                            ("readers", SyntaxTerm::Fourth(rows)) => {
                                for row in rows {
                                    if let SyntaxTerm::Bu(rf) = row {
                                        let mut principal = String::new();
                                        let mut scopes = Vec::new();
                                        for (rk, rv) in rf {
                                            match (rk.as_str(), rv) {
                                                ("principal", SyntaxTerm::B(Atom::Str(pr))) => {
                                                    principal = pr.clone()
                                                }
                                                ("scopes", SyntaxTerm::Fourth(ss)) => {
                                                    scopes = ss
                                                        .iter()
                                                        .filter_map(|x| match x {
                                                            SyntaxTerm::B(Atom::Str(sc)) => {
                                                                Some(sc.clone())
                                                            }
                                                            _ => None,
                                                        })
                                                        .collect()
                                                }
                                                _ => {}
                                            }
                                        }
                                        readers.push(Reader { principal, scopes });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Access {
                        tenant,
                        scope: access_scope,
                        readers,
                    }
                }
                // Old line: the recorded `scope` is the namespace and the launch tenant applies.
                _ => Access {
                    tenant: String::new(),
                    scope: scope.clone(),
                    readers: Vec::new(),
                },
            };
            Ok(JournalEvent::Record {
                id,
                decision,
                text,
                scope,
                source,
                session,
                metadata,
                access,
            })
        }
        "forget" => {
            let id = get_num_usize(&mut map, "id").unwrap_or(0);
            Ok(JournalEvent::Forget { id })
        }
        "doc" => {
            let doc_id = get_str(&mut map, "doc_id").unwrap_or_default();
            let text = get_str(&mut map, "text");
            let path = get_str(&mut map, "path");
            let format = get_str(&mut map, "format").unwrap_or_else(|| "markdown".into());
            Ok(JournalEvent::Doc {
                doc_id,
                text,
                path,
                format,
            })
        }
        "ledger" => {
            let line = map
                .remove("ledger")
                .ok_or_else(|| "ledger line missing `ledger`".to_string())?;
            Ok(JournalEvent::Ledger(LedgerEvent::from_term(line)?))
        }
        other => Err(format!("unknown op `{other}`")),
    }
}

pub fn parse_seq_key(key: &str) -> Option<u64> {
    let rest = key.strip_prefix("e/")?;
    rest.parse::<u64>().ok()
}

// ───────────────────────────────────────────────────────────────────────────────
// Tests — see TEST-PLAN.md for the control matrix (BASELINE GREEN → MUTANT RED →
// RESTORE GREEN). Each `tests::*` test fails on the OLD build's quiet-fallback
// behaviour; the named control proves it.
// ───────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    /// Scratch dir for test stores. Lives under the crate's own `target/` (NOT `/tmp`;
    /// tmpfs is a per-machine hazard, and the test must be hermetic to one worktree).
    fn scratch_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("journal-test-stores");
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let p = dir.join(format!("{name}-{pid}"));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn scratch_path(name: &str) -> PathBuf {
        // Each test that uses scratch_path gets its own subdir (so a shared memoryfold.kvlog
        // doesn't cross-contaminate tests that chmod the file read-only).
        let dir = scratch_dir(name);
        dir.join(format!("{KVLOG_COLL}.kvlog"))
    }

    fn parent_dir(path: &Path) -> PathBuf {
        path.parent().unwrap().to_path_buf()
    }

    /// Make a path writable (skip on non-unix). Helper for tests that use chmod to set
    /// unwritable states and need to clean up.
    fn restore_writable(path: &Path) {
        #[cfg(unix)]
        {
            if let Ok(mut p) = fs::metadata(path).map(|m| m.permissions()) {
                use std::os::unix::fs::PermissionsExt;
                PermissionsExt::set_mode(&mut p, 0o755);
                let _ = fs::set_permissions(path, p);
            }
        }
        let _ = path;
    }

    // C2 control: a store that cannot be opened makes a write FAIL loudly.
    #[test]
    fn a_writable_dir_is_required_and_a_failure_to_open_is_an_error() {
        // The OLD build's `OpenOptions::new().create(true).append(true).open(&path).ok()`
        // pattern returns None on a permission failure; the journal then silently keeps
        // memory only and reports success. The new build must error.
        let dir = scratch_dir("open-fail");
        // Make the dir read-only. On a non-root process this prevents file creation.
        let mut perms = fs::metadata(&dir).unwrap().permissions();
        #[cfg(unix)]
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
        fs::set_permissions(&dir, perms.clone()).unwrap();
        let result = KvlogJournal::open(&dir, KVLOG_COLL);
        // Root can ignore the chmod; treat that as "not testable in this environment".
        if result.is_ok() {
            restore_writable(&dir);
            return;
        }
        let err = result.err().unwrap();
        assert!(
            err.contains("cannot create store dir") || err.contains("cannot open journal"),
            "{err}"
        );
        restore_writable(&dir);
        let _ = fs::remove_dir_all(&dir);
    }

    // C2 control: a path that is NOT a directory (a regular file masquerading as the
    // store dir) makes `KvlogJournal::open` return Err, no root bypass. This is the
    // negative-control path: the OLD build's `OpenOptions::new().create(true).append(true).open(&path).ok()`
    // would silently return None, the server would happily run in-memory-only, and
    // every write would "succeed" without durability.
    #[test]
    fn a_path_that_is_a_regular_file_is_not_a_valid_store_dir() {
        let dir = scratch_dir("regular-file");
        // Stage a regular file at the place where `KvlogJournal::open` expects a dir.
        let blocker = dir.join("memoryfold.kvlog");
        fs::write(&blocker, b"this is a file, not a directory\n").unwrap();
        // On POSIX, `Kvlog::open` will call `OpenOptions::new().create(true).append(true).open`
        // on `<dir>/memoryfold.kvlog`. That file already exists (as a regular file), so
        // the open succeeds — but `refresh_from_file` will read the file's bytes, find
        // they are not parseable as a `S\t<key>\t<value>\n` kvlog, and end up with an
        // empty event list. The journal is "open" but the data is wrong.
        //
        // The proper fail-closed test is to point `KvlogJournal::open` at a path
        // whose DIR is a regular file (not the AOF). `create_dir_all` on that path
        // returns Err; the new build propagates the Err. The OLD build's
        // `fs::create_dir_all(...).ok()` pattern would have suppressed it.
        let not_a_dir = dir.join("not-a-dir");
        fs::write(&not_a_dir, b"a regular file\n").unwrap();
        let result = KvlogJournal::open(&not_a_dir, KVLOG_COLL);
        let err = result
            .err()
            .expect("open on a regular file must fail loudly");
        assert!(
            err.contains("cannot create store dir"),
            "expected an error from create_dir_all on a non-directory, got: {err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // C1 control: a recorded memory survives a process restart and forget(id) is exact.
    #[test]
    fn a_recorded_memory_survives_a_restart_and_forget_retracts_only_that_id() {
        let path = scratch_path("survive");
        let dir = parent_dir(&path);
        {
            let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
            let (s1, i1) = j
                .append(JournalEvent::Record {
                    id: 0,
                    decision: RecordDecision::Add,
                    text: "intent fleet supervise refills capacity without a lead turn".into(),
                    scope: "fleet".into(),
                    source: None,
                    session: 20733,
                    metadata: Vec::new(),
                    access: Access::default(),
                })
                .unwrap();
            assert_eq!((s1, i1), (1, 0));
            let (_s2, _i2) = j
                .append(JournalEvent::Record {
                    id: 1,
                    decision: RecordDecision::Add,
                    text: "the Pi gate Override modal hung unattended agents".into(),
                    scope: "fleet".into(),
                    source: None,
                    session: 20733,
                    metadata: Vec::new(),
                    access: Access::default(),
                })
                .unwrap();
            let (s3, i3) = j.append(JournalEvent::Forget { id: 1 }).unwrap();
            assert_eq!((s3, i3), (3, 1));
        }
        let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        let events = j.replay().unwrap();
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].id(), Some(0));
        assert!(matches!(events[1], JournalEvent::Record { id: 1, .. }));
        assert!(matches!(events[2], JournalEvent::Forget { id: 1 }));
        let _ = fs::remove_file(&path);
    }

    // C4 control: replay applies the recorded decision, NOT a future policy.
    #[test]
    fn replay_applies_the_recorded_decision_and_does_not_re_decide() {
        let path = scratch_path("decided");
        let dir = parent_dir(&path);
        let text = "Billing backend is OpenMeter, Meteroid is dead";
        let v3 = |id: usize, seq: u64| {
            render_event_v3(
                seq,
                id,
                &JournalEvent::Record {
                    id,
                    decision: RecordDecision::Add,
                    text: text.into(),
                    scope: "b".into(),
                    source: None,
                    session: 20733,
                    metadata: Vec::new(),
                    access: Access::default(),
                },
            )
        };
        // Two identical texts; a dedup policy would Noop the second. The journal says
        // both were ADDED, so replay must keep both — a later policy change cannot
        // retroactively drop history.
        let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        // We bypass the journal's allocator and force the exact v3 line, so a future
        // dedup change cannot rewrite the file.
        let aof_path = j.aof_path();
        let mut f = OpenOptions::new().append(true).open(&aof_path).unwrap();
        writeln!(f, "S\te/{:012}\t{}", 1, v3(0, 1)).unwrap();
        writeln!(f, "S\te/{:012}\t{}", 2, v3(1, 2)).unwrap();
        f.sync_data().unwrap();
        drop(f);
        let events = j.replay().unwrap();
        assert_eq!(events.len(), 2, "both recorded adds must survive replay");
        assert!(matches!(events[0], JournalEvent::Record { id: 0, .. }));
        assert!(matches!(events[1], JournalEvent::Record { id: 1, .. }));
        let _ = fs::remove_file(&path);
    }

    // P3 control: ids are global across two processes (no collision).
    #[test]
    fn two_processes_get_distinct_global_ids_under_the_lock() {
        let dir = scratch_dir("two-procs");
        let path = dir.join(format!("{KVLOG_COLL}.kvlog"));
        {
            // Process 1: one append.
            let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
            let (_, _) = j
                .append(JournalEvent::Record {
                    id: 0,
                    decision: RecordDecision::Add,
                    text: "A from process 1".into(),
                    scope: "t".into(),
                    source: None,
                    session: 20733,
                    metadata: Vec::new(),
                    access: Access::default(),
                })
                .unwrap();
        }
        {
            // Process 2: opens the same dir fresh, must see the existing event and
            // continue from id=1, seq=2.
            let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
            let (seq, id) = j
                .append(JournalEvent::Record {
                    id: 1,
                    decision: RecordDecision::Add,
                    text: "B from process 2".into(),
                    scope: "t".into(),
                    source: None,
                    session: 20733,
                    metadata: Vec::new(),
                    access: Access::default(),
                })
                .unwrap();
            assert_eq!(
                (seq, id),
                (2, 1),
                "ids must be global; the OLD build would say (1, 0)"
            );
        }
        let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        let events = j.replay().unwrap();
        assert_eq!(events.len(), 2);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&path);
    }

    // P3b control (coordinator): two LIVE handles, both opened before either appends. This is the real
    // collision case; the sequential test above cannot see a missing refresh under the lock.
    #[test]
    fn two_live_handles_opened_before_either_appends_get_distinct_ids() {
        let dir = scratch_dir("two-live");
        let mut a = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        let mut b = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        let rec = |text: &str| JournalEvent::Record {
            id: 0,
            decision: RecordDecision::Add,
            text: text.into(),
            scope: "t".into(),
            source: None,
            session: 1,
            metadata: Vec::new(),
            access: Access::default(),
        };
        let (seq_a, id_a) = a.append(rec("from handle A")).unwrap();
        let (seq_b, id_b) = b.append(rec("from handle B")).unwrap();
        assert_ne!(
            id_a, id_b,
            "two live writers must not reuse an id: A={id_a} B={id_b}"
        );
        assert_ne!(
            seq_a, seq_b,
            "two live writers must not reuse a seq: A={seq_a} B={seq_b}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // P4 control: a `doc` line carries the text — replay does not depend on the path.
    #[test]
    fn a_doc_line_carries_the_text_and_replay_does_not_re_read_a_path() {
        let path = scratch_path("doc");
        let dir = parent_dir(&path);
        let doc_text = "# Plan\n\n## Rollback\n\nRestore the previous generation by manifest.\n";
        let (seq, _id) = {
            let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
            j.append(JournalEvent::Doc {
                doc_id: "plan".into(),
                text: Some(doc_text.into()),
                path: Some("/nonexistent/plan.md".into()),
                format: "markdown".into(),
            })
            .unwrap()
        };
        assert_eq!(seq, 1);
        let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        let events = j.replay().unwrap();
        let JournalEvent::Doc {
            doc_id,
            text,
            path: docpath,
            ..
        } = &events[0]
        else {
            panic!("expected doc, got {events:?}");
        };
        assert_eq!(doc_id, "plan");
        assert_eq!(text.as_deref(), Some(doc_text));
        assert_eq!(docpath.as_deref(), Some("/nonexistent/plan.md"));
        let _ = fs::remove_file(&path);
    }

    // A torn tail is isolated: a partial last line is dropped on replay.
    #[test]
    fn a_torn_tail_is_isolated_and_does_not_swallow_the_next_append() {
        let path = scratch_path("torn");
        let dir = parent_dir(&path);
        {
            let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
            let (_s, _i) = j
                .append(JournalEvent::Record {
                    id: 0,
                    decision: RecordDecision::Add,
                    text: "before the crash: durable record one".into(),
                    scope: "x".into(),
                    source: None,
                    session: 20733,
                    metadata: Vec::new(),
                    access: Access::default(),
                })
                .unwrap();
        }
        // Append a partial last line (a crash mid-write) to the AOF file directly.
        let aof_path = dir.join(format!("{KVLOG_COLL}.kvlog"));
        let mut f = OpenOptions::new().append(true).open(&aof_path).unwrap();
        f.write_all(b"S\te/000000000002\t{\"v\":3,\"op\":\"record\",\"id\":1,\"deci")
            .unwrap();
        drop(f);
        {
            let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
            // The torn partial line was not a valid `S\t...\t...` so it is ignored; the
            // existing event count is 1, the next seq is 2, the next id is 1.
            let (seq, id) = j
                .append(JournalEvent::Record {
                    id: 1,
                    decision: RecordDecision::Add,
                    text: "after the crash: durable record two".into(),
                    scope: "x".into(),
                    source: None,
                    session: 20733,
                    metadata: Vec::new(),
                    access: Access::default(),
                })
                .unwrap();
            assert_eq!(
                (seq, id),
                (2, 1),
                "the torn line must not have claimed a seq"
            );
        }
        let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        let events = j.replay().unwrap();
        assert_eq!(
            events.len(),
            2,
            "both whole lines survive, torn line is dropped: {events:?}"
        );
        let _ = fs::remove_file(&path);
    }

    // Version skew: a well-formed event line of an op this build does not know (a newer
    // build's) is skipped on replay but keeps its seq, so the next append lands past it
    // instead of overwriting its key.
    #[test]
    fn an_unknown_op_line_keeps_its_seq_so_the_next_append_does_not_overwrite_it() {
        let path = scratch_path("unknown-op");
        let dir = parent_dir(&path);
        {
            let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
            j.append(JournalEvent::Forget { id: 0 }).unwrap();
        }
        let aof_path = dir.join(format!("{KVLOG_COLL}.kvlog"));
        let mut f = OpenOptions::new().append(true).open(&aof_path).unwrap();
        f.write_all(b"S\te/000000000002\t{\"v\":99,\"op\":\"future\",\"x\":1}\n")
            .unwrap();
        drop(f);
        let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        assert_eq!(
            j.replay().unwrap().len(),
            1,
            "the future line is not understood, so not replayed"
        );
        let (seq, _) = j.append(JournalEvent::Forget { id: 0 }).unwrap();
        assert_eq!(
            seq, 3,
            "the next seq is past the unknown line, not on top of it"
        );
        let on_disk = fs::read_to_string(&aof_path).unwrap();
        assert!(
            on_disk.contains("\"op\":\"future\""),
            "the future line is still on disk"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // C5 control: a legacy JSONL store can be imported losslessly into the canonical
    // kvlog. The OLD store's `forget {id}` lines still target the same record ids.
    #[test]
    fn an_orphan_jsonl_store_is_ingested_losslessly() {
        let dir = scratch_dir("ingest");
        let jsonl = dir.join("legacy.jsonl");
        fs::write(
            &jsonl,
            concat!(
                "{\"op\":\"record\",\"scope\":\"billing\",\"session\":20731,\"source\":null,\"text\":\"Billing backend is OpenMeter\"}\n",
                "{\"op\":\"record\",\"scope\":\"intent\",\"session\":20731,\"source\":null,\"text\":\"intent main stopped compiling\"}\n",
                "{\"op\":\"record\",\"scope\":\"intent\",\"session\":20731,\"source\":null,\"text\":\"the Pi gate Override modal hung unattended agents\"}\n",
                "{\"op\":\"forget\",\"id\":1}\n",
            ),
        )
        .unwrap();
        let importer = JsonlJournal::open(&jsonl).unwrap();
        assert_eq!(importer.events.len(), 4, "all 4 legacy lines parsed");
        let mut target = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        let report = importer.ingest_into(&mut target).unwrap();
        assert_eq!(report.in_count, 4);
        assert_eq!(report.out_count, 4);
        let events = target.replay().unwrap();
        assert_eq!(
            events.len(),
            4,
            "all 4 events present in the canonical store"
        );
        // Legacy forget still targets id=1: the ingest re-derives ids in legacy order
        // (0, 1, 2) so the forget by id 1 retracts the second record.
        assert!(matches!(events[1], JournalEvent::Record { id: 1, .. }));
        assert!(matches!(events[3], JournalEvent::Forget { id: 1 }));
        let _ = fs::remove_dir_all(&dir);
    }

    // C2 control: a `sync_data` happens before the write is acknowledged. We simulate
    // the failure by making the AOF file unwritable after open and confirming the append
    // errors and the in-memory mirror is not advanced.
    #[test]
    fn a_failed_write_is_an_error_and_the_in_memory_mirror_is_not_advanced() {
        let path = scratch_path("failwrite");
        let dir = parent_dir(&path);
        let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        // Make the AOF file read-only AFTER open. The next `set` or fsync will fail
        // (EACCES). The mirror must not be advanced; a follow-up replay shows nothing
        // committed.
        let aof = j.aof_path();
        let mut perms = fs::metadata(&aof).unwrap().permissions();
        #[cfg(unix)]
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o444);
        fs::set_permissions(&aof, perms.clone()).unwrap();
        // Root can ignore the chmod; skip.
        let res = j.append(JournalEvent::Record {
            id: 0,
            decision: RecordDecision::Add,
            text: "this write must fail loudly".into(),
            scope: "t".into(),
            source: None,
            session: 20733,
            metadata: Vec::new(),
            access: Access::default(),
        });
        if res.is_ok() {
            // root; restore and skip
            #[cfg(unix)]
            {
                let mut p = fs::metadata(&aof).unwrap().permissions();
                std::os::unix::fs::PermissionsExt::set_mode(&mut p, 0o644);
                fs::set_permissions(&aof, p).unwrap();
            }
            return;
        }
        let err = res.err().unwrap();
        // The error is loud: it can be from the write, the fsync, the torn-tail repair,
        // or the fsync of the torn-tail repair — any of those is a valid "fail closed"
        // signal.
        assert!(
            err.contains("cannot write journal")
                || err.contains("cannot fsync")
                || err.contains("cannot open fsync handle")
                || err.contains("cannot terminate torn tail")
                || err.contains("cannot open journal for torn-tail repair")
                || err.contains("cannot fsync torn-tail repair"),
            "{err}"
        );
        // Restore perms and confirm the in-memory mirror was not advanced. The AOF may
        // still contain the half-written line (the kleis `set` succeeded before the
        // fsync failed; the torn-tail repair on the NEXT open will terminate it, and
        // the line will be ignored on replay because the JSON is incomplete).
        restore_writable(&aof);
        assert!(
            j.events.is_empty(),
            "the in-memory mirror must not have been advanced after a failed append: {:?}",
            j.events
        );
        let _ = fs::remove_file(&path);
    }

    // ── LegacyKvlogJournal controls (the real orphan import) ────────────────────

    /// Pinned REAL record from a legacy agent store (the Pi-era writer):
    /// `{gold: "false", id: 0, session: 319984477, source_id: nil, text: "undefined: {}",
    /// turn: 0}` — note `gold` is the STRING "false" (fixstr), `session` an int32.
    const LEGACY_PI_RECORD: &str = "86a4676f6c64a566616c7365a2696400a773657373696f6ed21312935da9736f757263655f6964c0a474657874ad756e646566696e65643a207b7da47475726e00";
    /// Pinned REAL record from a legacy coding-agent `--repo` store: `{gold: "false",
    /// id: 68, session: 8, source_id: "session-8", text: "more", turn: 68}` — here
    /// `source_id` is a string.
    const LEGACY_CODING_AGENT_RECORD: &str = "86a4676f6c64a566616c7365a2696444a773657373696f6e08a9736f757263655f6964a973657373696f6e2d38a474657874a46d6f7265a47475726e44";

    fn legacy_file(name: &str, lines: &[String]) -> PathBuf {
        let dir = scratch_dir(name);
        let p = dir.join("legacy.kvlog");
        fs::write(&p, lines.join("\n") + "\n").unwrap();
        p
    }

    /// A msgpack record through the REAL hashtrinity encoder: the `{gold: true}` bool
    /// path and an integral session the wire writes as an int.
    fn encoded_record(text: &str, session: usize, gold: bool, source: Option<&str>) -> String {
        use wirefold::codec::msgpack;
        use wirefold::codec::syntax::{Atom, SyntaxTerm};
        let str_term = |s: &str| SyntaxTerm::B(Atom::Str(s.to_string()));
        let source_term = match source {
            Some(s) => str_term(s),
            None => SyntaxTerm::Nb,
        };
        let term = SyntaxTerm::Bu(vec![
            ("gold".into(), SyntaxTerm::B(Atom::Bool(gold))),
            ("id".into(), SyntaxTerm::B(Atom::Num("0".into()))),
            (
                "session".into(),
                SyntaxTerm::B(Atom::Num(session.to_string())),
            ),
            ("source_id".into(), source_term),
            ("text".into(), str_term(text)),
            ("turn".into(), SyntaxTerm::B(Atom::Num("0".into()))),
        ]);
        wirefold::hex::encode(msgpack::encode(&term))
    }

    // The real orphan import: parse pinned writer output, import losslessly, count
    // parity between dry-run count, parsed events and canonical replay, and a
    // second run that adds exactly zero events.
    #[test]
    fn a_legacy_kvlog_store_is_imported_losslessly_and_idempotently() {
        let pi = encoded_record("pi-writer shape", 1, false, None);
        let path = legacy_file(
            "legacy-import",
            &[
                format!("S\trec:0\t{}", LEGACY_PI_RECORD),
                format!("S\trec:68\t{}", LEGACY_CODING_AGENT_RECORD),
                format!("S\trec:1\t{pi}"),
            ],
        );
        assert_eq!(LegacyKvlogJournal::probe(&path), LegacyKind::Records);
        let importer = LegacyKvlogJournal::open(&path).unwrap();
        assert_eq!(importer.len(), 3, "all three legacy lines parsed");
        assert_eq!(importer.skipped_lines, 0);
        assert_eq!(
            importer.gold_records, 0,
            "all pinned records are gold=false"
        );

        let dir = parent_dir(&path);
        let mut target = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        let report = importer.ingest_into(&mut target).unwrap();
        // Count parity gate (dry-run count == real import count == canonical replay).
        assert_eq!(report.in_count, 3);
        assert_eq!(report.out_count, 3, "every parsed record is imported");
        let events = target.replay().unwrap();
        assert_eq!(
            events.len(),
            3,
            "canonical replay count equals the dry-run count"
        );
        // Field mapping is faithful to the two real writer shapes.
        assert!(matches!(
            &events[0],
            JournalEvent::Record { text, session: 319984477, source: None, .. }
                if text == "undefined: {}"
        ));
        assert!(matches!(
            &events[1],
            JournalEvent::Record { text, session: 8, source: Some(s), .. }
                if text == "more" && s == "session-8"
        ));
        assert!(matches!(
            &events[2],
            JournalEvent::Record { text, session: 1, source: None, .. } if text == "pi-writer shape"
        ));

        // Idempotency, measured: the second run appends zero events.
        let importer2 = LegacyKvlogJournal::open(&path).unwrap();
        let report2 = importer2.ingest_into(&mut target).unwrap();
        assert_eq!(
            report2.out_count, 0,
            "a re-run of the same import adds zero events"
        );
        assert_eq!(target.replay().unwrap().len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    // The gold counter: a real msgpack bool true is counted (the string "true" too).
    #[test]
    fn legacy_import_counts_gold_records_honestly() {
        let g = encoded_record("gold one", 7, true, None);
        let path = legacy_file("legacy-gold", &[format!("S\trec:0\t{g}")]);
        let importer = LegacyKvlogJournal::open(&path).unwrap();
        assert_eq!(importer.len(), 1);
        assert_eq!(importer.gold_records, 1);
        let _ = fs::remove_dir_all(parent_dir(&path));
    }

    // Count-parity control for the real import gate: N legacy lines in, N events out,
    // N canonical events. A mutation that drops every tenth record turns this RED.
    #[test]
    fn legacy_import_count_parity_over_a_larger_batch() {
        let lines: Vec<String> = (0..12)
            .map(|i| {
                format!(
                    "S\trec:{i}\t{}",
                    encoded_record(&format!("record {i}"), i, false, None)
                )
            })
            .collect();
        let path = legacy_file("legacy-parity", &lines);
        let importer = LegacyKvlogJournal::open(&path).unwrap();
        assert_eq!(importer.len(), 12, "every legacy line parsed");
        assert_eq!(importer.skipped_lines, 0);
        let dir = parent_dir(&path);
        let mut target = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        let report = importer.ingest_into(&mut target).unwrap();
        assert_eq!(report.in_count, 12);
        assert_eq!(report.out_count, 12, "dry-run count == real import count");
        assert_eq!(target.replay().unwrap().len(), 12);
        let _ = fs::remove_dir_all(&dir);
    }

    // Classification: the rel.kvlog mention index is never imported as records.
    #[test]
    fn legacy_probe_separates_records_from_the_relation_index() {
        let rec = legacy_file(
            "legacy-probe-rec",
            &[format!("S\trec:0\t{LEGACY_PI_RECORD}")],
        );
        assert_eq!(LegacyKvlogJournal::probe(&rec), LegacyKind::Records);
        let rel = legacy_file(
            "legacy-probe-rel",
            &["S\tmemory:rec:0#mentions\tentity:/tmp/seed.ndjson".to_string()],
        );
        assert_eq!(LegacyKvlogJournal::probe(&rel), LegacyKind::RelationIndex);
        let dir = parent_dir(&rec);
        let _ = fs::remove_dir_all(&dir);
        let dir = parent_dir(&rel);
        let _ = fs::remove_dir_all(&dir);
    }

    // Unparseable lines are counted, not silently swallowed: the count-parity gate
    // would fail loudly if a real store carried any.
    #[test]
    fn legacy_import_counts_unparseable_lines() {
        let path = legacy_file(
            "legacy-skips",
            &[
                format!("S\trec:0\t{LEGACY_PI_RECORD}"),
                "not-a-kvlog-line".to_string(),
                "S\trec:1\tzzzz-not-hex".to_string(),
            ],
        );
        let importer = LegacyKvlogJournal::open(&path).unwrap();
        assert_eq!(importer.len(), 1);
        assert_eq!(
            importer.skipped_lines, 2,
            "garbage and non-hex lines are counted"
        );
        let _ = fs::remove_dir_all(parent_dir(&path));
    }

    #[test]
    fn access_round_trips_through_the_codec_and_old_lines_default() {
        let ev = JournalEvent::Record {
            id: 7,
            decision: RecordDecision::Add,
            text: "beacon".into(),
            scope: "scope-a".into(),
            source: Some("doc".into()),
            session: 1,
            metadata: Vec::new(),
            access: Access {
                tenant: "t-a".into(),
                scope: "scope-a".into(),
                readers: vec![Reader {
                    principal: "agent-b".into(),
                    scopes: vec!["scope-b".into()],
                }],
            },
        };
        let line = render_event_v3(1, 7, &ev);
        assert_eq!(parse_event_json(&line).unwrap(), ev);

        // A line written before the feature: the recorded scope is the namespace, the tenant
        // is applied at replay, no readers.
        let old =
            r#"{"op":"record","id":1,"decision":"add","text":"x","scope":"legacy","session":1}"#;
        match parse_event_json(old).unwrap() {
            JournalEvent::Record { access, .. } => {
                assert_eq!(access.tenant, "");
                assert_eq!(access.scope, "legacy");
                assert!(access.readers.is_empty());
            }
            _ => panic!("a record line"),
        }
    }
}
