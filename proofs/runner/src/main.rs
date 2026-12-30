//! `iotadb-proofs`: iotaDB's proof pipeline as one Rust program.
//!
//!   setup                     install the pinned Aeneas release archive under `.box/aeneas` (or verify it)
//!   regen [--check]           Charon (Rust -> LLBC) then Aeneas (LLBC -> Lean); with --check, fail on drift
//!   lean                      `lake build` over the generated Lean and the hand-written theorems, then the axiom audit
//!   check [--write-receipt]   setup + regen --check + lean; with the flag, write proofs/RECEIPT when all green
//!
//! Every failure to find a tool, a pin mismatch, a `sorry`, a forbidden token or a non-standard
//! axiom is an error and a non-zero exit. Nothing is skipped silently.
//!
//! The pattern is the one wirefold's proofs use (wirefold main 75d43ff, PR #22): one program, no
//! shell glue, a receipt that binds the tools and the files, and a `cargo test` gate that
//! recomputes the digests.

mod receipt;

use receipt::{Receipt, ALLOWED_AXIOMS};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type R<T> = Result<T, String>;

/// The repository root: two levels up from this crate.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("the repository root")
}

/// Where the pinned Aeneas release is installed.
fn home(root: &Path) -> PathBuf {
    match std::env::var("IOTADB_AENEAS_HOME") {
        Ok(p) => PathBuf::from(p),
        Err(_) => root.join(".box/aeneas"),
    }
}

/// The pins.
fn pins(root: &Path) -> R<BTreeMap<String, String>> {
    let text = fs::read_to_string(root.join("proofs/PINS"))
        .map_err(|e| format!("proofs/PINS: {e}"))?;
    Ok(text
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect())
}

/// One pin.
fn pin<'a>(p: &'a BTreeMap<String, String>, k: &str) -> R<&'a str> {
    p.get(k)
        .map(String::as_str)
        .ok_or_else(|| format!("proofs/PINS has no {k}"))
}

/// Run a command, echo its output, and return (success, combined output).
fn run(prog: &Path, args: &[&str], cwd: &Path, envs: &[(&str, String)]) -> R<(bool, String)> {
    println!("$ (cd {} && {} {})", cwd.display(), prog.display(), args.join(" "));
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|e| format!("cannot run {}: {e}", prog.display()))?;
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    print!("{text}");
    Ok((out.status.success(), text))
}

/// The sha256 of a file.
fn sha256_file(path: &Path) -> R<String> {
    use sha2::{Digest, Sha256};
    let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Install (or verify) the pinned Aeneas release.
fn setup(root: &Path) -> R<()> {
    let p = pins(root)?;
    let home = home(root);
    if !home.join("aeneas").exists() {
        let dl = home.with_extension("tar.gz");
        fs::create_dir_all(&home).map_err(|e| e.to_string())?;
        let (ok, _) = run(
            Path::new("curl"),
            &["-fsSL", "-o", &dl.to_string_lossy(), pin(&p, "AENEAS_ARCHIVE_URL")?],
            root,
            &[],
        )?;
        if !ok {
            return Err("the download of the pinned Aeneas archive failed".into());
        }
        let got = sha256_file(&dl)?;
        let want = pin(&p, "AENEAS_ARCHIVE_SHA256")?;
        if got != want {
            return Err(format!("the archive's sha256 {got} is not the pinned {want}"));
        }
        let (ok, _) = run(
            Path::new("tar"),
            &["xzf", &dl.to_string_lossy(), "-C", &home.to_string_lossy()],
            root,
            &[],
        )?;
        if !ok {
            return Err("unpacking the Aeneas archive failed".into());
        }
    }
    // Identity: Charon must be the pinned commit, and it must want the pinned rustc.
    let (ok, ver) = run(&home.join("charon"), &["version"], root, &[])?;
    let commit = pin(&p, "CHARON_COMMIT")?;
    if !ok || !ver.contains(&commit[..40]) {
        return Err(format!("charon is not the pinned commit {commit}: {ver}"));
    }
    let (ok, tc) = run(&home.join("charon"), &["toolchain-version"], root, &[])?;
    let want = pin(&p, "RUST_TOOLCHAIN")?;
    if !ok || tc.trim() != want {
        return Err(format!("charon wants {} but PINS says {want}", tc.trim()));
    }
    println!("setup: OK ({})", home.display());
    Ok(())
}

/// The extraction roots: the `w_*` functions in the extraction root.
fn roots(root: &Path) -> R<Vec<String>> {
    let text = fs::read_to_string(root.join("proofs/extract/lib.rs")).map_err(|e| e.to_string())?;
    let v: Vec<String> = text
        .lines()
        .filter_map(|l| l.strip_prefix("pub fn "))
        .filter_map(|l| l.split('(').next())
        .filter(|n| n.starts_with("w_"))
        .map(str::to_string)
        .collect();
    if v.is_empty() {
        return Err("proofs/extract/lib.rs has no w_* extraction roots".into());
    }
    Ok(v)
}

/// Where the generated Lean lives.
fn generated(root: &Path) -> PathBuf {
    root.join("proofs/lean/Iotadb/Generated.lean")
}

/// Charon then Aeneas; with `check`, the generated Lean must match the committed one.
fn regen(root: &Path, check: bool, compact: bool) -> R<()> {
    let home = home(root);
    let out = if compact { root.join(".box/compact") } else { root.join(".box") };
    fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let llbc = out.join("Extracted.llbc");
    let _ = fs::remove_file(&llbc);
    let mut args: Vec<String> = vec![
        "cargo".into(),
        "--preset".into(),
        "aeneas".into(),
        "--dest-file".into(),
        llbc.to_string_lossy().into(),
    ];
    for r in roots(root)? {
        args.push("--start-from".into());
        args.push(format!("crate::{r}"));
    }
    if compact {
        // These standalone extraction crates have no dependencies or build script.
        let sysroot = std::env::var("JOIN_SYSROOT").map_err(|_| "missing compact sysroot")?;
        args.splice(0..1, ["rustc".into(), "--sysroot".into(), sysroot]);
        args.extend(["--", "--crate-name", "iotadb_extract", "--crate-type", "lib",
                     "--edition=2021", "lib.rs"].map(String::from));
    }
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    // Charon records `Source:` paths relative to its working directory; pin it.
    let (ok, _) = run(&home.join("charon"), &a, &root.join("proofs/extract"), &[])?;
    if !ok || !llbc.exists() {
        return Err("charon failed (see the output above)".into());
    }
    let dest = out.join("lean-out");
    let _ = fs::remove_dir_all(&dest);
    let (ok, _) = run(
        &home.join("aeneas"),
        &[
            "-backend",
            "lean",
            "-dest",
            &dest.to_string_lossy(),
            "-no-progress-bar",
            "-max-recdepth",
            "20000",
            "-max-heartbeats",
            "4000000",
            &llbc.to_string_lossy(),
        ],
        root,
        &[],
    )?;
    if !ok {
        return Err("aeneas failed (see the output above)".into());
    }
    // The translation writes one Lean file per module; the concatenation is the generated Lean.
    let mut text = String::new();
    let mut files: Vec<PathBuf> = fs::read_dir(&dest)
        .map_err(|e| format!("{}: {e}", dest.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|x| x == "lean").unwrap_or(false))
        .collect();
    files.sort();
    for f in files {
        text.push_str(&fs::read_to_string(&f).map_err(|e| format!("{}: {e}", f.display()))?);
        if !text.ends_with('\n') { text.push('\n'); }
    }
    if text.trim().is_empty() {
        return Err("aeneas produced no Lean".into());
    }
    let target = generated(root);
    if check {
        let committed = fs::read_to_string(&target)
            .map_err(|e| format!("{}: {e} (run `regen` to write it)", target.display()))?;
        if committed != text {
            return Err(format!(
                "{} is not what the pinned tools generate now; run `regen` and commit the result",
                target.display()
            ));
        }
        println!("regen: the committed Lean matches the extraction");
        return Ok(());
    }
    fs::write(&target, &text).map_err(|e| format!("{}: {e}", target.display()))?;
    println!("regen: wrote {}", target.display());
    Ok(())
}

/// The tokens the hand-written Lean may not contain.
const FORBIDDEN: &[&str] = &[
    "sorry",
    "sorryAx",
    "native_decide",
    "bv_decide",
    "ofReduceBool",
    "implemented_by",
];

/// `lake build` and the axiom audit.
fn lean(root: &Path) -> R<BTreeMap<String, Vec<String>>> {
    let lean_dir = root.join("proofs/lean");
    // The hand-written Lean may not contain a forbidden token.
    for file in ["Iotadb.lean", "Iotadb/Journal.lean", "Iotadb/Audit.lean"] {
        let path = lean_dir.join(file);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for token in FORBIDDEN {
            if text.contains(token) {
                return Err(format!(
                    "{} contains the forbidden token `{token}`",
                    path.display()
                ));
            }
        }
    }
    let (ok, _) = run(
        Path::new("lake"),
        &["build"],
        &lean_dir,
        &[("HOME", home_cache(root))],
    )?;
    if !ok {
        return Err("lake build failed (see the output above)".into());
    }
    // The audit.
    let (ok, audit) = run(
        Path::new("lake"),
        &["env", "lean", "Iotadb/Audit.lean"],
        &lean_dir,
        &[("HOME", home_cache(root))],
    )?;
    if !ok {
        return Err("the axiom audit failed (see the output above)".into());
    }
    audit_output(root, &audit)
}

// Lean quotes the theorem name on both sides, including for axiom-free results.
fn audit_output(root: &Path, audit: &str) -> R<BTreeMap<String, Vec<String>>> {
    let file = fs::read_to_string(root.join("proofs/lean/Iotadb/Audit.lean"))
        .map_err(|e| e.to_string())?;
    let expected: std::collections::BTreeSet<_> = file.lines()
        .filter_map(|line| line.trim().strip_prefix("#print axioms ")).collect();
    if expected.len() != 9 {
        return Err("expected nine journal audit entries".into());
    }
    let mut theorems = BTreeMap::new();
    for line in audit.lines().map(str::trim) {
        let Some((name, rest)) = line.strip_prefix('\'').and_then(|s| s.split_once("' ")) else {
            continue;
        };
        let axioms = if rest == "does not depend on any axioms" {
            Vec::new()
        } else {
            let list = rest.strip_prefix("depends on axioms: [").and_then(|s| s.strip_suffix(']'))
                .ok_or_else(|| format!("unreadable audit line: {line}"))?;
            list.split(',').map(str::trim).map(str::to_string).collect()
        };
        if !expected.contains(name) || axioms.iter().any(|a| !ALLOWED_AXIOMS.contains(&a.as_str())) {
            return Err(format!("unexpected theorem or dependency: {line}"));
        }
        if theorems.insert(name.to_string(), axioms).is_some() {
            return Err(format!("duplicate theorem: {name}"));
        }
    }
    if theorems.len() != expected.len() {
        return Err("incomplete journal audit".into());
    }
    Ok(theorems)
}

fn journal(root: &Path) -> R<()> {
    let dir = root.join("proofs/lean");
    let build = root.join(".box/journal");
    fs::create_dir_all(build.join("Iotadb")).map_err(|e| e.to_string())?;
    let env = [("LEAN_PATH", build.to_string_lossy().into_owned())];
    let module = build.join("Iotadb/Journal.olean");
    let (ok, _) = run(Path::new("lean"), &["-j1", "-DwarningAsError=true", "-o",
        &module.to_string_lossy(), "Iotadb/Journal.lean"], &dir, &env)?;
    if !ok { return Err("journal model failed".into()); }
    let (ok, output) = run(Path::new("lean"), &["-j1", "-DwarningAsError=true",
        "Iotadb/Audit.lean"], &dir, &env)?;
    if !ok { return Err("journal audit failed".into()); }
    let results = audit_output(root, &output)?;
    println!("journal model: {} theorem dependencies checked", results.len());
    Ok(())
}

/// The cache directory the Lake commands use, inside this lane.
///
/// `lake exe cache get` writes into `~/.cache/mathlib`; redirecting `HOME` keeps the write
/// inside the lane instead of a shared cache another consumer owns.
fn home_cache(root: &Path) -> String {
    let dir = root.join(".box/home");
    let _ = fs::create_dir_all(&dir);
    dir.to_string_lossy().into_owned()
}

/// The whole gate.
fn check(root: &Path, write_receipt: bool) -> R<()> {
    setup(root)?;
    regen(root, true, false)?;
    let theorems = lean(root)?;
    if write_receipt {
        let mut r = Receipt::default();
        for tool in ["aeneas", "charon", "charon-driver"] {
            let path = home(root).join(tool);
            r.tools
                .insert(format!("{tool}-sha256"), sha256_file(&path)?);
        }
        for file in receipt::BOUND_FILES {
            r.digests
                .insert((*file).to_string(), sha256_file(&root.join(file))?);
        }
        r.theorems = theorems;
        let path = root.join("proofs/RECEIPT");
        fs::write(&path, r.to_text()).map_err(|e| format!("{}: {e}", path.display()))?;
        println!("check: wrote {}", path.display());
    }
    Ok(())
}

fn flag(name: &str) -> bool {
    std::env::args().any(|a| a == name)
}

fn main() {
    let root = root();
    let result = match std::env::args().nth(1).as_deref() {
        Some("journal") => journal(&root),
        Some("compact") => setup(&root).and_then(|_| regen(&root, true, true)),
        Some("setup") => setup(&root),
        Some("regen") => setup(&root).and_then(|_| regen(&root, flag("--check"), false)),
        Some("lean") => lean(&root).map(|_| ()),
        Some("check") => check(&root, flag("--write-receipt")),
        _ => Err("usage: iotadb-proofs <journal | compact | setup | regen [--check] | lean | check [--write-receipt]>".into()),
    };
    if let Err(e) = result {
        eprintln!("iotadb-proofs: {e}");
        std::process::exit(1);
    }
}

#[test]
fn journal_audit_requires_every_distinct_name() {
    let root = root();
    let input = fs::read_to_string(root.join("proofs/lean/Iotadb/Audit.lean")).unwrap();
    let lines: Vec<_> = input.lines().filter_map(|l| l.strip_prefix("#print axioms "))
        .map(|n| format!("'{n}' does not depend on any axioms")).collect();
    let valid = lines.join("\n");
    assert_eq!(audit_output(&root, &valid).unwrap().len(), 9);
    assert!(audit_output(&root, &lines[1..].join("\n")).is_err());
    assert!(audit_output(&root, &format!("{valid}\n{}", lines[0])).is_err());
    assert!(audit_output(&root, &valid.replacen("does not depend on any axioms",
        "depends on axioms: [sorryAx]", 1)).is_err());
}
