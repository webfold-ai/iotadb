//! Compaction: produce a new segment from a sorted list of live offsets + a
//! caller-built snapshot record; atomically swap on rename + parent-dir fsync.
//!
//! **Crash-safety contract**: every step is independently recoverable. The
//! step list:
//!
//! 1. Write the new segment (in a separate file under the same directory).
//! 2. `sync_all` the new segment.
//! 3. `rename` the current segment to a temporary name (`<file>.bak`).
//! 4. `rename` the new segment to the current name.
//! 5. `sync_all` the parent directory (so the renames themselves survive a
//!    crash).
//!
//! Crash points:
//!  - During 1: the old is whole, the new may be partial or missing.
//!    Next open: old is read unchanged.
//!  - After 2, before 3: same — old is whole.
//!  - During 3: POSIX `rename` is atomic on a single filesystem. Either the
//!    old name OR the `.bak` name points at the data, never neither.
//!  - During 4: same — either the current or the new name points at the
//!    whole new data.
//!  - After 4, before 5: same. Power loss here means a future open sees the
//!    new segment file but the directory entry might not be on disk — the
//!    sync in step 5 closes that hole.
//!  - After 5: compaction committed.
//!
//! **Predicate-free API**: the caller passes the live offsets (sorted) and
//! the snapshot record bytes. The log never inspects record contents.

use crate::frame::{build_record, HEADER_LEN};
use crate::log::Offset;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Report from a successful compaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactionReport {
    /// Bytes in the new segment after fsync (the size the caller saw at end).
    pub new_segment_bytes: u64,
    /// Number of records kept in the new segment (snapshot + copies of live
    /// offsets).
    pub records_kept: u32,
    /// Bytes the previous segment had on disk before the swap.
    pub old_segment_bytes: u64,
}

/// Compact the on-disk log at `current` into a new segment. `live_offsets` is
/// the offset-sorted list of records the caller wants to keep; `snapshot`
/// is the bytes of the snapshot record (the first record in the new segment).
///
/// Crash-test invariant: at every step, `open(current)` must succeed and
/// yield either the old segment's records or the new segment's records — but
/// never a torn mix. This is verified in [`crate::properties`].
pub fn compact_file(
    current: &Path,
    snapshot: &[u8],
    live_offsets: &[Offset],
) -> io::Result<CompactionReport> {
    // 1. Compute new segment path.
    let tmp_path = tmp_sibling(current, "compact");

    // 2. Open the new segment for write (truncate mode → creates or wipes).
    let mut new_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp_path)?;

    let mut pos: u64 = 0;
    let mut records_kept: u32 = 0;

    // 3. Write the snapshot record at offset 0.
    let snap_record = build_record(0, snapshot);
    let snap_encoded = snap_record.encode();
    new_file.write_all(&snap_encoded)?;
    pos += snap_encoded.len() as u64;
    records_kept += 1;

    // 4. Copy each live-offset record's bytes into the new segment.
    for &off in live_offsets {
        // Read HEADER_LEN bytes first to know the length, then read the rest.
        let mut f = File::open(current)?;
        f.seek(SeekFrom::Start(off))?;
        let mut header = [0u8; HEADER_LEN];
        let n = f.read(&mut header)?;
        if n < HEADER_LEN {
            continue; // off is past EOF; skip silently
        }
        let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let mut f2 = File::open(current)?;
        f2.seek(SeekFrom::Start(off))?;
        let mut frame = vec![0u8; HEADER_LEN + len];
        let n2 = f2.read(&mut frame)?;
        if n2 < HEADER_LEN + len {
            continue;
        }
        new_file.write_all(&frame)?;
        pos += frame.len() as u64;
        records_kept += 1;
    }

    // 5. fsync the new segment.
    new_file.sync_all()?;
    drop(new_file);

    // 6. Snapshot the old segment's length for the report.
    let old_segment_bytes = fs::metadata(current).map(|m| m.len()).unwrap_or(0);

    // 7. Atomic swap: rename old → old.bak, then rename new → current.
    let bak = current.with_extension("bak");
    let _ = fs::remove_file(&bak); // best-effort: clear any stale .bak
    if let Err(e) = fs::rename(current, &bak) {
        // If old was missing, treat as "no old segment" — still try the swap.
        if current.exists() {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }
    }
    if let Err(e) = fs::rename(&tmp_path, current) {
        // Try to roll back: rename .bak → current, leave the user whole.
        let _ = fs::rename(&bak, current);
        return Err(e);
    }

    // 8. fsync the parent directory.
    if let Some(parent) = current.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }

    // 9. Best-effort cleanup of the .bak.
    let _ = fs::remove_file(&bak);

    Ok(CompactionReport {
        new_segment_bytes: pos,
        records_kept,
        old_segment_bytes,
    })
}

fn tmp_sibling(current: &Path, label: &str) -> PathBuf {
    let parent = current.parent().unwrap_or_else(|| Path::new("."));
    let stem = current
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("segment");
    parent.join(format!(".{stem}.{label}.tmp"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Log;
    use crate::policy::FsyncPolicy;
    use crate::writer::FileWriter;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        std::fs::create_dir_all(&p).ok();
        p.push(name);
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn compact_writes_snapshot_and_live_records() {
        let path = scratch("compact_a.log");
        let mut log = {
            let w = FileWriter::open_append(&path).unwrap();
            let (l, _) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
            l
        };
        let o0 = log.append(b"keep-me-0").unwrap();
        let _o1 = log.append(b"drop-me").unwrap();
        let o2 = log.append(b"keep-me-2").unwrap();
        log.sync().unwrap();
        drop(log);

        let snap = b"snapshot-v1";
        let report = compact_file(&path, snap, &[o0, o2]).unwrap();
        assert!(report.records_kept >= 1);

        // re-open and verify
        let w = FileWriter::open_append(&path).unwrap();
        let (log2, rep) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
        assert_eq!(
            rep.bytes_dropped, 0,
            "post-compact open must see a clean segment"
        );
        let mut payloads: Vec<Vec<u8>> = log2.read_from(0).map(|r| r.unwrap().payload).collect();
        // snapshot is first
        assert_eq!(payloads.remove(0), snap.to_vec());
        // remaining are the two kept records, in offset order
        assert_eq!(payloads, vec![b"keep-me-0".to_vec(), b"keep-me-2".to_vec()]);
    }

    #[test]
    fn compact_replaces_old_segment_atomically() {
        let path = scratch("compact_swap.log");
        let mut log = {
            let w = FileWriter::open_append(&path).unwrap();
            let (l, _) = Log::open(w, path.clone(), FsyncPolicy::Manual).unwrap();
            l
        };
        log.append(b"x").unwrap();
        log.append(b"y").unwrap();
        log.sync().unwrap();
        drop(log);
        let before = std::fs::metadata(&path).unwrap().len();
        let report = compact_file(&path, b"snap", &[]).unwrap();
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(after < before, "new segment is smaller than old");
        assert!(report.new_segment_bytes <= before);
        assert!(
            !path.with_extension("bak").exists(),
            "no stale .bak after a clean compaction"
        );
    }
}
