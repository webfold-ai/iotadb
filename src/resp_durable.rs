//! The row (string) face's write-ahead journal: what makes the RESP server survive a restart.
//!
//! Every acknowledged mutation of a string key (`SET`, `GETDEL`, `INCR*`, `DEL`, `EXPIRE`, `FLUSHALL`) is appended
//! to a `sangdb-log` file (CRC-framed, fsync before the reply, a torn tail is dropped on open) while the command
//! still holds the table locks, so the journal's order is the mutation order. Opening a journal replays it into the
//! table. Expiry is stored as an absolute wall-clock time (`Instant` cannot be persisted), so a key that expired
//! while the server was down is gone after the restart, not resurrected.
//!
//! The record is the key's resulting STATE (`Put` with the value and expiry, or `Del`), not the command, so replay
//! needs no knowledge of command semantics and an unknown or damaged record is an error, never a guess.
//!
//! Scope, stated plainly: only the string face is journaled. Lists, sorted sets and hashes are still RAM-only.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sangdb_log::{FileWriter, FsyncPolicy, Log};

const PUT: u8 = 1;
const DEL: u8 = 2;
const FLUSH: u8 = 3;

/// A row recovered at open: key, value, absolute expiry in unix milliseconds.
pub type Recovered = Vec<(String, Vec<u8>, Option<u64>)>;

fn err(e: impl std::fmt::Debug) -> io::Error {
    io::Error::other(format!("{e:?}"))
}

fn corrupt(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("row journal: {msg}"))
}

/// Wall-clock now, unix milliseconds.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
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

fn encode_put(key: &str, val: &[u8], exp: Option<u64>) -> Vec<u8> {
    let mut b = Vec::with_capacity(1 + 4 + key.len() + 4 + val.len() + 9);
    b.push(PUT);
    b.extend_from_slice(&(key.len() as u32).to_le_bytes());
    b.extend_from_slice(key.as_bytes());
    b.extend_from_slice(&(val.len() as u32).to_le_bytes());
    b.extend_from_slice(val);
    match exp {
        Some(ms) => {
            b.push(1);
            b.extend_from_slice(&ms.to_le_bytes());
        }
        None => b.push(0),
    }
    b
}

fn encode_del(key: &str) -> Vec<u8> {
    let mut b = vec![DEL];
    b.extend_from_slice(&(key.len() as u32).to_le_bytes());
    b.extend_from_slice(key.as_bytes());
    b
}

fn take<'a>(b: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    if b.len() < n {
        return Err(corrupt("a record is shorter than its own lengths say"));
    }
    let (head, rest) = b.split_at(n);
    *b = rest;
    Ok(head)
}

fn take_u32(b: &mut &[u8]) -> io::Result<usize> {
    Ok(u32::from_le_bytes(take(b, 4)?.try_into().map_err(|_| corrupt("length"))?) as usize)
}

enum Entry {
    Put(String, Vec<u8>, Option<u64>),
    Del(String),
    Flush,
}

fn decode(payload: &[u8]) -> io::Result<Entry> {
    let mut b = payload;
    let tag = *take(&mut b, 1)?.first().ok_or_else(|| corrupt("empty record"))?;
    match tag {
        FLUSH => Ok(Entry::Flush),
        DEL | PUT => {
            let n = take_u32(&mut b)?;
            let key = String::from_utf8(take(&mut b, n)?.to_vec()).map_err(|_| corrupt("key is not utf-8"))?;
            if tag == DEL {
                return if b.is_empty() { Ok(Entry::Del(key)) } else { Err(corrupt("trailing bytes after a delete")) };
            }
            let n = take_u32(&mut b)?;
            let val = take(&mut b, n)?.to_vec();
            let exp = match take(&mut b, 1)?[0] {
                0 => None,
                1 => Some(u64::from_le_bytes(take(&mut b, 8)?.try_into().map_err(|_| corrupt("expiry"))?)),
                _ => return Err(corrupt("bad expiry flag")),
            };
            if !b.is_empty() {
                return Err(corrupt("trailing bytes after a put"));
            }
            Ok(Entry::Put(key, val, exp))
        }
        other => Err(corrupt(&format!("unknown record tag {other}"))),
    }
}

/// The open journal.
pub struct RowJournal {
    log: Log<FileWriter>,
}

impl RowJournal {
    /// Open (or create) the journal in `dir`, replay it, and return the live rows. A damaged record is an
    /// error: a store that silently starts empty is the failure this exists to prevent.
    pub fn open(dir: &Path) -> io::Result<(Self, Recovered)> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("rows.log");
        let (log, rows, seen) = Self::replay(&path)?;
        // Rewrite it smaller when it holds mostly superseded records.
        if seen > rows.len().saturating_mul(4) + 1024 {
            drop(log);
            Self::compact(&path, &rows)?;
            let (log, rows2, _) = Self::replay(&path)?;
            return Ok((Self { log }, Self::live(rows2)));
        }
        Ok((Self { log }, Self::live(rows)))
    }

    fn replay(path: &Path) -> io::Result<(Log<FileWriter>, BTreeMap<String, (Vec<u8>, Option<u64>)>, usize)> {
        let writer = FileWriter::open_append(path)?;
        let (log, _report) = Log::open(writer, path.to_path_buf(), FsyncPolicy::EveryRecord)?;
        let mut rows: BTreeMap<String, (Vec<u8>, Option<u64>)> = BTreeMap::new();
        let mut seen = 0usize;
        for rec in log.read_from(0) {
            let rec = rec.map_err(err)?;
            seen += 1;
            match decode(&rec.payload)? {
                Entry::Put(k, v, e) => {
                    rows.insert(k, (v, e));
                }
                Entry::Del(k) => {
                    rows.remove(&k);
                }
                Entry::Flush => rows.clear(),
            }
        }
        Ok((log, rows, seen))
    }

    /// Rows that have not expired, as the table wants them.
    fn live(rows: BTreeMap<String, (Vec<u8>, Option<u64>)>) -> Recovered {
        let now = now_ms();
        rows.into_iter().filter(|(_, (_, e))| e.map_or(true, |ms| ms > now)).map(|(k, (v, e))| (k, v, e)).collect()
    }

    /// Write the live rows to a fresh file and move it over the journal. The old file is replaced atomically, so a
    /// crash mid-compaction leaves the old, complete journal in place.
    fn compact(path: &PathBuf, rows: &BTreeMap<String, (Vec<u8>, Option<u64>)>) -> io::Result<()> {
        let tmp = path.with_extension("log.compact");
        let _ = std::fs::remove_file(&tmp);
        {
            let writer = FileWriter::open_append(&tmp)?;
            let (mut log, _r) = Log::open(writer, tmp.clone(), FsyncPolicy::EveryRecord)?;
            let now = now_ms();
            for (k, (v, e)) in rows {
                if e.map_or(true, |ms| ms > now) {
                    log.append(&encode_put(k, v, *e)).map_err(err)?;
                }
            }
            log.sync().map_err(err)?;
        }
        std::fs::rename(&tmp, path)
    }

    /// Record that `key` now holds `val` (with `exp` as absolute unix ms). Durable when this returns.
    pub fn put(&mut self, key: &str, val: &[u8], exp: Option<u64>) -> io::Result<()> {
        self.log.append(&encode_put(key, val, exp)).map(|_| ()).map_err(err)
    }

    /// Record that `key` is gone.
    pub fn del(&mut self, key: &str) -> io::Result<()> {
        self.log.append(&encode_del(key)).map(|_| ()).map_err(err)
    }

    /// Record that every string key is gone.
    pub fn flush_all(&mut self) -> io::Result<()> {
        self.log.append(&[FLUSH]).map(|_| ()).map_err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(".test-data").join(format!("rowj-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn records_round_trip_and_garbage_is_refused() {
        let Entry::Put(k, v, e) = decode(&encode_put("k", b"v", Some(5))).unwrap() else { panic!() };
        assert_eq!((k.as_str(), v.as_slice(), e), ("k", &b"v"[..], Some(5)));
        assert!(matches!(decode(&encode_del("k")).unwrap(), Entry::Del(k) if k == "k"));
        assert!(matches!(decode(&[FLUSH]).unwrap(), Entry::Flush));
        for bad in [&[][..], &[9], &[PUT], &[PUT, 5, 0, 0, 0, b'a'], &[DEL, 1, 0, 0, 0, b'a', b'x']] {
            assert!(decode(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn replay_applies_the_last_state_and_drops_deleted_and_expired_keys() {
        let dir = scratch("replay");
        {
            let (mut j, rows) = RowJournal::open(&dir).unwrap();
            assert!(rows.is_empty());
            j.put("a", b"1", None).unwrap();
            j.put("a", b"2", None).unwrap();
            j.put("gone", b"x", None).unwrap();
            j.del("gone").unwrap();
            j.put("old", b"x", Some(1)).unwrap(); // expired long ago
            j.put("later", b"y", Some(now_ms() + 60_000)).unwrap();
        }
        let (_j, rows) = RowJournal::open(&dir).unwrap();
        let keys: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(keys, ["a", "later"]);
        assert_eq!(rows[0].1, b"2");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_flush_clears_everything_before_it_but_not_what_follows() {
        let dir = scratch("flush");
        {
            let (mut j, _) = RowJournal::open(&dir).unwrap();
            j.put("a", b"1", None).unwrap();
            j.flush_all().unwrap();
            j.put("b", b"2", None).unwrap();
        }
        let (_j, rows) = RowJournal::open(&dir).unwrap();
        assert_eq!(rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["b"]);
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
    fn compaction_keeps_the_live_rows_and_shrinks_the_file() {
        let dir = scratch("compact");
        {
            let (mut j, _) = RowJournal::open(&dir).unwrap();
            for i in 0..1300 {
                j.put("hot", format!("v{i}").as_bytes(), None).unwrap();
            }
            j.put("keep", b"k", None).unwrap();
        }
        let before = std::fs::metadata(dir.join("rows.log")).unwrap().len();
        let (_j, rows) = RowJournal::open(&dir).unwrap(); // 1301 records for 2 live rows: compacts
        let after = std::fs::metadata(dir.join("rows.log")).unwrap().len();
        assert!(after < before / 10, "{before} -> {after}");
        assert_eq!(rows.iter().map(|r| (r.0.as_str(), r.1.as_slice())).collect::<Vec<_>>(), [("hot", &b"v1299"[..]), ("keep", &b"k"[..])]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
