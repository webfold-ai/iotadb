//! The proof gate: the Lean kernel check is a precondition of a green run.
//!
//! This test recomputes the sha256 of every file the proof receipt binds — the pins, the
//! extraction root, the hand-written Lean and **the real Rust sources** the extraction read —
//! and compares them with `proofs/RECEIPT`. It also re-checks the audited theorems' axioms.
//!
//! The consequence is deliberate: editing the verified Rust, the model, the pins or the
//! extraction root makes this test fail until `iotadb-proofs check --write-receipt` has been
//! re-run on a machine with the pinned toolchain. A receipt is evidence of a run; the Lean check
//! the receipt records is the proof.
//!
//! **This test does not need the toolchain.** It checks the binding, not the proof. The proof
//! itself is the Lean kernel's verdict, recorded in the receipt.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The repository root, two levels above the standalone proof-runner crate.
fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The sha256 of a file.
fn sha256_file(path: &Path) -> String {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Read the receipt.
fn receipt(path: &Path) -> BTreeMap<String, String> {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{}: {e}\nrun `cargo run --manifest-path proofs/runner/Cargo.toml -- check --write-receipt` on a machine with the pinned toolchain", path.display()));
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(3, ' ');
        let kind = parts.next().unwrap_or_default();
        let key = parts.next().unwrap_or_default();
        let value = parts.next().unwrap_or_default();
        out.insert(format!("{kind} {key}"), value.to_string());
    }
    out
}

#[test]
fn the_proof_receipt_binds_every_file_it_names() {
    let root = root();
    let path = root.join("proofs/RECEIPT");
    let bound = receipt(&path);
    let digests: Vec<(&String, &String)> = bound
        .iter()
        .filter(|(k, _)| k.starts_with("digest "))
        .collect();
    assert!(
        !digests.is_empty(),
        "the receipt binds no file: it is not evidence of anything"
    );
    for (key, want) in digests {
        let file = key.trim_start_matches("digest ");
        let actual = sha256_file(&root.join(file));
        assert_eq!(
            &actual, want,
            "{file} changed since the receipt was written: the proof is stale until \
             `iotadb-proofs check --write-receipt` has been re-run"
        );
    }
}

#[test]
fn the_proof_receipt_binds_the_real_rust_sources() {
    let root = root();
    let bound = receipt(&root.join("proofs/RECEIPT"));
    for file in [
        "bm25/src/lib.rs",
        "iotadb-log/src/crc32.rs",
        "iotadb-log/src/frame.rs",
    ] {
        assert!(
            bound.contains_key(&format!("digest {file}")),
            "the receipt does not bind {file}: the extraction's input is not pinned by the receipt"
        );
    }
}

#[test]
fn the_audited_theorems_depend_only_on_the_standard_axioms() {
    let root = root();
    let bound = receipt(&root.join("proofs/RECEIPT"));
    let allowed = ["propext", "Classical.choice", "Quot.sound"];
    let mut count = 0;
    for (key, value) in &bound {
        if !key.starts_with("theorem ") {
            continue;
        }
        count += 1;
        for axiom in value
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "-")
        {
            assert!(
                allowed.contains(&axiom),
                "{} depends on {axiom}, which is not one of {allowed:?}",
                key.trim_start_matches("theorem ")
            );
        }
    }
    assert!(count > 0, "the receipt audits no theorem");
}
