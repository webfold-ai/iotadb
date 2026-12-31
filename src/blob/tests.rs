//! Engine tests for the blob face. Run with `cargo test -p iotadb --lib blob::`.

use super::*;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const P: ChunkParams = ChunkParams {
    min: 1024,
    avg: 4096,
    max: 16 * 1024,
};

fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".test-data")
        .join(format!("blob-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Incompressible, deterministic bytes (splitmix64).
fn data(seed: u64, n: usize) -> Vec<u8> {
    let mut s = seed;
    let mut out = Vec::with_capacity(n + 8);
    while out.len() < n {
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        out.extend_from_slice(&(z ^ (z >> 31)).to_le_bytes());
    }
    out.truncate(n);
    out
}

fn sha_hex(b: &[u8]) -> String {
    to_hex(&Sha256::digest(b))
}

fn open(dir: &Path, m: Mutant) -> BlobStore {
    std::fs::create_dir_all(dir.join("blob")).unwrap();
    let w = FileWriter::open_append(dir.join("blob").join("refs.log")).unwrap();
    BlobStore::open_with(dir, P, RealFs, Defect::None, m, w, FsyncPolicy::EveryRecord).unwrap()
}

fn put<F: FsOps + Clone + Send + Sync + 'static, W: Writer + Send + 'static>(
    s: &BlobStore<F, W>,
    name: &str,
    body: &[u8],
    piece: usize,
) -> Result<BlobInfo, BlobError> {
    let mut up = s.begin_upload(name, &sha_hex(body))?;
    for p in body.chunks(piece) {
        up.write(p)?;
    }
    up.finish()
}

fn read_all(s: &BlobStore, name: &str, a: u64, b: u64) -> Result<Vec<u8>, BlobError> {
    let mut out = Vec::new();
    s.read_range(name, a, b, &mut |x| {
        out.extend_from_slice(x);
        Ok(())
    })?;
    Ok(out)
}

fn count_files(dir: &Path) -> usize {
    let mut n = 0;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                n += count_files(&p);
            } else {
                n += 1;
            }
        }
    }
    n
}

fn store_files(dir: &Path) -> usize {
    count_files(&dir.join("blob").join("chunks")) + count_files(&dir.join("blob").join("manifests"))
}

#[test]
fn chunker_gives_find_boundaries_chunks_however_the_feed_is_split() {
    let d = data(1, 300_000);
    let want: Vec<Vec<u8>> = crate::chunk(&d, P.min, P.avg, P.max)
        .iter()
        .map(|c| c.to_vec())
        .collect();
    assert!(want.len() > 20, "the control needs many chunks");
    for piece in [1usize, 7, 1000, 4096, 100_000, d.len()] {
        let mut c = StreamChunker::new(P);
        let mut got: Vec<Vec<u8>> = Vec::new();
        for p in d.chunks(piece) {
            c.push(p, &mut |x| {
                got.push(x.to_vec());
                Ok(())
            })
            .unwrap();
        }
        c.finish(&mut |x| {
            got.push(x.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(got, want, "feed split {piece}");
    }
}

#[test]
#[allow(clippy::assertions_on_constants)] // the constants ARE the contract this test pins
fn blob_params_are_blob_sized_not_lake_sized() {
    assert!(DEFAULT_CHUNK_PARAMS.min >= 256 * 1024 && DEFAULT_CHUNK_PARAMS.avg >= 1024 * 1024);
    assert!(
        ChunkParams::parse("64,256,1024").is_ok(),
        "configurable per store"
    );
    assert!(
        ChunkParams::parse("0,1,2").is_err()
            && ChunkParams::parse("5,4,3").is_err()
            && ChunkParams::parse("a,b,c").is_err()
    );
}

#[test]
fn put_get_and_every_range_map_to_the_right_bytes() {
    let dir = scratch("roundtrip");
    let s = open(&dir, Mutant::None);
    let body = data(2, 1_000_003);
    let info = put(&s, "oci/blobs/sha256-abc", &body, 70_001).unwrap();
    assert_eq!(
        (info.size, info.sha256.clone()),
        (body.len() as u64, sha_hex(&body))
    );
    assert!(info.chunks > 30 && info.chunks < 1000);
    assert_eq!(s.stat("oci/blobs/sha256-abc").unwrap(), info);
    assert_eq!(
        read_all(&s, "oci/blobs/sha256-abc", 0, body.len() as u64 - 1).unwrap(),
        body
    );
    let mut z = 7u64;
    for _ in 0..200 {
        z = z
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let a = (z >> 33) % body.len() as u64;
        z = z
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let b = a + (z >> 33) % (body.len() as u64 - a);
        assert_eq!(
            read_all(&s, "oci/blobs/sha256-abc", a, b).unwrap(),
            body[a as usize..=b as usize],
            "range {a}-{b}"
        );
    }
    assert!(
        matches!(
            read_all(&s, "oci/blobs/sha256-abc", 0, body.len() as u64),
            Err(BlobError::Corrupt(_))
        ),
        "past the end is refused"
    );
    let empty = put(&s, "empty", b"", 1).unwrap();
    assert_eq!((empty.size, empty.chunks), (0, 0));
}

#[test]
fn identical_content_dedups_and_a_changed_byte_shares_most_chunks() {
    let dir = scratch("dedup");
    let s = open(&dir, Mutant::None);
    let body = data(3, 400_000);
    put(&s, "a", &body, 9999).unwrap();
    let after_a = store_files(&dir);
    put(&s, "b", &body, 1234).unwrap();
    assert_eq!(
        store_files(&dir),
        after_a,
        "same bytes, same chunks, same manifest: no new files"
    );
    let mut tweaked = body.clone();
    tweaked[200_000] ^= 1;
    put(&s, "c", &tweaked, 9999).unwrap();
    let new = store_files(&dir) - after_a;
    assert!(
        new < 8,
        "a one-byte change re-draws only the chunks around it, wrote {new} files"
    );
}

#[test]
fn verified_replays_do_not_append_refs_and_still_repair_and_survive_restart() {
    let dir = scratch("ref-replay");
    let body = data(47, 64_000);
    let journal = dir.join("blob").join("refs.log");
    let len = || std::fs::metadata(&journal).unwrap().len();
    {
        let s = open(&dir, Mutant::None);
        let info = put(&s, "a", &body, 4096).unwrap();
        let first = len();
        for _ in 0..32 {
            put(&s, "a", &body, 1000).unwrap();
            s.mount("a", "a").unwrap();
        }
        assert_eq!(len(), first, "verified unchanged ref must not append");
        let m = s.load_manifest(&info.manifest).unwrap();
        let path = chunk_file(&s.inner.root, &m.chunks[0].0);
        std::fs::write(&path, vec![0; m.chunks[0].1 as usize]).unwrap();
        put(&s, "a", &body, 4096).unwrap();
        assert_eq!(len(), first, "repair did not change ref");
        assert_eq!(read_all(&s, "a", 0, body.len() as u64 - 1).unwrap(), body);
        let other = data(48, 64_000);
        put(&s, "a", &other, 4096).unwrap();
        assert!(len() > first, "changed ref must append");
        put(&s, "a", &body, 4096).unwrap();
    }
    let s = open(&dir, Mutant::None);
    assert_eq!(read_all(&s, "a", 0, body.len() as u64 - 1).unwrap(), body);
    let before = len();
    put(&s, "a", &body, 4096).unwrap();
    assert_eq!(len(), before, "replay after reopening is also a no-op");
}

#[test]
fn restart_keeps_the_blob_and_a_wiped_directory_does_not() {
    let dir = scratch("restart");
    let body = data(4, 200_000);
    {
        let s = open(&dir, Mutant::None);
        put(&s, "kept", &body, 4096).unwrap();
        put(&s, "gone", &body, 4096).unwrap();
        s.delete("gone").unwrap();
    }
    let s = open(&dir, Mutant::None);
    assert_eq!(
        read_all(&s, "kept", 0, body.len() as u64 - 1).unwrap(),
        body
    );
    assert!(
        matches!(s.stat("gone"), Err(BlobError::NotFound)),
        "a deletion survives the restart too"
    );
    let wiped = scratch("restart-control");
    assert!(
        matches!(
            open(&wiped, Mutant::None).stat("kept"),
            Err(BlobError::NotFound)
        ),
        "control: another directory has no such blob"
    );
}

#[test]
fn an_unfinished_upload_is_invisible_before_and_after_a_restart() {
    let dir = scratch("unfinished");
    let body = data(5, 200_000);
    {
        let s = open(&dir, Mutant::None);
        let mut up = s.begin_upload("half", &sha_hex(&body)).unwrap();
        up.write(&body[..150_000]).unwrap();
        assert!(matches!(s.stat("half"), Err(BlobError::NotFound)));
        drop(up);
    }
    let s = open(&dir, Mutant::None);
    assert!(matches!(s.stat("half"), Err(BlobError::NotFound)) && s.names().is_empty());
}

#[test]
fn a_wrong_digest_is_refused_by_name_and_moves_nothing() {
    let dir = scratch("mismatch");
    let s = open(&dir, Mutant::None);
    let body = data(6, 100_000);
    let mut up = s.begin_upload("bad", &sha_hex(b"something else")).unwrap();
    up.write(&body).unwrap();
    match up.finish() {
        Err(BlobError::DigestMismatch { expected, actual }) => assert_eq!(
            (expected, actual),
            (sha_hex(b"something else"), sha_hex(&body))
        ),
        other => panic!("expected digest_mismatch, got {other:?}"),
    }
    assert!(s.names().is_empty() && matches!(s.stat("bad"), Err(BlobError::NotFound)));
    assert!(matches!(
        s.begin_upload("x", "nothex"),
        Err(BlobError::BadDigest(_))
    ));
    assert!(s
        .begin_upload("x", &format!("sha256:{}", sha_hex(b"")))
        .is_ok());
    assert!(
        s.begin_upload("x", &sha_hex(b"").to_uppercase()).is_err(),
        "uppercase hex is not the canonical form"
    );
}

#[test]
fn mount_is_a_ref_add_and_delete_removes_only_the_name() {
    let dir = scratch("mount");
    let s = open(&dir, Mutant::None);
    let body = data(7, 300_000);
    put(&s, "src", &body, 8192).unwrap();
    let before = store_files(&dir);
    let info = s.mount("dst/copy", "src").unwrap();
    assert_eq!(
        store_files(&dir),
        before,
        "mount wrote no chunk and no manifest"
    );
    assert_eq!(s.stat("dst/copy").unwrap(), info);
    assert!(matches!(s.mount("d2", "missing"), Err(BlobError::NotFound)));
    s.delete("src").unwrap();
    assert_eq!(
        store_files(&dir),
        before,
        "delete removed no bytes (no GC yet)"
    );
    assert_eq!(
        read_all(&s, "dst/copy", 0, body.len() as u64 - 1).unwrap(),
        body,
        "the mounted name still reads"
    );
    assert!(matches!(s.delete("src"), Err(BlobError::NotFound)));
}

#[test]
fn hostile_names_are_refused_per_class_with_no_side_effect() {
    let dir = scratch("names");
    let s = open(&dir, Mutant::None);
    let long = "a".repeat(201);
    let hostile: &[(&str, &str)] = &[
        ("", "empty"),
        (&long, "201 bytes"),
        ("..", "dotdot"),
        ("a/../b", "dotdot segment"),
        ("a..b", "dotdot inside a segment"),
        ("/abs", "leading slash"),
        ("a/", "trailing slash"),
        ("a//b", "empty segment"),
        ("./a", "dot segment"),
        ("a/./b", "dot segment inside"),
        ("%2e%2e/x", "percent-encoded dotdot"),
        ("a%00b", "percent-encoded NUL"),
        ("a\0b", "raw NUL"),
        ("a\nb", "newline"),
        ("a\tb", "tab (the journal's field separator)"),
        ("a\x01b", "control"),
        ("a b", "space"),
        ("a\\b", "backslash"),
        ("caf\u{e9}", "non-ascii"),
        ("a?b", "query char"),
        ("a#b", "fragment char"),
        ("x/mount", "mount route segment"),
        ("mount", "mount route segment alone"),
    ];
    for (name, class) in hostile {
        assert!(
            matches!(validate_name(name), Err(BlobError::InvalidName(_))),
            "{class}: {name:?}"
        );
        assert!(
            matches!(
                s.begin_upload(name, &sha_hex(b"")),
                Err(BlobError::InvalidName(_))
            ),
            "{class} upload"
        );
        assert!(
            matches!(s.stat(name), Err(BlobError::InvalidName(_))),
            "{class} stat"
        );
        assert!(
            matches!(s.delete(name), Err(BlobError::InvalidName(_))),
            "{class} delete"
        );
        assert!(
            matches!(s.mount(name, "x"), Err(BlobError::InvalidName(_))),
            "{class} mount dst"
        );
    }
    for ok in [
        "a",
        "A-z_0.9",
        "oci/blobs/sha256-0123",
        "sha256:abc",
        "a.b/c.d",
        &"a".repeat(200),
    ] {
        validate_name(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
    }
    assert!(
        s.names().is_empty()
            && store_files(&dir) == 0
            && std::fs::metadata(dir.join("blob").join("refs.log"))
                .unwrap()
                .len()
                == 0,
        "zero side effects"
    );
    assert!(
        !dir.join("etc").exists() && std::fs::read_dir(&dir).unwrap().count() == 1,
        "nothing but blob/ under the data dir"
    );
}

#[test]
fn manifest_decoding_refuses_damage() {
    let m = Manifest {
        size: 6,
        sha256: sha_hex(b"x"),
        chunks: vec![(to_hex(&blake3(b"abc")), 3), (to_hex(&blake3(b"def")), 3)],
    };
    assert_eq!(Manifest::decode(&m.encode()).unwrap(), m);
    let text = String::from_utf8(m.encode()).unwrap();
    for bad in [
        text.replace("size 6", "size 7"),
        text.replace("end\n", ""),
        text.replace("chunks 2", "chunks 3"),
        text.replace("v1", "v2"),
        format!("{text}extra\n"),
        text.replacen(&m.chunks[0].0, "zz", 1),
    ] {
        assert!(Manifest::decode(bad.as_bytes()).is_err(), "{bad}");
    }
}

// ── the properties, and the mutation table ──────────────────────────────────────────────────────────────────────────

type Prop = fn(&Path, Mutant) -> (Result<(), String>, u64);

fn p_digest(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    let body = data(10, 60_000);
    let mut up = s.begin_upload("n", &sha_hex(b"not the body")).unwrap();
    up.write(&body).unwrap();
    let r = up.finish();
    let res = if !matches!(r, Err(BlobError::DigestMismatch { .. })) {
        Err("a wrong digest was accepted".into())
    } else if s.stat("n").is_ok() {
        Err("a refused upload is visible".into())
    } else {
        Ok(())
    };
    (res, s.mutant_applied())
}

fn p_midupload(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    let body = data(11, 100_000);
    let mut up = s.begin_upload("n", &sha_hex(&body)).unwrap();
    up.write(&body[..80_000]).unwrap();
    let res = if s.stat("n").is_ok() {
        Err("a half-written upload is visible".into())
    } else {
        Ok(())
    };
    drop(up);
    let reopened = open(dir, Mutant::None);
    let res = res.and_then(|()| {
        if reopened.stat("n").is_ok() {
            Err("a half-written upload survives a restart".into())
        } else {
            Ok(())
        }
    });
    (res, s.mutant_applied())
}

fn p_reverify(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    let body = data(12, 50_000);
    let info = put(&s, "n", &body, 4096).unwrap();
    let mf = s.load_manifest(&info.manifest).unwrap();
    let path = chunk_file(&dir.join("blob"), &mf.chunks[1].0);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&path, bytes).unwrap();
    let res = match read_all(&s, "n", 0, body.len() as u64 - 1) {
        Err(BlobError::Corrupt(_)) => Ok(()),
        Ok(_) => Err("a flipped chunk byte was served".into()),
        Err(e) => Err(format!("wrong error {e}")),
    };
    (res, s.mutant_applied())
}

fn p_range(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    let body = data(13, 600_000);
    let info = put(&s, "n", &body, 4096).unwrap();
    let before = s.chunks_read();
    let got = read_all(&s, "n", 300_000, 300_009).unwrap();
    let read = s.chunks_read() - before;
    let res = if got != body[300_000..=300_009] {
        Err("wrong bytes".into())
    } else if read > 2 {
        Err(format!(
            "a 10-byte range read {read} of {} chunks",
            info.chunks
        ))
    } else {
        Ok(())
    };
    (res, s.mutant_applied())
}

fn p_mount(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    put(&s, "src", &data(14, 50_000), 4096).unwrap();
    let before = store_files(dir);
    s.mount("dst", "src").unwrap();
    let res = if store_files(dir) == before {
        Ok(())
    } else {
        Err("mount wrote bytes".into())
    };
    (res, s.mutant_applied())
}

fn p_names(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    let ok = ["../escape", "a/../b", "/abs", "a%2f", "x/mount"]
        .iter()
        .all(|n| s.begin_upload(n, &sha_hex(b"")).is_err());
    let res = if ok {
        Ok(())
    } else {
        Err("a hostile name was accepted".into())
    };
    (res, s.mutant_applied())
}

#[test]
fn every_mutant_turns_its_property_red_and_actually_applied() {
    let table: &[(&str, Mutant, Prop)] = &[
        ("skip-digest-check", Mutant::SkipDigestCheck, p_digest),
        ("ref-early", Mutant::RefEarly, p_midupload),
        ("skip-reverify", Mutant::SkipReverify, p_reverify),
        ("range-whole", Mutant::RangeWhole, p_range),
        ("mount-copy", Mutant::MountCopy, p_mount),
        ("no-name-validation", Mutant::NoNameValidation, p_names),
    ];
    for (name, mutant, prop) in table {
        let (green, applied) = prop(&scratch(&format!("mut-{name}-base")), Mutant::None);
        assert_eq!(
            (green.clone(), applied),
            (Ok(()), 0),
            "{name}: the property must pass on the real code and apply nothing"
        );
        let (red, applied) = prop(&scratch(&format!("mut-{name}")), *mutant);
        assert!(
            applied > 0,
            "{name}: the mutation did not apply, so this row proves nothing"
        );
        assert!(
            red.is_err(),
            "{name}: the property stayed green with the defect in place"
        );
        println!(
            "mutant {name}: applied {applied}x, red: {}",
            red.unwrap_err()
        );
    }
}

// ── write order, as a trace ─────────────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
enum Ev {
    Rename(PathBuf, PathBuf),
    SyncFile(PathBuf),
    SyncDir(PathBuf),
    LogWrite,
    LogSync,
}

#[derive(Clone)]
struct Trace(Arc<Mutex<Vec<Ev>>>);

impl FsOps for Trace {
    fn create_dir_all(&mut self, d: &Path) -> io::Result<()> {
        RealFs.create_dir_all(d)
    }
    fn write_file(&mut self, p: &Path, b: &[u8]) -> io::Result<()> {
        RealFs.write_file(p, b)
    }
    fn sync_file(&mut self, p: &Path) -> io::Result<()> {
        self.0.lock().unwrap().push(Ev::SyncFile(p.to_path_buf()));
        RealFs.sync_file(p)
    }
    fn rename(&mut self, a: &Path, b: &Path) -> io::Result<()> {
        self.0
            .lock()
            .unwrap()
            .push(Ev::Rename(a.to_path_buf(), b.to_path_buf()));
        RealFs.rename(a, b)
    }
    fn sync_dir(&mut self, d: &Path) -> io::Result<()> {
        self.0.lock().unwrap().push(Ev::SyncDir(d.to_path_buf()));
        RealFs.sync_dir(d)
    }
    fn file_len(&self, p: &Path) -> Option<u64> {
        RealFs.file_len(p)
    }
}

struct TraceWriter(FileWriter, Trace);

impl Writer for TraceWriter {
    fn write(&mut self, b: &[u8]) -> Result<(), iotadb_log::WriterError> {
        self.1 .0.lock().unwrap().push(Ev::LogWrite);
        self.0.write(b)
    }
    fn sync(&mut self) -> Result<(), iotadb_log::WriterError> {
        self.1 .0.lock().unwrap().push(Ev::LogSync);
        self.0.sync()
    }
    fn current_len(&self) -> u64 {
        self.0.current_len()
    }
    fn read_into(&self, s: u64, o: &mut [u8]) -> Result<usize, iotadb_log::WriterError> {
        self.0.read_into(s, o)
    }
    fn truncate(&mut self, l: u64) -> Result<(), iotadb_log::WriterError> {
        self.0.truncate(l)
    }
}

/// Run one upload under the trace, then check the commit protocol on it:
/// (a) every rename follows an fsync of the temp file it moves, (b) every rename's directory is fsynced before the ref
/// record is written, (c) every chunk and manifest rename precedes the ref record, (d) every ref record is fsynced.
fn commit_protocol(dir: &Path, defect: Defect, policy: FsyncPolicy) -> Result<(), String> {
    let trace = Trace(Arc::new(Mutex::new(Vec::new())));
    std::fs::create_dir_all(dir.join("blob")).unwrap();
    let w = TraceWriter(
        FileWriter::open_append(dir.join("blob").join("refs.log")).unwrap(),
        trace.clone(),
    );
    let s = BlobStore::open_with(dir, P, trace.clone(), defect, Mutant::None, w, policy).unwrap();
    let opened = trace.0.lock().unwrap().len();
    let body = data(20, 90_000);
    put(&s, "n", &body, 5000).unwrap();
    let ev: Vec<Ev> = trace.0.lock().unwrap()[opened..].to_vec();
    let first_ref = ev
        .iter()
        .position(|e| *e == Ev::LogWrite)
        .ok_or("no ref record")?;
    for (i, e) in ev.iter().enumerate() {
        if let Ev::Rename(tmp, to) = e {
            if !ev[..i].contains(&Ev::SyncFile(tmp.clone())) {
                return Err(format!(
                    "(a) {to:?} renamed before its temp file was fsynced"
                ));
            }
            if i > first_ref {
                return Err(format!("(c) {to:?} became visible after the ref record"));
            }
            let parent = to.parent().unwrap().to_path_buf();
            if !ev[i..first_ref].contains(&Ev::SyncDir(parent.clone())) {
                return Err(format!("(b) {parent:?} not fsynced before the ref record"));
            }
        }
    }
    let after = &ev[first_ref..];
    if !after.contains(&Ev::LogSync) {
        return Err("(d) the ref record was never fsynced".into());
    }
    Ok(())
}

#[test]
fn the_commit_protocol_holds_and_each_ordering_defect_breaks_it() {
    commit_protocol(
        &scratch("order-real"),
        Defect::None,
        FsyncPolicy::EveryRecord,
    )
    .expect("the real sequence satisfies the protocol");
    for (name, defect, policy) in [
        (
            "no-file-fsync",
            Defect::NoFileFsync,
            FsyncPolicy::EveryRecord,
        ),
        (
            "rename-before-fsync",
            Defect::RenameBeforeFsync,
            FsyncPolicy::EveryRecord,
        ),
        ("no-dir-fsync", Defect::NoDirFsync, FsyncPolicy::EveryRecord),
        ("ref-record-not-fsynced", Defect::None, FsyncPolicy::Manual),
    ] {
        let r = commit_protocol(&scratch(&format!("order-{name}")), defect, policy);
        assert!(
            r.is_err(),
            "{name}: the protocol check stayed green with the defect in place"
        );
        println!("defect {name}: red: {}", r.unwrap_err());
    }
}

// ── restart edge cases: a torn ref record, mid-file damage, a second opener ────────────────────────────────────────────

#[test]
fn a_torn_final_ref_record_is_dropped_and_the_store_keeps_working() {
    let dir = scratch("torn");
    {
        let s = open(&dir, Mutant::None);
        put(&s, "a", &data(30, 20_000), 4096).unwrap();
        put(&s, "b", &data(31, 20_000), 4096).unwrap();
    }
    let log = dir.join("blob").join("refs.log");
    let bytes = std::fs::read(&log).unwrap();
    for cut in [1usize, 5, 9, 20] {
        std::fs::write(&log, &bytes[..bytes.len() - cut]).unwrap();
        let s = open(&dir, Mutant::None);
        assert!(
            s.stat("a").is_ok(),
            "cut {cut}: the record before the tear survives"
        );
        assert!(
            matches!(s.stat("b"), Err(BlobError::NotFound)),
            "cut {cut}: the torn record is dropped, not half-applied"
        );
        put(&s, "c", &data(32, 5000), 1000).unwrap();
        drop(s);
        let s = open(&dir, Mutant::None);
        assert!(
            s.stat("a").is_ok() && s.stat("c").is_ok() && s.stat("b").is_err(),
            "cut {cut}: appends after recovery are durable"
        );
        std::fs::write(&log, &bytes).unwrap();
    }
}

#[test]
fn damage_in_the_middle_of_the_journal_is_refused_and_the_file_is_left_alone() {
    let dir = scratch("midfile");
    {
        let s = open(&dir, Mutant::None);
        for (i, n) in ["a", "b", "c"].iter().enumerate() {
            put(&s, n, &data(40 + i as u64, 10_000), 4096).unwrap();
        }
    }
    let log = dir.join("blob").join("refs.log");
    let mut bytes = std::fs::read(&log).unwrap();
    bytes[12] ^= 0xff; // inside the first record's payload
    std::fs::write(&log, &bytes).unwrap();
    let w = FileWriter::open_append(&log).unwrap();
    let r = BlobStore::open_with(
        &dir,
        P,
        RealFs,
        Defect::None,
        Mutant::None,
        w,
        FsyncPolicy::EveryRecord,
    );
    assert!(r.is_err(), "a journal damaged before its end must stop the store, not open it with the later names silently gone");
    assert_eq!(
        std::fs::read(&log).unwrap(),
        bytes,
        "and the file is untouched"
    );
}

#[test]
fn a_second_opener_of_one_directory_is_refused_until_the_first_lets_go() {
    let dir = scratch("lock");
    let first = BlobStore::open(&dir, P).unwrap();
    assert!(
        BlobStore::open(&dir, P).is_err(),
        "two writers would interleave their appends"
    );
    let clone = first.clone();
    drop(first);
    assert!(
        BlobStore::open(&dir, P).is_err(),
        "a live clone still holds the lock"
    );
    drop(clone);
    assert!(BlobStore::open(&dir, P).is_ok());
}

// ── journal damage rows (G1): length fields, zero tails, a damaged last record ──────────────────────────────────────────

/// Six acknowledged pushes (names of equal length, so every journal frame is 77 bytes). Returns the journal bytes and the
/// start offset of each frame.
fn six_pushes(dir: &Path) -> (PathBuf, Vec<u8>, Vec<usize>) {
    {
        let s = open(dir, Mutant::None);
        for i in 0..6 {
            put(&s, &format!("n{i}"), &data(80 + i, 3000), 1000).unwrap();
        }
    }
    let log = dir.join("blob").join("refs.log");
    let bytes = std::fs::read(&log).unwrap();
    let mut starts = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        starts.push(at);
        at += 8 + u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
            as usize;
    }
    assert_eq!((starts.len(), bytes.len()), (6, 462), "six 77-byte frames");
    (log, bytes, starts)
}

fn try_open(dir: &Path, m: Mutant) -> Result<BlobStore, BlobError> {
    let w = FileWriter::open_append(dir.join("blob").join("refs.log")).unwrap();
    BlobStore::open_with(dir, P, RealFs, Defect::None, m, w, FsyncPolicy::EveryRecord)
}

#[test]
fn a_length_field_damaged_in_the_middle_is_refused_and_the_file_is_left_alone() {
    let rows: &[(&str, usize, u32)] = &[
        ("record 2 -> 0x00010000", 2, 0x0001_0000),
        ("record 2 -> 0x01000000", 2, 0x0100_0000),
        ("record 2 -> 0x3fffffff", 2, 0x3fff_ffff),
        ("record 2 -> 0x0000ffff", 2, 0x0000_ffff),
        ("record 0 -> 0x00010000", 0, 0x0001_0000),
        ("record 0 -> 0x3fffffff", 0, 0x3fff_ffff),
        ("record 4 -> 0x00010000", 4, 0x0001_0000),
    ];
    for (tag, rec, newlen) in rows {
        let dir = scratch(&format!("lenover-{rec}-{newlen:x}"));
        let (log, mut bytes, starts) = six_pushes(&dir);
        bytes[starts[*rec]..starts[*rec] + 4].copy_from_slice(&newlen.to_be_bytes());
        std::fs::write(&log, &bytes).unwrap();
        assert!(
            try_open(&dir, Mutant::None).is_err(),
            "{tag}: the store must refuse, not open with the later names gone"
        );
        assert_eq!(
            std::fs::read(&log).unwrap(),
            bytes,
            "{tag}: and the journal is untouched"
        );
    }
    // every single-bit flip of record 2's length field
    for bit in 0..32u32 {
        let dir = scratch(&format!("lenflip-{bit}"));
        let (log, mut bytes, starts) = six_pushes(&dir);
        let at = starts[2] + (bit / 8) as usize;
        bytes[at] ^= 1 << (7 - bit % 8);
        std::fs::write(&log, &bytes).unwrap();
        assert!(
            try_open(&dir, Mutant::None).is_err(),
            "bit {bit} of record 2's length: refused"
        );
        assert_eq!(
            std::fs::read(&log).unwrap(),
            bytes,
            "bit {bit}: journal untouched"
        );
    }
}

#[test]
fn a_zero_filled_tail_is_a_torn_tail_not_damage() {
    for zeros in [1usize, 7, 8, 9, 64, 4096, 200_000] {
        let dir = scratch(&format!("zerotail-{zeros}"));
        let (log, bytes, _) = six_pushes(&dir);
        let mut z = bytes.clone();
        z.extend(std::iter::repeat_n(0u8, zeros));
        std::fs::write(&log, &z).unwrap();
        let s = try_open(&dir, Mutant::None).unwrap_or_else(|e| panic!("{zeros} zero bytes: {e}"));
        assert_eq!(
            s.names().len(),
            6,
            "{zeros} zero bytes: every acknowledged name is still there"
        );
        put(&s, "after", &data(99, 2000), 500).unwrap();
        drop(s);
        let s = try_open(&dir, Mutant::None).unwrap();
        assert_eq!(
            s.names().len(),
            7,
            "{zeros} zero bytes: an append after the recovery is durable"
        );
    }
    // control: a non-zero byte inside the "zero tail" is damage, not a tail
    let dir = scratch("zerotail-dirty");
    let (log, bytes, _) = six_pushes(&dir);
    let mut z = bytes.clone();
    z.extend(std::iter::repeat_n(0u8, 100));
    z[bytes.len() + 50] = 7;
    std::fs::write(&log, &z).unwrap();
    assert!(try_open(&dir, Mutant::None).is_err());
}

#[test]
fn a_damaged_last_record_is_dropped_and_its_bytes_are_kept() {
    // (name, edit to the journal, bytes the last frame leaves behind)
    type Edit = fn(&mut Vec<u8>, &[usize]);
    let rows: &[(&str, Edit)] = &[
        ("payload byte flipped", |b, s| b[s[5] + 20] ^= 0xff),
        ("checksum flipped", |b, s| b[s[5] + 5] ^= 0x01),
        ("length +128 (reads as cut short)", |b, s| {
            b[s[5] + 3] ^= 0x80
        }),
        ("cut short by 30 bytes", |b, _| b.truncate(b.len() - 30)),
        ("cut after the header", |b, s| b.truncate(s[5] + 8)),
    ];
    for (tag, edit) in rows {
        let dir = scratch(&format!(
            "lastrec-{}",
            tag.replace(' ', "-").replace(['(', ')', '+'], "")
        ));
        let (log, mut bytes, starts) = six_pushes(&dir);
        let intact_last = bytes[starts[5]..].to_vec();
        edit(&mut bytes, &starts);
        let damaged_last = bytes[starts[5]..].to_vec();
        std::fs::write(&log, &bytes).unwrap();
        let s = try_open(&dir, Mutant::None).unwrap_or_else(|e| panic!("{tag}: {e}"));
        assert_eq!(
            s.names().len(),
            5,
            "{tag}: the damaged last record looks like a torn write and is dropped"
        );
        let t = s
            .torn_tail()
            .unwrap_or_else(|| panic!("{tag}: the drop must be reported"))
            .clone();
        assert_eq!(
            (t.offset, t.bytes, t.zeroed),
            (starts[5] as u64, damaged_last.len() as u64, false),
            "{tag}"
        );
        let copy = t.copy.clone().expect("a copy of the dropped bytes");
        assert_eq!(
            std::fs::read(&copy).unwrap(),
            damaged_last,
            "{tag}: the dropped bytes are kept, byte for byte"
        );
        assert!(intact_last.len() >= damaged_last.len());
        put(&s, "after", &data(98, 2000), 500).unwrap();
        drop(s);
        assert_eq!(
            try_open(&dir, Mutant::None).unwrap().names().len(),
            6,
            "{tag}: appends after the recovery are durable"
        );
    }
}

fn p_journal_overshoot(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let (log, mut bytes, starts) = six_pushes(dir);
    bytes[starts[2]..starts[2] + 4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    std::fs::write(&log, &bytes).unwrap();
    match try_open(dir, m) {
        Err(_) if std::fs::read(&log).unwrap() == bytes => (Ok(()), 0),
        Err(_) => (Err("refused but changed the file".into()), 0),
        Ok(s) => (
            Err(format!(
                "opened with {} of 6 names and truncated the journal to {} bytes",
                s.names().len(),
                std::fs::metadata(&log).unwrap().len()
            )),
            s.mutant_applied(),
        ),
    }
}

fn p_dedup_repair(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    let body = data(90, 60_000);
    let info = put(&s, "a", &body, 4096).unwrap();
    let mf = s.load_manifest(&info.manifest).unwrap();
    let path = chunk_file(&dir.join("blob"), &mf.chunks[2].0);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] ^= 0xff; // same length, wrong bytes
    std::fs::write(&path, bytes).unwrap();
    put(&s, "b", &body, 4096).unwrap(); // re-push the same content
    let res = match read_all(&s, "b", 0, body.len() as u64 - 1) {
        Ok(b) if b == body => Ok(()),
        Ok(_) => Err("wrong bytes".to_string()),
        Err(e) => Err(format!(
            "a same-length damaged chunk survived a re-push of its content: {e}"
        )),
    };
    (res, s.mutant_applied())
}

fn p_mount_journaled(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    put(&s, "src", &data(91, 20_000), 4096).unwrap();
    s.mount("dst", "src").unwrap();
    let applied = s.mutant_applied();
    drop(s);
    let again = open(dir, Mutant::None);
    let res = if again.stat("dst").is_ok() {
        Ok(())
    } else {
        Err("a mount acknowledged before the restart is gone after it".to_string())
    };
    (res, applied)
}

#[test]
fn every_review_mutant_turns_its_property_red_and_actually_applied() {
    let table: &[(&str, Mutant, Prop)] = &[
        (
            "journal-unbounded",
            Mutant::JournalUnbounded,
            p_journal_overshoot,
        ),
        (
            "dedup-trusts-length",
            Mutant::DedupTrustsLength,
            p_dedup_repair,
        ),
        (
            "mount-no-journal",
            Mutant::MountNoJournal,
            p_mount_journaled,
        ),
    ];
    for (name, mutant, prop) in table {
        let (green, applied) = prop(&scratch(&format!("rev-{name}-base")), Mutant::None);
        assert_eq!(
            (green.clone(), applied),
            (Ok(()), 0),
            "{name}: the property must pass on the real code and apply nothing"
        );
        let (red, applied) = prop(&scratch(&format!("rev-{name}")), *mutant);
        assert!(
            applied > 0,
            "{name}: the mutation did not apply, so this row proves nothing"
        );
        assert!(
            red.is_err(),
            "{name}: the property stayed green with the defect in place"
        );
        println!(
            "mutant {name}: applied {applied}x, red: {}",
            red.unwrap_err()
        );
    }
}

#[test]
fn a_last_record_whose_length_exceeds_any_real_record_is_refused_not_dropped() {
    for (tag, newlen) in [
        ("+256", 77u32 + 256),
        ("65536", 0x0001_0000),
        ("1 GiB-1", 0x3fff_ffff),
        ("max+1", MAX_JOURNAL_PAYLOAD + 1),
    ] {
        let dir = scratch(&format!("lastlen-{}", tag.replace(['+', ' ', '-'], "")));
        let (log, mut bytes, starts) = six_pushes(&dir);
        bytes[starts[5]..starts[5] + 4].copy_from_slice(&newlen.to_be_bytes());
        std::fs::write(&log, &bytes).unwrap();
        assert!(
            try_open(&dir, Mutant::None).is_err(),
            "{tag}: a length no record of this journal can have is damage even in the last record"
        );
        assert_eq!(std::fs::read(&log).unwrap(), bytes, "{tag}: untouched");
    }
    // control: the largest legal length on a cut-short last record is a torn tail
    let dir = scratch("lastlen-legal");
    let (log, mut bytes, starts) = six_pushes(&dir);
    bytes[starts[5]..starts[5] + 4].copy_from_slice(&MAX_JOURNAL_PAYLOAD.to_be_bytes());
    std::fs::write(&log, &bytes).unwrap();
    assert_eq!(try_open(&dir, Mutant::None).unwrap().names().len(), 5);
}

// ── garbage collection (PR-B) ───────────────────────────────────────────────────────────────────────────────────────────

fn chunk_names(dir: &Path) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    if let Ok(buckets) = std::fs::read_dir(dir.join("blob").join("chunks")) {
        for b in buckets.flatten() {
            for f in std::fs::read_dir(b.path()).unwrap().flatten() {
                out.insert(format!(
                    "{}{}",
                    b.file_name().to_string_lossy(),
                    f.file_name().to_string_lossy()
                ));
            }
        }
    }
    out
}

fn live_hashes(blobs: &[&[u8]]) -> std::collections::BTreeSet<String> {
    blobs
        .iter()
        .flat_map(|b| {
            crate::chunk(b, P.min, P.avg, P.max)
                .into_iter()
                .map(|c| to_hex(&blake3(c)))
        })
        .collect()
}

fn p_gc(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    let a = data(50, 200_000);
    let mut b = a.clone();
    b[100_000] ^= 1;
    let c = data(52, 150_000);
    put(&s, "a", &a, 7000).unwrap();
    put(&s, "b", &b, 7000).unwrap();
    put(&s, "c", &c, 7000).unwrap();
    s.delete("c").unwrap(); // deleted: its own chunks are garbage
    let dead = data(53, 120_000);
    let mut up = s.begin_upload("aborted", &sha_hex(&dead)).unwrap();
    up.write(&dead[..90_000]).unwrap();
    drop(up); // aborted: its chunks are garbage
    let mut up = s.begin_upload("refused", &sha_hex(b"other")).unwrap();
    up.write(&data(54, 80_000)).unwrap();
    assert!(up.finish().is_err()); // refused: its chunks are garbage
    s.mount("a2", "a").unwrap();
    s.delete("a").unwrap(); // a2 keeps a's content alive
    let report = match gc_reviewed(&s) {
        Ok(r) => r,
        Err(e) => return (Err(format!("gc failed: {e}")), s.mutant_applied()),
    };
    let res = (|| {
        if read_all(&s, "a2", 0, a.len() as u64 - 1)
            .map_err(|e| format!("a live blob is unreadable after gc: {e}"))?
            != a
        {
            return Err("a live blob reads wrong bytes after gc".to_string());
        }
        if read_all(&s, "b", 0, b.len() as u64 - 1)
            .map_err(|e| format!("a live blob is unreadable after gc: {e}"))?
            != b
        {
            return Err("a live blob reads wrong bytes after gc".to_string());
        }
        let want = live_hashes(&[&a, &b]);
        let got = chunk_names(dir);
        if let Some(missing) = want.difference(&got).next() {
            return Err(format!("a live chunk was removed: {missing}"));
        }
        if got.len() != want.len() {
            return Err(format!(
                "garbage is left: {} chunk files remain, {} are live",
                got.len(),
                want.len()
            ));
        }
        if report.removed_chunks == 0 {
            return Err("the report says nothing was removed".into());
        }
        Ok(())
    })();
    (res, s.mutant_applied())
}

fn p_gc_unreadable(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    put(&s, "a", &data(60, 50_000), 4096).unwrap();
    put(&s, "b", &data(61, 50_000), 4096).unwrap();
    let mh = s.stat("a").unwrap().manifest;
    std::fs::remove_file(manifest_file(&dir.join("blob"), &mh)).unwrap();
    let before = chunk_names(dir);
    let r = gc_reviewed(&s);
    let res = if r.is_ok() {
        Err("gc carried on past a live manifest it could not read".to_string())
    } else if chunk_names(dir) != before {
        Err("gc removed files although it aborted".to_string())
    } else {
        Ok(())
    };
    // the mutant's damage shows as removed files; if it did not abort and did remove, say so too
    (res, s.mutant_applied())
}

#[test]
fn gc_keeps_every_live_chunk_and_reclaims_everything_else() {
    let (r, applied) = p_gc(&scratch("gc-main"), Mutant::None);
    assert_eq!((r, applied), (Ok(()), 0));
    let (r, applied) = p_gc_unreadable(&scratch("gc-unreadable"), Mutant::None);
    assert_eq!((r, applied), (Ok(()), 0));
}

#[test]
fn every_gc_mutant_turns_its_property_red_and_actually_applied() {
    let table: &[(&str, Mutant, Prop)] = &[
        ("gc-sweep-live", Mutant::GcSweepLive, p_gc),
        ("gc-no-sweep", Mutant::GcNoSweep, p_gc),
        (
            "gc-ignore-unreadable",
            Mutant::GcIgnoreUnreadable,
            p_gc_unreadable,
        ),
    ];
    for (name, mutant, prop) in table {
        let (red, applied) = prop(&scratch(&format!("gcmut-{name}")), *mutant);
        assert!(
            applied > 0,
            "{name}: the mutation did not apply, so this row proves nothing"
        );
        assert!(
            red.is_err(),
            "{name}: the property stayed green with the defect in place"
        );
        println!(
            "mutant {name}: applied {applied}x, red: {}",
            red.unwrap_err()
        );
    }
}

#[test]
fn gc_survives_a_restart_and_a_second_run_finds_nothing() {
    let dir = scratch("gc-restart");
    let a = data(70, 100_000);
    {
        let s = open(&dir, Mutant::None);
        put(&s, "keep", &a, 4096).unwrap();
        put(&s, "drop", &data(71, 100_000), 4096).unwrap();
        s.delete("drop").unwrap();
        let r = gc_reviewed(&s).unwrap();
        assert!(r.removed_chunks > 0 && r.removed_manifests == 1, "{r:?}");
    }
    let s = open(&dir, Mutant::None);
    assert_eq!(read_all(&s, "keep", 0, a.len() as u64 - 1).unwrap(), a);
    assert!(matches!(s.stat("drop"), Err(BlobError::NotFound)));
    let again = s.gc(GcOptions::default()).unwrap();
    assert_eq!(
        (
            again.removed_chunks,
            again.removed_manifests,
            again.removed_tmp
        ),
        (0, 0, 0),
        "{again:?}"
    );
    assert_eq!(chunk_names(&dir), live_hashes(&[&a]));
}

#[test]
fn gc_dry_run_removes_nothing_and_leaves_foreign_files_alone_and_clears_temp_files() {
    let dir = scratch("gc-misc");
    let s = open(&dir, Mutant::None);
    put(&s, "live", &data(72, 50_000), 4096).unwrap();
    put(&s, "gone", &data(73, 50_000), 4096).unwrap();
    s.delete("gone").unwrap();
    let chunks = dir.join("blob").join("chunks");
    std::fs::create_dir_all(chunks.join("zz")).unwrap();
    std::fs::write(chunks.join("zz").join("not-ours"), b"x").unwrap(); // a bucket that is not hex
    std::fs::write(chunks.join("not-a-bucket-file"), b"x").unwrap();
    let bucket = std::fs::read_dir(&chunks)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir() && p.file_name().unwrap() != "zz")
        .unwrap();
    let tmp_name = format!("{}.tmp.123.4", "ab".repeat(31));
    std::fs::write(bucket.join(&tmp_name), b"half a chunk").unwrap(); // a crash-stranded temp file, the exact pattern
    std::fs::write(bucket.join("keep-me.tmp.notours"), b"x").unwrap(); // merely contains `.tmp.`: not ours
    std::fs::write(bucket.join("README"), b"x").unwrap(); // a file in a real bucket that is not a 62-hex name
    let before = count_files(&dir.join("blob"));
    let dry = s
        .gc(GcOptions {
            dry_run: true,
            ..GcOptions::default()
        })
        .unwrap();
    assert!(
        dry.dry_run && dry.removed_chunks > 0 && dry.removed_manifests == 1 && dry.removed_tmp == 1,
        "{dry:?}"
    );
    assert_eq!(
        count_files(&dir.join("blob")),
        before,
        "a dry run removes nothing"
    );
    let real = s
        .gc(GcOptions {
            expect_removed: Some(dry.planned_total()),
            ..GcOptions::default()
        })
        .unwrap();
    assert_eq!(
        (
            real.removed_chunks,
            real.removed_manifests,
            real.removed_tmp
        ),
        (dry.removed_chunks, dry.removed_manifests, dry.removed_tmp)
    );
    assert!(
        chunks.join("zz").join("not-ours").exists()
            && chunks.join("not-a-bucket-file").exists()
            && bucket.join("README").exists(),
        "files that are not ours are never touched"
    );
    assert!(!bucket.join(&tmp_name).exists() && bucket.join("keep-me.tmp.notours").exists());
    assert!(real.foreign_files >= 3, "{real:?}");
}

#[test]
fn gc_refuses_while_an_upload_is_in_flight() {
    let dir = scratch("gc-busy");
    let s = open(&dir, Mutant::None);
    let body = data(74, 30_000);
    let mut up = s.begin_upload("x", &sha_hex(&body)).unwrap();
    up.write(&body[..10_000]).unwrap();
    assert!(
        matches!(s.gc(GcOptions::default()), Err(BlobError::Busy(_))),
        "its chunks are not referenced yet: sweeping now would corrupt it"
    );
    up.write(&body[10_000..]).unwrap();
    up.finish().unwrap();
    assert!(s.gc(GcOptions::default()).is_ok());
    assert_eq!(read_all(&s, "x", 0, body.len() as u64 - 1).unwrap(), body);
    // an upload dropped without finishing releases the guard
    let up = s.begin_upload("y", &sha_hex(&body)).unwrap();
    drop(up);
    assert!(s.gc(GcOptions::default()).is_ok());
}

/// A collection the way an operator runs one that removes a lot: a dry run, then the real run with the dry run's number.
fn gc_reviewed<F: FsOps + Clone + Send + Sync + 'static, W: Writer + Send + 'static>(
    s: &BlobStore<F, W>,
) -> Result<GcReport, BlobError> {
    let dry = s.gc(GcOptions {
        dry_run: true,
        ..GcOptions::default()
    })?;
    s.gc(GcOptions {
        expect_removed: Some(dry.planned_total()),
        ..GcOptions::default()
    })
}

// ── review rows: what a collection must refuse, and what it must leave alone ────────────────────────────────────────────

fn tree_snapshot(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, p: &Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                let path = e.path();
                let ft = e.file_type().unwrap();
                if ft.is_dir() {
                    walk(base, &path, out);
                } else {
                    out.insert(
                        path.strip_prefix(base).unwrap().display().to_string(),
                        if ft.is_symlink() {
                            b"<symlink>".to_vec()
                        } else {
                            std::fs::read(&path).unwrap_or_default()
                        },
                    );
                }
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Three live blobs and the files of two deleted ones, store closed.
fn store_with_garbage(dir: &Path) -> Vec<Vec<u8>> {
    let s = open(dir, Mutant::None);
    let live: Vec<Vec<u8>> = (0..3).map(|i| data(200 + i, 40_000)).collect();
    for (i, b) in live.iter().enumerate() {
        put(&s, &format!("live{i}"), b, 4096).unwrap();
    }
    for i in 0..2 {
        put(&s, &format!("dead{i}"), &data(300 + i, 60_000), 4096).unwrap();
        s.delete(&format!("dead{i}")).unwrap();
    }
    live
}

fn p_gc_empty_gate(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    store_with_garbage(dir);
    let applied = AtomicU64::new(0);
    let before = tree_snapshot(&dir.join("blob"));
    // the plan if the journal really were empty, so the size gate is satisfied and only the emptiness gate is under test
    std::fs::remove_file(dir.join("blob").join("refs.log")).unwrap();
    let dry = gc_offline_with(
        dir,
        &GcOptions {
            dry_run: true,
            allow_empty: true,
            ..GcOptions::default()
        },
        Mutant::None,
        &applied,
    )
    .unwrap();
    let r = gc_offline_with(
        dir,
        &GcOptions {
            expect_removed: Some(dry.planned_total()),
            ..GcOptions::default()
        },
        m,
        &applied,
    );
    let after = tree_snapshot(&dir.join("blob"));
    let chunks_before: Vec<_> = before
        .keys()
        .filter(|k| k.starts_with("chunks") || k.starts_with("manifests"))
        .collect();
    let chunks_after: Vec<_> = after
        .keys()
        .filter(|k| k.starts_with("chunks") || k.starts_with("manifests"))
        .collect();
    let res = if !matches!(r, Err(BlobError::Refused(_))) {
        Err(format!(
            "a collection ran against a journal that names nothing ({} of {} files left)",
            chunks_after.len(),
            chunks_before.len()
        ))
    } else if chunks_after != chunks_before || dir.join("blob").join("refs.log").exists() {
        Err("the refused collection changed the store or created refs.log".to_string())
    } else {
        Ok(())
    };
    (res, applied.load(Ordering::SeqCst))
}

fn p_gc_size_gate(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    put(&s, "live", &data(210, 30_000), 4096).unwrap();
    for i in 0..4 {
        put(&s, &format!("dead{i}"), &data(310 + i, 60_000), 4096).unwrap();
        s.delete(&format!("dead{i}")).unwrap();
    }
    let before = chunk_names(dir);
    let r = s.gc(GcOptions::default());
    let res = if !matches!(r, Err(BlobError::Refused(_))) {
        Err(
            "a plan removing more than half of the files ran without the dry run's number"
                .to_string(),
        )
    } else if chunk_names(dir) != before {
        Err("the refused collection removed files".to_string())
    } else {
        Ok(())
    };
    (res, s.mutant_applied())
}

fn p_gc_symlinks(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    put(&s, "live", &data(220, 20_000), 4096).unwrap();
    put(&s, "dead", &data(221, 20_000), 4096).unwrap();
    s.delete("dead").unwrap();
    let outside = scratch("symlink-outside");
    let victim_bucket = outside.join("bucket");
    std::fs::create_dir_all(&victim_bucket).unwrap();
    let victim = victim_bucket.join("ab".repeat(31)); // a 62-hex file outside the store
    std::fs::write(&victim, b"not yours").unwrap();
    std::os::unix::fs::symlink(&victim_bucket, dir.join("blob").join("chunks").join("ee")).unwrap(); // a symlinked bucket
    let real_bucket = std::fs::read_dir(dir.join("blob").join("chunks"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir() && !p.is_symlink())
        .unwrap();
    let victim2 = outside.join("cd".repeat(31));
    std::fs::write(&victim2, b"not yours either").unwrap();
    std::os::unix::fs::symlink(&victim2, real_bucket.join("ef".repeat(31))).unwrap(); // a symlinked file inside a real bucket
    let r = gc_reviewed(&s);
    let res = if let Err(e) = r {
        Err(format!("gc failed: {e}"))
    } else if !victim.exists() || !victim2.exists() {
        Err("gc followed a symlink and deleted a file outside the store".to_string())
    } else {
        Ok(())
    };
    (res, s.mutant_applied())
}

fn p_gc_tmp_rule(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    put(&s, "live", &data(230, 20_000), 4096).unwrap();
    let bucket = std::fs::read_dir(dir.join("blob").join("chunks"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .next()
        .unwrap();
    let foreign = bucket.join("operator-note.tmp.keep");
    let ours = bucket.join(format!("{}.tmp.77.8", "12".repeat(31)));
    std::fs::write(&foreign, b"x").unwrap();
    std::fs::write(&ours, b"half").unwrap();
    let r = gc_reviewed(&s);
    let res = if let Err(e) = r {
        Err(format!("gc failed: {e}"))
    } else if !foreign.exists() {
        Err(
            "gc removed a file that is not a temp file of ours because its name contains .tmp."
                .to_string(),
        )
    } else if ours.exists() {
        Err("gc left a stranded temp file".to_string())
    } else {
        Ok(())
    };
    (res, s.mutant_applied())
}

fn p_gc_remove_errors(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    use std::os::unix::fs::PermissionsExt;
    let s = open(dir, m);
    put(&s, "live", &data(240, 20_000), 4096).unwrap();
    put(&s, "dead", &data(241, 30_000), 4096).unwrap();
    s.delete("dead").unwrap();
    // make one dead chunk undeletable: its bucket directory is not writable
    let live = live_hashes(&[&data(240, 20_000)]);
    let victim_bucket = std::fs::read_dir(dir.join("blob").join("chunks"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|b| {
            std::fs::read_dir(b).unwrap().flatten().any(|f| {
                !live.contains(&format!(
                    "{}{}",
                    b.file_name().unwrap().to_string_lossy(),
                    f.file_name().to_string_lossy()
                ))
            })
        });
    let Some(victim_bucket) = victim_bucket else {
        return (Err("no dead chunk".into()), 0);
    };
    let mut perms = std::fs::metadata(&victim_bucket).unwrap().permissions();
    perms.set_mode(0o555);
    std::fs::set_permissions(&victim_bucket, perms.clone()).unwrap();
    let probe = victim_bucket.join("probe");
    let can_write = std::fs::write(&probe, b"x").is_ok();
    if can_write {
        let _ = std::fs::remove_file(&probe);
    }
    let r = gc_reviewed(&s);
    perms.set_mode(0o755);
    std::fs::set_permissions(&victim_bucket, perms).unwrap();
    let res = if can_write {
        Err(
            "this row needs a non-root user: the directory permission did not stop a write"
                .to_string(),
        )
    } else if r.is_ok() {
        Err("a removal failed and the collection reported success".to_string())
    } else {
        Ok(())
    };
    (res, s.mutant_applied())
}

fn p_gc_guard(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    put(&s, "live", &data(250, 20_000), 4096).unwrap();
    for i in 0..600u32 {
        let name = format!("{:02x}{:062x}", i % 256, i); // valid-looking, unreferenced chunk files
        let bucket = dir.join("blob").join("chunks").join(&name[..2]);
        std::fs::create_dir_all(&bucket).unwrap();
        std::fs::write(bucket.join(&name[2..]), b"garbage").unwrap();
    }
    let dry = s
        .gc(GcOptions {
            dry_run: true,
            ..GcOptions::default()
        })
        .unwrap();
    let opts = GcOptions {
        expect_removed: Some(dry.planned_total()),
        throttle: Some(Duration::from_millis(2)),
        ..GcOptions::default()
    };
    let runner = s.clone();
    let t = std::thread::spawn(move || runner.gc(opts));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !s.gc_running() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(150)); // past the collector's own in-flight check, inside the sweep
    let (mut busy, mut accepted_while_running) = (0, 0);
    for _ in 0..20 {
        if !s.gc_running() {
            break;
        }
        match s.begin_upload("during-gc", &sha_hex(b"")) {
            Err(BlobError::Busy(_)) => busy += 1,
            Ok(up) => {
                if s.gc_running() {
                    accepted_while_running += 1;
                }
                drop(up);
            }
            Err(_) => {}
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let gc_result = t.join().unwrap();
    let res = if gc_result.is_err() {
        Err(format!(
            "the collection itself failed: {:?}",
            gc_result.err()
        ))
    } else if busy == 0 || accepted_while_running > 0 {
        Err(format!("uploads were accepted while a collection ran (busy answers {busy}, accepted {accepted_while_running})"))
    } else {
        Ok(())
    };
    (res, s.mutant_applied())
}

#[test]
fn every_gc_review_row_passes_on_the_real_code() {
    let rows: Vec<(&str, Prop)> = vec![
        ("empty gate", p_gc_empty_gate),
        ("size gate", p_gc_size_gate),
        ("tmp rule", p_gc_tmp_rule),
        ("upload guard", p_gc_guard),
        ("symlinks", p_gc_symlinks),
        ("remove errors", p_gc_remove_errors),
    ];
    for (name, prop) in rows {
        let (r, applied) = prop(
            &scratch(&format!("gcrev-{}", name.replace(' ', "-"))),
            Mutant::None,
        );
        assert_eq!((r, applied), (Ok(()), 0), "{name}");
    }
}

#[test]
fn every_gc_review_mutant_turns_its_row_red_and_actually_applied() {
    let table: Vec<(&str, Mutant, Prop)> = vec![
        ("gc-no-empty-gate", Mutant::GcNoEmptyGate, p_gc_empty_gate),
        ("gc-no-size-gate", Mutant::GcNoSizeGate, p_gc_size_gate),
        ("gc-loose-tmp", Mutant::GcLooseTmp, p_gc_tmp_rule),
        ("no-gc-guard", Mutant::NoGcGuard, p_gc_guard),
        (
            "gc-follow-symlinks",
            Mutant::GcFollowSymlinks,
            p_gc_symlinks,
        ),
        (
            "gc-ignore-remove-errors",
            Mutant::GcIgnoreRemoveErrors,
            p_gc_remove_errors,
        ),
    ];
    for (name, mutant, prop) in table {
        let (red, applied) = prop(&scratch(&format!("gcrevmut-{name}")), mutant);
        assert!(
            applied > 0,
            "{name}: the mutation did not apply, so this row proves nothing"
        );
        assert!(
            red.is_err(),
            "{name}: the row stayed green with the defect in place"
        );
        println!(
            "mutant {name}: applied {applied}x, red: {}",
            red.unwrap_err()
        );
    }
}

#[test]
fn gc_offline_is_read_only_until_it_removes_and_refuses_a_lost_journal_tail() {
    // dry run on a store whose journal has a torn tail: nothing is created, truncated or rewritten
    let dir = scratch("gc-readonly");
    store_with_garbage(&dir);
    let log = dir.join("blob").join("refs.log");
    let mut bytes = std::fs::read(&log).unwrap();
    bytes.truncate(bytes.len() - 20);
    std::fs::write(&log, &bytes).unwrap();
    let before = tree_snapshot(&dir.join("blob"));
    assert!(
        matches!(
            gc_offline(
                &dir,
                &GcOptions {
                    dry_run: true,
                    ..GcOptions::default()
                }
            ),
            Err(BlobError::Refused(_))
        ),
        "a lost journal tail is refused"
    );
    assert_eq!(
        tree_snapshot(&dir.join("blob")),
        before,
        "and the refusal changed nothing (the tail is not truncated)"
    );
    let ok = gc_offline(
        &dir,
        &GcOptions {
            dry_run: true,
            accept_torn_tail: true,
            ..GcOptions::default()
        },
    )
    .unwrap();
    assert!(ok.dry_run && ok.live_blobs > 0);
    assert_eq!(
        tree_snapshot(&dir.join("blob")),
        before,
        "a dry run is read-only even with the tail accepted"
    );
    // a missing journal is not created by a dry run
    std::fs::remove_file(&log).unwrap();
    let before = tree_snapshot(&dir.join("blob"));
    assert!(gc_offline(
        &dir,
        &GcOptions {
            dry_run: true,
            ..GcOptions::default()
        }
    )
    .is_err());
    assert!(!log.exists(), "a dry run must not create refs.log");
    assert_eq!(tree_snapshot(&dir.join("blob")), before);
    // a leftover refs.log.torn.* copy means a server start dropped a record: refused until reviewed
    let dir2 = scratch("gc-torncopy");
    store_with_garbage(&dir2);
    std::fs::write(dir2.join("blob").join("refs.log.torn.154"), b"x").unwrap();
    assert!(matches!(
        gc_offline(
            &dir2,
            &GcOptions {
                dry_run: true,
                ..GcOptions::default()
            }
        ),
        Err(BlobError::Refused(_))
    ));
    assert!(gc_offline(
        &dir2,
        &GcOptions {
            dry_run: true,
            accept_torn_tail: true,
            ..GcOptions::default()
        }
    )
    .is_ok());
}

#[test]
fn gc_expect_removed_must_match_the_plan_and_list_names_every_file() {
    let dir = scratch("gc-expect");
    let live = store_with_garbage(&dir);
    let dry = gc_offline(
        &dir,
        &GcOptions {
            dry_run: true,
            list: true,
            ..GcOptions::default()
        },
    )
    .unwrap();
    assert!(
        dry.planned_total() > 0 && dry.list.len() == dry.planned_total(),
        "{dry:?}"
    );
    assert!(dry
        .list
        .iter()
        .all(|p| p.starts_with("chunks/") || p.starts_with("manifests/")));
    let before = chunk_names(&dir);
    for wrong in [0usize, dry.planned_total() - 1, dry.planned_total() + 1] {
        let r = gc_offline(
            &dir,
            &GcOptions {
                expect_removed: Some(wrong),
                ..GcOptions::default()
            },
        );
        assert!(matches!(r, Err(BlobError::Refused(_))), "expect {wrong}");
        assert_eq!(chunk_names(&dir), before, "a wrong number removes nothing");
    }
    let done = gc_offline(
        &dir,
        &GcOptions {
            expect_removed: Some(dry.planned_total()),
            ..GcOptions::default()
        },
    )
    .unwrap();
    assert_eq!(done.planned_total(), dry.planned_total());
    assert_eq!(
        chunk_names(&dir),
        live_hashes(&live.iter().map(Vec::as_slice).collect::<Vec<_>>())
    );
}

// ── the collector's name filters (review follow-up): what is NOT a chunk file is never removed ──────────────────────────

fn p_gc_name_filters(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    let live = data(260, 20_000);
    put(&s, "live", &live, 4096).unwrap();
    let chunks = dir.join("blob").join("chunks");
    let bucket = std::fs::read_dir(&chunks)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .unwrap();
    let short61 = bucket.join("a".repeat(61)); // all hex, one character short of a chunk name
    let long63 = bucket.join("b".repeat(63)); // all hex, one character too long
    std::fs::write(&short61, b"not a chunk").unwrap();
    std::fs::write(&long63, b"not a chunk").unwrap();
    let zz = chunks.join("zz"); // a bucket that is not two hex characters
    std::fs::create_dir_all(&zz).unwrap();
    let in_zz = zz.join("cd".repeat(31)); // a well-formed 62-hex name, in the wrong kind of bucket
    std::fs::write(&in_zz, b"not a chunk").unwrap();
    let three = chunks.join("abc"); // three hex characters is not a bucket either
    std::fs::create_dir_all(&three).unwrap();
    let in_three = three.join("ef".repeat(31));
    std::fs::write(&in_three, b"not a chunk").unwrap();
    let r = gc_reviewed(&s);
    let res = match r {
        Err(e) => Err(format!("gc failed: {e}")),
        Ok(rep) => {
            let gone = [
                ("61-hex name", &short61),
                ("63-hex name", &long63),
                ("62-hex name in bucket `zz`", &in_zz),
                ("62-hex name in bucket `abc`", &in_three),
            ]
            .iter()
            .find(|(_, p)| !p.exists())
            .map(|(n, _)| *n);
            if let Some(n) = gone {
                Err(format!(
                    "gc removed a file that is not a chunk of ours: {n}"
                ))
            } else if rep.foreign_files < 4 {
                Err(format!(
                    "the report counts {} foreign files, expected at least 4",
                    rep.foreign_files
                ))
            } else if read_all(&s, "live", 0, live.len() as u64 - 1)
                .ok()
                .as_deref()
                != Some(&live[..])
            {
                Err("the live blob no longer reads".to_string())
            } else {
                Ok(())
            }
        }
    };
    (res, s.mutant_applied())
}

#[test]
fn gc_leaves_alone_names_that_are_not_chunk_files() {
    let (r, applied) = p_gc_name_filters(&scratch("gc-namefilters"), Mutant::None);
    assert_eq!((r, applied), (Ok(()), 0));
}

#[test]
fn each_gc_name_filter_mutant_turns_its_row_red_and_actually_applied() {
    for (name, mutant) in [
        ("gc-no-name-len-check", Mutant::GcNoNameLenCheck),
        ("gc-no-bucket-check", Mutant::GcNoBucketCheck),
    ] {
        let (red, applied) = p_gc_name_filters(&scratch(&format!("gcnf-{name}")), mutant);
        assert!(
            applied > 0,
            "{name}: the mutation did not apply, so this row proves nothing"
        );
        assert!(
            red.is_err(),
            "{name}: the row stayed green with the defect in place"
        );
        println!(
            "mutant {name}: applied {applied}x, red: {}",
            red.unwrap_err()
        );
    }
}
