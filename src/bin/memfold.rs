//! memfold — a local, O(1) disk-streaming memoryfold retrieval CLI on the sangdb-spec store.
//!
//! The store is kleis — the sangdb `.kvlog` AOF twin (`SangDb.lean §3`), so the files memfold
//! writes are byte-identical to what `sang db kv` reads and writes:
//!
//!   * PERSIST — the `memory` collection (`<dir>/memory.kvlog`): each record is one AOF line
//!     `S\t rec:{turn} \t {hex(msgpack(record))}` (last-write-wins). `add` reads a tiny `count`
//!     file for the next id and APPENDS the line directly (never replaying the log), so resident
//!     memory is flat regardless of corpus size — O(1) append straight to disk. Records are
//!     encoded with hashtrinity's own codec (`codec::syntax::SyntaxTerm` → `codec::msgpack`, hex),
//!     never serde_json. `sang db kv get memory rec:{turn}` reads the same value.
//!   * RELATE — the `rel` collection (`<dir>/rel.kvlog`): the spicedb/authzed graph face. Each
//!     record's entities are written as `S\t memory:rec:{turn}#mentions \t entity:E1 entity:E2`
//!     — one write per unique object, so it is O(1) and byte-identical to `kleis::rel::write`.
//!     `kleis::rel::check` answers reachability.
//!   * RANK — retrieval opens the `memory` collection with `kleis::kvlog::Kvlog::open`, rebuilds
//!     the corpus, and ranks with the FUSED `FusionModel::with_weights(Weights::hybrid_control())`.
//!
//! Local-first; the same `.kvlog` federates over bedrock transport later. kleis is zero-dep; no
//! bedrock at build time.
//!
//! Usage:
//!   memfold add [--session N] [--source ID] "text"   (or pipe the text on stdin)
//!   memfold retrieve "query" [--k N]
//!   memfold stats

use std::io::{Read, Write};
use std::path::PathBuf;

use hashtrinity::codec::msgpack;
use hashtrinity::codec::syntax::{Atom, SyntaxTerm};
use kleis::kvlog::Kvlog;
use memoryfold::{FusionModel, MemoryRecord, MemoryStore, Weights};
use serde_json::{json, Value};

const NS: &str = "memory";

fn store_dir() -> PathBuf {
    if let Ok(p) = std::env::var("MEMORYFOLD_STORE") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".memoryfold")
}

fn count_path() -> PathBuf {
    store_dir().join("count")
}

#[derive(Clone)]
struct Row {
    session: usize,
    turn: usize,
    source_id: Option<String>,
    text: String,
}

// ── hashtrinity-codec record framing (no serde_json in the store path) ─────────────────────────

fn row_to_term(session: usize, turn: usize, source_id: Option<&str>, text: &str) -> SyntaxTerm {
    SyntaxTerm::Bu(vec![
        ("session".into(), SyntaxTerm::B(Atom::Num(session.to_string()))),
        ("turn".into(), SyntaxTerm::B(Atom::Num(turn.to_string()))),
        (
            "source_id".into(),
            match source_id {
                Some(s) => SyntaxTerm::B(Atom::Str(s.to_string())),
                None => SyntaxTerm::Nb,
            },
        ),
        ("text".into(), SyntaxTerm::B(Atom::Str(text.to_string()))),
    ])
}

fn field<'a>(term: &'a SyntaxTerm, key: &str) -> Option<&'a SyntaxTerm> {
    match term {
        SyntaxTerm::Bu(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

fn as_str(term: &SyntaxTerm) -> Option<String> {
    match term {
        SyntaxTerm::B(Atom::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn as_num(term: &SyntaxTerm) -> Option<usize> {
    match term {
        SyntaxTerm::B(Atom::Num(n)) => n.parse().ok(),
        _ => None,
    }
}

fn term_to_row(term: &SyntaxTerm) -> Option<Row> {
    Some(Row {
        session: field(term, "session").and_then(as_num).unwrap_or(0),
        turn: field(term, "turn").and_then(as_num).unwrap_or(0),
        source_id: field(term, "source_id").and_then(as_str),
        text: field(term, "text").and_then(as_str)?,
    })
}

fn encode_value(session: usize, turn: usize, source_id: Option<&str>, text: &str) -> String {
    hashtrinity::hex::encode(msgpack::encode(&row_to_term(session, turn, source_id, text)))
}

fn decode_value(hex: &str) -> Option<Row> {
    let bytes = hashtrinity::hex::decode(hex).ok()?;
    term_to_row(&msgpack::decode(&bytes).ok()?)
}

/// Append one raw AOF line to `<dir>/<coll>.kvlog` WITHOUT replaying it — the O(1) write path,
/// byte-identical to `Kvlog::set`/`rel::write` output. Keeps `add` flat-RSS at any corpus size.
fn append_line(coll: &str, line: &str) -> Result<(), String> {
    let dir = store_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{coll}.kvlog"));
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    f.write_all(line.as_bytes()).map_err(|e| e.to_string())
}

fn read_count() -> usize {
    std::fs::read_to_string(count_path())
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn write_count(n: usize) -> Result<(), String> {
    std::fs::write(count_path(), n.to_string()).map_err(|e| e.to_string())
}

fn cmd_add(args: &[String]) -> Result<(), String> {
    let mut session: Option<usize> = None;
    let mut source: Option<String> = None;
    let mut text_parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--session" => {
                i += 1;
                session = args.get(i).and_then(|s| s.parse().ok());
            }
            "--source" => {
                i += 1;
                source = args.get(i).cloned();
            }
            other => text_parts.push(other.to_string()),
        }
        i += 1;
    }
    let mut text = text_parts.join(" ");
    if text.trim().is_empty() {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| e.to_string())?;
        text = buf;
    }
    let text = text.trim().to_string();
    if text.is_empty() {
        return Err("nothing to add (empty text)".into());
    }

    // O(1): next id from the tiny count file; never scan the log.
    let turn = read_count();
    let session = session.unwrap_or(turn);
    // memoryfold's own entity lift, for the rel graph face.
    let mr = MemoryRecord::from_text(turn, session, turn, source.clone(), false, text.clone());

    let value = encode_value(session, turn, source.as_deref(), &text);
    append_line(NS, &format!("S\trec:{turn}\t{value}\n"))?;

    if !mr.entities.is_empty() {
        let subjects: Vec<String> = mr.entities.iter().map(|e| format!("entity:{e}")).collect();
        // Unique object (rec:{turn}) written once → correct space-joined member list, still O(1).
        append_line("rel", &format!("S\t{NS}:rec:{turn}#mentions\t{}\n", subjects.join(" ")))?;
    }
    write_count(turn + 1)?;

    println!(
        "{}",
        json!({"ok": true, "id": turn, "count": turn + 1, "entities": mr.entities.len(),
               "store": store_dir().display().to_string()})
    );
    Ok(())
}

fn cmd_retrieve(args: &[String]) -> Result<(), String> {
    let mut k = 8usize;
    let mut query_parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--k" => {
                i += 1;
                k = args.get(i).and_then(|s| s.parse().ok()).unwrap_or(8);
            }
            other => query_parts.push(other.to_string()),
        }
        i += 1;
    }
    let query = query_parts.join(" ");
    if query.trim().is_empty() {
        return Err("empty query".into());
    }
    // Retrieval reads the corpus anyway — open the kleis collection (AOF replay) and rebuild.
    let kv = Kvlog::open(store_dir().as_path(), NS).map_err(|e| e.to_string())?;
    let mut rows: Vec<(usize, Row)> = Vec::new();
    for key in kv.keys() {
        if let Some(rest) = key.strip_prefix("rec:") {
            if let (Ok(turn), Some(v)) = (rest.parse::<usize>(), kv.get(key)) {
                if let Some(row) = decode_value(v) {
                    rows.push((turn, row));
                }
            }
        }
    }
    if rows.is_empty() {
        println!("{}", json!({"query": query, "hits": [], "note": "store empty"}));
        return Ok(());
    }
    rows.sort_by_key(|(t, _)| *t);
    let ordered: Vec<Row> = rows.into_iter().map(|(_, r)| r).collect();

    let records = ordered
        .iter()
        .enumerate()
        .map(|(i, r)| {
            MemoryRecord::from_text(i, r.session, r.turn, r.source_id.clone(), false, r.text.clone())
        })
        .collect();
    let store = MemoryStore::from_records(records);
    let fusion = FusionModel::with_weights(Weights::hybrid_control());
    let vantage = ordered.len();
    let hits = store.search(&query, vantage, k, &fusion);
    let out: Vec<Value> = hits
        .iter()
        .map(|h| {
            json!({
                "id": h.id,
                "score": h.score,
                "lexical": h.lexical,
                "semantic": h.semantic,
                "entity": h.entity,
                "temporal": h.temporal,
                "text": ordered.get(h.id).map(|r| r.text.as_str()).unwrap_or(""),
            })
        })
        .collect();
    println!("{}", json!({"query": query, "hits": out}));
    Ok(())
}

fn cmd_stats() -> Result<(), String> {
    let dir = store_dir();
    let mem_bytes = std::fs::metadata(dir.join("memory.kvlog"))
        .map(|m| m.len())
        .unwrap_or(0);
    let rel_bytes = std::fs::metadata(dir.join("rel.kvlog"))
        .map(|m| m.len())
        .unwrap_or(0);
    println!(
        "{}",
        json!({
            "store": dir.display().to_string(),
            "count": read_count(),
            "memory_kvlog_bytes": mem_bytes,
            "rel_kvlog_bytes": rel_bytes,
            "backend": "kleis sangdb .kvlog AOF (S/D lines) — O(1) append, sang-db-kv readable"
        })
    );
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("help");
    let rest: &[String] = if args.len() > 2 { &args[2..] } else { &[] };
    let result = match cmd {
        "add" => cmd_add(rest),
        "retrieve" | "search" => cmd_retrieve(rest),
        "stats" => cmd_stats(),
        _ => {
            eprintln!(
                "memfold — local kleis(sangdb)/hashtrinity fused-retrieval memory (O(1) .kvlog append)\n  \
                 memfold add [--session N] [--source ID] \"text\"   (or stdin)\n  \
                 memfold retrieve \"query\" [--k N]\n  \
                 memfold stats"
            );
            std::process::exit(if cmd == "help" { 0 } else { 2 });
        }
    };
    if let Err(e) = result {
        eprintln!("memfold: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_roundtrips_through_the_sangdb_aof_and_rel_graph() {
        let dir = std::env::temp_dir().join(format!("memfold_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("MEMORYFOLD_STORE", &dir);

        // O(1) append path: write a record + its entity relations as raw AOF lines.
        let text = "Cloudflare outage cascaded to the AWS edge";
        let value = encode_value(0, 0, None, text);
        append_line(NS, &format!("S\trec:0\t{value}\n")).unwrap();
        append_line("rel", &format!("S\t{NS}:rec:0#mentions\tentity:Cloudflare entity:AWS\n")).unwrap();

        // The file is a real sangdb AOF (S-tab lines), readable by kleis::Kvlog (== sang db kv).
        let aof = std::fs::read_to_string(dir.join("memory.kvlog")).unwrap();
        assert!(aof.starts_with("S\trec:0\t"), "AOF must be S\\t lines: {aof:?}");

        let kv = Kvlog::open(dir.as_path(), NS).unwrap();
        let row = decode_value(kv.get("rec:0").unwrap()).unwrap();
        assert_eq!(row.text, text, "hashtrinity codec roundtrip through the kleis AOF");

        // The spicedb/authzed graph face resolves.
        let rel = Kvlog::open(dir.as_path(), "rel").unwrap();
        assert!(kleis::rel::check(&rel, NS, "rec:0", "mentions", "entity:Cloudflare"));
        assert!(!kleis::rel::check(&rel, NS, "rec:0", "mentions", "entity:Google"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
