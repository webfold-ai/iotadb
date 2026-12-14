//! **Distributed shuffle closure** — `GossipLog` broadcast + `fold_group` order-free merge = distributed
//! GROUP BY without a coordinator. Each node broadcasts its partial fold result to a gossip topic;
//! every node receives all partials and merges them locally. The streaming law (`Substrate/Collapse.
//! streaming_law`) guarantees bit-exact convergence regardless of arrival order.
//!
//! # Usage
//! ```ignore
//! // On each node:
//! let mut acc = Table::new();
//! fold_group(&mut acc, local_rows, |a, b| a + b);
//! // Broadcast partial
//! shuffle::publish_kv(&mut gossip, &acc).await?;
//! // Collect from all peers
//! shuffle::collect_kv(&gossip, &mut group, &mut acc).await;
//! // Now `acc` holds the global result (converged across the mesh)
//! ```

use super::gossip::GossipLog;
use super::{fold_group, ConsumerGroup, Law};
use crate::masq::Bytes;
use wirefold::Table;

// ── wire format for partial fold tables ─────────────────────────────────────────────────────────
//
// An NDJSON-like line per entry: `{"k":"<key>","v":<value>}\n`. Simple, debuggable, no serde dep.
// The same shape `http.rs` already uses for fold ingest. Keys are escaped strings; values are i64.

/// Serialize a `Table<String, i64>` (a fold result) into NDJSON bytes — one `{"k":"<key>","v":<val>}`
/// per row, matching the same line shape `http.rs` already parses for fold ingest.
pub fn serialize_kv(table: &Table<String, i64>) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in table.iter() {
        let key = crate::http::json_escape(k.as_str());
        out.extend_from_slice(format!("{{\"k\":{key},\"v\":{v}}}\n").as_bytes());
    }
    out
}

/// Deserialize NDJSON lines back into (key, value) pairs — the inverse of [`serialize_kv`].
pub fn parse_kv_line(line: &str) -> Option<(String, i64)> {
    let key = parse_str_field(line, "\"k\":\"")?;
    let val = parse_i64_field(line, "\"v\":")?;
    Some((key, val))
}

/// Parse a quoted string field out of a JSON line (same as `http.rs`'s `parse_str_field`).
fn parse_str_field(line: &str, pat: &str) -> Option<String> {
    let start = line.find(pat)? + pat.len();
    let mut out = String::new();
    let mut chars = line[start..].chars();
    loop {
        match chars.next()? {
            '\\' => out.extend(chars.next()),
            '"' => break,
            c => out.push(c),
        }
    }
    Some(out)
}

/// Parse an i64 field (`"pat"N`) out of a JSON line.
fn parse_i64_field(line: &str, pat: &str) -> Option<i64> {
    let start = line.find(pat)? + pat.len();
    let rest = line[start..].trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

// ── distribute / collect ────────────────────────────────────────────────────────────────────────

/// Publish a `Table<String, i64>` (a partial fold result) to a gossip topic. Every peer on the topic
/// receives it and can merge it into their own accumulator via [`collect_kv`].
pub async fn publish_kv(
    gossip: &mut GossipLog,
    partial: &Table<String, i64>,
) -> Result<(), super::gossip::GossipError> {
    let bytes = serialize_kv(partial);
    gossip.publish(Bytes::from(bytes)).await
}

/// Deserialize a partial fold from raw bytes and merge into `acc` via the sum monoid (order-free).
/// This is the synchronous (non-gossip) path for direct benchmarks and in-process testing — the same
/// merge logic `collect_kv` uses after deserializing gossip payloads.
pub fn merge_kv_bytes(bytes: &[u8], acc: &mut Table<String, i64>) -> usize {
    let text = String::from_utf8_lossy(bytes);
    let rows: Vec<(String, i64)> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(parse_kv_line)
        .collect();
    let n = rows.len();
    if n > 0 {
        fold_group(acc, rows, |a, b| a + b);
    }
    n
}

/// Poll a `ConsumerGroup` on a `GossipLog` for incoming partial fold results and merge them into
/// `acc` via the sum monoid (order-free). Returns the number of partials merged.
pub async fn collect_kv(
    gossip: &GossipLog,
    group: &mut ConsumerGroup,
    acc: &mut Table<String, i64>,
) -> usize {
    let law = kv_json_law();
    let (valid, _poison) = gossip.poll(group, &law).await;
    let mut count = 0;
    for bytes in &valid {
        let text = String::from_utf8_lossy(bytes);
        let rows: Vec<(String, i64)> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(parse_kv_line)
            .collect();
        if !rows.is_empty() {
            fold_group(acc, rows, |a, b| a + b);
            count += 1;
        }
    }
    count
}

/// A `Law` that accepts any record containing at least one parseable `{"k":"...","v":N}` line.
fn kv_json_law() -> impl Law<Bytes> {
    move |record: &Bytes| {
        let text = String::from_utf8_lossy(record);
        text.lines().any(|l| parse_kv_line(l).is_some())
    }
}

// ── helpers ─────────────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn serialize_deserialize_round_trips() {
        let mut table = Table::new();
        table.put("a".to_string(), 1i64);
        table.put("b".to_string(), 2i64);
        table.put("c".to_string(), 3i64);
        let bytes = serialize_kv(&table);
        let text = String::from_utf8(bytes).unwrap();
        let mut recovered: HashMap<String, i64> = HashMap::new();
        for line in text.lines() {
            if let Some((k, v)) = parse_kv_line(line) {
                *recovered.entry(k).or_insert(0) += v;
            }
        }
        assert_eq!(recovered.get("a"), Some(&1));
        assert_eq!(recovered.get("b"), Some(&2));
        assert_eq!(recovered.get("c"), Some(&3));
        assert_eq!(recovered.len(), 3);
    }

    #[test]
    fn parse_handles_escaped_strings() {
        let line = r#"{"k":"hello \"world\"","v":42}"#;
        let (k, v) = parse_kv_line(line).unwrap();
        assert_eq!(k, "hello \"world\"");
        assert_eq!(v, 42);
    }

    #[test]
    fn parse_handles_negative_values() {
        let line = r#"{"k":"loss","v":-7}"#;
        let (k, v) = parse_kv_line(line).unwrap();
        assert_eq!(k, "loss");
        assert_eq!(v, -7);
    }
}
