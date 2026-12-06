//! The native BLOB face: content-addressed, chunked, streaming-ingest blob storage (OCI layers and any other large
//! immutable object) under `<data dir>/blob/`.
//!
//! What it is, and what it deliberately is not:
//!
//! - A blob is a NAME that points at a MANIFEST. The manifest lists the blob's chunks as `(BLAKE3 hex, byte length)` in
//!   order, plus the total size and the SHA-256 of the whole content (the digest the client asked for and the server
//!   verified). The length column is the offset table: a range read maps bytes to chunks by binary search over the
//!   cumulative lengths and reads only the chunks it needs.
//! - Chunks are content-defined (the same gear-hash chunker as the lake, [`crate::find_boundaries`]) but with BLOB-sized
//!   parameters (default 256 KiB / 1 MiB / 4 MiB), never the lake's 64 / 256 / 1024 BYTES. A chunk is stored once
//!   under its BLAKE3 digest in the lake's own layout (`chunks/<2 hex>/<rest>`), so identical content dedups across
//!   blobs. Every chunk read re-hashes the bytes and refuses a mismatch.
//! - An upload is streamed through [`Upload`]: RAM is one chunk (at most `max`) plus the chunk list being built. Each
//!   chunk is made durable (temp file, fsync, rename, fsync of the directory) the moment it is complete. The SHA-256 of
//!   the whole body is computed while streaming. Only after the last chunk and the manifest are durable AND the digest
//!   equals the one the client declared does ONE record move the name: an append to the CRC-framed `iotadb-log`
//!   (`refs.log`, fsync per record). A crash at any earlier point leaves the name exactly as it was.
//! - Names live ONLY in the ref journal and in the in-memory index rebuilt from it. They are never turned into file
//!   system paths, so no name can address a file, and the name check below is the contract for what a name may be.
//! - Chunks nothing references any more (a deleted blob's, an aborted or refused upload's) are NOT reclaimed by this
//!   module: there is no garbage collector yet (item 202 PR-B). `delete` removes the name only.
//!
//! The ONE durable ref move is the simplest honest thing on the existing journal. It is not the full ref-move
//! journal of `docs/design/faces-on-chunks.md` section 4, and it does not touch [`crate::Lorelake`], `Versioned` or the
//! whole-index seal.

use crate::durable_fs::{self, Defect, FsOps, RealFs};
use crate::resp_durable::refuse_midfile_damage;
use iotadb_log::{FileWriter, FsyncPolicy, Log, Writer};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use wirefold::crypto::{blake3, to_hex};

/// 256 KiB / 1 MiB / 4 MiB: about 1000 chunks for a 1 GiB layer. The lake's 64/256/1024 BYTES would be about 4 M.
pub const DEFAULT_CHUNK_PARAMS: ChunkParams = ChunkParams { min: 256 * 1024, avg: 1024 * 1024, max: 4 * 1024 * 1024 };

/// Names are `^[0-9A-Za-z_./:-]{1,200}$` with the extra rules in [`validate_name`].
pub const MAX_NAME_LEN: usize = 200;

/// The content-defined chunking bounds of one blob store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkParams {
    pub min: usize,
    pub avg: usize,
    pub max: usize,
}

impl ChunkParams {
    /// `min >= 1`, `min <= avg <= max`, and `max` small enough to hold in RAM (at most 64 MiB).
    pub fn validate(&self) -> Result<(), BlobError> {
        if self.min == 0 || self.min > self.avg || self.avg > self.max || self.max > 64 * 1024 * 1024 {
            return Err(BlobError::BadParams(format!("chunk params must satisfy 1 <= min <= avg <= max <= 64 MiB, got {}/{}/{}", self.min, self.avg, self.max)));
        }
        Ok(())
    }

    /// `"min,avg,max"` in bytes.
    pub fn parse(s: &str) -> Result<ChunkParams, BlobError> {
        let n: Vec<usize> = s.split(',').map(|p| p.trim().parse::<usize>()).collect::<Result<_, _>>().map_err(|_| BlobError::BadParams(format!("chunk params `{s}` are not `min,avg,max`")))?;
        if n.len() != 3 {
            return Err(BlobError::BadParams(format!("chunk params `{s}` are not `min,avg,max`")));
        }
        let p = ChunkParams { min: n[0], avg: n[1], max: n[2] };
        p.validate()?;
        Ok(p)
    }
}

/// Why a blob operation was refused. The `code` is the stable, named error a client can act on.
#[derive(Debug)]
pub enum BlobError {
    InvalidName(&'static str),
    BadDigest(String),
    DigestMismatch { expected: String, actual: String },
    NotFound,
    Corrupt(String),
    BadParams(String),
    Io(io::Error),
    /// A garbage collection is running, or uploads are in flight and a collection was asked for.
    Busy(&'static str),
}

impl BlobError {
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            BlobError::InvalidName(_) => "invalid_name",
            BlobError::BadDigest(_) => "bad_digest",
            BlobError::DigestMismatch { .. } => "digest_mismatch",
            BlobError::NotFound => "not_found",
            BlobError::Corrupt(_) => "corrupt",
            BlobError::BadParams(_) => "bad_params",
            BlobError::Io(_) => "io",
            BlobError::Busy(_) => "busy",
        }
    }
}

impl std::fmt::Display for BlobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BlobError::InvalidName(why) => write!(f, "invalid blob name: {why}"),
            BlobError::BadDigest(d) => write!(f, "bad digest: {d}"),
            BlobError::DigestMismatch { expected, actual } => write!(f, "digest mismatch: expected sha256 {expected}, the body hashes to {actual}"),
            BlobError::NotFound => write!(f, "no such blob"),
            BlobError::Corrupt(why) => write!(f, "corrupt blob store: {why}"),
            BlobError::BadParams(why) => write!(f, "{why}"),
            BlobError::Io(e) => write!(f, "io: {e}"),
            BlobError::Busy(why) => write!(f, "busy: {why}"),
        }
    }
}

impl std::error::Error for BlobError {}

impl From<io::Error> for BlobError {
    fn from(e: io::Error) -> Self {
        BlobError::Io(e)
    }
}

impl From<iotadb_log::WriterError> for BlobError {
    fn from(e: iotadb_log::WriterError) -> Self {
        BlobError::Io(io::Error::other(e.to_string()))
    }
}

/// The name contract, checked at the point of use, on the RAW name (no percent-decoding happens anywhere before it).
///
/// `^[0-9A-Za-z_./:-]{1,200}$`, and in addition: no `..` anywhere, no leading `/`, no trailing `/`, no empty (`//`) or `.`
/// segment, and no trailing `/mount` segment (that suffix is the mount route). `%`, controls, spaces, backslashes and
/// non-ASCII fail the character class.
pub fn validate_name(name: &str) -> Result<(), BlobError> {
    if name.is_empty() {
        return Err(BlobError::InvalidName("empty"));
    }
    if name.len() > MAX_NAME_LEN {
        return Err(BlobError::InvalidName("longer than 200 bytes"));
    }
    if !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b':' | b'-')) {
        return Err(BlobError::InvalidName("characters outside [0-9A-Za-z_./:-]"));
    }
    if name.contains("..") {
        return Err(BlobError::InvalidName("contains `..`"));
    }
    if name.starts_with('/') {
        return Err(BlobError::InvalidName("leading `/`"));
    }
    if name.ends_with('/') || name.contains("//") {
        return Err(BlobError::InvalidName("empty path segment"));
    }
    if name.split('/').any(|s| s == ".") {
        return Err(BlobError::InvalidName("`.` segment"));
    }
    if name.ends_with("/mount") || name == "mount" {
        return Err(BlobError::InvalidName("`mount` is the mount route's segment"));
    }
    Ok(())
}

/// A lowercase 64-hex SHA-256, optionally written `sha256:<hex>`.
pub fn parse_sha256(s: &str) -> Result<String, BlobError> {
    let hex = s.strip_prefix("sha256:").unwrap_or(s);
    if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(BlobError::BadDigest("expected 64 lowercase hex characters (optionally `sha256:` prefixed)".into()));
    }
    Ok(hex.to_string())
}

// ── the incremental chunker ─────────────────────────────────────────────────────────────────────────────────────────

/// [`crate::find_boundaries`], fed in pieces: the same boundaries however the input is split (tested).
pub struct StreamChunker {
    min: usize,
    mask: u64,
    max: usize,
    buf: Vec<u8>,
    h: u64,
}

impl StreamChunker {
    #[must_use]
    pub fn new(p: ChunkParams) -> Self {
        StreamChunker { min: p.min, mask: p.avg.next_power_of_two() as u64 - 1, max: p.max, buf: Vec::new(), h: 0 }
    }

    /// Feed bytes; `emit` is called with each completed chunk, in order.
    pub fn push(&mut self, data: &[u8], emit: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        let table = crate::gear_table();
        let mut i = 0;
        while i < data.len() {
            let start_size = self.buf.len();
            let mut cut = None;
            let mut j = i;
            while j < data.len() {
                self.h = self.h.wrapping_shl(1).wrapping_add(table[data[j] as usize]);
                let size = start_size + (j - i) + 1;
                if (size >= self.min && (self.h & self.mask) == 0) || size >= self.max {
                    cut = Some(j + 1);
                    break;
                }
                j += 1;
            }
            match cut {
                Some(end) => {
                    self.buf.extend_from_slice(&data[i..end]);
                    emit(&self.buf)?;
                    self.buf.clear();
                    self.h = 0;
                    i = end;
                }
                None => {
                    self.buf.extend_from_slice(&data[i..]);
                    i = data.len();
                }
            }
        }
        Ok(())
    }

    /// The final partial chunk, if any.
    pub fn finish(&mut self, emit: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        if !self.buf.is_empty() {
            emit(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }
}

// ── the manifest ────────────────────────────────────────────────────────────────────────────────────────────────────

/// What a name points at. The text form is line-oriented, hex only, and ends with an `end` line; the file is named by
/// the BLAKE3 of exactly these bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub size: u64,
    pub sha256: String,
    /// `(BLAKE3 hex, byte length)` in order.
    pub chunks: Vec<(String, u64)>,
}

const MANIFEST_MAGIC: &str = "iotadb-blob-manifest v1";

impl Manifest {
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut s = format!("{MANIFEST_MAGIC}\nsize {}\nsha256 {}\nchunks {}\n", self.size, self.sha256, self.chunks.len());
        for (h, n) in &self.chunks {
            s.push_str(&format!("{h} {n}\n"));
        }
        s.push_str("end\n");
        s.into_bytes()
    }

    #[must_use]
    pub fn hash(&self) -> String {
        to_hex(&blake3(&self.encode()))
    }

    pub fn decode(bytes: &[u8]) -> Result<Manifest, BlobError> {
        let bad = |w: &str| BlobError::Corrupt(format!("manifest: {w}"));
        let text = std::str::from_utf8(bytes).map_err(|_| bad("not utf-8"))?;
        let mut lines = text.lines();
        if lines.next() != Some(MANIFEST_MAGIC) {
            return Err(bad("bad magic"));
        }
        let field = |l: Option<&str>, key: &str| -> Result<String, BlobError> {
            l.and_then(|l| l.strip_prefix(key)).and_then(|l| l.strip_prefix(' ')).map(str::to_string).ok_or_else(|| bad(&format!("missing `{key}`")))
        };
        let size: u64 = field(lines.next(), "size")?.parse().map_err(|_| bad("size"))?;
        let sha256 = parse_sha256(&field(lines.next(), "sha256")?).map_err(|_| bad("sha256"))?;
        let n: usize = field(lines.next(), "chunks")?.parse().map_err(|_| bad("chunk count"))?;
        let mut chunks = Vec::new();
        let mut sum = 0u64;
        for _ in 0..n {
            let l = lines.next().ok_or_else(|| bad("truncated chunk list"))?;
            let (h, len) = l.split_once(' ').ok_or_else(|| bad("chunk line"))?;
            if h.len() != 64 || !h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(bad("chunk hash"));
            }
            let len: u64 = len.parse().map_err(|_| bad("chunk length"))?;
            sum = sum.checked_add(len).ok_or_else(|| bad("size overflow"))?;
            chunks.push((h.to_string(), len));
        }
        if lines.next() != Some("end") || lines.next().is_some() {
            return Err(bad("missing `end`"));
        }
        if sum != size {
            return Err(bad("chunk lengths do not sum to size"));
        }
        Ok(Manifest { size, sha256, chunks })
    }
}

/// What `stat` reports for a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobInfo {
    pub size: u64,
    pub sha256: String,
    pub chunks: usize,
    pub manifest: String,
}

// ── mutation seam ───────────────────────────────────────────────────────────────────────────────────────────────────

/// One deliberate defect, for the mutation table. `None` is production. Production [`BlobStore::open`] only ever sets
/// one through `IOTADB_MUTANT` in a `mutants` (debug) build; tests set it explicitly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutant {
    None,
    /// `finish` moves the ref without comparing the digest.
    SkipDigestCheck,
    /// The ref moves after the FIRST chunk, before the rest are written.
    RefEarly,
    /// Chunk reads do not re-hash.
    SkipReverify,
    /// A range read reads every chunk of the object.
    RangeWhole,
    /// `mount` writes a copy of the manifest under a new file.
    MountCopy,
    /// Names are not validated.
    NoNameValidation,
    /// GC treats no chunk as live.
    GcSweepLive,
    /// GC removes nothing.
    GcNoSweep,
    /// GC carries on past a live manifest it cannot read.
    GcIgnoreUnreadable,
}

impl Mutant {
    #[must_use]
    pub fn from_env() -> Mutant {
        const ALL: [(&str, Mutant); 9] = [
            ("blob-skip-digest-check", Mutant::SkipDigestCheck),
            ("blob-ref-early", Mutant::RefEarly),
            ("blob-skip-reverify", Mutant::SkipReverify),
            ("blob-range-whole", Mutant::RangeWhole),
            ("blob-mount-copy", Mutant::MountCopy),
            ("blob-no-name-validation", Mutant::NoNameValidation),
            ("blob-gc-sweep-live", Mutant::GcSweepLive),
            ("blob-gc-no-sweep", Mutant::GcNoSweep),
            ("blob-gc-ignore-unreadable", Mutant::GcIgnoreUnreadable),
        ];
        ALL.iter().find(|(n, _)| crate::mutant::active(n)).map_or(Mutant::None, |(_, m)| *m)
    }
}

// ── the store ───────────────────────────────────────────────────────────────────────────────────────────────────────

struct State<W: Writer> {
    refs: HashMap<String, String>,
    log: Log<W>,
}

struct Inner<F: FsOps, W: Writer> {
    root: PathBuf,
    params: ChunkParams,
    fs: F,
    defect: Defect,
    mutant: Mutant,
    state: Mutex<State<W>>,
    /// How many times a mutated branch ran: a mutant that never applies must fail the selftest.
    applied: AtomicU64,
    chunks_read: AtomicU64,
    /// Uploads begun and not yet finished or dropped; a collection refuses to run while any is in flight.
    active: Arc<AtomicUsize>,
    gc_running: AtomicBool,
}

/// The blob store. Cheap to clone (a shared handle). All methods block on disk: call them from a blocking thread.
pub struct BlobStore<F: FsOps + Clone + Send + Sync + 'static = RealFs, W: Writer + Send + 'static = FileWriter> {
    inner: Arc<Inner<F, W>>,
    /// The single-writer lock (`blob/refs.lock`), held for the life of every clone of a store opened by [`BlobStore::open`].
    lock: Option<Arc<std::fs::File>>,
}

impl<F: FsOps + Clone + Send + Sync + 'static, W: Writer + Send + 'static> Clone for BlobStore<F, W> {
    fn clone(&self) -> Self {
        BlobStore { inner: self.inner.clone(), lock: self.lock.clone() }
    }
}

/// Take the exclusive single-writer lock of a blob directory (`refs.lock`). A second server, or a GC run, on the same
/// directory is refused instead of interleaving appends with this one.
pub fn take_lock(root: &Path) -> Result<std::fs::File, BlobError> {
    std::fs::create_dir_all(root)?;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(root.join("refs.lock"))?;
    f.try_lock().map_err(|e| BlobError::Io(io::Error::new(io::ErrorKind::WouldBlock, format!("blob store {} is already open in another process ({e})", root.display()))))?;
    Ok(f)
}

impl BlobStore {
    /// Open (creating if needed) the blob store under `data_dir/blob`, replaying `refs.log`. The data directory is the
    /// server's `IOTADB_DATA_DIR`.
    pub fn open(data_dir: &Path, params: ChunkParams) -> Result<BlobStore, BlobError> {
        let root = data_dir.join("blob");
        std::fs::create_dir_all(&root)?;
        let lock = take_lock(&root)?;
        refuse_midfile_damage(&root.join("refs.log"))?;
        let writer = FileWriter::open_append(root.join("refs.log"))?;
        let mut store = Self::open_with(data_dir, params, RealFs, Defect::None, Mutant::from_env(), writer, FsyncPolicy::EveryRecord)?;
        store.lock = Some(Arc::new(lock));
        Ok(store)
    }
}

impl<F: FsOps + Clone + Send + Sync + 'static, W: Writer + Send + 'static> BlobStore<F, W> {
    /// [`BlobStore::open`] with every seam explicit: the file system, the write-order defect, the mutant, the journal's
    /// writer and its fsync policy. Production passes `RealFs`, `Defect::None`, `Mutant::None`, a `FileWriter` and
    /// `EveryRecord`.
    #[allow(clippy::too_many_arguments)]
    pub fn open_with(data_dir: &Path, params: ChunkParams, mut fs: F, defect: Defect, mutant: Mutant, writer: W, policy: FsyncPolicy) -> Result<Self, BlobError> {
        params.validate()?;
        let root = data_dir.join("blob");
        refuse_midfile_damage(&root.join("refs.log"))?;
        let mut dirty = BTreeSet::new();
        for d in [root.clone(), root.join("chunks"), root.join("manifests")] {
            durable_fs::create_dir_all_staged(&mut fs, &d, &mut dirty)?;
        }
        durable_fs::sync_dirs(&mut fs, &mut dirty, Defect::None)?;
        let (log, _report) = Log::open(writer, root.join("refs.log"), policy)?;
        // The journal file itself is a directory entry: make its creation durable before any record relies on it.
        fs.sync_dir(&root)?;
        let mut refs = HashMap::new();
        for rec in log.read_from(0) {
            let rec = rec.map_err(|e| BlobError::Corrupt(format!("refs.log: {e:?}")))?;
            apply_record(&mut refs, &rec.payload)?;
        }
        Ok(BlobStore { inner: Arc::new(Inner { root, params, fs, defect, mutant, state: Mutex::new(State { refs, log }), applied: AtomicU64::new(0), chunks_read: AtomicU64::new(0), active: Arc::new(AtomicUsize::new(0)), gc_running: AtomicBool::new(false) }), lock: None })
    }

    #[must_use]
    pub fn params(&self) -> ChunkParams {
        self.inner.params
    }

    /// How many times this store's mutated branch ran (0 for `Mutant::None`).
    #[must_use]
    pub fn mutant_applied(&self) -> u64 {
        self.inner.applied.load(Ordering::SeqCst)
    }

    /// Chunk files read by reads so far (a range read must read only the chunks it overlaps).
    #[must_use]
    pub fn chunks_read(&self) -> u64 {
        self.inner.chunks_read.load(Ordering::SeqCst)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<W>> {
        self.inner.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn check_name(&self, name: &str) -> Result<(), BlobError> {
        if self.inner.mutant == Mutant::NoNameValidation {
            self.inner.applied.fetch_add(1, Ordering::SeqCst);
            return if name.is_empty() { Err(BlobError::InvalidName("empty")) } else { Ok(()) };
        }
        validate_name(name)
    }

    /// Start an upload of `name` that must hash to `expected_sha256`. Nothing is visible until [`Upload::finish`].
    pub fn begin_upload(&self, name: &str, expected_sha256: &str) -> Result<Upload<F, W>, BlobError> {
        self.check_name(name)?;
        let expected = parse_sha256(expected_sha256)?;
        // Count this upload BEFORE looking at the GC flag; the collection sets its flag BEFORE looking at the count: one of
        // the two always sees the other.
        self.inner.active.fetch_add(1, Ordering::SeqCst);
        let active = ActiveGuard(self.inner.active.clone());
        if self.inner.gc_running.load(Ordering::SeqCst) {
            return Err(BlobError::Busy("a garbage collection is running; retry shortly"));
        }
        Ok(Upload { _active: active, store: self.clone(), name: name.to_string(), expected, sha: Sha256::new(), chunker: StreamChunker::new(self.inner.params), chunks: Vec::new(), total: 0, early_done: false })
    }

    /// Store one chunk durably, deduplicated by content. Returns its BLAKE3 hex.
    fn put_chunk(&self, bytes: &[u8]) -> io::Result<String> {
        let hash = to_hex(&blake3(bytes));
        let path = chunk_file(&self.inner.root, &hash);
        let mut fs = self.inner.fs.clone();
        if fs.file_len(&path) == Some(bytes.len() as u64) {
            return Ok(hash);
        }
        let mut dirty = BTreeSet::new();
        if let Some(parent) = path.parent() {
            durable_fs::create_dir_all_staged(&mut fs, parent, &mut dirty)?;
        }
        durable_fs::write_file_staged(&mut fs, &path, bytes, self.inner.defect, &mut dirty)?;
        durable_fs::sync_dirs(&mut fs, &mut dirty, self.inner.defect)?;
        Ok(hash)
    }

    fn put_manifest(&self, m: &Manifest) -> io::Result<String> {
        let bytes = m.encode();
        let hash = to_hex(&blake3(&bytes));
        let path = manifest_file(&self.inner.root, &hash);
        let mut fs = self.inner.fs.clone();
        if fs.file_len(&path).is_some() {
            return Ok(hash);
        }
        let mut dirty = BTreeSet::new();
        if let Some(parent) = path.parent() {
            durable_fs::create_dir_all_staged(&mut fs, parent, &mut dirty)?;
        }
        durable_fs::write_file_staged(&mut fs, &path, &bytes, self.inner.defect, &mut dirty)?;
        durable_fs::sync_dirs(&mut fs, &mut dirty, self.inner.defect)?;
        Ok(hash)
    }

    fn load_manifest(&self, hash: &str) -> Result<Manifest, BlobError> {
        let bytes = std::fs::read(manifest_file(&self.inner.root, hash)).map_err(|e| BlobError::Corrupt(format!("manifest {hash}: {e}")))?;
        if to_hex(&blake3(&bytes)) != hash {
            return Err(BlobError::Corrupt(format!("manifest {hash} does not hash to its name")));
        }
        Manifest::decode(&bytes)
    }

    /// The ONE ref move: a durable journal record, then the in-memory index.
    fn move_ref(&self, name: &str, manifest: &str) -> Result<(), BlobError> {
        let mut st = self.lock();
        st.log.append(format!("S\t{name}\t{manifest}").as_bytes())?;
        st.refs.insert(name.to_string(), manifest.to_string());
        Ok(())
    }

    fn manifest_of(&self, name: &str) -> Result<Manifest, BlobError> {
        self.check_name(name)?;
        let hash = self.lock().refs.get(name).cloned().ok_or(BlobError::NotFound)?;
        self.load_manifest(&hash)
    }

    /// Existence and size by name (HEAD).
    pub fn stat(&self, name: &str) -> Result<BlobInfo, BlobError> {
        self.check_name(name)?;
        let hash = self.lock().refs.get(name).cloned().ok_or(BlobError::NotFound)?;
        let m = self.load_manifest(&hash)?;
        Ok(BlobInfo { size: m.size, sha256: m.sha256, chunks: m.chunks.len(), manifest: hash })
    }

    /// Stream bytes `start..=end` (inclusive, `end < size`) of the blob to `sink`, one chunk at a time: RAM is one chunk.
    /// Every chunk read is re-hashed; a mismatch is `Corrupt` and nothing further is delivered.
    pub fn read_range(&self, name: &str, start: u64, end: u64, sink: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> Result<(), BlobError> {
        let m = self.manifest_of(name)?;
        if m.size == 0 || start > end || end >= m.size {
            return Err(BlobError::Corrupt("range outside the blob".into()));
        }
        let mut offsets = Vec::with_capacity(m.chunks.len());
        let mut at = 0u64;
        for (_, n) in &m.chunks {
            offsets.push(at);
            at += n;
        }
        let first = offsets.partition_point(|&o| o <= start) - 1;
        let whole = self.inner.mutant == Mutant::RangeWhole;
        if whole {
            self.inner.applied.fetch_add(1, Ordering::SeqCst);
        }
        let mut buf: Vec<u8> = Vec::new();
        for (idx, (hash, len)) in m.chunks.iter().enumerate().skip(if whole { 0 } else { first }) {
            let off = offsets[idx];
            if !whole && off > end {
                break;
            }
            buf.clear();
            self.read_chunk_into(hash, *len, &mut buf)?;
            let lo = start.saturating_sub(off).min(*len) as usize;
            let hi = (end + 1).saturating_sub(off).min(*len) as usize;
            if off <= end && off + len > start && lo < hi {
                sink(&buf[lo..hi]).map_err(BlobError::Io)?;
            }
        }
        Ok(())
    }

    fn read_chunk_into(&self, hash: &str, len: u64, buf: &mut Vec<u8>) -> Result<(), BlobError> {
        use std::io::Read;
        self.inner.chunks_read.fetch_add(1, Ordering::SeqCst);
        let mut f = std::fs::File::open(chunk_file(&self.inner.root, hash)).map_err(|e| BlobError::Corrupt(format!("chunk {hash}: {e}")))?;
        f.read_to_end(buf).map_err(BlobError::Io)?;
        if buf.len() as u64 != len {
            return Err(BlobError::Corrupt(format!("chunk {hash} is {} bytes, the manifest says {len}", buf.len())));
        }
        if self.inner.mutant == Mutant::SkipReverify {
            self.inner.applied.fetch_add(1, Ordering::SeqCst);
        } else if to_hex(&blake3(buf)) != hash {
            return Err(BlobError::Corrupt(format!("chunk {hash} does not hash to its name")));
        }
        Ok(())
    }

    /// Remove the NAME. The chunks and the manifest stay on disk until a garbage collector exists.
    pub fn delete(&self, name: &str) -> Result<(), BlobError> {
        self.check_name(name)?;
        let mut st = self.lock();
        if !st.refs.contains_key(name) {
            return Err(BlobError::NotFound);
        }
        st.log.append(format!("D\t{name}").as_bytes())?;
        st.refs.remove(name);
        Ok(())
    }

    /// `dst` becomes another name for `src`'s content: one journal record, no chunk or manifest bytes copied.
    pub fn mount(&self, dst: &str, src: &str) -> Result<BlobInfo, BlobError> {
        self.check_name(dst)?;
        let info = self.stat(src)?;
        if self.inner.mutant == Mutant::MountCopy {
            self.inner.applied.fetch_add(1, Ordering::SeqCst);
            let bytes = std::fs::read(manifest_file(&self.inner.root, &info.manifest))?;
            std::fs::write(self.inner.root.join("manifests").join(format!("copy-{}", dst.replace('/', "_"))), bytes)?;
        }
        self.move_ref(dst, &info.manifest)?;
        Ok(info)
    }

    /// Every live name with its manifest hash, sorted (for GC and listing).
    #[must_use]
    pub fn names(&self) -> Vec<(String, String)> {
        let mut v: Vec<_> = self.lock().refs.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        v.sort();
        v
    }

    /// Mark-sweep garbage collection of chunks and manifests no name reaches.
    ///
    /// MARK: every name's manifest is loaded and its chunks are the live set. A live manifest that cannot be read or
    /// decoded ABORTS the collection with nothing removed (liveness cannot be proved, so nothing is unreferenced).
    /// SWEEP: every chunk file not in the live set, every manifest file no name points at, and every stranded temp file is
    /// removed. Files whose names are not 64 lowercase hex (in a 2 + 62 bucket) are not ours and are left alone.
    ///
    /// SAFE TO KILL: only unreferenced files are ever removed, one at a time, so a kill at any point leaves a store in
    /// which every name still reads; running the collection again finishes the job. It refuses while an upload is in
    /// flight (`Busy`), and uploads are refused while it runs. The store's `refs.lock` is what keeps another process out
    /// (see `iotadb-blob-gc`): run it with the server stopped.
    pub fn gc(&self, opts: GcOptions) -> Result<GcReport, BlobError> {
        let inner = &self.inner;
        if inner.gc_running.swap(true, Ordering::SeqCst) {
            return Err(BlobError::Busy("a garbage collection is already running"));
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _reset = Reset(&inner.gc_running);
        if inner.active.load(Ordering::SeqCst) > 0 {
            return Err(BlobError::Busy("uploads are in flight"));
        }
        // Names can only be added now by a mount of a name in this snapshot (uploads are refused), so the snapshot's live set
        // covers every name that can exist while the sweep runs.
        let refs = self.names();
        let mut report = GcReport { live_blobs: refs.len(), dry_run: opts.dry_run, ..GcReport::default() };
        let mut live_manifests: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut live_chunks: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (_, mh) in &refs {
            if !live_manifests.insert(mh.clone()) {
                continue;
            }
            match self.load_manifest(mh) {
                Ok(m) => live_chunks.extend(m.chunks.into_iter().map(|(h, _)| h)),
                Err(_) if inner.mutant == Mutant::GcIgnoreUnreadable => {
                    inner.applied.fetch_add(1, Ordering::SeqCst);
                }
                Err(e) => return Err(BlobError::Corrupt(format!("garbage collection aborted, nothing removed: a live manifest is unreadable ({e})"))),
            }
        }
        report.live_manifests = live_manifests.len();
        report.live_chunks = live_chunks.len();
        report.missing_live_chunks = live_chunks.iter().filter(|h| !chunk_file(&inner.root, h).is_file()).count();
        let sweep_live = inner.mutant == Mutant::GcSweepLive;
        let no_sweep = inner.mutant == Mutant::GcNoSweep;
        for (kind, live) in [("chunks", &live_chunks), ("manifests", &live_manifests)] {
            let Ok(buckets) = std::fs::read_dir(inner.root.join(kind)) else { continue };
            for bucket in buckets.flatten() {
                let bname = bucket.file_name().to_string_lossy().to_string();
                let Ok(files) = std::fs::read_dir(bucket.path()) else { continue };
                for file in files.flatten() {
                    let fname = file.file_name().to_string_lossy().to_string();
                    let Ok(meta) = file.metadata() else { continue };
                    let tmp = durable_fs::is_tmp_name(&fname);
                    let hash = format!("{bname}{fname}");
                    let ours = meta.is_file() && bname.len() == 2 && is_hex(&bname) && (tmp || (fname.len() == 62 && is_hex(&fname)));
                    if !ours {
                        report.foreign_files += 1;
                        continue;
                    }
                    let is_live = !tmp && live.contains(&hash);
                    if is_live && !sweep_live {
                        continue;
                    }
                    if no_sweep {
                        inner.applied.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    if is_live {
                        inner.applied.fetch_add(1, Ordering::SeqCst);
                    }
                    if !opts.dry_run {
                        match std::fs::remove_file(file.path()) {
                            Ok(()) => {}
                            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                            Err(e) => return Err(BlobError::Io(e)),
                        }
                        if let Some(d) = opts.throttle {
                            std::thread::sleep(d);
                        }
                    }
                    match (kind, tmp) {
                        (_, true) => report.removed_tmp += 1,
                        ("chunks", false) => {
                            report.removed_chunks += 1;
                            report.removed_chunk_bytes += meta.len();
                        }
                        _ => report.removed_manifests += 1,
                    }
                }
            }
        }
        Ok(report)
    }
}

/// What [`BlobStore::gc`] is asked to do.
#[derive(Clone, Copy, Debug, Default)]
pub struct GcOptions {
    /// Count what would be removed, remove nothing.
    pub dry_run: bool,
    /// Sleep this long after each removal (polite on a shared disk; also what the kill test uses to catch a run mid-way).
    pub throttle: Option<std::time::Duration>,
}

/// What a collection found and removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub live_blobs: usize,
    pub live_manifests: usize,
    pub live_chunks: usize,
    /// Chunks a live manifest names whose file is absent (corruption: reported, not repaired).
    pub missing_live_chunks: usize,
    pub removed_chunks: usize,
    pub removed_chunk_bytes: u64,
    pub removed_manifests: usize,
    pub removed_tmp: usize,
    /// Entries under chunks/ and manifests/ that are not ours (left alone).
    pub foreign_files: usize,
    pub dry_run: bool,
}

fn is_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Counts an upload in flight for as long as it lives.
struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn apply_record(refs: &mut HashMap<String, String>, payload: &[u8]) -> Result<(), BlobError> {
    let bad = || BlobError::Corrupt("refs.log: unreadable record".into());
    let text = std::str::from_utf8(payload).map_err(|_| bad())?;
    let parts: Vec<&str> = text.split('\t').collect();
    match parts.as_slice() {
        ["S", name, manifest] if manifest.len() == 64 => {
            refs.insert((*name).to_string(), (*manifest).to_string());
        }
        ["D", name] => {
            refs.remove(*name);
        }
        _ => return Err(bad()),
    }
    Ok(())
}

fn bucketed(root: &Path, kind: &str, hash: &str) -> PathBuf {
    // `hash` is always 64 lowercase hex produced here or validated by `Manifest::decode`/`apply_record`.
    root.join(kind).join(&hash[..2]).join(&hash[2..])
}

/// The lake's layout, under the blob root.
fn chunk_file(root: &Path, hash: &str) -> PathBuf {
    bucketed(root, "chunks", hash)
}

fn manifest_file(root: &Path, hash: &str) -> PathBuf {
    bucketed(root, "manifests", hash)
}

// ── a streaming upload ──────────────────────────────────────────────────────────────────────────────────────────────

/// An upload in progress. Dropping it before [`Upload::finish`] leaves no name and no ref (the chunks it wrote stay as
/// unreferenced files until GC).
pub struct Upload<F: FsOps + Clone + Send + Sync + 'static = RealFs, W: Writer + Send + 'static = FileWriter> {
    store: BlobStore<F, W>,
    name: String,
    expected: String,
    sha: Sha256,
    chunker: StreamChunker,
    chunks: Vec<(String, u64)>,
    total: u64,
    early_done: bool,
    _active: ActiveGuard,
}

impl<F: FsOps + Clone + Send + Sync + 'static, W: Writer + Send + 'static> Upload<F, W> {
    /// Feed the next bytes of the body.
    pub fn write(&mut self, data: &[u8]) -> Result<(), BlobError> {
        self.sha.update(data);
        self.total += data.len() as u64;
        let Upload { store, chunker, chunks, .. } = self;
        chunker.push(data, &mut |c| {
            let hash = store.put_chunk(c)?;
            chunks.push((hash, c.len() as u64));
            Ok(())
        })?;
        if self.store.inner.mutant == Mutant::RefEarly && !self.early_done && !self.chunks.is_empty() {
            self.early_done = true;
            self.store.inner.applied.fetch_add(1, Ordering::SeqCst);
            let partial = Manifest { size: self.chunks.iter().map(|c| c.1).sum(), sha256: self.expected.clone(), chunks: self.chunks.clone() };
            let h = self.store.put_manifest(&partial)?;
            self.store.move_ref(&self.name, &h)?;
        }
        Ok(())
    }

    /// Bytes fed so far.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.total
    }

    /// End of body: verify the digest, make the manifest durable, move the ref. On a digest mismatch NOTHING moves.
    pub fn finish(self) -> Result<BlobInfo, BlobError> {
        let Upload { store, name, expected, sha, mut chunker, mut chunks, total, _active, .. } = self;
        chunker.finish(&mut |c| {
            let hash = store.put_chunk(c)?;
            chunks.push((hash, c.len() as u64));
            Ok(())
        })?;
        let actual = to_hex(&sha.finalize());
        if store.inner.mutant == Mutant::SkipDigestCheck {
            store.inner.applied.fetch_add(1, Ordering::SeqCst);
        } else if actual != expected {
            return Err(BlobError::DigestMismatch { expected, actual });
        }
        let manifest = Manifest { size: total, sha256: actual, chunks };
        let hash = store.put_manifest(&manifest)?;
        store.move_ref(&name, &hash)?;
        Ok(BlobInfo { size: manifest.size, sha256: manifest.sha256, chunks: manifest.chunks.len(), manifest: hash })
    }
}

#[cfg(test)]
mod tests;
