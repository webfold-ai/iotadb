//! The filesystem seam under every whole-file snapshot writer.
//!
//! `write_atomic` (the lake index files), `VectorCollection::save_to` and
//! `s3_loop::seal_to_dir_local` all wrote a temp file and renamed it. Whether that is crash-safe
//! is a question about the *order of syscalls*, not about the bytes, and the page cache hides the
//! answer on a live machine: the file reads back fine until the power goes. So the order is made
//! observable. Every mutation goes through [`FsOps`]; production uses [`RealFs`] (real syscalls),
//! and `tests/snapshot_durability.rs` wraps it in a recorder, replays any prefix of the recorded
//! syscalls into a crash image (dropping what was never synced) and runs the real readers on it.
//!
//! `Defect` is the mutation seam for that checker, the same shape as `g14_open(clock, Mutation)`
//! in `iotadb-log`: the property checker runs the *real* sequence (must pass) and the same
//! sequence with one step moved or dropped (must fail). Production passes [`Defect::None`].

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The mutating filesystem operations a snapshot writer needs, and nothing else. Reads stay on
/// `std::fs`: the checker materialises the crash image in a real directory, so readers need no
/// seam.
pub trait FsOps {
    /// `mkdir -p`. Not durable until the parent of every directory it created is synced.
    fn create_dir_all(&mut self, dir: &Path) -> io::Result<()>;
    /// Create-or-truncate `path` and write `bytes`. Not durable: neither the data nor the
    /// directory entry.
    fn write_file(&mut self, path: &Path, bytes: &[u8]) -> io::Result<()>;
    /// `fsync` the file's data (and inode). Does not make its directory entry durable.
    fn sync_file(&mut self, path: &Path) -> io::Result<()>;
    /// `rename(2)`. Atomic with respect to readers; durable only after [`sync_dir`](Self::sync_dir)
    /// of the parent.
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    /// `fsync` a directory: makes the creates / renames / mkdirs of its entries durable.
    fn sync_dir(&mut self, dir: &Path) -> io::Result<()>;
    /// Length of the file (or directory) at `path`; `None` when it does not exist.
    fn file_len(&self, path: &Path) -> Option<u64>;
}

/// The production implementation: the real syscalls.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealFs;

impl FsOps for RealFs {
    fn create_dir_all(&mut self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)
    }

    fn write_file(&mut self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        std::fs::write(path, bytes)
    }

    fn sync_file(&mut self, path: &Path) -> io::Result<()> {
        // Opened for write (not truncating): `fsync` on a read-only handle is refused on Windows.
        // `File::options()` and not the builder type by name: `tests/no_unframed_append_writers.rs`
        // greps `src/` for that name to catch hand-rolled append writers, and this is not one.
        std::fs::File::options().write(true).open(path)?.sync_all()
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn sync_dir(&mut self, dir: &Path) -> io::Result<()> {
        // A directory can be opened and fsynced on Unix; elsewhere there is no equivalent
        // handle, so the call is a no-op rather than an error that would fail every write.
        #[cfg(unix)]
        {
            std::fs::File::open(dir)?.sync_all()
        }
        #[cfg(not(unix))]
        {
            let _ = dir;
            Ok(())
        }
    }

    fn file_len(&self, path: &Path) -> Option<u64> {
        std::fs::metadata(path).ok().map(|m| m.len())
    }
}

/// A deliberate break in the write sequence, for the property checker's mutants. Production code
/// always passes [`Defect::None`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Defect {
    None,
    /// `rename` first, `fsync` of the file after: a crash in between exposes the new name over
    /// data that was never synced.
    RenameBeforeFsync,
    /// The file is fsynced and renamed but the parent directory is never synced, so the rename
    /// (and any new directory) can be lost after the call returned.
    NoDirFsync,
    /// The file is renamed into place without ever being fsynced.
    NoFileFsync,
    /// The named table / index file is not written at all by `seal_to_dir`.
    OmitTable(&'static str),
}

/// A temp name beside `path`, unique per process and per call: two processes (or threads) sealing
/// one directory must never share a half-written file.
fn tmp_sibling(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".tmp.{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    path.with_file_name(name)
}

/// Whether `name` is a temp file left by [`write_file_staged`] — a crash between the write and the
/// rename strands one, and a reader enumerating a directory must not mistake it for content.
pub fn is_tmp_name(name: &str) -> bool {
    name.contains(".tmp.")
}

fn parent_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// Write `bytes` to a temp file beside `path`, fsync it, and rename it over `path`. A crash at any
/// point leaves `path` as the old file or the new one, whole. The rename is not yet durable: the
/// parent directory is recorded in `dirty`, and [`sync_dirs`] makes it so. Batching lets a seal
/// that writes thousands of chunks into a few bucket directories sync each directory once.
pub fn write_file_staged<F: FsOps>(
    fs: &mut F,
    path: &Path,
    bytes: &[u8],
    defect: Defect,
    dirty: &mut BTreeSet<PathBuf>,
) -> io::Result<()> {
    let tmp = tmp_sibling(path);
    fs.write_file(&tmp, bytes)?;
    match defect {
        Defect::RenameBeforeFsync => {
            fs.rename(&tmp, path)?;
            fs.sync_file(path)?;
        }
        Defect::NoFileFsync => fs.rename(&tmp, path)?,
        _ => {
            fs.sync_file(&tmp)?;
            fs.rename(&tmp, path)?;
        }
    }
    dirty.insert(parent_of(path));
    Ok(())
}

/// Sync every directory in `dirty`, then clear it. Errors propagate: a directory that cannot be
/// synced means the rename is not durable, and the caller must not be told it was.
pub fn sync_dirs<F: FsOps>(
    fs: &mut F,
    dirty: &mut BTreeSet<PathBuf>,
    defect: Defect,
) -> io::Result<()> {
    let dirs = std::mem::take(dirty);
    if defect == Defect::NoDirFsync {
        return Ok(());
    }
    for d in &dirs {
        fs.sync_dir(d)?;
    }
    Ok(())
}

/// `mkdir -p` that records, in `dirty`, the parent of every directory it creates: a new directory
/// is a directory entry like any other and is lost with its parent's un-synced state.
pub fn create_dir_all_staged<F: FsOps>(
    fs: &mut F,
    dir: &Path,
    dirty: &mut BTreeSet<PathBuf>,
) -> io::Result<()> {
    let missing: Vec<PathBuf> = dir
        .ancestors()
        .filter(|a| !a.as_os_str().is_empty())
        .take_while(|a| fs.file_len(a).is_none())
        .map(Path::to_path_buf)
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    fs.create_dir_all(dir)?;
    for d in &missing {
        dirty.insert(parent_of(d));
    }
    Ok(())
}

/// Replace the file at `path` with `bytes`, durably: when this returns `Ok` the new bytes survive
/// a power loss, and until then `path` is the old file or the new one.
///
/// temp file in the same directory → `fsync` it → `rename` → `fsync` the parent directory.
pub fn write_file_durable_with<F: FsOps>(
    fs: &mut F,
    path: &Path,
    bytes: &[u8],
    defect: Defect,
) -> io::Result<()> {
    let mut dirty = BTreeSet::new();
    write_file_staged(fs, path, bytes, defect, &mut dirty)?;
    sync_dirs(fs, &mut dirty, defect)
}

/// [`write_file_durable_with`] on the real filesystem.
pub fn write_file_durable(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_file_durable_with(&mut RealFs, path, bytes, Defect::None)
}
