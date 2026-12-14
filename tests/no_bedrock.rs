//! Structural guard (carried over from iotadb-core's `tests/no_bedrock.rs`): the predecessor monolith must not be
//! a DEPENDENCY of this workspace. The needle is assembled at run time so this file does not contain it.
//!
//! Scope differs from the iotadb-core original on purpose: that crate was written bedrock-free, so it scanned every
//! source line. The iotadb engine files merged in here still carry `bedrock::` provenance in comments, so this scans
//! what actually makes a dependency: every non-comment line of every manifest and of the lockfile.

use std::fs;
use std::path::{Path, PathBuf};

fn needle() -> String {
    ["bed", "rock"].concat()
}

fn manifests(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if p.is_dir() {
            if !matches!(
                name.as_str(),
                "target" | ".git" | ".merge-logs" | ".scratch" | "node_modules"
            ) {
                manifests(&p, out);
            }
        } else if name == "Cargo.toml" {
            out.push(p);
        }
    }
}

#[test]
fn no_forbidden_name_in_manifests_or_lock() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = vec![root.join("Cargo.lock")];
    manifests(root, &mut files);
    let needle = needle();
    let mut hits = Vec::new();
    let mut scanned = 0usize;
    for f in files {
        let Ok(bytes) = fs::read(&f) else { continue };
        scanned += 1;
        let text = String::from_utf8_lossy(&bytes).to_lowercase();
        for (i, line) in text.lines().enumerate() {
            if !line.trim_start().starts_with('#') && line.contains(&needle) {
                hits.push(format!(
                    "{}:{}",
                    f.strip_prefix(root).unwrap_or(&f).display(),
                    i + 1
                ));
            }
        }
    }
    assert!(
        scanned >= 3,
        "scan found {scanned} files; the guard is not looking at the workspace"
    );
    assert!(
        hits.is_empty(),
        "forbidden dependency name found at: {hits:?}"
    );
}
