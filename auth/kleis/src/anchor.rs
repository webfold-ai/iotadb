//! **The external head anchor — rollback detection for the store.**
//!
//! Everything inside the data directory is restorable, and a restore is indistinguishable from the
//! store's own history *from the inside*: restore last night's snapshot and every key revoked today is
//! valid again. The only defence is a record of "how far the store had got" that a restore of the data
//! directory cannot rewind. That record is the *head*: a monotone `epoch` (bumped on every
//! security-relevant write) plus a hash-chain digest of the store's security history. After each epoch
//! change the store publishes its head to a [`HeadAnchor`]; on open it compares. If the anchor is
//! ahead, the store was rolled back and refuses to serve (see `StoreOptions::acknowledge_rollback`).
//!
//! The default anchor, [`FileAnchor`], is a small file written atomically (temp file, `fsync`, rename,
//! `fsync` of the directory). **It must live outside the restorable store** — a separate volume that
//! the backup/restore procedure does not roll back (or object storage with versioning/object lock, via
//! a custom [`HeadAnchor`]). An anchor inside the data directory is just another file the restore
//! rewinds, and protects nothing; [`FileAnchor::outside_of`] refuses that placement.
//!
//! The anchor is *integrity*-protected only against accidents (a checksum line); it is not
//! authenticated. Protect it with filesystem permissions/volume ACLs: whoever can write it can
//! suppress rollback detection, exactly as whoever can write the data directory can forge it.

use crate::kvlog::{create_dir_all_durable, private_open, sync_dir};
use crate::sha256;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Where the store publishes its head after every epoch change and reads it back on open.
///
/// Implementations must make `publish` durable before returning `Ok`, and should refuse to move the
/// anchor backwards (a lower epoch, or the same epoch with a different digest).
pub trait HeadAnchor: Send + Sync {
    /// Record `(epoch, digest)` durably.
    ///
    /// # Errors
    /// Any failure to make the new head durable (the store then raises `anchor_stale`).
    fn publish(&self, epoch: u64, digest: [u8; 32]) -> io::Result<()>;

    /// The most recently published head, or `None` if nothing was ever published.
    ///
    /// # Errors
    /// Any failure to read (including a corrupt anchor): the store fails closed on it.
    fn latest(&self) -> io::Result<Option<(u64, [u8; 32])>>;
}

const GENESIS_TAG: &[u8] = b"kleis-genesis-v1\0";
const CHAIN_TAG: &[u8] = b"kleis-head-v1\0";

/// The digest of an empty history for the store identified by `store_id` (random, minted at first
/// creation; it makes two unrelated stores' anchors unmistakable).
#[must_use]
pub fn genesis_digest(store_id: &str) -> [u8; 32] {
    let mut m = GENESIS_TAG.to_vec();
    m.extend_from_slice(store_id.as_bytes());
    sha256::sha256(&m)
}

/// Extend the hash chain by one event. `lens` is the canonical per-log length string recorded with the
/// event (it binds the chain to how much data the store held, so a partial restore is detectable).
#[must_use]
pub fn chain_digest(prev: &[u8; 32], epoch: u64, kind: &str, detail: &str, lens: &str) -> [u8; 32] {
    let mut m = CHAIN_TAG.to_vec();
    m.extend_from_slice(prev);
    m.extend_from_slice(&epoch.to_be_bytes());
    for part in [kind, detail, lens] {
        m.extend_from_slice(&(part.len() as u64).to_be_bytes());
        m.extend_from_slice(part.as_bytes());
    }
    sha256::sha256(&m)
}

fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

pub(crate) fn digest_from_hex(s: &str) -> Option<[u8; 32]> {
    parse_hex32(s)
}

/// File-backed [`HeadAnchor`]. One tiny text file, replaced atomically on every publish.
pub struct FileAnchor {
    path: PathBuf,
    // Serialises read-check-write inside one process; across processes the store's own `LOCK`
    // already ensures a single publisher.
    lock: Mutex<()>,
}

impl FileAnchor {
    /// An anchor at `path` (the parent directory is created durably if missing). No placement checks:
    /// prefer [`Self::outside_of`].
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    /// An anchor at `path`, refused (`InvalidInput`) if `path` is inside `store_dir` — an anchor in
    /// the restorable store protects nothing.
    ///
    /// # Errors
    /// `InvalidInput` for an anchor inside the store directory; I/O errors resolving paths.
    pub fn outside_of(store_dir: &Path, path: impl Into<PathBuf>) -> io::Result<Self> {
        let path: PathBuf = path.into();
        if path.as_os_str().to_string_lossy().trim().is_empty()
            || path.file_name().is_none()
            || path.is_dir()
            || path.as_os_str().to_string_lossy().ends_with('/')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the head anchor path must name a file (it is empty, ends in a separator, or is a directory)",
            ));
        }
        let abs = |p: &Path| -> io::Result<PathBuf> {
            // The anchor file may not exist yet; canonicalise its deepest existing ancestor.
            let mut tail = Vec::new();
            let mut cur = p.to_path_buf();
            if cur.is_relative() {
                cur = std::env::current_dir()?.join(cur);
            }
            while !cur.exists() {
                match (
                    cur.file_name().map(std::ffi::OsStr::to_os_string),
                    cur.parent(),
                ) {
                    (Some(n), Some(par)) => {
                        tail.push(n);
                        cur = par.to_path_buf();
                    }
                    _ => break,
                }
            }
            let mut base = cur.canonicalize()?;
            for n in tail.into_iter().rev() {
                base.push(n);
            }
            Ok(base)
        };
        if abs(&path)?.starts_with(abs(store_dir)?) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the head anchor must live OUTSIDE the restorable store directory (a separate volume); \
                 an anchor inside it is rewound by the very restore it exists to detect",
            ));
        }
        Ok(Self::new(path))
    }

    /// The anchor file's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the anchor file and `store_dir` are on the same filesystem/device (then a volume-level
    /// restore would rewind both). `None` where that cannot be determined.
    #[must_use]
    pub fn shares_volume_with(&self, store_dir: &Path) -> Option<bool> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let parent = self
                .path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let a = std::fs::metadata(parent).ok()?.dev();
            let b = std::fs::metadata(store_dir).ok()?.dev();
            Some(a == b)
        }
        #[cfg(not(unix))]
        {
            let _ = store_dir;
            None
        }
    }

    fn read_locked(&self) -> io::Result<Option<(u64, [u8; 32])>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let bad = |why: &str| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("anchor {} is corrupt: {why}", self.path.display()),
            )
        };
        let mut lines = text.lines();
        if lines.next() != Some("kleis-anchor v1") {
            return Err(bad("bad header"));
        }
        let epoch_s = lines
            .next()
            .and_then(|l| l.strip_prefix("epoch="))
            .ok_or_else(|| bad("no epoch"))?;
        let digest_s = lines
            .next()
            .and_then(|l| l.strip_prefix("digest="))
            .ok_or_else(|| bad("no digest"))?;
        let check_s = lines
            .next()
            .and_then(|l| l.strip_prefix("check="))
            .ok_or_else(|| bad("no checksum"))?;
        if lines.next().is_some() {
            return Err(bad("trailing data"));
        }
        let epoch: u64 = epoch_s.parse().map_err(|_| bad("epoch not a number"))?;
        let digest = parse_hex32(digest_s).ok_or_else(|| bad("digest not 32 hex bytes"))?;
        if sha256::sha256_hex(format!("{epoch}|{digest_s}").as_bytes()) != check_s {
            return Err(bad("checksum mismatch"));
        }
        Ok(Some((epoch, digest)))
    }
}

impl HeadAnchor for FileAnchor {
    fn publish(&self, epoch: u64, digest: [u8; 32]) -> io::Result<()> {
        let _g = self
            .lock
            .lock()
            .map_err(|_| io::Error::other("anchor mutex poisoned"))?;
        if let Some((cur_epoch, cur_digest)) = self.read_locked()? {
            if cur_epoch > epoch {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing to move the anchor backwards ({cur_epoch} -> {epoch})"),
                ));
            }
            if cur_epoch == epoch {
                return if cur_digest == digest {
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("anchor already holds a different digest for epoch {epoch}"),
                    ))
                };
            }
        }
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        create_dir_all_durable(&parent)?;
        let digest_s = sha256::hex(&digest);
        let check = sha256::sha256_hex(format!("{epoch}|{digest_s}").as_bytes());
        let body = format!("kleis-anchor v1\nepoch={epoch}\ndigest={digest_s}\ncheck={check}\n");
        let mut tmp_name = self
            .path
            .file_name()
            .map(std::ffi::OsStr::to_os_string)
            .unwrap_or_default();
        tmp_name.push(format!(".tmp.{}", std::process::id()));
        let tmp = parent.join(tmp_name);
        let _ = std::fs::remove_file(&tmp);
        let result = (|| {
            let mut f = private_open(false).create_new(true).open(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &self.path)?;
            sync_dir(&parent)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    fn latest(&self) -> io::Result<Option<(u64, [u8; 32])>> {
        let _g = self
            .lock
            .lock()
            .map_err(|_| io::Error::other("anchor mutex poisoned"))?;
        self.read_locked()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        p.push(format!("anchor_{name}"));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn publish_then_latest_roundtrips_and_is_monotone() {
        let dir = scratch("rt");
        let a = FileAnchor::new(dir.join("sub/anchor"));
        assert_eq!(a.latest().unwrap(), None);
        a.publish(1, [7; 32]).unwrap();
        assert_eq!(a.latest().unwrap(), Some((1, [7; 32])));
        a.publish(1, [7; 32]).unwrap(); // idempotent
        a.publish(5, [9; 32]).unwrap();
        assert_eq!(a.latest().unwrap(), Some((5, [9; 32])));
        assert_eq!(
            a.publish(4, [1; 32]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "no regression"
        );
        assert_eq!(
            a.publish(5, [1; 32]).unwrap_err().kind(),
            io::ErrorKind::InvalidData,
            "no conflicting digest"
        );
        assert_eq!(a.latest().unwrap(), Some((5, [9; 32])));
    }

    #[test]
    fn corrupt_anchor_is_an_error_not_an_empty_anchor() {
        let dir = scratch("corrupt");
        let a = FileAnchor::new(dir.join("anchor"));
        a.publish(3, [2; 32]).unwrap();
        let good = std::fs::read_to_string(a.path()).unwrap();
        for bad in [
            good.replace("epoch=3", "epoch=2"), // checksum catches an edited epoch
            good.replace("kleis-anchor v1", "x"),
            "".to_string(),
            format!("{good}extra\n"),
            good.replace("digest=", "digest=zz"),
        ] {
            std::fs::write(a.path(), bad).unwrap();
            assert_eq!(a.latest().unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn anchor_inside_the_store_dir_is_refused() {
        let store = scratch("placement/store");
        std::fs::create_dir_all(&store).unwrap();
        assert!(FileAnchor::outside_of(&store, store.join("anchor")).is_err());
        assert!(FileAnchor::outside_of(&store, store.join("deep/er/anchor")).is_err());
        let other = scratch("placement/other");
        FileAnchor::outside_of(&store, other.join("anchor")).unwrap();
    }

    #[test]
    fn chain_digest_binds_every_input() {
        let g = genesis_digest("a");
        assert_ne!(g, genesis_digest("b"));
        let base = chain_digest(&g, 1, "k", "d", "l");
        assert_ne!(base, chain_digest(&g, 2, "k", "d", "l"));
        assert_ne!(base, chain_digest(&g, 1, "k2", "d", "l"));
        assert_ne!(base, chain_digest(&g, 1, "k", "d2", "l"));
        assert_ne!(base, chain_digest(&g, 1, "k", "d", "l2"));
        assert_ne!(base, chain_digest(&base, 1, "k", "d", "l"));
        // length-prefixing: moving a byte between fields changes the digest
        assert_ne!(
            chain_digest(&g, 1, "ab", "c", ""),
            chain_digest(&g, 1, "a", "bc", "")
        );
    }
}
