//! Smoke tests for the `ontology_reflect` binary (ported from the in-house `biota` repository).
//! They run the real binary against the UNIVERSAL core shipped in `assets/ontologies/`.

use std::path::PathBuf;
use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ontology_reflect"))
}

fn core() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/ontologies/UNIVERSAL_ONTOLOGY.json")
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ontology_reflect_cli_{}_{name}",
        std::process::id()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn list_mode_loads_the_shipped_core_by_default() {
    let out = bin().output().expect("run ontology_reflect");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("static core:"), "got: {text}");
    assert!(text.contains("registered iotadb models:"), "got: {text}");
}

#[test]
fn leading_flag_is_not_taken_as_the_core_path() {
    let dir = scratch("flag");
    let copy = dir.join("UNIVERSAL_ONTOLOGY.json");
    std::fs::copy(core(), &copy).unwrap();
    // `--emit` first: must fall back to the shipped core, not exit "core ontology not found: --emit".
    let out = bin()
        .arg("--emit")
        .arg(dir.join("o.json"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dir.join("o.json").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn missing_core_exits_nonzero() {
    let out = bin().arg("/nonexistent/core.json").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("core ontology not found"));
}

#[test]
fn union_with_no_domains_is_refused() {
    let out = bin().arg(core()).arg("--union").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--union needs at least one"));
}

#[test]
fn union_of_shipped_catalogues_reports_counts() {
    let dir = scratch("union");
    let out_path = dir.join("u.json");
    let assets = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/ontologies");
    let out = bin()
        .arg(core())
        .arg("--union")
        .arg(assets.join("GRID_ONTOLOGY.json"))
        .arg(assets.join("MEDICAL_ONTOLOGY.json"))
        .arg("--out")
        .arg(&out_path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("object types"));
    assert!(out_path.exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn list_mode_fails_on_a_malformed_core() {
    let dir = scratch("malformed");
    let bad = dir.join("bad.json");
    std::fs::write(&bad, "{ not json").unwrap();
    let out = bin().arg(&bad).output().unwrap();
    assert!(
        !out.status.success(),
        "a core that cannot be parsed must not exit 0"
    );
    assert!(!String::from_utf8_lossy(&out.stderr).is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn default_emit_without_a_path_writes_into_the_working_directory() {
    // The bundled core has no checkout directory to sit beside, so the default output is the cwd.
    let dir = scratch("cwd");
    let out = bin().current_dir(&dir).arg("--emit").output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(dir.join("UNIVERSAL_ONTOLOGY_REFLECTED.json").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn union_never_claims_collisions_were_resolved() {
    let dir = scratch("nonamespace");
    let assets = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/ontologies");
    let out = bin()
        .arg(core())
        .arg("--union")
        .arg(assets.join("MEDICAL_ONTOLOGY.json"))
        .arg("--no-namespace")
        .arg("--out")
        .arg(dir.join("u.json"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains("resolved by namespacing"), "got: {text}");
    let _ = std::fs::remove_dir_all(dir);
}
