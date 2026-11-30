//! The receipt: what a green run binds.
//!
//! A receipt is evidence of a *run*, not a proof. It records
//!
//! * the identity of the tools that ran (their sha256),
//! * the sha256 of every file the run depended on — the pins, the extraction root, the
//!   hand-written Lean, and **the real Rust sources** the extraction read,
//! * the theorems the axiom audit covered and the axioms each of them depends on.
//!
//! `tests/proofs_gate.rs` recomputes the file digests and compares them with the receipt, so
//! editing the verified Rust, the model, the pins or the extraction root makes `cargo test`
//! fail until the gate has been re-run on a machine with the toolchain.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// The axioms a theorem is allowed to depend on.
///
/// `propext` and `Quot.sound` are Lean's own; `Classical.choice` is what a non-constructive
/// proof brings. Anything else — `sorryAx` above all — is refused.
pub const ALLOWED_AXIOMS: &[&str] = &["propext", "Classical.choice", "Quot.sound"];

/// The files the receipt binds, relative to the repository root.
pub const BOUND_FILES: &[&str] = &[
    "proofs/PINS",
    "proofs/boundary-axioms.txt",
    "proofs/extract/Cargo.toml",
    "proofs/extract/lib.rs",
    "proofs/lean/Iotadb.lean",
    "proofs/lean/Iotadb/Audit.lean",
    "proofs/lean/Iotadb/Journal.lean",
    "proofs/lean/lakefile.lean",
    "proofs/lean/lean-toolchain",
    "proofs/runner/Cargo.toml",
    "proofs/runner/src/main.rs",
    "proofs/runner/src/receipt.rs",
    // The real sources the extraction reads. If these change, the receipt is stale.
    "bm25/src/lib.rs",
    "iotadb-log/src/crc32.rs",
    "iotadb-log/src/frame.rs",
];

/// A receipt, as written and as read back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Receipt {
    /// The tools that ran, by name and sha256.
    pub tools: BTreeMap<String, String>,
    /// The files the run bound, by path and sha256.
    pub digests: BTreeMap<String, String>,
    /// The audited theorems and the axioms each depends on.
    pub theorems: BTreeMap<String, Vec<String>>,
}

impl Receipt {
    /// Read a receipt file.
    ///
    /// # Errors
    /// A message naming what could not be read or parsed.
    pub fn parse(text: &str) -> Result<Receipt, String> {
        let mut r = Receipt::default();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((kind, rest)) = line.split_once(' ') else {
                return Err(format!("unreadable receipt line: {line}"));
            };
            let (key, value) = rest.split_once(' ').ok_or_else(|| {
                format!("unreadable receipt line: {line}")
            })?;
            match kind {
                "tool" => {
                    r.tools.insert(key.to_string(), value.to_string());
                }
                "digest" => {
                    r.digests.insert(key.to_string(), value.to_string());
                }
                "theorem" => {
                    let axioms: Vec<String> = value
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && *s != "-")
                        .map(str::to_string)
                        .collect();
                    r.theorems.insert(key.to_string(), axioms);
                }
                other => return Err(format!("unknown receipt record: {other}")),
            }
        }
        Ok(r)
    }

    /// Read a receipt file from disk.
    ///
    /// # Errors
    /// A message naming what could not be read or parsed.
    pub fn read(path: &Path) -> Result<Receipt, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Receipt::parse(&text)
    }

    /// The receipt as text.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str("# iotaDB proof receipt: written by `iotadb-proofs check --write-receipt`.\n");
        out.push_str("# Do not edit: `cargo test` recomputes the digests and fails when they differ.\n");
        for (k, v) in &self.tools {
            out.push_str(&format!("tool {k} {v}\n"));
        }
        for (k, v) in &self.digests {
            out.push_str(&format!("digest {k} {v}\n"));
        }
        for (k, v) in &self.theorems {
            let axioms = if v.is_empty() {
                "-".to_string()
            } else {
                v.join(",")
            };
            out.push_str(&format!("theorem {k} {axioms}\n"));
        }
        out
    }

    /// Check the theorems against the allowed axioms.
    ///
    /// # Errors
    /// A message naming the theorem and the axiom that is not allowed.
    pub fn check_axioms(&self) -> Result<(), String> {
        for (theorem, axioms) in &self.theorems {
            for axiom in axioms {
                if !ALLOWED_AXIOMS.contains(&axiom.as_str()) {
                    return Err(format!(
                        "{theorem} depends on {axiom}, which is not one of {ALLOWED_AXIOMS:?}"
                    ));
                }
            }
        }
        Ok(())
    }
}
