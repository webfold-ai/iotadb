//! `Log<W: Writer>` — the append-only segmented log.
//!
//! **API**
//! - [`Log::open`] — open (or create) a log on disk, replaying intact records
//!   from the existing segment. A torn tail is truncated to the last valid
//!   record; `RecoveryReport::bytes_dropped` tells the caller how many bytes
//!   the recovery discarded.
//! - [`Log::append`] — append a record; returns the monotonic [`Offset`] of
//!   the new record (the byte offset of its header in the active segment).
//!   Applies the active [`FsyncPolicy`].
//! - [`Log::read_from`] — iterator from a given offset forward, yielding
//!   `(Offset, &[u8])` records. O(new records) — never rescans already-read
//!   prefixes.
//! - [`Log::tail`] — `read_from(current_end_offset)`: a second handle that
//!   re-reads the file length each iteration, so a separate writer process's
//!   freshly-appended records become visible.
//! - [`Log::sync`] — explicit fsync, whatever the policy. Returns the number
//!   of bytes committed in this call (the group's size, for diagnostics).
//! - [`Log::compact`] — produce a new segment from a caller-built snapshot
//!   record + the live offsets the caller wants to keep, atomically swap on
//!   crash-safe rename + parent-dir fsync.
//!
//! **Aeneas-extractable core**: only integers and `Vec<u8>`. No closures, no
//! trait objects, no `f32`/`f64`, no `unsafe`. `BTreeMap`/`Vec` only.

use crate::frame::{build_record, decode_at, HEADER_LEN, MAX_LEN};
use crate::policy::{FsyncPolicy, GroupTracker};
use crate::writer::WriterError;
use std::io;
use std::path::PathBuf;

/// Monotonic byte offset of a record's header in the active segment.
/// `Offset = 0` is the byte immediately after any pre-existing snapshot/header
/// block at the segment start.
pub type Offset = u64;

/// How a record carries back to the caller. The `payload` is the record's
/// raw bytes — the caller decides how to interpret them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordRef {
    pub offset: Offset,
    pub payload: Vec<u8>,
}

/// How recovery treated the on-disk file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RecoveryReport {
    /// Bytes the scan walked past as "still valid" before finding the first
    /// invalid byte. Equal to the byte length of the longest valid prefix.
    pub valid_bytes: u64,
    /// Bytes dropped from the file's tail — `0` means clean open. `>0` means a
    /// torn write was detected and the file was truncated to its longest valid
    /// prefix. The truncation is performed atomically before `open` returns.
    pub bytes_dropped: u64,
}

/// A reader-side record produced by [`Log::read_from`] / [`Log::tail`]. Holds
/// an owned `Vec<u8>` so the iterator doesn't borrow the log's internal
/// buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IterRecord {
    pub offset: Offset,
    pub payload: Vec<u8>,
}

/// `Log<W: Writer>` — append-only log over an arbitrary `Writer`. The default
/// is [`crate::FileWriter`] (real on-disk files); tests use `FaultyWriter`.
pub struct Log<W: crate::writer::Writer> {
    writer: W,
    #[allow(dead_code)]
    path: PathBuf,
    /// End offset: byte offset of the next record to be written. After a
    /// successful recovery this equals `valid_bytes` from the recovery report.
    end: Offset,
    /// Group commit tracker.
    tracker: GroupTracker,
    policy: FsyncPolicy,
}

impl<W: crate::writer::Writer> Log<W> {
    /// Open `path` for append. `path` is the file the writer writes to; for
    /// [`crate::FileWriter`] it must be a file path.
    pub fn open(
        writer: W,
        path: PathBuf,
        policy: FsyncPolicy,
    ) -> Result<(Self, RecoveryReport), io::Error> {
        Self::open_at(writer, path, policy, 0)
    }

    /// Open with a CRC-protected checkpoint sidecar (if present). On a
    /// `FileWriter`-backed log, this:
    /// 1. Reads `<path>.checkpoint` and verifies its CRC.
    /// 2. If the checkpoint is valid, verifies the last K=64 records in
    ///    the data file before the checkpoint offset (R6).
    /// 3. If both checks pass, opens from the checkpoint offset (skips
    ///    the 0..checkpoint scan).
    /// 4. If the checkpoint is missing, corrupt, or the K-tail fails
    ///    verification, falls back to a full cold scan from offset 0.
    ///
    /// Returns `(log, recovery_report)`. The `recovery_report.bytes_dropped`
    /// is `0` on a clean hot open (checkpoint and tail verified); nonzero
    /// if the tail window revealed a torn record that the cold scan
    /// truncated away.
    pub fn open_at_hot(
        writer: W,
        path: PathBuf,
        policy: FsyncPolicy,
    ) -> Result<(Self, RecoveryReport), io::Error> {
        // Try the checkpoint first (only meaningful for FileWriter-backed
        // logs whose `path` points at a real file).
        let use_checkpoint = path.to_str() != Some("(in-memory)");
        if use_checkpoint {
            if let Ok(Some(cp_offset)) = crate::checkpoint::read_checkpoint_file(&path) {
                // Verify the K-tail window before trusting the checkpoint.
                let max_rec = 4 * 1024u64; // 4 KiB max record size
                let tail_ok = crate::checkpoint::verify_tail_window(
                    &path,
                    cp_offset,
                    crate::checkpoint::DEFAULT_TAIL_VERIFY,
                    max_rec,
                )
                .unwrap_or(false);
                if tail_ok {
                    // Trust the checkpoint; skip the 0..cp scan.
                    return Self::open_at(writer, path, policy, cp_offset);
                }
                // Tail verification failed: fall through to cold scan.
            }
        }
        // Cold scan from offset 0.
        Self::open_at(writer, path, policy, 0)
    }

    /// Open with an optional `checkpoint_offset`: the byte offset below which
    /// the file is known-good from a prior successful sync. The recovery
    /// scan starts at `checkpoint_offset`, skipping the 0..N walk. If
    /// `checkpoint_offset` is 0 (the default for `open`), the full scan
    /// runs. If a torn tail is detected beyond the checkpoint, the file is
    /// truncated to the longest valid prefix from the checkpoint onward.
    pub fn open_at(
        writer: W,
        path: PathBuf,
        policy: FsyncPolicy,
        checkpoint_offset: u64,
    ) -> Result<(Self, RecoveryReport), io::Error> {
        let mut log = Self {
            writer,
            path,
            end: checkpoint_offset,
            tracker: GroupTracker::new(policy),
            policy,
        };
        let report = log.replay_into_end_from(checkpoint_offset)?;
        Ok((log, report))
    }

    /// Total bytes currently exposed by the writer (for diagnostics).
    pub fn current_len(&self) -> u64 {
        self.writer.current_len()
    }

    /// The end offset — the byte offset the next append would start at.
    pub fn end_offset(&self) -> Offset {
        self.end
    }

    /// The active fsync policy.
    pub fn policy(&self) -> FsyncPolicy {
        self.policy
    }

    /// Append `payload`; returns its `offset`. Applies the active fsync
    /// policy — on `EveryRecord`, `fsync` runs synchronously before this
    /// returns.
    pub fn append(&mut self, payload: &[u8]) -> Result<Offset, WriterError> {
        let offset = self.end;
        let rec = build_record(offset, payload);
        let bytes = rec.encode();
        self.writer.write(&bytes)?;
        let len = bytes.len() as u64;
        self.end += len;

        // Apply policy.
        match self.policy {
            FsyncPolicy::EveryRecord => {
                self.writer.sync()?;
                self.tracker.reset();
            }
            FsyncPolicy::GroupCommit { .. } => {
                if self.tracker.record_append(len) {
                    self.writer.sync()?;
                    self.tracker.reset();
                }
            }
            FsyncPolicy::Manual => {
                // No sync.
            }
        }
        Ok(offset)
    }

    /// Explicit fsync. Useful under [`FsyncPolicy::Manual`] and as a flush
    /// point under GroupCommit.
    ///
    /// For a `FileWriter`-backed log, also writes a CRC-protected
    /// checkpoint sidecar `<data_path>.checkpoint` with the current
    /// `end_offset` so a subsequent `open_at_hot` can skip the
    /// 0..checkpoint scan (after verifying the K-record tail window).
    pub fn sync(&mut self) -> Result<(), WriterError> {
        self.writer.sync()?;
        // Update the checkpoint sidecar. We use `self.end` (the
        // log's known end offset, not the writer's current_len) so
        // the checkpoint reflects exactly the bytes that survived
        // recovery on a prior open.
        if self.path_is_file() {
            let _ = crate::checkpoint::write_checkpoint_file(&self.path, self.end);
        }
        Ok(())
    }

    /// Iterate records starting at `start` (the byte offset of the first
    /// record's header). Returns owned records so the iterator is decoupled
    /// from the log's internal state.
    ///
    /// `start` must be `< self.end`; callers that want "everything from now"
    /// use `self.end_offset()`.
    pub fn read_from(&self, start: Offset) -> ReadFrom<'_, W> {
        ReadFrom { log: self, pos: start, end: self.end }
    }

    /// Tail iterator: like [`read_from`] but `end` is re-queried from the
    /// writer on every `next()` call. This is the cross-process path: a
    /// writer in another process fsyncs a record; this reader's `next()`
    /// then sees it.
    pub fn tail(&self, start: Offset) -> Tail<'_, W> {
        Tail { log: self, pos: start }
    }

    /// Walk the writer's bytes from offset 0; validate each frame; advance
    /// `self.end` to the longest valid prefix. If the file has a torn tail,
    /// truncate the writer to that prefix before returning.
    pub fn replay_into_end(&mut self) -> Result<RecoveryReport, io::Error> {
        self.replay_into_end_from(0)
    }

    /// Like `replay_into_end`, but starts the scan at `start_offset`. Used
    /// by `open_at` with a caller-supplied checkpoint.
    pub fn replay_into_end_from(
        &mut self,
        start_offset: u64,
    ) -> Result<RecoveryReport, io::Error> {
        let file_len = self.writer.current_len();
        // The recovery is done in two paths:
        //   - For FileWriter-backed logs, use the buffered ChunkedFileReader
        //     to avoid the per-record open+seek+read syscall storm (the
        //     source of the cold-open regression). One file open, ~file/64KiB
        //     reads, every frame CRC-validated.
        //   - For non-file Writers (FaultyWriter in tests), walk the bytes
        //     in-memory via the existing read_into path.
        let valid_bytes = if self.path_is_file() {
            // FileWriter-backed: buffered reader, regardless of start_offset.
            // The reader can seek to start_offset for HOT-path tail scans.
            let mut reader = match crate::reader::open_chunked_reader_at(
                &self.path,
                start_offset,
            ) {
                Ok(r) => r,
                Err(e) => return Err(io::Error::other(e)),
            };
            let mut pos: u64 = start_offset;
            loop {
                match reader.next_frame() {
                    Ok(Some(_f)) => {
                        pos = reader.pos;
                    }
                    Ok(None) => break, // clean EOF
                    Err(_) => break,    // torn tail / bad frame
                }
            }
            pos
        } else {
            // Non-file (FaultyWriter) path: in-memory walk via read_into.
            self.replay_via_read_into(start_offset, file_len)?
        };

        self.end = valid_bytes;
        let bytes_dropped = file_len - valid_bytes;
        if bytes_dropped > 0 {
            self.writer.truncate(valid_bytes).map_err(ioerr_writer)?;
        }

        Ok(RecoveryReport { valid_bytes, bytes_dropped })
    }

    /// `true` if the writer is a FileWriter with a real on-disk path.
    /// FileWriter is the production code path; the in-memory FaultyWriter
    /// used by tests has no real file backing.
    fn path_is_file(&self) -> bool {
        // FileWriter stores its path. We detect "this is a file writer"
        // by checking whether the path is a real file (or would be
        // creatable). For the FaultyWriter, `self.path` is set to a
        // synthetic "(in-memory)" string in tests; checking that gives
        // us the right answer.
        self.path.to_str() != Some("(in-memory)")
    }

    /// Walk the file via the per-record `read_into` path. Used by the
    /// in-memory FaultyWriter (where there is no real file) and by the
    /// HOT path's tail-verification window.
    fn replay_via_read_into(
        &self,
        start_offset: u64,
        file_len: u64,
    ) -> Result<u64, io::Error> {
        let mut pos: u64 = start_offset;
        loop {
            if pos + (HEADER_LEN as u64) > file_len {
                break;
            }
            let mut header = [0u8; HEADER_LEN];
            let n = self.writer.read_into(pos, &mut header).map_err(ioerr_writer)?;
            if n < HEADER_LEN {
                break;
            }
            let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
            if len > MAX_LEN {
                break;
            }
            let need = (HEADER_LEN + len as usize) as u64;
            if need > file_len - pos {
                break;
            }
            let mut body = vec![0u8; len as usize];
            let nb = self
                .writer
                .read_into(pos + HEADER_LEN as u64, &mut body)
                .map_err(ioerr_writer)?;
            if nb < len as usize {
                break;
            }
            let mut frame = Vec::with_capacity(need as usize);
            frame.extend_from_slice(&header);
            frame.extend_from_slice(&body);
            match decode_at(&frame, pos) {
                Ok((_rec, used)) => pos += used as u64,
                Err(_) => break,
            }
        }
        Ok(pos)
    }
}

/// Iterator over records starting at `pos`. Decoupled from the log so the
/// reader can outlive a writer's appends (when used as a tail).
pub struct ReadFrom<'a, W: crate::writer::Writer> {
    log: &'a Log<W>,
    pos: Offset,
    end: Offset,
}

impl<'a, W: crate::writer::Writer> ReadFrom<'a, W> {
    /// Refresh the upper bound to the writer's current length. Useful when the
    /// caller wants to subscribe to newly appended records without using
    /// `tail`.
    pub fn refresh_end(&mut self) {
        self.end = self.log.writer.current_len();
    }
}

impl<'a, W: crate::writer::Writer> Iterator for ReadFrom<'a, W> {
    type Item = Result<IterRecord, FrameReadErr>;

    fn next(&mut self) -> Option<Self::Item> {
        read_step(&mut self.pos, self.end, &self.log.writer)
    }
}

/// Variant of `ReadFrom` that re-queries `log.writer.current_len()` on every
/// step. This is the cross-process tail iterator.
pub struct Tail<'a, W: crate::writer::Writer> {
    log: &'a Log<W>,
    pos: Offset,
}

impl<'a, W: crate::writer::Writer> Iterator for Tail<'a, W> {
    type Item = Result<IterRecord, FrameReadErr>;

    fn next(&mut self) -> Option<Self::Item> {
        let cur_end = self.log.writer.current_len();
        read_step(&mut self.pos, cur_end, &self.log.writer)
    }
}

/// Error type for record decoding inside an iterator.
#[derive(Debug, PartialEq, Eq)]
pub enum FrameReadErr {
    /// Buffer shorter than `HEADER_LEN` at the requested read start. Means EOF
    /// for the iterator.
    Eof,
    /// Length field was `0` or `> MAX_LEN`, or the frame's payload would walk
    /// past the buffer end.
    InvalidLength(u32),
    /// CRC32 mismatch over the payload.
    CrcMismatch { expected: u32, got: u32 },
    /// I/O error from the underlying writer's `read_into`.
    Io(String),
}

impl core::fmt::Display for FrameReadErr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            FrameReadErr::Eof => f.write_str("end of segment"),
            FrameReadErr::InvalidLength(n) => write!(f, "invalid length: {n}"),
            FrameReadErr::CrcMismatch { expected, got } => {
                write!(f, "crc mismatch: expected {expected:#010x}, got {got:#010x}")
            }
            FrameReadErr::Io(s) => write!(f, "io: {s}"),
        }
    }
}

impl From<WriterError> for FrameReadErr {
    fn from(e: WriterError) -> Self {
        FrameReadErr::Io(format!("{e}"))
    }
}

/// Decode one frame at `pos`. `end` is the writer's current length; if
/// `pos + HEADER_LEN > end`, returns `None` (clean iterator termination).
///
/// `pos` is updated in place to the next record's header offset on success.
fn read_step<W: crate::writer::Writer>(
    pos: &mut Offset,
    end: Offset,
    w: &W,
) -> Option<Result<IterRecord, FrameReadErr>> {
    if *pos + (HEADER_LEN as u64) > end {
        return None; // clean EOF for the iterator
    }
    let mut header = [0u8; HEADER_LEN];
    let n = match w.read_into(*pos, &mut header) {
        Ok(n) => n,
        Err(e) => return Some(Err(FrameReadErr::Io(format!("{e}")))),
    };
    if n < HEADER_LEN {
        return Some(Err(FrameReadErr::Eof));
    }
    let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    if len == 0 || len > MAX_LEN {
        return Some(Err(FrameReadErr::InvalidLength(len)));
    }
    let need = (HEADER_LEN + len as usize) as u64;
    if need > end - *pos {
        return Some(Err(FrameReadErr::Eof));
    }
    let mut body = vec![0u8; len as usize];
    let nb = match w.read_into(*pos + HEADER_LEN as u64, &mut body) {
        Ok(n) => n,
        Err(e) => return Some(Err(FrameReadErr::Io(format!("{e}")))),
    };
    if nb < len as usize {
        return Some(Err(FrameReadErr::Eof));
    }
    let mut frame = Vec::with_capacity(need as usize);
    frame.extend_from_slice(&header);
    frame.extend_from_slice(&body);
    match decode_at(&frame, *pos) {
        Ok((rec, used)) => {
            *pos += used as u64;
            Some(Ok(IterRecord { offset: rec.offset, payload: rec.payload }))
        }
        Err(crate::frame::FrameError::Eof) => Some(Err(FrameReadErr::Eof)),
        Err(crate::frame::FrameError::InvalidLength(n)) => Some(Err(FrameReadErr::InvalidLength(n))),
        Err(crate::frame::FrameError::CrcMismatch { expected, got }) => {
            Some(Err(FrameReadErr::CrcMismatch { expected, got }))
        }
    }
}

fn ioerr_writer(e: WriterError) -> io::Error {
    match e {
        WriterError::Io(e) => e,
        WriterError::SimulatedCrash => io::Error::other("simulated crash during recovery"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writer::{FaultyWriter, Writer};

    #[test]
    fn open_on_empty_file_yields_zero_end() {
        let w = FaultyWriter::new();
        let (log, rep) = Log::open(w, PathBuf::from("(in-memory)"), FsyncPolicy::Manual).unwrap();
        assert_eq!(log.end_offset(), 0);
        assert_eq!(rep.valid_bytes, 0);
        assert_eq!(rep.bytes_dropped, 0);
    }

    #[test]
    fn append_assigns_monotonic_offsets() {
        let w = FaultyWriter::new();
        let (mut log, _) = Log::open(w, PathBuf::from("(in-memory)"), FsyncPolicy::Manual).unwrap();
        let a = log.append(b"first").unwrap();
        let b = log.append(b"second").unwrap();
        let c = log.append(b"third").unwrap();
        assert_eq!(a, 0);
        assert!(b > a);
        assert!(c > b);
        // b = HEADER_LEN + 5 = 13 (since "first" is 5 bytes)
        assert_eq!(b, (HEADER_LEN + 5) as u64);
    }

    #[test]
    fn read_from_replays_in_order() {
        let w = FaultyWriter::new();
        let (mut log, _) = Log::open(w, PathBuf::from("(in-memory)"), FsyncPolicy::Manual).unwrap();
        log.append(b"alpha").unwrap();
        log.append(b"beta").unwrap();
        log.append(b"gamma").unwrap();
        // Sync so the FaultyWriter's pending bytes are visible to the reader.
        log.sync().unwrap();
        let collected: Vec<Vec<u8>> = log
            .read_from(0)
            .map(|r| r.unwrap().payload)
            .collect();
        assert_eq!(collected, vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]);
    }

    #[test]
    fn every_record_policy_syncs_after_each_append() {
        let w = FaultyWriter::new();
        let (mut log, _) = Log::open(w, PathBuf::from("(in-memory)"), FsyncPolicy::EveryRecord).unwrap();
        log.append(b"x").unwrap();
        log.append(b"y").unwrap();
        log.append(b"z").unwrap();
        // EveryRecord means sync per append — all bytes are in `committed`,
        // and `pending` is empty. `current_len` reports committed + pending
        // (== committed when pending is empty).
        assert_eq!(log.writer.pending.len(), 0);
        assert_eq!(log.writer.current_len(), log.end_offset());
    }

    #[test]
    fn recovery_truncates_a_torn_tail() {
        let mut w = FaultyWriter::new();
        // Manually seed a torn-tail file: a valid record followed by a
        // partial header.
        let valid = build_record(0, b"good");
        let mut seeded = valid.encode();
        // append a header's worth of garbage
        seeded.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04]);
        w.seed_committed(&seeded);
        let (log, rep) = Log::open(w, PathBuf::from("(in-memory)"), FsyncPolicy::Manual).unwrap();
        assert_eq!(rep.bytes_dropped, 8, "torn tail truncated to the longest valid prefix");
        assert_eq!(rep.valid_bytes, valid.encode().len() as u64);
        assert_eq!(log.end_offset(), valid.encode().len() as u64);
    }
}