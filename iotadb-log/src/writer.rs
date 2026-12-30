//! Writer trait — abstract over the byte sink used by [`crate::Log`].
//!
//! **Two implementations**:
//! - [`FileWriter`] — production: real `std::fs::File`, real `fsync`.
//! - [`FaultyWriter`] — test: drops un-synced bytes when a simulated crash is
//!   triggered. Used by the negative-control checkers to prove the recovery
//!   story.
//!
//! **No `dyn Writer`** — the `Log` is generic over `W: Writer`, so the pure
//! core has no trait objects. A test that needs polymorphism instantiates two
//! concrete `Log<W>` types.
//!
//! Aeneas-extractable: only `&mut self` / `&self` methods, integer counters,
//! `Vec<u8>` buffers. No closures, no `unsafe`, no `f32`/`f64`.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Errors a Writer can produce. Wraps `io::Error` (the production code path)
/// and a synthetic `SimulatedCrash` (the test code path).
#[derive(Debug)]
pub enum WriterError {
    Io(io::Error),
    SimulatedCrash,
}

impl From<io::Error> for WriterError {
    fn from(e: io::Error) -> Self {
        WriterError::Io(e)
    }
}

impl core::fmt::Display for WriterError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            WriterError::Io(e) => write!(f, "io: {e}"),
            WriterError::SimulatedCrash => f.write_str("simulated crash"),
        }
    }
}

/// A byte sink that the [`crate::Log`] writes to, with explicit `sync`
/// semantics. No closures, no trait objects — the [`crate::Log`] is generic.
pub trait Writer {
    /// Append `bytes` to the buffer. NOT durable until `sync` returns Ok.
    fn write(&mut self, bytes: &[u8]) -> Result<(), WriterError>;

    /// Make all buffered bytes durable (a real `fsync` in production). After
    /// this returns Ok, the bytes survive a process crash (and a power loss).
    fn sync(&mut self) -> Result<(), WriterError>;

    /// Total length in bytes the writer currently exposes (for `tail`-style
    /// reads after a writer handle has been opened in a separate process). The
    /// production implementation re-reads the file length from disk; the
    /// faulty implementation tracks it in-memory.
    fn current_len(&self) -> u64;

    /// Read bytes from `[start, start+len)` into `out`. Used by `read_from` —
    /// the reader and writer are decoupled in the fixture so the checkers can
    /// open a separate `tail` reader.
    fn read_into(&self, start: u64, out: &mut [u8]) -> Result<usize, WriterError>;

    /// Truncate the writer's bytes to exactly `len` bytes. Used by recovery
    /// to discard a torn tail. Returns `Ok(())` even when the writer already
    /// had `len` bytes (a no-op truncate).
    fn truncate(&mut self, len: u64) -> Result<(), WriterError>;
}

/// Production writer: a real `File`, opened append-mode. `sync` calls `sync_all`.
/// `current_len` re-`metadata()`s the file on every call so a second process
/// sees the writer's bytes after a successful `sync`.
pub struct FileWriter {
    file: File,
    path: PathBuf,
}

impl FileWriter {
    pub fn open_append(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self { file, path })
    }

    /// Open one append authority and a readable clone of exactly the same
    /// inode. The caller must serialize recovery/append using its owner lock;
    /// the clone shares the file offset and must be dropped before appends.
    pub fn open_append_with_reader(path: impl AsRef<Path>) -> io::Result<(Self, File)> {
        let path = path.as_ref().to_path_buf();
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let file = OpenOptions::new()
            .read(true)
            .create(true)
            .append(true)
            .open(&path)?;
        let reader = file.try_clone()?;
        Ok((Self { file, path }, reader))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Writer for FileWriter {
    fn write(&mut self, bytes: &[u8]) -> Result<(), WriterError> {
        self.file.write_all(bytes)?;
        Ok(())
    }

    fn sync(&mut self) -> Result<(), WriterError> {
        self.file.sync_all()?;
        Ok(())
    }

    fn current_len(&self) -> u64 {
        self.file.metadata().map(|m| m.len()).unwrap_or(0)
    }

    fn read_into(&self, start: u64, out: &mut [u8]) -> Result<usize, WriterError> {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(start))?;
        let n = f.read(out)?;
        Ok(n)
    }

    fn truncate(&mut self, len: u64) -> Result<(), WriterError> {
        // FileWriter's file handle is append-mode; we use a fresh handle for
        // truncation (truncate-mode open + set_len), then reopen append.
        let f = OpenOptions::new().write(true).open(&self.path)?;
        f.set_len(len)?;
        // Re-create our append-mode `file` handle so future writes go to the
        // truncated tail.
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        Ok(())
    }
}

/// Fault-injecting writer used by the negative-control checkers.
///
/// - `write` accumulates into an in-memory `pending` buffer. The `committed`
///   buffer is what `sync` would expose to readers.
/// - `simulate_crash()` drops the `pending` buffer (simulating a crash before
///   `sync` ran) and forces subsequent `sync` to fail.
/// - After `simulate_crash()`, `current_len` returns the length of the
///   `committed` buffer (the bytes that survived the simulated crash). `read_into`
///   reads from `committed`.
///
/// This is the concrete shape of "a `Write+sync` wrapper that drops un-synced
/// bytes at a simulated crash" from the task spec — the writer itself owns the
/// durability line.
///
/// Fields are `pub` so the negative-control checkers (`properties.rs`,
/// `bench.rs`) can read the raw bytes after a crash without trait-object
/// overhead.
pub struct FaultyWriter {
    pub committed: Vec<u8>,
    pub pending: Vec<u8>,
    pub crashed: bool,
    /// Number of successful `sync` calls (an fsync-count probe for the G14
    /// delay checker: a `flush_due` that syncs when nothing is pending shows up here).
    pub sync_count: u64,
}

impl FaultyWriter {
    pub fn new() -> Self {
        Self {
            committed: Vec::new(),
            pending: Vec::new(),
            crashed: false,
            sync_count: 0,
        }
    }

    /// Recover after a crash: drop the pending buffer, clear the crashed flag.
    /// Used by tests that simulate "process restart" — the in-memory state
    /// gets rebuilt from the (now `committed`-only) bytes.
    pub fn recover(&mut self) {
        self.pending.clear();
        self.crashed = false;
    }

    /// Simulate a crash: drop un-synced bytes. After this, `sync` returns
    /// `SimulatedCrash`, `current_len` reports only the pre-crash committed
    /// length, and `read_into` reads only the pre-crash committed bytes.
    pub fn simulate_crash(&mut self) {
        self.pending.clear();
        self.crashed = true;
    }

    /// Inject already-committed bytes (e.g. to model "the file already had a
    /// partial log before this writer was opened").
    pub fn seed_committed(&mut self, bytes: &[u8]) {
        let mut i = 0;
        while i < bytes.len() {
            self.committed.push(bytes[i]);
            i += 1;
        }
    }
}

impl Default for FaultyWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl Writer for FaultyWriter {
    fn write(&mut self, bytes: &[u8]) -> Result<(), WriterError> {
        if self.crashed {
            return Err(WriterError::SimulatedCrash);
        }
        let mut i = 0;
        while i < bytes.len() {
            self.pending.push(bytes[i]);
            i += 1;
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<(), WriterError> {
        if self.crashed {
            return Err(WriterError::SimulatedCrash);
        }
        self.sync_count += 1;
        // Drain pending into committed atomically.
        let mut i = 0;
        while i < self.pending.len() {
            self.committed.push(self.pending[i]);
            i += 1;
        }
        self.pending.clear();
        Ok(())
    }

    fn current_len(&self) -> u64 {
        // Match a real FileWriter's semantics: `current_len` reports the
        // logical size of the file, including bytes the OS hasn't yet fsync'd.
        // For the FaultyWriter, that means committed + pending.
        (self.committed.len() + self.pending.len()) as u64
    }

    fn read_into(&self, start: u64, out: &mut [u8]) -> Result<usize, WriterError> {
        // Mirror `current_len`: a real FileWriter's read would return the bytes
        // currently in the file (committed bytes). For the FaultyWriter, we
        // return committed + pending so reads match `current_len`.
        let total_len = self.committed.len() + self.pending.len();
        let start = start as usize;
        if start >= total_len {
            return Ok(0);
        }
        let avail = total_len - start;
        let n = if out.len() < avail { out.len() } else { avail };
        let mut i = 0;
        while i < n {
            let global_idx = start + i;
            let byte = if global_idx < self.committed.len() {
                self.committed[global_idx]
            } else {
                self.pending[global_idx - self.committed.len()]
            };
            out[i] = byte;
            i += 1;
        }
        Ok(n)
    }

    fn truncate(&mut self, len: u64) -> Result<(), WriterError> {
        let len = len as usize;
        // Recovery truncates to the longest valid prefix; that prefix lives
        // entirely in `committed` (pending holds bytes not yet committed).
        if len > self.committed.len() {
            return Err(WriterError::Io(std::io::Error::other("truncate past end")));
        }
        // Drop the trailing bytes in place by resizing the Vec.
        self.committed.resize(len, 0);
        Ok(())
    }
}

/// Reader-side counterpart: a `Read` over a `Writer`'s bytes. The `tail`
/// iterator in [`crate::log`] is built from this so a second process can hold
/// a reader independently of the writer.
///
/// Reads use the `Writer::read_into` method, which means the reader can be
/// any type that satisfies `Writer` — the fault-injecting one is fine for
/// the in-process test of R5, the file one for the cross-process test.
pub struct Reader<W: Writer> {
    inner: W,
    pos: u64,
    file_len: u64,
}

impl<W: Writer> Reader<W> {
    /// Open a reader over the SAME writer instance. Used in tests where two
    /// handles share one in-memory `FaultyWriter`.
    pub fn new(inner: W) -> Self {
        let file_len = inner.current_len();
        Self {
            inner,
            pos: 0,
            file_len,
        }
    }

    /// Open a reader that re-checks the file length on every `refresh_len` call.
    /// This is the "second process" path: the writer fsync'd the data, the
    /// reader was opened on the same file in a separate process, the reader
    /// has to rediscover the file length.
    pub fn new_tail(inner: W) -> Self {
        let file_len = inner.current_len();
        Self {
            inner,
            pos: 0,
            file_len,
        }
    }

    /// Re-read the file length from disk (or from the writer's tracked length
    /// in the in-memory fixture). Call this to discover records that a separate
    /// writer appended since this reader was opened.
    pub fn refresh_len(&mut self) {
        self.file_len = self.inner.current_len();
    }

    pub fn position(&self) -> u64 {
        self.pos
    }

    /// Read up to `buf.len()` bytes from the current position into `buf`.
    /// Returns the number of bytes read (0 = EOF).
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, WriterError> {
        if self.pos >= self.file_len {
            return Ok(0);
        }
        let want = (self.file_len - self.pos) as usize;
        let take = if buf.len() < want { buf.len() } else { want };
        let n = self.inner.read_into(self.pos, &mut buf[..take])?;
        self.pos += n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_writer_writes_syncs_and_reads_back() {
        let tmp = std::env::temp_dir().join("iotadb_log_file_writer_test.bin");
        std::fs::remove_file(&tmp).ok();
        {
            let mut w = FileWriter::open_append(&tmp).unwrap();
            w.write(b"hello ").unwrap();
            w.write(b"world").unwrap();
            w.sync().unwrap();
            assert_eq!(w.current_len(), 11);
        }
        // re-open and read back via a separate handle
        let w2 = FileWriter::open_append(&tmp).unwrap();
        let mut buf = [0u8; 16];
        let n = w2.read_into(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello world");
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn faulty_writer_drops_un_synced_bytes_at_crash() {
        let mut w = FaultyWriter::new();
        w.write(b"committed-soon").unwrap();
        w.sync().unwrap(); // first record durably committed
        w.write(b"this-is-lost").unwrap();
        w.simulate_crash();
        // pending was dropped; current_len reports the pre-crash committed length.
        assert_eq!(w.current_len(), 14);
        // post-crash sync returns SimulatedCrash
        assert!(matches!(w.sync(), Err(WriterError::SimulatedCrash)));
        // post-crash write also fails
        assert!(matches!(w.write(b"more"), Err(WriterError::SimulatedCrash)));
    }

    #[test]
    fn faulty_writer_recover_then_resumes() {
        let mut w = FaultyWriter::new();
        w.write(b"a").unwrap();
        w.sync().unwrap();
        w.write(b"b").unwrap();
        // "b" was un-synced at crash time → lost (WAL rule).
        w.simulate_crash();
        w.recover();
        w.write(b"c").unwrap();
        w.sync().unwrap();
        let mut buf = [0u8; 8];
        let n = w.read_into(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"ac", "only committed bytes survive a crash");
    }

    #[test]
    fn reader_over_a_faulty_writer_reads_committed_bytes() {
        // The reader shares no state with the writer — a separate handle is opened
        // over the same writer by giving the reader an owned copy that we then
        // re-join by `seed_committed`. (For real cross-process tests we use
        // FileWriter + tempfile; this is the in-process equivalent.)
        let mut w = FaultyWriter::new();
        w.write(b"hello").unwrap();
        w.sync().unwrap();
        // Copy committed bytes to a separate reader instance.
        let mut r = FaultyWriter::new();
        r.seed_committed(&w.committed);
        let mut reader = Reader::new(r);
        let mut buf = [0u8; 8];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello");
    }

    #[test]
    fn two_file_writers_on_the_same_file_see_each_others_appends() {
        let tmp = std::env::temp_dir().join("iotadb_log_two_handles_test.bin");
        std::fs::remove_file(&tmp).ok();
        let mut a = FileWriter::open_append(&tmp).unwrap();
        let b = FileWriter::open_append(&tmp).unwrap();
        a.write(b"writer-a-bytes").unwrap();
        a.sync().unwrap();
        // `b` re-reads the file length after `a`'s sync.
        let mut reader = Reader::new(b);
        reader.refresh_len();
        let mut buf = [0u8; 32];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"writer-a-bytes");
        std::fs::remove_file(&tmp).ok();
    }
}
