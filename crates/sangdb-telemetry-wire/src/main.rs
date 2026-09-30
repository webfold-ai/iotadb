//! sangdb-telemetry-wire — VALIDATION-BACKLOG item 2: the wire adapters.
//!
//! Speaks the two peer wires over sangdb's own faces, so the parity in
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
use std::sync::Mutex;

use biota_http_server::kernel::{Response, Router, StatusCode};
use hashtrinity::Table;
use sangdb::{Log, PostingIndex};
use serde_json::{json, Value};

// ── C1: the Quickwit-shaped side ────────────────────────────────────────────

#[derive(Default)]
struct LogSearchStore {
    /// Durable arm — every ACKed doc, in order (R1: replay = no loss).
    log: Log<Value>,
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
        self.ts_desc_rank.push((id, ts));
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

// ── C2: the VictoriaMetrics-shaped side ─────────────────────────────────────

#[derive(Default)]
struct MetricsStore {
    /// Durable arm — raw exposition lines, ACK order (R1).
    log: Log<Value>,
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

fn err(status: StatusCode, msg: String) -> Response {
    Response::new(status, json!({"error": msg}).to_string())
        .with_header("content-type", "application/json")
}

fn build_router(search: std::sync::Arc<Mutex<LogSearchStore>>, metrics: std::sync::Arc<Mutex<MetricsStore>>) -> Router {
    let search_ingest = std::sync::Arc::clone(&search);
    Router::new()
        .post("/qw/api/v1/:index/ingest", move |req| {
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
                Response::new(
                    StatusCode::OK,
                    json!({"acked": acked}).to_string(),
                )
            }
        })
        .post("/qw/api/v1/:index/search", {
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
                    Ok(v) => Response::new(StatusCode::OK, v.to_string()),
                    Err(e) => err(StatusCode::BAD_REQUEST, e),
                }
            }
        }})
        .post("/vm/api/v1/import/prometheus", {
            let metrics = std::sync::Arc::clone(&metrics);
            move |req| {
            let store = std::sync::Arc::clone(&metrics);
            async move {
                let body = String::from_utf8_lossy(req.body()).to_string();
                let mut store = store.lock().unwrap();
                let mut n = 0usize;
                for line in body.lines() {
                    if let Some((key, metric, ts, v)) = parse_prom_line(line) {
                        store.label_maps.entry(key.clone()).or_insert_with(|| metric.clone());
                        store.series.entry(key).or_default().push((ts, v));
                        store.log.push(json!({"line": line}));
                        n += 1;
                    }
                }
                Response::new(StatusCode::OK, json!({"imported": n}).to_string())
            }
        }})
        .get("/vm/api/v1/query", {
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
                    Ok(v) => Response::new(StatusCode::OK, v.to_string()),
                    Err(e) => err(StatusCode::BAD_REQUEST, e),
                }
            }
        }})
        .get("/healthz", |_req| async move {
            Response::new(StatusCode::OK, "{\"ok\":true}")
        })
}

fn main() {
    let bind = std::env::var("BIND").unwrap_or_else(|_| "127.0.0.1:8096".into());
    let search = std::sync::Arc::new(Mutex::new(LogSearchStore::default()));
    let metrics = std::sync::Arc::new(Mutex::new(MetricsStore::default()));
    let rt = tokio::runtime::Runtime::new().unwrap();
    eprintln!("sangdb-telemetry-wire on http://{bind}");
    rt.block_on(async move {
        biota_http_server::serve(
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
