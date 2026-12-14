//! The lorelake raw batch protocol's client primitives — promoted out of
//! `examples/lorelake_sync.rs` (which had them as private `fn`s) so a real caller (not just the
//! standalone sync CLI) can pull/push chunks against a dialkey-resolved peer. No HTTP, no S3, no
//! credentials: a length-prefixed TCP frame protocol against `bin/lorelake_server.rs`'s raw
//! listener — `LIST` (0xFFFF_FFFF), `GET` (0xFFFF_FFFE), and a count-prefixed batch `PUT` (any
//! other leading `u32`), content-addressed throughout (the name IS the blake3 hash, [`chunk_hash`]).
//!
//! This is the wire protocol `lorelake_sync.rs` already runs in production between two peers;
//! this module is that protocol with a `pub` surface, not a new one.

use super::chunk_hash;
use std::io::{Read, Write};
use std::net::TcpStream;

fn read_exact(conn: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<()> {
    let mut got = 0;
    while got < buf.len() {
        match conn.read(&mut buf[got..]) {
            Ok(0) => return Err(std::io::Error::other("eof")),
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// `LIST` — every chunk name (hash) and byte length the peer at `host:port` currently holds.
pub fn list_index(host: &str, port: u16) -> std::io::Result<Vec<(String, u64)>> {
    let mut conn = TcpStream::connect((host, port))?;
    conn.write_all(&0xFFFF_FFFFu32.to_be_bytes())?;
    conn.flush()?;
    let mut cb = [0u8; 4];
    read_exact(&mut conn, &mut cb)?;
    let n = u32::from_be_bytes(cb) as usize;
    let mut out = Vec::with_capacity(n);
    let mut lb = [0u8; 4];
    for _ in 0..n {
        read_exact(&mut conn, &mut lb)?;
        let nl = u32::from_be_bytes(lb) as usize;
        let mut name = vec![0u8; nl];
        read_exact(&mut conn, &mut name)?;
        read_exact(&mut conn, &mut lb)?;
        let sz = u32::from_be_bytes(lb) as u64;
        out.push((String::from_utf8_lossy(&name).to_string(), sz));
    }
    Ok(out)
}

/// `GET` — one chunk's bytes by name (its content hash), or `None` if the peer doesn't have it.
/// The caller re-verifies [`chunk_hash`] against `name` — this function does not, so a caller that
/// skips the check is choosing to trust the peer, not a guarantee this protocol makes for them.
pub fn get_chunk(host: &str, port: u16, name: &str) -> std::io::Result<Option<Vec<u8>>> {
    let mut conn = TcpStream::connect((host, port))?;
    conn.write_all(&0xFFFF_FFFEu32.to_be_bytes())?;
    conn.write_all(&(name.len() as u32).to_be_bytes())?;
    conn.write_all(name.as_bytes())?;
    conn.flush()?;
    let mut lb = [0u8; 4];
    read_exact(&mut conn, &mut lb)?;
    let len = u32::from_be_bytes(lb) as usize;
    if len == 0 {
        return Ok(None);
    }
    let mut data = vec![0u8; len];
    read_exact(&mut conn, &mut data)?;
    Ok(Some(data))
}

/// Fetch one chunk and verify it against its own content hash before returning it — the
/// integrity check content-addressing buys, made mandatory rather than left to the caller.
pub fn get_chunk_verified(host: &str, port: u16, hash: &str) -> std::io::Result<Option<Vec<u8>>> {
    match get_chunk(host, port, hash)? {
        Some(data) if chunk_hash(&data) == hash => Ok(Some(data)),
        Some(_) => Err(std::io::Error::other(format!(
            "peer chunk hash mismatch for {hash}"
        ))),
        None => Ok(None),
    }
}

/// Batch `PUT` — one chunk, content-addressed by its own hash (matching the server's `kind=0`
/// frame). A single-entry batch; `lorelake_sync.rs`'s own `flush()` is the many-entry form of the
/// exact same frame shape, kept private there since only this module's callers need one at a time.
pub fn put_chunk(host: &str, port: u16, data: &[u8]) -> std::io::Result<String> {
    let name = chunk_hash(data);
    let mut conn = TcpStream::connect((host, port))?;
    let mut frame = 1u32.to_be_bytes().to_vec(); // batch count = 1
    frame.push(0); // kind: chunk
    frame.extend_from_slice(&(name.len() as u32).to_be_bytes());
    frame.extend_from_slice(name.as_bytes());
    frame.extend_from_slice(&(data.len() as u32).to_be_bytes());
    frame.extend_from_slice(data);
    conn.write_all(&frame)?;
    conn.flush()?;
    let mut ack = [0u8; 1];
    read_exact(&mut conn, &mut ack)?;
    conn.write_all(&0u32.to_be_bytes())?; // end of stream marker
    conn.flush()?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A minimal in-process stand-in for `bin/lorelake_server.rs`'s raw listener — just enough of
    /// the protocol (LIST/GET/single-entry batch PUT) to prove this module's client side against
    /// a real socket, without spawning the full server binary (its HTTP/S3/gossip faces are not
    /// this module's concern). Accepts connections for the test's lifetime and serves each on its
    /// own thread, matching the real server's one-thread-per-connection shape — every client call
    /// in this module opens its own connection, so a test that calls `put_chunk` then
    /// `list_index` genuinely needs two.
    fn spawn_test_server() -> u16 {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().unwrap().port();
        let store: Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>> =
            Arc::new(Mutex::new(std::collections::HashMap::new()));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = match stream {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let store = store.clone();
                std::thread::spawn(move || loop {
                    let mut cb = [0u8; 4];
                    if read_exact(&mut stream, &mut cb).is_err() {
                        break;
                    }
                    let count = u32::from_be_bytes(cb);
                    if count == 0 {
                        break;
                    }
                    if count == 0xFFFF_FFFF {
                        let entries: Vec<(String, usize)> = store
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|(k, v)| (k.clone(), v.len()))
                            .collect();
                        let mut out = (entries.len() as u32).to_be_bytes().to_vec();
                        for (n, dl) in entries {
                            out.extend_from_slice(&(n.len() as u32).to_be_bytes());
                            out.extend_from_slice(n.as_bytes());
                            out.extend_from_slice(&(dl as u32).to_be_bytes());
                        }
                        let _ = stream.write_all(&out);
                        continue;
                    }
                    if count == 0xFFFF_FFFE {
                        let mut lb = [0u8; 4];
                        if read_exact(&mut stream, &mut lb).is_err() {
                            break;
                        }
                        let nl = u32::from_be_bytes(lb) as usize;
                        let mut name = vec![0u8; nl];
                        if read_exact(&mut stream, &mut name).is_err() {
                            break;
                        }
                        let name = String::from_utf8_lossy(&name).to_string();
                        let data = store.lock().unwrap().get(&name).cloned();
                        let mut out = Vec::new();
                        match data {
                            Some(d) => {
                                out.extend_from_slice(&(d.len() as u32).to_be_bytes());
                                out.extend_from_slice(&d);
                            }
                            None => out.extend_from_slice(&0u32.to_be_bytes()),
                        }
                        let _ = stream.write_all(&out);
                        continue;
                    }
                    // batch PUT: `count` entries of kind+name+data.
                    let mut ok = true;
                    for _ in 0..count {
                        let mut kb = [0u8; 1];
                        if read_exact(&mut stream, &mut kb).is_err() {
                            ok = false;
                            break;
                        }
                        let mut lb = [0u8; 4];
                        if read_exact(&mut stream, &mut lb).is_err() {
                            ok = false;
                            break;
                        }
                        let nl = u32::from_be_bytes(lb) as usize;
                        let mut name = vec![0u8; nl];
                        if read_exact(&mut stream, &mut name).is_err() {
                            ok = false;
                            break;
                        }
                        if read_exact(&mut stream, &mut lb).is_err() {
                            ok = false;
                            break;
                        }
                        let dl = u32::from_be_bytes(lb) as usize;
                        let mut data = vec![0u8; dl];
                        if read_exact(&mut stream, &mut data).is_err() {
                            ok = false;
                            break;
                        }
                        store
                            .lock()
                            .unwrap()
                            .insert(String::from_utf8_lossy(&name).to_string(), data);
                    }
                    let _ = stream.write_all(&[u8::from(ok)]);
                });
            }
        });
        port
    }

    #[test]
    fn put_then_get_round_trips_over_a_real_socket() {
        let port = spawn_test_server();
        let data = b"a real dataset chunk, over a real TCP socket".to_vec();
        let hash = put_chunk("127.0.0.1", port, &data).expect("put must succeed");
        assert_eq!(
            hash,
            chunk_hash(&data),
            "put returns the content hash it stored under"
        );

        let fetched = get_chunk_verified("127.0.0.1", port, &hash)
            .expect("get must succeed")
            .expect("the chunk we just put must be present");
        assert_eq!(fetched, data);
    }

    #[test]
    fn get_of_an_unknown_hash_is_none_not_an_error() {
        let port = spawn_test_server();
        let found = get_chunk_verified("127.0.0.1", port, "0".repeat(64).as_str())
            .expect("a miss must not be a transport error");
        assert!(found.is_none());
    }

    #[test]
    fn list_reports_every_committed_chunk() {
        let port = spawn_test_server();
        // Each call opens its own connection (`put_chunk` for the write, `list_index` for the
        // read) — the server accepts connections for its whole lifetime, one thread per
        // connection, matching the real server's shape, so this needs no special sequencing.
        let a = put_chunk("127.0.0.1", port, b"chunk a").unwrap();
        let idx = list_index("127.0.0.1", port).expect("list must succeed on its own connection");
        assert!(
            idx.iter().any(|(n, _)| n == &a),
            "the committed chunk must be listed: {idx:?}"
        );
    }
}
