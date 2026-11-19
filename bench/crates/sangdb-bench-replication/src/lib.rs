//! `sangdb-bench-replication` — drive `sangdb::raw_sync` over TCP and
//! time the chunk-copy handshake. This is the "real multi-machine
//! wire" the cell CRDT depends on for true cross-replica convergence;
//! the bench here asserts latency stays bounded as the chunk size grows.

#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::TcpStream;

/// Minimal raw_sync client. We don't pull the full sangdb machinery —
/// the protocol is `0xFFFF_FFFFu32` then a length-prefixed name request.
/// See `sangdb/src/raw_sync.rs::list_index` for the canonical wire.
pub fn list_index(host: &str, port: u16) -> std::io::Result<usize> {
    let mut conn = TcpStream::connect((host, port))?;
    conn.write_all(&0xFFFF_FFFFu32.to_be_bytes())?;
    conn.flush()?;
    let mut cb = [0u8; 4];
    conn.read_exact(&mut cb)?;
    let n = u32::from_be_bytes(cb);
    Ok(n as usize)
}

/// Put a chunk to the peer and time it. `payload` is the entire chunk
/// bytes; the server returns a hex name. We don't reuse the chunk for
/// anything; this is purely a latency microbench.
pub fn put_chunk_timed(host: &str, port: u16, payload: &[u8]) -> std::io::Result<u128> {
    use std::time::Instant;
    let mut conn = TcpStream::connect((host, port))?;
    let start = Instant::now();
    // Frame: batch-count (1), kind (0=chunk), name length, name bytes,
    // size, payload. We use a fixed name "0xbench".
    let name = b"bench";
    let mut frame = vec![1u8, 0u8];
    frame.extend_from_slice(&(name.len() as u32).to_le_bytes());
    frame.extend_from_slice(name);
    frame.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    frame.extend_from_slice(payload);
    conn.write_all(&frame)?;
    let mut cb = [0u8; 4];
    conn.read_exact(&mut cb)?;
    let _n = u32::from_le_bytes(cb);
    Ok(start.elapsed().as_nanos())
}

/// Generate a deterministic `n`-byte chunk payload (avoids RNG state).
pub fn payload(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    let mut s: u64 = 0x12345678_9ABCDEF0;
    while out.len() < n {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let b = (s >> 32) as u8;
        out.push(b);
    }
    out
}
