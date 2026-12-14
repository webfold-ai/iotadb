//! CRC-protected checkpoint for the HOT open path.
//!
//! The HOT path is "trusted-checkpoint + K-tail-verify": the writer records
//! the last valid offset after every successful sync in a sidecar
//! `<data_path>.checkpoint` file. The checkpoint itself is CRC-protected so
//! a single-bit flip in the sidecar file is detected and the open falls
//! back to a full cold scan.
//!
//! **Format (16 bytes)**: `[magic: u32 BE][offset: u64 BE][crc32: u32 BE]`.
//! The CRC is computed over `magic || offset` and stored in the trailing
//! 4 bytes.
//!
//! The HOT path also re-verifies the **last K records before the checkpoint**
//! (`K = 64` by default) so a corrupted region of the data file that happens
//! to overlap the checkpoint area is detected. R6 in `properties.rs` is the
//! property that drives this.
//!
//! Aeneas-extractable: integer-only, no f32/f64, no closures, no trait
//! objects. The K value is a `u32` constant.

use crate::crc32;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Magic marker: identifies the file as a iotadb-log checkpoint (and
/// rejects any random file the user accidentally passed).
pub const CHECKPOINT_MAGIC: u32 = 0x5344_4243; // "CBSB" reversed = "BSDB" → "SDB C"...

/// Default K: number of records to re-verify before the checkpoint.
pub const DEFAULT_TAIL_VERIFY: u32 = 64;

/// Sidecar file path for the checkpoint of a given data file. The
/// checkpoint sits next to the data file with a `.checkpoint` suffix.
pub fn checkpoint_path(data_path: &Path) -> PathBuf {
    let mut p = data_path.as_os_str().to_owned();
    p.push(".checkpoint");
    PathBuf::from(p)
}

/// Decode a checkpoint from its 16 raw bytes. Returns the offset on
/// success, an error string on CRC mismatch or magic mismatch.
pub fn decode_checkpoint(bytes: &[u8]) -> Result<u64, CheckpointError> {
    if bytes.len() != 16 {
        return Err(CheckpointError::WrongSize(bytes.len()));
    }
    let magic = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    if magic != CHECKPOINT_MAGIC {
        return Err(CheckpointError::BadMagic(magic));
    }
    let offset = u64::from_be_bytes([
        bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
    ]);
    let stored_crc = u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let computed_crc = crc32::crc32(&bytes[..12]);
    if computed_crc != stored_crc {
        return Err(CheckpointError::CrcMismatch {
            expected: stored_crc,
            got: computed_crc,
        });
    }
    Ok(offset)
}

/// Encode a checkpoint to its 16 raw bytes.
pub fn encode_checkpoint(offset: u64) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&CHECKPOINT_MAGIC.to_be_bytes());
    out[4..12].copy_from_slice(&offset.to_be_bytes());
    let crc = crc32::crc32(&out[..12]);
    out[12..16].copy_from_slice(&crc.to_be_bytes());
    out
}

/// Write a checkpoint to `<data_path>.checkpoint`. The data file's parent
/// directory must exist (the writer creates it on first append).
pub fn write_checkpoint_file(data_path: &Path, offset: u64) -> std::io::Result<()> {
    let cp = checkpoint_path(data_path);
    let bytes = encode_checkpoint(offset);
    let mut f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&cp)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    Ok(())
}

/// Read a checkpoint from `<data_path>.checkpoint`. Returns `Ok(None)` if the
/// sidecar doesn't exist; `Err` if it exists but is corrupt (magic or CRC
/// mismatch) or can't be read.
pub fn read_checkpoint_file(data_path: &Path) -> std::io::Result<Option<u64>> {
    let cp = checkpoint_path(data_path);
    if !cp.exists() {
        return Ok(None);
    }
    let mut f = File::open(&cp)?;
    let mut bytes = [0u8; 16];
    f.read_exact(&mut bytes)?;
    match decode_checkpoint(&bytes) {
        Ok(off) => Ok(Some(off)),
        Err(CheckpointError::WrongSize(_)) => Err(std::io::Error::other("checkpoint wrong size")),
        Err(CheckpointError::BadMagic(_)) => Err(std::io::Error::other("checkpoint bad magic")),
        Err(CheckpointError::CrcMismatch { .. }) => {
            Err(std::io::Error::other("checkpoint CRC mismatch"))
        }
    }
}

/// Verify the last K records in a log file before `checkpoint_offset`. Opens
/// the data file, reads the last `K * max_record_size` bytes before the
/// checkpoint, and walks forward through every record, checking each CRC.
/// Returns `Ok(true)` if every record up to and including the one ending
/// at `checkpoint_offset` has a valid CRC; `Ok(false)` if any record in
/// that window is corrupt OR if the walk does not end exactly at
/// `checkpoint_offset`.
///
/// `max_record_size` is the upper bound on a single record's length; 4 KiB
/// is a sensible working bound. (The wire format's MAX_LEN is 1 GiB, but
/// a 4 KiB cap keeps the worst-case walk bounded.)
///
/// **Algorithm**:
/// 1. Read the last `K * max_record_size` bytes before `checkpoint_offset`.
/// 2. Walk the buffer forward. The first bytes are likely torn (the
///    window started mid-record); slide byte-by-byte until we find a
///    valid record header (a length field that produces a CRC-matching
///    body). A length-0 header is never a
///    record: before alignment it is skipped, after alignment it fails the
///    window (a zeroed record).
/// 3. Once aligned, walk records forward; every record must have a
///    valid CRC AND its end must be ≤ `window_len`. The last record's
///    end MUST equal `window_len` (= the byte offset of the
///    checkpoint, since `window_start = checkpoint_offset - window_len`).
/// 4. The window passes if the walk ends at exactly `window_len` and
///    every record on the path had a valid CRC.
pub fn verify_tail_window(
    data_path: &Path,
    checkpoint_offset: u64,
    k: u32,
    max_record_size: u64,
) -> std::io::Result<bool> {
    if checkpoint_offset == 0 {
        return Ok(true); // empty log, no records to verify
    }
    let file_len = std::fs::metadata(data_path)?.len();
    if checkpoint_offset > file_len {
        return Ok(false);
    }
    // Read the last `K * max_record_size` bytes before the checkpoint.
    let window_bytes = (k as u64).saturating_mul(max_record_size);
    let window_start = checkpoint_offset.saturating_sub(window_bytes);
    let window_len = checkpoint_offset - window_start;
    let mut f = File::open(data_path)?;
    f.seek(SeekFrom::Start(window_start))?;
    let mut buf = vec![0u8; window_len as usize];
    f.read_exact(&mut buf)?;
    // Walk forward; the first record may be torn. We must find an
    // aligned position whose body CRC matches the stored CRC.
    let mut pos: usize = 0;
    let mut aligned: Option<usize> = None;
    while pos + 8 <= buf.len() {
        let len = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        if len == 0 {
            // Length 0 is not a frame (`[0;8]` is `len 0, crc 0`, and the CRC of
            // nothing is 0, so it would pass the CRC check below), same as
            // recovery and the read path. Before alignment these bytes are just
            // a zero run inside a payload or a torn start: slide. After
            // alignment a zero frame is a zeroed record: corruption.
            if aligned.is_some() {
                return Ok(false);
            }
            pos += 1;
            continue;
        }
        if (len as u64) > max_record_size {
            pos += 1;
            continue;
        }
        let need = 8 + len;
        if pos + need > buf.len() {
            // Could not fit; if not yet aligned, slide forward; if
            // aligned, this is a torn record after the last full one
            // (rare — would only happen if the buffer happened to land
            // mid-record even after alignment).
            if aligned.is_some() {
                break;
            }
            pos += 1;
            continue;
        }
        let body = &buf[pos + 8..pos + need];
        let got = crc32::crc32(body);
        let expected = u32::from_be_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]);
        if got != expected {
            if aligned.is_some() {
                // Once aligned, every record must be valid. A CRC
                // mismatch from here is corruption.
                return Ok(false);
            }
            pos += 1;
            continue;
        }
        if aligned.is_none() {
            aligned = Some(pos);
        }
        pos += need;
    }
    // The walk must end exactly at the buffer's end.
    match aligned {
        None => Ok(false), // never found a valid record
        Some(start) => Ok(pos == buf.len() && start <= buf.len()),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum CheckpointError {
    WrongSize(usize),
    BadMagic(u32),
    CrcMismatch { expected: u32, got: u32 },
}

impl core::fmt::Display for CheckpointError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            CheckpointError::WrongSize(n) => write!(f, "checkpoint wrong size: {n}"),
            CheckpointError::BadMagic(m) => write!(f, "checkpoint bad magic: {m:#010x}"),
            CheckpointError::CrcMismatch { expected, got } => {
                write!(
                    f,
                    "checkpoint CRC mismatch: expected {expected:#010x}, got {got:#010x}"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_a_checkpoint() {
        let bytes = encode_checkpoint(12345);
        assert_eq!(bytes.len(), 16);
        let off = decode_checkpoint(&bytes).unwrap();
        assert_eq!(off, 12345);
    }

    #[test]
    fn corrupt_checkpoint_crc_is_detected() {
        let mut bytes = encode_checkpoint(0xDEAD_BEEF);
        // Flip one bit in the offset field.
        bytes[5] ^= 0x01;
        let err = decode_checkpoint(&bytes).unwrap_err();
        assert!(matches!(err, CheckpointError::CrcMismatch { .. }));
    }

    #[test]
    fn wrong_magic_is_rejected() {
        let mut bytes = encode_checkpoint(42);
        bytes[0] = 0;
        let err = decode_checkpoint(&bytes).unwrap_err();
        assert!(matches!(err, CheckpointError::BadMagic(_)));
    }

    #[test]
    fn verify_tail_window_accepts_clean_data() {
        // Build a small log file and verify its tail window.
        use crate::policy::FsyncPolicy;
        use crate::writer::FileWriter;
        use crate::Log as SdbLog;
        let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push(".scratch");
        let _ = std::fs::create_dir_all(&path);
        path.push("checkpoint_clean.log");
        let _ = std::fs::remove_file(&path);
        let mut log = {
            let w = FileWriter::open_append(&path).unwrap();
            let (l, _) = SdbLog::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
            l
        };
        for i in 0..100u64 {
            log.append(&[i as u8; 64]).unwrap();
        }
        log.sync().unwrap();
        let end = log.end_offset();
        drop(log);
        let ok = verify_tail_window(&path, end, 64, 256).unwrap();
        assert!(ok, "clean log must pass tail-window verification");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn verify_tail_window_rejects_a_corrupt_record_in_the_window() {
        // Build a log, then flip a byte in the last record's payload and
        // verify the tail window catches it.
        use crate::policy::FsyncPolicy;
        use crate::writer::FileWriter;
        use crate::Log as SdbLog;
        let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push(".scratch");
        let _ = std::fs::create_dir_all(&path);
        path.push("checkpoint_corrupt.log");
        let _ = std::fs::remove_file(&path);
        let mut log = {
            let w = FileWriter::open_append(&path).unwrap();
            let (l, _) = SdbLog::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
            l
        };
        for i in 0..10u64 {
            log.append(&[i as u8; 64]).unwrap();
        }
        log.sync().unwrap();
        let end = log.end_offset();
        drop(log);
        // Corrupt the last record's first payload byte.
        let mut bytes = std::fs::read(&path).unwrap();
        let last_payload_start = bytes.len() - 64;
        bytes[last_payload_start] ^= 0x01;
        std::fs::write(&path, &bytes).unwrap();
        let ok = verify_tail_window(&path, end, 64, 256).unwrap();
        assert!(
            !ok,
            "corrupt last record must fail tail-window verification"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    #[ignore]
    fn bench_verify_tail_window_at_100k_records() {
        use crate::policy::FsyncPolicy;
        use crate::writer::FileWriter;
        use crate::Log as SdbLog;
        use std::time::Instant;
        let mut path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push(".scratch");
        let _ = std::fs::create_dir_all(&path);
        path.push("bench_tail_verify.log");
        let _ = std::fs::remove_file(&path);
        let mut log = {
            let w = FileWriter::open_append(&path).unwrap();
            let (l, _) = SdbLog::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
            l
        };
        for i in 0..100_000u64 {
            log.append(&[i as u8; 64]).unwrap();
        }
        log.sync().unwrap();
        let end = log.end_offset();
        drop(log);
        for _ in 0..3 {
            let start = Instant::now();
            let ok = verify_tail_window(&path, end, 64, 4 * 1024).unwrap();
            let dt = start.elapsed().as_secs_f64() * 1000.0;
            println!("BENCH verify_tail_window n=100k: ok={ok} ms={dt:.3}");
        }
        let _ = std::fs::remove_file(&path);
    }
}
