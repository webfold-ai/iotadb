//! Shared, bounded peer/origin delivery for existing Lorelake content addresses.
//! A peer inventory is a hint, never authorization or evidence of content.
//! The caller selects an authorized transport and limits the response before allocation.

use std::collections::BTreeMap;
use std::future::Future;
use wirefold::crypto::{blake3, to_hex};

/// Actual source of a verified object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Peer,
    Origin,
}

/// Verify a content address and optional exact extent regardless of transport.
pub fn verify(hash: &str, bytes: &[u8], exact: Option<usize>, limit: usize) -> crate::Result<()> {
    check_address(hash)?;
    if bytes.len() > limit || exact.is_some_and(|n| n != bytes.len()) {
        return Err(crate::Error::Parse(
            "delivery object extent mismatch".into(),
        ));
    }
    if to_hex(&blake3(bytes)) != hash {
        return Err(crate::Error::Parse(format!(
            "delivery hash mismatch: {hash}"
        )));
    }
    Ok(())
}

/// Reject noncanonical addresses before incorporating them into a request.
pub fn check_address(hash: &str) -> crate::Result<()> {
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(crate::Error::Parse("invalid delivery address".into()));
    }
    Ok(())
}

/// A tree's unique file objects and their exact extents, with a bounded wire-byte budget.
pub fn plan<'a>(
    entries: impl IntoIterator<Item = (&'a str, usize)>,
    max_object: usize,
    max_total: usize,
) -> crate::Result<BTreeMap<String, usize>> {
    let mut objects = BTreeMap::new();
    let mut total = 0usize;
    for (hash, size) in entries {
        check_address(hash)?;
        if size > max_object {
            return Err(crate::Error::Parse(
                "delivery object budget exceeded".into(),
            ));
        }
        match objects.entry(hash.to_owned()) {
            std::collections::btree_map::Entry::Occupied(e) if *e.get() != size => {
                return Err(crate::Error::Parse("conflicting object extents".into()));
            }
            std::collections::btree_map::Entry::Occupied(_) => {}
            std::collections::btree_map::Entry::Vacant(e) => {
                total = total
                    .checked_add(size)
                    .filter(|n| *n <= max_total)
                    .ok_or_else(|| crate::Error::Parse("delivery byte budget exceeded".into()))?;
                e.insert(size);
            }
        }
    }
    Ok(objects)
}

/// Fetch from an authorized peer, falling back only on transport failure. A corrupt reply
/// is an integrity failure, not a cache miss. Origin replies receive the identical check.
pub async fn fetch<P, E, FP, FE>(
    hash: &str,
    exact: Option<usize>,
    limit: usize,
    base: &str,
    peer: &P,
    origin: &E,
) -> crate::Result<(Vec<u8>, Source)>
where
    P: Fn(String) -> FP,
    E: Fn(String) -> FE,
    FP: Future<Output = crate::Result<Vec<u8>>>,
    FE: Future<Output = crate::Result<Vec<u8>>>,
{
    check_address(hash)?;
    let (bytes, source) = match peer(format!("{base}/chunks/{hash}")).await {
        Ok(bytes) => (bytes, Source::Peer),
        Err(_) => (
            origin(format!("{base}/external/{hash}")).await?,
            Source::Origin,
        ),
    };
    verify(hash, &bytes, exact, limit)?;
    Ok((bytes, source))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::future::{ready, Future};
    use std::task::{Context, Poll, Waker};

    fn run<T>(future: impl Future<Output = T>) -> T {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("ready test transport unexpectedly pending"),
        }
    }

    #[test]
    fn duplicate_paths_cost_one_object_and_conflicts_fail() {
        let hash = to_hex(&blake3(b"abc"));
        let objects = plan((0..1000).map(|_| (hash.as_str(), 3)), 3, 3).unwrap();
        assert_eq!(objects.len(), 1);
        assert!(plan([(hash.as_str(), 3), (hash.as_str(), 2)], 3, 3).is_err());
        assert!(plan([(hash.as_str(), 3)], 3, 2).is_err());
        assert!(plan([("../file", 3)], 3, 3).is_err());
    }

    #[test]
    fn verifies_both_routes_and_does_not_fallback_on_corruption() {
        let hash = to_hex(&blake3(b"abc"));
        let origins = Cell::new(0);
        let good = |_| {
            origins.set(origins.get() + 1);
            ready(Ok(b"abc".to_vec()))
        };
        let bad = |_| ready(Ok(b"xyz".to_vec()));
        let miss = |_| ready(Err(crate::Error::Parse("miss".into())));
        assert!(run(fetch(&hash, Some(3), 3, "https://origin", &bad, &good)).is_err());
        assert_eq!(origins.get(), 0);
        assert_eq!(
            run(fetch(&hash, Some(3), 3, "https://origin", &miss, &good))
                .unwrap()
                .1,
            Source::Origin
        );
        assert_eq!(origins.get(), 1);
        assert!(run(fetch(&hash, Some(3), 3, "https://origin", &miss, &bad)).is_err());
        assert!(run(fetch(&hash, Some(2), 3, "https://origin", &good, &miss)).is_err());
        assert!(run(fetch(&hash, None, 2, "https://origin", &good, &miss)).is_err());
    }
    #[test]
    fn loopback_delivery_counts_actual_requests() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::time::Instant;
        let payload = vec![0xab; 256 * 1024];
        let hash = to_hex(&blake3(&payload));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            // 64 repeated paths plus one unique object.
            for _ in 0..65 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                assert!(request.starts_with(b"GET /chunks/"));
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                )
                .unwrap();
                socket.write_all(&payload).unwrap();
            }
        });
        let requests = Cell::new(0usize);
        let bytes = Cell::new(0usize);
        let get = |url: String| {
            let path = url.strip_prefix("http://fixture").unwrap();
            let mut stream = TcpStream::connect(address).unwrap();
            write!(
                stream,
                "GET {path} HTTP/1.1\r\nHost: fixture\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).unwrap();
            let offset = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let body = response.split_off(offset);
            requests.set(requests.get() + 1);
            bytes.set(bytes.get() + body.len());
            ready(Ok(body))
        };
        let miss = |_| ready(Err(crate::Error::Parse("origin must not be used".into())));
        let size = 256 * 1024;
        let begin = Instant::now();
        for _ in 0..64 {
            run(fetch(
                &hash,
                Some(size),
                size,
                "http://fixture",
                &get,
                &miss,
            ))
            .unwrap();
        }
        let baseline_us = begin.elapsed().as_micros();
        assert_eq!((requests.get(), bytes.get()), (64, 64 * size));
        requests.set(0);
        bytes.set(0);
        let begin = Instant::now();
        let objects = plan((0..64).map(|_| (hash.as_str(), size)), size, size).unwrap();
        for (hash, size) in objects {
            run(fetch(
                &hash,
                Some(size),
                size,
                "http://fixture",
                &get,
                &miss,
            ))
            .unwrap();
        }
        assert_eq!((requests.get(), bytes.get()), (1, size));
        eprintln!("loopback: baseline_gets=64 baseline_bytes={} baseline_us={baseline_us} bundled_gets=1 bundled_bytes={} bundled_us={}", 64 * size, size, begin.elapsed().as_micros());
        server.join().unwrap();
    }
}
