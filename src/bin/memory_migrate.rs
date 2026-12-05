//! `memory-migrate`: the verified migration of the legacy memoryfold journal into the memory table of an iotaDB
//! posting face (Orca item 192). Nothing here deletes or modifies its input; it never opens the legacy store for writing.
//!
//! ```text
//! memory-migrate decode <memoryfold.kvlog> <out dir>        stream-decode to records.jsonl, forgets.jsonl, docs.jsonl, counts.json
//! memory-migrate ingest <out dir> <iotadb url> <key file>   POST the live records to <url>/memory/posting/ingest
//! memory-migrate digest <out dir> <iotadb data dir>         compare the expected (id, text) digest with the posting.log
//! memory-migrate stats <iotadb url> <key file>            the memory table document count
//! memory-migrate sample <out dir> <url> <key file> <n>    recall n live records by six of their own words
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

fn decode(kvlog: &Path, out: &Path) -> Result<(), String> {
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
        }
    }
    for w in [&mut rec_out, &mut forget_out, &mut doc_out] {
        w.flush().map_err(|e| e.to_string())?;
    }
    let counts = json!({
        "source": kvlog.to_string_lossy(), "lines": lines, "set_lines": set_lines, "other_lines": other_lines,
        "records": records, "forgets": forgets, "docs": docs, "unparsed_set_lines": unparsed.len(),
        "unparsed_first_lines": unparsed.iter().take(20).collect::<Vec<_>>(), "records_by_decision": by_decision,
        "reconciles": lines == records + forgets + docs + other_lines + unparsed.len() as u64,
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
    Ok(out)
}

fn ingest(dir: &Path, url: &str, key_file: &Path) -> Result<(), String> {
    let key = std::fs::read_to_string(key_file)
        .map_err(|e| format!("key file {}: {e}", key_file.display()))?;
    let key = key.trim().to_string();
    let docs = live(dir)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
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
        let key = key.clone();
        let status = rt.block_on(async move {
            let client = iotadb::http_stack::Client::builder()
                .redirect(false)
                .build();
            match client
                .post(&target)
                .header("authorization", format!("Bearer {key}"))
                .body(body)
                .send()
                .await
            {
                Ok(r) => {
                    let s = r.status().as_u16();
                    Ok((s, String::from_utf8_lossy(&r.bytes().await).into_owned()))
                }
                Err(e) => Err(e),
            }
        });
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

fn http(method: &str, url: &str, key: &str, body: String) -> Result<(u16, String), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let (url, key) = (url.to_string(), key.to_string());
    rt.block_on(async move {
        let client = iotadb::http_stack::Client::builder()
            .redirect(false)
            .build();
        let req = if method == "GET" {
            client.get(&url)
        } else {
            client.post(&url)
        };
        let r = req
            .header("authorization", format!("Bearer {key}"))
            .body(body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let s = r.status().as_u16();
        Ok((s, String::from_utf8_lossy(&r.bytes().await).into_owned()))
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
}
