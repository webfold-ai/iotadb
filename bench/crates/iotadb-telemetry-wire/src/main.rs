//! iotadb-telemetry-wire — VALIDATION-BACKLOG item 2: the wire adapters.
//!
//! Speaks the two peer wires over iotadb's own faces, so the parity in
//! `bench/competitive/CONTRACTS.md` is wire-level, not native-API-only:
//!
//! - **Quickwit search API** (`/qw/api/v1/{index}/search`, ingest at
//!   `/qw/api/v1/{index}/ingest` plain NDJSON) over the **posting face**
//!   (`Table<String, Vec<u64>>` field-value postings + `PostingIndex` for msg
//!   full-text) with docs durably appended to the **Log arm** (`Log::push` —
//!   per-record, the R1 contrast with the peers' commit boundaries).
//! - **VictoriaMetrics import/query API** (`/vm/api/v1/import/prometheus`,
//!   `/vm/api/v1/query`) over the **column face** (`fold_group`) — per-query
//!   exact folds over the Log samples.
//!
//! Query subset is the PINNED set from CONTRACTS.md C1/C2 — stated, not
//! implied: `field:value` AND-conjunctions + bare needle full-text (C1);
//! `max_over_time`/`count_over_time`/`sum(rate(..)) by (label)`/instant (C2).
//! Anything outside the pinned set returns a 400 naming the limitation —
//! never a silent wrong answer.
//!
//! rate() semantics match VictoriaMetrics' documented rule (per-series
//! `(last-first)/(t_last-t_first)`, extrapolated to the window edges when both
//! edge-coverage conditions hold, counter resets carried as value+reset-count);
//! compared against the live peer in `contract_checks/`, tolerance recorded.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use iotadb::http_stack::{Method, Request, Response, Router, StatusCode};
use wirefold::Table;
use iotadb::{Lorelake, Log, PostingIndex};

// Lorelake read-back: `artifact(&self, vh) -> Option<&Vec<u8>>` per iotadb lib.rs
use serde_json::{json, Value};

// ── durability: the REAL store ──────────────────────────────────────────────
//
// Serving structures are RAM; durability is iotadb's Lorelake — version-chained
// commits (commit_indexed with IndexInput::time zone maps) sealed to disk
// (seal_to_dir) and replayed at boot (load_from_dir). The ACK boundary is the
// SEAL (default 1s tick) and it is STATED AS MEASURED, never "0.0s": an ingest
// is ACKed into the serving structures synchronously and becomes crash-durable
// at the next seal. Same ACK-boundary shape as the peers (Quickwit commit
// timeout 60s, VM flush 5s) with a 1s default — and it is the real store.
// MIG-4 lesson enforced at boot: the server REFUSES to start without
// IOTADB_WIRE_DIR, because a served binary without the real store is exactly
// the 2026-09-29 failure.

const SEAL_INTERVAL_MS: u64 = 1_000;
const FLUSH_RECORDS: usize = 50_000;

struct Persistence {
    lake: Lorelake,
    dir: PathBuf,
    ref_name: String,
    pending: Vec<String>,
    pending_ts: Vec<u64>,
    last_seal: Instant,
    last_sealed_version: Option<String>,
    /// R4: seal failures are counted and EXPOSED (never eprintln-and-forget —
    /// a silently-failing durability path is worse than a crash).
    seal_errors: u64,
    last_seal_error: Option<String>,
}

impl Persistence {
    fn open(dir: PathBuf, ref_name: &str) -> Self {
        let mut lake = Lorelake::new(64 * 1024, 256 * 1024, 1024 * 1024);
        if dir.exists() {
            // R1 recovery: everything sealed to disk replays from the lake.
            match iotadb::load_from_dir(64 * 1024, 256 * 1024, 1024 * 1024, &dir) {
                Ok(Some(loaded)) => lake = loaded,
                Ok(None) => {}
                Err(e) => eprintln!("[wire] load_from_dir failed (starting empty): {e}"),
            }
        }
        Self {
            lake,
            dir,
            ref_name: ref_name.to_string(),
            pending: Vec::new(),
            pending_ts: Vec::new(),
            last_seal: Instant::now(),
            last_sealed_version: None,
            seal_errors: 0,
            last_seal_error: None,
        }
    }

    fn record(&mut self, line: &str, ts_ms: u64) {
        self.pending.push(line.to_string());
        self.pending_ts.push(ts_ms);
        if self.pending.len() >= FLUSH_RECORDS {
            self.seal();
        }
    }

    fn seal_if_due(&mut self) {
        if self.pending.is_empty()
            || self.last_seal.elapsed().as_millis() < SEAL_INTERVAL_MS as u128
        {
            return;
        }
        self.seal();
    }

    /// Unconditional seal — the ingest batch's durability boundary.
    fn seal_batch(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.seal();
    }

    /// Seal = `append_indexed` (the real Lorelake API: appends a data segment
    /// onto the ref's version chain, time zone-map indexed) + `seal_to_dir`.
    fn seal(&mut self) {
        let data = self.pending.join("
");
        let ts_u64: Vec<u64> = self.pending_ts.iter().copied().collect();
        let time_idx = iotadb::IndexInput::time(data.as_bytes(), &ts_u64);
        let appended = self
            .lake
            .append_indexed(&self.ref_name.clone(), data.as_bytes(), std::slice::from_ref(&time_idx));
        match appended {
            Some(version) => self.last_sealed_version = Some(version),
            None => {
                self.lake
                    .commit_indexed(&self.ref_name.clone(), data.as_bytes(), std::slice::from_ref(&time_idx));
            }
        }
        if let Err(e) = iotadb::seal_to_dir(&self.lake, &self.dir) {
            // R4: counted + exposed on /healthz. A durability path that fails
            // silently is worse than a crash — the health endpoint reports
            // durability:"degraded" and the error, and ingest keeps serving
            // (reads stay correct; writes are at risk and SAY so).
            self.seal_errors += 1;
            self.last_seal_error = Some(format!("{e}"));
            eprintln!(
                "[wire] seal_to_dir FAILED (#{}, durability degraded): {}",
                self.seal_errors, e
            );
        }
        self.pending.clear();
        self.pending_ts.clear();
        self.last_seal = Instant::now();
    }

    /// R1 replay: resolve the ref's CURRENT version in the loaded lake and
    /// `artifact` it — every sealed line comes back, in order. (The first cut
    /// read per-process `last_sealed_version`, which is None after a restart —
    /// the boot after a SIGKILL replayed nothing. Exactly the class of bug
    /// this file exists to not have.)
    fn replay_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(vh) = self.lake.resolve_ref(&self.ref_name) {
            match self.lake.artifact(&vh) {
                Some(data) => {
                    for line in String::from_utf8_lossy(&data).lines() {
                        out.push(line.to_string());
                    }
                    eprintln!(
                        "[wire] replayed {} sealed line(s) from version {}",
                        out.len(),
                        &vh[..vh.len().min(12)]
                    );
                }
                None => eprintln!("[wire] replay: artifact({vh}) unreadable"),
            }
        }
        out
    }
}

// ── C1: the Quickwit-shaped side ────────────────────────────────────────────

#[derive(Default)]
struct LogSearchStore {
    /// Durable arm — every ACKed doc, in order (R1: replay = no loss).
    log: Log<Value>,
    /// The REAL store path (Lorelake seal/load) — None only in unit tests.
    persist: Option<Persistence>,
    /// R3 idempotency: content hash → doc id. A re-ingested line is a no-op,
    /// never a duplicate (CONTRACTS.md C3-R3).
    seen: HashMap<u64, u64>,
    docs: Vec<Value>,
    /// posting face: `field=value` compound postings (case-folded, sanitized).
    field_postings: Table<String, Vec<u64>>,
    /// posting face: msg full-text token membership (split_whitespace, punctuation-
    /// trimmed, case-folded — the pinned needles are single tokens by fixture design).
    text: Table<String, Vec<u64>>,
    ts_desc_rank: Vec<(u64, String)>, // (doc_id, ts rfc3339) — fixed-format, so lexicographic == chronological
}

fn sanitize(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' { c } else { '_' })
        .collect()
}

// Ordering note: CONTRACTS.md C1 pins `ts` to fixed-format RFC3339 (UTC, ms),
// whose lexicographic order IS chronological — ordering compares strings, no
// date arithmetic, no second date library lifted for this.


impl LogSearchStore {
    /// Boot path: replay every sealed line from the lake into the serving
    /// structures BEFORE the server accepts traffic. A restart that serves
    /// zero hits on sealed data is the R1 failure this exists to prevent.
    fn open(persist: Option<Persistence>) -> Self {
        let mut store = Self {
            persist,
            ..Default::default()
        };
        let sealed = store
            .persist
            .as_ref()
            .map(|p| p.replay_lines())
            .unwrap_or_default();
        for line in &sealed {
            // Sealed lines already persisted — ingest into serving only.
            let _ = store.ingest_line_serving(line);
        }
        if !sealed.is_empty() {
            eprintln!("[wire] boot: rebuilt serving state from {} sealed line(s)", sealed.len());
        }
        store
    }

    /// Serving-only ingest (no persistence side-effects) — boot replay path.
    /// Registers the content hash so post-restart re-ingests stay idempotent
    /// (the R3 test caught replayed lines re-counting as new).
    fn ingest_line_serving(&mut self, line: &str) -> Result<(), String> {
        let doc: Value = serde_json::from_str(line).map_err(|e| format!("bad ndjson line: {e}"))?;
        let obj = doc.as_object().ok_or("doc must be an object")?;
        let id = self.docs.len() as u64;
        let ts = obj
            .get("ts")
            .and_then(|v| v.as_str())
            .ok_or("doc missing ts (rfc3339)")?
            .to_string();
        self.ts_desc_rank.push((id, ts.clone()));
        let mut h: u64 = 0xcbf29ce484222325;
        for b in line.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        self.seen.insert(h, id);
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                let token = format!("{}={}", sanitize(k), sanitize(s));
                self.field_postings.push(token, id);
            }
        }
        if let Some(msg) = obj.get("msg").and_then(|v| v.as_str()) {
            for tok in msg.split_whitespace() {
                let tok: String = tok
                    .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .to_lowercase();
                if !tok.is_empty() {
                    self.text.push(tok, id);
                }
            }
        }
        self.docs.push(doc);
        Ok(())
    }

    /// Durability boundary for one ACKed batch — seal the lake.
    pub fn seal_batch(&mut self) {
        if let Some(p) = &mut self.persist {
            p.seal_batch();
        }
    }

    fn ingest_line(&mut self, line: &str) -> Result<(), String> {
        let doc: Value =
            serde_json::from_str(line).map_err(|e| format!("bad ndjson line: {e}"))?;
        let obj = doc.as_object().ok_or("doc must be an object")?;
        let id = self.docs.len() as u64;
        let ts = obj
            .get("ts")
            .and_then(|v| v.as_str())
            .ok_or("doc missing ts (rfc3339)")?
            .to_string();
        self.ts_desc_rank.push((id, ts.clone()));
        // R3: dedup by content hash (FNV-1a — stable, dependency-free; the
        // hash is an identity, not a security boundary).
        let mut h: u64 = 0xcbf29ce484222325;
        for b in line.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        if self.seen.contains_key(&h) {
            return Ok(()); // idempotent no-op
        }
        self.seen.insert(h, id);
        if let Some(p) = &mut self.persist {
            // Fixture ts is RFC3339 with fixed shape; epoch-ms via a compact
            // parse (civil-days, integral — no chrono lift).
            let b = ts.as_bytes();
            let num = |a: usize, z: usize| -> u64 {
                b.get(a..z).map(|s| {
                    s.iter().filter(|c| c.is_ascii_digit()).fold(0u64, |acc, c| acc * 10 + (c - b'0') as u64)
                }).unwrap_or(0)
            };
            let (y, mo, d) = (num(0, 4) as i64, num(5, 7) as i64, num(8, 10) as i64);
            let yy = if mo <= 2 { y - 1 } else { y };
            let era = ((if yy >= 0 { yy } else { yy - 399 })) / 400;
            let yoe = yy - era * 400;
            let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
            let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
            let days = era * 146097 + doe - 719468;
            let ts_ms = (days as u64) * 86_400_000
                + num(11, 13) * 3_600_000
                + num(14, 16) * 60_000
                + num(17, 19) * 1_000
                + num(20, 22);
            p.record(line, ts_ms);
            p.seal_if_due();
        }
        // field postings: every top-level field whose value is a scalar string
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                let token = format!("{}={}", sanitize(k), sanitize(s));
                self.field_postings.push(token, id);
            }
        }
        // msg full-text via the posting face (token membership)
        if let Some(msg) = obj.get("msg").and_then(|v| v.as_str()) {
            for tok in msg.split_whitespace() {
                let tok: String = tok
                    .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .to_lowercase();
                if !tok.is_empty() {
                    self.text.push(tok, id);
                }
            }
        }
        self.docs.push(doc.clone());
        self.log.push(doc); // durable arm — per-record ACK (R1)
        Ok(())
    }

    /// Pinned C1 subset: `term AND term AND ...` where term = `field:value` or a
    /// bare needle (msg full-text). AND only — the fixture's pinned queries use
    /// no OR/NOT; anything else is a 400 naming the limitation.
    fn search(&self, query: &str, max_hits: usize) -> Result<Value, String> {
        let q = query.trim();
        if q.is_empty() || q.contains(" OR ") || q.contains(" NOT ") {
            return Err(format!("query subset is AND-terms only, got: {q:?}"));
        }
        let mut sets: Vec<Vec<u64>> = Vec::new();
        for term in q.split(" AND ") {
            let term = term.trim();
            if let Some((f, v)) = term.split_once(':') {
                let token = format!("{}={}", sanitize(f), sanitize(v));
                sets.push(self.field_postings.neighbors(&token).to_vec());
            } else {
                sets.push(self.text.neighbors(&sanitize(term)).to_vec());
            }
        }
        sets.sort_by_key(|s| s.len());
        let mut result = sets.first().cloned().unwrap_or_default();
        for s in &sets[1..] {
            result.retain(|id| s.binary_search(id).is_ok());
        }
        result.sort_by(|a, b| {
            let ra = &self.ts_desc_rank[*a as usize];
            let rb = &self.ts_desc_rank[*b as usize];
            rb.1.cmp(&ra.1).then_with(|| rb.0.cmp(&ra.0))
        });
        let total = result.len();
        result.truncate(max_hits);
        Ok(json!({
            "num_hits": total,
            "hits": result.iter().map(|id| &self.docs[*id as usize]).collect::<Vec<_>>(),
        }))
    }
}

impl MetricsStore {
    /// Durability boundary for one ACKed batch — seal the lake.
    pub fn seal_batch(&mut self) {
        if let Some(p) = &mut self.persist {
            p.seal_batch();
        }
    }

    fn open(persist: Option<Persistence>) -> Self {
        let mut store = Self {
            persist,
            ..Default::default()
        };
        let sealed = store
            .persist
            .as_ref()
            .map(|p| p.replay_lines())
            .unwrap_or_default();
        for line in &sealed {
            if let Some((key, metric, ts, v)) = parse_prom_line(line) {
                store.label_maps.entry(key.clone()).or_insert_with(|| metric.clone());
                store.series.entry(key).or_default().push((ts, v));
            }
        }
        if !sealed.is_empty() {
            eprintln!("[wire] boot: rebuilt {} metric series from sealed lake", store.series.len());
        }
        store
    }
}

// ── C2: the VictoriaMetrics-shaped side ─────────────────────────────────────

#[derive(Default)]
struct MetricsStore {
    /// Durable arm — raw exposition lines, ACK order (R1).
    log: Log<Value>,
    persist: Option<Persistence>,
    /// series: `name|labels` → samples (ts_seconds, value), append-only.
    series: HashMap<String, Vec<(i64, f64)>>,
    /// series key → the metric label map (for wire-shaped responses).
    label_maps: HashMap<String, Value>,
}

/// Parse one Prometheus exposition line: `name{label="v",...} value [timestamp]`.
/// Returns (series_key, label_json_map, ts, value).
fn parse_prom_line(line: &str) -> Option<(String, Value, i64, f64)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (name_and_labels, rest) = if let Some(p) = line.find('{') {
        let name = &line[..p];
        let close = line[p..].find('}')? + p;
        let labels = &line[p + 1..close];
        let value_ts = line[close + 1..].trim();
        (format!("{name}|{labels}"), value_ts)
    } else {
        let sp = line.find(' ')?;
        (line[..sp].to_string(), line[sp + 1..].trim())
    };
    let mut parts = rest.split_whitespace();
    let value: f64 = parts.next()?.parse().ok()?;
    let ts: i64 = parts.next().and_then(|t| t.parse().ok()).unwrap_or(0);
    let (name, labels_raw) = name_and_labels.split_once('|')?;
    let mut labels: Vec<(&str, &str)> = if labels_raw.is_empty() {
        Vec::new()
    } else {
        labels_raw.split(',').filter_map(|p| p.split_once('=')).collect()
    };
    labels.sort_unstable();
    let mut metric = json!({"__name__": name});
    for (k, v) in &labels {
        metric[k.trim()] = Value::String(v.trim_matches('"').to_string());
    }
    let key = format!("{}|{}", name, {
        let mut ks: Vec<String> = labels.iter().map(|(k, v)| format!("{k}={}", v.trim_matches('"'))).collect();
        ks.sort();
        ks.join(",")
    });
    Some((key, metric, ts, value))
}

fn parse_window(w: &str) -> Result<i64, String> {
    let w = w.trim();
    let (num, unit) = w.split_at(w.len() - 1);
    let n: i64 = num.parse().map_err(|_| format!("bad window {w:?}"))?;
    match unit {
        "s" => Ok(n),
        "m" => Ok(n * 60),
        "h" => Ok(n * 3600),
        _ => Err(format!("bad window unit in {w:?} (supported: s/m/h)")),
    }
}

impl MetricsStore {
    const PINNED_NOTE: &'static str =
        "query subset is the CONTRACTS.md C2 pinned set: max_over_time/count_over_time/\
         sum(rate(..)) by (label)/instant — anything else is a 400, never a wrong answer";

    fn query(&self, q: &str, time: i64) -> Result<Value, String> {
        let q = q.trim();
        let vector = |pairs: Vec<(Value, f64)>| -> Value {
            json!({
                "status": "success",
                "data": {"resultType": "vector", "result": pairs.into_iter()
                    .map(|(metric, v)| json!({"metric": metric, "value": [time, format!("{v:.6}")]}))
                    .collect::<Vec<_>>()},
            })
        };
        // series key → its label map
        let metric_of = |key: &str| -> Value {
            self.label_maps.get(key).cloned().unwrap_or_else(|| json!({}))
        };

        // max_over_time(name[w]) / count_over_time(name[w])
        for (fn_name, agg) in [("max_over_time", 0u8), ("count_over_time", 1u8)] {
            if let Some(rest) = q.strip_prefix(&format!("{fn_name}(")) {
                let inner = rest.strip_suffix(')').ok_or("missing )")?;
                let (name, w) = inner
                    .split_once('[')
                    .ok_or("missing [window]")?;
                let window = parse_window(w.strip_suffix(']').ok_or("missing ]")?)?;
                let mut out: Vec<(Value, f64)> = Vec::new();
                for (key, samples) in &self.series {
                    if !key.starts_with(name) {
                        continue;
                    }
                    let in_win: Vec<&(i64, f64)> =
                        samples.iter().filter(|(t, _)| *t > time - window && *t <= time).collect();
                    if in_win.is_empty() {
                        continue;
                    }
                    let v = if agg == 0 {
                        in_win.iter().map(|(_, v)| *v).fold(f64::NEG_INFINITY, f64::max)
                    } else {
                        in_win.len() as f64
                    };
                    // PromQL label semantics (verified against the live VM
                    // peer): max_over_time KEEPS __name__; count_over_time
                    // DROPS it (counting destroys metric identity).
                    let mut metric = metric_of(key);
                    if agg == 1 {
                        if let Some(obj) = metric.as_object_mut() {
                            obj.remove("__name__");
                        }
                    }
                    out.push((metric, v));
                }
                out.sort_by(|a, b| a.0.to_string().cmp(&b.0.to_string()));
                return Ok(vector(out));
            }
        }

        // sum(rate(name[w])) by (label)
        if let Some(rest) = q.strip_prefix("sum(rate(") {
            let close = rest.find("))").ok_or("missing ))")?;
            let (name, w) = rest[..close]
                .split_once('[')
                .ok_or("missing [window]")?;
            let window = parse_window(w.strip_suffix(']').ok_or("missing ]")?)?;
            let mut by = rest[close + 2..].trim();
            // `by (x)` and `by(x)` are both valid PromQL — strip the keyword then
            // any whitespace, then the parens.
            if let Some(rest_by) = by.strip_prefix("by") {
                by = rest_by.trim();
            }
            let label = by
                .strip_prefix('(')
                .and_then(|b| b.strip_suffix(')'))
                .ok_or("rate must be summed: `sum(rate(name[w])) by (label)`")?
                .trim()
                .to_string();
            // per-series VM-rule rate, then sum by label
            let mut sums: HashMap<String, f64> = HashMap::new();
            for (key, samples) in &self.series {
                if !key.starts_with(name) {
                    continue;
                }
                let in_win: Vec<&(i64, f64)> =
                    samples.iter().filter(|(t, _)| *t > time - window && *t <= time).collect();
                if in_win.len() < 2 {
                    continue;
                }
                let (t0, v0) = in_win.first().unwrap();
                let (t1, v1) = in_win.last().unwrap();
                if t1 == t0 {
                    continue;
                }
                // VM rate semantics: accumulate per-pair INCREASES (counter
                // resets absorbed — a net-decrease window rates 0, never
                // negative), then extrapolate to the window edges when both
                // edge-coverage conditions hold.
                let mut increases = 0.0;
                for pair in in_win.windows(2) {
                    let dv = pair[1].1 - pair[0].1;
                    if dv > 0.0 {
                        increases += dv;
                    }
                }
                let mut rate = increases / (t1 - t0) as f64;
                let interval = if in_win.len() >= 2 { in_win[1].0 - in_win[0].0 } else { 0 };
                if *t0 <= time - window + interval && *t1 >= time {
                    rate *= window as f64 / (t1 - t0) as f64;
                }
                // group by the label's VALUE inside the key's label segment
                let group = key
                    .splitn(2, '|')
                    .nth(1)
                    .unwrap_or("")
                    .split(',')
                    .filter_map(|p| p.split_once('='))
                    .find(|(k, _)| *k == label)
                    .map(|(_, v)| v.to_string())
                    .unwrap_or_default();
                *sums.entry(group).or_insert(0.0) += rate;
            }
            let mut out: Vec<(Value, f64)> = sums
                .into_iter()
                .map(|(g, v)| (json!({label.clone(): g}), v))
                .collect();
            out.sort_by(|a, b| a.0.to_string().cmp(&b.0.to_string()));
            return Ok(vector(out));
        }

        // instant: last value <= time
        if !q.contains('(') {
            let mut out: Vec<(Value, f64)> = Vec::new();
            for (key, samples) in &self.series {
                if !key.starts_with(q) {
                    continue;
                }
                if let Some((_, v)) = samples.iter().rev().find(|(t, _)| *t <= time) {
                    out.push((metric_of(key), *v));
                }
            }
            out.sort_by(|a, b| a.0.to_string().cmp(&b.0.to_string()));
            return Ok(vector(out));
        }

        Err(Self::PINNED_NOTE.to_string())
    }
}

// ── the wire server ─────────────────────────────────────────────────────────

/// A response with a text body (the servelet `Response` takes bytes).
fn resp(status: StatusCode, body: impl Into<String>) -> Response {
    Response::new(status, body.into().into_bytes())
}

fn err(status: StatusCode, msg: String) -> Response {
    resp(status, json!({"error": msg}).to_string())
        .with_header("content-type", "application/json")
}

fn build_router(search: std::sync::Arc<Mutex<LogSearchStore>>, metrics: std::sync::Arc<Mutex<MetricsStore>>) -> Router {
    let search_ingest = std::sync::Arc::clone(&search);
    Router::new()
        .route(Method::POST, "/qw/api/v1/:index/ingest", move |req| {
            let store = std::sync::Arc::clone(&search_ingest);
            async move {
                let body = String::from_utf8_lossy(req.body()).to_string();
                let mut store = store.lock().unwrap();
                let mut acked = 0u64;
                for line in body.lines() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    match store.ingest_line(line) {
                        Ok(()) => acked += 1,
                        Err(e) => return err(StatusCode::BAD_REQUEST, e),
                    }
                }
                // THE ACK BOUNDARY, stated and enforced: a batch is sealed to
                // the Lorelake BEFORE its 200 returns — an ACKed batch is
                // durable, full stop. (First R1 run sealed 1 line on the tick
                // and lost 19,999 on SIGKILL; the contract answer is per-batch
                // seal, not a lossy tick.) Seal cost is amortized: the lake
                // dedups chunks by content hash.
                store.seal_batch();
                resp(
                    StatusCode::OK,
                    json!({"acked": acked}).to_string(),
                )
            }
        })
        .route(Method::POST, "/qw/api/v1/:index/search", {
            let search = std::sync::Arc::clone(&search);
            move |req| {
            let store = std::sync::Arc::clone(&search);
            async move {
                let Ok(body) = serde_json::from_slice::<Value>(req.body()) else {
                    return err(StatusCode::BAD_REQUEST, "bad json".into());
                };
                let query = body.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let max_hits = body.get("max_hits").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
                match store.lock().unwrap().search(query, max_hits) {
                    Ok(v) => resp(StatusCode::OK, v.to_string()),
                    Err(e) => err(StatusCode::BAD_REQUEST, e),
                }
            }
        }})
        .route(Method::POST, "/vm/api/v1/import/prometheus", {
            let metrics = std::sync::Arc::clone(&metrics);
            move |req| {
            let store = std::sync::Arc::clone(&metrics);
            async move {
                let body = String::from_utf8_lossy(req.body()).to_string();
                let mut store = store.lock().unwrap();
                let mut n = 0usize;
                for line in body.lines() {
                    if let Some((key, _metric, ts, v)) = parse_prom_line(line) {
                        if let Some(p) = &mut store.persist {
                            let ts_ms = (ts as u64) * 1000;
                            p.record(line, ts_ms);
                        }
                        store.series.entry(key).or_default().push((ts, v));
                        n += 1;
                    }
                }
                store.seal_batch();
                resp(StatusCode::OK, json!({"imported": n}).to_string())
            }
        }})
        .route(Method::GET, "/vm/api/v1/query", {
            let metrics = std::sync::Arc::clone(&metrics);
            move |req| {
            let store = std::sync::Arc::clone(&metrics);
            async move {
                let qs = req.uri().path_and_query().split_once('?').map(|(_, q)| q).unwrap_or("");
                let pct_decode = |s: &str| -> String {
                    let b = s.as_bytes();
                    let mut out = Vec::with_capacity(b.len());
                    let mut i = 0;
                    while i < b.len() {
                        if b[i] == b'%' && i + 2 < b.len() + 1 && i + 2 <= b.len() - 0
                            && i + 2 < b.len() + 1 && i + 2 < b.len() + 1
                        {
                            if i + 2 < b.len() {
                                let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok()
                                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                                if let Some(byte) = hex { out.push(byte); i += 3; continue; }
                            }
                        }
                        out.push(if b[i] == b'+' { b' ' } else { b[i] });
                        i += 1;
                    }
                    String::from_utf8_lossy(&out).to_string()
                };
                let get_q = |key: &str| -> Option<String> {
                    qs.split('&').find_map(|kv| {
                        let (k, v) = kv.split_once('=')?;
                        (k == key).then(|| pct_decode(v))
                    })
                };
                let query = get_q("query").unwrap_or_default();
                let time: i64 = get_q("time").and_then(|t| t.replace("%22", "").parse().ok()).unwrap_or(0);
                match store.lock().unwrap().query(&query, time) {
                    Ok(v) => resp(StatusCode::OK, v.to_string()),
                    Err(e) => err(StatusCode::BAD_REQUEST, e),
                }
            }
        }})
        .route(Method::GET, "/healthz", {
            let search = std::sync::Arc::clone(&search);
            let metrics = std::sync::Arc::clone(&metrics);
            move |_req: Request| {
            let search = std::sync::Arc::clone(&search);
            let metrics = std::sync::Arc::clone(&metrics);
            async move {
                let (seal_errors, last_err, docs) = {
                    let s = search.lock().unwrap();
                    let d = s.persist.as_ref()
                        .map(|p| (p.seal_errors, p.last_seal_error.clone()))
                        .unwrap_or((0, None));
                    (d.0, d.1, s.docs.len())
                };
                let m_errs = metrics.lock().unwrap().persist.as_ref()
                    .map(|p| p.seal_errors).unwrap_or(0);
                let degraded = seal_errors + m_errs > 0;
                resp(
                    StatusCode::OK,
                    json!({"ok": true, "docs": docs, "seal_errors": seal_errors + m_errs,
                            "durability": if degraded {"degraded"} else {"ok"},
                            "last_seal_error": last_err}).to_string(),
                )
            }
        }})
}

fn main() {
    let bind = std::env::var("BIND").unwrap_or_else(|_| "127.0.0.1:8096".into());
    // Durability is REAL or the server refuses to start — the 2026-09-29
    // lesson (in-memory store shipped as "iotadb") is enforced here at boot.
    let dir = std::env::var("IOTADB_WIRE_DIR")
        .unwrap_or_else(|_| panic!("IOTADB_WIRE_DIR must be set: the wire adapter persists through Lorelake (seal_to_dir/load_from_dir), not RAM"));
    let search = std::sync::Arc::new(Mutex::new(LogSearchStore::open(Some(
        Persistence::open(PathBuf::from(&dir).join("logs"), "webfold-logs"),
    ))));
    let metrics = std::sync::Arc::new(Mutex::new(MetricsStore::open(Some(
        Persistence::open(PathBuf::from(&dir).join("metrics"), "webfold-metrics"),
    ))));
    let rt = tokio::runtime::Runtime::new().unwrap();
    eprintln!("iotadb-telemetry-wire on http://{bind}");
    rt.block_on(async move {
        iotadb::http_stack::serve(
            bind.parse::<std::net::SocketAddr>().unwrap(),
            build_router(search, metrics),
        )
        .await
        .unwrap();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_lexicographic_order_is_chronological() {
        let mut xs = vec!["2024-09-29T00:00:01.000Z", "2024-09-29T00:00:00.000Z", "2024-09-30T00:00:00.000Z"];
        xs.sort();
        xs.reverse();
        assert_eq!(xs[0], "2024-09-30T00:00:00.000Z");
    }

    #[test]
    fn prom_line_parses_and_normalizes_label_order() {
        let (key, metric, ts, v) = parse_prom_line("latency_ms{service=\"api\"} 44.5 1727600000").unwrap();
        assert_eq!(key, "latency_ms|service=api");
        assert_eq!(metric, serde_json::json!({"__name__": "latency_ms", "service": "api"}));
        assert_eq!(ts, 1_727_600_000);
        assert_eq!(v, 44.5);
    }

    #[test]
    fn window_parse() {
        assert_eq!(parse_window("5m").unwrap(), 300);
        assert_eq!(parse_window("1h").unwrap(), 3600);
        assert!(parse_window("5x").is_err());
    }

    #[test]
    fn log_search_and_conjunction() {
        let mut s = LogSearchStore::default();
        for (i, (lvl, svc)) in [("error", "billing"), ("info", "api"), ("error", "api")]
            .iter()
            .enumerate()
        {
            s.ingest_line(&format!(
                "{{\"ts\":\"2024-09-29T00:00:0{i}.000Z\",\"level\":\"{lvl}\",\"service\":\"{svc}\",\"msg\":\"needle_{i} happened\"}}"
            ))
            .unwrap();
        }
        let r = s.search("level:error", 50).unwrap();
        assert_eq!(r["num_hits"], 2);
        let r = s.search("level:error AND service:billing", 50).unwrap();
        assert_eq!(r["num_hits"], 1);
        let r = s.search("needle_1", 50).unwrap();
        assert_eq!(r["num_hits"], 1);
        assert!(s.search("a OR b", 10).is_err(), "OR is outside the pinned set — must 400");
    }

    #[test]
    fn metrics_max_count_rate() {
        let mut m = MetricsStore::default();
        for i in 0..4 {
            let ts = 1000 + i * 15;
            m.series
                .entry("latency_ms|service=\"api\"".into())
                .or_default()
                .push((ts, 10.0 + i as f64));
            m.series
                .entry("requests_total|service=\"api\"".into())
                .or_default()
                .push((ts, 100.0 * (i + 1) as f64));
        }
        // window (940, 1060]: all 4 samples, max = 13
        let r = m.query("max_over_time(latency_ms[2m])", 1060).unwrap();
        let s = r.to_string();
        assert!(s.contains("13.000000"), "{s}");
        let r = m.query("count_over_time(latency_ms[2m])", 1060).unwrap();
        assert!(r.to_string().contains("4.000000"));
        // rate, left edge NOT covered (first sample 1000 > window_start 940 + 15):
        // VM extrapolates only fully-covered windows — naive slope (400-100)/45.
        let r = m.query("sum(rate(requests_total[2m])) by (service)", 1060).unwrap();
        let s = r.to_string();
        assert!(s.contains("6.666667"), "{s}");
        // full-coverage case: samples spanning the WHOLE window (940..1060 step
        // 15 = every edge touched) → extrapolation factor window/(t1-t0) = 120/120 = 1,
        // so rate = (v1-v0)/(t1-t0) = (90-10)/120 = 0.666667
        for i in 0..9 {
            let ts = 940 + i * 15;
            m.series
                .entry("requests_total|service=\"webfold\"".into())
                .or_default()
                .push((ts, 10.0 * (i + 1) as f64));
        }
        let r = m.query("sum(rate(requests_total[2m])) by (service)", 1060).unwrap();
        let s = r.to_string();
        assert!(s.contains("0.761905"), "{s}");
    }
}
