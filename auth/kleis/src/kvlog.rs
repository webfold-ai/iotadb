//! The iotadb `.kvlog` AOF, in Rust — byte-identical to `Iotadb.lean §3` (`kvSet`/`kvDel`/`kvReplay`):
//! `S\t{key}\t{value}\n` (set, last-write-wins) | `D\t{key}\n` (delete), replayed into a map on open.
//! So `reference-cli db kv get` reads a kleis collection and vice versa. This is the one storage primitive the
//! whole credential plane — keys, permissions, ratelimits — sits on; the faces differ only in the key
//! namespace.
//!
//! **Durability contract (this is a credential store, so it is strict by default):**
//!   * every append is `write` + `sync_data` before the call returns — a `set`/`del` that returned
//!     `Ok` survives power loss; one that returned `Err` is not in the in-memory map either, and a
//!     partially written record is truncated back out (or the log is *poisoned* and refuses all
//!     further writes, because after a failed `fsync` the kernel's view of the file is unknowable);
//!   * the first creation of the data directory and of the log file `fsync`s the parent directory
//!     entries, so a fresh store does not vanish at the first crash;
//!   * [`Kvlog::open`] **refuses** any corrupt record, any unknown record type, any malformed `S`/`D`
//!     record and any torn (unterminated) tail, with a typed [`KvlogError`] naming the file and the
//!     byte offset. Nothing is skipped silently — silently skipping a malformed `S` record can
//!     resurrect an older value (e.g. an un-revoked key);
//!   * [`Kvlog::open_repairing`] is the explicit repair path. It may truncate ONLY a torn final
//!     record (bytes after the last `\n`); corruption anywhere before that is still a hard error. It
//!     writes `<log>.repair-report` beside the log first (fsync'd), then truncates, and returns what
//!     it dropped.
//!   * keys may not contain `\t`/`\n` and values may not contain `\n` (they would forge or split
//!     records); such a `set` is rejected with `InvalidInput` rather than written.
//!
//! A `Kvlog` takes no inter-process lock by itself (several collections share one directory);
//! [`crate::CredentialStore`] holds the single-writer `<dir>/LOCK` for all of them. A caller that
//! opens raw `Kvlog`s on a shared directory should hold a [`crate::lock::DirLock`] too.

use crate::sha256;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Upper bound on one record (key + value + framing). Larger records are refused on write and treated
/// as corruption on replay, so a hostile or damaged file cannot drive an unbounded allocation.
pub const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;

/// What is wrong with a record that is not a torn tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Corruption {
    /// The record is not valid UTF-8.
    InvalidUtf8,
    /// The record type is neither `S` nor `D` (carries a printable, truncated copy of the tag).
    UnknownRecord(String),
    /// An `S` record without `key` and `value` fields.
    MalformedSet,
    /// A `D` record that is not exactly `D\t{key}`.
    MalformedDelete,
    /// The record is longer than [`MAX_RECORD_BYTES`].
    RecordTooLarge,
}

impl fmt::Display for Corruption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Corruption::InvalidUtf8 => write!(f, "record is not valid UTF-8"),
            Corruption::UnknownRecord(t) => write!(f, "unknown record type {t:?}"),
            Corruption::MalformedSet => write!(f, "malformed set record"),
            Corruption::MalformedDelete => write!(f, "malformed delete record"),
            Corruption::RecordTooLarge => write!(f, "record exceeds {MAX_RECORD_BYTES} bytes"),
        }
    }
}

/// Typed failure of opening or writing a `.kvlog`. Every variant that is about file content names the
/// file and the byte offset of the offending record.
#[derive(Debug)]
pub enum KvlogError {
    /// An I/O failure (path attached).
    Io { path: PathBuf, source: io::Error },
    /// A complete (newline-terminated) record that does not parse — never repaired automatically.
    Corrupt {
        path: PathBuf,
        offset: u64,
        kind: Corruption,
    },
    /// Bytes after the last `\n`: an append that did not finish. Only [`Kvlog::open_repairing`]
    /// removes it.
    TornTail {
        path: PathBuf,
        offset: u64,
        len: u64,
    },
    /// A previous write or `fsync` failed; the log refuses further writes until it is reopened.
    Poisoned { path: PathBuf },
}

impl fmt::Display for KvlogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KvlogError::Io { path, source } => write!(f, "kvlog {}: {source}", path.display()),
            KvlogError::Corrupt { path, offset, kind } => write!(
                f,
                "kvlog {}: corrupt record at byte offset {offset}: {kind}; refusing to open \
                 (restore from a known-good backup; open_repairing never repairs mid-file corruption)",
                path.display()
            ),
            KvlogError::TornTail { path, offset, len } => write!(
                f,
                "kvlog {}: torn final record at byte offset {offset} ({len} trailing bytes without a \
                 terminating newline); refusing to open (open_repairing may truncate it)",
                path.display()
            ),
            KvlogError::Poisoned { path } => write!(
                f,
                "kvlog {}: a previous write/fsync failed; the log is poisoned and must be reopened",
                path.display()
            ),
        }
    }
}

impl std::error::Error for KvlogError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            KvlogError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<KvlogError> for io::Error {
    fn from(e: KvlogError) -> io::Error {
        let kind = match &e {
            KvlogError::Io { source, .. } => source.kind(),
            KvlogError::Corrupt { .. } | KvlogError::TornTail { .. } => io::ErrorKind::InvalidData,
            KvlogError::Poisoned { .. } => io::ErrorKind::Other,
        };
        io::Error::new(kind, e)
    }
}

/// What [`Kvlog::open_repairing`] dropped.
#[derive(Clone)]
pub struct RepairReport {
    /// The log that was repaired.
    pub log: PathBuf,
    /// The `.repair-report` file written beside it.
    pub report_path: PathBuf,
    /// Byte offset the log was truncated to (start of the dropped torn record).
    pub offset: u64,
    /// The dropped bytes themselves (kept in memory only: they may contain credential material).
    pub dropped: Vec<u8>,
    /// `sha256` of the dropped bytes, hex (this, not the bytes, is what the report file records).
    pub dropped_sha256: String,
}

impl fmt::Debug for RepairReport {
    // Redacting: `dropped` can hold hashes/sealed values; Debug shows only its length and digest.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RepairReport")
            .field("log", &self.log)
            .field("report_path", &self.report_path)
            .field("offset", &self.offset)
            .field("dropped_len", &self.dropped.len())
            .field("dropped_sha256", &self.dropped_sha256)
            .finish()
    }
}

/// A permission tightening performed on open (existing deployments created their files `0644`/`0755`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermFix {
    pub path: PathBuf,
    /// Mode before (permission bits only).
    pub from: u32,
    /// Mode after.
    pub to: u32,
}

/// Make sure `path` grants nothing to group/other: if it does, `chmod` it down to `want`
/// (`0600` file / `0700` directory) and say so. Fails closed: if the mode cannot be tightened (not the
/// owner, read-only mount) or still is not tight afterwards, that is an error — a credential store
/// whose files other users can read must not start. A no-op on non-unix platforms.
///
/// # Errors
/// Any I/O failure, or the mode still being loose after the `chmod`.
pub(crate) fn tighten(path: &Path, want: u32) -> io::Result<Option<PermFix>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)?.permissions().mode() & 0o7777;
        if mode & 0o077 == 0 {
            return Ok(None);
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(want))?;
        let after = std::fs::metadata(path)?.permissions().mode() & 0o7777;
        if after & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("could not tighten {} (mode {after:o}); refusing to run with group/other access", path.display()),
            ));
        }
        Ok(Some(PermFix {
            path: path.to_path_buf(),
            from: mode,
            to: after,
        }))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, want);
        Ok(None)
    }
}

#[cfg(test)]
thread_local! {
    /// Crash injection for tests: the number of `apply`/`append` calls still allowed on this thread.
    /// When it reaches zero every further append fails *before* writing anything, as if the process
    /// had died at that point. `None` = no injection.
    pub(crate) static CRASH_AFTER: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// One mutation in a [`Kvlog::apply`] batch.
#[derive(Debug, Clone, Copy)]
pub enum Op<'a> {
    Set(&'a str, &'a str),
    Del(&'a str),
}

thread_local! {
    static DIR_SYNCS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Number of directory `fsync`s performed on the calling thread (test hook for the
/// directory-entry-durability contract).
#[doc(hidden)]
#[must_use]
pub fn dir_sync_count() -> u64 {
    DIR_SYNCS.with(std::cell::Cell::get)
}

/// `fsync` a directory so a freshly created entry in it is durable. A no-op on platforms where a
/// directory cannot be opened as a file (non-unix).
///
/// # Errors
/// Any I/O failure of the open or the sync.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let d = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        File::open(d)?.sync_all()?;
        DIR_SYNCS.with(|c| c.set(c.get() + 1));
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

/// `create_dir_all` that makes every directory it created durable (each new directory and its
/// parent are `fsync`ed) and creates them `0700` on unix.
///
/// # Errors
/// Any I/O failure.
pub fn create_dir_all_durable(dir: &Path) -> io::Result<()> {
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cur = dir;
    while !cur.as_os_str().is_empty() && !cur.exists() {
        missing.push(cur.to_path_buf());
        match cur.parent() {
            Some(p) => cur = p,
            None => break,
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let mut b = DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)?;
    for d in missing.iter().rev() {
        sync_dir(d)?;
        if let Some(p) = d.parent() {
            sync_dir(p)?;
        }
    }
    Ok(())
}

/// Open options for a log/secret file: create, `0600` on unix.
pub(crate) fn private_open(append: bool) -> OpenOptions {
    let mut o = OpenOptions::new();
    o.create(true);
    if append {
        o.append(true);
    } else {
        o.write(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}

fn printable_tag(s: &str) -> String {
    s.chars().take(16).flat_map(char::escape_debug).collect()
}

fn parse_record(line: &str, map: &mut BTreeMap<String, String>) -> Result<(), Corruption> {
    // splitn(3): a value may itself contain tabs — it is everything after the second tab.
    let mut f = line.splitn(3, '\t');
    match f.next() {
        Some("S") => match (f.next(), f.next()) {
            (Some(k), Some(v)) => {
                map.insert(k.to_string(), v.to_string());
                Ok(())
            }
            _ => Err(Corruption::MalformedSet),
        },
        Some("D") => match (f.next(), f.next()) {
            (Some(k), None) => {
                map.remove(k);
                Ok(())
            }
            _ => Err(Corruption::MalformedDelete),
        },
        other => Err(Corruption::UnknownRecord(printable_tag(
            other.unwrap_or(""),
        ))),
    }
}

struct Scan {
    map: BTreeMap<String, String>,
    good_len: u64,
    /// `(offset, len)` of an unterminated final fragment.
    torn: Option<(u64, u64)>,
}

fn scan(path: &Path, bytes: &[u8]) -> Result<Scan, KvlogError> {
    let mut map = BTreeMap::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let rest = &bytes[pos..];
        let Some(nl) = rest.iter().position(|b| *b == b'\n') else {
            return Ok(Scan {
                map,
                good_len: pos as u64,
                torn: Some((pos as u64, rest.len() as u64)),
            });
        };
        let corrupt = |kind| KvlogError::Corrupt {
            path: path.to_path_buf(),
            offset: pos as u64,
            kind,
        };
        let line = &rest[..nl];
        if line.len() > MAX_RECORD_BYTES {
            return Err(corrupt(Corruption::RecordTooLarge));
        }
        let line = std::str::from_utf8(line).map_err(|_| corrupt(Corruption::InvalidUtf8))?;
        parse_record(line, &mut map).map_err(corrupt)?;
        pos += nl + 1;
    }
    Ok(Scan {
        map,
        good_len: bytes.len() as u64,
        torn: None,
    })
}

fn check_key(k: &str) -> io::Result<()> {
    if k.contains(['\t', '\n']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "kvlog key may not contain a tab or newline",
        ));
    }
    Ok(())
}

fn check_value(v: &str) -> io::Result<()> {
    if v.contains('\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "kvlog value may not contain a newline",
        ));
    }
    Ok(())
}

/// One append-only collection (`<dir>/<coll>.kvlog`) replayed into an in-memory map.
pub struct Kvlog {
    map: BTreeMap<String, String>,
    handle: File,
    path: PathBuf,
    /// Length of the durable, well-formed prefix (== file length while healthy).
    len: u64,
    poisoned: bool,
    syncs: u64,
    perm_fixes: Vec<PermFix>,
}

impl Kvlog {
    /// Open `<dir>/<coll>.kvlog` **strictly**, replaying every record into the map. Any corrupt or
    /// unknown record, and any torn tail, is refused with a [`KvlogError`] naming the file and offset.
    ///
    /// # Errors
    /// [`KvlogError::Corrupt`], [`KvlogError::TornTail`], or [`KvlogError::Io`].
    pub fn open(dir: &Path, coll: &str) -> Result<Self, KvlogError> {
        Self::open_inner(dir, coll, false).map(|(l, _)| l)
    }

    /// Like [`Self::open`] but, if (and only if) the log ends in a torn final record, truncate that
    /// record away. Writes `<log>.repair-report` first and returns what was dropped (`None` if the
    /// log was intact). Corruption anywhere else is still refused.
    ///
    /// # Errors
    /// As [`Self::open`], minus the torn-tail case.
    pub fn open_repairing(
        dir: &Path,
        coll: &str,
    ) -> Result<(Self, Option<RepairReport>), KvlogError> {
        Self::open_inner(dir, coll, true)
    }

    fn open_inner(
        dir: &Path,
        coll: &str,
        repair: bool,
    ) -> Result<(Self, Option<RepairReport>), KvlogError> {
        let path: PathBuf = dir.join(format!("{coll}.kvlog"));
        let io_err = |source| KvlogError::Io {
            path: path.clone(),
            source,
        };
        create_dir_all_durable(dir).map_err(io_err)?;
        let mut perm_fixes: Vec<PermFix> = Vec::new();
        perm_fixes.extend(tighten(dir, 0o700).map_err(io_err)?);
        let existed = path.exists();
        if existed {
            perm_fixes.extend(tighten(&path, 0o600).map_err(io_err)?);
        }
        let mut bytes = Vec::new();
        if existed {
            File::open(&path)
                .and_then(|mut f| f.read_to_end(&mut bytes))
                .map_err(io_err)?;
        }
        let scanned = scan(&path, &bytes)?;
        let mut report = None;
        if let Some((offset, len)) = scanned.torn {
            if !repair {
                return Err(KvlogError::TornTail { path, offset, len });
            }
            let dropped = bytes[offset as usize..].to_vec();
            report = Some(Self::repair_tail(&path, offset, dropped).map_err(io_err)?);
        }
        let handle = private_open(true).open(&path).map_err(io_err)?;
        if !existed {
            // A brand-new log: make the file and its directory entry durable now, not at first append.
            handle.sync_all().map_err(io_err)?;
            sync_dir(dir).map_err(io_err)?;
        }
        Ok((
            Self {
                map: scanned.map,
                handle,
                path,
                len: scanned.good_len,
                poisoned: false,
                syncs: 0,
                perm_fixes,
            },
            report,
        ))
    }

    fn repair_tail(path: &Path, offset: u64, dropped: Vec<u8>) -> io::Result<RepairReport> {
        let mut name = path.as_os_str().to_os_string();
        name.push(".repair-report");
        let report_path = PathBuf::from(name);
        let digest = sha256::sha256_hex(&dropped);
        let text = format!(
            "kleis-repair-report v1\nlog: {}\ntruncated_at_offset: {offset}\ndropped_bytes: {}\n\
             dropped_sha256: {digest}\nreason: torn final record (no terminating newline)\n---\n",
            path.display(),
            dropped.len()
        );
        // Report first (durably), then truncate: a crash in between leaves the report and a still-torn
        // log, which the next repair simply reports again.
        {
            let mut r = private_open(true).open(&report_path)?;
            r.write_all(text.as_bytes())?;
            r.sync_all()?;
        }
        if let Some(parent) = path.parent() {
            sync_dir(parent)?;
        }
        {
            let f = OpenOptions::new().write(true).open(path)?;
            f.set_len(offset)?;
            f.sync_all()?;
        }
        Ok(RepairReport {
            log: path.to_path_buf(),
            report_path,
            offset,
            dropped,
            dropped_sha256: digest,
        })
    }

    /// Read a key (the in-memory replay; O(1)).
    #[must_use]
    pub fn get(&self, k: &str) -> Option<&str> {
        self.map.get(k).map(String::as_str)
    }

    /// Set a key — append `S\t{k}\t{v}`, `fsync`, then update the map (last-write-wins). The map is
    /// only changed once the record is durable.
    ///
    /// # Errors
    /// `InvalidInput` for a key with a tab/newline or a value with a newline; otherwise any I/O
    /// failure (after which the record is not in the map and the file is rolled back or poisoned).
    pub fn set(&mut self, k: &str, v: &str) -> io::Result<()> {
        self.apply(&[Op::Set(k, v)])
    }

    /// Delete a key — append `D\t{k}`, `fsync`, then remove.
    ///
    /// # Errors
    /// As [`Self::set`].
    pub fn del(&mut self, k: &str) -> io::Result<()> {
        self.apply(&[Op::Del(k)])
    }

    /// Apply several mutations with ONE `write` and ONE `fsync`. Not atomic across a crash (a prefix
    /// may persist — and the torn-tail rules then apply), but the in-memory map only changes if the
    /// whole batch was made durable.
    ///
    /// # Errors
    /// As [`Self::set`].
    pub fn apply(&mut self, ops: &[Op<'_>]) -> io::Result<()> {
        if self.poisoned {
            return Err(KvlogError::Poisoned {
                path: self.path.clone(),
            }
            .into());
        }
        let mut buf: Vec<u8> = Vec::new();
        for op in ops {
            let before = buf.len();
            match op {
                Op::Set(k, v) => {
                    check_key(k)?;
                    check_value(v)?;
                    buf.extend_from_slice(b"S\t");
                    buf.extend_from_slice(k.as_bytes());
                    buf.push(b'\t');
                    buf.extend_from_slice(v.as_bytes());
                }
                Op::Del(k) => {
                    check_key(k)?;
                    buf.extend_from_slice(b"D\t");
                    buf.extend_from_slice(k.as_bytes());
                }
            }
            if buf.len() - before > MAX_RECORD_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "kvlog record exceeds the maximum record size",
                ));
            }
            buf.push(b'\n');
        }
        if buf.is_empty() {
            return Ok(());
        }
        self.append(&buf)?;
        for op in ops {
            match op {
                Op::Set(k, v) => {
                    self.map.insert((*k).to_string(), (*v).to_string());
                }
                Op::Del(k) => {
                    self.map.remove(*k);
                }
            }
        }
        Ok(())
    }

    /// The one place bytes reach the file: write + `sync_data`, rolling a failed write back.
    fn append(&mut self, buf: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        {
            let crashed = CRASH_AFTER.with(|c| match c.get() {
                Some(0) => true,
                Some(n) => {
                    c.set(Some(n - 1));
                    false
                }
                None => false,
            });
            if crashed {
                return Err(io::Error::other("injected crash"));
            }
        }
        if let Err(e) = self.handle.write_all(buf) {
            // Take the partial bytes back out so no half-record is left mid-file for later appends
            // to bury; if even that fails the file is in an unknown state — poison.
            if self
                .handle
                .set_len(self.len)
                .and_then(|()| self.handle.sync_data())
                .is_err()
            {
                self.poisoned = true;
            }
            return Err(e);
        }
        if let Err(e) = self.handle.sync_data() {
            // After a failed fsync the page cache may have dropped the dirty pages: whether the
            // bytes are on disk is unknowable. Never continue as if it were fine.
            self.poisoned = true;
            return Err(e);
        }
        self.syncs += 1;
        self.len += buf.len() as u64;
        Ok(())
    }

    /// Iterate the live keys (the visibility scan).
    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.map.keys()
    }

    /// Iterate the live `(key, value)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> {
        self.map.iter()
    }

    /// Length in bytes of the durable log.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the log holds no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The log file's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Permission tightenings performed when this log was opened (the data directory and the log file).
    #[must_use]
    pub fn perm_fixes(&self) -> &[PermFix] {
        &self.perm_fixes
    }

    /// The last live entry whose key starts with `prefix` (keys sort bytewise).
    #[must_use]
    pub fn last_with_prefix(&self, prefix: &str) -> Option<(&String, &String)> {
        self.map
            .range(prefix.to_string()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .last()
    }

    /// How many `sync_data` calls this handle has completed (one per append or batch) — the test
    /// hook for the fsync-every-append contract.
    #[must_use]
    pub fn sync_count(&self) -> u64 {
        self.syncs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        p.push(format!("kvlog_{name}"));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    fn log_path(dir: &Path) -> PathBuf {
        dir.join("c.kvlog")
    }

    #[test]
    fn every_append_is_fsynced_before_returning() {
        let dir = scratch("fsync");
        let mut kv = Kvlog::open(&dir, "c").unwrap();
        assert_eq!(kv.sync_count(), 0);
        kv.set("a", "1").unwrap();
        assert_eq!(kv.sync_count(), 1);
        kv.set("a", "2").unwrap();
        kv.del("a").unwrap();
        assert_eq!(kv.sync_count(), 3, "one sync_data per set/del");
        kv.apply(&[Op::Set("x", "1"), Op::Set("y", "2"), Op::Del("x")])
            .unwrap();
        assert_eq!(kv.sync_count(), 4, "a batch is one write and one sync");
        assert_eq!(kv.get("y"), Some("2"));
        assert_eq!(kv.get("x"), None);
        assert_eq!(kv.len(), std::fs::metadata(log_path(&dir)).unwrap().len());
    }

    #[test]
    fn fresh_directory_and_log_creation_fsync_the_directory_entries() {
        let dir = scratch("dirsync").join("a/b");
        let before = dir_sync_count();
        let _kv = Kvlog::open(&dir, "c").unwrap();
        // two new directories (each: itself + parent) and the new log file's directory entry
        assert!(
            dir_sync_count() >= before + 3,
            "directory entries must be made durable"
        );
        let again = dir_sync_count();
        let _kv2 = Kvlog::open(&dir, "c").unwrap();
        assert_eq!(
            dir_sync_count(),
            again,
            "reopening an existing log creates nothing to sync"
        );
    }

    #[test]
    #[cfg(unix)]
    fn log_and_directory_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("perm");
        let _kv = Kvlog::open(&dir, "c").unwrap();
        let mode = std::fs::metadata(log_path(&dir))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let dmode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dmode, 0o700);
    }

    #[test]
    fn survives_reopen_with_tabs_in_values() {
        let dir = scratch("reopen");
        {
            let mut kv = Kvlog::open(&dir, "c").unwrap();
            kv.set("k", "a\tb\tc").unwrap();
            kv.set("gone", "x").unwrap();
            kv.del("gone").unwrap();
        }
        let kv = Kvlog::open(&dir, "c").unwrap();
        assert_eq!(kv.get("k"), Some("a\tb\tc"));
        assert_eq!(kv.get("gone"), None);
    }

    fn write_raw(dir: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(log_path(dir), bytes).unwrap();
    }

    #[test]
    fn strict_open_refuses_a_torn_tail_with_file_and_offset() {
        let dir = scratch("torn");
        write_raw(&dir, b"S\ta\t1\nS\tb\t2\nS\tc\t");
        let err = Kvlog::open(&dir, "c")
            .err()
            .expect("torn tail must be refused");
        match &err {
            KvlogError::TornTail { path, offset, len } => {
                assert!(path.ends_with("c.kvlog"));
                assert_eq!(*offset, 12);
                assert_eq!(*len, 4);
            }
            other => panic!("wrong error: {other:?}"),
        }
        let msg = err.to_string();
        assert!(
            msg.contains("c.kvlog") && msg.contains("offset 12"),
            "{msg}"
        );
        // and the io::Error conversion keeps the typed error reachable
        let ioe: io::Error = err.into();
        assert_eq!(ioe.kind(), io::ErrorKind::InvalidData);
        assert!(ioe
            .get_ref()
            .and_then(|e| e.downcast_ref::<KvlogError>())
            .is_some());
    }

    #[test]
    fn strict_open_refuses_corruption_anywhere() {
        // Each case: (bytes, expected offset of the corrupt record, expected kind)
        let cases: Vec<(&[u8], u64, Corruption)> = vec![
            (
                b"S\ta\t1\nS\tonlykey\nS\tb\t2\n",
                6,
                Corruption::MalformedSet,
            ),
            (b"S\ta\t1\nD\tk\textra\n", 6, Corruption::MalformedDelete),
            (
                b"S\ta\t1\nX\tk\tv\n",
                6,
                Corruption::UnknownRecord("X".into()),
            ),
            (
                b"garbage\nS\ta\t1\n",
                0,
                Corruption::UnknownRecord("garbage".into()),
            ),
            (b"S\ta\t1\n\n", 6, Corruption::UnknownRecord(String::new())),
            (b"S\ta\t\xff\xfe\n", 0, Corruption::InvalidUtf8),
        ];
        for (i, (bytes, offset, kind)) in cases.into_iter().enumerate() {
            let dir = scratch(&format!("corrupt{i}"));
            write_raw(&dir, bytes);
            match Kvlog::open(&dir, "c")
                .err()
                .expect("corrupt log must be refused")
            {
                KvlogError::Corrupt {
                    path,
                    offset: o,
                    kind: k,
                } => {
                    assert!(path.ends_with("c.kvlog"));
                    assert_eq!((o, k), (offset, kind), "case {i}");
                }
                other => panic!("case {i}: wrong error {other:?}"),
            }
        }
    }

    #[test]
    fn repair_truncates_only_a_torn_tail_and_reports_it() {
        let dir = scratch("repair");
        write_raw(&dir, b"S\ta\t1\nS\tb\t2\nS\tsecret-ish\tpart");
        let (mut kv, report) = Kvlog::open_repairing(&dir, "c").unwrap();
        let report = report.expect("a torn tail was dropped");
        assert_eq!(report.offset, 12);
        assert_eq!(report.dropped, b"S\tsecret-ish\tpart");
        assert_eq!(
            report.dropped_sha256,
            sha256::sha256_hex(b"S\tsecret-ish\tpart")
        );
        assert!(report.report_path.ends_with("c.kvlog.repair-report"));
        let text = std::fs::read_to_string(&report.report_path).unwrap();
        assert!(text.contains("truncated_at_offset: 12") && text.contains(&report.dropped_sha256));
        assert!(
            !text.contains("secret-ish"),
            "the report must not echo dropped content"
        );
        assert!(
            !format!("{report:?}").contains("secret-ish"),
            "Debug must not echo dropped content"
        );
        assert_eq!(
            std::fs::read(log_path(&dir)).unwrap(),
            b"S\ta\t1\nS\tb\t2\n"
        );
        assert_eq!(kv.get("a"), Some("1"));
        // the repaired log is healthy: it appends and reopens strictly
        kv.set("c", "3").unwrap();
        drop(kv);
        let kv = Kvlog::open(&dir, "c").unwrap();
        assert_eq!(kv.get("c"), Some("3"));
    }

    #[test]
    fn repair_never_touches_middle_corruption_or_a_corrupt_last_record() {
        // middle corruption followed by a torn tail: still a hard error, file untouched
        let dir = scratch("repair_mid");
        let bytes: &[u8] = b"S\ta\t1\nBOGUS\nS\tb\t2\nS\tc\t";
        write_raw(&dir, bytes);
        assert!(matches!(
            Kvlog::open_repairing(&dir, "c").err(),
            Some(KvlogError::Corrupt { offset: 6, .. })
        ));
        assert_eq!(
            std::fs::read(log_path(&dir)).unwrap(),
            bytes,
            "nothing may be truncated"
        );
        assert!(!dir.join("c.kvlog.repair-report").exists());

        // a complete-but-malformed LAST record is corruption, not a torn tail
        let dir = scratch("repair_last");
        let bytes: &[u8] = b"S\ta\t1\nS\tbroken\n";
        write_raw(&dir, bytes);
        assert!(matches!(
            Kvlog::open_repairing(&dir, "c").err(),
            Some(KvlogError::Corrupt { offset: 6, .. })
        ));
        assert_eq!(std::fs::read(log_path(&dir)).unwrap(), bytes);
    }

    #[test]
    fn repair_of_an_intact_log_reports_nothing() {
        let dir = scratch("repair_intact");
        write_raw(&dir, b"S\ta\t1\n");
        let (_kv, report) = Kvlog::open_repairing(&dir, "c").unwrap();
        assert!(report.is_none());
        assert!(!dir.join("c.kvlog.repair-report").exists());
    }

    #[test]
    fn framing_characters_cannot_be_smuggled_into_records() {
        let dir = scratch("inject");
        let mut kv = Kvlog::open(&dir, "c").unwrap();
        for (k, v) in [("a\nb", "v"), ("a\tb", "v"), ("k", "v\nS\tevil\t1")] {
            assert_eq!(
                kv.set(k, v).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            kv.del("a\nb").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        kv.set("ok", "fine").unwrap();
        drop(kv);
        let kv = Kvlog::open(&dir, "c").unwrap();
        assert_eq!(kv.keys().collect::<Vec<_>>(), vec!["ok"], "nothing forged");
    }

    #[test]
    fn oversized_record_is_refused_on_write_and_on_replay() {
        let dir = scratch("big");
        let mut kv = Kvlog::open(&dir, "c").unwrap();
        let big = "x".repeat(MAX_RECORD_BYTES);
        assert_eq!(
            kv.set("k", &big).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        drop(kv);
        let mut bytes = b"S\tk\t".to_vec();
        bytes.extend(std::iter::repeat_n(b'x', MAX_RECORD_BYTES + 1));
        bytes.push(b'\n');
        write_raw(&dir, &bytes);
        assert!(matches!(
            Kvlog::open(&dir, "c").err(),
            Some(KvlogError::Corrupt {
                kind: Corruption::RecordTooLarge,
                ..
            })
        ));
    }

    #[test]
    fn a_failed_write_never_reaches_the_map() {
        // Writing to a read-only handle fails; the map must not change and the log must not claim
        // the bytes. (Simulated by swapping in a read-only handle.)
        let dir = scratch("failwrite");
        let mut kv = Kvlog::open(&dir, "c").unwrap();
        kv.set("a", "1").unwrap();
        kv.handle = File::open(log_path(&dir)).unwrap();
        assert!(kv.set("a", "2").is_err());
        assert_eq!(kv.get("a"), Some("1"), "map unchanged by a failed append");
        assert!(kv.del("a").is_err());
        assert_eq!(kv.get("a"), Some("1"));
    }

    #[test]
    fn a_failed_sync_poisons_the_log() {
        let dir = scratch("poison");
        let mut kv = Kvlog::open(&dir, "c").unwrap();
        kv.set("a", "1").unwrap();
        kv.poisoned = true; // what append() does after a failed sync_data
        let err = kv.set("a", "2").unwrap_err();
        assert!(err
            .get_ref()
            .and_then(|e| e.downcast_ref::<KvlogError>())
            .is_some());
        assert_eq!(kv.get("a"), Some("1"));
    }
}
