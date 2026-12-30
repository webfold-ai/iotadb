//! The row face's wire — a real RESP2 (Redis Serialization Protocol) server over the row face's
//! `Table<String, RowValue>`, closing the gap `http.rs`'s own doc names: "Row/edge stay in-process
//! only (no wire routes yet — a real follow-on, not silently dropped)." Unlike the other four
//! faces, RESP is a raw TCP protocol (not HTTP), so it can't ride `bedrock::Router` — it's its own
//! `TcpListener` accept loop.
//!
//! **Scope:** wire-compatible GET/SET (incl. `NX`/`XX`)/GETDEL/DEL/EXISTS/EXPIRE/TTL/KEYS/FLUSHALL + list (RPUSH/LPUSH/
//! BRPOP/BLPOP/LLEN/LRANGE/LREM/LTRIM) + sorted set (ZADD/ZREM/ZRANGE/ZRANGEBYSCORE/
//! ZREMRANGEBYSCORE/ZCARD) + hash (HSET/HGET/HDEL/HGETALL/HLEN/HEXISTS/HKEYS/HINCRBY) +
//! bounded key-local transactions (MULTI/EXEC/DISCARD) + INCR/INCRBY/DECR/DECRBY.
//! EXEC uses one atomic journal frame; WATCH, blocking operations, global commands,
//! and SET options inside MULTI are explicitly unsupported. Not full Redis/BullMQ parity.

use wirefold::Table;

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, ToSocketAddrs};
use tokio::sync::Mutex;

/// One row's stored bytes plus its optional expiry instant (`SET ... EX/PX`, `EXPIRE`/`PEXPIRE`).
/// `None` means no TTL — the Redis default.
pub type RowValue = (Vec<u8>, Option<Instant>);
/// The string table — a plain key→bytes store.
pub type RowTable = Table<String, RowValue>;
/// List table — key → ordered elements.
pub type ListTable = Table<String, (Vec<Vec<u8>>, Option<Instant>)>;
/// Sorted set table — key → (members-with-scores, expiry).
pub type ZSetTable = Table<String, (Vec<(Vec<u8>, f64)>, Option<Instant>)>;
/// Hash table — key → (field-value-pairs, expiry).
pub type HashTable = Table<String, (Vec<(Vec<u8>, Vec<u8>)>, Option<Instant>)>;

pub type SharedRow = Arc<Mutex<RowTable>>;
pub type SharedList = Arc<Mutex<ListTable>>;
pub type SharedZSet = Arc<Mutex<ZSetTable>>;
pub type SharedHash = Arc<Mutex<HashTable>>;

/// All data tables shared across connections, plus a notify channel for blocking pops.
pub struct RespState {
    pub strings: SharedRow,
    pub lists: SharedList,
    pub zsets: SharedZSet,
    pub hashes: SharedHash,
    /// Wakes blocking-pop waiters when any list key is pushed to.
    pub list_notify: Arc<tokio::sync::Notify>,
    /// Write-ahead journal of all four faces; `None` for an explicitly ephemeral state. See [`crate::resp_durable`].
    pub journal: Option<Arc<std::sync::Mutex<crate::resp_durable::RowJournal>>>,
}

/// A RAM-ONLY state: every key is gone when the process ends, a `kill -9` included. Named `ephemeral` on purpose
/// (it was `new_state`): nothing that holds state anyone needs afterwards may use it. Use [`open_durable`] for
/// that; this exists for tests and for the server's explicit `IOTADB_EPHEMERAL=1` mode.
#[must_use]
pub fn new_ephemeral_state() -> RespState {
    RespState {
        strings: Arc::new(Mutex::new(Table::new())),
        lists: Arc::new(Mutex::new(Table::new())),
        zsets: Arc::new(Mutex::new(Table::new())),
        hashes: Arc::new(Mutex::new(Table::new())),
        list_notify: Arc::new(tokio::sync::Notify::new()),
        journal: None,
    }
}

/// A state whose four faces (strings, lists, sorted sets, hashes) are journaled in `dir` and replayed on open. A
/// damaged journal is an error, never a silent empty store.
pub fn open_durable(dir: &std::path::Path) -> io::Result<RespState> {
    let (journal, rec) = crate::resp_durable::RowJournal::open(dir)?;
    // The journal drops rows whose expiry passed before the open; one that passes in the instant between is
    // dropped here too (`to_instant` is `None`).
    fn expiry(exp: Option<u64>) -> Option<Option<Instant>> {
        match exp {
            None => Some(None),
            Some(ms) => crate::resp_durable::to_instant(ms).map(Some),
        }
    }
    let mut st = new_ephemeral_state();
    let mut strings: RowTable = Table::new();
    for (key, val, exp) in rec.strings {
        if let Some(e) = expiry(exp) {
            strings.insert_with(key, (val, e), |new, _old| new);
        }
    }
    let mut lists: ListTable = Table::new();
    for (key, val, exp) in rec.lists {
        if let Some(e) = expiry(exp) {
            lists.insert_with(key, (val, e), |new, _old| new);
        }
    }
    let mut zsets: ZSetTable = Table::new();
    for (key, val, exp) in rec.zsets {
        if let Some(e) = expiry(exp) {
            zsets.insert_with(key, (val, e), |new, _old| new);
        }
    }
    let mut hashes: HashTable = Table::new();
    for (key, val, exp) in rec.hashes {
        if let Some(e) = expiry(exp) {
            hashes.insert_with(key, (val, e), |new, _old| new);
        }
    }
    st.strings = Arc::new(Mutex::new(strings));
    st.lists = Arc::new(Mutex::new(lists));
    st.zsets = Arc::new(Mutex::new(zsets));
    st.hashes = Arc::new(Mutex::new(hashes));
    st.journal = Some(Arc::new(std::sync::Mutex::new(journal)));
    Ok(st)
}

/// The commands that change a key named at argument 1. Every command in `dispatch` is either here, `DEL`/`FLUSH*`
/// (handled in [`journal_effect`]) or in [`READ_ONLY`]; a test holds the three lists to the match arms, so a new
/// mutating command cannot be added and silently stay RAM-only.
const MUTATES_KEY_1: &[&str] = &[
    "SET",
    "GETDEL",
    "INCR",
    "INCRBY",
    "DECR",
    "DECRBY",
    "EXPIRE",
    "PEXPIRE",
    "RPUSH",
    "LPUSH",
    "LREM",
    "LTRIM",
    "ZADD",
    "ZREM",
    "ZREMRANGEBYSCORE",
    "HSET",
    "HDEL",
    "HINCRBY",
];

/// Commands that change nothing a client can read back.
#[cfg(test)]
const READ_ONLY: &[&str] = &[
    "PING",
    "INFO",
    "CLIENT",
    "SELECT",
    "COMMAND",
    "GET",
    "EXISTS",
    "TYPE",
    "TTL",
    "PTTL",
    "KEYS",
    "LLEN",
    "LRANGE",
    "ZCARD",
    "ZRANGE",
    "ZRANGEBYSCORE",
    "HGET",
    "HGETALL",
    "HLEN",
    "HEXISTS",
    "HKEYS",
];

/// Journal what `key` now is on every face that holds it, or that it is gone.
fn journal_key(
    g: &mut crate::resp_durable::RowJournal,
    key: &str,
    sl: &RowTable,
    ll: &ListTable,
    zl: &ZSetTable,
    hl: &HashTable,
) -> io::Result<()> {
    let ms = |e: &Option<Instant>| e.map(crate::resp_durable::abs_ms);
    let k = key.to_string();
    let mut held = false;
    if let Some((v, e)) = sl.get(&k) {
        held = true;
        g.put(key, v, ms(e))?;
    }
    if let Some((v, e)) = ll.get(&k) {
        held = true;
        g.put_list(key, v, ms(e))?;
    }
    if let Some((v, e)) = zl.get(&k) {
        held = true;
        g.put_zset(key, v, ms(e))?;
    }
    if let Some((v, e)) = hl.get(&k) {
        held = true;
        g.put_hash(key, v, ms(e))?;
    }
    if held {
        Ok(())
    } else {
        g.del(key)
    }
}

/// Journal the effect of a command that succeeded, while the table locks are still held, so the journal's order is
/// the mutation's order. A failure to write turns the reply into an error: an acknowledged write that is not
/// durable is the one thing this must not do.
fn journal_effect(
    state: &RespState,
    cmd: &str,
    args: &[Vec<u8>],
    sl: &RowTable,
    ll: &ListTable,
    zl: &ZSetTable,
    hl: &HashTable,
) -> Option<Reply> {
    let j = state.journal.as_ref()?;
    let key_at = |i: usize| {
        args.get(i)
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(str::to_string)
    };
    let keys: Vec<String> = match cmd {
        c if MUTATES_KEY_1.contains(&c) => key_at(1).into_iter().collect(),
        "DEL" => (1..args.len()).filter_map(key_at).collect(),
        "FLUSHALL" | "FLUSHDB" => {
            let mut g = j.lock().unwrap_or_else(|e| e.into_inner());
            return g
                .flush_all()
                .err()
                .map(|e| Reply::Error(format!("ERR durable write failed: {e}")));
        }
        _ => return None,
    };
    let mut g = j.lock().unwrap_or_else(|e| e.into_inner());
    for key in keys {
        if let Err(e) = journal_key(&mut g, &key, sl, ll, zl, hl) {
            return Some(Reply::Error(format!("ERR durable write failed: {e}")));
        }
    }
    None
}

/// An isolated RAM-ONLY strings table for embedders (e.g. `WalletStore`) that pre-date the full `RespState`
/// and only need the row face. Nothing here is journaled: it is lost on exit (renamed from `new_row_table` so
/// that RAM-only is visible at every call site).
#[must_use]
pub fn new_ephemeral_row_table() -> SharedRow {
    Arc::new(Mutex::new(Table::new()))
}

/// A live (non-expired) read from the string table: `None` if the key is absent OR has passed its
/// expiry — the same "lazy expiry" every real Redis-alike uses (check on access, don't run a
/// background sweep).
fn live_get_str<'a>(table: &'a RowTable, key: &str) -> Option<&'a [u8]> {
    match table.get(&key.to_string()) {
        Some((bytes, Some(exp))) if *exp <= Instant::now() => {
            let _ = bytes; // expired — treated as absent by the caller, which then removes it
            None
        }
        Some((bytes, _)) => Some(bytes.as_slice()),
        None => None,
    }
}

/// One RESP reply value — encoded by [`encode`].
enum Reply {
    Simple(&'static str),
    Error(String),
    Integer(i64),
    Bulk(Option<Vec<u8>>),
    Array(Vec<Reply>),
    NullArray,
}

fn encode(reply: &Reply, out: &mut Vec<u8>) {
    match reply {
        Reply::Simple(s) => {
            out.push(b'+');
            out.extend_from_slice(s.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        Reply::Error(e) => {
            out.push(b'-');
            out.extend_from_slice(e.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        Reply::Integer(n) => {
            out.push(b':');
            out.extend_from_slice(n.to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        Reply::Bulk(None) => out.extend_from_slice(b"$-1\r\n"),
        Reply::Bulk(Some(bytes)) => {
            out.push(b'$');
            out.extend_from_slice(bytes.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
            out.extend_from_slice(bytes);
            out.extend_from_slice(b"\r\n");
        }
        Reply::NullArray => out.extend_from_slice(b"*-1\r\n"),
        Reply::Array(items) => {
            out.push(b'*');
            out.extend_from_slice(items.len().to_string().as_bytes());
            out.extend_from_slice(b"\r\n");
            for item in items {
                encode(item, out);
            }
        }
    }
}

/// Read one RESP multi-bulk command (`*N\r\n$len\r\n<bytes>\r\n...`) — the only request shape a
/// real client library sends (inline commands are a `redis-cli`-only convenience, not needed for
/// `ioredis`/`node-redis` compatibility). Returns `Ok(None)` on a clean EOF at a command boundary.
async fn read_command<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<Option<Vec<Vec<u8>>>> {
    let Some(first) = read_line(stream).await? else {
        return Ok(None);
    };
    if first.first() != Some(&b'*') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected RESP array",
        ));
    }
    let count: usize = std::str::from_utf8(&first[1..])
        .ok()
        .and_then(|s| s.trim_end().parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad array length"))?;
    let mut args = Vec::with_capacity(count);
    for _ in 0..count {
        let Some(header) = read_line(stream).await? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated command",
            ));
        };
        if header.first() != Some(&b'$') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected bulk string",
            ));
        }
        let len: usize = std::str::from_utf8(&header[1..])
            .ok()
            .and_then(|s| s.trim_end().parse().ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad bulk length"))?;
        let mut buf = vec![0u8; len + 2]; // + trailing \r\n
        stream.read_exact(&mut buf).await?;
        buf.truncate(len);
        args.push(buf);
    }
    Ok(Some(args))
}

/// Read one `\r\n`-terminated line, byte by byte (commands are short — a handful of header lines
/// per request — so this isn't a hot-path concern; a `BufReader` would fight `read_exact`'s
/// buffer-consuming reads for the bulk-string bodies above).
async fn read_line<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return if line.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated line",
                ))
            };
        }
        if byte[0] == b'\n' {
            return Ok(Some(line));
        }
        line.push(byte[0]);
    }
}

fn parse_ttl_flag(name: &str, args: &[Vec<u8>], i: usize) -> Option<Duration> {
    let flag = std::str::from_utf8(&args[i]).ok()?.to_ascii_uppercase();
    let value = std::str::from_utf8(args.get(i + 1)?)
        .ok()?
        .parse::<u64>()
        .ok()?;
    match (name, flag.as_str()) {
        (_, "EX") => Some(Duration::from_secs(value)),
        (_, "PX") => Some(Duration::from_millis(value)),
        _ => None,
    }
}

fn key_from(args: &[Vec<u8>], i: usize) -> Option<String> {
    args.get(i)
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(String::from)
}

fn check_type(
    sl: &RowTable,
    ll: &ListTable,
    zl: &ZSetTable,
    hl: &HashTable,
    key: &str,
) -> Option<Reply> {
    let ks = key.to_string();
    let in_str = sl.get(&ks).is_some();
    let in_list = ll.get(&ks).is_some();
    let in_zset = zl.get(&ks).is_some();
    let in_hash = hl.get(&ks).is_some();
    let count = [in_str, in_list, in_zset, in_hash]
        .iter()
        .filter(|&&x| x)
        .count();
    if count > 1 {
        return Some(Reply::Error(
            "ERR key exists with multiple types (corrupt state)".to_string(),
        ));
    }
    None
}

/// Dispatch one already-parsed command against the shared tables, returning its reply.
async fn dispatch(state: &RespState, args: Vec<Vec<u8>>) -> Reply {
    let Some(cmd) = command_name(&args) else {
        return Reply::Error("ERR empty command".into());
    };
    let mut sl = state.strings.lock().await;
    let mut ll = state.lists.lock().await;
    let mut zl = state.zsets.lock().await;
    let mut hl = state.hashes.lock().await;
    if journal_needs_reopen(state) {
        return Reply::Error("ERR durable journal requires reopen".into());
    }
    let reply = dispatch_tables(state, &cmd, &args, &mut sl, &mut ll, &mut zl, &mut hl, true);
    if !matches!(reply, Reply::Error(_)) {
        if let Some(failure) = journal_effect(state, &cmd, &args, &sl, &ll, &zl, &hl) {
            return failure;
        }
    }
    reply
}

fn command_name(args: &[Vec<u8>]) -> Option<String> {
    args.first()
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(str::to_ascii_uppercase)
}

fn journal_needs_reopen(state: &RespState) -> bool {
    state
        .journal
        .as_ref()
        .is_some_and(|j| j.lock().unwrap_or_else(|e| e.into_inner()).is_poisoned())
}

#[allow(clippy::too_many_arguments)]
fn dispatch_tables(
    state: &RespState,
    cmd: &str,
    args: &[Vec<u8>],
    sl: &mut RowTable,
    ll: &mut ListTable,
    zl: &mut ZSetTable,
    hl: &mut HashTable,
    notify: bool,
) -> Reply {
    let check = |key: &str| check_type(sl, ll, zl, hl, key);
    match cmd {
        "PING" => Reply::Simple("PONG"),
        "INFO" => Reply::Bulk(Some(b"# Server\r\nredis_version:6.2.0\r\n".to_vec())),
        "CLIENT" => Reply::Simple("OK"),
        "SELECT" => Reply::Simple("OK"),
        "COMMAND" => Reply::Array(Vec::new()),

        // ── String commands ──────────────────────────────────────────────────────────
        "SET" => {
            let (Some(key), Some(val)) = (key_from(&args, 1), args.get(2)) else {
                return Reply::Error("ERR wrong number of arguments for 'set'".to_string());
            };
            if let Some(err) = check(&key) {
                return err;
            }
            let expiry = (3..args.len())
                .find_map(|i| parse_ttl_flag("SET", &args, i))
                .map(|d| Instant::now() + d);
            // NX / XX conditional set. `SET k v NX EX 30` is the single-round-trip
            // atomic "claim this key if nobody holds it, and expire it" — the
            // primitive behind every lease, dedup key, and single-use token. Without
            // it a caller has to EXISTS-then-SET, which is not atomic and races.
            // Redis semantics: on a failed condition, reply is a nil bulk, not +OK.
            let flag = |name: &str| {
                (3..args.len()).any(|i| {
                    args.get(i)
                        .and_then(|b| std::str::from_utf8(b).ok())
                        .is_some_and(|s| s.eq_ignore_ascii_case(name))
                })
            };
            let exists = live_get_str(&sl, &key).is_some();
            if flag("NX") && exists {
                return Reply::Bulk(None);
            }
            if flag("XX") && !exists {
                return Reply::Bulk(None);
            }
            sl.insert_with(key, (val.clone(), expiry), |new, _old| new);
            Reply::Simple("OK")
        }
        // GETDEL — atomic read-and-remove. The single-use-token primitive: two
        // concurrent readers cannot both observe the value. Doing it as GET
        // followed by DEL is a race with exactly the failure mode the token
        // exists to prevent.
        "GETDEL" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error("ERR wrong number of arguments for 'getdel'".to_string());
            };
            if let Some(err) = check(&key) {
                return err;
            }
            let found = live_get_str(&sl, &key).map(<[u8]>::to_vec);
            sl.remove(&key);
            Reply::Bulk(found)
        }
        "GET" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error("ERR wrong number of arguments for 'get'".to_string());
            };
            match live_get_str(&sl, &key) {
                Some(bytes) => Reply::Bulk(Some(bytes.to_vec())),
                None => {
                    sl.remove(&key);
                    Reply::Bulk(None)
                }
            }
        }
        "INCR" | "INCRBY" | "DECR" | "DECRBY" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error(format!(
                    "ERR wrong number of arguments for '{}'",
                    cmd.to_ascii_lowercase()
                ));
            };
            if let Some(err) = check(&key) {
                return err;
            }
            let delta = if cmd == "INCR" || cmd == "DECR" {
                1i64
            } else {
                args.get(2)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1)
            };
            let delta = if cmd == "DECR" || cmd == "DECRBY" {
                -delta
            } else {
                delta
            };
            let (current, expiry) = match live_get_str(&sl, &key) {
                Some(bytes) => {
                    let n: i64 = std::str::from_utf8(bytes)
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    (n + delta, None)
                }
                None => (delta, None),
            };
            sl.insert_with(
                key,
                (current.to_string().into_bytes(), expiry),
                |new, _old| new,
            );
            Reply::Integer(current)
        }

        // ── Key commands ────────────────────────────────────────────────────────────
        "DEL" => {
            let mut n = 0i64;
            for arg in &args[1..] {
                let Ok(key) = std::str::from_utf8(arg) else {
                    continue;
                };
                if sl.remove(&key.to_string()).is_some()
                    || ll.remove(&key.to_string()).is_some()
                    || zl.remove(&key.to_string()).is_some()
                    || hl.remove(&key.to_string()).is_some()
                {
                    n += 1;
                }
            }
            Reply::Integer(n)
        }
        "EXISTS" => {
            let mut n = 0i64;
            for arg in &args[1..] {
                let Ok(key) = std::str::from_utf8(arg) else {
                    continue;
                };
                let ks = key.to_string();
                if live_get_str(&sl, key).is_some()
                    || ll.get(&ks).is_some()
                    || zl.get(&ks).is_some()
                    || hl.get(&ks).is_some()
                {
                    n += 1;
                }
            }
            Reply::Integer(n)
        }
        "TYPE" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error("ERR wrong number of arguments for 'type'".to_string());
            };
            if live_get_str(&sl, &key).is_some() {
                Reply::Simple("string")
            } else if ll.get(&key).is_some() {
                Reply::Simple("list")
            } else if zl.get(&key).is_some() {
                Reply::Simple("zset")
            } else if hl.get(&key).is_some() {
                Reply::Simple("hash")
            } else {
                Reply::Simple("none")
            }
        }
        "EXPIRE" | "PEXPIRE" => {
            let (Some(key), Some(amount)) = (
                key_from(&args, 1),
                args.get(2)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<u64>().ok()),
            ) else {
                return Reply::Error(format!(
                    "ERR wrong number of arguments for '{}'",
                    cmd.to_ascii_lowercase()
                ));
            };
            let dur = if cmd == "EXPIRE" {
                Duration::from_secs(amount)
            } else {
                Duration::from_millis(amount)
            };
            let expiry = Some(Instant::now() + dur);
            if let Some(v) = sl.get(&key) {
                let bytes = v.0.clone();
                sl.insert_with(key, (bytes, expiry), |new, _old| new);
                Reply::Integer(1)
            } else if let Some(v) = ll.get(&key) {
                let items = v.0.clone();
                ll.insert_with(key, (items, expiry), |new, _old| new);
                Reply::Integer(1)
            } else if let Some(v) = zl.get(&key) {
                let items = v.0.clone();
                zl.insert_with(key, (items, expiry), |new, _old| new);
                Reply::Integer(1)
            } else if let Some(v) = hl.get(&key) {
                let items = v.0.clone();
                hl.insert_with(key, (items, expiry), |new, _old| new);
                Reply::Integer(1)
            } else {
                Reply::Integer(0)
            }
        }
        "TTL" | "PTTL" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error(format!(
                    "ERR wrong number of arguments for '{}'",
                    cmd.to_ascii_lowercase()
                ));
            };
            let now = Instant::now();
            let expiry = if let Some((_, e)) = sl.get(&key) {
                e
            } else if let Some((_, e)) = ll.get(&key) {
                e
            } else if let Some((_, e)) = zl.get(&key) {
                e
            } else if let Some((_, e)) = hl.get(&key) {
                e
            } else {
                return Reply::Integer(-2);
            };
            match expiry {
                None => Reply::Integer(-1),
                Some(exp) => {
                    let remaining = exp.saturating_duration_since(now);
                    Reply::Integer(if cmd == "TTL" {
                        remaining.as_secs() as i64
                    } else {
                        remaining.as_millis() as i64
                    })
                }
            }
        }
        "KEYS" => {
            let pattern = args
                .get(1)
                .and_then(|b| std::str::from_utf8(b).ok())
                .unwrap_or("*");
            let now = Instant::now();
            let not_exp = |exp: &Option<Instant>| exp.map(|e| e > now).unwrap_or(true);
            let mut keys: Vec<String> = Vec::new();
            for (k, v) in sl.iter() {
                if not_exp(&v.1) && (pattern == "*" || k.as_str() == pattern) {
                    keys.push(k.to_string());
                }
            }
            for (k, v) in ll.iter() {
                if not_exp(&v.1) && (pattern == "*" || k.as_str() == pattern) {
                    keys.push(k.to_string());
                }
            }
            for (k, v) in zl.iter() {
                if not_exp(&v.1) && (pattern == "*" || k.as_str() == pattern) {
                    keys.push(k.to_string());
                }
            }
            for (k, v) in hl.iter() {
                if not_exp(&v.1) && (pattern == "*" || k.as_str() == pattern) {
                    keys.push(k.to_string());
                }
            }
            Reply::Array(
                keys.into_iter()
                    .map(|k| Reply::Bulk(Some(k.into_bytes())))
                    .collect(),
            )
        }
        "FLUSHALL" | "FLUSHDB" => {
            *sl = Table::new();
            *ll = Table::new();
            *zl = Table::new();
            *hl = Table::new();
            Reply::Simple("OK")
        }

        // ── List commands ───────────────────────────────────────────────────────────
        "RPUSH" | "LPUSH" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error(format!(
                    "ERR wrong number of arguments for '{}'",
                    cmd.to_ascii_lowercase()
                ));
            };
            if let Some(err) = check(&key) {
                return err;
            }
            let items: Vec<Vec<u8>> = args[2..].to_vec();
            let count = items.len() as i64;
            let (mut existing, expiry) = match ll.get(&key) {
                Some((vals, exp)) => (vals.clone(), *exp),
                None => (Vec::new(), None),
            };
            if cmd == "RPUSH" {
                existing.extend(items);
            } else {
                let mut new = items;
                new.extend(existing);
                existing = new;
            }
            ll.insert_with(key, (existing, expiry), |new, _old| new);
            if notify {
                state.list_notify.notify_waiters();
            }
            Reply::Integer(count)
        }
        "LLEN" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error("ERR wrong number of arguments for 'llen'".to_string());
            };
            match ll.get(&key) {
                Some((items, exp)) if exp.map(|e| e > Instant::now()).unwrap_or(true) => {
                    Reply::Integer(items.len() as i64)
                }
                Some(_) => {
                    ll.remove(&key);
                    Reply::Integer(0)
                }
                None => Reply::Integer(0),
            }
        }
        "LRANGE" => {
            let (Some(key), Some(start), Some(stop)) = (
                key_from(&args, 1),
                args.get(2)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<i64>().ok()),
                args.get(3)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<i64>().ok()),
            ) else {
                return Reply::Error("ERR wrong number of arguments for 'lrange'".to_string());
            };
            let Some((items, exp)) = ll.get(&key) else {
                return Reply::Array(Vec::new());
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                ll.remove(&key);
                return Reply::Array(Vec::new());
            }
            let len = items.len() as i64;
            let s = if start >= 0 { start } else { len + start };
            let e = if stop >= 0 { stop } else { len + stop };
            let s = s.max(0).min(len - 1);
            let e = e.max(0).min(len - 1);
            if s > e {
                return Reply::Array(Vec::new());
            }
            Reply::Array(
                items[s as usize..=e as usize]
                    .iter()
                    .map(|v| Reply::Bulk(Some(v.clone())))
                    .collect(),
            )
        }
        "LREM" => {
            let (Some(key), Some(count), Some(element)) = (
                key_from(&args, 1),
                args.get(2)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<i64>().ok()),
                args.get(3),
            ) else {
                return Reply::Error("ERR wrong number of arguments for 'lrem'".to_string());
            };
            let Some((items, exp)) = ll.get(&key) else {
                return Reply::Integer(0);
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                ll.remove(&key);
                return Reply::Integer(0);
            }
            let exp = *exp;
            let mut items = items.clone();
            // Redis: count > 0 removes that many from the head, count < 0 from the tail, 0 removes every match.
            let limit = if count == 0 { i64::MAX } else { count.abs() };
            let mut removed = 0i64;
            if count >= 0 {
                items.retain(|v| {
                    if removed < limit && v == element {
                        removed += 1;
                        false
                    } else {
                        true
                    }
                });
            } else {
                items.reverse();
                items.retain(|v| {
                    if removed < limit && v == element {
                        removed += 1;
                        false
                    } else {
                        true
                    }
                });
                items.reverse();
            }
            // The shortened list was computed on a copy and never stored, so LREM reported removals it did not make.
            ll.insert_with(key, (items, exp), |new, _old| new);
            Reply::Integer(removed)
        }
        "LTRIM" => {
            let (Some(key), Some(start), Some(stop)) = (
                key_from(&args, 1),
                args.get(2)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<i64>().ok()),
                args.get(3)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<i64>().ok()),
            ) else {
                return Reply::Error("ERR wrong number of arguments for 'ltrim'".to_string());
            };
            let entry = ll.get(&key).cloned();
            let Some((items, exp)) = entry else {
                return Reply::Simple("OK");
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                ll.remove(&key);
                return Reply::Simple("OK");
            }
            let len = items.len() as i64;
            let s = if start >= 0 { start } else { len + start };
            let e = if stop >= 0 { stop } else { len + stop };
            let s = s.max(0).min(len - 1);
            let e = e.max(0).min(len - 1);
            let items = if s <= e {
                items[s as usize..=e as usize].to_vec()
            } else {
                Vec::new()
            };
            ll.insert_with(key, (items, exp), |new, _old| new);
            Reply::Simple("OK")
        }

        // ── Sorted set commands ──────────────────────────────────────────────────────
        "ZADD" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error("ERR wrong number of arguments for 'zadd'".to_string());
            };
            if let Some(err) = check(&key) {
                return err;
            }
            let pair_args = &args[2..];
            if pair_args.len() < 2 || !pair_args.len().is_multiple_of(2) {
                return Reply::Error("ERR wrong number of arguments for 'zadd'".to_string());
            }
            let mut added = 0i64;
            let mut members: Vec<(Vec<u8>, f64)> = match zl.get(&key) {
                Some((m, _exp)) => m.clone(),
                None => Vec::new(),
            };
            let expiry = match zl.get(&key) {
                Some((_, exp)) => *exp,
                None => None,
            };
            for chunk in pair_args.chunks(2) {
                let score: f64 = match std::str::from_utf8(&chunk[0])
                    .ok()
                    .and_then(|s| s.parse().ok())
                {
                    Some(s) => s,
                    None => return Reply::Error("ERR value is not a valid float".to_string()),
                };
                let member = chunk[1].clone();
                let existing = members.iter().position(|(m, _)| m == &member);
                if let Some(idx) = existing {
                    members[idx] = (member, score);
                } else {
                    members.push((member, score));
                    added += 1;
                }
            }
            members.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            zl.insert_with(key, (members, expiry), |new, _old| new);
            Reply::Integer(added)
        }
        "ZREM" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error("ERR wrong number of arguments for 'zrem'".to_string());
            };
            let entry = zl.get(&key).cloned();
            let Some((mut members, exp)) = entry else {
                return Reply::Integer(0);
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                zl.remove(&key);
                return Reply::Integer(0);
            }
            let removed = args[2..]
                .iter()
                .filter(|m| {
                    let idx = members.iter().position(|(mem, _)| mem == *m);
                    if let Some(i) = idx {
                        members.remove(i);
                        true
                    } else {
                        false
                    }
                })
                .count() as i64;
            zl.insert_with(key, (members, exp), |new, _old| new);
            Reply::Integer(removed)
        }
        "ZCARD" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error("ERR wrong number of arguments for 'zcard'".to_string());
            };
            match zl.get(&key) {
                Some((members, exp)) if exp.map(|e| e > Instant::now()).unwrap_or(true) => {
                    Reply::Integer(members.len() as i64)
                }
                Some(_) => {
                    zl.remove(&key);
                    Reply::Integer(0)
                }
                None => Reply::Integer(0),
            }
        }
        "ZRANGE" => {
            let (Some(key), Some(start), Some(stop)) = (
                key_from(&args, 1),
                args.get(2)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<i64>().ok()),
                args.get(3)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<i64>().ok()),
            ) else {
                return Reply::Error("ERR wrong number of arguments for 'zrange'".to_string());
            };
            let with_scores = args
                .get(4)
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(|s| s.eq_ignore_ascii_case("WITHSCORES"))
                .unwrap_or(false);
            let Some((members, exp)) = zl.get(&key) else {
                return Reply::Array(Vec::new());
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                zl.remove(&key);
                return Reply::Array(Vec::new());
            }
            let len = members.len() as i64;
            let s = if start >= 0 { start } else { len + start };
            let e = if stop >= 0 { stop } else { len + stop };
            let s = s.max(0).min(len - 1);
            let e = e.max(0).min(len - 1);
            if s > e {
                return Reply::Array(Vec::new());
            }
            let mut out = Vec::new();
            for (member, score) in &members[s as usize..=e as usize] {
                out.push(Reply::Bulk(Some(member.clone())));
                if with_scores {
                    out.push(Reply::Bulk(Some(score.to_string().into_bytes())));
                }
            }
            Reply::Array(out)
        }
        "ZRANGEBYSCORE" => {
            let (Some(key), Some(min), Some(max)) = (
                key_from(&args, 1),
                args.get(2)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<f64>().ok()),
                args.get(3)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<f64>().ok()),
            ) else {
                return Reply::Error(
                    "ERR wrong number of arguments for 'zrangebyscore'".to_string(),
                );
            };
            let Some((members, exp)) = zl.get(&key) else {
                return Reply::Array(Vec::new());
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                zl.remove(&key);
                return Reply::Array(Vec::new());
            }
            let matched: Vec<Reply> = members
                .iter()
                .filter(|(_, s)| *s >= min && *s <= max)
                .map(|(m, _)| Reply::Bulk(Some(m.clone())))
                .collect();
            Reply::Array(matched)
        }
        "ZREMRANGEBYSCORE" => {
            let (Some(key), Some(min), Some(max)) = (
                key_from(&args, 1),
                args.get(2)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<f64>().ok()),
                args.get(3)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<f64>().ok()),
            ) else {
                return Reply::Error(
                    "ERR wrong number of arguments for 'zremrangebyscore'".to_string(),
                );
            };
            let entry = zl.get(&key).cloned();
            let Some((members, exp)) = entry else {
                return Reply::Integer(0);
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                zl.remove(&key);
                return Reply::Integer(0);
            }
            let before = members.len();
            let members: Vec<(Vec<u8>, f64)> = members
                .iter()
                .filter(|(_, s)| !(*s >= min && *s <= max))
                .cloned()
                .collect();
            let removed = (before - members.len()) as i64;
            zl.insert_with(key, (members, exp), |new, _old| new);
            Reply::Integer(removed)
        }

        // ── Hash commands ────────────────────────────────────────────────────────────
        "HSET" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error("ERR wrong number of arguments for 'hset'".to_string());
            };
            if let Some(err) = check(&key) {
                return err;
            }
            let field_args = &args[2..];
            if field_args.len() < 2 || !field_args.len().is_multiple_of(2) {
                return Reply::Error("ERR wrong number of arguments for 'hset'".to_string());
            }
            let mut added = 0i64;
            let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = match hl.get(&key) {
                Some((p, _exp)) => p.clone(),
                None => Vec::new(),
            };
            let expiry = match hl.get(&key) {
                Some((_, exp)) => *exp,
                None => None,
            };
            for chunk in field_args.chunks(2) {
                let field = chunk[0].clone();
                let value = chunk[1].clone();
                if let Some(idx) = pairs.iter().position(|(f, _)| f == &field) {
                    pairs[idx] = (field, value);
                } else {
                    pairs.push((field, value));
                    added += 1;
                }
            }
            hl.insert_with(key, (pairs, expiry), |new, _old| new);
            Reply::Integer(added)
        }
        "HGET" => {
            let (Some(key), Some(field)) = (key_from(&args, 1), key_from(&args, 2)) else {
                return Reply::Error("ERR wrong number of arguments for 'hget'".to_string());
            };
            let Some((pairs, exp)) = hl.get(&key) else {
                return Reply::Bulk(None);
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                hl.remove(&key);
                return Reply::Bulk(None);
            }
            let field_bytes = field.into_bytes();
            match pairs.iter().find(|(f, _)| f == &field_bytes) {
                Some((_, v)) => Reply::Bulk(Some(v.clone())),
                None => Reply::Bulk(None),
            }
        }
        "HDEL" => {
            let (Some(key), fields) = (key_from(&args, 1), &args[2..]) else {
                return Reply::Error("ERR wrong number of arguments for 'hdel'".to_string());
            };
            let entry = hl.get(&key).cloned();
            let Some((mut pairs, exp)) = entry else {
                return Reply::Integer(0);
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                hl.remove(&key);
                return Reply::Integer(0);
            }
            let before = pairs.len();
            pairs.retain(|(f, _)| !fields.contains(f));
            let removed = (before - pairs.len()) as i64;
            hl.insert_with(key, (pairs, exp), |new, _old| new);
            Reply::Integer(removed)
        }
        "HGETALL" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error("ERR wrong number of arguments for 'hgetall'".to_string());
            };
            let Some((pairs, exp)) = hl.get(&key) else {
                return Reply::Array(Vec::new());
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                hl.remove(&key);
                return Reply::Array(Vec::new());
            }
            let out: Vec<Reply> = pairs
                .iter()
                .flat_map(|(f, v)| vec![Reply::Bulk(Some(f.clone())), Reply::Bulk(Some(v.clone()))])
                .collect();
            Reply::Array(out)
        }
        "HLEN" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error("ERR wrong number of arguments for 'hlen'".to_string());
            };
            match hl.get(&key) {
                Some((pairs, exp)) if exp.map(|e| e > Instant::now()).unwrap_or(true) => {
                    Reply::Integer(pairs.len() as i64)
                }
                Some(_) => {
                    hl.remove(&key);
                    Reply::Integer(0)
                }
                None => Reply::Integer(0),
            }
        }
        "HEXISTS" => {
            let (Some(key), Some(field)) = (key_from(&args, 1), key_from(&args, 2)) else {
                return Reply::Error("ERR wrong number of arguments for 'hexists'".to_string());
            };
            let Some((pairs, exp)) = hl.get(&key) else {
                return Reply::Integer(0);
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                hl.remove(&key);
                return Reply::Integer(0);
            }
            let field_bytes = field.into_bytes();
            Reply::Integer(if pairs.iter().any(|(f, _)| f == &field_bytes) {
                1
            } else {
                0
            })
        }
        "HKEYS" => {
            let Some(key) = key_from(&args, 1) else {
                return Reply::Error("ERR wrong number of arguments for 'hkeys'".to_string());
            };
            let Some((pairs, exp)) = hl.get(&key) else {
                return Reply::Array(Vec::new());
            };
            if exp.map(|e| e <= Instant::now()).unwrap_or(false) {
                hl.remove(&key);
                return Reply::Array(Vec::new());
            }
            Reply::Array(
                pairs
                    .iter()
                    .map(|(f, _)| Reply::Bulk(Some(f.clone())))
                    .collect(),
            )
        }
        "HINCRBY" => {
            let (Some(key), Some(field), Some(delta)) = (
                key_from(&args, 1),
                key_from(&args, 2),
                args.get(3)
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .and_then(|s| s.parse::<i64>().ok()),
            ) else {
                return Reply::Error("ERR wrong number of arguments for 'hincrby'".to_string());
            };
            if let Some(err) = check(&key) {
                return err;
            }
            let field_bytes = field.into_bytes();
            let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = match hl.get(&key) {
                Some((p, _exp)) => p.clone(),
                None => Vec::new(),
            };
            let expiry = match hl.get(&key) {
                Some((_, exp)) => *exp,
                None => None,
            };
            let current = pairs
                .iter()
                .find(|(f, _)| f == &field_bytes)
                .and_then(|(_, v)| std::str::from_utf8(v).ok())
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            let new_val = current + delta;
            let new_bytes = new_val.to_string().into_bytes();
            let existing = pairs.iter().position(|(f, _)| f == &field_bytes);
            if let Some(idx) = existing {
                pairs[idx] = (field_bytes, new_bytes);
            } else {
                pairs.push((field_bytes, new_bytes));
            }
            hl.insert_with(key, (pairs, expiry), |new, _old| new);
            Reply::Integer(new_val)
        }

        _ => Reply::Error(format!("ERR unknown command '{cmd}'")),
    }
}

/// Update the TTL counters — called when we detect expiry.
#[allow(dead_code)] // the maintenance sweep; expiry is enforced on read, this is the batch purge
fn purge_expired(sl: &mut RowTable, ll: &mut ListTable, zl: &mut ZSetTable, hl: &mut HashTable) {
    let now = Instant::now();
    let expired_keys: Vec<String> = sl
        .iter()
        .filter(|(_, (_, exp))| exp.map(|e| e <= now).unwrap_or(false))
        .map(|(k, _)| k.to_string())
        .collect();
    for k in &expired_keys {
        sl.remove(k);
    }
    let expired_keys: Vec<String> = ll
        .iter()
        .filter(|(_, (_, exp))| exp.map(|e| e <= now).unwrap_or(false))
        .map(|(k, _)| k.to_string())
        .collect();
    for k in &expired_keys {
        ll.remove(k);
    }
    let expired_keys: Vec<String> = zl
        .iter()
        .filter(|(_, (_, exp))| exp.map(|e| e <= now).unwrap_or(false))
        .map(|(k, _)| k.to_string())
        .collect();
    for k in &expired_keys {
        zl.remove(k);
    }
    let expired_keys: Vec<String> = hl
        .iter()
        .filter(|(_, (_, exp))| exp.map(|e| e <= now).unwrap_or(false))
        .map(|(k, _)| k.to_string())
        .collect();
    for k in &expired_keys {
        hl.remove(k);
    }
}

/// Checks a secret presented on a wire face (the RESP `AUTH` argument, the Postgres password message).
/// The server implements it over the kleis credential store; this crate stays free of that dependency.
pub trait Authenticator: Send + Sync {
    /// True iff `secret` is a currently valid credential.
    fn accepts(&self, secret: &str) -> bool;
}

/// Who may use a wire face. There is deliberately no `Default`: every caller picks one, and `Open` is
/// spelled out so an unauthenticated listener is never the result of leaving something out.
#[derive(Clone)]
pub enum Access {
    /// Every connection must present a credential the authenticator accepts before any command runs.
    Keyed(Arc<dyn Authenticator>),
    /// No authentication at all. Reached only through the server's explicit `IOTADB_ALLOW_UNAUTHENTICATED`
    /// opt-in, or by tests of a RAM-only state.
    Open,
}

/// The last argument of `AUTH <password>` / `AUTH <user> <password>` (the Redis 6 form); the user is ignored.
fn auth_secret(args: &[Vec<u8>]) -> Option<&str> {
    if !(2..=3).contains(&args.len()) {
        return None;
    }
    args.last().and_then(|b| std::str::from_utf8(b).ok())
}

/// One atomic pop attempt. Read, journal and replace under the existing row-face
/// lock order. No stale read between a claim and its commit, or lock held while
/// awaiting a producer. The journal records the resulting list before it is
/// made visible or returned. Empty lists cease to exist, as on Valkey.
async fn try_pop(state: &RespState, keys: &[String], is_right: bool) -> Option<Reply> {
    let sl = state.strings.lock().await;
    let mut ll = state.lists.lock().await;
    let zl = state.zsets.lock().await;
    let hl = state.hashes.lock().await;
    if journal_needs_reopen(state) {
        return Some(Reply::Error("ERR durable journal requires reopen".into()));
    }
    let now = Instant::now();
    let live = |exp: &Option<Instant>| exp.is_none_or(|e| e > now);
    for key in keys {
        let list = ll.get(key).filter(|(_, e)| live(e));
        let nonlist_count = [
            sl.get(key).is_some_and(|(_, e)| live(e)),
            zl.get(key).is_some_and(|(_, e)| live(e)),
            hl.get(key).is_some_and(|(_, e)| live(e)),
        ]
        .into_iter()
        .filter(|present| *present)
        .count();
        if nonlist_count + usize::from(list.is_some()) > 1 {
            return Some(Reply::Error(
                "ERR key exists with multiple types (corrupt state)".into(),
            ));
        }
        if nonlist_count > 0 {
            return Some(Reply::Error(
                "WRONGTYPE Operation against a key holding the wrong kind of value".into(),
            ));
        }
        let Some((items, exp)) = list else {
            continue;
        };
        if items.is_empty() {
            continue;
        }
        let exp = *exp;
        let mut items = items.clone();
        let val = if is_right {
            items.pop().expect("nonempty")
        } else {
            items.remove(0)
        };
        if let Some(journal) = &state.journal {
            let mut journal = journal.lock().unwrap_or_else(|e| e.into_inner());
            let result = if items.is_empty() {
                journal.del(key)
            } else {
                journal.put_list(key, &items, exp.map(crate::resp_durable::abs_ms))
            };
            if let Err(e) = result {
                return Some(Reply::Error(format!("ERR durable write failed: {e}")));
            }
        }
        if items.is_empty() {
            ll.remove(key);
        } else {
            ll.insert_with(key.clone(), (items, exp), |new, _old| new);
        }
        return Some(Reply::Array(vec![
            Reply::Bulk(Some(key.as_bytes().to_vec())),
            Reply::Bulk(Some(val)),
        ]));
    }
    None
}

async fn blocking_pop(state: &RespState, args: &[Vec<u8>], is_right: bool) -> Reply {
    if args.len() < 3 {
        let cmd = if is_right { "brpop" } else { "blpop" };
        return Reply::Error(format!("ERR wrong number of arguments for '{cmd}' command"));
    }
    let Some(keys): Option<Vec<String>> = args[1..args.len() - 1]
        .iter()
        .map(|b| std::str::from_utf8(b).ok().map(str::to_owned))
        .collect()
    else {
        return Reply::Error("ERR key must be UTF-8".into());
    };
    let Some(seconds) = args
        .last()
        .and_then(|b| std::str::from_utf8(b).ok())
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|s| s.is_finite())
    else {
        return Reply::Error("ERR timeout is not a float or out of range".into());
    };
    if seconds < 0.0 {
        return Reply::Error("ERR timeout is negative".into());
    }
    let deadline = if seconds == 0.0 {
        None
    } else {
        let Some(deadline) = Duration::try_from_secs_f64(seconds)
            .ok()
            .and_then(|d| tokio::time::Instant::now().checked_add(d))
        else {
            return Reply::Error("ERR timeout is out of range".into());
        };
        Some(deadline)
    };
    let mut first = true;
    loop {
        if !first && deadline.is_some_and(|end| tokio::time::Instant::now() >= end) {
            return Reply::NullArray;
        }
        first = false;
        // Register before scanning to close the notify_waiters lost-wakeup
        // window. Unrelated pushes never reset this command's deadline.
        let notified = state.list_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(reply) = try_pop(state, &keys, is_right).await {
            return reply;
        }
        match deadline {
            Some(deadline) => {
                if tokio::time::timeout_at(deadline, notified).await.is_err() {
                    return Reply::NullArray;
                }
            }
            None => notified.await,
        }
    }
}

const MAX_TXN_COMMANDS: usize = 1024;
const MAX_TXN_KEYS: usize = 1024;
const MAX_TXN_BYTES: usize = crate::resp_durable::MAX_ATOMIC_BATCH_BYTES;

#[derive(Default)]
struct Transaction {
    commands: Vec<Vec<Vec<u8>>>,
    bytes: usize,
    dirty: bool,
}

/// Restrict the first atomic EXEC implementation to the existing key-local
/// commands. Commands requiring a global view or blocking/external behavior
/// fail explicitly rather than running early or observing a partial overlay.
fn queue_keys(args: &[Vec<u8>]) -> Result<Vec<String>, Reply> {
    let Some(cmd) = command_name(args) else {
        return Err(Reply::Error("ERR empty command".into()));
    };
    let n = args.len();
    let valid = match cmd.as_str() {
        "PING" => n == 1,
        "GET" | "GETDEL" | "INCR" | "DECR" | "TYPE" | "TTL" | "PTTL" | "LLEN" | "ZCARD"
        | "HGETALL" | "HLEN" | "HKEYS" => n == 2,
        "INCRBY" | "DECRBY" | "EXPIRE" | "PEXPIRE" | "HGET" | "HEXISTS" => n == 3,
        "LRANGE" | "LREM" | "LTRIM" | "ZRANGE" | "ZRANGEBYSCORE" | "ZREMRANGEBYSCORE"
        | "HINCRBY" => n == 4,
        "SET" => n == 3, // options deliberately refused in this first scope
        "HSET" | "ZADD" => n >= 4 && n.is_multiple_of(2),
        "RPUSH" | "LPUSH" | "ZREM" | "HDEL" => n >= 3,
        "DEL" | "EXISTS" => n >= 2,
        _ => {
            return Err(Reply::Error(format!(
                "ERR command '{cmd}' is not supported in MULTI"
            )))
        }
    };
    if !valid {
        return Err(Reply::Error(format!(
            "ERR wrong number of arguments for '{}' command",
            cmd.to_ascii_lowercase()
        )));
    }
    let end = if matches!(cmd.as_str(), "DEL" | "EXISTS") {
        n
    } else {
        n.min(2)
    };
    args[1..end]
        .iter()
        .map(|b| {
            std::str::from_utf8(b)
                .map(str::to_owned)
                .map_err(|_| Reply::Error("ERR key must be UTF-8".into()))
        })
        .collect()
}

impl Transaction {
    fn queue(&mut self, args: Vec<Vec<u8>>) -> Reply {
        if let Err(err) = queue_keys(&args) {
            self.dirty = true;
            return err;
        }
        let bytes = args
            .iter()
            .fold(0_usize, |n, a| n.saturating_add(a.len()).saturating_add(4));
        if self.commands.len() >= MAX_TXN_COMMANDS
            || self.bytes.saturating_add(bytes) > MAX_TXN_BYTES
        {
            self.dirty = true;
            return Reply::Error("ERR transaction queue limit exceeded".into());
        }
        self.bytes += bytes;
        self.commands.push(args);
        Reply::Simple("QUEUED")
    }
}

fn txn_bytes(
    strs: &RowTable,
    lists: &ListTable,
    zsets: &ZSetTable,
    hashes: &HashTable,
    key: &String,
) -> usize {
    let add = |a: usize, b: usize| a.saturating_add(b);
    let str_size = strs.get(key).map_or(0, |(v, _)| v.len());
    let list_size = lists
        .get(key)
        .map_or(0, |(v, _)| v.iter().fold(0, |n, x| add(n, add(4, x.len()))));
    let zset_size = zsets.get(key).map_or(0, |(v, _)| {
        v.iter().fold(0, |n, (x, _)| add(n, add(12, x.len())))
    });
    let hash_size = hashes.get(key).map_or(0, |(v, _)| {
        v.iter()
            .fold(0, |n, (k, x)| add(n, add(8, add(k.len(), x.len()))))
    });
    [key.len(), 64, str_size, list_size, zset_size, hash_size]
        .into_iter()
        .fold(0, add)
}

fn reply_bytes(reply: &Reply) -> usize {
    match reply {
        Reply::Simple(v) => v.len() + 3,
        Reply::Error(v) => v.len().saturating_add(3),
        Reply::Bulk(Some(v)) => v.len().saturating_add(32),
        Reply::Array(items) => items
            .iter()
            .fold(32_usize, |n, r| n.saturating_add(reply_bytes(r))),
        _ => 32,
    }
}

/// Execute against a bounded touched-key overlay, never clone the database.
/// The existing Wirefold Tables remain the authority. All four face guards
/// are held from snapshot through publish, so no other wire command sees a
/// half-transaction. Durable EXEC appends one checksummed resulting-state batch
/// before publishing any key. Disconnect before EXEC drops only the queue.
async fn execute_transaction(state: &RespState, txn: Transaction) -> Reply {
    use crate::resp_durable as wal;
    use std::collections::BTreeSet;
    if txn.dirty {
        return Reply::Error("EXECABORT Transaction discarded because of previous errors.".into());
    }
    let mut keys = BTreeSet::new();
    let mut writes = BTreeSet::new();
    for args in &txn.commands {
        let cmd = command_name(args).expect("validated queue");
        let touched = match queue_keys(args) {
            Ok(keys) => keys,
            Err(err) => return err,
        };
        if MUTATES_KEY_1.contains(&cmd.as_str()) || cmd == "DEL" {
            writes.extend(touched.iter().cloned());
        }
        keys.extend(touched);
    }
    if keys.len() > MAX_TXN_KEYS {
        return Reply::Error("ERR transaction key limit exceeded".into());
    }
    let mut sl = state.strings.lock().await;
    let mut ll = state.lists.lock().await;
    let mut zl = state.zsets.lock().await;
    let mut hl = state.hashes.lock().await;
    if journal_needs_reopen(state) {
        return Reply::Error("ERR durable journal requires reopen".into());
    }
    let mut total = txn.bytes;
    for k in &keys {
        total = total.saturating_add(txn_bytes(&sl, &ll, &zl, &hl, k));
        if total > MAX_TXN_BYTES {
            return Reply::Error("ERR transaction snapshot byte limit exceeded".into());
        }
    }
    let mut ss = RowTable::new();
    let mut ls = ListTable::new();
    let mut zs = ZSetTable::new();
    let mut hs = HashTable::new();
    macro_rules! copy_face {
        ($from:expr, $to:expr, $key:expr) => {
            if let Some(value) = $from.get($key) {
                $to.insert_with($key.clone(), value.clone(), |new, _old| new);
            }
        };
    }
    for k in &keys {
        copy_face!(sl, ss, k);
        copy_face!(ll, ls, k);
        copy_face!(zl, zs, k);
        copy_face!(hl, hs, k);
    }
    let mut replies = Vec::with_capacity(txn.commands.len());
    let mut reply_size = 0_usize;
    for args in &txn.commands {
        let cmd = command_name(args).expect("validated queue");
        let reply = dispatch_tables(state, &cmd, args, &mut ss, &mut ls, &mut zs, &mut hs, false);
        reply_size = reply_size.saturating_add(reply_bytes(&reply));
        if reply_size > MAX_TXN_BYTES {
            return Reply::Error("ERR transaction reply byte limit exceeded".into());
        }
        replies.push(reply);
    }
    if let Some(journal) = &state.journal {
        let ms = |e: &Option<Instant>| e.map(wal::abs_ms);
        let mut records = Vec::new();
        for k in &writes {
            // A key's complete resulting state, including tombstones, inside
            // the same atomic frame. No replay of individual operations.
            records.push(wal::encode_del(k));
            if let Some((v, e)) = ss.get(k) {
                records.push(wal::encode_put(k, v, ms(e)));
            }
            if let Some((v, e)) = ls.get(k) {
                records.push(wal::encode_list(k, v, ms(e)));
            }
            if let Some((v, e)) = zs.get(k) {
                records.push(wal::encode_zset(k, v, ms(e)));
            }
            if let Some((v, e)) = hs.get(k) {
                records.push(wal::encode_hash(k, v, ms(e)));
            }
        }
        if let Err(e) = journal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append_atomic(&records)
        {
            return Reply::Error(format!("ERR durable transaction failed: {e}"));
        }
    }
    macro_rules! publish_face {
        ($stage:expr, $authority:expr, $key:expr) => {
            if let Some(value) = $stage.remove($key) {
                $authority.insert_with($key.clone(), value, |new, _old| new);
            } else {
                $authority.remove($key);
            }
        };
    }
    for k in &writes {
        publish_face!(ss, sl, k);
        publish_face!(ls, ll, k);
        publish_face!(zs, zl, k);
        publish_face!(hs, hl, k);
    }
    if !writes.is_empty() {
        state.list_notify.notify_waiters();
    }
    Reply::Array(replies)
}

async fn handle_connection<S>(mut stream: S, state: Arc<RespState>, access: Access)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut transaction: Option<Transaction> = None;
    let mut authed = matches!(access, Access::Open);
    loop {
        // Peek: check if this is a BRPOP/BLPOP (blocking) command
        // We read one line to check the command, then decide.
        // Actually, we read the full command already inside dispatch.
        // For blocking pops we need the full args, so handle it here.
        match read_command(&mut stream).await {
            Ok(Some(args)) => {
                let cmd_lower = args
                    .first()
                    .and_then(|b| std::str::from_utf8(b).ok())
                    .map(str::to_ascii_uppercase);
                // The gate sits before every command, including the blocking pops handled below (they run
                // outside `dispatch`). Until a connection has authenticated, only AUTH and QUIT are heard;
                // anything else, or a wrong secret, is refused and the connection is closed.
                if !authed {
                    let Access::Keyed(auth) = &access else { return };
                    match cmd_lower.as_deref() {
                        Some("QUIT") => return,
                        Some("AUTH") if auth_secret(&args).is_some_and(|s| auth.accepts(s)) => {
                            authed = true;
                            if stream.write_all(b"+OK\r\n").await.is_err() {
                                return;
                            }
                        }
                        Some("AUTH") => {
                            let _ = stream.write_all(b"-WRONGPASS invalid username-password pair or user is disabled.\r\n").await;
                            return;
                        }
                        _ => {
                            let _ = stream
                                .write_all(b"-NOAUTH Authentication required.\r\n")
                                .await;
                            return;
                        }
                    }
                    continue;
                }
                let control = match cmd_lower.as_deref() {
                    Some("MULTI") if args.len() == 1 => Some(if transaction.is_some() {
                        Reply::Error("ERR MULTI calls can not be nested".into())
                    } else {
                        transaction = Some(Transaction::default());
                        Reply::Simple("OK")
                    }),
                    Some("EXEC") if args.len() == 1 => Some(match transaction.take() {
                        Some(txn) => execute_transaction(&state, txn).await,
                        None => Reply::Error("ERR EXEC without MULTI".into()),
                    }),
                    Some("DISCARD") if args.len() == 1 => Some(if transaction.take().is_some() {
                        Reply::Simple("OK")
                    } else {
                        Reply::Error("ERR DISCARD without MULTI".into())
                    }),
                    _ => None,
                };
                if let Some(reply) = control {
                    let mut buf = Vec::new();
                    encode(&reply, &mut buf);
                    if stream.write_all(&buf).await.is_err() {
                        return;
                    }
                    continue;
                }
                if let Some(txn) = &mut transaction {
                    let reply = txn.queue(args);
                    let mut buf = Vec::new();
                    encode(&reply, &mut buf);
                    if stream.write_all(&buf).await.is_err() {
                        return;
                    }
                    continue;
                }
                match cmd_lower.as_deref() {
                    Some("BRPOP") | Some("BLPOP") => {
                        let reply =
                            blocking_pop(&state, &args, cmd_lower.as_deref() == Some("BRPOP"))
                                .await;
                        let mut buf = Vec::new();
                        encode(&reply, &mut buf);
                        if stream.write_all(&buf).await.is_err() {
                            return;
                        }
                    }
                    _ => {
                        let reply = dispatch(&state, args).await;
                        let mut buf = Vec::new();
                        encode(&reply, &mut buf);
                        if stream.write_all(&buf).await.is_err() {
                            return;
                        }
                    }
                }
            }
            Ok(None) => return,
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod blocking_pop_regression {
    use super::*;
    use tokio::net::TcpStream;

    async fn command(stream: &mut TcpStream, args: &[&str]) -> Vec<u8> {
        let mut req = format!("*{}\r\n", args.len()).into_bytes();
        for arg in args {
            req.extend_from_slice(format!("${}\r\n{}\r\n", arg.len(), arg).as_bytes());
        }
        stream.write_all(&req).await.unwrap();
        let mut reply = vec![0; 4096];
        let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut reply))
            .await
            .expect("reply within deadline")
            .unwrap();
        reply.truncate(n);
        reply
    }

    async fn start(state: Arc<RespState>) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                tokio::spawn(handle_connection(socket, state.clone(), Access::Open));
            }
        });
        (addr, task)
    }

    #[tokio::test]
    async fn reply_type_timeout_wrong_type_and_empty_queue() {
        let (addr, server) = start(Arc::new(new_ephemeral_state())).await;
        let mut c = TcpStream::connect(addr).await.unwrap();
        assert_eq!(
            command(&mut c, &["BLPOP", "missing", "0.02"]).await,
            b"*-1\r\n"
        );
        assert!(command(&mut c, &["BRPOP", "missing", "-1"])
            .await
            .starts_with(b"-ERR"));
        assert!(command(&mut c, &["BRPOP", "missing", "nan"])
            .await
            .starts_with(b"-ERR"));
        assert_eq!(command(&mut c, &["SET", "not_list", "v"]).await, b"+OK\r\n");
        assert!(command(&mut c, &["BLPOP", "not_list", "0.02"])
            .await
            .starts_with(b"-WRONGTYPE"));
        command(&mut c, &["RPUSH", "q", "a"]).await;
        assert_eq!(
            command(&mut c, &["BRPOP", "q", "1"]).await,
            b"*2\r\n$1\r\nq\r\n$1\r\na\r\n"
        );
        assert_eq!(command(&mut c, &["TYPE", "q"]).await, b"+none\r\n");
        assert_eq!(command(&mut c, &["TTL", "q"]).await, b":-2\r\n");
        server.abort();
    }

    #[tokio::test]
    async fn irrelevant_notifications_do_not_extend_timeout() {
        let state = Arc::new(new_ephemeral_state());
        let notify_state = state.clone();
        let noise = tokio::spawn(async move {
            for _ in 0..30 {
                notify_state.list_notify.notify_waiters();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        let args = [b"BLPOP".to_vec(), b"missing".to_vec(), b"0.05".to_vec()];
        let reply = tokio::time::timeout(
            Duration::from_millis(250),
            blocking_pop(&state, &args, false),
        )
        .await
        .expect("unrelated wakeups must not restart timeout");
        assert!(matches!(reply, Reply::NullArray));
        noise.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simultaneous_claims_are_unique_and_journaled() {
        let dir = std::env::temp_dir().join(format!("iota-pop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = Arc::new(open_durable(&dir).unwrap());
        let mut args = vec![b"RPUSH".to_vec(), b"q".to_vec()];
        args.extend((0..64).map(|n| n.to_string().into_bytes()));
        dispatch(&state, args).await;
        let mut tasks = Vec::new();
        for _ in 0..64 {
            let state = state.clone();
            tasks.push(tokio::spawn(async move {
                try_pop(&state, &["q".to_string()], true).await
            }));
        }
        let mut values = Vec::new();
        for task in tasks {
            let Some(Reply::Array(reply)) = task.await.unwrap() else {
                panic!("missing claim")
            };
            let Reply::Bulk(Some(value)) = &reply[1] else {
                panic!("missing value")
            };
            values.push(
                String::from_utf8(value.clone())
                    .unwrap()
                    .parse::<u32>()
                    .unwrap(),
            );
        }
        values.sort_unstable();
        assert_eq!(values, (0..64).collect::<Vec<_>>());
        assert!(state.lists.lock().await.get(&"q".to_string()).is_none());
        drop(state);
        let reopened = open_durable(&dir).unwrap();
        assert!(reopened.lists.lock().await.get(&"q".to_string()).is_none());
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
mod transaction_regressions {
    use super::*;

    fn args(words: &[&str]) -> Vec<Vec<u8>> {
        words.iter().map(|w| w.as_bytes().to_vec()).collect()
    }

    #[tokio::test]
    async fn dirty_queue_does_not_publish_a_prefix() {
        let state = new_ephemeral_state();
        let mut txn = Transaction::default();
        assert!(matches!(
            txn.queue(args(&["SET", "a", "first"])),
            Reply::Simple("QUEUED")
        ));
        assert!(matches!(
            txn.queue(args(&["SET", "malformed"])),
            Reply::Error(_)
        ));
        assert!(matches!(
            execute_transaction(&state, txn).await,
            Reply::Error(_)
        ));
        assert!(matches!(
            dispatch(&state, args(&["GET", "a"])).await,
            Reply::Bulk(None)
        ));
    }

    #[tokio::test]
    async fn runtime_error_keeps_successful_peer_commands_and_multi_face_state() {
        let dir = std::env::temp_dir().join(format!("iota-txn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = open_durable(&dir).unwrap();
        let mut txn = Transaction::default();
        for words in [
            &["SET", "a", "one"][..],
            &["ZADD", "z", "not-a-float", "member"],
            &["HSET", "h", "field", "value"],
            &["RPUSH", "q", "item"],
            &["GET", "a"],
        ] {
            assert!(matches!(txn.queue(args(words)), Reply::Simple("QUEUED")));
        }
        let Reply::Array(items) = execute_transaction(&state, txn).await else {
            panic!("expected EXEC array")
        };
        assert_eq!(items.len(), 5);
        assert!(matches!(&items[1], Reply::Error(_)));
        assert!(matches!(&items[4],Reply::Bulk(Some(v)) if v==b"one"));
        drop(state);
        let reopened = open_durable(&dir).unwrap();
        assert!(
            matches!(dispatch(&reopened,args(&["GET","a"])).await, Reply::Bulk(Some(v)) if v==b"one")
        );
        assert!(
            matches!(dispatch(&reopened,args(&["HGET","h","field"])).await, Reply::Bulk(Some(v)) if v==b"value")
        );
        assert!(matches!(
            dispatch(&reopened, args(&["LLEN", "q"])).await,
            Reply::Integer(1)
        ));
        assert!(matches!(
            dispatch(&reopened, args(&["ZCARD", "z"])).await,
            Reply::Integer(0)
        ));
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn unsupported_global_command_aborts_queue() {
        let state = new_ephemeral_state();
        let mut txn = Transaction::default();
        assert!(matches!(
            txn.queue(args(&["SET", "a", "one"])),
            Reply::Simple("QUEUED")
        ));
        assert!(matches!(txn.queue(args(&["FLUSHALL"])), Reply::Error(_)));
        assert!(matches!(
            execute_transaction(&state, txn).await,
            Reply::Error(_)
        ));
        assert!(matches!(
            dispatch(&state, args(&["GET", "a"])).await,
            Reply::Bulk(None)
        ));
    }
}

/// Bind and serve the row face's RESP2 wire — one accept loop, one spawned task per connection. `access` is
/// required: a keyed face refuses every command until `AUTH` succeeds.
pub async fn serve(
    addr: impl ToSocketAddrs,
    state: Arc<RespState>,
    access: Access,
) -> io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    serve_on(listener, state, access).await;
    Ok(())
}

/// The RESP2 accept loop over an already-bound listener (or any [`Acceptor`] — the seam a test
/// injects accept errors through).
///
/// An accept error (EMFILE, ENFILE, ECONNABORTED) belongs to this listener, not to the process: it
/// is logged through the rate-limited [`AcceptGuard`], the loop backs off, and the listener stays
/// registered so every other face keeps serving. Nothing here returns an error, so a caller can
/// never end the server by way of `accept()`.
pub(crate) async fn serve_on<A: crate::accept::Acceptor>(
    mut listener: A,
    state: Arc<RespState>,
    access: Access,
) {
    let mut guard = crate::accept::AcceptGuard::new("RESP");
    loop {
        let (stream, _) = match crate::accept::Acceptor::accept(&mut listener).await {
            Ok(accepted) => {
                guard.on_success(Instant::now(), &mut crate::accept::stderr_sink());
                accepted
            }
            Err(e) => {
                #[cfg(feature = "mutants")]
                if crate::mutant::active("resp-accept-fatal") {
                    // The mutation control: before the fix an accept error propagated out of
                    // this loop and `main` panicked on it. Reproduce that observable (the
                    // process ends) so the regression row can be shown to fail for the right
                    // reason. Debug `mutants` builds only.
                    eprintln!("iotadb-server: RESP accept failed (mutant resp-accept-fatal): {e}");
                    std::process::exit(101);
                }
                let wait = guard.on_error(Instant::now(), &e, &mut crate::accept::stderr_sink());
                tokio::time::sleep(wait).await;
                continue;
            }
        };
        let state = state.clone();
        tokio::spawn(handle_connection(stream, state, access.clone()));
    }
}

/// Bind and serve the row face's RESP2 wire **over TLS** — the same accept loop and the same
/// per-connection task as [`serve`], with the handshake in front of them.
///
/// The TLS configuration comes from the caller, so the crypto provider behind it is the one the
/// process installed. Enabling the `fips` feature selects an AWS-LC candidate, not proof of a
/// CMVP-matched module; a client that cannot complete the handshake never reaches the command
/// loop.
pub async fn serve_tls(
    addr: impl ToSocketAddrs,
    state: Arc<RespState>,
    access: Access,
    acceptor: tokio_rustls::TlsAcceptor,
) -> io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    serve_tls_on(listener, state, access, acceptor).await;
    Ok(())
}

/// The TLS RESP2 accept loop over an already-bound listener; see [`serve_on`] for the accept-error
/// contract, which is the same here.
pub(crate) async fn serve_tls_on<A: crate::accept::Acceptor>(
    mut listener: A,
    state: Arc<RespState>,
    access: Access,
    acceptor: tokio_rustls::TlsAcceptor,
) {
    let mut guard = crate::accept::AcceptGuard::new("RESP");
    loop {
        let (stream, _) = match crate::accept::Acceptor::accept(&mut listener).await {
            Ok(accepted) => {
                guard.on_success(Instant::now(), &mut crate::accept::stderr_sink());
                accepted
            }
            Err(e) => {
                let wait = guard.on_error(Instant::now(), &e, &mut crate::accept::stderr_sink());
                tokio::time::sleep(wait).await;
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let access = access.clone();
        let state = state.clone();
        let access = access.clone();
        tokio::spawn(async move {
            if let Ok(tls) = acceptor.accept(stream).await {
                handle_connection(tls, state, access).await;
            }
        });
    }
}

// ══════════════════════════════════════════════════════════════════════════════════════════════
// THE PG WIRE — PostgreSQL protocol v3, real bytes, unmodified psql/libpq clients connect. Native
// Rust port of `Sang.lean`'s `Sanguine.Cli.Wire` namespace (`origin/sang-data`,
// `proof/Runtime/Sang.lean`), verified live this session via a real `lake build sang`: `reference-cli db
// pg <port>` genuinely speaks this to a real `psql`. Same file as RESP above on purpose — the
// Lean reference puts both protocols in ONE `Wire` namespace ("one codec, two applicatives"; the
// engine underneath is the SQL face, the wire adds none), and `bedrock::iotadb` follows that
// shape rather than splitting wire protocols across files.
//
// **Scope, matching the Lean reference:** SSLRequest negotiation (decline with 'N', matching
// `pgServe`), StartupMessage (any params, ignored — a real client still completes the handshake),
// AuthenticationOk + ParameterStatus + ReadyForQuery, then a loop reading `Query` ('Q') messages
// and replying RowDescription+DataRow×N+CommandComplete+ReadyForQuery, or Terminate ('X') to
// close. Every other verb (SET/BEGIN/COMMIT/…) gets a no-op CommandComplete, exactly like the
// Lean `.pg` branch's `v => .status v`. **Not yet ported:** prepared statements (Parse/Bind/
// Execute), COPY, and any message past `Q`/`X` — a real client using simple-query mode (what
// `psql` defaults to) is the target, not the full extended-query protocol.

/// Big-endian u16, as a 2-byte array.
fn be16(n: u16) -> [u8; 2] {
    n.to_be_bytes()
}
/// Big-endian i32, as a 4-byte array — `SangNet.enc32`.
fn enc32(n: i32) -> [u8; 4] {
    n.to_be_bytes()
}
/// A null-terminated string — `Sang.lean::strz`.
fn strz(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.push(0);
    v
}
/// A typed PG backend message: type byte ++ int32(len incl. itself) ++ body — `Sang.lean::pmsg`.
fn pmsg(typ: u8, body: &[u8]) -> Vec<u8> {
    let mut m = vec![typ];
    m.extend_from_slice(&enc32(body.len() as i32 + 4));
    m.extend_from_slice(body);
    m
}
fn auth_ok() -> Vec<u8> {
    pmsg(b'R', &enc32(0))
}
fn ready_for_query() -> Vec<u8> {
    pmsg(b'Z', b"I")
}
fn param_status(k: &str, v: &str) -> Vec<u8> {
    let mut body = strz(k);
    body.extend(strz(v));
    pmsg(b'S', &body)
}
fn command_complete(tag: &str) -> Vec<u8> {
    pmsg(b'C', &strz(tag))
}
fn empty_query() -> Vec<u8> {
    pmsg(b'I', &[])
}
/// A FATAL `ErrorResponse` with an explicit SQLSTATE; the server closes the connection after sending it.
fn fatal_response(code: &str, msg: &str) -> Vec<u8> {
    let mut body = vec![b'S'];
    body.extend(strz("FATAL"));
    body.push(b'C');
    body.extend(strz(code));
    body.push(b'M');
    body.extend(strz(msg));
    body.push(0);
    pmsg(b'E', &body)
}
fn error_response(msg: &str) -> Vec<u8> {
    let mut body = vec![b'S'];
    body.extend(strz("ERROR"));
    body.push(b'C');
    body.extend(strz("XX000"));
    body.push(b'M');
    body.extend(strz(msg));
    body.push(0);
    pmsg(b'E', &body)
}
/// One `RowDescription` field per column: name, table oid 0, col attr 0, type oid 25 (`text`),
/// type size -1 (variable), type modifier -1, format code 0 (text) — `Sang.lean::rowDescription`.
fn row_description(cols: &[String]) -> Vec<u8> {
    let mut body = be16(cols.len() as u16).to_vec();
    for c in cols {
        body.extend(strz(c));
        body.extend(enc32(0)); // table oid
        body.extend(be16(0)); // column attr
        body.extend(enc32(25)); // type oid: text
        body.extend(be16(65535)); // type size: variable (-1 as u16 bit pattern)
        body.extend(enc32(-1)); // type modifier
        body.extend(be16(0)); // format: text
    }
    pmsg(b'T', &body)
}
fn data_row(vals: &[String]) -> Vec<u8> {
    let mut body = be16(vals.len() as u16).to_vec();
    for v in vals {
        let b = v.as_bytes();
        body.extend(enc32(b.len() as i32));
        body.extend_from_slice(b);
    }
    pmsg(b'D', &body)
}

/// Run one `Query` message's SQL text against `db`, dressed as PG bytes.
///
/// Every statement goes through [`crate::sqlexec::exec_batch`] — the same executor the SQL
/// face's tests exercise — so CREATE/ALTER/DROP/INSERT/UPDATE/DELETE actually mutate the
/// table store instead of answering a `CommandComplete` tag over nothing. A simple-query
/// batch (`create …; insert …; select …`) is executed statement by statement, each with its
/// own tag, which is what a real client expects from one `Q` message.
async fn pg_reply(db: &crate::SharedSqlDb, sql: &str) -> Vec<u8> {
    if sql.trim().trim_end_matches(';').trim().is_empty() {
        let mut out = empty_query();
        out.extend(ready_for_query());
        return out;
    }

    let mut out = Vec::new();
    let mut tables = db.lock().await;
    for stmt in crate::sqlexec::split_statements(sql) {
        let verb = stmt.split_whitespace().next().unwrap_or("").to_uppercase();
        match crate::sqlexec::exec_batch(&mut tables, &stmt) {
            Ok(outs) => {
                for o in outs {
                    match o {
                        crate::sqlexec::ExecOut::Rows { cols, rows } => {
                            out.extend(row_description(&cols));
                            for r in &rows {
                                out.extend(data_row(r));
                            }
                            out.extend(command_complete(&format!("SELECT {}", rows.len())));
                        }
                        crate::sqlexec::ExecOut::RowCount(n) => {
                            // Postgres tags DML as `INSERT 0 <n>` / `UPDATE <n>` / `DELETE <n>`;
                            // a bare `INSERT <n>` makes libpq fail to parse the completion.
                            let tag = if verb == "INSERT" {
                                format!("INSERT 0 {n}")
                            } else {
                                format!("{verb} {n}")
                            };
                            out.extend(command_complete(&tag));
                        }
                        crate::sqlexec::ExecOut::Ok => out.extend(command_complete(&verb)),
                    }
                }
            }
            Err(e) => {
                out.extend(error_response(&e));
                break;
            }
        }
    }
    out.extend(ready_for_query());
    out
}

/// The PostgreSQL SSLRequest code (`SSLRequest` is length 8, then this int32).
const PG_SSL_REQUEST: i32 = 80877103;
/// The largest startup packet accepted (Postgres itself allows 10000 bytes; the protocol
/// length field is untrusted, so it is bounded before it sizes a buffer).
const PG_MAX_STARTUP: i32 = 10000;

/// The environment variable that makes the PG face require TLS.
pub const PG_REQUIRE_TLS_ENV: &str = "IOTADB_PG_REQUIRE_TLS";

/// The PG wire's transport policy: an optional TLS acceptor and whether plaintext is refused.
///
/// `IOTADB_PG_REQUIRE_TLS=1` turns a plaintext session into a FATAL `28000` instead of a
/// cleartext password prompt. It needs a certificate ([`PgTransport::from_lookup`]); without
/// one the server refuses to start rather than silently keeping the password in the clear.
#[derive(Clone, Default)]
pub struct PgTransport {
    /// TLS to offer when a client sends SSLRequest.
    pub acceptor: Option<tokio_rustls::TlsAcceptor>,
    /// Refuse a session that did not negotiate TLS.
    pub require_tls: bool,
}

impl PgTransport {
    /// Read the policy from `get` (the raw value, if set) and the configured acceptor.
    ///
    /// The opt-in is the exact value `1`: any other non-empty value is an error, never a silent
    /// "off" (`0`, `true`, `yes` do not count).
    ///
    /// # Errors
    /// A message for an unrecognised value, or `require_tls` without an acceptor.
    pub fn from_lookup(
        get: impl Fn(&str) -> Option<String>,
        acceptor: Option<tokio_rustls::TlsAcceptor>,
    ) -> Result<Self, String> {
        let require_tls = match get(PG_REQUIRE_TLS_ENV).filter(|v| !v.is_empty()) {
            None => false,
            Some(v) if v == "1" => true,
            Some(v) => {
                return Err(format!(
                    "{PG_REQUIRE_TLS_ENV} is set to {v:?}; it must be exactly \"1\" (or unset), refusing to start"
                ))
            }
        };
        if require_tls && acceptor.is_none() {
            return Err(format!(
                "{PG_REQUIRE_TLS_ENV}=1 needs IOTADB_TLS_CERT and IOTADB_TLS_KEY: without TLS the Postgres face cannot serve a client that refuses plaintext"
            ));
        }
        Ok(Self {
            acceptor,
            require_tls,
        })
    }
}

/// Read one startup packet's length, then discard its body. `head` carries the first eight
/// bytes when they were already read (the plaintext path); the TLS paths start from nothing.
/// Returns the stream unchanged, or `None` when the peer sent a malformed or truncated packet.
async fn pg_discard_startup<S>(mut stream: S, head: Option<[u8; 8]>) -> Option<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (len, already) = match head {
        Some(h) => (i32::from_be_bytes([h[0], h[1], h[2], h[3]]), 8usize),
        None => {
            let mut b = [0u8; 4];
            if stream.read_exact(&mut b).await.is_err() {
                return None;
            }
            (i32::from_be_bytes(b), 4usize)
        }
    };
    if !(8..=PG_MAX_STARTUP).contains(&len) {
        return None;
    }
    let rest = len as usize - already;
    let mut body = vec![0u8; rest];
    if rest == 0 || stream.read_exact(&mut body).await.is_ok() {
        Some(stream)
    } else {
        None
    }
}

/// The startup handshake + query loop for one PG connection - `Sang.lean::pgServe`/`pgLoop`.
///
/// SSLRequest is answered from the transport policy: `S` and a TLS handshake when a certificate
/// is configured, `N` when not (a real libpq client retries in plaintext after a decline). A
/// client that skips SSLRequest is served over plaintext unless `require_tls` is set, which is
/// the one behaviour change an operator opts into.
async fn pg_connection<S>(
    mut stream: S,
    db: crate::SharedSqlDb,
    access: Access,
    transport: PgTransport,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut head = [0u8; 8];
    if stream.read_exact(&mut head).await.is_err() {
        return;
    }
    let len = i32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let code = i32::from_be_bytes([head[4], head[5], head[6], head[7]]);
    if len == 8 && code == PG_SSL_REQUEST {
        match transport.acceptor.clone() {
            Some(acceptor) => {
                if stream.write_all(b"S").await.is_err() {
                    return;
                }
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let Some(tls) = pg_discard_startup(tls, None).await else {
                    return;
                };
                pg_session(tls, db, access, transport.require_tls, true).await;
            }
            None => {
                if stream.write_all(b"N").await.is_err() {
                    return;
                }
                let Some(stream) = pg_discard_startup(stream, None).await else {
                    return;
                };
                pg_session(stream, db, access, transport.require_tls, false).await;
            }
        }
    } else {
        // A StartupMessage began in `head`; the rest of it is discarded (its params are not
        // honoured to complete a handshake - `Sang.lean::pgServe` reads it and moves on).
        let Some(stream) = pg_discard_startup(stream, Some(head)).await else {
            return;
        };
        pg_session(stream, db, access, transport.require_tls, false).await;
    }
}

/// After the startup packet: require TLS if configured, then the credential prompt and the
/// query loop.
async fn pg_session<S>(
    mut stream: S,
    db: crate::SharedSqlDb,
    access: Access,
    require_tls: bool,
    tls: bool,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if require_tls && !tls {
        let _ = stream
            .write_all(&fatal_response(
                "28000",
                "TLS is required on this server: connect with sslmode=require (or verify-full)",
            ))
            .await;
        return;
    }
    // A keyed face asks for a cleartext password (the credential), and nothing is served until it checks out.
    // Any wrong secret, or any message other than a password message, ends the connection with a FATAL 28P01.
    if let Access::Keyed(auth) = &access {
        if stream.write_all(&pmsg(b'R', &enc32(3))).await.is_err() {
            return;
        }
        let mut head = [0u8; 5];
        let accepted = async {
            stream.read_exact(&mut head).await.ok()?;
            let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]);
            if head[0] != b'p' || !(5..=4100).contains(&len) {
                return None;
            }
            let mut body = vec![0u8; len as usize - 4];
            stream.read_exact(&mut body).await.ok()?;
            let secret = body.split(|&b| b == 0).next().unwrap_or(&body);
            std::str::from_utf8(secret).ok().map(|s| auth.accepts(s))
        }
        .await
        .unwrap_or(false);
        if !accepted {
            let _ = stream
                .write_all(&fatal_response("28P01", "password authentication failed"))
                .await;
            return;
        }
    }
    let mut hello = auth_ok();
    hello.extend(param_status("server_version", "16.0 (iotadb)"));
    hello.extend(param_status("client_encoding", "UTF8"));
    hello.extend(ready_for_query());
    if stream.write_all(&hello).await.is_err() {
        return;
    }
    loop {
        let mut head = [0u8; 5];
        if stream.read_exact(&mut head).await.is_err() {
            return;
        }
        let typ = head[0];
        if typ == b'X' {
            return; // Terminate
        }
        let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]).max(4) as usize - 4;
        let mut body = vec![0u8; len];
        if len > 0 && stream.read_exact(&mut body).await.is_err() {
            return;
        }
        if typ == b'Q' {
            let sql = String::from_utf8_lossy(body.split(|&b| b == 0).next().unwrap_or(&body));
            let reply = pg_reply(&db, &sql).await;
            if stream.write_all(&reply).await.is_err() {
                return;
            }
        } else if stream.write_all(&ready_for_query()).await.is_err() {
            return; // an unhandled message type still gets a ReadyForQuery, never a hang
        }
    }
}

/// Bind and serve the PG wire - one accept loop, one spawned task per connection, the same shape
/// as [`serve`] above. `db` is the named table registry `Query` messages resolve against
/// ([`crate::new_sql_db`]). Plaintext only; [`pg_serve_with`] takes the transport policy.
pub async fn pg_serve(
    addr: impl ToSocketAddrs,
    db: crate::SharedSqlDb,
    access: Access,
) -> io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    pg_serve_on(listener, db, access).await;
    Ok(())
}

/// The PG accept loop over an already-bound listener (or any [`Acceptor`] - the seam a test injects
/// accept errors through). An accept error is this listener's trouble: logged through the
/// rate-limited [`AcceptGuard`], backed off, listener still registered, every other face still
/// serving. It never returns an error.
pub(crate) async fn pg_serve_on<A: crate::accept::Acceptor>(
    listener: A,
    db: crate::SharedSqlDb,
    access: Access,
) {
    pg_serve_with_on(listener, db, access, PgTransport::default()).await
}

/// Bind and serve the PG wire with an explicit transport policy: offer TLS on SSLRequest when an
/// acceptor is configured, and refuse plaintext when `require_tls` is set.
pub async fn pg_serve_with(
    addr: impl ToSocketAddrs,
    db: crate::SharedSqlDb,
    access: Access,
    transport: PgTransport,
) -> io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    pg_serve_with_on(listener, db, access, transport).await;
    Ok(())
}

/// The policy-carrying PG accept loop over an already-bound listener; see [`pg_serve_on`] for the
/// accept-error contract, which is the same here.
pub(crate) async fn pg_serve_with_on<A: crate::accept::Acceptor>(
    mut listener: A,
    db: crate::SharedSqlDb,
    access: Access,
    transport: PgTransport,
) {
    let mut guard = crate::accept::AcceptGuard::new("PG-wire");
    loop {
        let (stream, _) = match crate::accept::Acceptor::accept(&mut listener).await {
            Ok(accepted) => {
                guard.on_success(Instant::now(), &mut crate::accept::stderr_sink());
                accepted
            }
            Err(e) => {
                let wait = guard.on_error(Instant::now(), &e, &mut crate::accept::stderr_sink());
                tokio::time::sleep(wait).await;
                continue;
            }
        };
        let db = db.clone();
        let access = access.clone();
        let transport = transport.clone();
        tokio::spawn(pg_connection(stream, db, access, transport));
    }
}

/// Bind and serve the PG wire with TLS available (the compatibility wrapper; the transport policy
/// with `require_tls` is [`pg_serve_with`]).
pub async fn pg_serve_tls(
    addr: impl ToSocketAddrs,
    db: crate::SharedSqlDb,
    access: Access,
    acceptor: tokio_rustls::TlsAcceptor,
) -> io::Result<()> {
    pg_serve_with(
        addr,
        db,
        access,
        PgTransport {
            acceptor: Some(acceptor),
            require_tls: false,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpStream as ClientStream;

    async fn send(stream: &mut ClientStream, args: &[&str]) -> Vec<u8> {
        let mut req = format!("*{}\r\n", args.len()).into_bytes();
        for a in args {
            req.extend_from_slice(format!("${}\r\n{}\r\n", a.len(), a).as_bytes());
        }
        stream.write_all(&req).await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = stream.read(&mut buf).await.unwrap();
        buf.truncate(n);
        buf
    }

    async fn spawn_server() -> std::net::SocketAddr {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = std::sync::Arc::new(new_ephemeral_state());
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let state = state.clone();
                tokio::spawn(handle_connection(stream, state, Access::Open));
            }
        });
        addr
    }

    /// A server over `state`, as a fresh process would start one.
    async fn spawn_server_over(state: std::sync::Arc<RespState>) -> std::net::SocketAddr {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(handle_connection(stream, state.clone(), Access::Open));
            }
        });
        addr
    }

    fn data_dir(tag: &str) -> std::path::PathBuf {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("resp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    /// The writes every restart test makes, then "the process ends": the state and its server are dropped. The
    /// journal is fsynced per write, so dropping is what a kill -9 leaves on disk.
    async fn write_then_crash(state: RespState) {
        let addr = spawn_server_over(std::sync::Arc::new(state)).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(send(&mut c, &["SET", "plain", "no-ttl"]).await, b"+OK\r\n");
        assert_eq!(
            send(&mut c, &["SET", "leased", "ttl", "EX", "600"]).await,
            b"+OK\r\n"
        );
        assert_eq!(send(&mut c, &["SET", "deleted", "x"]).await, b"+OK\r\n");
        assert_eq!(send(&mut c, &["DEL", "deleted"]).await, b":1\r\n");
        assert_eq!(
            send(&mut c, &["SET", "overwritten", "first"]).await,
            b"+OK\r\n"
        );
        assert_eq!(
            send(&mut c, &["SET", "overwritten", "second"]).await,
            b"+OK\r\n"
        );
        assert_eq!(send(&mut c, &["INCR", "counter"]).await, b":1\r\n");
        assert_eq!(send(&mut c, &["INCRBY", "counter", "41"]).await, b":42\r\n");
        assert_eq!(send(&mut c, &["SET", "burn", "once"]).await, b"+OK\r\n");
        assert_eq!(send(&mut c, &["GETDEL", "burn"]).await, b"$4\r\nonce\r\n");
    }

    async fn read_back(state: RespState) -> Vec<(&'static str, Vec<u8>)> {
        let addr = spawn_server_over(std::sync::Arc::new(state)).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        let mut out = Vec::new();
        for k in [
            "plain",
            "leased",
            "deleted",
            "overwritten",
            "counter",
            "burn",
        ] {
            out.push((k, send(&mut c, &["GET", k]).await));
        }
        out
    }

    #[tokio::test]
    async fn restart_survives_every_string_write() {
        let dir = data_dir("survives");
        write_then_crash(open_durable(&dir).unwrap()).await;
        let got = read_back(open_durable(&dir).unwrap()).await;
        let by = |k: &str| got.iter().find(|(n, _)| *n == k).unwrap().1.clone();
        assert_eq!(by("plain"), b"$6\r\nno-ttl\r\n");
        assert_eq!(by("leased"), b"$3\r\nttl\r\n");
        assert_eq!(by("deleted"), b"$-1\r\n", "a deleted key stays deleted");
        assert_eq!(
            by("overwritten"),
            b"$6\r\nsecond\r\n",
            "the last write wins"
        );
        assert_eq!(by("counter"), b"$2\r\n42\r\n");
        assert_eq!(
            by("burn"),
            b"$-1\r\n",
            "a consumed single-use token is not resurrected"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The control: the same writes against the RAM-only state lose everything. If this ever passes the
    /// "restart survives" test above is not testing durability.
    #[tokio::test]
    async fn control_the_ram_only_state_loses_every_write_on_restart() {
        write_then_crash(new_ephemeral_state()).await;
        let got = read_back(new_ephemeral_state()).await;
        assert!(got.iter().all(|(_, v)| v == b"$-1\r\n"), "{got:?}");
    }

    #[tokio::test]
    async fn a_ttl_survives_as_a_deadline_and_a_key_that_expired_while_down_stays_gone() {
        let dir = data_dir("ttl");
        {
            let addr = spawn_server_over(std::sync::Arc::new(open_durable(&dir).unwrap())).await;
            let mut c = ClientStream::connect(addr).await.unwrap();
            send(&mut c, &["SET", "short", "v", "PX", "200"]).await;
            send(&mut c, &["SET", "long", "v", "EX", "600"]).await;
            send(&mut c, &["SET", "touched", "v"]).await;
            assert_eq!(send(&mut c, &["EXPIRE", "touched", "600"]).await, b":1\r\n");
        }
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        let addr = spawn_server_over(std::sync::Arc::new(open_durable(&dir).unwrap())).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(
            send(&mut c, &["GET", "short"]).await,
            b"$-1\r\n",
            "expired while the server was down"
        );
        assert_eq!(send(&mut c, &["GET", "long"]).await, b"$1\r\nv\r\n");
        let ttl = String::from_utf8(send(&mut c, &["TTL", "long"]).await).unwrap();
        let secs: i64 = ttl.trim_start_matches(':').trim().parse().unwrap();
        assert!(
            (590..=600).contains(&secs),
            "the remaining life carried over: {ttl}"
        );
        let ttl = String::from_utf8(send(&mut c, &["TTL", "touched"]).await).unwrap();
        let secs: i64 = ttl.trim_start_matches(':').trim().parse().unwrap();
        assert!(
            (590..=600).contains(&secs),
            "EXPIRE on an existing key is journaled too: {ttl}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// LREM used to compute the shortened list on a copy and never store it, and treated count 0 as "remove none".
    #[tokio::test]
    async fn lrem_removes_for_real_by_the_redis_count_rules() {
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        send(&mut c, &["RPUSH", "l", "x", "a", "x", "b", "x"]).await;
        assert_eq!(
            send(&mut c, &["LREM", "l", "1", "x"]).await,
            b":1\r\n",
            "from the head"
        );
        assert_eq!(
            send(&mut c, &["LRANGE", "l", "0", "-1"]).await,
            b"*4\r\n$1\r\na\r\n$1\r\nx\r\n$1\r\nb\r\n$1\r\nx\r\n"
        );
        assert_eq!(
            send(&mut c, &["LREM", "l", "-1", "x"]).await,
            b":1\r\n",
            "from the tail"
        );
        assert_eq!(
            send(&mut c, &["LRANGE", "l", "0", "-1"]).await,
            b"*3\r\n$1\r\na\r\n$1\r\nx\r\n$1\r\nb\r\n"
        );
        assert_eq!(
            send(&mut c, &["LREM", "l", "0", "x"]).await,
            b":1\r\n",
            "0 removes every match"
        );
        assert_eq!(
            send(&mut c, &["LRANGE", "l", "0", "-1"]).await,
            b"*2\r\n$1\r\na\r\n$1\r\nb\r\n"
        );
    }

    /// Writes on every face, ending with a blocking pop (which mutates outside `dispatch`).
    async fn write_all_faces_then_crash(state: RespState) {
        let addr = spawn_server_over(std::sync::Arc::new(state)).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(
            send(&mut c, &["RPUSH", "q", "a", "b", "c"]).await,
            b":3\r\n"
        );
        assert_eq!(send(&mut c, &["LPUSH", "q", "z"]).await, b":1\r\n");
        assert_eq!(send(&mut c, &["LREM", "q", "0", "b"]).await, b":1\r\n");
        assert_eq!(
            send(&mut c, &["BLPOP", "q", "1"]).await,
            b"*2\r\n$1\r\nq\r\n$1\r\nz\r\n"
        );
        assert_eq!(
            send(&mut c, &["RPUSH", "t", "1", "2", "3", "4"]).await,
            b":4\r\n"
        );
        send(&mut c, &["LTRIM", "t", "1", "2"]).await;
        assert_eq!(
            send(&mut c, &["ZADD", "z", "1", "a", "2", "b", "3", "c"]).await,
            b":3\r\n"
        );
        assert_eq!(send(&mut c, &["ZREM", "z", "a"]).await, b":1\r\n");
        assert_eq!(
            send(&mut c, &["ZREMRANGEBYSCORE", "z", "3", "3"]).await,
            b":1\r\n"
        );
        assert_eq!(send(&mut c, &["HSET", "h", "f1", "v1"]).await, b":1\r\n");
        assert_eq!(send(&mut c, &["HSET", "h", "f2", "v2"]).await, b":1\r\n");
        assert_eq!(send(&mut c, &["HDEL", "h", "f2"]).await, b":1\r\n");
        assert_eq!(send(&mut c, &["HINCRBY", "h", "n", "5"]).await, b":5\r\n");
        assert_eq!(send(&mut c, &["RPUSH", "gone", "x"]).await, b":1\r\n");
        assert_eq!(send(&mut c, &["DEL", "gone"]).await, b":1\r\n");
        assert_eq!(send(&mut c, &["RPUSH", "leased", "x"]).await, b":1\r\n");
        assert_eq!(send(&mut c, &["EXPIRE", "leased", "600"]).await, b":1\r\n");
    }

    async fn read_all_faces(state: RespState) -> Vec<Vec<u8>> {
        let addr = spawn_server_over(std::sync::Arc::new(state)).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        let mut out = Vec::new();
        for cmd in [
            &["LRANGE", "q", "0", "-1"][..],
            &["LRANGE", "t", "0", "-1"],
            &["ZRANGE", "z", "0", "-1"],
            &["ZCARD", "z"],
            &["HGET", "h", "f1"],
            &["HGET", "h", "f2"],
            &["HGET", "h", "n"],
            &["LLEN", "gone"],
        ] {
            out.push(send(&mut c, cmd).await);
        }
        out
    }

    #[tokio::test]
    async fn restart_survives_lists_sorted_sets_and_hashes() {
        let dir = data_dir("faces");
        write_all_faces_then_crash(open_durable(&dir).unwrap()).await;
        let got = read_all_faces(open_durable(&dir).unwrap()).await;
        assert_eq!(
            got[0], b"*2\r\n$1\r\na\r\n$1\r\nc\r\n",
            "push, remove and the blocking pop all applied"
        );
        assert_eq!(got[1], b"*2\r\n$1\r\n2\r\n$1\r\n3\r\n", "LTRIM applied");
        assert_eq!(
            got[2], b"*1\r\n$1\r\nb\r\n",
            "ZREM and ZREMRANGEBYSCORE applied"
        );
        assert_eq!(got[3], b":1\r\n");
        assert_eq!(got[4], b"$2\r\nv1\r\n");
        assert_eq!(got[5], b"$-1\r\n", "a deleted hash field stays deleted");
        assert_eq!(got[6], b"$1\r\n5\r\n");
        assert_eq!(got[7], b":0\r\n", "DEL removes a list key too");
        // The expiry set on a list is a deadline that carried over.
        let addr = spawn_server_over(std::sync::Arc::new(open_durable(&dir).unwrap())).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        let ttl = String::from_utf8(send(&mut c, &["TTL", "leased"]).await).unwrap();
        let secs: i64 = ttl.trim_start_matches(':').trim().parse().unwrap();
        assert!((590..=600).contains(&secs), "{ttl}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The control for the test above: the same writes against the RAM-only state leave nothing.
    #[tokio::test]
    async fn control_lists_sorted_sets_and_hashes_are_gone_from_a_ram_only_state() {
        write_all_faces_then_crash(new_ephemeral_state()).await;
        let got = read_all_faces(new_ephemeral_state()).await;
        assert_eq!(got[0], b"*0\r\n");
        assert_eq!(got[3], b":0\r\n");
        assert_eq!(got[4], b"$-1\r\n");
    }

    /// Every command `dispatch` handles is classified: journaled, handled by name in `journal_effect`, or
    /// read-only. A command added to the match without being placed fails here, instead of being silently RAM-only.
    #[test]
    fn every_dispatched_command_is_journaled_or_declared_read_only() {
        let src = include_str!("resp.rs");
        let start = src.find("fn dispatch_tables(").expect("dispatch function");
        let from = start + src[start..].find("match cmd {").expect("dispatch match");
        let to = src[from..]
            .find("_ => Reply::Error(format!(\"ERR unknown command")
            .expect("dispatch end")
            + from;
        let mut arms = Vec::new();
        for line in src[from..to].lines() {
            let Some(head) = line.strip_prefix("        \"") else {
                continue;
            };
            let Some((names, _)) = head.split_once(" =>") else {
                continue;
            };
            for n in names.split(" | ") {
                arms.push(n.trim_matches('"').to_string());
            }
        }
        assert!(arms.len() > 40, "the scan found too few commands: {arms:?}");
        for a in &arms {
            let known = MUTATES_KEY_1.contains(&a.as_str())
                || ["DEL", "FLUSHALL", "FLUSHDB"].contains(&a.as_str())
                || READ_ONLY.contains(&a.as_str());
            assert!(
                known,
                "{a} is dispatched but is neither journaled nor declared read-only"
            );
        }
        for m in MUTATES_KEY_1.iter().chain(READ_ONLY) {
            assert!(
                arms.iter().any(|a| a == m),
                "{m} is listed but dispatch has no such command"
            );
        }
    }

    #[tokio::test]
    async fn flushall_survives_and_writes_after_it_survive_too() {
        let dir = data_dir("flush");
        {
            let addr = spawn_server_over(std::sync::Arc::new(open_durable(&dir).unwrap())).await;
            let mut c = ClientStream::connect(addr).await.unwrap();
            send(&mut c, &["SET", "a", "1"]).await;
            assert_eq!(send(&mut c, &["FLUSHALL"]).await, b"+OK\r\n");
            send(&mut c, &["SET", "b", "2"]).await;
        }
        let addr = spawn_server_over(std::sync::Arc::new(open_durable(&dir).unwrap())).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(send(&mut c, &["GET", "a"]).await, b"$-1\r\n");
        assert_eq!(send(&mut c, &["GET", "b"]).await, b"$1\r\n2\r\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_refused_command_and_a_failed_conditional_write_leave_nothing_in_the_journal() {
        let dir = data_dir("noop");
        {
            let addr = spawn_server_over(std::sync::Arc::new(open_durable(&dir).unwrap())).await;
            let mut c = ClientStream::connect(addr).await.unwrap();
            send(&mut c, &["SET", "lease", "first", "NX"]).await;
            assert_eq!(
                send(&mut c, &["SET", "lease", "second", "NX"]).await,
                b"$-1\r\n"
            );
            send(&mut c, &["SET", "absent", "v", "XX"]).await;
            send(&mut c, &["SET"]).await;
        }
        let addr = spawn_server_over(std::sync::Arc::new(open_durable(&dir).unwrap())).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(
            send(&mut c, &["GET", "lease"]).await,
            b"$5\r\nfirst\r\n",
            "the refused NX write did not overwrite"
        );
        assert_eq!(send(&mut c, &["GET", "absent"]).await, b"$-1\r\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn ping_pong_over_a_real_socket() {
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(send(&mut c, &["PING"]).await, b"+PONG\r\n");
    }

    /// 239: an accept error on one listener must not end the server.
    ///
    /// The RESP face runs over a [`crate::accept::FaultyAcceptor`] whose budget makes the next five
    /// `accept()` calls fail with an injected EMFILE. The loop must survive them (the task is still
    /// running), the PG face must keep answering while they happen, and the RESP listener must still
    /// be registered — once the failures stop it accepts and answers on the same socket.
    #[tokio::test]
    async fn an_accept_error_does_not_end_the_listener() {
        use crate::accept::FaultyAcceptor;
        use std::sync::atomic::Ordering;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let resp_addr = listener.local_addr().unwrap();
        let faulty = FaultyAcceptor::new(listener);
        let budget = faulty.budget_handle();
        budget.store(5, Ordering::SeqCst);
        let resp = tokio::spawn(serve_on(
            faulty,
            std::sync::Arc::new(new_ephemeral_state()),
            Access::Open,
        ));

        // Another face, on its own real listener, serving throughout.
        let other = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let pg_addr = other.local_addr().unwrap();
        let pg = tokio::spawn(pg_serve_on(other, crate::new_sql_db(), Access::Open));

        // Long enough for the five injected failures (100 + 200 + 400 + 800 ms of back-off) to be seen.
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(
            !resp.is_finished(),
            "the RESP accept loop ended on an accept error"
        );
        assert!(!pg.is_finished(), "the PG accept loop ended");

        let mut other_client = ClientStream::connect(pg_addr).await.unwrap();
        handshake(&mut other_client).await;

        // The listener was never re-bound: with the failures spent, it accepts on the same address.
        budget.store(0, Ordering::SeqCst);
        let answered = tokio::time::timeout(Duration::from_secs(10), async {
            let mut c = ClientStream::connect(resp_addr).await.unwrap();
            send(&mut c, &["PING"]).await
        })
        .await
        .expect("the RESP listener stopped accepting");
        assert_eq!(
            answered, b"+PONG\r\n",
            "the RESP listener is still registered"
        );
        assert!(
            !resp.is_finished(),
            "the RESP accept loop ended after recovering"
        );
        resp.abort();
        pg.abort();
    }

    #[tokio::test]
    async fn set_then_get_round_trips_the_real_value() {
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(send(&mut c, &["SET", "foo", "bar"]).await, b"+OK\r\n");
        assert_eq!(send(&mut c, &["GET", "foo"]).await, b"$3\r\nbar\r\n");
    }

    #[tokio::test]
    async fn set_nx_claims_an_absent_key_and_refuses_a_held_one() {
        // The lease primitive: first claimant wins, second is refused with a nil
        // (NOT +OK), and the original value is untouched.
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(
            send(&mut c, &["SET", "lease", "first", "NX"]).await,
            b"+OK\r\n"
        );
        assert_eq!(
            send(&mut c, &["SET", "lease", "second", "NX"]).await,
            b"$-1\r\n"
        );
        assert_eq!(send(&mut c, &["GET", "lease"]).await, b"$5\r\nfirst\r\n");
    }

    #[tokio::test]
    async fn set_nx_composes_with_a_ttl() {
        // `SET k v NX EX 30` in one round trip — claim-and-expire, the shape a
        // dedup key or single-use token actually needs.
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(
            send(&mut c, &["SET", "dedup", "v", "NX", "EX", "30"]).await,
            b"+OK\r\n"
        );
        assert_eq!(
            send(&mut c, &["SET", "dedup", "v2", "NX", "EX", "30"]).await,
            b"$-1\r\n"
        );
        let ttl = send(&mut c, &["TTL", "dedup"]).await;
        assert!(
            ttl.starts_with(b":"),
            "a TTL must have been applied alongside NX, got {ttl:?}"
        );
    }

    #[tokio::test]
    async fn set_xx_only_overwrites_an_existing_key() {
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(
            send(&mut c, &["SET", "absent", "v", "XX"]).await,
            b"$-1\r\n"
        );
        assert_eq!(send(&mut c, &["GET", "absent"]).await, b"$-1\r\n");
        send(&mut c, &["SET", "present", "old"]).await;
        assert_eq!(
            send(&mut c, &["SET", "present", "new", "XX"]).await,
            b"+OK\r\n"
        );
        assert_eq!(send(&mut c, &["GET", "present"]).await, b"$3\r\nnew\r\n");
    }

    #[tokio::test]
    async fn getdel_returns_the_value_once_then_nil() {
        // Single-use token semantics: the second reader must not see it.
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        send(&mut c, &["SET", "token", "abc"]).await;
        assert_eq!(send(&mut c, &["GETDEL", "token"]).await, b"$3\r\nabc\r\n");
        assert_eq!(send(&mut c, &["GETDEL", "token"]).await, b"$-1\r\n");
        assert_eq!(send(&mut c, &["GET", "token"]).await, b"$-1\r\n");
    }

    #[tokio::test]
    async fn get_on_missing_key_is_a_real_nil() {
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(send(&mut c, &["GET", "nope"]).await, b"$-1\r\n");
    }

    #[tokio::test]
    async fn del_removes_and_reports_count() {
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        send(&mut c, &["SET", "a", "1"]).await;
        send(&mut c, &["SET", "b", "2"]).await;
        assert_eq!(send(&mut c, &["DEL", "a", "b", "c"]).await, b":2\r\n");
        assert_eq!(send(&mut c, &["GET", "a"]).await, b"$-1\r\n");
    }

    #[tokio::test]
    async fn exists_counts_only_live_keys() {
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        send(&mut c, &["SET", "a", "1"]).await;
        assert_eq!(send(&mut c, &["EXISTS", "a", "missing"]).await, b":1\r\n");
    }

    #[tokio::test]
    async fn set_with_px_expires_the_key_for_real() {
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        send(&mut c, &["SET", "temp", "v", "PX", "20"]).await;
        assert_eq!(send(&mut c, &["GET", "temp"]).await, b"$1\r\nv\r\n");
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(send(&mut c, &["GET", "temp"]).await, b"$-1\r\n");
    }

    #[tokio::test]
    async fn expire_sets_a_ttl_that_ttl_command_reports() {
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        send(&mut c, &["SET", "k", "v"]).await;
        assert_eq!(send(&mut c, &["TTL", "k"]).await, b":-1\r\n");
        send(&mut c, &["EXPIRE", "k", "100"]).await;
        let reply = send(&mut c, &["TTL", "k"]).await;
        let reply = std::str::from_utf8(&reply).unwrap();
        assert!(
            reply.starts_with(":9") || reply.starts_with(":10"),
            "reply: {reply}"
        );
    }

    #[tokio::test]
    async fn keys_star_lists_all_live_keys() {
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        send(&mut c, &["SET", "x", "1"]).await;
        send(&mut c, &["SET", "y", "2"]).await;
        let reply = send(&mut c, &["KEYS", "*"]).await;
        let reply = std::str::from_utf8(&reply).unwrap();
        assert!(reply.starts_with("*2\r\n"), "reply: {reply}");
        assert!(reply.contains("x") && reply.contains("y"));
    }

    #[tokio::test]
    async fn flushall_clears_everything() {
        let addr = spawn_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        send(&mut c, &["SET", "a", "1"]).await;
        assert_eq!(send(&mut c, &["FLUSHALL"]).await, b"+OK\r\n");
        assert_eq!(send(&mut c, &["GET", "a"]).await, b"$-1\r\n");
    }

    #[tokio::test]
    async fn concurrent_clients_share_the_same_table() {
        let addr = spawn_server().await;
        let mut writer = ClientStream::connect(addr).await.unwrap();
        let mut reader = ClientStream::connect(addr).await.unwrap();
        send(&mut writer, &["SET", "shared", "val"]).await;
        assert_eq!(
            send(&mut reader, &["GET", "shared"]).await,
            b"$3\r\nval\r\n"
        );
    }

    // ── PG wire — real socket, real Postgres v3 bytes, no libpq/psql dependency in the test ──────

    async fn spawn_pg_server() -> std::net::SocketAddr {
        spawn_pg_server_with(Access::Open).await
    }

    async fn spawn_pg_server_with(access: Access) -> std::net::SocketAddr {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let db = seeded_sql_db().await;
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let db = db.clone();
                tokio::spawn(pg_connection(
                    stream,
                    db,
                    access.clone(),
                    PgTransport::default(),
                ));
            }
        });
        addr
    }

    /// The `orders` table the query tests read, in a fresh SQL database.
    async fn seeded_sql_db() -> crate::SharedSqlDb {
        let db = crate::new_sql_db();
        {
            let mut t = crate::SqlTable::new(vec!["city".into(), "amount".into()]);
            t.insert(vec![
                crate::SqlValue::Str("London".into()),
                crate::SqlValue::Num(10),
            ]);
            t.insert(vec![
                crate::SqlValue::Str("Paris".into()),
                crate::SqlValue::Num(7),
            ]);
            db.lock()
                .await
                .insert_with("orders".to_string(), t, |_old, new| new);
        }
        db
    }

    /// A minimal real StartupMessage: protocol version 3.0, `user`/`database`, then the
    /// zero-terminator — the same shape `psql`/`libpq` actually send.
    fn startup_message() -> Vec<u8> {
        let mut body = enc32(196608).to_vec(); // 3.0 << 16
        body.extend(strz("user"));
        body.extend(strz("iotadb"));
        body.extend(strz("database"));
        body.extend(strz("iotadb"));
        body.push(0);
        let mut msg = enc32(body.len() as i32 + 4).to_vec();
        msg.extend(body);
        msg
    }

    async fn handshake(c: &mut ClientStream) {
        c.write_all(&startup_message()).await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = c.read(&mut buf).await.unwrap();
        buf.truncate(n);
        // AuthenticationOk ('R') is the first byte of the first message in the reply.
        assert_eq!(
            buf[0], b'R',
            "expected AuthenticationOk first, got {:?}",
            buf[0] as char
        );
        // ...and ReadyForQuery ('Z') is the last message — the handshake really completed.
        assert_eq!(
            *buf.last().unwrap(),
            b'I',
            "ReadyForQuery's own status byte should be 'I'"
        );
    }

    async fn query(c: &mut ClientStream, sql: &str) -> Vec<u8> {
        let mut msg = vec![b'Q'];
        let body = strz(sql);
        msg.extend(enc32(body.len() as i32 + 4));
        msg.extend(body);
        c.write_all(&msg).await.unwrap();
        let mut buf = vec![0u8; 8192];
        let n = c.read(&mut buf).await.unwrap();
        buf.truncate(n);
        buf
    }

    #[tokio::test]
    async fn real_psql_style_startup_completes_with_auth_ok_and_ready_for_query() {
        let addr = spawn_pg_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        handshake(&mut c).await;
    }

    #[tokio::test]
    async fn sslrequest_is_declined_then_the_real_startup_still_completes() {
        let addr = spawn_pg_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        // SSLRequest: length 8, code 80877103, matching a real libpq client's first probe.
        let mut ssl_req = enc32(8).to_vec();
        ssl_req.extend(enc32(80877103));
        c.write_all(&ssl_req).await.unwrap();
        let mut decline = [0u8; 1];
        c.read_exact(&mut decline).await.unwrap();
        assert_eq!(
            decline[0], b'N',
            "must decline SSL with 'N', not silently upgrade"
        );
        handshake(&mut c).await;
    }

    #[tokio::test]
    async fn select_count_star_returns_a_real_row_description_and_data_row() {
        let addr = spawn_pg_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        handshake(&mut c).await;
        let reply = query(&mut c, "SELECT COUNT(*) FROM orders").await;
        assert_eq!(reply[0], b'T', "expected RowDescription first");
        assert!(
            reply.windows(4).any(|w| w == b"coun"),
            "the column name 'count' should be readable in the RowDescription bytes"
        );
        assert!(
            reply.windows(1).any(|w| w == b"2"),
            "COUNT(*) over 2 seeded rows should read 2"
        );
        assert_eq!(*reply.last().unwrap(), b'I', "must end on ReadyForQuery");
    }

    #[tokio::test]
    async fn select_from_an_unknown_table_returns_a_real_error_response() {
        let addr = spawn_pg_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        handshake(&mut c).await;
        let reply = query(&mut c, "SELECT COUNT(*) FROM nope").await;
        assert_eq!(
            reply[0], b'E',
            "expected ErrorResponse for a table that does not exist"
        );
    }

    #[tokio::test]
    async fn a_non_select_verb_gets_a_no_op_command_complete_not_a_hang() {
        let addr = spawn_pg_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        handshake(&mut c).await;
        let reply = query(&mut c, "BEGIN").await;
        assert_eq!(
            reply[0], b'C',
            "expected CommandComplete for a no-op verb like BEGIN"
        );
        assert_eq!(*reply.last().unwrap(), b'I');
    }

    #[tokio::test]
    async fn terminate_closes_the_connection_cleanly() {
        let addr = spawn_pg_server().await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        handshake(&mut c).await;
        // A real Terminate is type 'X' plus the int32(4) length field — the frontend always
        // sends it even though Terminate carries no body; the server's read_exact blocks
        // forever on a bare type byte, same as it would on a truncated Query.
        c.write_all(&pmsg(b'X', &[])).await.unwrap();
        let mut buf = [0u8; 16];
        let n = c.read(&mut buf).await.unwrap();
        assert_eq!(
            n, 0,
            "the server must close after Terminate, not keep the socket open"
        );
    }

    // ── Authentication: every face refuses an unauthenticated connection ───────────────────────────

    struct OneKey(&'static str);
    impl Authenticator for OneKey {
        fn accepts(&self, secret: &str) -> bool {
            secret == self.0
        }
    }

    fn keyed() -> Access {
        Access::Keyed(Arc::new(OneKey("good-key")))
    }

    async fn spawn_resp_with(access: Access) -> std::net::SocketAddr {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = std::sync::Arc::new(new_ephemeral_state());
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(handle_connection(stream, state.clone(), access.clone()));
            }
        });
        addr
    }

    #[tokio::test]
    async fn resp_refuses_commands_before_auth_and_closes() {
        let addr = spawn_resp_with(keyed()).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(
            send(&mut c, &["SET", "k", "v"]).await,
            b"-NOAUTH Authentication required.\r\n"
        );
        let mut b = [0u8; 8];
        assert_eq!(
            c.read(&mut b).await.unwrap(),
            0,
            "the connection must be closed after a refusal"
        );
        // A blocking pop runs outside `dispatch`; it is gated all the same.
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(
            send(&mut c, &["BRPOP", "q", "1"]).await,
            b"-NOAUTH Authentication required.\r\n"
        );
    }

    #[tokio::test]
    async fn resp_refuses_a_wrong_key_and_accepts_the_right_one() {
        let addr = spawn_resp_with(keyed()).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert!(send(&mut c, &["AUTH", "bad-key"])
            .await
            .starts_with(b"-WRONGPASS"));
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(send(&mut c, &["AUTH", "good-key"]).await, b"+OK\r\n");
        assert_eq!(send(&mut c, &["SET", "k", "v"]).await, b"+OK\r\n");
        assert_eq!(send(&mut c, &["GET", "k"]).await, b"$1\r\nv\r\n");
        // The two-argument form (`AUTH user key`) works too.
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(
            send(&mut c, &["AUTH", "anyone", "good-key"]).await,
            b"+OK\r\n"
        );
    }

    /// Negative control: with the explicit `Open` access the same unauthenticated command succeeds, so the
    /// refusal above is the guard's doing and not an artefact of the test.
    #[tokio::test]
    async fn resp_open_access_serves_without_auth() {
        let addr = spawn_resp_with(Access::Open).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        assert_eq!(send(&mut c, &["SET", "k", "v"]).await, b"+OK\r\n");
    }

    async fn pg_password(c: &mut ClientStream, secret: &str) -> Vec<u8> {
        let mut msg = vec![b'p'];
        let body = strz(secret);
        msg.extend(enc32(body.len() as i32 + 4));
        msg.extend(body);
        c.write_all(&msg).await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = c.read(&mut buf).await.unwrap();
        buf.truncate(n);
        buf
    }

    async fn pg_expect_password_request(c: &mut ClientStream) {
        c.write_all(&startup_message()).await.unwrap();
        let mut buf = [0u8; 9];
        c.read_exact(&mut buf).await.unwrap();
        assert_eq!(buf[0], b'R');
        assert_eq!(
            i32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]),
            3,
            "expected AuthenticationCleartextPassword"
        );
    }

    #[tokio::test]
    async fn pg_demands_a_password_and_refuses_a_wrong_one_with_fatal_28p01() {
        let addr = spawn_pg_server_with(keyed()).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        pg_expect_password_request(&mut c).await;
        let reply = pg_password(&mut c, "bad-key").await;
        assert_eq!(reply[0], b'E');
        assert!(reply.windows(5).any(|w| w == b"FATAL") && reply.windows(5).any(|w| w == b"28P01"));
        assert!(
            !reply.contains(&b'Z'),
            "no ReadyForQuery before authentication"
        );
        let mut b = [0u8; 8];
        assert_eq!(c.read(&mut b).await.unwrap(), 0, "closed after the refusal");
    }

    #[tokio::test]
    async fn pg_refuses_a_query_sent_in_place_of_the_password() {
        let addr = spawn_pg_server_with(keyed()).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        pg_expect_password_request(&mut c).await;
        let reply = query(&mut c, "SELECT COUNT(*) FROM orders").await;
        assert_eq!(reply[0], b'E', "a query is not a credential");
        assert!(!reply.windows(4).any(|w| w == b"coun"));
    }

    #[tokio::test]
    async fn pg_accepts_the_right_password_and_serves() {
        let addr = spawn_pg_server_with(keyed()).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        pg_expect_password_request(&mut c).await;
        let ok = pg_password(&mut c, "good-key").await;
        assert_eq!(ok[0], b'R');
        assert_eq!(
            *ok.last().unwrap(),
            b'I',
            "authenticated, then ReadyForQuery"
        );
        let reply = query(&mut c, "SELECT COUNT(*) FROM orders").await;
        assert_eq!(reply[0], b'T');
    }

    /// Negative control: `Open` goes straight to AuthenticationOk with no password round-trip.
    #[tokio::test]
    async fn pg_open_access_skips_the_password_request() {
        let addr = spawn_pg_server_with(Access::Open).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        handshake(&mut c).await;
    }

    // ── TLS negotiation and the require-TLS policy ─────────────────────────────────────────────

    /// A matching server acceptor and client connector for one freshly generated self-signed
    /// certificate (`localhost`); the client trusts exactly that certificate.
    fn tls_pair() -> (tokio_rustls::TlsAcceptor, tokio_rustls::TlsConnector) {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert = rustls::pki_types::CertificateDer::from(certified.cert.der().to_vec());
        let key =
            rustls::pki_types::PrivateKeyDer::try_from(certified.key_pair.serialize_der()).unwrap();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let server = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert).unwrap();
        let client = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (
            tokio_rustls::TlsAcceptor::from(Arc::new(server)),
            tokio_rustls::TlsConnector::from(Arc::new(client)),
        )
    }

    async fn spawn_pg_server_transport(transport: PgTransport) -> std::net::SocketAddr {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let db = seeded_sql_db().await;
        tokio::spawn(async move {
            pg_serve_with_on(listener, db, Access::Open, transport).await;
        });
        addr
    }

    fn ssl_request() -> Vec<u8> {
        let mut m = enc32(8).to_vec();
        m.extend(enc32(PG_SSL_REQUEST));
        m
    }

    /// Read one typed backend message (type byte, int32 length, body).
    async fn read_message<S: AsyncRead + Unpin>(c: &mut S) -> Vec<u8> {
        let mut head = [0u8; 5];
        c.read_exact(&mut head).await.unwrap();
        let len = i32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize - 4;
        let mut body = vec![0u8; len];
        c.read_exact(&mut body).await.unwrap();
        let mut m = head.to_vec();
        m.extend(body);
        m
    }

    async fn query_generic<S: AsyncRead + AsyncWrite + Unpin>(c: &mut S, sql: &str) -> Vec<u8> {
        let mut msg = vec![b'Q'];
        let body = strz(sql);
        msg.extend(enc32(body.len() as i32 + 4));
        msg.extend(body);
        c.write_all(&msg).await.unwrap();
        let mut buf = vec![0u8; 8192];
        let n = c.read(&mut buf).await.unwrap();
        buf.truncate(n);
        buf
    }

    #[tokio::test]
    async fn pg_tls_is_negotiated_on_sslrequest_and_the_session_then_runs_over_tls() {
        let (acceptor, connector) = tls_pair();
        let addr = spawn_pg_server_transport(PgTransport {
            acceptor: Some(acceptor),
            require_tls: true,
        })
        .await;
        let mut tcp = ClientStream::connect(addr).await.unwrap();
        tcp.write_all(&ssl_request()).await.unwrap();
        let mut answer = [0u8; 1];
        tcp.read_exact(&mut answer).await.unwrap();
        assert_eq!(
            answer[0], b'S',
            "a TLS server must accept SSLRequest, not decline it"
        );
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut c = connector.connect(name, tcp).await.unwrap();
        c.write_all(&startup_message()).await.unwrap();
        let hello = read_message(&mut c).await;
        assert_eq!(hello[0], b'R');
        assert_eq!(&hello[5..9], &0i32.to_be_bytes(), "AuthenticationOk");
        // The rest of the handshake, then a real query, all inside TLS.
        assert_eq!(read_message(&mut c).await[0], b'S'); // ParameterStatus server_version
        assert_eq!(read_message(&mut c).await[0], b'S'); // ParameterStatus client_encoding
        assert_eq!(read_message(&mut c).await[0], b'Z'); // ReadyForQuery
        let reply = query_generic(&mut c, "SELECT COUNT(*) FROM orders").await;
        assert_eq!(reply[0], b'T', "RowDescription over TLS");
    }

    #[tokio::test]
    async fn pg_require_tls_refuses_a_plaintext_startup_with_28000() {
        let (acceptor, _connector) = tls_pair();
        let addr = spawn_pg_server_transport(PgTransport {
            acceptor: Some(acceptor),
            require_tls: true,
        })
        .await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        // A client that skips SSLRequest (sslmode=disable) is refused before any password prompt.
        c.write_all(&startup_message()).await.unwrap();
        let reply = read_message(&mut c).await;
        assert_eq!(reply[0], b'E');
        assert!(
            reply.windows(5).any(|w| w == b"28000"),
            "the refusal names require-TLS"
        );
        assert!(
            !reply.windows(5).any(|w| w == b"28P01"),
            "not a password failure"
        );
        let mut b = [0u8; 8];
        assert_eq!(c.read(&mut b).await.unwrap(), 0, "closed after the refusal");
    }

    #[tokio::test]
    async fn pg_require_tls_refuses_after_a_declined_sslrequest() {
        let addr = spawn_pg_server_transport(PgTransport {
            acceptor: None,
            require_tls: true,
        })
        .await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        c.write_all(&ssl_request()).await.unwrap();
        let mut decline = [0u8; 1];
        c.read_exact(&mut decline).await.unwrap();
        assert_eq!(decline[0], b'N');
        c.write_all(&startup_message()).await.unwrap();
        let reply = read_message(&mut c).await;
        assert_eq!(reply[0], b'E');
        assert!(reply.windows(5).any(|w| w == b"28000"));
    }

    /// Control for the two refusals above: with the flag off (the default) the plaintext session
    /// is unchanged - handshake, then a query.
    #[tokio::test]
    async fn pg_without_require_tls_keeps_the_plaintext_session_working() {
        let addr = spawn_pg_server_transport(PgTransport::default()).await;
        let mut c = ClientStream::connect(addr).await.unwrap();
        handshake(&mut c).await;
        let reply = query_generic(&mut c, "SELECT COUNT(*) FROM orders").await;
        assert_eq!(reply[0], b'T');
    }

    #[test]
    fn pg_require_tls_policy_needs_an_exact_value_and_a_certificate() {
        let acceptor = || {
            let (a, _) = tls_pair();
            Some(a)
        };
        for v in ["0", "true", "yes", " 1"] {
            assert!(
                PgTransport::from_lookup(|_| Some(v.to_string()), acceptor()).is_err(),
                "{v:?} is not the opt-in"
            );
        }
        assert!(
            PgTransport::from_lookup(|_| Some("1".to_string()), None).is_err(),
            "requiring TLS without a certificate cannot be served"
        );
        assert!(
            PgTransport::from_lookup(|_| Some("1".to_string()), acceptor())
                .unwrap()
                .require_tls
        );
        assert!(
            !PgTransport::from_lookup(|_| None, None)
                .unwrap()
                .require_tls
        );
    }
}
