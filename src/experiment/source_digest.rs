//! The source/code digest: one content hash over the crate paths a run built from.
//!
//! [`Fingerprint`](super::schema::Fingerprint) already separates *what was configured*
//! (`config_digest`) from *what was measured* (`dataset_digest`). This is the third identity:
//! *what code produced it*. The same experiment on two revisions of a crate is two experiments,
//! and a record that cannot tell them apart answers "did we already run this?" with a false yes.
//!
//! The digest is content-addressed, never path-addressed: each file contributes
//! `(root label, path inside the root, sha256 of its bytes)`, the triples are sorted, and one
//! sha256 over them is the answer. So the same code hashes the same on any machine, in any
//! checkout, whatever the absolute path, and moving the arguments around does not change it.
//! A directory that is not source (a VCS store, a build output, an installed dependency) is
//! skipped by name; a path that cannot be read is an error, never a silently partial digest.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

/// Directory names that are never part of a source digest: a VCS store, build outputs, and
/// installed dependencies are all regenerable or foreign, and hashing them would make the digest
/// depend on what was built or fetched rather than on the code.
pub const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules", "__pycache__", ".venv"];

/// sha256 over the contents of every regular file under `paths`, in a deterministic order.
///
/// Each root is labelled by its final path component (its crate name) and each file by its path
/// inside the root, so a file cannot borrow another crate's identity. Symlinks and other
/// non-regular files are not followed.
///
/// # Errors
/// Returns an error when `paths` is empty, when a path does not exist, or when a file cannot be
/// read. A partial digest is worse than none: an unreadable file must never look like an
/// unchanged one. An empty list is an error for the same reason: the digest of no bytes is a
/// *defined* value, and [`Fingerprint::with_source_digest`](super::schema::Fingerprint) would
/// treat it as a known code identity and re-key the fingerprint, silently making every run
/// recorded without a source list unfindable. An unknown code identity must stay unknown.
pub fn source_digest<P: AsRef<Path>>(paths: &[P]) -> io::Result<String> {
    if paths.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source_digest needs at least one path: an empty list has no code identity",
        ));
    }
    let mut entries: Vec<(String, String, String)> = Vec::new();
    for path in paths {
        let root = path.as_ref();
        let label = root.file_name().map_or_else(
            || root.to_string_lossy().into_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
        let meta = fs::symlink_metadata(root).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot read source path {}: {error}", root.display()),
            )
        })?;
        if meta.is_file() {
            entries.push((label, String::new(), file_digest(root)?));
        } else if meta.is_dir() {
            collect(root, root, &label, &mut entries)?;
        } else {
            return Err(io::Error::other(format!(
                "source path is neither a file nor a directory: {}",
                root.display()
            )));
        }
    }
    entries.sort();
    let mut hasher = Sha256::new();
    for (label, relative, digest) in entries {
        for part in [label.as_bytes(), relative.as_bytes(), digest.as_bytes()] {
            hasher.update(part);
            hasher.update([0]);
        }
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn collect(
    root: &Path,
    dir: &Path,
    label: &str,
    out: &mut Vec<(String, String, String)>,
) -> io::Result<()> {
    let mut children: Vec<PathBuf> = fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<_>>()?;
    children.sort();
    for child in children {
        let meta = fs::symlink_metadata(&child)?;
        if meta.is_dir() {
            let name = child
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if SKIPPED_DIRS.contains(&name.as_str()) {
                continue;
            }
            collect(root, &child, label, out)?;
        } else if meta.is_file() {
            let relative = child
                .strip_prefix(root)
                .unwrap_or(&child)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((label.to_string(), relative, file_digest(&child)?));
        }
    }
    Ok(())
}

fn file_digest(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("a parent")).expect("create the parent");
        fs::write(path, contents).expect("write the file");
    }

    #[test]
    fn a_changed_source_changes_the_digest_and_an_unchanged_one_does_not() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let crate_a = dir.path().join("crate-a");
        write(&crate_a, "src/lib.rs", "pub fn answer() -> u32 { 42 }\n");
        write(&crate_a, "Cargo.toml", "[package]\nname = \"crate-a\"\n");

        let first = source_digest(&[&crate_a]).expect("a digest");
        let second = source_digest(&[&crate_a]).expect("a digest");
        assert_eq!(first, second, "the same source is the same digest");

        write(&crate_a, "src/lib.rs", "pub fn answer() -> u32 { 43 }\n");
        let changed = source_digest(&[&crate_a]).expect("a digest");
        assert_ne!(first, changed, "changed code is a changed digest");

        write(&crate_a, "src/new.rs", "");
        let added = source_digest(&[&crate_a]).expect("a digest");
        assert_ne!(changed, added, "a new file is a changed digest");
    }

    #[test]
    fn build_outputs_and_vcs_stores_do_not_enter_the_digest() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let source = dir.path().join("crate-a");
        write(&source, "src/lib.rs", "pub fn answer() -> u32 { 42 }\n");
        let clean = source_digest(&[&source]).expect("a digest");

        write(&source, ".git/objects/ab/cdef", "a commit object");
        write(&source, "target/debug/crate-a", "a binary");
        write(&source, "node_modules/dep/index.js", "installed");
        assert_eq!(source_digest(&[&source]).expect("a digest"), clean);
    }

    #[test]
    fn the_digest_is_order_independent_and_crate_labelled() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let crate_a = dir.path().join("crate-a");
        let crate_b = dir.path().join("crate-b");
        write(&crate_a, "src/lib.rs", "pub fn a() {}\n");
        write(&crate_b, "src/lib.rs", "pub fn b() {}\n");
        assert_eq!(
            source_digest(&[&crate_a, &crate_b]).expect("a digest"),
            source_digest(&[&crate_b, &crate_a]).expect("a digest"),
            "argument order is not part of the identity"
        );

        // Same relative path and contents under a differently named root is a different crate.
        let twin = dir.path().join("crate-twin");
        write(&twin, "src/lib.rs", "pub fn a() {}\n");
        assert_ne!(
            source_digest(&[&crate_a]).expect("a digest"),
            source_digest(&[&twin]).expect("a digest"),
            "the crate name is part of what was built"
        );
    }

    #[test]
    fn an_unreadable_path_fails_closed() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let missing = dir.path().join("not-there");
        assert!(source_digest(&[&missing]).is_err());
    }

    #[test]
    fn an_empty_path_list_is_an_error_not_the_digest_of_nothing() {
        let empty: [&Path; 0] = [];
        let error = source_digest(&empty).expect_err("no paths is no code identity");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
