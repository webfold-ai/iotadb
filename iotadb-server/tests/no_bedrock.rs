//! Structural guard: the predecessor monolith's name must not appear anywhere in this crate's
//! manifest, lockfile or sources. The needle is assembled at run time so this file does not
//! contain it either (the scan covers `tests/` too, including this file).

use std::fs;
use std::path::{Path, PathBuf};

fn needle() -> String {
    ["bed", "rock"].concat()
}

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect(&p, out);
        } else {
            out.push(p);
        }
    }
}

#[test]
fn no_forbidden_name_in_manifest_lock_or_sources() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = vec![root.join("Cargo.toml"), root.join("Cargo.lock")];
    for d in ["src", "examples", "tests", "benches"] {
        collect(&root.join(d), &mut files);
    }
    let needle = needle();
    let mut hits = Vec::new();
    let mut scanned = 0usize;
    for f in files {
        let Ok(bytes) = fs::read(&f) else { continue };
        scanned += 1;
        let text = String::from_utf8_lossy(&bytes).to_lowercase();
        for (i, line) in text.lines().enumerate() {
            if line.contains(&needle) {
                hits.push(format!(
                    "{}:{}",
                    f.strip_prefix(root).unwrap_or(&f).display(),
                    i + 1
                ));
            }
        }
    }
    assert!(
        scanned > 2,
        "scan found no files; the guard is not looking at the crate"
    );
    assert!(hits.is_empty(), "forbidden name found at: {hits:?}");
}
