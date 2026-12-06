//! Engine tests for the blob face. Run with `cargo test -p iotadb --lib blob::`.

use super::*;
use std::sync::{Arc, Mutex};

const P: ChunkParams = ChunkParams { min: 1024, avg: 4096, max: 16 * 1024 };

fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(".test-data").join(format!("blob-{tag}-{}", std::process::id()));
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

fn put<F: FsOps + Clone + Send + Sync + 'static, W: Writer + Send + 'static>(s: &BlobStore<F, W>, name: &str, body: &[u8], piece: usize) -> Result<BlobInfo, BlobError> {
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
    let want: Vec<Vec<u8>> = crate::chunk(&d, P.min, P.avg, P.max).iter().map(|c| c.to_vec()).collect();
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
fn blob_params_are_blob_sized_not_lake_sized() {
    assert!(DEFAULT_CHUNK_PARAMS.min >= 256 * 1024 && DEFAULT_CHUNK_PARAMS.avg >= 1024 * 1024);
    assert!(ChunkParams::parse("64,256,1024").is_ok(), "configurable per store");
    assert!(ChunkParams::parse("0,1,2").is_err() && ChunkParams::parse("5,4,3").is_err() && ChunkParams::parse("a,b,c").is_err());
}

#[test]
fn put_get_and_every_range_map_to_the_right_bytes() {
    let dir = scratch("roundtrip");
    let s = open(&dir, Mutant::None);
    let body = data(2, 1_000_003);
    let info = put(&s, "oci/blobs/sha256-abc", &body, 70_001).unwrap();
    assert_eq!((info.size, info.sha256.clone()), (body.len() as u64, sha_hex(&body)));
    assert!(info.chunks > 30 && info.chunks < 1000);
    assert_eq!(s.stat("oci/blobs/sha256-abc").unwrap(), info);
    assert_eq!(read_all(&s, "oci/blobs/sha256-abc", 0, body.len() as u64 - 1).unwrap(), body);
    let mut z = 7u64;
    for _ in 0..200 {
        z = z.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let a = (z >> 33) % body.len() as u64;
        z = z.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let b = a + (z >> 33) % (body.len() as u64 - a);
        assert_eq!(read_all(&s, "oci/blobs/sha256-abc", a, b).unwrap(), body[a as usize..=b as usize], "range {a}-{b}");
    }
    assert!(matches!(read_all(&s, "oci/blobs/sha256-abc", 0, body.len() as u64), Err(BlobError::Corrupt(_))), "past the end is refused");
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
    assert_eq!(store_files(&dir), after_a, "same bytes, same chunks, same manifest: no new files");
    let mut tweaked = body.clone();
    tweaked[200_000] ^= 1;
    put(&s, "c", &tweaked, 9999).unwrap();
    let new = store_files(&dir) - after_a;
    assert!(new < 8, "a one-byte change re-draws only the chunks around it, wrote {new} files");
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
    assert_eq!(read_all(&s, "kept", 0, body.len() as u64 - 1).unwrap(), body);
    assert!(matches!(s.stat("gone"), Err(BlobError::NotFound)), "a deletion survives the restart too");
    let wiped = scratch("restart-control");
    assert!(matches!(open(&wiped, Mutant::None).stat("kept"), Err(BlobError::NotFound)), "control: another directory has no such blob");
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
        Err(BlobError::DigestMismatch { expected, actual }) => assert_eq!((expected, actual), (sha_hex(b"something else"), sha_hex(&body))),
        other => panic!("expected digest_mismatch, got {other:?}"),
    }
    assert!(s.names().is_empty() && matches!(s.stat("bad"), Err(BlobError::NotFound)));
    assert!(matches!(s.begin_upload("x", "nothex"), Err(BlobError::BadDigest(_))));
    assert!(s.begin_upload("x", &format!("sha256:{}", sha_hex(b""))).is_ok());
    assert!(s.begin_upload("x", &sha_hex(b"").to_uppercase()).is_err(), "uppercase hex is not the canonical form");
}

#[test]
fn mount_is_a_ref_add_and_delete_removes_only_the_name() {
    let dir = scratch("mount");
    let s = open(&dir, Mutant::None);
    let body = data(7, 300_000);
    put(&s, "src", &body, 8192).unwrap();
    let before = store_files(&dir);
    let info = s.mount("dst/copy", "src").unwrap();
    assert_eq!(store_files(&dir), before, "mount wrote no chunk and no manifest");
    assert_eq!(s.stat("dst/copy").unwrap(), info);
    assert!(matches!(s.mount("d2", "missing"), Err(BlobError::NotFound)));
    s.delete("src").unwrap();
    assert_eq!(store_files(&dir), before, "delete removed no bytes (no GC yet)");
    assert_eq!(read_all(&s, "dst/copy", 0, body.len() as u64 - 1).unwrap(), body, "the mounted name still reads");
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
        assert!(matches!(validate_name(name), Err(BlobError::InvalidName(_))), "{class}: {name:?}");
        assert!(matches!(s.begin_upload(name, &sha_hex(b"")), Err(BlobError::InvalidName(_))), "{class} upload");
        assert!(matches!(s.stat(name), Err(BlobError::InvalidName(_))), "{class} stat");
        assert!(matches!(s.delete(name), Err(BlobError::InvalidName(_))), "{class} delete");
        assert!(matches!(s.mount(name, "x"), Err(BlobError::InvalidName(_))), "{class} mount dst");
    }
    for ok in ["a", "A-z_0.9", "oci/blobs/sha256-0123", "sha256:abc", "a.b/c.d", &"a".repeat(200)] {
        validate_name(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
    }
    assert!(s.names().is_empty() && store_files(&dir) == 0 && std::fs::metadata(dir.join("blob").join("refs.log")).unwrap().len() == 0, "zero side effects");
    assert!(!dir.join("etc").exists() && std::fs::read_dir(&dir).unwrap().count() == 1, "nothing but blob/ under the data dir");
}

#[test]
fn manifest_decoding_refuses_damage() {
    let m = Manifest { size: 6, sha256: sha_hex(b"x"), chunks: vec![(to_hex(&blake3(b"abc")), 3), (to_hex(&blake3(b"def")), 3)] };
    assert_eq!(Manifest::decode(&m.encode()).unwrap(), m);
    let text = String::from_utf8(m.encode()).unwrap();
    for bad in [text.replace("size 6", "size 7"), text.replace("end\n", ""), text.replace("chunks 2", "chunks 3"), text.replace("v1", "v2"), format!("{text}extra\n"), text.replacen(&m.chunks[0].0, "zz", 1)] {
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
    let res = if s.stat("n").is_ok() { Err("a half-written upload is visible".into()) } else { Ok(()) };
    drop(up);
    let reopened = open(dir, Mutant::None);
    let res = res.and_then(|()| if reopened.stat("n").is_ok() { Err("a half-written upload survives a restart".into()) } else { Ok(()) });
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
        Err(format!("a 10-byte range read {read} of {} chunks", info.chunks))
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
    let res = if store_files(dir) == before { Ok(()) } else { Err("mount wrote bytes".into()) };
    (res, s.mutant_applied())
}

fn p_names(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let s = open(dir, m);
    let ok = ["../escape", "a/../b", "/abs", "a%2f", "x/mount"].iter().all(|n| s.begin_upload(n, &sha_hex(b"")).is_err());
    let res = if ok { Ok(()) } else { Err("a hostile name was accepted".into()) };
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
        assert_eq!((green.clone(), applied), (Ok(()), 0), "{name}: the property must pass on the real code and apply nothing");
        let (red, applied) = prop(&scratch(&format!("mut-{name}")), *mutant);
        assert!(applied > 0, "{name}: the mutation did not apply, so this row proves nothing");
        assert!(red.is_err(), "{name}: the property stayed green with the defect in place");
        println!("mutant {name}: applied {applied}x, red: {}", red.unwrap_err());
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
        self.0.lock().unwrap().push(Ev::Rename(a.to_path_buf(), b.to_path_buf()));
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
    let w = TraceWriter(FileWriter::open_append(dir.join("blob").join("refs.log")).unwrap(), trace.clone());
    let s = BlobStore::open_with(dir, P, trace.clone(), defect, Mutant::None, w, policy).unwrap();
    let opened = trace.0.lock().unwrap().len();
    let body = data(20, 90_000);
    put(&s, "n", &body, 5000).unwrap();
    let ev: Vec<Ev> = trace.0.lock().unwrap()[opened..].to_vec();
    let first_ref = ev.iter().position(|e| *e == Ev::LogWrite).ok_or("no ref record")?;
    for (i, e) in ev.iter().enumerate() {
        if let Ev::Rename(tmp, to) = e {
            if !ev[..i].contains(&Ev::SyncFile(tmp.clone())) {
                return Err(format!("(a) {to:?} renamed before its temp file was fsynced"));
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
    commit_protocol(&scratch("order-real"), Defect::None, FsyncPolicy::EveryRecord).expect("the real sequence satisfies the protocol");
    for (name, defect, policy) in [
        ("no-file-fsync", Defect::NoFileFsync, FsyncPolicy::EveryRecord),
        ("rename-before-fsync", Defect::RenameBeforeFsync, FsyncPolicy::EveryRecord),
        ("no-dir-fsync", Defect::NoDirFsync, FsyncPolicy::EveryRecord),
        ("ref-record-not-fsynced", Defect::None, FsyncPolicy::Manual),
    ] {
        let r = commit_protocol(&scratch(&format!("order-{name}")), defect, policy);
        assert!(r.is_err(), "{name}: the protocol check stayed green with the defect in place");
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
        assert!(s.stat("a").is_ok(), "cut {cut}: the record before the tear survives");
        assert!(matches!(s.stat("b"), Err(BlobError::NotFound)), "cut {cut}: the torn record is dropped, not half-applied");
        put(&s, "c", &data(32, 5000), 1000).unwrap();
        drop(s);
        let s = open(&dir, Mutant::None);
        assert!(s.stat("a").is_ok() && s.stat("c").is_ok() && s.stat("b").is_err(), "cut {cut}: appends after recovery are durable");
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
    let r = BlobStore::open_with(&dir, P, RealFs, Defect::None, Mutant::None, w, FsyncPolicy::EveryRecord);
    assert!(r.is_err(), "a journal damaged before its end must stop the store, not open it with the later names silently gone");
    assert_eq!(std::fs::read(&log).unwrap(), bytes, "and the file is untouched");
}

#[test]
fn a_second_opener_of_one_directory_is_refused_until_the_first_lets_go() {
    let dir = scratch("lock");
    let first = BlobStore::open(&dir, P).unwrap();
    assert!(BlobStore::open(&dir, P).is_err(), "two writers would interleave their appends");
    let clone = first.clone();
    drop(first);
    assert!(BlobStore::open(&dir, P).is_err(), "a live clone still holds the lock");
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
        at += 8 + u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize;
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
        assert!(try_open(&dir, Mutant::None).is_err(), "{tag}: the store must refuse, not open with the later names gone");
        assert_eq!(std::fs::read(&log).unwrap(), bytes, "{tag}: and the journal is untouched");
    }
    // every single-bit flip of record 2's length field
    for bit in 0..32u32 {
        let dir = scratch(&format!("lenflip-{bit}"));
        let (log, mut bytes, starts) = six_pushes(&dir);
        let at = starts[2] + (bit / 8) as usize;
        bytes[at] ^= 1 << (7 - bit % 8);
        std::fs::write(&log, &bytes).unwrap();
        assert!(try_open(&dir, Mutant::None).is_err(), "bit {bit} of record 2's length: refused");
        assert_eq!(std::fs::read(&log).unwrap(), bytes, "bit {bit}: journal untouched");
    }
}

#[test]
fn a_zero_filled_tail_is_a_torn_tail_not_damage() {
    for zeros in [1usize, 7, 8, 9, 64, 4096, 200_000] {
        let dir = scratch(&format!("zerotail-{zeros}"));
        let (log, bytes, _) = six_pushes(&dir);
        let mut z = bytes.clone();
        z.extend(std::iter::repeat(0u8).take(zeros));
        std::fs::write(&log, &z).unwrap();
        let s = try_open(&dir, Mutant::None).unwrap_or_else(|e| panic!("{zeros} zero bytes: {e}"));
        assert_eq!(s.names().len(), 6, "{zeros} zero bytes: every acknowledged name is still there");
        put(&s, "after", &data(99, 2000), 500).unwrap();
        drop(s);
        let s = try_open(&dir, Mutant::None).unwrap();
        assert_eq!(s.names().len(), 7, "{zeros} zero bytes: an append after the recovery is durable");
    }
    // control: a non-zero byte inside the "zero tail" is damage, not a tail
    let dir = scratch("zerotail-dirty");
    let (log, bytes, _) = six_pushes(&dir);
    let mut z = bytes.clone();
    z.extend(std::iter::repeat(0u8).take(100));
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
        ("length +128 (reads as cut short)", |b, s| b[s[5] + 3] ^= 0x80),
        ("cut short by 30 bytes", |b, _| b.truncate(b.len() - 30)),
        ("cut after the header", |b, s| b.truncate(s[5] + 8)),
    ];
    for (tag, edit) in rows {
        let dir = scratch(&format!("lastrec-{}", tag.replace(' ', "-").replace(['(', ')', '+'], "")));
        let (log, mut bytes, starts) = six_pushes(&dir);
        let intact_last = bytes[starts[5]..].to_vec();
        edit(&mut bytes, &starts);
        let damaged_last = bytes[starts[5]..].to_vec();
        std::fs::write(&log, &bytes).unwrap();
        let s = try_open(&dir, Mutant::None).unwrap_or_else(|e| panic!("{tag}: {e}"));
        assert_eq!(s.names().len(), 5, "{tag}: the damaged last record looks like a torn write and is dropped");
        let t = s.torn_tail().unwrap_or_else(|| panic!("{tag}: the drop must be reported")).clone();
        assert_eq!((t.offset, t.bytes, t.zeroed), (starts[5] as u64, damaged_last.len() as u64, false), "{tag}");
        let copy = t.copy.clone().expect("a copy of the dropped bytes");
        assert_eq!(std::fs::read(&copy).unwrap(), damaged_last, "{tag}: the dropped bytes are kept, byte for byte");
        assert!(intact_last.len() >= damaged_last.len());
        put(&s, "after", &data(98, 2000), 500).unwrap();
        drop(s);
        assert_eq!(try_open(&dir, Mutant::None).unwrap().names().len(), 6, "{tag}: appends after the recovery are durable");
    }
}

fn p_journal_overshoot(dir: &Path, m: Mutant) -> (Result<(), String>, u64) {
    let (log, mut bytes, starts) = six_pushes(dir);
    bytes[starts[2]..starts[2] + 4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    std::fs::write(&log, &bytes).unwrap();
    match try_open(dir, m) {
        Err(_) if std::fs::read(&log).unwrap() == bytes => (Ok(()), 0),
        Err(_) => (Err("refused but changed the file".into()), 0),
        Ok(s) => (Err(format!("opened with {} of 6 names and truncated the journal to {} bytes", s.names().len(), std::fs::metadata(&log).unwrap().len())), s.mutant_applied()),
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
        Err(e) => Err(format!("a same-length damaged chunk survived a re-push of its content: {e}")),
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
    let res = if again.stat("dst").is_ok() { Ok(()) } else { Err("a mount acknowledged before the restart is gone after it".to_string()) };
    (res, applied)
}

#[test]
fn every_review_mutant_turns_its_property_red_and_actually_applied() {
    let table: &[(&str, Mutant, Prop)] = &[
        ("journal-unbounded", Mutant::JournalUnbounded, p_journal_overshoot),
        ("dedup-trusts-length", Mutant::DedupTrustsLength, p_dedup_repair),
        ("mount-no-journal", Mutant::MountNoJournal, p_mount_journaled),
    ];
    for (name, mutant, prop) in table {
        let (green, applied) = prop(&scratch(&format!("rev-{name}-base")), Mutant::None);
        assert_eq!((green.clone(), applied), (Ok(()), 0), "{name}: the property must pass on the real code and apply nothing");
        let (red, applied) = prop(&scratch(&format!("rev-{name}")), *mutant);
        assert!(applied > 0, "{name}: the mutation did not apply, so this row proves nothing");
        assert!(red.is_err(), "{name}: the property stayed green with the defect in place");
        println!("mutant {name}: applied {applied}x, red: {}", red.unwrap_err());
    }
}

#[test]
fn a_last_record_whose_length_exceeds_any_real_record_is_refused_not_dropped() {
    for (tag, newlen) in [("+256", 77u32 + 256), ("65536", 0x0001_0000), ("1 GiB-1", 0x3fff_ffff), ("max+1", MAX_JOURNAL_PAYLOAD + 1)] {
        let dir = scratch(&format!("lastlen-{}", tag.replace(['+', ' ', '-'], "")));
        let (log, mut bytes, starts) = six_pushes(&dir);
        bytes[starts[5]..starts[5] + 4].copy_from_slice(&newlen.to_be_bytes());
        std::fs::write(&log, &bytes).unwrap();
        assert!(try_open(&dir, Mutant::None).is_err(), "{tag}: a length no record of this journal can have is damage even in the last record");
        assert_eq!(std::fs::read(&log).unwrap(), bytes, "{tag}: untouched");
    }
    // control: the largest legal length on a cut-short last record is a torn tail
    let dir = scratch("lastlen-legal");
    let (log, mut bytes, starts) = six_pushes(&dir);
    bytes[starts[5]..starts[5] + 4].copy_from_slice(&MAX_JOURNAL_PAYLOAD.to_be_bytes());
    std::fs::write(&log, &bytes).unwrap();
    assert_eq!(try_open(&dir, Mutant::None).unwrap().names().len(), 5);
}
