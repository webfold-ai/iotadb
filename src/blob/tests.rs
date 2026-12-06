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

// ── garbage collection (PR-B) ───────────────────────────────────────────────────────────────────────────────────────────

fn chunk_names(dir: &Path) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    if let Ok(buckets) = std::fs::read_dir(dir.join("blob").join("chunks")) {
        for b in buckets.flatten() {
            for f in std::fs::read_dir(b.path()).unwrap().flatten() {
                out.insert(format!("{}{}", b.file_name().to_string_lossy(), f.file_name().to_string_lossy()));
            }
        }
    }
    out
}

fn live_hashes(blobs: &[&[u8]]) -> std::collections::BTreeSet<String> {
    blobs.iter().flat_map(|b| crate::chunk(b, P.min, P.avg, P.max).into_iter().map(|c| to_hex(&blake3(c)))).collect()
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
    let report = match s.gc(GcOptions::default()) {
        Ok(r) => r,
        Err(e) => return (Err(format!("gc failed: {e}")), s.mutant_applied()),
    };
    let res = (|| {
        if read_all(&s, "a2", 0, a.len() as u64 - 1).map_err(|e| format!("a live blob is unreadable after gc: {e}"))? != a {
            return Err("a live blob reads wrong bytes after gc".to_string());
        }
        if read_all(&s, "b", 0, b.len() as u64 - 1).map_err(|e| format!("a live blob is unreadable after gc: {e}"))? != b {
            return Err("a live blob reads wrong bytes after gc".to_string());
        }
        let want = live_hashes(&[&a, &b]);
        let got = chunk_names(dir);
        if let Some(missing) = want.difference(&got).next() {
            return Err(format!("a live chunk was removed: {missing}"));
        }
        if got.len() != want.len() {
            return Err(format!("garbage is left: {} chunk files remain, {} are live", got.len(), want.len()));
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
    let r = s.gc(GcOptions::default());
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
        ("gc-ignore-unreadable", Mutant::GcIgnoreUnreadable, p_gc_unreadable),
    ];
    for (name, mutant, prop) in table {
        let (red, applied) = prop(&scratch(&format!("gcmut-{name}")), *mutant);
        assert!(applied > 0, "{name}: the mutation did not apply, so this row proves nothing");
        assert!(red.is_err(), "{name}: the property stayed green with the defect in place");
        println!("mutant {name}: applied {applied}x, red: {}", red.unwrap_err());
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
        let r = s.gc(GcOptions::default()).unwrap();
        assert!(r.removed_chunks > 0 && r.removed_manifests == 1, "{r:?}");
    }
    let s = open(&dir, Mutant::None);
    assert_eq!(read_all(&s, "keep", 0, a.len() as u64 - 1).unwrap(), a);
    assert!(matches!(s.stat("drop"), Err(BlobError::NotFound)));
    let again = s.gc(GcOptions::default()).unwrap();
    assert_eq!((again.removed_chunks, again.removed_manifests, again.removed_tmp), (0, 0, 0), "{again:?}");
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
    let bucket = std::fs::read_dir(&chunks).unwrap().flatten().map(|e| e.path()).find(|p| p.is_dir() && p.file_name().unwrap() != "zz").unwrap();
    std::fs::write(bucket.join("abcdef.tmp.1.1"), b"half a chunk").unwrap(); // a crash-stranded temp file
    std::fs::write(bucket.join("README"), b"x").unwrap(); // a file in a real bucket that is not a 62-hex name
    let before = count_files(&dir.join("blob"));
    let dry = s.gc(GcOptions { dry_run: true, throttle: None }).unwrap();
    assert!(dry.dry_run && dry.removed_chunks > 0 && dry.removed_manifests == 1 && dry.removed_tmp == 1, "{dry:?}");
    assert_eq!(count_files(&dir.join("blob")), before, "a dry run removes nothing");
    let real = s.gc(GcOptions::default()).unwrap();
    assert_eq!((real.removed_chunks, real.removed_manifests, real.removed_tmp), (dry.removed_chunks, dry.removed_manifests, dry.removed_tmp));
    assert!(chunks.join("zz").join("not-ours").exists() && chunks.join("not-a-bucket-file").exists() && bucket.join("README").exists(), "files that are not ours are never touched");
    assert!(!bucket.join("abcdef.tmp.1.1").exists());
    assert!(real.foreign_files >= 2, "{real:?}");
}

#[test]
fn gc_refuses_while_an_upload_is_in_flight() {
    let dir = scratch("gc-busy");
    let s = open(&dir, Mutant::None);
    let body = data(74, 30_000);
    let mut up = s.begin_upload("x", &sha_hex(&body)).unwrap();
    up.write(&body[..10_000]).unwrap();
    assert!(matches!(s.gc(GcOptions::default()), Err(BlobError::Busy(_))), "its chunks are not referenced yet: sweeping now would corrupt it");
    up.write(&body[10_000..]).unwrap();
    up.finish().unwrap();
    assert!(s.gc(GcOptions::default()).is_ok());
    assert_eq!(read_all(&s, "x", 0, body.len() as u64 - 1).unwrap(), body);
    // an upload dropped without finishing releases the guard
    let up = s.begin_upload("y", &sha_hex(&body)).unwrap();
    drop(up);
    assert!(s.gc(GcOptions::default()).is_ok());
}
