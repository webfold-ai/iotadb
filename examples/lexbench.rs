//! # `lexbench` — the in-process BM25 benchmark for `sangdb::lex_bm25`
//!
//! Reads a JSON-Lines corpus (one `{id, text, ...}` per line) on stdin, builds ONE `LXS3` segment
//! over the whole thing, then runs the queries in `queries.txt` against it in-process. The
//! queries file has one JSON-Lines `{"query": ..., "tags": [...]}` per line, exactly as the
//! `search-benchmark-game` lane serves it. Output: JSON to stdout, two tables — index bytes +
//! per-query latency percentiles for `COUNT`, `TOP_10`, `TOP_100`.
//!
//! Mapping of the `+a +b` / `a b` / `"a b"` / `+a -b` syntax to `Intersection` / `Union` /
//! `Unsupported` is a verbatim port of the `tantivy-0.26` engine in
//! `g2a-run/lanes/search-benchmark-game/engines/tantivy-0.26/src/bin/do_query.rs`: the
//! `QueryParser` Tantivy ships with turns `+word` into MUST (which we call `Intersection`),
//! `word` into SHOULD (which we call `Union`), `"..."` into Phrase (which we reject with
//! `Unsupported`), and `-word` into MUST_NOT (which we also reject with `Unsupported`). One
//! mapping, both engines — the lane's harness already speaks it.
//!
//! ## What this binary is and is not
//!
//! * It is an IN-PROCESS microbenchmark over ONE index in memory. The lane's vendored Tantivy
//!   and Lucene engines are SEPARATE PROCESSES, talking over a pipe (`make serve` → stdin/stdout
//!   round trip). Numbers from this binary are not directly comparable to numbers from the
//!   vendored engines' `results.json`; the brief calls this out.
//! * The corpus is the same 100,000-article slice the lane measured Tantivy and Lucene on. The
//!   size is not "web scale" by the brief's own admission.
//! * The output JSON is the only thing this binary writes to stdout. The structured report
//!   (size + latency table) is intended to be pasted into a PR description.

use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::time::Instant;

use sangdb::lex_bm25::{Bm25Index, Bm25Searcher, LexBm25Segment, SearchMode, SearchOutput, TopK};

/// A single query parsed from the lane's `queries.txt`. `mode` is what the lane's tantivy engine
/// does for the same tags; `phrase_or_negated` is what makes the call return `Unsupported`.
#[derive(Debug)]
struct ParsedQuery {
    raw: String,
    terms: Vec<String>,
    mode: SearchMode,
    phrase_or_negated: bool,
}

/// Parse a single query line. The syntax matches what `do_query.rs` (tantivy) accepts:
///   `+a +b`      → MUST a AND MUST b → Intersection (and the `intersection` tag)
///   `a b`        → SHOULD a OR SHOULD b → Union (and the `union` tag)
///   `"a b"`      → Phrase → Unsupported
///   `+a -b`      → MUST a AND NOT b → Unsupported
fn parse_query(line: &str) -> ParsedQuery {
    let raw = line.trim().to_string();
    // Reject early on `"` (phrase) and `-` (negation) — both are unsupported.
    if raw.contains('"') {
        return ParsedQuery {
            raw,
            terms: vec![],
            mode: SearchMode::Union,
            phrase_or_negated: true,
        };
    }
    if raw.contains('-') {
        return ParsedQuery {
            raw,
            terms: vec![],
            mode: SearchMode::Union,
            phrase_or_negated: true,
        };
    }
    let mut terms: Vec<String> = Vec::new();
    let mut intersection = false;
    for tok in raw.split_whitespace() {
        if let Some(stripped) = tok.strip_prefix('+') {
            intersection = true;
            if !stripped.is_empty() {
                terms.push(stripped.to_lowercase());
            }
        } else {
            terms.push(tok.to_lowercase());
        }
    }
    let mode = if intersection {
        SearchMode::Intersection
    } else {
        SearchMode::Union
    };
    ParsedQuery {
        raw,
        terms,
        mode,
        phrase_or_negated: false,
    }
}

fn parse_doc(line: &str, out: &mut Vec<(u64, String)>) {
    // The lane's corpus has the shape `{"id": "...", "text": "...", "sort_field": N}` per line.
    // We use `sort_field` as the doc id (it's a u64) and `text` as the body.
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    // Naive JSON extraction. We avoid a JSON crate so this binary stays dependency-free at the
    // Cargo.toml level (the only dep is `sangdb`).
    let id = match extract_u64_field(line, "sort_field") {
        Some(v) => v,
        None => match extract_u64_field(line, "id") {
            // Fall back to hashing the id string into a u64. The lane's tantivy index uses the
            // `id` STRING as a stored field, so the doc id in tantivy is not a u64 — but for our
            // BM25 index the doc id is opaque, so a stable hash of the string works.
            Some(v) => v,
            None => {
                let s = match extract_str_field(line, "id") {
                    Some(s) => s,
                    None => return,
                };
                stable_hash_str(&s)
            }
        },
    };
    let text = match extract_str_field(line, "text") {
        Some(s) => s,
        None => return,
    };
    out.push((id, text));
}

fn extract_str_field<'a>(line: &'a str, key: &str) -> Option<String> {
    let needle = format!("\"{}\":", key);
    let idx = line.find(&needle)?;
    let after = &line[idx + needle.len()..];
    let after = after.trim_start();
    if !after.starts_with('"') {
        return None;
    }
    let after = &after[1..];
    let mut out = String::new();
    let mut esc = false;
    for c in after.chars() {
        if esc {
            out.push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == '"' {
            return Some(out);
        } else {
            out.push(c);
        }
    }
    None
}

fn extract_u64_field(line: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{}\":", key);
    let idx = line.find(&needle)?;
    let after = &line[idx + needle.len()..].trim_start();
    // Must start with a digit, optionally preceded by `-` (we treat negatives as out of range).
    if !after.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let mut end = 0;
    for c in after.chars() {
        if c.is_ascii_digit() {
            end += c.len_utf8();
        } else {
            break;
        }
    }
    after[..end].parse().ok()
}

fn stable_hash_str(s: &str) -> u64 {
    // FNV-1a, 64-bit. Cheap and stable; doc id is opaque to BM25.
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[derive(Default)]
struct LatencyStats {
    /// Sorted ascending per-query durations (in microseconds).
    sorted: Vec<u64>,
    /// Number of queries that returned `Unsupported` (phrase or negated).
    unsupported: usize,
    /// Number of queries that returned successfully.
    supported: usize,
}

impl LatencyStats {
    fn record(&mut self, duration_us: u64) {
        let pos = self
            .sorted
            .binary_search(&duration_us)
            .unwrap_or_else(|p| p);
        self.sorted.insert(pos, duration_us);
    }
    fn percentiles(&self) -> (u64, u64, u64) {
        if self.sorted.is_empty() {
            return (0, 0, 0);
        }
        let p = |q: f64| -> u64 {
            self.sorted
                [((self.sorted.len() as f64 * q).floor() as usize).min(self.sorted.len() - 1)]
        };
        (p(0.50), p(0.90), p(0.99))
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: lexbench <corpus.jsonl> <queries.txt>");
        std::process::exit(2);
    }
    let corpus_path = &args[1];
    let queries_path = &args[2];

    // ── build the index over the corpus ───────────────────────────────────────────────────
    let t_build_start = Instant::now();
    let corpus_file = std::fs::File::open(corpus_path).expect("open corpus");
    let mut docs: Vec<(u64, String)> = Vec::new();
    let load_la = read_loadavg();
    for line in io::BufReader::new(corpus_file).lines() {
        let line = line.expect("read corpus line");
        parse_doc(&line, &mut docs);
    }
    eprintln!("[lexbench] loaded {} docs", docs.len());
    let idx = Bm25Index::build(docs.iter().map(|(id, t)| (*id, t.as_str())));
    let seg_bytes = idx.segment_bytes();
    let t_build = t_build_start.elapsed();
    let seg = LexBm25Segment::open(&seg_bytes).expect("LXS3 round trip");
    let searcher = Bm25Searcher::new(vec![seg]);

    // ── read the queries ──────────────────────────────────────────────────────────────────
    let q_file = std::fs::File::open(queries_path).expect("open queries");
    let queries: Vec<ParsedQuery> = io::BufReader::new(q_file)
        .lines()
        .map(|l| l.expect("read query line"))
        .map(|l| {
            // The lane's queries file is `{"query": "the", "tags": [...]}` per line. The query
            // string is what we parse; the tags are kept for output (so a PR can show which
            // queries landed in which command).
            let json: serde_json_lite::Value =
                serde_json_lite::parse(&l).unwrap_or(serde_json_lite::Value::Null);
            // The lane's queries file is `{"query": "the", "tags": [...]}` per line. Extract the
            // "query" field; if it's missing, fall back to the whole line so a malformed input
            // does not crash the benchmark.
            let raw = if let serde_json_lite::Value::Obj(m) = &json {
                m.get("query")
                    .and_then(|v| {
                        if let serde_json_lite::Value::Str(s) = v {
                            Some(s.clone())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| l.clone())
            } else {
                l.clone()
            };
            parse_query(&raw)
        })
        .collect();
    eprintln!("[lexbench] {} queries", queries.len());

    // ── per-command latency, BEST-OF-10 (matches the lane's `NUM_ITER=10`) ────────────────
    const NUM_ITER: usize = 10;
    let commands: [(&str, TopK); 3] = [
        ("COUNT", TopK::Count),
        ("TOP_10", TopK::Hits(10)),
        ("TOP_100", TopK::Hits(100)),
    ];
    let mut table = serde_json_lite::Map::new();
    table.insert(
        "corpus".into(),
        serde_json_lite::Value::Str(corpus_path.clone()),
    );
    table.insert(
        "queries".into(),
        serde_json_lite::Value::Str(queries_path.clone()),
    );
    table.insert(
        "n_docs".into(),
        serde_json_lite::Value::Num(idx.n_docs() as i64),
    );
    table.insert(
        "total_tokens".into(),
        serde_json_lite::Value::Num(idx.total_tokens() as i64),
    );
    table.insert(
        "avgdl".into(),
        serde_json_lite::Value::Num(searcher.avgdl() as i64),
    );
    table.insert(
        "n_total".into(),
        serde_json_lite::Value::Num(searcher.n_total() as i64),
    );
    table.insert(
        "index_bytes".into(),
        serde_json_lite::Value::Num(seg_bytes.len() as i64),
    );
    table.insert(
        "bytes_per_doc".into(),
        serde_json_lite::Value::Num((seg_bytes.len() as f64 / idx.n_docs().max(1) as f64) as i64),
    );
    table.insert(
        "build_seconds".into(),
        serde_json_lite::Value::Num(t_build.as_secs_f64() as i64),
    );
    table.insert(
        "loadavg_before".into(),
        serde_json_lite::Value::Str(load_la),
    );
    let mut per_command = serde_json_lite::Map::new();
    for (cmd, top) in &commands {
        let mut stats = LatencyStats::default();
        let mut count_only_matches: HashMap<String, usize> = HashMap::new();
        // The lane interleaves warmup + NUM_ITER rounds. We do the same so the in-process
        // numbers are at least shaped like the lane's.
        for _ in 0..NUM_ITER {
            // Shuffle deterministically (random.seed(2) in the lane's client.py).
            let mut order: Vec<usize> = (0..queries.len()).collect();
            // xorshift seeded with 2 — same shape as the lane's `random.seed(2); shuffle`.
            let mut r: u64 = 2;
            for i in (1..order.len()).rev() {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                let j = (r as usize) % (i + 1);
                order.swap(i, j);
            }
            for &qi in &order {
                let q = &queries[qi];
                if q.phrase_or_negated || q.terms.is_empty() {
                    stats.unsupported += 1;
                    continue;
                }
                stats.supported += 1;
                let t = Instant::now();
                let _ = searcher.search(
                    &q.terms.iter().map(String::as_str).collect::<Vec<_>>(),
                    q.mode,
                    *top,
                );
                let dt = t.elapsed().as_micros() as u64;
                stats.record(dt);
                // For COUNT, also tally the hit count so we can compare against tantivy's
                // results.json if the lane gives us access to it.
                if matches!(top, TopK::Count) {
                    if let Ok(out) = searcher.search(
                        &q.terms.iter().map(String::as_str).collect::<Vec<_>>(),
                        q.mode,
                        TopK::Count,
                    ) {
                        if let sangdb::lex_bm25::SearchOutput::Count(n) = out {
                            count_only_matches.insert(q.raw.clone(), n);
                        }
                    }
                }
            }
        }
        let (p50, p90, p99) = stats.percentiles();
        let mut entry = serde_json_lite::Map::new();
        entry.insert("p50_us".into(), serde_json_lite::Value::Num(p50 as i64));
        entry.insert("p90_us".into(), serde_json_lite::Value::Num(p90 as i64));
        entry.insert("p99_us".into(), serde_json_lite::Value::Num(p99 as i64));
        entry.insert(
            "supported".into(),
            serde_json_lite::Value::Num(stats.supported as i64),
        );
        entry.insert(
            "unsupported".into(),
            serde_json_lite::Value::Num(stats.unsupported as i64),
        );
        if matches!(top, TopK::Count) {
            entry.insert(
                "count_only_matches".into(),
                serde_json_lite::Value::Obj({
                    let mut m = serde_json_lite::Map::new();
                    for (k, v) in &count_only_matches {
                        m.insert(k.clone(), serde_json_lite::Value::Num(*v as i64));
                    }
                    m
                }),
            );
        }
        per_command.insert(cmd.to_string(), serde_json_lite::Value::Obj(entry));
    }
    let load_la_end = read_loadavg();
    table.insert(
        "loadavg_after".into(),
        serde_json_lite::Value::Str(load_la_end),
    );
    table.insert(
        "per_command".into(),
        serde_json_lite::Value::Obj(per_command),
    );

    // Reference top-10 for the supported queries — one pass, no shuffling, for overlap / nDCG
    // against tantivy's ranking on the same query set. The `id` array is a `Vec<u64>` in the
    // segment's `sort_field` (the doc id we used at build time).
    let mut top10: serde_json_lite::Map = serde_json_lite::Map::new();
    for q in &queries {
        if q.phrase_or_negated || q.terms.is_empty() {
            continue;
        }
        let terms: Vec<&str> = q.terms.iter().map(String::as_str).collect();
        if let Ok(SearchOutput::Hits(hits)) =
            searcher.search(&terms, q.mode, TopK::Hits(10))
        {
            let mut arr: Vec<serde_json_lite::Value> = Vec::with_capacity(hits.len());
            for (id, _score) in &hits {
                arr.push(serde_json_lite::Value::Num(*id as i64));
            }
            top10.insert(q.raw.clone(), serde_json_lite::Value::Arr(arr));
        }
    }
    table.insert(
        "top10_doc_ids".into(),
        serde_json_lite::Value::Obj(top10),
    );
    let json = serde_json_lite::stringify(&serde_json_lite::Value::Obj(table), 2);
    let mut out = io::stdout().lock();
    out.write_all(json.as_bytes()).expect("write json");
    out.write_all(b"\n").expect("write newline");
    eprintln!("[lexbench] done");
}

fn read_loadavg() -> String {
    std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| s.split_whitespace().next().map(|s| s.to_string()))
        .unwrap_or_else(|| "?".into())
}

// ── a tiny, deliberately-stunted JSON parser/serializer for the output ──────────────────────
//
// The brief says "no serde_json anywhere (owner rule: hashtrinity does JSON)", and the lexbench
// output is the one place we DO need JSON. The minimal in-binary shape is a `Value` plus a
// `stringify` and a `parse` — enough to read the queries file and to write the report. The
// hashtrinity module stays the official home for JSON; this is the example's local copy.
mod serde_json_lite {
    use std::collections::BTreeMap;

    #[derive(Debug, Clone)]
    pub enum Value {
        Null,
        Bool(bool),
        Num(i64),
        Str(String),
        Arr(Vec<Value>),
        Obj(Map),
    }

    pub type Map = BTreeMap<String, Value>;

    pub fn parse(s: &str) -> Option<Value> {
        let mut p = Parser {
            s: s.as_bytes(),
            at: 0,
        };
        let v = p.parse_value()?;
        p.skip_ws();
        if p.at != p.s.len() {
            return None;
        }
        Some(v)
    }

    struct Parser<'a> {
        s: &'a [u8],
        at: usize,
    }
    impl<'a> Parser<'a> {
        fn skip_ws(&mut self) {
            while self.at < self.s.len() && self.s[self.at].is_ascii_whitespace() {
                self.at += 1;
            }
        }
        fn peek(&self) -> Option<u8> {
            self.s.get(self.at).copied()
        }
        fn parse_value(&mut self) -> Option<Value> {
            self.skip_ws();
            match self.peek()? {
                b'n' => self.parse_null(),
                b't' | b'f' => self.parse_bool(),
                b'"' => self.parse_str().map(Value::Str),
                b'[' => self.parse_arr(),
                b'{' => self.parse_obj(),
                b'-' | b'0'..=b'9' => self.parse_num(),
                _ => None,
            }
        }
        fn parse_null(&mut self) -> Option<Value> {
            if self.s[self.at..].starts_with(b"null") {
                self.at += 4;
                Some(Value::Null)
            } else {
                None
            }
        }
        fn parse_bool(&mut self) -> Option<Value> {
            if self.s[self.at..].starts_with(b"true") {
                self.at += 4;
                Some(Value::Bool(true))
            } else if self.s[self.at..].starts_with(b"false") {
                self.at += 5;
                Some(Value::Bool(false))
            } else {
                None
            }
        }
        fn parse_str(&mut self) -> Option<String> {
            if self.peek()? != b'"' {
                return None;
            }
            self.at += 1;
            let mut out = String::new();
            while self.at < self.s.len() {
                let c = self.s[self.at];
                if c == b'"' {
                    self.at += 1;
                    return Some(out);
                }
                if c == b'\\' {
                    self.at += 1;
                    let e = self.s.get(self.at).copied()?;
                    self.at += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b't' => out.push('\t'),
                        b'r' => out.push('\r'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'u' => {
                            let hex =
                                std::str::from_utf8(self.s.get(self.at..self.at + 4)?).ok()?;
                            let n = u32::from_str_radix(hex, 16).ok()?;
                            self.at += 4;
                            if let Some(c) = char::from_u32(n) {
                                out.push(c);
                            }
                        }
                        _ => return None,
                    }
                } else {
                    out.push(c as char);
                    self.at += 1;
                }
            }
            None
        }
        fn parse_num(&mut self) -> Option<Value> {
            let start = self.at;
            if self.peek() == Some(b'-') {
                self.at += 1;
            }
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    self.at += 1;
                } else {
                    break;
                }
            }
            let n: i64 = std::str::from_utf8(self.s.get(start..self.at)?)
                .ok()?
                .parse()
                .ok()?;
            Some(Value::Num(n))
        }
        fn parse_arr(&mut self) -> Option<Value> {
            self.at += 1;
            let mut out = Vec::new();
            self.skip_ws();
            if self.peek() == Some(b']') {
                self.at += 1;
                return Some(Value::Arr(out));
            }
            loop {
                self.skip_ws();
                out.push(self.parse_value()?);
                self.skip_ws();
                match self.peek()? {
                    b',' => {
                        self.at += 1;
                    }
                    b']' => {
                        self.at += 1;
                        return Some(Value::Arr(out));
                    }
                    _ => return None,
                }
            }
        }
        fn parse_obj(&mut self) -> Option<Value> {
            self.at += 1;
            let mut m = Map::new();
            self.skip_ws();
            if self.peek() == Some(b'}') {
                self.at += 1;
                return Some(Value::Obj(m));
            }
            loop {
                self.skip_ws();
                let k = self.parse_str()?;
                self.skip_ws();
                if self.peek() != Some(b':') {
                    return None;
                }
                self.at += 1;
                let v = self.parse_value()?;
                m.insert(k, v);
                self.skip_ws();
                match self.peek()? {
                    b',' => {
                        self.at += 1;
                    }
                    b'}' => {
                        self.at += 1;
                        return Some(Value::Obj(m));
                    }
                    _ => return None,
                }
            }
        }
    }

    pub fn stringify(v: &Value, indent: usize) -> String {
        let mut s = String::new();
        stringify_into(v, &mut s, indent, 0);
        s
    }
    fn stringify_into(v: &Value, s: &mut String, indent: usize, depth: usize) {
        match v {
            Value::Null => s.push_str("null"),
            Value::Bool(b) => s.push_str(if *b { "true" } else { "false" }),
            Value::Num(n) => s.push_str(&n.to_string()),
            Value::Str(st) => {
                s.push('"');
                for c in st.chars() {
                    match c {
                        '"' => s.push_str("\\\""),
                        '\\' => s.push_str("\\\\"),
                        '\n' => s.push_str("\\n"),
                        '\t' => s.push_str("\\t"),
                        '\r' => s.push_str("\\r"),
                        c if (c as u32) < 0x20 => s.push_str(&format!("\\u{:04x}", c as u32)),
                        c => s.push(c),
                    }
                }
                s.push('"');
            }
            Value::Arr(arr) => {
                if arr.is_empty() {
                    s.push_str("[]");
                    return;
                }
                s.push('[');
                if indent > 0 {
                    s.push('\n');
                }
                for (i, x) in arr.iter().enumerate() {
                    if indent > 0 {
                        s.push_str(&" ".repeat((depth + 1) * indent));
                    }
                    stringify_into(x, s, indent, depth + 1);
                    if i + 1 < arr.len() {
                        s.push(',');
                    }
                    if indent > 0 {
                        s.push('\n');
                    }
                }
                if indent > 0 {
                    s.push_str(&" ".repeat(depth * indent));
                }
                s.push(']');
            }
            Value::Obj(m) => {
                if m.is_empty() {
                    s.push_str("{}");
                    return;
                }
                s.push('{');
                if indent > 0 {
                    s.push('\n');
                }
                for (i, (k, x)) in m.iter().enumerate() {
                    if indent > 0 {
                        s.push_str(&" ".repeat((depth + 1) * indent));
                    }
                    s.push('"');
                    for c in k.chars() {
                        match c {
                            '"' => s.push_str("\\\""),
                            '\\' => s.push_str("\\\\"),
                            c => s.push(c),
                        }
                    }
                    s.push_str("\":");
                    if indent > 0 {
                        s.push(' ');
                    }
                    stringify_into(x, s, indent, depth + 1);
                    if i + 1 < m.len() {
                        s.push(',');
                    }
                    if indent > 0 {
                        s.push('\n');
                    }
                }
                if indent > 0 {
                    s.push_str(&" ".repeat(depth * indent));
                }
                s.push('}');
            }
        }
    }
}
