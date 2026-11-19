//! `trace_sink` numbers — SYNTHETIC data, `#[ignore]`d; run with
//! `cargo test --release --test trace_sink_bench -- --ignored --nocapture`.
//!
//! The old sink did not compile, so there is no "before" for it. The baseline is the same payload
//! committed WITHOUT the index (`commit_indexed(.., &[])`) and the same questions answered by
//! decoding every node (`resolve_tracenode` over the session, then filtering) instead of reading
//! the `Lex` / `Time` segments. Quality = the index answer is set-equal to the decode-everything
//! answer (asserted on every run, every query).
//!
//! Three runs per size; mean and min–max are printed. Box timings, not a public benchmark.

use std::path::{Path, PathBuf};
use std::time::Instant;

use iotadb::trace_sink::{tracenode_ref, TraceField, TraceNodeRecord};
use iotadb::{load_from_dir, seal_to_dir, Lorelake};

const CHUNK: (usize, usize, usize) = (64, 256, 1024);
const RUNS: usize = 3;
const KINDS: [&str; 6] = [
    "intent",
    "action",
    "observation",
    "hypothesis",
    "decision",
    "lesson",
];
const ACTORS: [&str; 4] = ["user", "agent", "tool", "system"];
const STATUSES: [&str; 4] = ["active", "verified", "stale", "disproved"];

/// Deterministic synthetic node `i`: ~230 B of content, a 10-wide time range at `i * 10`.
fn synth(i: usize) -> TraceNodeRecord {
    TraceNodeRecord {
        id: format!("n{i:07}"),
        kind: KINDS[i % KINDS.len()].into(),
        content: format!("{i:07}-").repeat(32),
        session_id: "bench".into(),
        parent_id: (i > 0).then(|| format!("n{:07}", i - 1)),
        temporal_range: (i as i64 * 10, i as i64 * 10 + 9),
        source_refs: vec![],
        actor: ACTORS[(i / 3) % ACTORS.len()].into(),
        status: STATUSES[(i / 7) % STATUSES.len()].into(),
        confidence: "asserted".into(),
        tool_name: None,
        tool_call_id: None,
        branch_scope: None,
        causal_links: vec![],
        artifact_links: vec![],
        provenance_hash: format!("{i:016x}"),
    }
}

fn dir(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("g13-trace-bench-{name}"));
    if p.exists() {
        std::fs::remove_dir_all(&p).expect("clear own scratch dir");
    }
    std::fs::create_dir_all(&p).expect("create own scratch dir");
    p
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn stats(v: &[f64]) -> String {
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    let min = v.iter().copied().fold(f64::INFINITY, f64::min);
    let max = v.iter().copied().fold(0.0, f64::max);
    format!("{mean:>10.2} ({min:.2}–{max:.2})")
}

/// Decode every node and filter — the baseline for a typed query.
fn scan_where(lake: &Lorelake, field: TraceField, value: &str) -> Vec<String> {
    let mut out: Vec<String> = lake
        .list_tracenode_ids("bench")
        .into_iter()
        .filter(|id| {
            let n = lake
                .resolve_tracenode("bench", id)
                .expect("listed node resolves");
            let have = match field {
                TraceField::Kind => &n.kind,
                TraceField::Actor => &n.actor,
                TraceField::Status => &n.status,
                TraceField::Confidence => &n.confidence,
            };
            have == value
        })
        .collect();
    out.sort();
    out
}

fn scan_window(lake: &Lorelake, from: u64, to: u64) -> Vec<String> {
    let mut out: Vec<String> = lake
        .list_tracenode_ids("bench")
        .into_iter()
        .filter(|id| {
            let (s, e) = lake
                .resolve_tracenode("bench", id)
                .expect("listed node resolves")
                .temporal_range;
            (s as u64) <= to && (e as u64) >= from
        })
        .collect();
    out.sort();
    out
}

#[test]
#[ignore = "benchmark: run with --release -- --ignored --nocapture"]
fn trace_sink_numbers() {
    println!("\nSYNTHETIC data; {RUNS} runs per size; ms unless noted; mean (min–max)");
    println!(
        "baseline = same payload committed with no index / queries answered by decoding every node"
    );
    for &n in &[1_000usize, 10_000] {
        let nodes: Vec<TraceNodeRecord> = (0..n).map(synth).collect();
        let (mut c_idx, mut c_base, mut open_idx, mut open_base) = (vec![], vec![], vec![], vec![]);
        let (mut q_idx, mut q_scan, mut w_idx, mut w_scan) = (vec![], vec![], vec![], vec![]);

        for run in 0..RUNS {
            // commit throughput: indexed (real) vs unindexed (baseline)
            let t = Instant::now();
            let mut lake = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
            for node in &nodes {
                lake.commit_tracenode(node).unwrap();
            }
            c_idx.push(ms(t));

            let t = Instant::now();
            let mut base = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
            for node in &nodes {
                base.commit_indexed(
                    &tracenode_ref(&node.session_id, &node.id),
                    &node.to_bytes(),
                    &[],
                );
            }
            c_base.push(ms(t));

            // open(): seal then reload (reload is what a restart pays); baseline lake has no index to load
            let (d, db) = (
                dir(&format!("idx-{n}-{run}")),
                dir(&format!("base-{n}-{run}")),
            );
            seal_to_dir(&lake, &d).unwrap();
            seal_to_dir(&base, &db).unwrap();
            drop((lake, base));
            let t = Instant::now();
            let lake = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &d)
                .unwrap()
                .unwrap();
            open_idx.push(ms(t));
            let t = Instant::now();
            let base = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &db)
                .unwrap()
                .unwrap();
            open_base.push(ms(t));

            // Quality for the commit and reload rows (untimed): after the reload, every node
            // resolves to a record equal to the one committed, on both the indexed and the
            // unindexed lake.
            for node in &nodes {
                assert_eq!(
                    lake.resolve_tracenode("bench", &node.id).as_ref(),
                    Some(node),
                    "QUALITY: indexed lake lost or changed {}",
                    node.id
                );
                assert_eq!(
                    base.resolve_tracenode("bench", &node.id).as_ref(),
                    Some(node),
                    "QUALITY: baseline lake lost or changed {}",
                    node.id
                );
            }

            // typed query: kind=action + status=verified, index vs decode-everything. Quality: set-equal.
            let t = Instant::now();
            let by_kind = lake.tracenode_ids_where("bench", TraceField::Kind, "action");
            let by_status = lake.tracenode_ids_where("bench", TraceField::Status, "verified");
            q_idx.push(ms(t));
            let t = Instant::now();
            let scan_kind = scan_where(&lake, TraceField::Kind, "action");
            let scan_status = scan_where(&lake, TraceField::Status, "verified");
            q_scan.push(ms(t));
            assert_eq!(
                by_kind, scan_kind,
                "QUALITY: index and scan disagree on kind"
            );
            assert_eq!(
                by_status, scan_status,
                "QUALITY: index and scan disagree on status"
            );

            // time window: ~1% of the range
            let (from, to) = (n as u64 * 4, n as u64 * 4 + n as u64 / 10);
            let t = Instant::now();
            let w = lake.tracenode_ids_in_window("bench", from, to);
            w_idx.push(ms(t));
            let t = Instant::now();
            let ws = scan_window(&lake, from, to);
            w_scan.push(ms(t));
            assert_eq!(w, ws, "QUALITY: TOC prune and scan disagree on the window");
            assert!(!w.is_empty() && w.len() < n, "the window is selective");
        }
        let rate = |v: &[f64]| n as f64 / (v.iter().sum::<f64>() / v.len() as f64 / 1000.0);
        println!("\nn = {n}");
        println!(
            "  commit total  indexed {}   baseline(no index) {}",
            stats(&c_idx),
            stats(&c_base)
        );
        println!(
            "  commit rate   indexed {:>10.0} rec/s   baseline {:>10.0} rec/s",
            rate(&c_idx),
            rate(&c_base)
        );
        println!(
            "  open (reload) indexed {}   baseline {}",
            stats(&open_idx),
            stats(&open_base)
        );
        println!(
            "  2 typed queries  index {}   decode-all scan {}",
            stats(&q_idx),
            stats(&q_scan)
        );
        println!(
            "  1 time window    TOC   {}   decode-all scan {}",
            stats(&w_idx),
            stats(&w_scan)
        );
        println!(
            "  quality: all {n} nodes resolve equal after reload (indexed and baseline lakes), and index == scan on every query, every run (asserted)"
        );
    }
}
