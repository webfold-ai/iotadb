//! The blob face over HTTP: `PUT|GET|HEAD|DELETE /blob/<name>` and `POST /blob/<name>/mount?from=<other>`, on its own
//! listener (`IOTADB_BLOB_PORT`).
//!
//! WHY A LISTENER OF ITS OWN. The servelet HTTP stack iotaDB is pinned to (rev 098a594, `servelet-h1/src/wire.rs`)
//! reads the whole request body into a `Vec` before any handler runs and refuses a body over 8 MiB. No route on the main
//! HTTP port can therefore stream a PUT, whatever the handler does. A streaming-body seam in servelet would let this move
//! to the main port; until it exists the blob face parses its own small HTTP/1.1 subset here: a request line, headers,
//! a `Content-Length` body read in bounded pieces. Everything else is the existing machinery: the same kleis credential
//! check (`face_auth::FaceAuth`, scope `iotadb:access`), the same `IOTADB_BIND`, the same TLS configuration, the same
//! graceful drain, and the engine in `iotadb::blob`.
//!
//! Subset, stated: `Content-Length` request bodies only (a chunked PUT is refused 411); one `Range: bytes=` range (a
//! multi-range or malformed header is served as the whole object, as RFC 9110 allows); no pipelining beyond keep-alive.
//! Authentication runs on the request head, BEFORE the name is looked at and before any body byte is read.

use crate::face_auth::{FaceAuth, Refusal};
use iotadb::blob::{parse_sha256, BlobError, BlobStore};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;

const MAX_REQUEST_LINE: usize = 8 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 100;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
/// The longest silence between two body reads before an upload is abandoned (nothing becomes visible).
const BODY_IDLE: Duration = Duration::from_secs(30);
const READ_PIECE: usize = 256 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct BlobHttpConfig {
    /// The largest `Content-Length` a PUT may declare; larger is refused 413 before a body byte is read.
    pub max_bytes: u64,
    /// Connections served at once; one more is answered `503` and closed. Each upload holds at most one chunk plus a read
    /// buffer in RAM (4 MiB + 256 KiB by default), so this bounds the face's memory.
    pub max_conns: usize,
}

pub const DEFAULT_MAX_CONNS: usize = 256;

/// A `Content-Length` is ASCII digits only: no sign, no space, no hex, at most 19 digits (`u64::parse` alone accepts `+5`).
fn strict_len(v: &str) -> bool {
    !v.is_empty() && v.len() <= 19 && v.bytes().all(|b| b.is_ascii_digit())
}

pub const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024 * 1024;

#[derive(Debug)]
struct Head {
    method: String,
    target: String,
    http10: bool,
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Why a head could not be read. `Closed` is a peer that went away; `Refuse` is a request that started and was wrong.
enum HeadErr {
    Closed,
    Refuse(u16, &'static str),
}

async fn read_line<R: AsyncBufReadExt + Unpin>(
    r: &mut R,
    limit: usize,
) -> Result<Vec<u8>, HeadErr> {
    let mut buf = Vec::new();
    let n = (&mut *r)
        .take(limit as u64)
        .read_until(b'\n', &mut buf)
        .await
        .map_err(|_| HeadErr::Closed)?;
    if n == 0 {
        return Err(HeadErr::Closed);
    }
    if buf.last() != Some(&b'\n') {
        return Err(if buf.len() >= limit {
            HeadErr::Refuse(431, "head_too_large")
        } else {
            HeadErr::Closed
        });
    }
    buf.pop();
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(buf)
}

async fn read_head<R: AsyncBufReadExt + Unpin>(r: &mut R) -> Result<Head, HeadErr> {
    let line = read_line(r, MAX_REQUEST_LINE).await?;
    let line = String::from_utf8(line).map_err(|_| HeadErr::Refuse(400, "bad_request"))?;
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HeadErr::Refuse(400, "bad_request"));
    };
    let http10 = match version {
        "HTTP/1.1" => false,
        "HTTP/1.0" => true,
        _ => return Err(HeadErr::Refuse(400, "bad_request")),
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut total = 0;
    loop {
        let l = read_line(r, MAX_REQUEST_LINE).await?;
        if l.is_empty() {
            break;
        }
        total += l.len();
        if total > MAX_HEADER_BYTES || headers.len() >= MAX_HEADERS {
            return Err(HeadErr::Refuse(431, "head_too_large"));
        }
        let l = String::from_utf8(l).map_err(|_| HeadErr::Refuse(400, "bad_request"))?;
        if l.starts_with(' ') || l.starts_with('\t') {
            return Err(HeadErr::Refuse(400, "bad_request"));
        }
        let (k, v) = l
            .split_once(':')
            .ok_or(HeadErr::Refuse(400, "bad_request"))?;
        if k.is_empty() || k.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return Err(HeadErr::Refuse(400, "bad_request"));
        }
        let k = k.to_ascii_lowercase();
        let v = v.trim().to_string();
        if k == "content-length" {
            if !strict_len(&v) {
                return Err(HeadErr::Refuse(400, "bad_request"));
            }
            // Two different Content-Length values is a request-smuggling shape.
            if headers.iter().any(|(hk, hv)| *hk == k && *hv != v) {
                return Err(HeadErr::Refuse(400, "bad_request"));
            }
        }
        headers.push((k, v));
    }
    Ok(Head {
        method: method.to_string(),
        target: target.to_string(),
        http10,
        headers,
    })
}

fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        416 => "Range Not Satisfiable",
        422 => "Unprocessable Content",
        428 => "Precondition Required",
        503 => "Service Unavailable",
        431 => "Request Header Fields Too Large",
        _ => "Internal Server Error",
    }
}

/// JSON-escape a string we are about to put inside quotes.
fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
    close: bool,
}

impl Reply {
    fn json(status: u16, body: String) -> Reply {
        Reply {
            status,
            headers: vec![("content-type", "application/json".into())],
            body: body.into_bytes(),
            close: false,
        }
    }
    fn error(status: u16, code: &str, message: &str) -> Reply {
        Reply::json(
            status,
            format!(
                "{{\"error\":\"{}\",\"message\":\"{}\"}}",
                esc(code),
                esc(message)
            ),
        )
    }
    fn closing(mut self) -> Reply {
        self.close = true;
        self
    }
    fn with(mut self, k: &'static str, v: impl Into<String>) -> Reply {
        self.headers.push((k, v.into()));
        self
    }
}

fn blob_error(e: &BlobError) -> Reply {
    let status = match e {
        BlobError::InvalidName(_) | BlobError::BadDigest(_) | BlobError::BadParams(_) => 400,
        BlobError::NotFound => 404,
        BlobError::DigestMismatch { .. } => 422,
        BlobError::Corrupt(_) | BlobError::Io(_) => 500,
        BlobError::Busy(_) => 503,
        BlobError::Refused(_) => 409,
    };
    // The message names the rule, never the caller's input.
    let message = match e {
        BlobError::DigestMismatch { expected, actual } => {
            format!("expected sha256 {expected}, the body hashes to {actual}")
        }
        BlobError::Io(_) => "storage error".to_string(),
        other => other.to_string(),
    };
    if matches!(e, BlobError::Io(_) | BlobError::Corrupt(_)) {
        eprintln!("iotadb-server: blob face: {e}");
    }
    Reply::error(status, e.code(), &message)
}

async fn write_reply<W: AsyncWrite + Unpin>(
    w: &mut W,
    r: &Reply,
    head_only: bool,
) -> std::io::Result<()> {
    let mut s = format!("HTTP/1.1 {} {}\r\n", r.status, reason(r.status));
    for (k, v) in &r.headers {
        s.push_str(&format!("{k}: {v}\r\n"));
    }
    if r.status != 204 && !r.headers.iter().any(|(k, _)| *k == "content-length") {
        s.push_str(&format!("content-length: {}\r\n", r.body.len()));
    }
    s.push_str(&format!(
        "connection: {}\r\n\r\n",
        if r.close { "close" } else { "keep-alive" }
    ));
    w.write_all(s.as_bytes()).await?;
    if !head_only && r.status != 204 {
        w.write_all(&r.body).await?;
    }
    w.flush().await
}

/// A parsed `Range: bytes=...` against an object of `size` bytes.
enum Range {
    Whole,
    Part(u64, u64),
    Unsatisfiable,
}

fn parse_range(h: Option<&str>, size: u64) -> Range {
    let Some(h) = h else { return Range::Whole };
    let Some(spec) = h.strip_prefix("bytes=") else {
        return Range::Whole;
    };
    if spec.contains(',') {
        return Range::Whole;
    }
    let Some((a, b)) = spec.split_once('-') else {
        return Range::Whole;
    };
    let (a, b) = (a.trim(), b.trim());
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let (start, end) = match (digits(a), digits(b)) {
        (true, true) => match (a.parse::<u64>(), b.parse::<u64>()) {
            (Ok(a), Ok(b)) if a <= b => (a, b),
            _ => return Range::Whole,
        },
        (true, false) if b.is_empty() => match a.parse::<u64>() {
            Ok(a) => (a, u64::MAX),
            Err(_) => return Range::Whole,
        },
        (false, true) if a.is_empty() => match b.parse::<u64>() {
            Ok(0) => return Range::Unsatisfiable,
            Ok(n) => (size.saturating_sub(n), u64::MAX),
            Err(_) => return Range::Whole,
        },
        _ => return Range::Whole,
    };
    if size == 0 || start >= size {
        return Range::Unsatisfiable;
    }
    Range::Part(start, end.min(size - 1))
}

/// Serve one connection until it closes.
pub async fn handle_connection<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: S,
    store: BlobStore,
    auth: Option<Arc<FaceAuth>>,
    cfg: BlobHttpConfig,
) {
    let mut r = BufReader::with_capacity(64 * 1024, stream);
    loop {
        // Between requests the connection is idle, not slow.
        match tokio::time::timeout(Duration::from_secs(60), r.fill_buf()).await {
            Ok(Ok(b)) if !b.is_empty() => {}
            _ => break,
        }
        let head = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut r)).await {
            Ok(Ok(h)) => h,
            Ok(Err(HeadErr::Refuse(s, c))) => {
                let _ = write_reply(
                    &mut r,
                    &Reply::error(s, c, "the request head was refused").closing(),
                    false,
                )
                .await;
                break;
            }
            _ => break,
        };
        let keep_alive = !head.http10
            && !head
                .header("connection")
                .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        // Signed Hub transfers are scoped to an immutable repository object and
        // method. The regular blob routes below still require the operator key.
        if head.target.starts_with("/hub-lfs/") {
            let outcome = match crate::hub_lfs::ticket(&head.method, &head.target) {
                Some(t) if head.method == "PUT" && head.header("content-length")
                    .and_then(|v| v.parse::<u64>().ok()) == Some(t.size) => {
                    put(&mut r, &head, &store, cfg, &t.name, None, Some(&t.oid)).await
                }
                Some(t) if matches!(head.method.as_str(), "GET" | "HEAD")
                    && !head.header("content-length").is_some_and(|v| v != "0")
                    && head.header("transfer-encoding").is_none()
                    && store.stat(&t.name).is_ok_and(|i| i.size == t.size && i.sha256 == t.oid) => {
                    get(&mut r, &head, &store, &t.name).await
                }
                _ => Outcome::Reply(Reply::error(403, "forbidden", "invalid or expired transfer").closing()),
            };
            match outcome {
                Outcome::Reply(mut reply) => {
                    if !keep_alive { reply.close = true; }
                    if write_reply(&mut r, &reply, head.method == "HEAD").await.is_err() || reply.close { break; }
                }
                Outcome::Streamed if keep_alive => {},
                _ => break,
            }
            continue;
        }
        // Authentication first: before the path is looked at and before any body byte.
        if let Some(a) = &auth {
            let key = head
                .header("authorization")
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::trim)
                .filter(|k| !k.is_empty());
            let verdict = match key {
                Some(k) => a.check(k),
                None => Err(Refusal::Unauthorized("MISSING")),
            };
            if let Err(refusal) = verdict {
                eprintln!("iotadb-server: blob face refused a request: {refusal:?}");
                let reply = match refusal {
                    Refusal::Unauthorized(_) => Reply::error(
                        401,
                        "unauthorized",
                        "a kleis key with scope iotadb:access is required",
                    )
                    .with("www-authenticate", "Bearer"),
                    Refusal::MissingScope => {
                        Reply::error(403, "forbidden", "the key lacks scope iotadb:access")
                    }
                };
                // The body (if any) was not read: the connection cannot be reused.
                let _ = write_reply(&mut r, &reply.closing(), head.method == "HEAD").await;
                break;
            }
        }
        let head_only = head.method == "HEAD";
        let outcome = route(&mut r, &head, &store, cfg).await;
        match outcome {
            Outcome::Reply(mut reply) => {
                if !keep_alive {
                    reply.close = true;
                }
                if write_reply(&mut r, &reply, head_only).await.is_err() || reply.close {
                    break;
                }
            }
            Outcome::Streamed => {
                if !keep_alive {
                    break;
                }
            }
            Outcome::Abort => break,
        }
    }
    let _ = r.shutdown().await;
}

enum Outcome {
    Reply(Reply),
    /// The response was written by the handler, whole and correct.
    Streamed,
    /// The response could not be completed (a mid-stream failure): close without a clean ending.
    Abort,
}

async fn route<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    r: &mut BufReader<S>,
    head: &Head,
    store: &BlobStore,
    cfg: BlobHttpConfig,
) -> Outcome {
    let (path, query) = match head.target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (head.target.as_str(), None),
    };
    // The RAW path: no percent-decoding, no normalisation. A `%` fails the name check.
    let Some(rest) = path.strip_prefix("/blob/") else {
        return Outcome::Reply(Reply::error(404, "not_found", "no such route").closing());
    };
    if crate::hub_lfs::reserved(rest) || query.is_some_and(|q| q.strip_prefix("from=").is_some_and(crate::hub_lfs::reserved)) {
        return Outcome::Reply(Reply::error(403, "forbidden", "reserved Hub object namespace").closing());
    }
    let has_body = head.header("content-length").is_some_and(|v| v != "0")
        || head.header("transfer-encoding").is_some();
    match head.method.as_str() {
        "PUT" => put(r, head, store, cfg, rest, query, None).await,
        "GET" | "HEAD" | "DELETE" | "POST" if has_body => {
            Outcome::Reply(Reply::error(400, "bad_request", "this method takes no body").closing())
        }
        "GET" | "HEAD" if query.is_some() => Outcome::Reply(Reply::error(
            400,
            "bad_request",
            "no query parameters on this route",
        )),
        "GET" | "HEAD" => get(r, head, store, rest).await,
        "DELETE" if query.is_some() => Outcome::Reply(Reply::error(
            400,
            "bad_request",
            "no query parameters on this route",
        )),
        "DELETE" => {
            let (s, n) = (store.clone(), rest.to_string());
            match tokio::task::spawn_blocking(move || s.delete(&n)).await {
                Ok(Ok(())) => Outcome::Reply(Reply {
                    status: 204,
                    headers: vec![],
                    body: vec![],
                    close: false,
                }),
                Ok(Err(e)) => Outcome::Reply(blob_error(&e)),
                Err(_) => Outcome::Reply(Reply::error(500, "io", "storage error")),
            }
        }
        "POST" => {
            let Some(dst) = rest.strip_suffix("/mount") else {
                return Outcome::Reply(Reply::error(404, "not_found", "no such route"));
            };
            let from = query.and_then(|q| q.strip_prefix("from="));
            let Some(from) = from else {
                return Outcome::Reply(Reply::error(
                    400,
                    "bad_request",
                    "mount needs ?from=<name>",
                ));
            };
            let (s, d, f) = (store.clone(), dst.to_string(), from.to_string());
            match tokio::task::spawn_blocking(move || s.mount(&d, &f)).await {
                Ok(Ok(info)) => Outcome::Reply(Reply::json(
                    201,
                    format!(
                        "{{\"size\":{},\"sha256\":\"{}\",\"chunks\":{},\"copied_bytes\":0}}",
                        info.size, info.sha256, info.chunks
                    ),
                )),
                Ok(Err(e)) => Outcome::Reply(blob_error(&e)),
                Err(_) => Outcome::Reply(Reply::error(500, "io", "storage error")),
            }
        }
        _ => Outcome::Reply(
            Reply::error(
                405,
                "method_not_allowed",
                "PUT, GET, HEAD, DELETE, POST (mount)",
            )
            .with("allow", "PUT, GET, HEAD, DELETE, POST"),
        ),
    }
}

async fn put<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    r: &mut BufReader<S>,
    head: &Head,
    store: &BlobStore,
    cfg: BlobHttpConfig,
    name: &str,
    query: Option<&str>,
    expected_override: Option<&str>,
) -> Outcome {
    // Every refusal before the body is read closes the connection: the unread body cannot be skipped.
    let refuse = |rep: Reply| Outcome::Reply(rep.closing());
    if query.is_some() {
        return refuse(Reply::error(
            400,
            "bad_request",
            "no query parameters on this route",
        ));
    }
    if head.header("transfer-encoding").is_some() {
        return refuse(Reply::error(
            411,
            "length_required",
            "a PUT needs Content-Length; chunked request bodies are not supported",
        ));
    }
    let Some(len) = head.header("content-length") else {
        return refuse(Reply::error(
            411,
            "length_required",
            "a PUT needs Content-Length",
        ));
    };
    let Some(len) = Some(len)
        .filter(|l| strict_len(l))
        .and_then(|l| l.parse::<u64>().ok())
    else {
        return refuse(Reply::error(
            400,
            "bad_request",
            "Content-Length is not a number",
        ));
    };
    let Some(expected) = expected_override.or_else(|| head.header("x-content-sha256")) else {
        return refuse(Reply::error(
            428,
            "digest_required",
            "send the expected SHA-256 of the body in X-Content-Sha256",
        ));
    };
    if let Err(e) = parse_sha256(expected) {
        return refuse(blob_error(&e));
    }
    if len > cfg.max_bytes {
        return refuse(Reply::error(
            413,
            "too_large",
            &format!(
                "Content-Length {len} exceeds the {} byte limit",
                cfg.max_bytes
            ),
        ));
    }
    // The name is validated here, before the body: `begin_upload` checks it.
    let mut upload = match store.begin_upload(name, expected) {
        Ok(u) => u,
        Err(e) => return refuse(blob_error(&e)),
    };
    if head
        .header("expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
        && r.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await.is_err()
    {
        return Outcome::Abort;
    }
    let mut remaining = len;
    let mut buf = vec![0u8; READ_PIECE];
    while remaining > 0 {
        let want = remaining.min(READ_PIECE as u64) as usize;
        let n = match tokio::time::timeout(BODY_IDLE, r.read(&mut buf[..want])).await {
            Ok(Ok(n)) if n > 0 => n,
            // EOF or a stalled peer mid-body: the upload is dropped, nothing became visible.
            _ => return Outcome::Abort,
        };
        remaining -= n as u64;
        let joined = tokio::task::spawn_blocking(move || {
            let res = upload.write(&buf[..n]);
            (upload, buf, res)
        })
        .await;
        match joined {
            Ok((u, b, Ok(()))) => {
                upload = u;
                buf = b;
            }
            Ok((_, _, Err(e))) => return refuse(blob_error(&e)),
            Err(_) => return refuse(Reply::error(500, "io", "storage error")),
        }
    }
    match tokio::task::spawn_blocking(move || upload.finish()).await {
        Ok(Ok(info)) => Outcome::Reply(
            Reply::json(
                201,
                format!(
                    "{{\"size\":{},\"sha256\":\"{}\",\"chunks\":{}}}",
                    info.size, info.sha256, info.chunks
                ),
            )
            .with("etag", format!("\"{}\"", info.sha256)),
        ),
        Ok(Err(e)) => Outcome::Reply(blob_error(&e)),
        Err(_) => Outcome::Reply(Reply::error(500, "io", "storage error")),
    }
}

async fn get<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    r: &mut BufReader<S>,
    head: &Head,
    store: &BlobStore,
    name: &str,
) -> Outcome {
    let head_only = head.method == "HEAD";
    let (s, n) = (store.clone(), name.to_string());
    let info = match tokio::task::spawn_blocking(move || s.stat(&n)).await {
        Ok(Ok(i)) => i,
        Ok(Err(e)) => return Outcome::Reply(blob_error(&e)),
        Err(_) => return Outcome::Reply(Reply::error(500, "io", "storage error")),
    };
    let common = |status: u16, len: u64| {
        Reply {
            status,
            headers: vec![
                ("content-type", "application/octet-stream".into()),
                ("content-length", len.to_string()),
            ],
            body: vec![],
            close: false,
        }
        .with("accept-ranges", "bytes")
        .with("x-content-sha256", info.sha256.clone())
        .with("etag", format!("\"{}\"", info.sha256))
    };
    let (status, start, end) = match parse_range(head.header("range"), info.size) {
        Range::Whole => (200, 0, info.size.saturating_sub(1)),
        Range::Part(a, b) => (206, a, b),
        Range::Unsatisfiable => {
            return Outcome::Reply(
                Reply::error(
                    416,
                    "range_not_satisfiable",
                    "the range is outside the blob",
                )
                .with("content-range", format!("bytes */{}", info.size)),
            );
        }
    };
    let len = if info.size == 0 { 0 } else { end - start + 1 };
    let mut reply = common(status, len);
    if status == 206 {
        reply = reply.with(
            "content-range",
            format!("bytes {start}-{end}/{}", info.size),
        );
    }
    if head_only || len == 0 {
        return Outcome::Reply(reply);
    }
    if write_reply(r, &reply, true).await.is_err() {
        return Outcome::Abort;
    }
    // One chunk is read, re-hashed and handed over at a time; a channel of one keeps the reader a single chunk ahead.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, ()>>(1);
    let (s, n) = (store.clone(), name.to_string());
    let reader = tokio::task::spawn_blocking(move || {
        let res = s.read_range(&n, start, end, &mut |b| {
            tx.blocking_send(Ok(b.to_vec())).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::BrokenPipe, "client went away")
            })
        });
        if res.is_err() {
            let _ = tx.blocking_send(Err(()));
        }
    });
    let mut sent = 0u64;
    while let Some(piece) = rx.recv().await {
        match piece {
            Ok(bytes) => {
                if r.write_all(&bytes).await.is_err() {
                    return Outcome::Abort;
                }
                sent += bytes.len() as u64;
            }
            // A chunk failed its re-hash (or vanished) mid-stream: the promised length will not be met, so the
            // connection is cut instead of ending cleanly. The client sees a truncated body, never wrong bytes.
            Err(()) => return Outcome::Abort,
        }
    }
    let _ = reader.await;
    if sent != len || r.flush().await.is_err() {
        return Outcome::Abort;
    }
    Outcome::Streamed
}

/// The accept loop: stop accepting on `stop`, then let live connections finish for at most `timeout`.
pub async fn serve(
    addr: (String, u16),
    store: BlobStore,
    auth: Option<Arc<FaceAuth>>,
    cfg: BlobHttpConfig,
    tls: Option<Arc<rustls::ServerConfig>>,
    mut stop: watch::Receiver<bool>,
    timeout: Duration,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    let mut connections = JoinSet::new();
    let permits = Arc::new(tokio::sync::Semaphore::new(cfg.max_conns.max(1)));
    // An accept error is this listener's trouble, not a reason to end the server: the guard writes
    // at most one line per interval (plus one when it clears) and returns the back-off.
    let mut guard = iotadb::accept::AcceptGuard::new("blob face");
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            accepted = listener.accept() => {
                // An accept error (EMFILE, ECONNABORTED) is the listener's trouble, not a reason to end the server: log and go on.
                let (stream, _peer) = match accepted {
                    Ok(a) => {
                        guard.on_success(Instant::now(), &mut iotadb::accept::stderr_sink());
                        a
                    }
                    Err(e) => {
                        let wait = guard.on_error(Instant::now(), &e, &mut iotadb::accept::stderr_sink());
                        // Select the stop during the back-off: a 1 s ceiling must not delay a shutdown.
                        if iotadb::accept::backoff_or_stop(wait, &mut stop).await {
                            break;
                        }
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    // Over the cap: say so and close, without reading anything (in its own task, bounded, so a peer that
                    // never reads cannot hold the accept loop).
                    tokio::spawn(async move {
                        let mut stream = stream;
                        let _ = tokio::time::timeout(Duration::from_secs(2), async {
                            let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
                            let _ = stream.shutdown().await;
                        })
                        .await;
                    });
                    continue;
                };
                let (store, auth, tls) = (store.clone(), auth.clone(), tls.clone());
                connections.spawn(async move {
                    let _permit = permit;
                    match tls {
                        Some(config) => {
                            if let Ok(s) = tokio_rustls::TlsAcceptor::from(config).accept(stream).await {
                                handle_connection(s, store, auth, cfg).await;
                            }
                        }
                        None => handle_connection(stream, store, auth, cfg).await,
                    }
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    drop(listener);
    let _ = tokio::time::timeout(timeout, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}
