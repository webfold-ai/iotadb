//! Count-baseline link prediction on real timestamped triples taken from git history.
//!
//! Two graphs, both extracted by calling the `git` CLI (no libgit, no scripting language):
//!
//! * `deps`    : `(crate, depends_on, dependency)` and `(crate, dev_depends_on, dependency)`, one triple per dependency
//!               a `Cargo.toml` gains in a commit (all dependencies of a manifest at its first commit count as added then),
//!               time = commit time. Dependency names come from a small hand parser for the `[dependencies]`-style tables.
//! * `authors` : `(author, edited, path)`, one triple per file a commit touches, time = commit time.
//!
//! Evaluation uses `iotadb::memory::claims`: the existing `evaluate` (every test triple, novel subset) and the first-seen
//! protocol `evaluate_protocol` / `evaluate_windows`, at frozen cutoffs.
//!
//! ```text
//! cargo run --release --example link_eval_git -- deps    REPO... [--cutoff-frac 0.5,0.7,0.85] [--cutoff 2026-01-01] \
//!                                                         [--ks 1,5,10] [--window-days 30] [--windows 3] [--dump FILE]
//! cargo run --release --example link_eval_git -- authors REPO... (same flags)
//! ```

use iotadb::memory::claims::{
    evaluate, evaluate_protocol, evaluate_windows, Arm, ProtoEval, Triple,
};
use std::process::Command;
use wirefold::Table;

fn git(repo: &str, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

// ── Cargo.toml hand parser ───────────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Normal,
    Dev,
}

/// `(crate name, [(relation, dependency)])` of one manifest. `None` when it has no `[package] name`
/// (a pure workspace root).
fn parse_manifest(text: &str) -> Option<(String, Vec<(&'static str, String)>)> {
    let mut name: Option<String> = None;
    let mut deps: Vec<(&'static str, String)> = Vec::new();
    // current section: None = ignore, Some(None) = package, Some(Some(kind)) = a dependency table
    let mut in_package = false;
    let mut dep_table: Option<Kind> = None;
    let mut depth: i32 = 0;
    for raw in text.lines() {
        let line = strip_comment(raw).trim().to_string();
        if depth > 0 {
            depth += bracket_delta(&line);
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_package = false;
            dep_table = None;
            let h = line
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .replace('"', "");
            if line.starts_with("[[") {
                continue;
            }
            if h == "package" {
                in_package = true;
            } else if let Some((kind, dep)) = classify_header(&h) {
                match dep {
                    Some(d) => deps.push((rel(kind), d)),
                    None => dep_table = Some(kind),
                }
            }
            continue;
        }
        let key_end = line
            .find(|c: char| c == '=' || c == '.' || c.is_whitespace())
            .unwrap_or(line.len());
        let key = line[..key_end].trim_matches('"').to_string();
        if in_package && key == "name" && name.is_none() {
            if let Some(v) = string_value(&line) {
                name = Some(v);
            }
        } else if let Some(kind) = dep_table {
            if !key.is_empty() {
                deps.push((rel(kind), key));
            }
        }
        depth = bracket_delta(&line);
        if depth < 0 {
            depth = 0;
        }
    }
    name.map(|n| (n, deps))
}

fn rel(k: Kind) -> &'static str {
    match k {
        Kind::Normal => "depends_on",
        Kind::Dev => "dev_depends_on",
    }
}

/// `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`, `[target.X.dependencies]` give `(kind, None)`;
/// `[dependencies.foo]` and friends give `(kind, Some("foo"))`; `[workspace.*]` and everything else give `None`.
fn classify_header(h: &str) -> Option<(Kind, Option<String>)> {
    if h.starts_with("workspace") {
        return None;
    }
    for (tag, kind) in [
        ("dev-dependencies", Kind::Dev),
        ("build-dependencies", Kind::Normal),
        ("dependencies", Kind::Normal),
    ] {
        if h == tag || h.ends_with(&format!(".{tag}")) {
            return Some((kind, None));
        }
        let pat = format!("{tag}.");
        if let Some(p) = h.find(&pat) {
            if p == 0 || h.as_bytes()[p - 1] == b'.' {
                let dep = h[p + pat.len()..].to_string();
                if !dep.is_empty() {
                    return Some((kind, Some(dep)));
                }
            }
        }
    }
    None
}

fn strip_comment(s: &str) -> &str {
    let mut in_str = false;
    for (i, c) in s.char_indices() {
        match c {
            '"' => in_str = !in_str,
            '#' if !in_str => return &s[..i],
            _ => {}
        }
    }
    s
}

/// Net change in `{`/`[` nesting on a line, outside double-quoted strings.
fn bracket_delta(s: &str) -> i32 {
    let (mut d, mut in_str) = (0, false);
    for c in s.chars() {
        match c {
            '"' => in_str = !in_str,
            '{' | '[' if !in_str => d += 1,
            '}' | ']' if !in_str => d -= 1,
            _ => {}
        }
    }
    d
}

fn string_value(line: &str) -> Option<String> {
    let rest = &line[line.find('=')? + 1..];
    let a = rest.find('"')?;
    let b = rest[a + 1..].find('"')?;
    Some(rest[a + 1..a + 1 + b].to_string())
}

// ── extraction ───────────────────────────────────────────────────────────────────────────────────────────────────

fn manifest_edges(text: &str) -> Vec<Triple> {
    match parse_manifest(text) {
        Some((krate, deps)) => deps
            .into_iter()
            .map(|(r, d)| Triple {
                subject: krate.clone(),
                relation: r.to_string(),
                object: d,
                time: 0,
            })
            .collect(),
        None => Vec::new(),
    }
}

fn extract_deps(repo: &str) -> Vec<Triple> {
    let Some(log) = git(
        repo,
        &[
            "log",
            "--reverse",
            "--no-renames",
            "--format=%x01%H %ct",
            "--name-only",
            "--",
            "*Cargo.toml",
        ],
    ) else {
        eprintln!("{repo}: git log failed");
        return Vec::new();
    };
    let mut out = Vec::new();
    let (mut commit, mut ct) = (String::new(), 0u64);
    let mut n_files = 0usize;
    for line in log.lines() {
        if let Some(h) = line.strip_prefix('\u{1}') {
            let mut it = h.split_whitespace();
            commit = it.next().unwrap_or("").to_string();
            ct = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
            continue;
        }
        let path = line.trim();
        if path.is_empty() || !(path == "Cargo.toml" || path.ends_with("/Cargo.toml")) {
            continue;
        }
        let Some(new) = git(repo, &["show", &format!("{commit}:{path}")]) else {
            continue;
        };
        let old = git(repo, &["show", &format!("{commit}^:{path}")]).unwrap_or_default();
        n_files += 1;
        let mut before: Table<(String, String, String), bool> = Table::new();
        for e in manifest_edges(&old) {
            before.put((e.subject, e.relation, e.object), true);
        }
        for mut e in manifest_edges(&new) {
            if before
                .get(&(e.subject.clone(), e.relation.clone(), e.object.clone()))
                .is_none()
            {
                e.time = ct;
                out.push(e);
            }
        }
    }
    eprintln!(
        "{repo}: {n_files} manifest versions, {} dependency additions",
        out.len()
    );
    out
}

fn extract_authors(repo: &str) -> Vec<Triple> {
    let Some(log) = git(
        repo,
        &[
            "log",
            "--reverse",
            "--no-renames",
            "--format=%x01%an%x1f%ct",
            "--name-only",
        ],
    ) else {
        eprintln!("{repo}: git log failed");
        return Vec::new();
    };
    let mut out = Vec::new();
    let (mut author, mut ct) = (String::new(), 0u64);
    for line in log.lines() {
        if let Some(h) = line.strip_prefix('\u{1}') {
            let (a, t) = h.split_once('\u{1f}').unwrap_or((h, "0"));
            author = a.to_string();
            ct = t.trim().parse().unwrap_or(0);
            continue;
        }
        let path = line.trim();
        if !path.is_empty() {
            out.push(Triple {
                subject: author.clone(),
                relation: "edited".into(),
                object: path.to_string(),
                time: ct,
            });
        }
    }
    eprintln!("{repo}: {} author-touches-file triples", out.len());
    out
}

// ── dates ────────────────────────────────────────────────────────────────────────────────────────────────────────

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn date(t: u64) -> String {
    let (y, m, d) = civil_from_days((t / 86_400) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

fn parse_date(s: &str) -> Option<u64> {
    let mut it = s.split('-');
    let (y, m, d): (i64, i64, i64) = (
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
        it.next()?.parse().ok()?,
    );
    u64::try_from(days_from_civil(y, m, d) * 86_400).ok()
}

// ── reporting ────────────────────────────────────────────────────────────────────────────────────────────────────

fn pct(a: usize, b: usize) -> String {
    if b == 0 {
        "n/a".into()
    } else {
        format!("{:.1}%", 100.0 * a as f64 / b as f64)
    }
}

fn arm_line(name: &str, a: &Arm, n: usize, ks: &[usize]) -> String {
    let mut s = format!("  {name:<28}");
    for (i, k) in ks.iter().enumerate() {
        s += &format!(
            " hit@{k}={:>6} (macro {:>5.1}%)",
            pct(a.hits[i], n),
            100.0 * a.macro_recall[i]
        );
    }
    s
}

fn report_protocol(label: &str, e: &ProtoEval, ks: &[usize]) {
    println!(
        "{label}: train={} first-seen positives={} relations={}",
        e.train, e.positives, e.relations
    );
    println!(
        "{}",
        arm_line("subject-aware counts", &e.subj, e.positives, ks)
    );
    println!(
        "{}",
        arm_line("relation popularity (filtered)", &e.pop, e.positives, ks)
    );
    println!(
        "{}",
        arm_line("CN then PA (filtered)", &e.cnpa, e.positives, ks)
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: link_eval_git (deps|authors) REPO... [--cutoff-frac a,b] [--cutoff YYYY-MM-DD] [--ks 1,5,10] [--window-days N] [--windows N] [--dump FILE]");
        std::process::exit(2);
    }
    let mode = args[0].clone();
    let (mut repos, mut fracs, mut dates, mut ks) = (
        Vec::new(),
        Vec::<f64>::new(),
        Vec::<u64>::new(),
        vec![1usize, 5, 10],
    );
    let (mut wdays, mut nwin, mut dump) = (30u64, 3usize, None::<String>);
    let mut i = 1;
    while i < args.len() {
        let next = |i: usize| args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--cutoff-frac" => {
                fracs = next(i).split(',').filter_map(|x| x.parse().ok()).collect();
                i += 1;
            }
            "--cutoff" => {
                dates.extend(next(i).split(',').filter_map(parse_date));
                i += 1;
            }
            "--ks" => {
                ks = next(i).split(',').filter_map(|x| x.parse().ok()).collect();
                i += 1;
            }
            "--window-days" => {
                wdays = next(i).parse().unwrap_or(30);
                i += 1;
            }
            "--windows" => {
                nwin = next(i).parse().unwrap_or(3);
                i += 1;
            }
            "--dump" => {
                dump = Some(next(i));
                i += 1;
            }
            r => repos.push(r.to_string()),
        }
        i += 1;
    }
    let mut triples: Vec<Triple> = Vec::new();
    for r in &repos {
        triples.extend(match mode.as_str() {
            "deps" => extract_deps(r),
            "authors" => extract_authors(r),
            m => {
                eprintln!("unknown mode {m}");
                std::process::exit(2);
            }
        });
    }
    triples.sort_by(|a, b| a.time.cmp(&b.time));
    if triples.is_empty() {
        eprintln!("no triples");
        std::process::exit(1);
    }
    if let Some(p) = &dump {
        let mut s = String::new();
        for t in &triples {
            s += &format!("{}\t{}\t{}\t{}\n", t.time, t.subject, t.relation, t.object);
        }
        std::fs::write(p, s).expect("dump");
    }
    let (t0, t1) = (triples[0].time, triples[triples.len() - 1].time);
    let mut uniq: Table<(String, String, String), bool> = Table::new();
    let mut subj: Table<String, bool> = Table::new();
    let mut objs: Table<String, bool> = Table::new();
    for t in &triples {
        uniq.put(
            (t.subject.clone(), t.relation.clone(), t.object.clone()),
            true,
        );
        subj.put(t.subject.clone(), true);
        objs.put(t.object.clone(), true);
    }
    println!(
        "mode={mode} repos={} triples={} unique={} subjects={} objects={} span={}..{}",
        repos.len(),
        triples.len(),
        uniq.len(),
        subj.len(),
        objs.len(),
        date(t0),
        date(t1)
    );
    let mut cutoffs = dates;
    for f in &fracs {
        // the time at which fraction `f` of the triples (by count) has been observed
        let at = ((triples.len() as f64 * f) as usize).min(triples.len() - 1);
        cutoffs.push(triples[at].time);
    }
    if cutoffs.is_empty() {
        for f in [0.5, 0.7, 0.85] {
            cutoffs
                .push(triples[((triples.len() as f64 * f) as usize).min(triples.len() - 1)].time);
        }
    }
    for c in cutoffs {
        println!("\n== cutoff {} (epoch {c}) ==", date(c));
        println!("existing evaluate (train: time < cutoff, test: every triple at or after it)");
        for &k in &ks {
            let e = evaluate(&triples, c, k);
            println!(
                "  k={k:<3} n_train={} n_test={} n_novel={} | all: model {} baseline {} | novel: model {} baseline {}",
                e.train,
                e.test,
                e.novel,
                pct(e.hit_model, e.test),
                pct(e.hit_baseline, e.test),
                pct(e.hit_model_novel, e.novel),
                pct(e.hit_baseline_novel, e.novel),
            );
        }
        println!("first-seen protocol (train: time <= cutoff, positives: unique triples first observed after it)");
        let e = evaluate_protocol(&triples, c, u64::MAX, &ks);
        report_protocol("  open window", &e, &ks);
        let ws = evaluate_windows(&triples, c, wdays * 86_400, nwin, &ks);
        for (j, w) in ws.iter().enumerate() {
            let lo = c + j as u64 * wdays * 86_400;
            report_protocol(
                &format!(
                    "  window {} ({}..{}]",
                    j + 1,
                    date(lo),
                    date(lo + wdays * 86_400)
                ),
                w,
                &ks,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parser_reads_tables_inline_tables_and_continuations() {
        let toml = r#"
[package]
name = "demo" # a comment with = and "quotes"
version = "0.1.0"

[dependencies]
serde = { version = "1", features = [
    "derive",
] }
tokio = "1"
hashtrinity = { git = "https://x/y", rev = "abc", default-features = false }
local.workspace = true

[dev-dependencies]
tempfile = "3"

[build-dependencies]
cc = "1"

[target.'cfg(unix)'.dependencies]
libc = "0.2"

[dependencies.regex]
version = "1"

[workspace.dependencies]
not-a-dep = "1"

[features]
default = ["serde"]

[[bin]]
name = "tool"
"#;
        let (name, deps) = parse_manifest(toml).unwrap();
        assert_eq!(name, "demo");
        let has = |r: &str, d: &str| deps.iter().any(|(rr, dd)| *rr == r && dd == d);
        for d in [
            "serde",
            "tokio",
            "hashtrinity",
            "local",
            "cc",
            "libc",
            "regex",
        ] {
            assert!(has("depends_on", d), "{d} {deps:?}");
        }
        assert!(has("dev_depends_on", "tempfile"));
        assert!(!deps
            .iter()
            .any(|(_, d)| d == "not-a-dep" || d == "derive" || d == "default" || d == "tool"));
        assert_eq!(deps.len(), 8, "{deps:?}");
        assert!(parse_manifest("[workspace]\nmembers = [\"a\"]\n").is_none());
    }

    #[test]
    fn dates_round_trip() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(date(parse_date("2026-10-24").unwrap()), "2026-10-24");
        assert_eq!(date(parse_date("2024-02-29").unwrap()), "2024-02-29");
    }
}
