//! The event log face: an append-only, gap-free, idempotent log of events with a global revision, durable across a
//! restart. It is the single shared log under the Webfold agent platform (a daemon's transcripts, an agent session's
//! events, an SSE catch-up), so it is built to answer exactly three questions without ever guessing:
//!
//! 1. *What happened, in order?* Every event gets a **rev**: 1, 2, 3 ... per table, assigned by the one writer, never
//!    reused, never skipped.
//! 2. *What did I miss?* `read(since)` returns exactly the events with `rev > since`, in rev order, optionally for one
//!    stream. A client that remembers the last rev it saw reconnects and loses nothing.
//! 3. *Did this already happen?* An append carries a client **event id** (unique per stream); appending the same
//!    `(stream, id)` again returns the original rev and writes nothing, so a retry after a timeout is safe.
//!
//! ## On disk
//!
//! One `iotadb-log` file per table (`<dir>/<table>.log`), the same CRC-framed, fsync-before-reply machinery as the RESP
//! and posting faces; no second journal format. A record is a **batch**: `[MAGIC][VERSION][first_rev u64][ts_ms u64]
//! [count u32]` then `count` events of `(stream, id, data)`. A batch is written whole or not at all, and its events get
//! the consecutive revs `first_rev .. first_rev + count`.
//!
//! ## What recovery guarantees
//!
//! Opening replays the file and **checks every batch's `first_rev` equals the rev the previous batches ended on**. A
//! file whose revs jump, repeat or go backwards is an error, never a guess: the log refuses to open rather than hand
//! out a history with a hole. A torn final write (a crash mid-append) is dropped by `iotadb-log`, so the surviving
//! prefix is gap-free by construction. Damage in the *middle* is refused before `Log::open` can truncate everything
//! after it (`refuse_midfile_damage`).
//!
//! ## One writer
//!
//! The table's rev counter lives in the process that holds the file's exclusive lock (`<table>.lock`, `File::try_lock`).
//! Two servers on one directory cannot both open it; any number of *clients* (processes, threads) serialise through the
//! one server, so they can neither duplicate nor skip a rev.
//!
//! ## After a failed write
//!
//! If a journal append returns an error the bytes may or may not be on disk, so the in-memory rev counter can no longer
//! be trusted to match the file. The log is **poisoned**: every later call errors until the process reopens the file,
//! which replays whatever really is there. An unacknowledged event may therefore exist after a restart, which is why
//! appends are idempotent by event id: the client's retry returns the rev it already has.
//!
//! ## Cost, stated plainly
//!
//! The index (`rev -> file offset`, `(stream, id) -> rev`, `stream -> revs`) is RAM: about 16 bytes per event plus the
//! id strings. Replay on open is O(file). Reads decode the batch records they touch, not the whole log. There is no
//! retention or compaction yet: the file only grows.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};

use iotadb_log::{FileWriter, FsyncPolicy, Log, Offset, Writer};

use crate::resp_durable::{err, now_ms, push_bytes, refuse_midfile_damage, take, take_u32};

const MAGIC: u8 = 0xE7;
const VERSION: u8 = 1;
const HEADER: usize = 1 + 1 + 8 + 8 + 4;

/// Events in one append request (and one journal record).
pub const MAX_BATCH: usize = 1000;
/// A stream name or event id.
pub const MAX_NAME_BYTES: usize = 256;
/// One event's data.
pub const MAX_DATA_BYTES: usize = 4 * 1024 * 1024;
/// All the data in one append request.
pub const MAX_BATCH_BYTES: usize = 16 * 1024 * 1024;

/// An event to append. `id` is the client's id, unique within `stream`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewEvent {
    pub stream: String,
    pub id: String,
    pub data: Vec<u8>,
}

/// A stored event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub rev: u64,
    pub ts_ms: u64,
    pub stream: String,
    pub id: String,
    pub data: Vec<u8>,
}

/// What an append did with one input event: the rev it holds, and whether it was already there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Appended {
    pub rev: u64,
    pub duplicate: bool,
}

#[derive(Clone, Copy)]
struct Loc {
    record: Offset,
}

fn corrupt(msg: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("event log: {msg}"))
}

fn content_conflict() -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "event identity already holds different content",
    )
}

fn encode_batch(first_rev: u64, ts_ms: u64, events: &[&NewEvent]) -> Vec<u8> {
    let mut b = Vec::with_capacity(
        HEADER
            + events
                .iter()
                .map(|e| 12 + e.stream.len() + e.id.len() + e.data.len())
                .sum::<usize>(),
    );
    b.push(MAGIC);
    b.push(VERSION);
    b.extend_from_slice(&first_rev.to_le_bytes());
    b.extend_from_slice(&ts_ms.to_le_bytes());
    b.extend_from_slice(&(events.len() as u32).to_le_bytes());
    for e in events {
        push_bytes(&mut b, e.stream.as_bytes());
        push_bytes(&mut b, e.id.as_bytes());
        push_bytes(&mut b, &e.data);
    }
    b
}

#[derive(Debug)]
struct EventRef<'a> {
    rev: u64,
    ts_ms: u64,
    stream: &'a str,
    id: &'a str,
    data: &'a [u8],
}
impl EventRef<'_> {
    fn owned(&self) -> Event {
        Event {
            rev: self.rev,
            ts_ms: self.ts_ms,
            stream: self.stream.to_owned(),
            id: self.id.to_owned(),
            data: self.data.to_vec(),
        }
    }
}
fn take_field<'a>(b: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let n = take_u32(b)?;
    take(b, n)
}
fn decode_batch(payload: &[u8]) -> io::Result<Vec<EventRef<'_>>> {
    let mut b = payload;
    let head = take(&mut b, HEADER).map_err(|_| corrupt("a record is shorter than its header"))?;
    if head[0] != MAGIC {
        return Err(corrupt("a record does not start with the event-log magic"));
    }
    if head[1] != VERSION {
        return Err(corrupt(format!("unsupported record version {}", head[1])));
    }
    let first_rev = u64::from_le_bytes(head[2..10].try_into().map_err(|_| corrupt("first_rev"))?);
    let ts_ms = u64::from_le_bytes(head[10..18].try_into().map_err(|_| corrupt("ts"))?);
    let count = u32::from_le_bytes(head[18..22].try_into().map_err(|_| corrupt("count"))?) as usize;
    if count == 0 || count > MAX_BATCH {
        return Err(corrupt(format!(
            "a record holds {count} events (1..={MAX_BATCH} allowed)"
        )));
    }
    if first_rev == 0 {
        return Err(corrupt("a record starts at rev 0 (revs start at 1)"));
    }
    if first_rev.checked_add(count as u64 - 1).is_none() {
        return Err(corrupt("a record's revision range overflows"));
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let stream = std::str::from_utf8(take_field(&mut b)?)
            .map_err(|_| corrupt("a stream name is not UTF-8"))?;
        let id = std::str::from_utf8(take_field(&mut b)?)
            .map_err(|_| corrupt("an event id is not UTF-8"))?;
        let data = take_field(&mut b)?;
        out.push(EventRef {
            rev: first_rev + i as u64,
            ts_ms,
            stream,
            id,
            data,
        });
    }
    if !b.is_empty() {
        return Err(corrupt("trailing bytes after the last event of a record"));
    }
    Ok(out)
}

fn check_name(what: &str, s: &str) -> io::Result<()> {
    if s.is_empty() || s.len() > MAX_NAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} must be 1..={MAX_NAME_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// One table's event log.
pub struct EventLog<W: Writer = FileWriter> {
    log: Log<W>,
    /// `locs[rev - 1]`: the journal record holding that rev.
    locs: Vec<Loc>,
    ids: HashMap<(String, String), u64>,
    streams: BTreeMap<String, Vec<u64>>,
    poisoned: bool,
    /// Held for the life of the log so a second process cannot open the same file.
    _lock: Option<std::fs::File>,
}

impl EventLog<FileWriter> {
    /// Open (or create) the log file at `path`, take its exclusive lock, replay it and check it is gap-free.
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let lock_path = path.with_extension("lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)?;
        lock.try_lock().map_err(|e| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "event log {} is already open in another process ({e})",
                    path.display()
                ),
            )
        })?;
        refuse_midfile_damage(path)?;
        let writer = FileWriter::open_append(path)?;
        let (log, _report) = Log::open(writer, path.to_path_buf(), FsyncPolicy::EveryRecord)?;
        let mut me = Self::over(log)?;
        me._lock = Some(lock);
        Ok(me)
    }
}

impl<W: Writer> EventLog<W> {
    /// Build the log over an already-open journal: replay it, refusing any history with a hole.
    pub fn over(log: Log<W>) -> io::Result<Self> {
        let mut me = Self {
            log,
            locs: Vec::new(),
            ids: HashMap::new(),
            streams: BTreeMap::new(),
            poisoned: false,
            _lock: None,
        };
        // Replay indexes from one decoded record at a time. The log is immutably
        // borrowed by its iterator; the index fields are disjoint mutable borrows.
        // Retaining the whole replay payload is unnecessary and scales with log bytes.
        for rec in me.log.read_from(0) {
            let rec = rec.map_err(err)?;
            let offset = rec.offset;
            let events = decode_batch(&rec.payload)?;
            let expect = me.locs.len() as u64 + 1;
            let first = events[0].rev;
            if first != expect {
                return Err(corrupt(format!("a record starts at rev {first} but the log was at rev {}: refusing to open a history with a hole or a repeat", expect - 1)));
            }
            for e in events {
                Self::index_into(
                    &mut me.locs,
                    &mut me.ids,
                    &mut me.streams,
                    e.rev,
                    e.stream,
                    e.id,
                    offset,
                )?;
            }
        }
        Ok(me)
    }

    fn index_into(
        locs: &mut Vec<Loc>,
        ids: &mut HashMap<(String, String), u64>,
        streams: &mut BTreeMap<String, Vec<u64>>,
        rev: u64,
        stream: &str,
        id: &str,
        record: Offset,
    ) -> io::Result<()> {
        if ids
            .insert((stream.to_owned(), id.to_owned()), rev)
            .is_some()
        {
            return Err(corrupt(format!(
                "event id {:?} appears twice in stream {:?}",
                id, stream
            )));
        }
        streams.entry(stream.to_owned()).or_default().push(rev);
        locs.push(Loc { record });
        Ok(())
    }

    /// The highest rev written; 0 for an empty log.
    #[must_use]
    pub fn head(&self) -> u64 {
        self.locs.len() as u64
    }

    /// Streams and their event counts.
    #[must_use]
    pub fn stream_counts(&self) -> Vec<(String, usize)> {
        self.streams
            .iter()
            .map(|(s, v)| (s.clone(), v.len()))
            .collect()
    }

    /// Append `events` as one journal record. Each input gets an [`Appended`] in order: a new event gets the next rev; an
    /// event whose `(stream, id)` is already in the log, or repeated earlier in this same batch, gets that rev with
    /// `duplicate: true` and writes nothing. Durable when this returns `Ok`.
    pub fn append(&mut self, events: Vec<NewEvent>) -> io::Result<Vec<Appended>> {
        self.append_with(events, false)
    }

    /// Opt-in byte-exact idempotency for evidence/telemetry producers. An existing
    /// (stream,id) refers to immutable content, not just an accepted revision.
    /// A different payload is a conflict (AlreadyExists), and the entire batch
    /// is refused before any write. The legacy append contract stays unchanged.
    /// No hash or new on-disk index: compare the original durable record bytes.
    pub fn append_exact(&mut self, events: Vec<NewEvent>) -> io::Result<Vec<Appended>> {
        self.append_with(events, true)
    }

    fn append_with(&mut self, events: Vec<NewEvent>, exact: bool) -> io::Result<Vec<Appended>> {
        if self.poisoned {
            return Err(io::Error::other("the event log hit a write error and must be reopened (restart the server) before it takes more writes"));
        }
        if events.is_empty() || events.len() > MAX_BATCH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("an append takes 1..={MAX_BATCH} events"),
            ));
        }
        let mut total = 0usize;
        for e in &events {
            check_name("stream", &e.stream)?;
            check_name("event id", &e.id)?;
            if e.data.len() > MAX_DATA_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("an event's data is limited to {MAX_DATA_BYTES} bytes"),
                ));
            }
            total += e.data.len();
        }
        if total > MAX_BATCH_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("one append is limited to {MAX_BATCH_BYTES} bytes of data"),
            ));
        }

        let first = self.head() + 1;
        let mut fresh: Vec<&NewEvent> = Vec::new();
        let mut within: HashMap<(&str, &str), (u64, &[u8])> = HashMap::new();
        // In strict admission, group persisted duplicates by their existing WAL
        // offsets. Each record is read once, and borrowed views live for only
        // that record. The bounded append supplies at most MAX_BATCH requests.
        let mut check: Vec<(Offset, u64, &NewEvent)> = Vec::new();
        let mut out = Vec::with_capacity(events.len());
        for e in &events {
            if let Some(rev) = self.ids.get(&(e.stream.clone(), e.id.clone())) {
                if exact {
                    let loc = self
                        .locs
                        .get((*rev - 1) as usize)
                        .ok_or_else(|| corrupt("event identity index names a missing revision"))?;
                    check.push((loc.record, *rev, e));
                }
                out.push(Appended {
                    rev: *rev,
                    duplicate: true,
                });
            } else if let Some((rev, data)) = within.get(&(e.stream.as_str(), e.id.as_str())) {
                if exact && *data != e.data.as_slice() {
                    return Err(content_conflict());
                }
                out.push(Appended {
                    rev: *rev,
                    duplicate: true,
                });
            } else {
                let rev = first + fresh.len() as u64;
                within.insert((e.stream.as_str(), e.id.as_str()), (rev, &e.data));
                fresh.push(e);
                out.push(Appended {
                    rev,
                    duplicate: false,
                });
            }
        }
        check.sort_unstable_by_key(|(offset, _, _)| *offset);
        let mut cursor = 0;
        while cursor < check.len() {
            let offset = check[cursor].0;
            let record = self
                .log
                .read_from(offset)
                .next()
                .ok_or_else(|| corrupt(format!("no record at offset {offset}")))?
                .map_err(err)?;
            let batch = decode_batch(&record.payload)?;
            let first_rev = batch
                .first()
                .ok_or_else(|| corrupt("empty indexed record"))?
                .rev;
            while cursor < check.len() && check[cursor].0 == offset {
                let (_, rev, submitted) = check[cursor];
                let stored = rev
                    .checked_sub(first_rev)
                    .and_then(|n| usize::try_from(n).ok())
                    .and_then(|n| batch.get(n))
                    .filter(|e| {
                        e.rev == rev && e.stream == submitted.stream && e.id == submitted.id
                    })
                    .ok_or_else(|| {
                        corrupt("event identity index does not match its durable record")
                    })?;
                if stored.data != submitted.data.as_slice() {
                    return Err(content_conflict());
                }
                cursor += 1;
            }
        }
        if fresh.is_empty() {
            return Ok(out);
        }

        let ts = now_ms();
        let record = encode_batch(first, ts, &fresh);
        // The journal write comes FIRST and the index is touched only after it succeeded: an index entry for a rev that
        // never reached the file would hand out a phantom rev.
        let offset = match self.log.append(&record) {
            Ok(o) => o,
            Err(e) => {
                self.poisoned = true;
                return Err(err(e));
            }
        };
        for (i, e) in fresh.iter().enumerate() {
            Self::index_into(
                &mut self.locs,
                &mut self.ids,
                &mut self.streams,
                first + i as u64,
                &e.stream,
                &e.id,
                offset,
            )?;
        }
        Ok(out)
    }

    /// The events with `rev > since`, in rev order, at most `limit`; only `stream`'s when given.
    pub fn read(&self, since: u64, stream: Option<&str>, limit: usize) -> io::Result<Vec<Event>> {
        let head = self.head();
        if since >= head || limit == 0 {
            return Ok(Vec::new());
        }
        let revs: Vec<u64> = match stream {
            None => (since + 1..=head).take(limit).collect(),
            Some(s) => match self.streams.get(s) {
                None => return Ok(Vec::new()),
                Some(v) => v[v.partition_point(|r| *r <= since)..]
                    .iter()
                    .copied()
                    .take(limit)
                    .collect(),
            },
        };
        // Revisions are strictly ascending and every journal record holds one
        // contiguous range. Group selections by record offset, borrow fields
        // directly from that record, and allocate only selected output events.
        // The raw record and its slice index die before decoding the next batch.
        let mut out = Vec::with_capacity(revs.len());
        let mut cursor = 0;
        while cursor < revs.len() {
            let off = self.locs[(revs[cursor] - 1) as usize].record;
            let record = self
                .log
                .read_from(off)
                .next()
                .ok_or_else(|| corrupt(format!("no record at offset {off}")))?
                .map_err(err)?;
            let batch = decode_batch(&record.payload)?;
            let first_rev = batch
                .first()
                .ok_or_else(|| corrupt("empty indexed record"))?
                .rev;
            while cursor < revs.len() && self.locs[(revs[cursor] - 1) as usize].record == off {
                let rev = revs[cursor];
                let ev = rev
                    .checked_sub(first_rev)
                    .and_then(|i| usize::try_from(i).ok())
                    .and_then(|i| batch.get(i))
                    .filter(|e| e.rev == rev)
                    .ok_or_else(|| {
                        corrupt(format!(
                            "rev {rev} is not in the record the index points at"
                        ))
                    })?;
                out.push(ev.owned());
                cursor += 1;
            }
        }
        Ok(out)
    }
}

fn valid_table(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 64
        && t.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The face's tables, one [`EventLog`] each, over a data directory. Without a directory the face is **unavailable**,
/// not RAM-only: an event log that forgets on restart is the failure this exists to prevent.
pub struct EventStore {
    dir: Option<PathBuf>,
    tables: BTreeMap<String, EventLog>,
}

impl EventStore {
    /// No data directory: every call says the face is unavailable.
    #[must_use]
    pub fn unavailable() -> Self {
        Self {
            dir: None,
            tables: BTreeMap::new(),
        }
    }

    /// Open every `<dir>/events/<table>.log` that exists. A damaged table is an error, not an empty one.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let events = dir.join("events");
        std::fs::create_dir_all(&events)?;
        let mut tables = BTreeMap::new();
        for entry in std::fs::read_dir(&events)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("log") {
                continue;
            }
            let Some(name) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            if !valid_table(&name) {
                continue;
            }
            tables.insert(name, EventLog::open(&path)?);
        }
        Ok(Self {
            dir: Some(events),
            tables,
        })
    }

    #[must_use]
    pub fn available(&self) -> bool {
        self.dir.is_some()
    }

    fn table_mut(&mut self, name: &str) -> io::Result<&mut EventLog> {
        let Some(dir) = &self.dir else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the event log needs a data directory (IOTADB_DATA_DIR)",
            ));
        };
        if !valid_table(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a table name is 1..=64 of a-z, 0-9 and '-'",
            ));
        }
        if !self.tables.contains_key(name) {
            let log = EventLog::open(&dir.join(format!("{name}.log")))?;
            self.tables.insert(name.to_string(), log);
        }
        Ok(self.tables.get_mut(name).expect("just inserted"))
    }

    pub fn append(
        &mut self,
        table: &str,
        events: Vec<NewEvent>,
    ) -> io::Result<(Vec<Appended>, u64)> {
        let t = self.table_mut(table)?;
        let out = t.append(events)?;
        Ok((out, t.head()))
    }

    /// Same durable table and writer as append; opt in to immutable event content.
    pub fn append_exact(
        &mut self,
        table: &str,
        events: Vec<NewEvent>,
    ) -> io::Result<(Vec<Appended>, u64)> {
        let t = self.table_mut(table)?;
        let out = t.append_exact(events)?;
        Ok((out, t.head()))
    }

    /// `(events, head)`; an unknown table reads as empty at head 0.
    pub fn read(
        &self,
        table: &str,
        since: u64,
        stream: Option<&str>,
        limit: usize,
    ) -> io::Result<(Vec<Event>, u64)> {
        if self.dir.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the event log needs a data directory (IOTADB_DATA_DIR)",
            ));
        }
        match self.tables.get(table) {
            Some(t) => Ok((t.read(since, stream, limit)?, t.head())),
            None => Ok((Vec::new(), 0)),
        }
    }

    pub fn head(&self, table: &str) -> io::Result<u64> {
        if self.dir.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the event log needs a data directory (IOTADB_DATA_DIR)",
            ));
        }
        Ok(self.tables.get(table).map_or(0, EventLog::head))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iotadb_log::writer::{FaultyWriter, WriterError};

    fn scratch(tag: &str) -> PathBuf {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("evlog-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn ev(stream: &str, id: &str, data: &str) -> NewEvent {
        NewEvent {
            stream: stream.into(),
            id: id.into(),
            data: data.as_bytes().to_vec(),
        }
    }

    fn revs(a: &[Appended]) -> Vec<(u64, bool)> {
        a.iter().map(|x| (x.rev, x.duplicate)).collect()
    }

    #[test]
    fn revs_are_consecutive_survive_a_reopen_and_continue_without_a_gap() {
        let dir = scratch("reopen");
        let path = dir.join("t.log");
        {
            let mut l = EventLog::open(&path).unwrap();
            assert_eq!(l.head(), 0);
            assert_eq!(
                revs(
                    &l.append(vec![ev("s1", "a", "1"), ev("s2", "b", "2")])
                        .unwrap()
                ),
                vec![(1, false), (2, false)]
            );
            assert_eq!(
                revs(&l.append(vec![ev("s1", "c", "3")]).unwrap()),
                vec![(3, false)]
            );
        }
        let mut l = EventLog::open(&path).unwrap();
        assert_eq!(l.head(), 3);
        let all = l.read(0, None, 100).unwrap();
        assert_eq!(
            all.iter()
                .map(|e| (e.rev, e.stream.as_str(), e.id.as_str(), e.data.clone()))
                .collect::<Vec<_>>(),
            vec![
                (1, "s1", "a", b"1".to_vec()),
                (2, "s2", "b", b"2".to_vec()),
                (3, "s1", "c", b"3".to_vec())
            ]
        );
        assert_eq!(
            revs(&l.append(vec![ev("s1", "d", "4")]).unwrap()),
            vec![(4, false)]
        );
    }

    #[test]
    fn appending_the_same_event_id_returns_the_original_rev_and_writes_nothing() {
        let dir = scratch("idem");
        let path = dir.join("t.log");
        let mut l = EventLog::open(&path).unwrap();
        l.append(vec![ev("s", "e1", "x")]).unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        assert_eq!(
            revs(&l.append(vec![ev("s", "e1", "DIFFERENT")]).unwrap()),
            vec![(1, true)]
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            size,
            "a duplicate must not write"
        );
        assert_eq!(l.head(), 1);
        // the same id in ANOTHER stream is a different event; a repeat inside one batch is a duplicate of its first
        assert_eq!(
            revs(
                &l.append(vec![
                    ev("other", "e1", "y"),
                    ev("s", "e2", "z"),
                    ev("s", "e2", "z")
                ])
                .unwrap()
            ),
            vec![(2, false), (3, false), (3, true)]
        );
        assert_eq!(l.head(), 3);
        // and a duplicate does not consume a rev
        assert_eq!(
            revs(&l.append(vec![ev("s", "e3", "w")]).unwrap()),
            vec![(4, false)]
        );
        let again = EventLog::open(&path);
        assert!(
            again.is_err(),
            "a second open in the same process must be refused while the first holds the lock"
        );
        drop(l);
        assert_eq!(EventLog::open(&path).unwrap().head(), 4);
    }

    #[test]
    fn read_since_returns_exactly_the_missing_suffix_per_stream_and_limit() {
        let dir = scratch("since");
        let mut l = EventLog::open(&dir.join("t.log")).unwrap();
        for i in 0..10 {
            l.append(vec![ev(
                if i % 2 == 0 { "even" } else { "odd" },
                &format!("e{i}"),
                &format!("d{i}"),
            )])
            .unwrap();
        }
        l.append(vec![
            ev("even", "b1", "x"),
            ev("odd", "b2", "y"),
            ev("even", "b3", "z"),
        ])
        .unwrap();
        let rv = |v: Vec<Event>| v.iter().map(|e| e.rev).collect::<Vec<_>>();
        assert_eq!(
            rv(l.read(0, None, 100).unwrap()),
            (1..=13).collect::<Vec<_>>()
        );
        assert_eq!(
            rv(l.read(7, None, 100).unwrap()),
            (8..=13).collect::<Vec<_>>()
        );
        assert_eq!(rv(l.read(7, None, 2).unwrap()), vec![8, 9]);
        assert_eq!(rv(l.read(13, None, 100).unwrap()), Vec::<u64>::new());
        assert_eq!(rv(l.read(99, None, 100).unwrap()), Vec::<u64>::new());
        assert_eq!(
            rv(l.read(0, Some("odd"), 100).unwrap()),
            vec![2, 4, 6, 8, 10, 12]
        );
        assert_eq!(rv(l.read(6, Some("odd"), 100).unwrap()), vec![8, 10, 12]);
        assert_eq!(rv(l.read(0, Some("nope"), 100).unwrap()), Vec::<u64>::new());
        // a batch's events keep consecutive revs and are read back from the one record
        let tail = l.read(10, None, 100).unwrap();
        assert_eq!(
            tail.iter()
                .map(|e| (e.rev, e.id.as_str()))
                .collect::<Vec<_>>(),
            vec![(11, "b1"), (12, "b2"), (13, "b3")]
        );
    }

    #[test]
    fn a_torn_tail_is_dropped_leaving_a_gap_free_prefix_and_the_next_append_continues_it() {
        let dir = scratch("torn");
        let path = dir.join("t.log");
        {
            let mut l = EventLog::open(&path).unwrap();
            l.append(vec![ev("s", "a", "1")]).unwrap();
            l.append(vec![ev("s", "b", "2"), ev("s", "c", "3")])
                .unwrap();
            l.append(vec![ev("s", "d", "4")]).unwrap();
        }
        let len = std::fs::metadata(&path).unwrap().len();
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(len - 5).unwrap(); // a crash cut the last write short
        drop(f);
        let mut l = EventLog::open(&path).unwrap();
        assert_eq!(
            l.head(),
            3,
            "the torn batch (rev 4) is gone, the prefix is revs 1..=3"
        );
        assert_eq!(
            l.read(0, None, 100)
                .unwrap()
                .iter()
                .map(|e| e.rev)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        // the retry of the lost event is a NEW event now, with the next rev: no gap, no duplicate
        assert_eq!(
            revs(&l.append(vec![ev("s", "d", "4")]).unwrap()),
            vec![(4, false)]
        );
    }

    #[test]
    fn damage_in_the_middle_is_refused_and_the_file_is_left_untouched() {
        let dir = scratch("mid");
        let path = dir.join("t.log");
        {
            let mut l = EventLog::open(&path).unwrap();
            for i in 0..5 {
                l.append(vec![ev("s", &format!("e{i}"), "payload-payload")])
                    .unwrap();
            }
        }
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[20] ^= 0xFF; // inside the first record
        std::fs::write(&path, &bytes).unwrap();
        let before = std::fs::read(&path).unwrap();
        let e = EventLog::open(&path).err().expect("must refuse");
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "refusing must not truncate"
        );
    }

    /// Build a journal whose records are individually valid but whose revs jump: the history has a hole.
    fn journal_with_revs(path: &Path, firsts: &[u64]) {
        let writer = FileWriter::open_append(path).unwrap();
        let (mut log, _) = Log::open(writer, path.to_path_buf(), FsyncPolicy::EveryRecord).unwrap();
        for (i, f) in firsts.iter().enumerate() {
            let e = ev("s", &format!("e{i}"), "x");
            log.append(&encode_batch(*f, 1, &[&e])).unwrap();
        }
    }

    #[test]
    fn a_history_with_a_hole_a_repeat_or_a_backwards_step_is_refused() {
        for (tag, firsts) in [
            ("hole", vec![1, 3]),
            ("repeat", vec![1, 1]),
            ("back", vec![1, 2, 1]),
            ("start", vec![2]),
        ] {
            let dir = scratch(&format!("gap-{tag}"));
            let path = dir.join("t.log");
            journal_with_revs(&path, &firsts);
            let e = EventLog::open(&path)
                .err()
                .unwrap_or_else(|| panic!("{tag}: must refuse"));
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{tag}: {e}");
        }
        let dir = scratch("gap-ok");
        let path = dir.join("t.log");
        journal_with_revs(&path, &[1, 2, 3]);
        assert_eq!(EventLog::open(&path).unwrap().head(), 3);
    }

    #[test]
    fn a_wiped_directory_is_an_empty_log_at_rev_zero() {
        let dir = scratch("wipe");
        let path = dir.join("t.log");
        {
            let mut l = EventLog::open(&path).unwrap();
            l.append(vec![ev("s", "a", "1")]).unwrap();
            assert_eq!(l.head(), 1);
        }
        std::fs::remove_dir_all(&dir).unwrap();
        let mut l = EventLog::open(&path).unwrap();
        assert_eq!(
            l.head(),
            0,
            "wiping the data directory loses the log; it must not come back"
        );
        assert_eq!(
            revs(&l.append(vec![ev("s", "a", "1")]).unwrap()),
            vec![(1, false)]
        );
    }

    /// A writer that fails on demand, over the crate's own fault-injecting writer.
    struct Flaky {
        inner: FaultyWriter,
        fail_sync: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl Writer for Flaky {
        fn write(&mut self, bytes: &[u8]) -> Result<(), WriterError> {
            self.inner.write(bytes)
        }
        fn sync(&mut self) -> Result<(), WriterError> {
            if self.fail_sync.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(WriterError::SimulatedCrash);
            }
            self.inner.sync()
        }
        fn current_len(&self) -> u64 {
            self.inner.current_len()
        }
        fn read_into(&self, start: u64, out: &mut [u8]) -> Result<usize, WriterError> {
            self.inner.read_into(start, out)
        }
        fn truncate(&mut self, len: u64) -> Result<(), WriterError> {
            self.inner.truncate(len)
        }
    }

    #[test]
    fn a_failed_journal_write_assigns_no_rev_and_poisons_the_log_so_no_rev_can_repeat() {
        let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (log, _) = Log::open(
            Flaky {
                inner: FaultyWriter::new(),
                fail_sync: fail.clone(),
            },
            PathBuf::from("(in-memory)"),
            FsyncPolicy::EveryRecord,
        )
        .unwrap();
        let mut l = EventLog::over(log).unwrap();
        assert_eq!(
            revs(&l.append(vec![ev("s", "a", "1")]).unwrap()),
            vec![(1, false)]
        );
        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(l.append(vec![ev("s", "b", "2")]).is_err());
        assert_eq!(
            l.head(),
            1,
            "the failed append must not have advanced the rev counter or the index"
        );
        assert!(
            l.read(0, None, 10).unwrap().iter().all(|e| e.id != "b"),
            "no phantom event for the failed write"
        );
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(
            l.append(vec![ev("s", "c", "3")]).is_err(),
            "poisoned: a retry in this process could repeat rev 2 after a half-written record"
        );
    }

    #[test]
    fn limits_are_refused_not_truncated() {
        let dir = scratch("limits");
        let mut l = EventLog::open(&dir.join("t.log")).unwrap();
        assert!(l.append(vec![]).is_err());
        assert!(l.append(vec![ev("", "a", "x")]).is_err());
        assert!(l.append(vec![ev("s", "", "x")]).is_err());
        assert!(l
            .append(vec![NewEvent {
                stream: "s".into(),
                id: "a".into(),
                data: vec![0; MAX_DATA_BYTES + 1]
            }])
            .is_err());
        assert!(l
            .append(
                (0..=MAX_BATCH)
                    .map(|i| ev("s", &format!("e{i}"), "x"))
                    .collect()
            )
            .is_err());
        assert_eq!(l.head(), 0, "a refused append writes nothing");
    }

    #[test]
    fn the_store_is_unavailable_without_a_directory_and_validates_table_names() {
        let mut s = EventStore::unavailable();
        assert!(s.append("t", vec![ev("s", "a", "x")]).is_err());
        assert!(s.read("t", 0, None, 10).is_err());
        let dir = scratch("store");
        let mut s = EventStore::open(&dir).unwrap();
        assert!(s.append("Bad_Name", vec![ev("s", "a", "x")]).is_err());
        assert_eq!(s.append("tenant-a", vec![ev("s", "a", "x")]).unwrap().1, 1);
        assert_eq!(
            s.append("tenant-b", vec![ev("s", "a", "x")]).unwrap().1,
            1,
            "each table has its own revs"
        );
        drop(s);
        let s = EventStore::open(&dir).unwrap();
        assert_eq!(s.head("tenant-a").unwrap(), 1);
        assert_eq!(s.head("tenant-b").unwrap(), 1);
        assert_eq!(s.head("never-written").unwrap(), 0);
    }

    #[test]
    fn ordered_read_from_partial_and_sparse_batches_matches_full_replay() {
        let dir = scratch("ordered-batches");
        let path = dir.join("t.log");
        let mut expected = Vec::new();
        {
            let mut l = EventLog::open(&path).unwrap();
            for n in 0..7 {
                let batch: Vec<_> = (0..137)
                    .map(|i| {
                        let n = n * 137 + i;
                        let data = vec![(n % 251) as u8; n % 129];
                        NewEvent {
                            stream: if n % 11 == 0 { "sparse" } else { "other" }.into(),
                            id: format!("e{n}"),
                            data,
                        }
                    })
                    .collect();
                expected.extend(batch.iter().cloned());
                l.append(batch).unwrap();
            }
        }
        let l = EventLog::open(&path).unwrap();
        for since in [0, 11, 135, 136, 137, 138, 700, 959, 960, 961, u64::MAX] {
            for stream in [None, Some("sparse"), Some("other"), Some("missing")] {
                for limit in [0, 1, 17, 140, 1000] {
                    let wanted: Vec<_> = expected
                        .iter()
                        .enumerate()
                        .filter(|(i, e)| {
                            *i as u64 + 1 > since && stream.is_none_or(|s| s == e.stream)
                        })
                        .take(limit)
                        .collect();
                    let actual = l.read(since, stream, limit).unwrap();
                    assert_eq!(actual.len(), wanted.len());
                    for (e, (i, w)) in actual.iter().zip(wanted) {
                        assert_eq!(
                            (e.rev, &e.id, &e.stream, &e.data),
                            (i as u64 + 1, &w.id, &w.stream, &w.data)
                        );
                    }
                }
            }
        }
        assert_eq!(l.head(), expected.len() as u64);
    }
    #[test]
    fn impossible_revision_range_returns_corrupt_not_arithmetic_overflow() {
        let a = ev("s", "a", "x");
        let b = ev("s", "b", "y");
        let payload = encode_batch(u64::MAX, 1, &[&a, &b]);
        assert_eq!(
            decode_batch(&payload).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn exact_retry_conflict_is_atomic_and_survives_reopen() {
        let dir = scratch("exact-retry");
        let path = dir.join("t.log");
        {
            let mut l = EventLog::open(&path).unwrap();
            assert_eq!(
                revs(
                    &l.append_exact(vec![ev("s", "a", "1"), ev("s", "b", "2")])
                        .unwrap()
                ),
                vec![(1, false), (2, false)]
            );
            assert_eq!(
                revs(
                    &l.append_exact(vec![
                        ev("other", "a", "x"),
                        ev("s", "a", "1"),
                        ev("s", "c", "3"),
                        ev("s", "c", "3")
                    ])
                    .unwrap()
                ),
                vec![(3, false), (1, true), (4, false), (4, true)]
            );
            let bytes = std::fs::read(&path).unwrap();
            // A fresh event can precede a conflicting one in the submitted order.
            for batch in [
                vec![ev("s", "fresh", "4"), ev("s", "a", "wrong")],
                vec![ev("s", "fresh", "4"), ev("s", "fresh", "different")],
                vec![ev("other", "a", "wrong")],
            ] {
                assert_eq!(
                    l.append_exact(batch).unwrap_err().kind(),
                    io::ErrorKind::AlreadyExists
                );
                assert_eq!(l.head(), 4);
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
            }
        }
        let before = std::fs::read(&path).unwrap();
        let mut l = EventLog::open(&path).unwrap();
        // Intentionally reverse journal records; validation groups by durable offset.
        assert_eq!(
            revs(
                &l.append_exact(vec![
                    ev("s", "c", "3"),
                    ev("s", "a", "1"),
                    ev("other", "a", "x"),
                    ev("s", "b", "2")
                ])
                .unwrap()
            ),
            vec![(4, true), (1, true), (3, true), (2, true)]
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(
            l.append_exact(vec![ev("s", "b", "different"), ev("s", "fresh", "4")])
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(l.head(), 4);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        // Legacy retry behavior is preserved, but strict admission still checks original bytes.
        assert_eq!(
            revs(&l.append(vec![ev("s", "b", "legacy-ignore")]).unwrap()),
            vec![(2, true)]
        );
        assert!(l.append_exact(vec![ev("s", "b", "legacy-ignore")]).is_err());
        assert_eq!(
            revs(&l.append_exact(vec![ev("s", "fresh", "4")]).unwrap()),
            vec![(5, false)]
        );
        assert_eq!(
            l.read(0, None, 10)
                .unwrap()
                .iter()
                .map(|e| e.data.as_slice())
                .collect::<Vec<_>>(),
            vec![b"1", b"2", b"x", b"3", b"4"]
        );
    }

    #[test]
    fn exact_store_scope_and_unavailable_errors_remain_distinct() {
        let mut unavailable = EventStore::unavailable();
        assert_eq!(
            unavailable
                .append_exact("telemetry", vec![ev("s", "a", "1")])
                .unwrap_err()
                .kind(),
            io::ErrorKind::Unsupported
        );
        let dir = scratch("exact-store");
        {
            let mut store = EventStore::open(&dir).unwrap();
            assert_eq!(
                store
                    .append_exact("tenant-a", vec![ev("stream", "id", "a")])
                    .unwrap()
                    .1,
                1
            );
            assert_eq!(
                store
                    .append_exact("tenant-b", vec![ev("stream", "id", "b")])
                    .unwrap()
                    .1,
                1
            );
        }
        let mut store = EventStore::open(&dir).unwrap();
        assert_eq!(
            store
                .append_exact("tenant-a", vec![ev("stream", "id", "b")])
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            store
                .append_exact("tenant-b", vec![ev("stream", "id", "b")])
                .unwrap()
                .0[0],
            Appended {
                rev: 1,
                duplicate: true
            }
        );
        assert_eq!(store.head("tenant-a").unwrap(), 1);
        assert_eq!(store.head("tenant-b").unwrap(), 1);
    }

    #[test]
    fn exact_append_failed_sync_assigns_no_rev_and_leaves_log_poisoned() {
        let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (log, _) = Log::open(
            Flaky {
                inner: FaultyWriter::new(),
                fail_sync: fail.clone(),
            },
            PathBuf::from("(in-memory)"),
            FsyncPolicy::EveryRecord,
        )
        .unwrap();
        let mut l = EventLog::over(log).unwrap();
        l.append_exact(vec![ev("s", "a", "1")]).unwrap();
        fail.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(l
            .append_exact(vec![ev("s", "a", "1"), ev("s", "b", "2")])
            .is_err());
        assert_eq!(l.head(), 1);
        assert_eq!(l.read(0, None, 10).unwrap().len(), 1);
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(l.append_exact(vec![ev("s", "b", "2")]).is_err());
        assert_eq!(l.head(), 1);
    }
}
