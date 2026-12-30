//! The RESP face's write-ahead journal: what makes the RESP server survive a restart.
//!
//! Every acknowledged mutation of a key on any of the four faces (strings, lists, sorted sets, hashes) is appended
//! to a `iotadb-log` file (CRC-framed, fsync before the reply, a torn tail is dropped on open) while the command
//! still holds the table locks, so the journal's order is the mutation order. Opening a journal replays it into the
//! tables. Expiry is stored as an absolute wall-clock time (`Instant` cannot be persisted), so a key that expired
//! while the server was down is gone after the restart, not resurrected.
//!
//! The record is the key's resulting STATE (the whole value and expiry, or a delete), not the command, so replay
//! needs no knowledge of command semantics and an unknown or damaged record is an error, never a guess.
//!
//! Cost, stated plainly: because a record is the key's whole state, a mutation of a list, sorted set or hash writes
//! that whole collection again. That is right for queue-, session- and index-sized collections and wrong for one
//! with hundreds of thousands of elements; compaction at open keeps the file at the live size either way.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iotadb_log::{FileWriter, FsyncPolicy, Log};

const PUT: u8 = 1;
const DEL: u8 = 2;
const FLUSH: u8 = 3;
const PUT_LIST: u8 = 4;
const PUT_ZSET: u8 = 5;
const PUT_HASH: u8 = 6;

/// A row recovered at open: key, value, absolute expiry in unix milliseconds.
pub type Row<V> = (String, V, Option<u64>);

/// A stored value and its absolute expiry, as replayed into a map.
type Stored<V> = (V, Option<u64>);

/// The rows of one face, as recovered.
type FaceRows<V> = Vec<Row<V>>;

/// The rows of one face, as replayed.
type FaceMap<V> = BTreeMap<String, Stored<V>>;

/// Everything the journal holds that has not expired, per face.
#[derive(Default, Debug, PartialEq)]
pub struct Recovered {
    pub strings: FaceRows<Vec<u8>>,
    pub lists: FaceRows<Vec<Vec<u8>>>,
    pub zsets: FaceRows<Vec<(Vec<u8>, f64)>>,
    pub hashes: FaceRows<Vec<(Vec<u8>, Vec<u8>)>>,
}

/// The replayed state before expired keys are dropped.
#[derive(Default)]
struct Rows {
    strings: FaceMap<Vec<u8>>,
    lists: FaceMap<Vec<Vec<u8>>>,
    zsets: FaceMap<Vec<(Vec<u8>, f64)>>,
    hashes: FaceMap<Vec<(Vec<u8>, Vec<u8>)>>,
}

fn alive(exp: Option<u64>, now: u64) -> bool {
    exp.is_none_or(|ms| ms > now)
}

impl Rows {
    fn len(&self) -> usize {
        self.strings.len() + self.lists.len() + self.zsets.len() + self.hashes.len()
    }

    fn remove(&mut self, key: &str) {
        self.strings.remove(key);
        self.lists.remove(key);
        self.zsets.remove(key);
        self.hashes.remove(key);
    }

    fn clear(&mut self) {
        *self = Rows::default();
    }

    fn live(self) -> Recovered {
        let now = now_ms();
        fn keep<V>(m: BTreeMap<String, (V, Option<u64>)>, now: u64) -> Vec<Row<V>> {
            m.into_iter()
                .filter(|(_, (_, e))| alive(*e, now))
                .map(|(k, (v, e))| (k, v, e))
                .collect()
        }
        Recovered {
            strings: keep(self.strings, now),
            lists: keep(self.lists, now),
            zsets: keep(self.zsets, now),
            hashes: keep(self.hashes, now),
        }
    }
}

pub(crate) fn err(e: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("{e:?}"))
}

/// Where a journal's valid prefix ends. `valid_end < total` means the tail is a torn write (a final frame cut short or
/// failing its checksum) or a zero-filled tail that `Log::open` will drop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JournalScan {
    /// Offset of the first byte that is not part of a whole, checksummed frame.
    pub valid_end: u64,
    pub total: u64,
    /// The bytes from `valid_end` are all zero (a pre-allocated or zero-filled tail, the crash case), not a torn frame.
    pub zero_tail: bool,
}

/// Refuse a journal whose damage is not a torn tail, before `Log::open` gets to it.
///
/// `iotadb_log::Log::open` reads the first invalid frame as the torn end of the last write and TRUNCATES the file there.
/// That is right when a crash cut the final write short, and it silently and permanently destroys every later record when
/// the damage is in the middle (one flipped byte early in the file and the store opens with only what preceded it). A torn
/// write can only be at the very end, so a frame that fails its CRC, or has an impossible length, with more bytes after it
/// than that frame accounts for is damage: this returns `InvalidData` and leaves the file untouched.
///
/// This form allows any length up to `iotadb_log::MAX_LEN`, so a length field damaged to a huge value is read as "the final
/// frame is cut short" and everything from there is dropped. A journal whose records have a known bound must use
/// [`scan_journal`] with that bound, which treats a larger length as damage.
pub(crate) fn refuse_midfile_damage(path: &Path) -> io::Result<()> {
    scan_journal(path, iotadb_log::MAX_LEN).map(|_| ())
}

/// [`refuse_midfile_damage`] with the largest payload this journal ever writes: a declared length above `max_len` is
/// DAMAGE, never a torn tail (a torn write cuts a real record short, it does not invent a longer one). Returns where the
/// valid prefix ends so the caller can decide what to do with the tail (keep a copy, refuse).
pub(crate) fn scan_journal(path: &Path, max_len: u32) -> io::Result<JournalScan> {
    let f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(JournalScan {
                valid_end: 0,
                total: 0,
                zero_tail: false,
            })
        }
        Err(e) => return Err(e),
    };
    scan_journal_file(path, f, max_len, |_| Ok(()))
}

/// Walk a single opened file sequentially. Only fully checksummed frames reach
/// the visitor; strict interior-corruption and torn-tail distinctions are
/// shared with the validation-only callers. The visitor must not publish state
/// before the whole scan succeeds.
fn scan_journal_file(
    path: &Path,
    mut file: std::fs::File,
    max_len: u32,
    mut visit: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<JournalScan> {
    use std::io::{BufReader, Read, Seek, SeekFrom};
    let max_len = max_len.min(iotadb_log::MAX_LEN);
    let total = file.metadata()?.len();
    file.seek(SeekFrom::Start(0))?;
    let mut f = BufReader::with_capacity(64 * 1024, file);
    let mut payload = Vec::new();
    let mut pos = 0u64;
    let mut header = [0u8; iotadb_log::HEADER_LEN];
    let torn = |pos: u64| {
        Ok(JournalScan {
            valid_end: pos,
            total,
            zero_tail: false,
        })
    };
    while pos < total {
        let remaining = total - pos;
        if remaining < iotadb_log::HEADER_LEN as u64 {
            return torn(pos); // a header cut short
        }
        f.read_exact(&mut header)?;
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let crc = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        let bad = |what: &str| {
            io::Error::new(io::ErrorKind::InvalidData, format!("journal {} is damaged at byte {pos} ({what}) with more data after it: refusing to open, because opening would truncate everything from there", path.display()))
        };
        if len == 0 {
            // `Log` reads a zero length as torn: that is only honest if nothing but zeros follows (the header's own checksum field
            // included). The header is already consumed, so what is left to read is `remaining - HEADER_LEN`.
            if crc != 0 {
                return Err(bad("zero length with a checksum"));
            }
            let mut left = remaining - iotadb_log::HEADER_LEN as u64;
            let mut buf = vec![0u8; 64 * 1024];
            while left > 0 {
                let n = left.min(buf.len() as u64) as usize;
                f.read_exact(&mut buf[..n])?;
                if buf[..n].iter().any(|b| *b != 0) {
                    return Err(bad("zero length, then data"));
                }
                left -= n as u64;
            }
            return Ok(JournalScan {
                valid_end: pos,
                total,
                zero_tail: true,
            });
        }
        if len > max_len {
            return Err(bad("length above the largest record this journal writes"));
        }
        let need = iotadb_log::HEADER_LEN as u64 + u64::from(len);
        if need > remaining {
            return torn(pos); // the final frame is cut short
        }
        payload.resize(len as usize, 0);
        f.read_exact(&mut payload)?;
        if iotadb_log::crc32::crc32(&payload) != crc {
            return if need == remaining {
                torn(pos)
            } else {
                Err(bad("crc mismatch"))
            };
        }
        visit(&payload)?;
        pos += need;
    }
    Ok(JournalScan {
        valid_end: total,
        total,
        zero_tail: false,
    })
}

fn corrupt(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("resp journal: {msg}"))
}

/// Wall-clock now, unix milliseconds.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The absolute (unix ms) time an in-memory expiry corresponds to, for the journal.
#[must_use]
pub fn abs_ms(expiry: Instant) -> u64 {
    let left = expiry.saturating_duration_since(Instant::now());
    now_ms().saturating_add(left.as_millis() as u64)
}

/// The in-memory expiry for an absolute time, or `None` when it has already passed.
#[must_use]
pub fn to_instant(abs_ms: u64) -> Option<Instant> {
    let now = now_ms();
    (abs_ms > now).then(|| Instant::now() + Duration::from_millis(abs_ms - now))
}

pub(crate) fn push_bytes(b: &mut Vec<u8>, v: &[u8]) {
    b.extend_from_slice(&(v.len() as u32).to_le_bytes());
    b.extend_from_slice(v);
}

fn push_exp(b: &mut Vec<u8>, exp: Option<u64>) {
    match exp {
        Some(ms) => {
            b.push(1);
            b.extend_from_slice(&ms.to_le_bytes());
        }
        None => b.push(0),
    }
}

fn encode_put(key: &str, val: &[u8], exp: Option<u64>) -> Vec<u8> {
    let mut b = Vec::with_capacity(1 + 4 + key.len() + 4 + val.len() + 9);
    b.push(PUT);
    push_bytes(&mut b, key.as_bytes());
    push_bytes(&mut b, val);
    push_exp(&mut b, exp);
    b
}

/// A collection record: the key, then `fields` (a list's elements; a sorted set's member and 8-byte score bits in
/// turn; a hash's field and value in turn), then the expiry.
fn encode_multi(tag: u8, key: &str, fields: &[&[u8]], exp: Option<u64>) -> Vec<u8> {
    let mut b = vec![tag];
    push_bytes(&mut b, key.as_bytes());
    b.extend_from_slice(&(fields.len() as u32).to_le_bytes());
    for f in fields {
        push_bytes(&mut b, f);
    }
    push_exp(&mut b, exp);
    b
}

fn encode_list(key: &str, items: &[Vec<u8>], exp: Option<u64>) -> Vec<u8> {
    let fields: Vec<&[u8]> = items.iter().map(Vec::as_slice).collect();
    encode_multi(PUT_LIST, key, &fields, exp)
}

fn encode_zset(key: &str, members: &[(Vec<u8>, f64)], exp: Option<u64>) -> Vec<u8> {
    let scores: Vec<[u8; 8]> = members
        .iter()
        .map(|(_, s)| s.to_bits().to_le_bytes())
        .collect();
    let mut fields: Vec<&[u8]> = Vec::with_capacity(members.len() * 2);
    for ((m, _), s) in members.iter().zip(&scores) {
        fields.push(m);
        fields.push(s);
    }
    encode_multi(PUT_ZSET, key, &fields, exp)
}

fn encode_hash(key: &str, pairs: &[(Vec<u8>, Vec<u8>)], exp: Option<u64>) -> Vec<u8> {
    let mut fields: Vec<&[u8]> = Vec::with_capacity(pairs.len() * 2);
    for (f, v) in pairs {
        fields.push(f);
        fields.push(v);
    }
    encode_multi(PUT_HASH, key, &fields, exp)
}

fn encode_del(key: &str) -> Vec<u8> {
    let mut b = vec![DEL];
    push_bytes(&mut b, key.as_bytes());
    b
}

pub(crate) fn take<'a>(b: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    if b.len() < n {
        return Err(corrupt("a record is shorter than its own lengths say"));
    }
    let (head, rest) = b.split_at(n);
    *b = rest;
    Ok(head)
}

pub(crate) fn take_u32(b: &mut &[u8]) -> io::Result<usize> {
    Ok(u32::from_le_bytes(take(b, 4)?.try_into().map_err(|_| corrupt("length"))?) as usize)
}

pub(crate) fn take_bytes(b: &mut &[u8]) -> io::Result<Vec<u8>> {
    let n = take_u32(b)?;
    Ok(take(b, n)?.to_vec())
}

fn take_exp(b: &mut &[u8]) -> io::Result<Option<u64>> {
    Ok(match take(b, 1)?[0] {
        0 => None,
        1 => Some(u64::from_le_bytes(
            take(b, 8)?.try_into().map_err(|_| corrupt("expiry"))?,
        )),
        _ => return Err(corrupt("bad expiry flag")),
    })
}

enum Entry {
    Str(String, Vec<u8>, Option<u64>),
    List(String, Vec<Vec<u8>>, Option<u64>),
    Zset(String, Vec<(Vec<u8>, f64)>, Option<u64>),
    Hash(String, Vec<(Vec<u8>, Vec<u8>)>, Option<u64>),
    Del(String),
    Flush,
}

fn decode(payload: &[u8]) -> io::Result<Entry> {
    let mut b = payload;
    let tag = *take(&mut b, 1)?
        .first()
        .ok_or_else(|| corrupt("empty record"))?;
    if tag == FLUSH {
        return if b.is_empty() {
            Ok(Entry::Flush)
        } else {
            Err(corrupt("trailing bytes after a flush"))
        };
    }
    if !matches!(tag, DEL | PUT | PUT_LIST | PUT_ZSET | PUT_HASH) {
        return Err(corrupt(&format!("unknown record tag {tag}")));
    }
    let key = String::from_utf8(take_bytes(&mut b)?).map_err(|_| corrupt("key is not utf-8"))?;
    let entry = match tag {
        DEL => Entry::Del(key),
        PUT => {
            let val = take_bytes(&mut b)?;
            Entry::Str(key, val, take_exp(&mut b)?)
        }
        _ => {
            let n = take_u32(&mut b)?;
            // Every field carries a 4-byte length, so a count beyond that cannot be honest.
            if n > b.len() / 4 {
                return Err(corrupt(
                    "a collection claims more fields than the record holds",
                ));
            }
            let mut fields = Vec::with_capacity(n);
            for _ in 0..n {
                fields.push(take_bytes(&mut b)?);
            }
            let exp = take_exp(&mut b)?;
            match tag {
                PUT_LIST => Entry::List(key, fields, exp),
                _ if fields.len() % 2 != 0 => {
                    return Err(corrupt("a pair collection has an odd number of fields"))
                }
                PUT_ZSET => {
                    let mut members = Vec::with_capacity(n / 2);
                    for pair in fields.chunks(2) {
                        let bits: [u8; 8] = pair[1]
                            .as_slice()
                            .try_into()
                            .map_err(|_| corrupt("score is not 8 bytes"))?;
                        members.push((pair[0].clone(), f64::from_bits(u64::from_le_bytes(bits))));
                    }
                    Entry::Zset(key, members, exp)
                }
                _ => Entry::Hash(
                    key,
                    fields
                        .chunks(2)
                        .map(|p| (p[0].clone(), p[1].clone()))
                        .collect(),
                    exp,
                ),
            }
        }
    };
    if b.is_empty() {
        Ok(entry)
    } else {
        Err(corrupt("trailing bytes after a record"))
    }
}

/// The open journal.
pub struct RowJournal {
    log: Log<FileWriter>,
    // Hold the lease after the log field is dropped. A separate stable lock
    // inode survives rows.log replacement and fences cooperating writers.
    _writer_lease: std::fs::File,
}

impl RowJournal {
    /// Open (or create) the journal in `dir`, replay it, and return the live rows. A damaged record is an
    /// error: a store that silently starts empty is the failure this exists to prevent.
    /// A cooperating writer must exclusively own the local directory until drop;
    /// platforms/filesystems refusing that advisory lock fail closed. No distributed fencing claim.
    pub fn open(dir: &Path) -> io::Result<(Self, Recovered)> {
        std::fs::create_dir_all(dir)?;
        // Do not delete or replace this file while a journal is active. The
        // OS releases the exclusive advisory lock on close/process exit.
        // A second open would otherwise be able to replace rows.log while
        // the original handle still acknowledges writes to the old inode.
        let writer_lease = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("rows.lock"))?;
        writer_lease.try_lock()?;
        let path = dir.join("rows.log");
        let (log, rows, seen) = Self::replay(&path)?;
        // Rewrite it smaller when it holds mostly superseded records.
        if seen > rows.len().saturating_mul(4) + 1024 {
            drop(log);
            Self::compact(&path, &rows)?;
            let (log, rows2, _) = Self::replay(&path)?;
            return Ok((
                Self {
                    log,
                    _writer_lease: writer_lease,
                },
                rows2.live(),
            ));
        }
        Ok((
            Self {
                log,
                _writer_lease: writer_lease,
            },
            rows.live(),
        ))
    }

    fn replay(path: &Path) -> io::Result<(Log<FileWriter>, Rows, usize)> {
        // Caller holds rows.lock across replay/compaction. Decode from the
        // exact same opened inode that will own the append handle. Unlike the
        // general Log recovery, the strict scanner refuses interior corruption.
        // Rows are private until the entire scan and recovery succeed.
        let (writer, reader) = FileWriter::open_append_with_reader(path)?;
        let mut rows = Rows::default();
        let mut seen = 0usize;
        let scan = scan_journal_file(path, reader, iotadb_log::MAX_LEN, |payload| {
            seen += 1;
            match decode(payload)? {
                Entry::Str(k, v, e) => {
                    rows.strings.insert(k, (v, e));
                }
                Entry::List(k, v, e) => {
                    rows.lists.insert(k, (v, e));
                }
                Entry::Zset(k, v, e) => {
                    rows.zsets.insert(k, (v, e));
                }
                Entry::Hash(k, v, e) => {
                    rows.hashes.insert(k, (v, e));
                }
                Entry::Del(k) => rows.remove(&k),
                Entry::Flush => rows.clear(),
            }
            Ok(())
        })?;
        // The verified prefix is already decoded and CRC-checked. Reuse the
        // existing trusted-offset constructor only for the tail and assert
        // that recovery and the strict scanner agree.
        let (log, report) = Log::open_at(
            writer,
            path.to_path_buf(),
            FsyncPolicy::EveryRecord,
            scan.valid_end,
        )?;
        if report.valid_bytes != scan.valid_end
            || report.bytes_dropped != scan.total - scan.valid_end
        {
            return Err(corrupt("journal changed during exclusive recovery"));
        }
        Ok((log, rows, seen))
    }

    /// Write the live rows to a fresh file and move it over the journal. The old file is replaced atomically, so a
    /// crash mid-compaction leaves the old, complete journal in place.
    fn compact(path: &PathBuf, rows: &Rows) -> io::Result<()> {
        let tmp = path.with_extension("log.compact");
        let _ = std::fs::remove_file(&tmp);
        {
            let writer = FileWriter::open_append(&tmp)?;
            // This file is private until the atomic replacement below. No append
            // in this phase is acknowledged; syncing every copied row only
            // multiplies the restart cost. A failed final sync leaves the
            // original journal as the sole authority.
            let (mut log, _r) = Log::open(writer, tmp.clone(), FsyncPolicy::Manual)?;
            let now = now_ms();
            for (k, (v, e)) in &rows.strings {
                if alive(*e, now) {
                    log.append(&encode_put(k, v, *e)).map_err(err)?;
                }
            }
            for (k, (v, e)) in &rows.lists {
                if alive(*e, now) {
                    log.append(&encode_list(k, v, *e)).map_err(err)?;
                }
            }
            for (k, (v, e)) in &rows.zsets {
                if alive(*e, now) {
                    log.append(&encode_zset(k, v, *e)).map_err(err)?;
                }
            }
            for (k, (v, e)) in &rows.hashes {
                if alive(*e, now) {
                    log.append(&encode_hash(k, v, *e)).map_err(err)?;
                }
            }
            log.sync().map_err(err)?;
        }
        std::fs::rename(&tmp, path)?;
        // The new file was fully synced before publication. Persist the
        // directory entry as well on Unix before returning the open handle.
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    }

    fn append(&mut self, rec: &[u8]) -> io::Result<()> {
        self.log.append(rec).map(|_| ()).map_err(err)
    }

    /// Record that string `key` now holds `val` (with `exp` as absolute unix ms). Durable when this returns.
    pub fn put(&mut self, key: &str, val: &[u8], exp: Option<u64>) -> io::Result<()> {
        self.append(&encode_put(key, val, exp))
    }

    /// Record that list `key` now holds `items`.
    pub fn put_list(&mut self, key: &str, items: &[Vec<u8>], exp: Option<u64>) -> io::Result<()> {
        self.append(&encode_list(key, items, exp))
    }

    /// Record that sorted set `key` now holds `members` (member, score).
    pub fn put_zset(
        &mut self,
        key: &str,
        members: &[(Vec<u8>, f64)],
        exp: Option<u64>,
    ) -> io::Result<()> {
        self.append(&encode_zset(key, members, exp))
    }

    /// Record that hash `key` now holds `pairs` (field, value).
    pub fn put_hash(
        &mut self,
        key: &str,
        pairs: &[(Vec<u8>, Vec<u8>)],
        exp: Option<u64>,
    ) -> io::Result<()> {
        self.append(&encode_hash(key, pairs, exp))
    }

    /// Record that `key` is gone from every face.
    pub fn del(&mut self, key: &str) -> io::Result<()> {
        self.append(&encode_del(key))
    }

    /// Record that every key is gone.
    pub fn flush_all(&mut self) -> io::Result<()> {
        self.append(&[FLUSH])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("rowj-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    fn keys<V>(rows: &[Row<V>]) -> Vec<&str> {
        rows.iter().map(|r| r.0.as_str()).collect()
    }

    #[test]
    fn records_round_trip_and_garbage_is_refused() {
        let Entry::Str(k, v, e) = decode(&encode_put("k", b"v", Some(5))).unwrap() else {
            panic!()
        };
        assert_eq!((k.as_str(), v.as_slice(), e), ("k", &b"v"[..], Some(5)));
        assert!(matches!(decode(&encode_del("k")).unwrap(), Entry::Del(k) if k == "k"));
        assert!(matches!(decode(&[FLUSH]).unwrap(), Entry::Flush));
        let Entry::List(_, items, e) =
            decode(&encode_list("l", &[b"a".to_vec(), b"".to_vec()], None)).unwrap()
        else {
            panic!()
        };
        assert_eq!((items, e), (vec![b"a".to_vec(), Vec::new()], None));
        let Entry::Zset(_, m, _) = decode(&encode_zset(
            "z",
            &[(b"x".to_vec(), -1.5), (b"y".to_vec(), f64::INFINITY)],
            Some(9),
        ))
        .unwrap() else {
            panic!()
        };
        assert_eq!(
            m,
            vec![(b"x".to_vec(), -1.5), (b"y".to_vec(), f64::INFINITY)]
        );
        let Entry::Hash(_, p, _) =
            decode(&encode_hash("h", &[(b"f".to_vec(), b"v".to_vec())], None)).unwrap()
        else {
            panic!()
        };
        assert_eq!(p, vec![(b"f".to_vec(), b"v".to_vec())]);
        let odd = encode_multi(PUT_HASH, "h", &[b"only-a-field"], None);
        let short_score = encode_multi(PUT_ZSET, "z", &[b"m", b"123"], None);
        let huge_count = {
            let mut b = vec![PUT_LIST];
            push_bytes(&mut b, b"l");
            b.extend_from_slice(&u32::MAX.to_le_bytes());
            b
        };
        for bad in [
            &[][..],
            &[9],
            &[PUT],
            &[PUT, 5, 0, 0, 0, b'a'],
            &[DEL, 1, 0, 0, 0, b'a', b'x'],
            &[FLUSH, 0],
            &odd,
            &short_score,
            &huge_count,
        ] {
            assert!(decode(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn replay_applies_the_last_state_and_drops_deleted_and_expired_keys() {
        let dir = scratch("replay");
        {
            let (mut j, rows) = RowJournal::open(&dir).unwrap();
            assert_eq!(rows, Recovered::default());
            j.put("a", b"1", None).unwrap();
            j.put("a", b"2", None).unwrap();
            j.put("gone", b"x", None).unwrap();
            j.del("gone").unwrap();
            j.put("old", b"x", Some(1)).unwrap(); // expired long ago
            j.put("later", b"y", Some(now_ms() + 60_000)).unwrap();
        }
        let (_j, rows) = RowJournal::open(&dir).unwrap();
        assert_eq!(keys(&rows.strings), ["a", "later"]);
        assert_eq!(rows.strings[0].1, b"2");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_face_replays_to_its_last_state_and_a_delete_clears_the_key_everywhere() {
        let dir = scratch("faces");
        {
            let (mut j, _) = RowJournal::open(&dir).unwrap();
            j.put_list("q", &[b"1".to_vec()], None).unwrap();
            j.put_list("q", &[b"1".to_vec(), b"2".to_vec()], None)
                .unwrap();
            j.put_zset("z", &[(b"m".to_vec(), 2.5)], None).unwrap();
            j.put_hash("h", &[(b"f".to_vec(), b"v".to_vec())], None)
                .unwrap();
            j.put_hash("h2", &[(b"f".to_vec(), b"v".to_vec())], Some(1))
                .unwrap(); // expired
            j.put_list("dead", &[b"x".to_vec()], None).unwrap();
            j.del("dead").unwrap();
        }
        let (_j, rows) = RowJournal::open(&dir).unwrap();
        assert_eq!(
            rows.lists,
            vec![("q".to_string(), vec![b"1".to_vec(), b"2".to_vec()], None)]
        );
        assert_eq!(
            rows.zsets,
            vec![("z".to_string(), vec![(b"m".to_vec(), 2.5)], None)]
        );
        assert_eq!(keys(&rows.hashes), ["h"]);
        assert!(rows.strings.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_flush_clears_everything_before_it_but_not_what_follows() {
        let dir = scratch("flush");
        {
            let (mut j, _) = RowJournal::open(&dir).unwrap();
            j.put("a", b"1", None).unwrap();
            j.put_list("l", &[b"1".to_vec()], None).unwrap();
            j.flush_all().unwrap();
            j.put("b", b"2", None).unwrap();
        }
        let (_j, rows) = RowJournal::open(&dir).unwrap();
        assert_eq!(keys(&rows.strings), ["b"]);
        assert!(rows.lists.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_damaged_record_is_an_error_not_an_empty_store() {
        let dir = scratch("damaged");
        {
            let (mut j, _) = RowJournal::open(&dir).unwrap();
            // A well-framed record whose payload is not one of ours.
            j.log.append(&[77, 1, 2, 3]).unwrap();
        }
        assert!(RowJournal::open(&dir).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn row_journal_refuses_damage_in_the_middle_and_leaves_the_file_alone() {
        let dir = scratch("midfile");
        {
            let (mut j, _) = RowJournal::open(&dir).unwrap();
            for i in 0..4 {
                j.put(&format!("k{i}"), b"value", None).unwrap();
            }
        }
        let path = dir.join("rows.log");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[12] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        assert!(
            RowJournal::open(&dir).is_err(),
            "a flipped byte in the first record must not open as a store missing the rest"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "and must not truncate the file"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compaction_keeps_the_live_rows_of_every_face_and_shrinks_the_file() {
        let dir = scratch("compact");
        {
            let (mut j, _) = RowJournal::open(&dir).unwrap();
            for i in 0..1300 {
                j.put("hot", format!("v{i}").as_bytes(), None).unwrap();
            }
            j.put("keep", b"k", None).unwrap();
            j.put_list("l", &[b"a".to_vec()], None).unwrap();
            j.put_zset("z", &[(b"m".to_vec(), 1.0)], None).unwrap();
            j.put_hash("h", &[(b"f".to_vec(), b"v".to_vec())], None)
                .unwrap();
        }
        let before = std::fs::metadata(dir.join("rows.log")).unwrap().len();
        let (_j, rows) = RowJournal::open(&dir).unwrap(); // 1304 records for 5 live rows: compacts
        let after = std::fs::metadata(dir.join("rows.log")).unwrap().len();
        assert!(after < before / 10, "{before} -> {after}");
        assert_eq!(
            rows.strings
                .iter()
                .map(|r| (r.0.as_str(), r.1.as_slice()))
                .collect::<Vec<_>>(),
            [("hot", &b"v1299"[..]), ("keep", &b"k"[..])]
        );
        assert_eq!(
            (rows.lists.len(), rows.zsets.len(), rows.hashes.len()),
            (1, 1, 1)
        );
        // And it survives a second open (the compacted file replays to the same thing).
        drop(_j);
        let (_j2, again) = RowJournal::open(&dir).unwrap();
        assert_eq!(again, rows);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn abandoned_compaction_temp_never_replaces_acknowledged_rows() {
        let dir = scratch("abandoned-compact");
        {
            let (mut j, _) = RowJournal::open(&dir).unwrap();
            for i in 0..1300 {
                j.put("hot", format!("v{i}").as_bytes(), None).unwrap();
            }
            j.put("protected", b"exact-value", None).unwrap();
            j.put_list("list", &[b"one".to_vec(), b"two".to_vec()], None)
                .unwrap();
        }
        // Crash-like residue in the unpublished temporary file must be
        // ignored. The old journal remains authoritative until rename.
        std::fs::write(dir.join("rows.log.compact"), b"incomplete temp").unwrap();
        let (_j, got) = RowJournal::open(&dir).unwrap();
        assert_eq!(
            got.strings
                .iter()
                .map(|r| (r.0.as_str(), r.1.as_slice()))
                .collect::<Vec<_>>(),
            [("hot", &b"v1299"[..]), ("protected", &b"exact-value"[..])]
        );
        assert_eq!(got.lists[0].1, [b"one".to_vec(), b"two".to_vec()]);
        assert!(!dir.join("rows.log.compact").exists());
        drop(_j);
        let (_again, second) = RowJournal::open(&dir).unwrap();
        assert_eq!(got, second);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn active_writer_fences_second_open_until_the_first_stops() {
        let dir = scratch("writer-fence");
        let (mut first, _) = RowJournal::open(&dir).unwrap();
        for i in 0..1300 {
            first.put("hot", format!("v{i}").as_bytes(), None).unwrap();
        }
        // A second writer could compact/rename while first still owns the
        // old inode. The second handle must be refused, not ack lost rows.
        assert!(
            RowJournal::open(&dir).is_err(),
            "second active writer admitted"
        );
        first.put("after-refusal", b"durable", None).unwrap();
        drop(first);
        let (second, recovered) = RowJournal::open(&dir).unwrap();
        assert_eq!(
            recovered
                .strings
                .iter()
                .map(|r| (r.0.as_str(), r.1.as_slice()))
                .collect::<Vec<_>>(),
            [("after-refusal", &b"durable"[..]), ("hot", &b"v1299"[..])]
        );
        drop(second);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn strict_single_pass_preserves_all_tail_and_corruption_outcomes() {
        use std::io::Write;
        let dir = scratch("single-pass-strict");
        let path = dir.join("rows.log");
        std::fs::create_dir_all(&dir).unwrap();
        let first = iotadb_log::build_record(0, &encode_put("one", b"first", None)).encode();
        let second =
            iotadb_log::build_record(first.len() as u64, &encode_put("two", b"second", None))
                .encode();
        for cut in 0..second.len() {
            let mut file = std::fs::File::create(&path).unwrap();
            file.write_all(&first).unwrap();
            file.write_all(&second[..cut]).unwrap();
            drop(file);
            let (j, recovered) = RowJournal::open(&dir).unwrap();
            assert_eq!(
                recovered.strings,
                vec![("one".into(), b"first".to_vec(), None)]
            );
            assert_eq!(std::fs::metadata(&path).unwrap().len(), first.len() as u64);
            drop(j);
        }
        // A checksum-failing final frame has the longstanding torn-tail
        // semantics. A checksum-failing frame with later data is damage.
        let mut bad_second = second.clone();
        *bad_second.last_mut().unwrap() ^= 1;
        for tail in [vec![], vec![0x02, 0x00, 0x00, 0x01]] {
            let bytes = [first.as_slice(), bad_second.as_slice(), tail.as_slice()].concat();
            std::fs::write(&path, &bytes).unwrap();
            if tail.is_empty() {
                let (j, r) = RowJournal::open(&dir).unwrap();
                assert_eq!(r.strings.len(), 1);
                drop(j);
                assert_eq!(std::fs::read(&path).unwrap(), first);
            } else {
                assert!(RowJournal::open(&dir).is_err());
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
            }
        }
        let mut zero_tail = vec![0; 131072];
        for corrupt in [false, true] {
            if corrupt {
                *zero_tail.last_mut().unwrap() = 1;
            }
            let bytes = [first.as_slice(), zero_tail.as_slice()].concat();
            std::fs::write(&path, &bytes).unwrap();
            if corrupt {
                assert!(RowJournal::open(&dir).is_err());
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
            } else {
                let (j, r) = RowJournal::open(&dir).unwrap();
                assert_eq!(r.strings.len(), 1);
                drop(j);
                assert_eq!(std::fs::read(&path).unwrap(), first);
            }
        }
        let unknown = iotadb_log::build_record(first.len() as u64, &[255]).encode();
        let bogus_len = [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0];
        for invalid in [&unknown[..], &bogus_len[..], &[0, 0, 0, 0, 0, 0, 0, 1][..]] {
            let bytes = [first.as_slice(), invalid, &[0xff, 0x23][..]].concat();
            std::fs::write(&path, &bytes).unwrap();
            assert!(RowJournal::open(&dir).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
