//! Narrow portable verification kernel. No host filesystem, sockets, or unsafe memory slices.
#[path = "../../../src/lore_wire.rs"]
mod lore_wire;
mod xet;
use std::cell::RefCell;
use wirefold::crypto::{blake3, to_hex};

const MAX_INPUT: usize = 4 * 1024 * 1024;
const MAX_MANIFEST: usize = 256 * 1024;
thread_local! {
    static INPUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static OUT: RefCell<[u8; 64]> = const { RefCell::new([0; 64]) };
}

fn hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn hashes(s: &str) -> Option<Vec<String>> {
    if s.is_empty() {
        return Some(Vec::new());
    }
    s.split(',')
        .map(|h| hash(h).then(|| h.to_owned()))
        .collect()
}
fn number(s: &str) -> Option<u64> {
    if s.is_empty() || (s.len() > 1 && s.starts_with('0')) || !s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    s.parse().ok()
}
/// Strict validation of the existing canonical TSV layout; historical permissive
/// native decoding is not changed. The total byte count is checked against
/// persisted chunk sizes by the DO, since legacy version hashes omit that field.
pub fn manifest_identity(bytes: &[u8]) -> Option<String> {
    if bytes.len() > MAX_MANIFEST {
        return None;
    }
    let s = std::str::from_utf8(bytes).ok()?.strip_suffix('\n')?;
    if s.contains(['\n', '\r']) {
        return None;
    }
    let p: Vec<_> = s.split('\t').collect();
    if p.len() != 5 || !hash(p[0]) {
        return None;
    }
    let parents = hashes(p[1])?;
    let mut offset = number(p[2])?;
    let chunks = hashes(p[3])?;
    let mut toc = Vec::new();
    if !p[4].is_empty() {
        for entry in p[4].split(',') {
            let f: Vec<_> = entry.split(':').collect();
            if f.len() != 7 || !matches!(f[0], "l" | "v" | "t" | "d" | "p" | "m") || !hash(f[1]) {
                return None;
            }
            let off = number(f[2])?;
            let len = number(f[3])?;
            if off != offset {
                return None;
            }
            offset = offset.checked_add(len)?;
            toc.push((
                f[0].chars().next()?,
                f[1],
                off,
                len,
                number(f[4])?,
                number(f[5])?,
                number(f[6])?,
            ));
        }
    }
    let digest = lore_wire::version_hash(&chunks, &parents, toc);
    (digest == p[0]).then_some(digest)
}

/// Host supplies bounded bytes directly into the returned Wasm memory range.
/// Calls are synchronous, without interleaved async work; no raw pointer dereference in Rust.
#[no_mangle]
pub extern "C" fn input_buffer(len: usize) -> usize {
    if len > MAX_INPUT {
        return 0;
    }
    INPUT.with(|b| {
        let mut b = b.borrow_mut();
        b.resize(len, 0);
        b.as_mut_ptr() as usize
    })
}
#[no_mangle]
pub extern "C" fn chunk_digest() -> usize {
    let digest = INPUT.with(|b| to_hex(&blake3(&b.borrow())));
    OUT.with(|b| {
        let mut b = b.borrow_mut();
        b.copy_from_slice(digest.as_bytes());
        b.as_ptr() as usize
    })
}
#[no_mangle]
pub extern "C" fn valid_manifest() -> u32 {
    INPUT.with(|b| manifest_identity(&b.borrow()).is_some() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_manifest_and_chunk_wire() {
        let chunk = to_hex(&blake3(b"abc"));
        let root = lore_wire::version_hash(std::slice::from_ref(&chunk), &[], []);
        let line = format!("{root}\t\t3\t{chunk}\t\n");
        assert_eq!(
            manifest_identity(line.as_bytes()).as_deref(),
            Some(root.as_str())
        );
        let child = lore_wire::version_hash(
            std::slice::from_ref(&chunk),
            std::slice::from_ref(&root),
            [('l', chunk.as_str(), 3, 3, 0, 7, 1)],
        );
        let line2 = format!("{child}\t{root}\t3\t{chunk}\tl:{chunk}:3:3:0:7:1\n");
        assert_eq!(
            manifest_identity(line2.as_bytes()).as_deref(),
            Some(child.as_str())
        );
        for bad in [
            line.trim_end().to_owned(),
            line.replace("\t3\t", "\t03\t"),
            line.replace(&root, &"0".repeat(64)),
            line2.replace(":3:3:", ":4:3:"),
            line2.replace("l:", "x:"),
            format!("{line}extra"),
        ] {
            assert!(manifest_identity(bad.as_bytes()).is_none(), "{bad}");
        }
    }
}
