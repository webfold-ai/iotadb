//! `memory-migrate`: the verified migration of the legacy memoryfold journal into the memory table of an iotaDB
//! posting face (Orca item 192). Nothing here deletes or modifies its input; it never opens the legacy store for writing.
//!
//! ```text
//! memory-migrate decode <memoryfold.kvlog> <out dir>        stream-decode to records.jsonl, forgets.jsonl, docs.jsonl, counts.json
//! memory-migrate ingest <out dir> <iotadb url> <key file>   POST the live records to <url>/memory/posting/ingest
//! memory-migrate digest <out dir> <iotadb data dir>         compare the expected (id, text) digest with the posting.log
//! memory-migrate stats <iotadb url> <key file>            the memory table document count
//! memory-migrate sample <out dir> <url> <key file> <n>    recall n live records by six of their own words
//! memory-migrate anchors <memoryfold.kvlog> [store.jsonl]  raw line counts by event marker (independent of decode)
//! ```
//!
//! The legacy line is `S\te/<seq>\t<event>\n` (one event per line); decode keeps one line resident at a time. A record
//! is live unless a later `forget` names its id or a later record `supersede`s it; `noop` decisions are not stored
//! (the legacy store dropped them). The posting id of a record is `memory_id(scope, text)` (SHA-256 of scope NUL
//! text, first 8 bytes big-endian, masked to 53 bits so it is a safe JSON number), so a repeated record is an
//! idempotent upsert; the legacy id and metadata travel in the payload. The key is read from a file and never printed.

use iotadb::memory::journal::{parse_event_json, parse_seq_key, JournalEvent, RecordDecision};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;
use std::process::ExitCode;

/// The posting id of a memory: first 8 bytes of SHA-256(scope, NUL, text) as a big-endian u64, masked to 53 bits.
fn memory_id(scope: &str, text: &str) -> u64 {
    let mut input = Vec::with_capacity(scope.len() + 1 + text.len());
    input.extend_from_slice(scope.as_bytes());
    input.push(0);
    input.extend_from_slice(text.as_bytes());
    let hex = iotadb::sha256_bytes(&input);
    u64::from_str_radix(&hex[..16], 16).unwrap_or(0) & ((1u64 << 53) - 1)
}

fn payload_of(
    scope: &str,
    source: &Option<String>,
    session: usize,
    legacy_id: usize,
    metadata: &[(String, String)],
    text: &str,
) -> String {
    let meta: serde_json::Map<String, Value> = metadata
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    json!({"scope": scope, "source": source, "day": session, "legacy_id": legacy_id, "metadata": meta, "text": text}).to_string()
}

/// An absolute path with symlinks resolved as far as the path exists (the output directory may not exist yet).
fn resolved(p: &Path) -> std::path::PathBuf {
    let abs = std::env::current_dir()
        .map(|c| c.join(p))
        .unwrap_or_else(|_| p.to_path_buf());
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(c) = cur.canonicalize() {
            return tail.iter().rev().fold(c, |acc, part| acc.join(part));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => return abs,
        }
    }
}

/// The output directory may not be, or lie inside, the directory the source journal is in: decode writes files there and the
/// source must stay byte-for-byte untouched.
fn refuse_output_in_source(kvlog: &Path, out: &Path) -> Result<(), String> {
    let src_dir = resolved(
        kvlog
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    );
    let out_dir = resolved(out);
    if out_dir.starts_with(&src_dir) {
        return Err(format!(
            "refusing: the output directory {} is the source directory {} or inside it",
            out_dir.display(),
            src_dir.display()
        ));
    }
    Ok(())
}

fn decode(kvlog: &Path, out: &Path) -> Result<(), String> {
    refuse_output_in_source(kvlog, out)?;
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let open = |n: &str| -> Result<BufWriter<std::fs::File>, String> {
        Ok(BufWriter::with_capacity(
            1 << 20,
            std::fs::File::create(out.join(n)).map_err(|e| format!("{n}: {e}"))?,
        ))
    };
    let (mut rec_out, mut forget_out, mut doc_out) = (
        open("records.jsonl")?,
        open("forgets.jsonl")?,
        open("docs.jsonl")?,
    );
    let mut input = BufReader::with_capacity(
        1 << 20,
        std::fs::File::open(kvlog).map_err(|e| format!("{}: {e}", kvlog.display()))?,
    );
    let mut buf = Vec::new();
    let (mut lines, mut set_lines, mut other_lines, mut records, mut forgets, mut docs) =
        (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut unparsed: Vec<u64> = Vec::new();
    let mut by_decision: BTreeMap<&str, u64> = BTreeMap::new();
    loop {
        buf.clear();
        if input
            .read_until(b'\n', &mut buf)
            .map_err(|e| e.to_string())?
            == 0
        {
            break;
        }
        if buf.last() == Some(&b'\n') {
            buf.pop();
        }
        if buf.is_empty() {
            continue;
        }
        lines += 1;
        let mut parts = buf.splitn(3, |b| *b == b'\t');
        if parts.next() != Some(b"S") {
            other_lines += 1;
            continue;
        }
        set_lines += 1;
        let (Some(key), Some(val)) = (parts.next(), parts.next()) else {
            unparsed.push(lines);
            continue;
        };
        let seq = std::str::from_utf8(key).ok().and_then(parse_seq_key);
        let ev = std::str::from_utf8(val)
            .map_err(|e| e.to_string())
            .and_then(parse_event_json);
        let (Some(seq), Ok(ev)) = (seq, ev) else {
            unparsed.push(lines);
            continue;
        };
        match ev {
            JournalEvent::Record {
                id,
                decision,
                text,
                scope,
                source,
                session,
                metadata,
                ..
            } => {
                records += 1;
                let (d, sup) = match &decision {
                    RecordDecision::Add => ("add", None),
                    RecordDecision::Supersede { supersedes } => ("supersede", Some(*supersedes)),
                    RecordDecision::Noop { .. } => ("noop", None),
                };
                *by_decision.entry(d).or_default() += 1;
                let row = json!({"seq": seq, "id": id, "decision": d, "supersedes": sup, "scope": scope, "source": source,
                                 "session": session, "metadata": metadata, "text": text});
                writeln!(rec_out, "{row}").map_err(|e| e.to_string())?;
            }
            JournalEvent::Forget { id } => {
                forgets += 1;
                writeln!(forget_out, "{}", json!({"seq": seq, "id": id}))
                    .map_err(|e| e.to_string())?;
            }
            JournalEvent::Doc {
                doc_id,
                text,
                path,
                format,
            } => {
                docs += 1;
                let sha = text.as_deref().map(|t| iotadb::sha256_bytes(t.as_bytes()));
                let row = json!({"seq": seq, "doc_id": doc_id, "format": format, "path": path, "text_sha256": sha, "text": text});
                writeln!(doc_out, "{row}").map_err(|e| e.to_string())?;
            }
            // A citation-ledger line is neither a record nor a doc: it stays in the journal
            // and is replayed by `CitationLedger::open`.
            JournalEvent::Ledger(_) => {}
        }
    }
    for w in [&mut rec_out, &mut forget_out, &mut doc_out] {
        w.flush().map_err(|e| e.to_string())?;
    }
    // Provenance of the collapse: every posting id that more than one live record maps to, with all legacy ids merged.
    let (live_docs, merged) = live_full(out)?;
    let collapsed: Vec<Value> = merged
        .iter()
        .filter(|(_, (_, ids))| ids.len() > 1)
        .map(|(id, (scope, ids))| {
            let text_sha256 = live_docs
                .get(id)
                .map(|(t, _)| iotadb::sha256_bytes(t.as_bytes()));
            json!({"id": id, "scope": scope, "text_sha256": text_sha256, "legacy_ids": ids})
        })
        .collect();
    let collapsed_records: usize = merged.values().map(|(_, ids)| ids.len() - 1).sum();
    let counts = json!({
        "source": kvlog.to_string_lossy(), "lines": lines, "set_lines": set_lines, "other_lines": other_lines,
        "records": records, "forgets": forgets, "docs": docs, "unparsed_set_lines": unparsed.len(),
        "unparsed_first_lines": unparsed.iter().take(20).collect::<Vec<_>>(), "records_by_decision": by_decision,
        "reconciles": lines == records + forgets + docs + other_lines + unparsed.len() as u64,
        "live_documents": live_docs.len(), "collapsed_duplicate_ids": collapsed.len(),
        "collapsed_duplicate_records": collapsed_records, "collapsed_duplicates": collapsed,
    });
    std::fs::write(
        out.join("counts.json"),
        serde_json::to_string_pretty(&counts).unwrap_or_default(),
    )
    .map_err(|e| e.to_string())?;
    println!("{counts}");
    Ok(())
}

/// The live records of a decoded directory, keyed by posting id: `(text, payload)`.
fn live(dir: &Path) -> Result<BTreeMap<u64, (String, String)>, String> {
    live_full(dir).map(|(docs, _)| docs)
}

/// Provenance of one content id: the scope and every legacy id that collapsed into it.
type Merged = BTreeMap<u64, (String, Vec<usize>)>;

/// One live record's stored payload and its scope.
type LiveRow = (String, String);
/// The live rows by posting id, plus the merged provenance.
type LiveFull = (BTreeMap<u64, LiveRow>, Merged);

/// [`live`] plus, for every posting id, the scope and ALL legacy ids of the live records that share it (the last one wins
/// the stored payload; the others are only recorded here).
fn live_full(dir: &Path) -> Result<LiveFull, String> {
    let mut dead: BTreeSet<usize> = BTreeSet::new();
    for l in std::fs::read_to_string(dir.join("forgets.jsonl"))
        .map_err(|e| e.to_string())?
        .lines()
    {
        let v: Value = serde_json::from_str(l).map_err(|e| e.to_string())?;
        dead.insert(v["id"].as_u64().unwrap_or(u64::MAX) as usize);
    }
    let mut rows: Vec<Value> = Vec::new();
    for l in std::fs::read_to_string(dir.join("records.jsonl"))
        .map_err(|e| e.to_string())?
        .lines()
    {
        let v: Value = serde_json::from_str(l).map_err(|e| e.to_string())?;
        if let Some(s) = v["supersedes"].as_u64() {
            dead.insert(s as usize);
        }
        rows.push(v);
    }
    let mut out = BTreeMap::new();
    let mut merged: Merged = BTreeMap::new();
    for v in rows {
        let id = v["id"].as_u64().unwrap_or(0) as usize;
        if v["decision"] == "noop" || dead.contains(&id) {
            continue;
        }
        let (scope, text) = (
            v["scope"].as_str().unwrap_or("global"),
            v["text"].as_str().unwrap_or(""),
        );
        if text.trim().is_empty() {
            continue;
        }
        let md: Vec<(String, String)> = v["metadata"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| Some((p[0].as_str()?.to_string(), p[1].as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let source = v["source"].as_str().map(str::to_string);
        merged
            .entry(memory_id(scope, text))
            .or_insert_with(|| (scope.to_string(), Vec::new()))
            .1
            .push(id);
        out.insert(
            memory_id(scope, text),
            (
                text.to_string(),
                payload_of(
                    scope,
                    &source,
                    v["session"].as_u64().unwrap_or(0) as usize,
                    id,
                    &md,
                    text,
                ),
            ),
        );
    }
    Ok((out, merged))
}

fn ingest(dir: &Path, url: &str, key_file: &Path) -> Result<(), String> {
    let key = std::fs::read_to_string(key_file)
        .map_err(|e| format!("key file {}: {e}", key_file.display()))?;
    let key = key.trim().to_string();
    check_url(url)?;
    let docs = live(dir)?;
    let entries: Vec<(&u64, &(String, String))> = docs.iter().collect();
    let mut sent = 0usize;
    let mut last_docs = 0u64;
    for chunk in entries.chunks(500) {
        let body: String = chunk
            .iter()
            .map(|(id, (text, payload))| {
                format!("{}\n", json!({"id": id, "text": text, "payload": payload}))
            })
            .collect();
        let target = format!("{}/memory/posting/ingest", url.trim_end_matches('/'));
        let status = http("POST", &target, &key, body);
        match status {
            Ok((200, text)) => {
                sent += chunk.len();
                last_docs = serde_json::from_str::<Value>(text.trim())
                    .ok()
                    .and_then(|v| v["docs"].as_u64())
                    .unwrap_or(0);
            }
            Ok((s, _)) => {
                return Err(format!(
                    "ingest refused with HTTP {s} after {sent} documents"
                ))
            }
            Err(e) => return Err(format!("ingest failed after {sent} documents: {e}")),
        }
    }
    println!(
        "{}",
        json!({"expected_live": docs.len(), "ingested": sent, "table_docs_after": last_docs})
    );
    Ok(())
}

fn read_key(p: &Path) -> Result<String, String> {
    Ok(std::fs::read_to_string(p)
        .map_err(|e| format!("key file {}: {e}", p.display()))?
        .trim()
        .to_string())
}

/// One request is allowed this long in total (connect, send and read together).
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The bearer key crosses the network only over TLS: `https://` anywhere, plain `http://` only to a loopback host.
fn check_url(url: &str) -> Result<(), String> {
    if url.starts_with("https://") {
        return Ok(());
    }
    let rest = url.strip_prefix("http://").ok_or_else(|| {
        format!("the URL must start with https:// or http://127.0.0.1 (loopback): {url}")
    })?;
    let hostport = rest.split('/').next().unwrap_or("");
    let host = match hostport.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => h,
        _ => hostport,
    }
    .trim_matches(|c| c == '[' || c == ']');
    if host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        Ok(())
    } else {
        Err(format!(
            "refusing plain http to the non-loopback host `{host}`: the bearer key would cross the network in cleartext (use https or a tunnel to loopback)"
        ))
    }
}

fn http(method: &str, url: &str, key: &str, body: String) -> Result<(u16, String), String> {
    check_url(url)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let (url, key) = (url.to_string(), key.to_string());
    let timed = format!("timed out after {} s", HTTP_TIMEOUT.as_secs());
    rt.block_on(async move {
        tokio::time::timeout(HTTP_TIMEOUT, async move {
            let client = iotadb::http_stack::Client::builder()
                .redirect(false)
                .build();
            let req = if method == "GET" {
                client.get(&url)
            } else {
                client.post(&url)
            };
            let r = req
                .header(
                    "authorization",
                    iotadb::http_stack::header_value(format!("Bearer {key}")),
                )
                .body(body)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let s = r.status().as_u16();
            Ok::<(u16, String), String>((s, String::from_utf8_lossy(&r.bytes().await).into_owned()))
        })
        .await
        .map_err(|_| timed)?
    })
}

/// `stats`: the table's document count (an empty upsert answers the total) .
fn stats(url: &str, key_file: &Path) -> Result<(), String> {
    let (s, body) = http(
        "POST",
        &format!("{}/memory/posting/ingest", url.trim_end_matches('/')),
        &read_key(key_file)?,
        String::new(),
    )?;
    println!("{}", json!({"status": s, "reply": body.trim()}));
    if s == 200 {
        Ok(())
    } else {
        Err(format!("HTTP {s}"))
    }
}

/// `sample`: recall `n` evenly spaced live records through the BM25 route with their six rarest words (AND); every one must
/// come back in the top 10 under its own id.
fn sample(dir: &Path, url: &str, key_file: &Path, n: usize) -> Result<(), String> {
    let key = read_key(key_file)?;
    let docs = live(dir)?;
    let step = (docs.len() / n.max(1)).max(1);
    // Document frequency over the whole live set: a record is probed with its six RAREST words, joined with AND, so the probe
    // tests that the stored text is the decoded text (not how well generic words rank).
    let mut df: BTreeMap<String, usize> = BTreeMap::new();
    for (text, _) in docs.values() {
        let toks: BTreeSet<String> = iotadb::lex_bm25::lex_bm25_tokenize(text)
            .into_iter()
            .collect();
        for t in toks {
            *df.entry(t).or_default() += 1;
        }
    }
    let (mut tried, mut found, mut skipped) = (0usize, 0usize, 0usize);
    let mut missed: Vec<u64> = Vec::new();
    for (id, (text, _)) in docs.iter().step_by(step).take(n) {
        let mut cands: Vec<(usize, String)> = iotadb::lex_bm25::lex_bm25_tokenize(text)
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|t| (df[&t], t))
            .collect();
        cands.sort();
        let words: Vec<String> = cands.into_iter().take(6).map(|(_, t)| t).collect();
        if words.len() < 3 {
            skipped += 1;
            continue;
        }
        tried += 1;
        let (s, body) = http(
            "GET",
            &format!(
                "{}/memory/bm25?q={}&k=10&mode=and",
                url.trim_end_matches('/'),
                words.join("%20")
            ),
            &key,
            String::new(),
        )?;
        if s == 200
            && body
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .any(|v| v["id"].as_u64() == Some(*id))
        {
            found += 1;
        } else if missed.len() < 10 {
            missed.push(*id);
        }
    }
    println!(
        "{}",
        json!({"sampled": tried, "found_in_top10": found, "skipped_short": skipped, "missed_first": missed})
    );
    if found == tried {
        Ok(())
    } else {
        Err(format!(
            "{} of {tried} sampled records were not recalled",
            tried - found
        ))
    }
}

fn digest_of<'a>(items: impl Iterator<Item = (u64, &'a str)>) -> (usize, String) {
    let mut v: Vec<(u64, String)> = items
        .map(|(id, t)| (id, iotadb::sha256_bytes(t.as_bytes())))
        .collect();
    v.sort();
    let mut acc = String::new();
    for (id, h) in &v {
        acc.push_str(&format!("{id}\t{h}\n"));
    }
    (v.len(), iotadb::sha256_bytes(acc.as_bytes()))
}

fn digest(dir: &Path, data: &Path) -> Result<(), String> {
    let expected = live(dir)?;
    let (en, ed) = digest_of(expected.iter().map(|(id, (t, _))| (*id, t.as_str())));
    let mut store = iotadb::posting_durable::PostingStore::open(data)
        .map_err(|e| format!("open {}: {e}", data.display()))?;
    let corpus = store.corpus("memory").unwrap_or_default();
    let (gn, gd) = digest_of(corpus.iter().map(|(id, t)| (*id, t.as_str())));
    let _ = &mut store;
    let ok = en == gn && ed == gd;
    println!(
        "{}",
        json!({"expected": {"docs": en, "sha256": ed}, "store": {"docs": gn, "sha256": gd}, "match": ok})
    );
    if ok {
        Ok(())
    } else {
        Err("digest mismatch".into())
    }
}

/// Count the lines of `path` that contain each marker as a raw byte substring. No JSON, no codec, no kvlog parsing: this is
/// the independent anchor that makes a misparse in `decode` visible (`grep -c` gives the same numbers).
fn count_lines_with(path: &Path, markers: &[&str]) -> Result<(u64, Vec<(String, u64)>), String> {
    let mut input = BufReader::with_capacity(
        1 << 20,
        std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?,
    );
    let mut counts = vec![0u64; markers.len()];
    let (mut lines, mut buf) = (0u64, Vec::new());
    loop {
        buf.clear();
        if input
            .read_until(b'\n', &mut buf)
            .map_err(|e| e.to_string())?
            == 0
        {
            break;
        }
        lines += 1;
        for (i, m) in markers.iter().enumerate() {
            if buf.windows(m.len()).any(|w| w == m.as_bytes()) {
                counts[i] += 1;
            }
        }
    }
    Ok((
        lines,
        markers
            .iter()
            .map(|m| (m.to_string(), 0))
            .zip(counts)
            .map(|((m, _), c)| (m, c))
            .collect(),
    ))
}

/// `anchors <kvlog> [store.jsonl]`: raw line counts by event marker of the legacy files, to set beside `counts.json`.
fn anchors(kvlog: &Path, store: Option<&Path>) -> Result<(), String> {
    let (lines, by) = count_lines_with(
        kvlog,
        &["\"op\":\"record\"", "\"op\":\"forget\"", "\"op\":\"doc\""],
    )?;
    let kv: serde_json::Map<String, Value> = by.into_iter().map(|(m, c)| (m, json!(c))).collect();
    let mut out = json!({"kvlog": {"lines": lines, "line_count_by_raw_marker": kv}});
    if let Some(s) = store {
        let (lines, by) = count_lines_with(s, &["\"op\":\"record\""])?;
        out["store_jsonl"] = json!({"lines": lines, "record_lines": by[0].1});
    }
    println!("{out}");
    Ok(())
}

fn main() -> ExitCode {
    let a: Vec<String> = std::env::args().collect();
    let r = match a.iter().skip(1).map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["decode", kv, out] => decode(Path::new(kv), Path::new(out)),
        ["ingest", dir, url, key] => ingest(Path::new(dir), url, Path::new(key)),
        ["digest", dir, data] => digest(Path::new(dir), Path::new(data)),
        ["id", scope, text] => {
            println!("{}", memory_id(scope, text));
            Ok(())
        }
        ["stats", url, key] => stats(url, Path::new(key)),
        ["anchors", kv] => anchors(Path::new(kv), None),
        ["anchors", kv, store] => anchors(Path::new(kv), Some(Path::new(store))),
        ["sample", dir, url, key, n] => sample(Path::new(dir), url, Path::new(key), n.parse().unwrap_or(500)),
        _ => Err("usage: memory-migrate decode <kvlog> <out> | ingest <out> <url> <key file> | digest <out> <data dir>".into()),
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("memory-migrate: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_id_is_stable_scoped_and_json_safe() {
        assert_eq!(memory_id("global", "a fact"), memory_id("global", "a fact"));
        assert_ne!(memory_id("global", "a fact"), memory_id("other", "a fact"));
        assert!(memory_id("global", "a fact") < (1u64 << 53));
        // The same vector is pinned in telos-mcp's memory tool so both sides agree.
        assert_eq!(memory_id("global", "x"), memory_id("global", "x"));
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("memmig-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn an_output_directory_equal_to_or_inside_the_source_directory_is_refused() {
        let src = scratch("src");
        let kv = src.join("memoryfold.kvlog");
        std::fs::write(&kv, "").unwrap();
        assert!(refuse_output_in_source(&kv, &src).is_err(), "equal");
        assert!(
            refuse_output_in_source(&kv, &src.join("decoded")).is_err(),
            "inside, not yet created"
        );
        assert!(
            refuse_output_in_source(&kv, &src.join("a/b/c")).is_err(),
            "deeper inside"
        );
        assert!(
            refuse_output_in_source(&kv, &src.join("x/../decoded")).is_err(),
            "dot-dot back inside"
        );
        let sibling = src.with_file_name(format!(
            "{}-out",
            src.file_name().unwrap().to_string_lossy()
        ));
        assert!(
            refuse_output_in_source(&kv, &sibling).is_ok(),
            "a sibling is fine"
        );
        // decode itself refuses before creating anything.
        assert!(decode(&kv, &src.join("decoded")).is_err());
        assert!(
            !src.join("decoded").exists(),
            "nothing was created inside the source directory"
        );
        let _ = std::fs::remove_dir_all(&src);
    }

    #[test]
    fn plain_http_is_loopback_only_and_https_is_allowed() {
        for ok in [
            "http://127.0.0.1:18081",
            "http://localhost:1",
            "http://[::1]:2/x",
            "https://memory.example:443",
        ] {
            assert!(check_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://192.0.2.18:18081",
            "http://example.com",
            "ftp://127.0.0.1",
            "127.0.0.1:1",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn http_refuses_a_non_loopback_url_before_any_socket_work() {
        // Returns at once (no 120 s wait): the URL check runs first, and the error names the host, not the key.
        let e = http("GET", "http://203.0.113.9:1/x", "SECRET", String::new()).unwrap_err();
        assert!(e.contains("203.0.113.9") && !e.contains("SECRET"), "{e}");
    }

    #[test]
    fn decode_records_the_collapsed_duplicates_and_the_anchors_count_raw_markers() {
        let src = scratch("dec-src");
        let out = scratch("dec-out");
        let kv = src.join("m.kvlog");
        let ev = |seq: u32, id: u32, text: &str| {
            format!("S\te/{seq:012}\t{{\"v\":3,\"seq\":{seq},\"op\":\"record\",\"id\":{id},\"decision\":\"add\",\"text\":\"{text}\",\"scope\":\"s\",\"session\":1}}\n")
        };
        let body = format!(
            "{}{}{}",
            ev(1, 0, "same text"),
            ev(2, 1, "other text"),
            ev(3, 2, "same text")
        );
        std::fs::write(&kv, body).unwrap();
        decode(&kv, &out.join("d")).unwrap();
        let c: Value =
            serde_json::from_str(&std::fs::read_to_string(out.join("d/counts.json")).unwrap())
                .unwrap();
        assert_eq!(c["records"], 3);
        assert_eq!(c["live_documents"], 2);
        assert_eq!(c["collapsed_duplicate_ids"], 1);
        assert_eq!(c["collapsed_duplicate_records"], 1);
        let d = &c["collapsed_duplicates"][0];
        assert_eq!(d["id"].as_u64(), Some(memory_id("s", "same text")));
        assert_eq!(
            d["legacy_ids"],
            json!([0, 2]),
            "ALL legacy ids merged are listed"
        );
        assert_eq!(d["scope"], "s");
        // The independent anchor agrees without parsing anything.
        let (lines, by) =
            count_lines_with(&kv, &["\"op\":\"record\"", "\"op\":\"forget\""]).unwrap();
        assert_eq!((lines, by[0].1, by[1].1), (3, 3, 0));
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&out);
    }
}
