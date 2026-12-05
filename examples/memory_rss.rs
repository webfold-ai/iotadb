//! Item 192: the reproducible RSS harness behind the "telos-mcp RSS" row of `docs/MEMORY-192.md`.
//!
//! It starts a `telos-mcp` binary as a child over stdio, drives it with line-delimited JSON-RPC and reads the child's
//! `VmRSS` from `/proc/<pid>/status` at fixed stages. The records it writes are SYNTHETIC (`rsstest N alpha beta gamma
//! delta`, one per call), into the instance named by the URL, so point it at a THROWAWAY instance (an ephemeral data
//! directory), never at the production memory table: it writes `records` documents and forgets none.
//!
//! ```text
//! cargo run --release --example memory_rss -- <telos-mcp binary> <http://127.0.0.1:PORT> <key file> [records=10000] [recalls=200]
//! ```
//!
//! Stages printed, one JSON line each: `initialized`, `tools_list`, then `records_1000` (and `records_<records>`), then
//! `recalls_<recalls>` (limit 20). The child gets `IOTADB_MEMORY_URL` and `IOTADB_MEMORY_KEY_FILE` (the key file is a path
//! only; this program never opens it). Re-run with the same arguments on a fresh instance to reproduce.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};

fn rss_kb(child: &Child) -> u64 {
    std::fs::read_to_string(format!("/proc/{}/status", child.id()))
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let [bin, url, key, rest @ ..] = a.as_slice() else {
        eprintln!("usage: memory_rss <telos-mcp binary> <url> <key file> [records] [recalls]");
        std::process::exit(2);
    };
    let records: usize = rest.first().and_then(|s| s.parse().ok()).unwrap_or(10_000);
    let recalls: usize = rest.get(1).and_then(|s| s.parse().ok()).unwrap_or(200);
    let mut child = Command::new(bin)
        .env("IOTADB_MEMORY_URL", url)
        .env("IOTADB_MEMORY_KEY_FILE", key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start telos-mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut id = 0u64;
    let mut call = |stdin: &mut std::process::ChildStdin, method: &str, params: Value| -> Value {
        id += 1;
        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        out.read_line(&mut line).expect("reply");
        serde_json::from_str(&line).unwrap_or(Value::Null)
    };
    let stage = |name: &str, child: &Child| {
        println!("{}", json!({"stage": name, "vmrss_kb": rss_kb(child)}))
    };

    call(
        &mut stdin,
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "memory_rss", "version": "0"}}),
    );
    stage("initialized", &child);
    call(&mut stdin, "tools/list", json!({}));
    stage("tools_list", &child);
    let mut failed = 0usize;
    for n in 1..=records {
        let r = call(
            &mut stdin,
            "tools/call",
            json!({"name": "memory_record", "arguments": {"text": format!("rsstest {n} alpha beta gamma delta"), "scope": "rsstest", "source": "memory_rss"}}),
        );
        if r["result"]["isError"].as_bool().unwrap_or(false) || r["result"].is_null() {
            failed += 1;
        }
        if n == 1000 || n == records {
            stage(&format!("records_{n}"), &child);
        }
    }
    for _ in 0..recalls {
        call(
            &mut stdin,
            "tools/call",
            json!({"name": "memory_recall", "arguments": {"query": "rsstest alpha beta", "scope": "rsstest", "limit": 20}}),
        );
    }
    stage(&format!("recalls_{recalls}"), &child);
    println!(
        "{}",
        json!({"records_written": records - failed, "record_calls_failed": failed, "synthetic": true})
    );
    drop(stdin);
    let _ = child.wait();
}
