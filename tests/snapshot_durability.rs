//! **G16 — snapshot durability.** One crash-sweep checker over every whole-file snapshot writer.
//!
//! The page cache hides the bug: a file written and renamed without `fsync` reads back perfectly
//! until the power goes. So the writers are run through the [`FsOps`] seam under a recorder, and
//! the recorded syscalls are replayed *as a prefix* into a crash image. The image model is
//! deliberately adversarial and follows POSIX, not ext4's mercy:
//!
//!   * a data write is durable only after `sync_file` of that file;
//!   * a create / rename / mkdir is durable only after `sync_dir` of its parent;
//!   * at a crash, a **prefix** of the not-yet-synced namespace operations may nonetheless have
//!     reached disk (`q`), and the not-yet-synced data of any inode may be dropped (`Drop`, a
//!     zero-length file), half-written (`Torn`) or intact (`Keep`).
//!
//! The case that matters is `q = all, Drop`: the rename is on disk, the data is not. A model that
//! drops *everything* un-synced cannot see rename-before-fsync — the rename vanishes too and the
//! old file comes back looking fine.
//!
//! Every crash point `t` (a prefix of the syscall trace) × every `q` × every policy is checked
//! for three clauses:
//!
//!   * **A — atomic**: each file the call writes is, in every image, absent (only if it did not
//!     exist before), exactly the old bytes, or exactly the new bytes. Never torn, never empty.
//!   * **B — durable after return**: in the image where *only* synced state survived, taken after
//!     the call returned `Ok`, every file holds the new bytes.
//!   * **C — commit order**: if a commit-point file (`manifests`, `refs`, `notes`) is visibly
//!     new, every other new file is already new — the index never points at what is not there.
//!
//! For `seal_to_dir` two more clauses run the REAL `load_from_dir` on the image:
//!
//!   * **R — reopen**: it loads, every table is the old or the new table, and every row's chunk
//!     is readable.
//!   * **D — restart compares every table**: after `Ok`, the reloaded lake's dump equals the
//!     sealed lake's dump table by table — plus the objects the SEAL itself committed (the
//!     ontology manifest's version and its chunk), which the seal's report names.
//!
//! Mutants are `Defect` values handed to the same real code; the same checker is run on
//! `Defect::None` (must be `Ok`) and on each defect (must be `Err`).

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};

use wirefold::codec::syntax::{Atom, SyntaxTerm};
use iotadb::durable_fs::{Defect, FsOps, RealFs};
use iotadb::s3_loop::seal_to_dir_local_with;
use iotadb::vector::{Metric, VectorCollection};
use iotadb::{
    load_from_dir, seal_to_dir, seal_to_dir_with, table_dumps, CountStat, Lorelake, Note,
    OntologyEvent, Property, PropertyValue, Relationship, SealReport,
};

const CHUNK: (usize, usize, usize) = (64, 256, 1024);

type Dump = Vec<(&'static str, Vec<String>)>;

/// A per-case directory under cargo's integration-test tmp dir (inside the build tree, not
/// `/tmp`), created fresh.
fn scratch(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("g16-{name}"));
    if p.exists() {
        std::fs::remove_dir_all(&p).expect("clear own scratch dir");
    }
    std::fs::create_dir_all(&p).expect("create own scratch dir");
    p
}

// ─── the recorder ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum Op {
    Mkdir(PathBuf),
    Write(PathBuf, Vec<u8>),
    SyncFile(PathBuf),
    Rename(PathBuf, PathBuf),
    SyncDir(PathBuf),
}

/// Real syscalls on the real directory (so the code under test reads its own volatile state
/// exactly as it does in production), plus a journal of every mutation.
#[derive(Default)]
struct Rec {
    real: RealFs,
    trace: Vec<Op>,
}

impl FsOps for Rec {
    fn create_dir_all(&mut self, dir: &Path) -> io::Result<()> {
        self.trace.push(Op::Mkdir(dir.to_path_buf()));
        self.real.create_dir_all(dir)
    }
    fn write_file(&mut self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.trace
            .push(Op::Write(path.to_path_buf(), bytes.to_vec()));
        self.real.write_file(path, bytes)
    }
    fn sync_file(&mut self, path: &Path) -> io::Result<()> {
        self.trace.push(Op::SyncFile(path.to_path_buf()));
        self.real.sync_file(path)
    }
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        self.trace
            .push(Op::Rename(from.to_path_buf(), to.to_path_buf()));
        self.real.rename(from, to)
    }
    fn sync_dir(&mut self, dir: &Path) -> io::Result<()> {
        self.trace.push(Op::SyncDir(dir.to_path_buf()));
        self.real.sync_dir(dir)
    }
    fn file_len(&self, path: &Path) -> Option<u64> {
        self.real.file_len(path)
    }
}

// ─── the crash model ──────────────────────────────────────────────────────────────────────────

/// A namespace operation: durable only once its parent directory is synced.
#[derive(Clone, Debug)]
enum Ns {
    Mkdir(PathBuf),
    Link(PathBuf, usize),
    Rename(PathBuf, PathBuf),
}

impl Ns {
    fn touches(&self, d: &Path) -> bool {
        match self {
            Ns::Mkdir(p) | Ns::Link(p, _) => p.parent() == Some(d),
            Ns::Rename(a, b) => a.parent() == Some(d) || b.parent() == Some(d),
        }
    }

    fn apply(&self, files: &mut BTreeMap<PathBuf, usize>, dirs: &mut BTreeSet<PathBuf>) {
        match self {
            Ns::Mkdir(p) => {
                dirs.insert(p.clone());
            }
            Ns::Link(p, i) => {
                files.insert(p.clone(), *i);
            }
            Ns::Rename(a, b) => {
                if let Some(i) = files.remove(a) {
                    files.insert(b.clone(), i);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Policy {
    /// Un-synced data is lost: a created file is zero-length.
    Drop,
    /// Half of the un-synced bytes reached disk.
    Torn,
    /// Everything reached disk.
    Keep,
}

const POLICIES: [Policy; 3] = [Policy::Drop, Policy::Torn, Policy::Keep];

/// `inodes[i] = (volatile bytes, bytes as of the last fsync)`.
#[derive(Clone, Default)]
struct Model {
    inodes: Vec<(Vec<u8>, Vec<u8>)>,
    dur_files: BTreeMap<PathBuf, usize>,
    dur_dirs: BTreeSet<PathBuf>,
    vol_files: BTreeMap<PathBuf, usize>,
    vol_dirs: BTreeSet<PathBuf>,
    pending: Vec<Ns>,
}

fn nonempty_ancestors(p: &Path) -> impl Iterator<Item = &Path> {
    p.ancestors().filter(|a| !a.as_os_str().is_empty())
}

impl Model {
    fn seed_dir(&mut self, d: &Path) {
        for a in nonempty_ancestors(d) {
            self.dur_dirs.insert(a.to_path_buf());
            self.vol_dirs.insert(a.to_path_buf());
        }
    }

    fn seed_file(&mut self, p: &Path, bytes: &[u8]) {
        self.seed_dir(p.parent().expect("seeded file has a parent"));
        let i = self.inodes.len();
        self.inodes.push((bytes.to_vec(), bytes.to_vec()));
        self.dur_files.insert(p.to_path_buf(), i);
        self.vol_files.insert(p.to_path_buf(), i);
    }

    fn step(&mut self, op: &Op) {
        match op {
            Op::Mkdir(d) => {
                let mut missing: Vec<PathBuf> = nonempty_ancestors(d)
                    .filter(|a| !self.vol_dirs.contains(*a))
                    .map(Path::to_path_buf)
                    .collect();
                missing.reverse();
                for a in missing {
                    self.vol_dirs.insert(a.clone());
                    self.pending.push(Ns::Mkdir(a));
                }
            }
            Op::Write(p, bytes) => {
                if let Some(&i) = self.vol_files.get(p) {
                    // In-place rewrite: the truncate may reach disk without the new data.
                    self.inodes[i].0 = bytes.clone();
                    self.inodes[i].1 = Vec::new();
                } else {
                    let i = self.inodes.len();
                    self.inodes.push((bytes.clone(), Vec::new()));
                    let ns = Ns::Link(p.clone(), i);
                    ns.apply(&mut self.vol_files, &mut self.vol_dirs);
                    self.pending.push(ns);
                }
            }
            Op::SyncFile(p) => {
                if let Some(&i) = self.vol_files.get(p) {
                    self.inodes[i].1 = self.inodes[i].0.clone();
                }
            }
            Op::Rename(a, b) => {
                let ns = Ns::Rename(a.clone(), b.clone());
                ns.apply(&mut self.vol_files, &mut self.vol_dirs);
                self.pending.push(ns);
            }
            Op::SyncDir(d) => {
                let Some(k) = self.pending.iter().rposition(|n| n.touches(d)) else {
                    return;
                };
                let mut keep = Vec::new();
                for (idx, n) in std::mem::take(&mut self.pending).into_iter().enumerate() {
                    if idx <= k && n.touches(d) {
                        n.apply(&mut self.dur_files, &mut self.dur_dirs);
                    } else {
                        keep.push(n);
                    }
                }
                self.pending = keep;
            }
        }
    }

    /// The disk after a crash in which the first `q` un-synced namespace operations made it.
    fn image(&self, q: usize, pol: Policy) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = self.dur_files.clone();
        let mut dirs = self.dur_dirs.clone();
        for n in &self.pending[..q] {
            n.apply(&mut files, &mut dirs);
        }
        files
            .into_iter()
            .filter(|(p, _)| nonempty_ancestors(p).skip(1).all(|a| dirs.contains(a)))
            .map(|(p, i)| {
                let (vol, dur) = &self.inodes[i];
                let bytes = if vol == dur {
                    dur.clone()
                } else {
                    match pol {
                        Policy::Drop => dur.clone(),
                        Policy::Keep => vol.clone(),
                        Policy::Torn if vol.starts_with(dur) => {
                            vol[..dur.len() + (vol.len() - dur.len()) / 2].to_vec()
                        }
                        Policy::Torn => dur.clone(),
                    }
                };
                (p, bytes)
            })
            .collect()
    }
}

// ─── a recorded run ───────────────────────────────────────────────────────────────────────────

fn is_tmp(name: &str) -> bool {
    name.contains(".tmp.")
}

fn read_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(base, &p, out);
            } else if !is_tmp(&e.file_name().to_string_lossy()) {
                let rel = p
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

struct Recorded {
    root: PathBuf,
    old: BTreeMap<String, Vec<u8>>,
    new: BTreeMap<String, Vec<u8>>,
    trace: Vec<Op>,
    model0: Model,
    /// What the writer returned. A writer that refuses to write a file it cannot write has
    /// FAILED, and that failure is the point: the checker records it instead of panicking on it,
    /// so the mutation that makes a seal refuse can be told apart from the mutation that makes it
    /// lie.
    outcome: Result<(), String>,
}

/// Run `run` against `root` (already holding whatever the OLD state is) under the recorder.
fn record(root: &Path, run: impl FnOnce(&mut Rec) -> io::Result<()>) -> Recorded {
    let old = read_tree(root);
    let mut model0 = Model::default();
    if root.exists() {
        model0.seed_dir(root);
    } else {
        model0.seed_dir(root.parent().expect("root has a parent"));
    }
    for (rel, bytes) in &old {
        model0.seed_file(&root.join(rel), bytes);
    }
    let mut rec = Rec::default();
    let outcome = run(&mut rec).map_err(|e| e.to_string());
    let new = read_tree(root);
    Recorded {
        root: root.to_path_buf(),
        old,
        new,
        trace: rec.trace,
        model0,
        outcome,
    }
}

#[derive(Clone, Copy, Debug)]
struct Point {
    t: usize,
    n: usize,
    q: usize,
    pol: Policy,
    /// After the call returned `Ok`, only synced state survives.
    last: bool,
}

impl std::fmt::Display for Point {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "crash after syscall {}/{} (q={}, un-synced data {:?})",
            self.t, self.n, self.q, self.pol
        )
    }
}

fn for_each_image(
    rec: &Recorded,
    mut f: impl FnMut(Point, &BTreeMap<PathBuf, Vec<u8>>) -> Result<(), String>,
) -> Result<usize, String> {
    let mut m = rec.model0.clone();
    let n = rec.trace.len();
    let mut seen = HashSet::new();
    let mut visited = 0;
    for t in 0..=n {
        if t > 0 {
            m.step(&rec.trace[t - 1]);
        }
        for q in 0..=m.pending.len() {
            for pol in POLICIES {
                let img = m.image(q, pol);
                let last = t == n && q == 0 && pol == Policy::Drop;
                let mut h = DefaultHasher::new();
                img.hash(&mut h);
                if !seen.insert(h.finish()) && !last {
                    continue;
                }
                visited += 1;
                f(Point { t, n, q, pol, last }, &img)?;
            }
        }
    }
    Ok(visited)
}

// ─── the clauses ──────────────────────────────────────────────────────────────────────────────

fn clause_a(rec: &Recorded, pt: Point, img: &BTreeMap<PathBuf, Vec<u8>>) -> Result<(), String> {
    for (rel, new) in &rec.new {
        let old = rec.old.get(rel);
        match img.get(&rec.root.join(rel)) {
            None if old.is_none() => {}
            None => return Err(format!("A (atomic): {pt}: `{rel}` existed before and is now missing")),
            Some(b) if b == new || Some(b) == old => {}
            Some(b) => {
                return Err(format!(
                    "A (atomic): {pt}: `{rel}` is {} bytes, neither the old version ({}) nor the new ({}) — \
                     a visible but unreadable snapshot",
                    b.len(),
                    old.map_or("absent".to_string(), |o| format!("{} bytes", o.len())),
                    new.len()
                ))
            }
        }
    }
    Ok(())
}

fn clause_b(rec: &Recorded, pt: Point, img: &BTreeMap<PathBuf, Vec<u8>>) -> Result<(), String> {
    if !pt.last {
        return Ok(());
    }
    for (rel, new) in &rec.new {
        match img.get(&rec.root.join(rel)) {
            Some(b) if b == new => {}
            other => {
                return Err(format!(
                    "B (durable after return): the call returned Ok, then {pt}: `{rel}` is {} instead of the new {} bytes",
                    other.map_or("missing".to_string(), |b| format!("{} bytes", b.len())),
                    new.len()
                ))
            }
        }
    }
    Ok(())
}

fn clause_c(
    rec: &Recorded,
    commit_last: &[&str],
    pt: Point,
    img: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<(), String> {
    let visible = commit_last.iter().find(|r| {
        rec.new.get(**r) != rec.old.get(**r) && img.get(&rec.root.join(r)) == rec.new.get(**r)
    });
    let Some(visible) = visible else {
        return Ok(());
    };
    for (rel, new) in &rec.new {
        if commit_last.contains(&rel.as_str()) || rec.old.get(rel) == Some(new) {
            continue;
        }
        if img.get(&rec.root.join(rel)) != Some(new) {
            return Err(format!(
                "C (commit order): {pt}: commit point `{visible}` is visible but `{rel}` is not yet new"
            ));
        }
    }
    Ok(())
}

/// What the reopen clauses compare against.
struct Reopen {
    /// `None` = no lake existed before the call.
    old: Option<Dump>,
    new: Dump,
    /// Compare only these tables (`seal_to_dir_local` persists chunks, manifests and refs only).
    only: Option<&'static [&'static str]>,
}

fn restrict(d: Dump, only: Option<&[&str]>) -> Dump {
    d.into_iter()
        .filter(|(n, _)| match only {
            Some(o) => o.contains(n),
            None => true,
        })
        .collect()
}

fn table<'a>(d: &'a Dump, name: &str) -> &'a [String] {
    d.iter()
        .find(|(n, _)| *n == name)
        .map(|(_, v)| v.as_slice())
        .unwrap_or(&[])
}

/// Names of the tables whose dumps differ, with line counts.
fn differing_tables(want: &Dump, got: &Dump) -> Vec<String> {
    want.iter()
        .map(|(name, w)| (name, w, table(got, name)))
        .filter(|(_, w, g)| w.as_slice() != *g)
        .map(|(name, w, g)| {
            format!(
                "{name} ({} lines sealed, {} after reopen)",
                w.len(),
                g.len()
            )
        })
        .collect()
}

fn clause_reopen(
    rec: &Recorded,
    spec: &Reopen,
    pt: Point,
    img: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<(), String> {
    // Beside the case's own root (tests run in parallel; the name must be this case's).
    let dir = rec.root.parent().expect("root has a parent").join("image");
    if dir.exists() {
        std::fs::remove_dir_all(&dir).expect("clear the previous image");
    }
    std::fs::create_dir_all(&dir).unwrap();
    for (p, bytes) in img {
        let rel = p
            .strip_prefix(&rec.root)
            .expect("image paths live under the root");
        let to = dir.join(rel);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(to, bytes).unwrap();
    }
    let loaded = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir)
        .map_err(|e| format!("R (reopen): {pt}: load_from_dir failed: {e}"))?;
    let Some(lake) = loaded else {
        return if spec.old.is_some() || pt.last {
            Err(format!(
                "R (reopen): {pt}: a lake that was sealed (or existed before) is not found"
            ))
        } else {
            Ok(())
        };
    };
    let got: Dump = table_dumps(&lake)
        .into_iter()
        .filter(|(n, _)| match spec.only {
            Some(only) => only.contains(n),
            None => true,
        })
        .collect();
    if pt.last {
        let bad = differing_tables(&spec.new, &got);
        if !bad.is_empty() {
            return Err(format!(
                "D (restart compares every table): after Ok and a restart, these tables differ from the sealed lake: {}",
                bad.join(", ")
            ));
        }
    }
    for (name, lines) in &got {
        let new = table(&spec.new, name);
        let old: &[String] = spec.old.as_ref().map_or(&[], |o| table(o, name));
        let ok = if *name == "chunks" {
            lines.iter().all(|l| new.contains(l) || old.contains(l))
        } else {
            lines.as_slice() == new || lines.as_slice() == old
        };
        if !ok {
            return Err(format!(
                "R (reopen): {pt}: table `{name}` is neither its old nor its new version"
            ));
        }
    }
    for ((kind, id), hash) in lake.rows.iter() {
        let mut buf = Vec::new();
        if !lake.read_chunk_into(hash, &mut buf) {
            return Err(format!(
                "R (reopen): {pt}: row ({kind}, {id}) points at unreadable chunk {hash}"
            ));
        }
    }
    Ok(())
}

/// Run every clause over every crash image. `Ok` = number of distinct images checked.
///
/// Every clause is evaluated on every image and the FIRST violation of each clause (A, B, C, R, D)
/// is reported, so a writer that breaks two things says so instead of hiding one behind the other.
fn sweep(rec: &Recorded, commit_last: &[&str], reopen: Option<&Reopen>) -> Result<usize, String> {
    let mut first: BTreeMap<char, String> = BTreeMap::new();
    let mut note = |r: Result<(), String>| {
        if let Err(e) = r {
            first.entry(e.chars().next().unwrap_or('?')).or_insert(e);
        }
    };
    let visited = for_each_image(rec, |pt, img| {
        note(clause_a(rec, pt, img));
        note(clause_b(rec, pt, img));
        note(clause_c(rec, commit_last, pt, img));
        if let Some(spec) = reopen {
            note(clause_reopen(rec, spec, pt, img));
        }
        Ok(())
    })?;
    if first.is_empty() {
        Ok(visited)
    } else {
        Err(first.into_values().collect::<Vec<_>>().join("\n  also "))
    }
}

// ─── fixtures ─────────────────────────────────────────────────────────────────────────────────

fn s(v: &str) -> SyntaxTerm {
    SyntaxTerm::B(Atom::Str(v.to_string()))
}

fn row(name: &str, rev: u32) -> SyntaxTerm {
    SyntaxTerm::Bu(vec![
        ("name".into(), s(name)),
        (
            "note".into(),
            s(&format!("rev {rev}\twith a tab\nand a newline")),
        ),
        (
            "weight".into(),
            SyntaxTerm::B(Atom::Num(format!("{}", 0.1 + f64::from(rev)))),
        ),
        ("nasty".into(), s(NASTY)),
    ])
}

/// A string that has to survive the TSV escape AND the JSON codec: quote, backslash, NUL, DEL, a
/// non-BMP char, a closing script tag, and a lone CR.
const NASTY: &str = "q\"uote \\ back \0nul \u{7f} \u{1F600} </script> cr\r.";

/// Numbers a decimal round trip is most likely to break.
fn nasty_numbers() -> Vec<Property> {
    [
        ("nan", f64::NAN),
        ("inf", f64::INFINITY),
        ("ninf", f64::NEG_INFINITY),
        ("negzero", -0.0),
        ("big", 1e308),
        ("tiny", f64::MIN_POSITIVE),
        ("third", 1.0 / 3.0),
    ]
    .into_iter()
    .map(|(k, v)| Property::new(k, PropertyValue::Number(v)))
    .collect()
}

fn add_ontology(lake: &mut Lorelake, i: u32) {
    let id = format!("e{i}");
    lake.put_row("entity", &id, &row(&format!("Alpha Beta{i}"), 0));
    lake.index_name(&format!("Alpha Beta{i}"), "entity", &id);
    let mut props = nasty_numbers();
    props.push(Property::new(
        "nastystr",
        PropertyValue::String(NASTY.into()),
    ));
    lake.put_relationship(Relationship::new(
        format!("r{i}"),
        "e0",
        id.clone(),
        "links\tto",
        [
            props,
            vec![
                Property::new("w", PropertyValue::Number(0.1 + f64::from(i))),
                Property::new("note", PropertyValue::String("a\tb\nc".into())),
                Property::new("flag", PropertyValue::Boolean(i & 1 == 0)),
                Property::new("none", PropertyValue::Null),
                Property::new(
                    "nested",
                    PropertyValue::Object(vec![Property::new(
                        "k",
                        PropertyValue::Array(vec![
                            PropertyValue::Text("x".into()),
                            PropertyValue::Number(f64::MIN_POSITIVE),
                        ]),
                    )]),
                ),
            ],
        ]
        .concat(),
    ));
    lake.counts.put(
        ("dim\tx".to_string(), format!("k{i}")),
        CountStat {
            sum: (f64::from(i) + 1.0) / 3.0,
            sum_sq: (f64::from(i) + 1.0).sqrt(),
            n: i64::from(i) + 3,
        },
    );
    lake.emit_event(OntologyEvent::Extracted {
        source_id: format!("s{i}"),
        schema_id: "sch".into(),
        entity_id: id.clone(),
        extracted_at: "t\t0".into(),
    });
    lake.emit_event(OntologyEvent::Linked {
        relationship_id: format!("r{i}"),
        from_entity_id: "e0".into(),
        to_entity_id: id.clone(),
    });
    lake.emit_event(OntologyEvent::ActionInvoked {
        action_type_id: "act".into(),
        user_id: "u".into(),
        parameters: vec![
            ("k\t1".into(), "v\n1".into()),
            (format!("q\"\\\0{i}"), NASTY.into()),
        ],
    });
    lake.emit_event(OntologyEvent::StepCompleted {
        workflow_id: "w".into(),
        step_id: format!("st{i}"),
    });
}

/// `(old, new)`: SYNTHETIC. `new` is `old` plus more of everything, overwrites a row (which emits a
/// `RowChanged` event), and DELETES one row, one edge, one posting key and one count that `old`
/// had — so a seal onto `old`'s directory must not bring them back.
fn lakes() -> (Lorelake, Lorelake) {
    let mut old = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
    for i in 0..2u32 {
        old.commit_with(
            "docs",
            format!("document revision {i}: ").repeat(40).as_bytes(),
            Note::new(format!("rev {i}\twith tab"))
                .by("al")
                .at(1000 + i64::from(i)),
        );
        add_ontology(&mut old, i);
    }
    // An overwritten row at stage 0, so `RowChanged` is in the base log too.
    old.put_row("entity", "e0", &row("Alpha Beta0", 1));
    let mut new = old.clone();
    for i in 2..4u32 {
        new.commit_with(
            "docs",
            format!("document revision {i}, longer: ")
                .repeat(60)
                .as_bytes(),
            Note::new(format!("rev {i}"))
                .by("bo")
                .at(2000 + i64::from(i)),
        );
        add_ontology(&mut new, i);
    }
    new.put_row("entity", "e0", &row("Alpha Beta0", 2));
    assert!(new
        .rows
        .remove(&("entity".to_string(), "e1".to_string()))
        .is_some());
    assert!(new
        .edges
        .remove(&("e0".to_string(), "e1".to_string()))
        .is_some());
    assert!(new.posting.remove(&"entity:beta1".to_string()).is_some());
    assert!(new
        .counts
        .remove(&("dim\tx".to_string(), "k1".to_string()))
        .is_some());
    (old, new)
}

fn collection(n: u64) -> VectorCollection<()> {
    let mut c = VectorCollection::new(Metric::L2);
    for i in 0..n {
        c.put(i, vec![i as f32, (i * 2) as f32, 0.5], ());
    }
    c
}

// ─── subjects ─────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug)]
enum Subject {
    /// `write_file_durable_with` — the helper `write_atomic` and `save_to` are routed through.
    Helper,
    /// `VectorCollection::save_to_with`.
    SaveTo,
    /// `s3_loop::seal_to_dir_local_with`, onto a directory that already holds a lake.
    SealToDirLocal,
    /// `seal_to_dir_with`, onto a fresh directory or one that already holds a lake.
    SealToDir { seeded: bool },
}

/// The objects a seal adds to a directory on top of the lake it sealed: the ontology manifest's
/// version (one line in the `manifests` table) and the chunk that holds the manifest's content
/// (one line in the `chunks` table).
///
/// The reopened lake therefore holds exactly ONE more version and ONE more chunk than the lake
/// that was sealed — and the seal's report names both, so the comparison stays exact instead of
/// being loosened.
fn add_derived(dump: &mut Dump, reports: &[&SealReport]) {
    for report in reports {
        let Some(committed) = &report.ontology else {
            continue;
        };
        for (name, lines) in dump.iter_mut() {
            match *name {
                "manifests" => {
                    lines.push(committed.manifests_line());
                    lines.sort();
                }
                "chunks" => {
                    lines.push(committed.chunks_line());
                    lines.sort();
                }
                _ => {}
            }
        }
    }
}

/// Run the checker's recorded run for `subject` with `defect`, then the sweep.
fn check(subject: Subject, defect: Defect, with_reopen: bool) -> Result<usize, String> {
    let case = format!("{subject:?}-{defect:?}").replace([' ', '{', '}', ':', '"', '(', ')'], "");
    let base = scratch(&case);
    let root = base.join("snap");
    match subject {
        Subject::Helper => {
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("snap.bin"), vec![0xAAu8; 4096]).unwrap();
            let new = vec![0xBBu8; 4113];
            let rec = record(&root, |fs| {
                iotadb::durable_fs::write_file_durable_with(
                    fs,
                    &root.join("snap.bin"),
                    &new,
                    defect,
                )
            });
            sweep(&rec, &[], None)
        }
        Subject::SaveTo => {
            std::fs::create_dir_all(&root).unwrap();
            collection(3).save_to(&root.join("c.vec")).unwrap();
            let new = collection(9);
            let rec = record(&root, |fs| {
                new.save_to_with(fs, &root.join("c.vec"), defect)
            });
            sweep(&rec, &[], None)
        }
        Subject::SealToDirLocal => {
            let (old, new) = lakes();
            iotadb::s3_loop::seal_to_dir_local(&old, &root).unwrap();
            let rec = record(&root, |fs| seal_to_dir_local_with(fs, &new, &root, defect));
            let only: &'static [&'static str] = &["chunks", "manifests", "refs"];
            let spec = Reopen {
                old: Some(restrict(table_dumps(&old), Some(only))),
                new: restrict(table_dumps(&new), Some(only)),
                only: Some(only),
            };
            sweep(&rec, &["manifests", "refs"], with_reopen.then_some(&spec))
        }
        Subject::SealToDir { seeded } => {
            let (old, new) = lakes();
            // Every seal commits the ontology manifest — the version it names and the chunk that
            // holds it — so the reopened lake holds one more version and one more chunk than the
            // lake that was sealed. The reports name them.
            let mut reports: Vec<SealReport> = Vec::new();
            if seeded {
                reports.push(seal_to_dir(&old, &root).unwrap());
            }
            let mut sealed: Option<SealReport> = None;
            let rec = record(&root, |fs| {
                let report = seal_to_dir_with(fs, &new, &root, defect)?;
                sealed = Some(report);
                Ok(())
            });
            if let Some(report) = &sealed {
                reports.push(report.clone());
            }
            let mut old_dump = table_dumps(&old);
            let mut new_dump = table_dumps(&new);
            let old_report = reports.first();
            if let Some(r) = old_report {
                add_derived(&mut old_dump, &[r]);
            }
            let all: Vec<&SealReport> = reports.iter().collect();
            add_derived(&mut new_dump, &all);
            let spec = Reopen {
                old: seeded.then_some(old_dump),
                new: new_dump,
                only: None,
            };
            sweep(
                &rec,
                &["manifests", "refs", "notes", "ontology-manifest"],
                // A seal that REFUSED (it could not write a file) leaves a directory the caller
                // must not trust — so the reopen clauses, which ask "is this a lake?", do not
                // apply to it. The atomicity and commit-order clauses still do: a refused seal
                // must not leave a torn file behind either.
                if rec.outcome.is_ok() {
                    with_reopen.then_some(&spec)
                } else {
                    None
                },
            )
        }
    }
}

fn expect_ok(r: Result<usize, String>, what: &str) {
    match r {
        Ok(n) => eprintln!("{what}: {n} distinct crash images, all clauses hold"),
        Err(e) => panic!("{what}: {e}"),
    }
}

// ─── the real implementation: every clause must hold on every crash image ─────────────────────

#[test]
fn write_file_durable_leaves_old_or_new_and_survives_return() {
    expect_ok(
        check(Subject::Helper, Defect::None, false),
        "write_file_durable",
    );
}

#[test]
fn vector_save_to_leaves_old_or_new_and_survives_return() {
    expect_ok(
        check(Subject::SaveTo, Defect::None, false),
        "VectorCollection::save_to",
    );
}

#[test]
fn seal_to_dir_local_leaves_old_or_new_and_survives_return_and_reopens() {
    expect_ok(
        check(Subject::SealToDirLocal, Defect::None, true),
        "seal_to_dir_local",
    );
}

#[test]
fn seal_to_dir_is_atomic_durable_and_reopens_on_a_fresh_directory() {
    expect_ok(
        check(Subject::SealToDir { seeded: false }, Defect::None, true),
        "seal_to_dir (fresh)",
    );
}

#[test]
fn seal_to_dir_is_atomic_durable_and_reopens_on_an_existing_lake() {
    expect_ok(
        check(Subject::SealToDir { seeded: true }, Defect::None, true),
        "seal_to_dir (re-seal)",
    );
}

/// No crash needed: seal, restart, compare EVERY table. Deterministic on the real filesystem.
#[test]
fn seal_then_restart_preserves_every_table() {
    let (_, lake) = lakes();
    let dir = scratch("tables");
    let report = seal_to_dir(&lake, &dir.join("lake")).unwrap();
    let back = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir.join("lake"))
        .unwrap()
        .expect("a lake");
    // The reopened lake holds the seal's own manifest as well — one more version in `manifests`
    // and one more chunk in `chunks` — so the comparison names them rather than ignoring them.
    let mut want = table_dumps(&lake);
    add_derived(&mut want, &[&report]);
    let lost = differing_tables(&want, &table_dumps(&back));
    assert!(
        lost.is_empty(),
        "tables lost across seal -> restart: {}",
        lost.join("; ")
    );
}

// ─── NEGATIVE CONTROLS: the SAME checker on mutants of the real code must fail, on the right clause

/// Run `subject` with `defect` through the same `check` as the real run above; it must be `Err`,
/// and the failing clause must be one of `clauses`.
fn mutant_is_caught(subject: Subject, defect: Defect, reopen: bool, clauses: &[&str]) {
    let verdict = check(subject, defect, reopen);
    let err = verdict.expect_err(&format!(
        "{subject:?} + {defect:?} slipped past the checker"
    ));
    for c in clauses {
        assert!(
            err.contains(c),
            "{subject:?} + {defect:?}: expected clause `{c}` to fire, got:\n{err}"
        );
    }
}

const WRITERS: [Subject; 5] = [
    Subject::Helper,
    Subject::SaveTo,
    Subject::SealToDirLocal,
    Subject::SealToDir { seeded: false },
    Subject::SealToDir { seeded: true },
];

#[test]
fn mutant_rename_before_fsync_is_caught_by_the_atomicity_clause() {
    for s in WRITERS {
        mutant_is_caught(s, Defect::RenameBeforeFsync, true, &["A (atomic)"]);
    }
}

#[test]
fn mutant_no_file_fsync_is_caught_by_atomicity_and_durability() {
    for s in WRITERS {
        mutant_is_caught(s, Defect::NoFileFsync, true, &["A (atomic)", "B (durable"]);
    }
}

/// Dropping the directory fsync leaves every intermediate crash image fine (the old file comes
/// back, whole) — only the durable-after-return clause can see it. This is the mutant that a
/// "drop everything un-synced" model alone would pass.
#[test]
fn mutant_no_directory_fsync_is_caught_only_by_the_durability_clause() {
    for s in WRITERS {
        let err = check(s, Defect::NoDirFsync, true)
            .expect_err(&format!("{s:?} + NoDirFsync slipped past the checker"));
        assert!(
            err.contains("B (durable"),
            "{s:?}: durability clause must fire, got:\n{err}"
        );
        assert!(
            !err.contains("A (atomic)"),
            "{s:?}: atomicity must hold (only the dir entry is lost):\n{err}"
        );
    }
}

/// A seal that cannot write one of its tables now REFUSES, and the error names the table.
///
/// Before the fix the write was skipped and the seal reported success: the caller was told the
/// lake was persisted when it was not — and the directory was left with the faces but no index.
/// The refusal is the fix; the error names which file did not make it, so the caller knows what
/// is missing.
#[test]
fn a_seal_that_cannot_write_one_of_its_tables_refuses_and_names_it() {
    for table in [
        "rows",
        "edges",
        "posting",
        "counts",
        "log",
        "manifests",
        "refs",
        "notes",
        "ontology-manifest",
    ] {
        for seeded in [false, true] {
            let (old, new) = lakes();
            let dir = scratch(&format!("omit-{table}-{seeded}")).join("snap");
            if seeded {
                seal_to_dir(&old, &dir).unwrap();
            }
            let err = seal_to_dir_with(&mut RealFs, &new, &dir, Defect::OmitTable(table))
                .expect_err(&format!("a seal that cannot write `{table}` must fail"));
            assert!(
                err.to_string().contains(table),
                "the error must name `{table}`: {err}"
            );
        }
    }
}

// ─── the rest of the contract ─────────────────────────────────────────────────────────────────

fn reopen(dir: &Path) -> Lorelake {
    load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, dir)
        .unwrap()
        .expect("a lake")
}

/// A lake that holds only chunks (never loaded the ontology faces) sealing into a directory that
/// has them must not erase them — the lost-update hazard `seal_to_dir`'s index union exists for.
#[test]
fn a_chunk_only_lake_does_not_erase_the_ontology_faces_on_disk() {
    let (_, full) = lakes();
    let dir = scratch("union").join("lake");
    seal_to_dir(&full, &dir).unwrap();
    let mut thin = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
    thin.commit(
        "other",
        b"a different document that only the thin lake knows about, long enough",
    );
    let report = seal_to_dir(&thin, &dir).unwrap();
    assert!(
        report.log_behind,
        "the longer on-disk log must be reported as ahead of ours"
    );
    let back = reopen(&dir);
    let want = table_dumps(&full);
    for name in ["rows", "edges", "posting", "counts", "log", "notes"] {
        assert_eq!(
            table(&table_dumps(&back), name),
            table(&want, name),
            "table `{name}` was erased"
        );
    }
    assert!(
        back.resolve_ref("other").is_some(),
        "the thin lake's own ref must be kept too"
    );
}

/// Two event logs, neither a prefix of the other: the directory's is kept and the divergence is
/// reported, never silently overwritten.
#[test]
fn a_diverged_event_log_is_reported_and_the_disk_one_kept() {
    let (old, _) = lakes();
    let dir = scratch("diverged").join("lake");
    seal_to_dir(&old, &dir).unwrap();
    let mut other = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
    other.emit_event(OntologyEvent::StepCompleted {
        workflow_id: "x".into(),
        step_id: "y".into(),
    });
    let report = seal_to_dir(&other, &dir).unwrap();
    assert!(report.log_diverged);
    assert_eq!(
        table(&table_dumps(&reopen(&dir)), "log"),
        table(&table_dumps(&old), "log")
    );
}

/// A directory sealed before the ontology faces were persisted has none of those files. It must
/// still load, with the faces empty and everything else intact.
#[test]
fn a_directory_without_ontology_files_still_loads() {
    let (old, _) = lakes();
    let dir = scratch("legacy").join("lake");
    let report = seal_to_dir(&old, &dir).unwrap();
    for f in ["rows", "edges", "posting", "counts", "log"] {
        std::fs::remove_file(dir.join(f)).unwrap();
    }
    let back = table_dumps(&reopen(&dir));
    // The reopened lake holds the seal's manifest as well, so the comparison is against the
    // sealed lake's tables plus the seal's own objects.
    let mut want = table_dumps(&old);
    add_derived(&mut want, &[&report]);
    for name in ["chunks", "manifests", "refs", "notes"] {
        assert_eq!(
            table(&back, name),
            table(&want, name),
            "`{name}` must survive"
        );
    }
    for name in ["rows", "edges", "posting", "counts", "log"] {
        assert!(
            table(&back, name).is_empty(),
            "`{name}` has no file, so it loads empty"
        );
    }
}

/// A crash between a chunk's write and its rename strands a temp file in the bucket; a reopen
/// must not register it as a chunk.
#[test]
fn a_stranded_temp_file_is_not_a_chunk() {
    let (old, _) = lakes();
    let dir = scratch("tmpfile").join("lake");
    seal_to_dir(&old, &dir).unwrap();
    let before = table(&table_dumps(&reopen(&dir)), "chunks").to_vec();
    let bucket = std::fs::read_dir(dir.join("chunks"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::write(bucket.join("deadbeef.tmp.4242.7"), b"half a chunk").unwrap();
    assert_eq!(
        table(&table_dumps(&reopen(&dir)), "chunks"),
        before.as_slice()
    );
}

/// A zero-length chunk left by a writer that did not fsync is replaced by the next seal; the old
/// `exists()` check trusted it forever.
#[test]
fn a_torn_chunk_file_is_replaced_by_the_next_seal() {
    let (old, _) = lakes();
    let dir = scratch("torn").join("lake");
    seal_to_dir(&old, &dir).unwrap();
    let victim = std::fs::read_dir(dir.join("chunks"))
        .unwrap()
        .flatten()
        .flat_map(|b| {
            std::fs::read_dir(b.path())
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .collect::<Vec<_>>()
        })
        .next()
        .unwrap();
    std::fs::write(&victim, b"").unwrap();
    seal_to_dir(&old, &dir).unwrap();
    let back = table_dumps(&reopen(&dir));
    assert!(
        table(&back, "chunks")
            .iter()
            .all(|l| l.ends_with(" readable")),
        "every chunk must read back after the re-seal: {:?}",
        table(&back, "chunks")
    );
}

/// A line this code wrote and cannot read back is an error, not a skip: skipping would let the next
/// seal rewrite the file without it, turning one unreadable line into a permanent loss.
#[test]
fn a_malformed_face_line_is_an_error_not_a_silent_skip() {
    for (file, junk) in [
        ("rows", "only\ttwo\n"),
        ("edges", "a\tb\tnot a relationship\n"),
        ("posting", "no tab here\n"),
        ("counts", "d\tk\tzz\tzz\t1\n"),
        ("log", "not an event\n"),
    ] {
        let (old, _) = lakes();
        let dir = scratch(&format!("strict-{file}")).join("lake");
        seal_to_dir(&old, &dir).unwrap();
        let mut text = std::fs::read_to_string(dir.join(file)).unwrap();
        text.push_str(junk);
        std::fs::write(dir.join(file), text).unwrap();
        let err = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir)
            .err()
            .unwrap_or_else(|| panic!("a bad `{file}` line was silently accepted"));
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "`{file}`: {err}");
    }
}

/// Deleting an entry must not resurrect it: memory is authoritative for rows, edges, posting and
/// counts. (The sweep's D clause also covers this, since `lakes().1` deletes one of each.)
#[test]
fn a_deleted_entry_is_not_resurrected_by_the_next_seal() {
    let (old, new) = lakes();
    let dir = scratch("delete").join("lake");
    let first = seal_to_dir(&old, &dir).unwrap();
    let second = seal_to_dir(&new, &dir).unwrap();
    let back = reopen(&dir);
    assert!(back
        .rows
        .get(&("entity".to_string(), "e1".to_string()))
        .is_none());
    assert!(back
        .edges
        .get(&("e0".to_string(), "e1".to_string()))
        .is_none());
    assert!(back.posting.get(&"entity:beta1".to_string()).is_none());
    assert!(back
        .counts
        .get(&("dim\tx".to_string(), "k1".to_string()))
        .is_none());
    // Both seals committed a manifest, so the directory holds both versions and both chunks.
    let mut want = table_dumps(&new);
    add_derived(&mut want, &[&first, &second]);
    assert_eq!(
        differing_tables(&want, &table_dumps(&back)),
        Vec::<String>::new()
    );
}
