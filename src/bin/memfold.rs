//! memfold — a local, O(1) disk-streaming memoryfold retrieval CLI on the iotadb-spec store.
//!
//! The store is kleis — the iotadb `.kvlog` AOF twin (`Iotadb.lean §3`), so the files memfold
//! writes are byte-identical to what `reference-cli db kv` reads and writes:
//!
//!   * PERSIST — the `memory` collection (`<dir>/memory.kvlog`): each record is one AOF line
//!     `S\t rec:{turn} \t {hex(msgpack(record))}` (last-write-wins). `add` reads a tiny `count`
//!     file for the next id and APPENDS the line directly (never replaying the log), so resident
//!     memory is flat regardless of corpus size — O(1) append straight to disk. Records are
//!     encoded with hashtrinity's own codec (`codec::syntax::SyntaxTerm` → `codec::msgpack`, hex),
//!     never serde_json. `reference-cli db kv get memory rec:{turn}` reads the same value.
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

use iotadb::memory::git_history;
use iotadb::memory::json_compat::{jarr, jbool, jnum, jobj, jstr, to_json};
use iotadb::memory::room::core::RoomStore;
use iotadb::memory::{FusionModel, MemoryRecord, MemoryStore, Weights};
use kleis::kvlog::Kvlog;
use wirefold::codec::msgpack;
use wirefold::codec::syntax::{Atom, SyntaxTerm};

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
        (
            "session".into(),
            SyntaxTerm::B(Atom::Num(session.to_string())),
        ),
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
    wirefold::hex::encode(msgpack::encode(&row_to_term(
        session, turn, source_id, text,
    )))
}

fn decode_value(hex: &str) -> Option<Row> {
    let bytes = wirefold::hex::decode(hex).ok()?;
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
        append_line(
            "rel",
            &format!("S\t{NS}:rec:{turn}#mentions\t{}\n", subjects.join(" ")),
        )?;
    }
    write_count(turn + 1)?;

    println!(
        "{}",
        to_json(&jobj(vec![
            ("ok", jbool(true)),
            ("id", jnum(turn)),
            ("count", jnum(turn + 1)),
            ("entities", jnum(mr.entities.len())),
            ("store", jstr(store_dir().display().to_string())),
        ]))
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
        println!(
            "{}",
            to_json(&jobj(vec![
                ("query", jstr(&query)),
                ("hits", jarr(vec![])),
                ("note", jstr("store empty")),
            ]))
        );
        return Ok(());
    }
    rows.sort_by_key(|(t, _)| *t);
    let ordered: Vec<Row> = rows.into_iter().map(|(_, r)| r).collect();

    let records = ordered
        .iter()
        .enumerate()
        .map(|(i, r)| {
            MemoryRecord::from_text(
                i,
                r.session,
                r.turn,
                r.source_id.clone(),
                false,
                r.text.clone(),
            )
        })
        .collect();
    let store = MemoryStore::from_records(records);
    let fusion = FusionModel::with_weights(Weights::hybrid_control());
    let vantage = ordered.len();
    let hits = store.search(
        &iotadb::memory::access::QueryContext::from_launch_env(),
        &query,
        vantage,
        k,
        &fusion,
    );
    let out = hits
        .iter()
        .map(|h| {
            jobj(vec![
                ("id", jnum(h.id)),
                ("score", jnum(h.score)),
                ("lexical", jnum(h.lexical)),
                ("semantic", jnum(h.semantic)),
                ("entity", jnum(h.entity)),
                ("temporal", jnum(h.temporal)),
                (
                    "text",
                    jstr(ordered.get(h.id).map(|r| r.text.as_str()).unwrap_or("")),
                ),
            ])
        })
        .collect();
    println!(
        "{}",
        to_json(&jobj(vec![("query", jstr(&query)), ("hits", jarr(out))]))
    );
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
        to_json(&jobj(vec![
            ("store", jstr(dir.display().to_string())),
            ("count", jnum(read_count())),
            ("memory_kvlog_bytes", jnum(mem_bytes)),
            ("rel_kvlog_bytes", jnum(rel_bytes)),
            (
                "backend",
                jstr("kleis iotadb .kvlog AOF (S/D lines) — O(1) append, iota db kv readable"),
            ),
        ]))
    );
    Ok(())
}

fn zoetrope_inventory() -> Result<String, String> {
    let output = std::process::Command::new("gateway")
        .args(["zoetrope", "--list"])
        .output()
        .map_err(|e| format!("gateway zoetrope --list: {e}; use --inventory FILE"))?;
    if !output.status.success() {
        return Err(format!(
            "gateway zoetrope --list: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| e.to_string())
}

fn cmd_history(args: &[String]) -> Result<(), String> {
    let action = args.first().map(String::as_str).unwrap_or("help");
    if matches!(action, "help" | "--help" | "-h") {
        println!("memfold history checkpoint [--session PROVIDER:ID]\nmemfold history attach COMMIT --session PROVIDER:ID\nmemfold history list | show COMMIT | search QUERY | source-search QUERY\nmemfold history why FILE LINE | explain FILE LINE | install-hook\nmemfold history handoff --from PROVIDER:SESSION --name NAME [--source REF] [--launch]\nmemfold history file-room COMMIT --room ROOM --repo-id ID\noptions: --repo PATH --inventory FILE --room-store DIR");
        return Ok(());
    }
    let mut repo = std::env::current_dir().map_err(|e| e.to_string())?;
    let mut inventory_file = std::env::var_os("PEREGRINE_SESSION_INVENTORY").map(PathBuf::from);
    let mut room = None;
    let mut repo_id = None;
    let mut room_store = None;
    let mut session = None;
    let mut fork_name = None;
    let mut source_ref = None;
    let mut fork_root = None;
    let mut fork_prompt = None;
    let mut launch_fork = false;
    let mut asserted = Vec::new();
    let mut positional = Vec::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" | "--inventory" | "--session" | "--room" | "--repo-id" | "--room-store"
            | "--from" | "--name" | "--source" | "--root" | "--prompt" => {
                let option = args[i].as_str();
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| format!("{option} needs a value"))?;
                match option {
                    "--repo" => repo = PathBuf::from(value),
                    "--inventory" => inventory_file = Some(PathBuf::from(value)),
                    "--session" => asserted.push(value.clone()),
                    "--room" => room = Some(value.clone()),
                    "--repo-id" => repo_id = Some(value.clone()),
                    "--room-store" => room_store = Some(PathBuf::from(value)),
                    "--from" => session = Some(value.clone()),
                    "--name" => fork_name = Some(value.clone()),
                    "--source" => source_ref = Some(value.clone()),
                    "--root" => fork_root = Some(PathBuf::from(value)),
                    "--prompt" => fork_prompt = Some(value.clone()),
                    _ => unreachable!(),
                }
            }
            "--launch" => launch_fork = true,
            value => positional.push(value.to_string()),
        }
        i += 1;
    }
    let inventory = || -> Result<String, String> {
        if let Some(file) = &inventory_file {
            if file.as_os_str() == "-" {
                let mut contents = String::new();
                std::io::stdin()
                    .read_to_string(&mut contents)
                    .map_err(|e| e.to_string())?;
                Ok(contents)
            } else {
                std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))
            }
        } else {
            zoetrope_inventory()
        }
    };
    let value = match action {
        "checkpoint" => to_json(&git_history::checkpoint(&repo, &inventory()?, &asserted)?),
        "attach" => to_json(&git_history::attach(&repo, positional.first().ok_or("attach needs COMMIT")?, &inventory()?, &asserted)?),
        "list" => to_json(&git_history::list(&repo)?),
        "show" => to_json(&git_history::read_checkpoint(&repo, positional.first().ok_or("show needs a commit")?)?),
        "search" => to_json(&git_history::search(&repo, &positional.join(" "))?),
        "source-search" => to_json(&git_history::search_source(&repo, &inventory()?, &positional.join(" "), 20)?),
        "why" => {
            let file = positional.first().ok_or("why needs FILE LINE")?;
            let line = positional.get(1).ok_or("why needs FILE LINE")?.parse::<u32>().map_err(|e| e.to_string())?;
            to_json(&git_history::why(&repo, file, line)?)
        }
        "explain" => {
            let file = positional.first().ok_or("explain needs FILE LINE")?;
            let line = positional.get(1).ok_or("explain needs FILE LINE")?.parse::<u32>().map_err(|e| e.to_string())?;
            to_json(&git_history::explain_line(&repo, file, line)?)
        }
        "install-hook" => {
            let executable = std::env::current_exe().map_err(|e| e.to_string())?;
            to_json(&jobj(vec![(
                "hook",
                jstr(git_history::install_post_commit_hook(&repo, &executable)?.display().to_string()),
            )]))
        }
        "handoff" => {
            let session = session.ok_or("handoff needs --from PROVIDER:SESSION")?;
            let name = fork_name.ok_or("handoff needs --name NAME")?;
            let mut command = std::process::Command::new("gateway");
            command.args([
                "zoetrope",
                "fork",
                "--from",
                session.as_str(),
                "--name",
                name.as_str(),
            ]);
            if let Some(source) = source_ref {
                command.args(["--source", source.as_str()]);
            }
            let root = fork_root.unwrap_or(git_history::repo_root(&repo).map_err(|e| e.to_string())?);
            command.arg("--root").arg(root);
            if launch_fork {
                command.arg("--launch");
            }
            if let Some(prompt) = fork_prompt {
                command.args(["--prompt", prompt.as_str()]);
            }
            let output = command.output().map_err(|e| format!("gateway zoetrope fork: {e}"))?;
            if !output.status.success() {
                return Err(format!("gateway zoetrope fork: {}", String::from_utf8_lossy(&output.stderr)));
            }
            print!("{}", String::from_utf8(output.stdout).map_err(|e| e.to_string())?);
            return Ok(());
        }
        "file-room" => {
            let checkpoint = git_history::read_checkpoint(&repo, positional.first().ok_or("file-room needs a commit")?)?;
            let room = room.ok_or("file-room needs --room ROOM")?;
            let repo_id = repo_id.ok_or("file-room needs --repo-id ID")?;
            let data_dir = room_store.unwrap_or_else(store_dir);
            let mut store = RoomStore::open(data_dir);
            let metadata = to_json(&checkpoint);
            let checkpoint_ref = format!("refs/memoryfold/checkpoints/{}", checkpoint.commit);
            let at = chrono::DateTime::parse_from_rfc3339(&checkpoint.created_at)
                .map_err(|e| e.to_string())?.timestamp().max(0) as u64;
            let drawer = iotadb::memory::checkpoint::file_git_checkpoint(
                &mut store, &room, &repo_id, &checkpoint_ref, &metadata, "", at
            ).map_err(|e| e.to_string())?;
            to_json(&jobj(vec![
                ("drawer", jstr(drawer.id)),
                ("commit", jstr(checkpoint.commit)),
                ("room", jstr(room)),
            ]))
        }
        _ => return Err("history commands: checkpoint, attach, list, show COMMIT, search QUERY, source-search QUERY, why FILE LINE, explain FILE LINE, handoff, install-hook, file-room COMMIT --room ROOM --repo-id ID; options: --repo PATH --inventory FILE --session PROVIDER:ID --room-store DIR".into()),
    };
    println!("{value}");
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
        "history" => cmd_history(rest),
        _ => {
            eprintln!(
                "memfold — local kleis(iotadb)/hashtrinity fused-retrieval memory (O(1) .kvlog append)\n  \
                 memfold add [--session N] [--source ID] \"text\"   (or stdin)\n  \
                 memfold retrieve \"query\" [--k N]\n  \
                 memfold stats\n  \
                 memfold history help"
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
    fn record_roundtrips_through_the_iotadb_aof_and_rel_graph() {
        let dir = std::env::temp_dir().join(format!("memfold_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("MEMORYFOLD_STORE", &dir);

        // O(1) append path: write a record + its entity relations as raw AOF lines.
        let text = "Cloudflare outage cascaded to the AWS edge";
        let value = encode_value(0, 0, None, text);
        append_line(NS, &format!("S\trec:0\t{value}\n")).unwrap();
        append_line(
            "rel",
            &format!("S\t{NS}:rec:0#mentions\tentity:Cloudflare entity:AWS\n"),
        )
        .unwrap();

        // The file is a real iotadb AOF (S-tab lines), readable by kleis::Kvlog (== reference-cli db kv).
        let aof = std::fs::read_to_string(dir.join("memory.kvlog")).unwrap();
        assert!(
            aof.starts_with("S\trec:0\t"),
            "AOF must be S\\t lines: {aof:?}"
        );

        let kv = Kvlog::open(dir.as_path(), NS).unwrap();
        let row = decode_value(kv.get("rec:0").unwrap()).unwrap();
        assert_eq!(
            row.text, text,
            "hashtrinity codec roundtrip through the kleis AOF"
        );

        // The spicedb/authzed graph face resolves.
        let rel = Kvlog::open(dir.as_path(), "rel").unwrap();
        assert!(kleis::rel::check(
            &rel,
            NS,
            "rec:0",
            "mentions",
            "entity:Cloudflare"
        ));
        assert!(!kleis::rel::check(
            &rel,
            NS,
            "rec:0",
            "mentions",
            "entity:Google"
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
