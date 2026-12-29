//! Shared Lorelake content identity. The native Version and its Worker-facing
//! verifier use the same byte preimage and the existing Wirefold/Apeiron hash.
use wirefold::crypto::{blake3, to_hex};

pub(crate) fn version_hash<'a>(
    chunks: &[String],
    parents: &[String],
    toc: impl IntoIterator<Item = (char, &'a str, u64, u64, u64, u64, u64)>,
) -> String {
    let mut buf = Vec::new();
    for h in chunks {
        buf.extend_from_slice(h.as_bytes());
        buf.push(b'\n');
    }
    for p in parents {
        buf.extend_from_slice(p.as_bytes());
    }
    for (kind, hash, offset, len, min, max, rows) in toc {
        buf.push(b'\n');
        buf.push(kind as u8);
        buf.extend_from_slice(hash.as_bytes());
        buf.extend_from_slice(format!(":{offset}:{len}:{min}:{max}:{rows}").as_bytes());
    }
    to_hex(&blake3(&buf))
}
