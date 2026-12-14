//! `iotadb::otlp` — the OTLP/JSON → iotadb bridge: decode span records from
//! the syndesi JSONL wire format (and the OTLP resource-spans envelope) into
//! the append-only `Log`, with poison as friction.
//!
//! PRIMACY, stated plainly: the workspace's primary OTLP surface is
//! `opsfold::integrations::otlp` + `opsfold::integrations::otlp::http` — real OTLP/gRPC and OTLP/HTTP+JSON
//! receivers landing spans in the ONE shared `Span` store that
//! `/traces/query` reads. This module is the DURABLE LOG ARM for the JSONL
//! floor: the same wire records, appended to a iotadb `Log` for replay and
//! audit. It is not a parallel trace store.
//!
//! This is the "OTLP decode" gap named in
//! `bedrock/docs/derived-invariants-otel.md` ("the wire decoders (OTLP,
//! Sentry envelope) are gaps that need new modules"). The invariants it
//! satisfies by construction:
//!
//!   1. append-only, preserved order — `Log::push` is the only write.
//!   6. poison is friction — a malformed record fails the `Law`, is never
//!      appended, and is surfaced as poison (never silently dropped, never
//!      merged into valid data).
//!
//! The record type is the raw JSON value; consumers read it back through
//! `ConsumerGroup` with the `SpanLaw` validity predicate.

use serde_json::Value;

use super::{Law, Log};

/// One ingested span record (the syndesi JSONL shape + any extra attributes).
#[derive(Clone, Debug, PartialEq)]
pub struct SpanRecord {
    pub trace_id: String,
    pub span_id: String,
    pub name: String,
    pub start_unix_nano: u64,
    pub end_unix_nano: u64,
    pub status_code: u8,
    pub attributes: Vec<(String, Value)>,
}

/// The poison predicate: a record is valid when it carries the span's
/// required fields and sane timing (end ≥ start). Everything else is
/// friction — consumed once, never replayed.
pub struct SpanLaw;

impl Law<Value> for SpanLaw {
    fn valid(&self, record: &Value) -> bool {
        parse_span(record).is_some()
    }
}

/// Decode one JSON value into a [`SpanRecord`]. Accepts BOTH the compact
/// syndesi JSONL shape (`trace_id`, `name`, `status_code`, …) and the OTLP
/// resource-spans envelope (`resourceSpans[].scopeSpans[].spans[]`).
pub fn parse_span(v: &Value) -> Option<SpanRecord> {
    // OTLP envelope: recurse into resourceSpans → scopeSpans → spans[]
    if let Some(res) = v.get("resourceSpans").and_then(|r| r.as_array()) {
        for r in res {
            if let Some(scope_spans) = r.get("scopeSpans").and_then(|s| s.as_array()) {
                for ss in scope_spans {
                    if let Some(spans) = ss.get("spans").and_then(|s| s.as_array()) {
                        for sp in spans {
                            if let Some(rec) = parse_span(sp) {
                                return Some(rec);
                            }
                        }
                    }
                }
            }
        }
        return None;
    }
    let trace_id = v.get("trace_id").or_else(|| v.get("traceId"))?.as_str()?;
    let span_id = v.get("span_id").or_else(|| v.get("spanId"))?.as_str()?;
    let name = v
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let start = v
        .get("start_unix_nano")
        .or_else(|| v.get("startTimeUnixNano"))
        .and_then(|n| {
            n.as_str()
                .and_then(|s| s.parse().ok())
                .or_else(|| n.as_u64())
        })?;
    let end = v
        .get("end_unix_nano")
        .or_else(|| v.get("endTimeUnixNano"))
        .and_then(|n| {
            n.as_str()
                .and_then(|s| s.parse().ok())
                .or_else(|| n.as_u64())
        })?;
    if end < start {
        return None; // a span that ends before it starts is poison
    }
    let status_code = v
        .get("status_code")
        .and_then(|s| s.as_u64())
        .unwrap_or_else(|| {
            v.get("status")
                .and_then(|s| s.get("code"))
                .and_then(|c| c.as_u64())
                .unwrap_or(0)
        }) as u8;
    let mut attributes = Vec::new();
    if let Some(attrs) = v.get("attributes") {
        if let Some(obj) = attrs.as_object() {
            for (k, val) in obj {
                attributes.push((k.clone(), val.clone()));
            }
        } else if let Some(arr) = attrs.as_array() {
            // OTLP shape: [{"key": "k", "value": {"stringValue": "v"}}]
            for item in arr {
                let k = item
                    .get("key")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let val = item
                    .get("value")
                    .and_then(|x| {
                        x.get("stringValue")
                            .cloned()
                            .or_else(|| x.get("intValue").cloned())
                    })
                    .unwrap_or(Value::Null);
                if !k.is_empty() {
                    attributes.push((k, val));
                }
            }
        }
    }
    Some(SpanRecord {
        trace_id: trace_id.to_string(),
        span_id: span_id.to_string(),
        name,
        start_unix_nano: start,
        end_unix_nano: end,
        status_code,
        attributes,
    })
}

/// Ingest JSONL lines into the log, append-only. Returns the poison list —
/// malformed records are NOT appended (invariant 6), each returned once.
pub fn ingest(log: &mut Log<Value>, lines: &[String]) -> Vec<String> {
    let mut poison = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(v) if SpanLaw.valid(&v) => log.push(v),
            Ok(v) => poison.push(format!("invalid span: {v}")),
            Err(e) => poison.push(format!("undecodable: {e}")),
        }
    }
    poison
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(ok: bool) -> String {
        let status = if ok { 1 } else { 2 };
        format!(
            r#"{{"trace_id":"t1","span_id":"s1","name":"verify.V1","start_unix_nano":"100","end_unix_nano":"200","status_code":{status},"verdict":"PASS"}}"#,
        )
    }

    #[test]
    fn valid_span_appends_poison_does_not() {
        let mut log = Log::new();
        let mut lines = vec![line(true), line(true)];
        lines.push("this is not json".to_string());
        lines.push(r#"{"trace_id":"t2","span_id":"s2","name":"bad","start_unix_nano":"200","end_unix_nano":"100"}"#.to_string());
        lines.push(r#"{"name":"missing ids"}"#.to_string());
        let poison = ingest(&mut log, &lines);
        assert_eq!(log.len(), 2, "only valid spans append");
        assert_eq!(poison.len(), 3, "poison is surfaced, not dropped silently");
        // order preserved (invariant 4)
        let first = parse_span(log.get(0).unwrap()).unwrap();
        assert_eq!(first.name, "verify.V1");
        assert_eq!(first.status_code, 1);
        // the law agrees with the parser
        assert!(SpanLaw.valid(log.get(0).unwrap()));
    }

    #[test]
    fn parses_the_otlp_envelope() {
        let env = r#"{"resourceSpans":[{"resource":{"attributes":[]},"scopeSpans":[{"scope":{"name":"syndesi.harness"},"spans":[{"traceId":"t9","spanId":"s9","name":"harness.generate","startTimeUnixNano":"1","endTimeUnixNano":"2","status":{"code":1},"attributes":[{"key":"context_bytes","value":{"stringValue":"123"}}]}]}]}]}"#;
        let v: Value = serde_json::from_str(env).unwrap();
        let rec = parse_span(&v).expect("envelope decodes");
        assert_eq!(rec.trace_id, "t9");
        assert_eq!(rec.name, "harness.generate");
        assert_eq!(rec.attributes[0].0, "context_bytes");
    }

    #[test]
    fn backward_timing_is_poison() {
        let v: Value = serde_json::from_str(
            r#"{"trace_id":"t","span_id":"s","start_unix_nano":"9","end_unix_nano":"1"}"#,
        )
        .unwrap();
        assert!(parse_span(&v).is_none());
        assert!(!SpanLaw.valid(&v));
    }
}
