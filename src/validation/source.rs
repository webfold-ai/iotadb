//! Where the rows come from: iotadb's own faces, and nothing else.
//!
//! Two readers, both over durable state:
//!
//! * [`lake_rows`] reads one row kind out of a lake's row face (the entity chunks are the rows);
//! * [`memory_rows`] replays a memory journal's `.kvlog` AOF into documents and records.
//!
//! Both return [`Row`]s, so the same [`crate::validation::Expectation`] checks a table, an
//! experiment record and a memory store without a per-store vocabulary.

use serde_json::Value;
use std::path::Path;

use crate::Lorelake;

use super::Row;

/// Every row of `kind` in the lake's row face, sorted by id, with `_kind` and `_id` added.
///
/// A row whose chunk is missing or is not a JSON object is skipped, not guessed at: the
/// `manifest_face_digests_match_sealed` expectation is where a missing chunk is reported.
#[must_use]
pub fn lake_rows(lake: &Lorelake, kind: &str) -> Vec<Row> {
    let mut out: Vec<(String, Row)> = Vec::new();
    for ((row_kind, id), hash) in lake.rows.iter() {
        if row_kind != kind {
            continue;
        }
        let mut bytes = Vec::new();
        if !lake.read_chunk_into(hash, &mut bytes) {
            continue;
        }
        if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) {
            let mut row: Row = map.into_iter().collect();
            row.insert("_kind".to_string(), Value::String(row_kind.clone()));
            row.insert("_id".to_string(), Value::String(id.clone()));
            out.push((id.clone(), row));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out.into_iter().map(|(_, row)| row).collect()
}

/// The documents and records of a memory journal, replayed from its AOF.
///
/// # Errors
/// Returns the journal's own error when the collection cannot be opened or replayed.
pub fn memory_rows(dir: &Path, collection: &str) -> Result<Vec<Row>, String> {
    use crate::memory::journal::{Journal, JournalEvent, KvlogJournal};

    let mut journal = KvlogJournal::open(dir, collection)?;
    let events = journal.replay()?;
    let mut out = Vec::new();
    for event in events {
        match event {
            JournalEvent::Doc {
                doc_id,
                text,
                path,
                format,
            } => {
                let mut row = Row::new();
                row.insert("kind".to_string(), Value::String("doc".to_string()));
                row.insert("doc_id".to_string(), Value::String(doc_id));
                row.insert("text".to_string(), text.map_or(Value::Null, Value::String));
                row.insert("path".to_string(), path.map_or(Value::Null, Value::String));
                row.insert("format".to_string(), Value::String(format));
                out.push(row);
            }
            JournalEvent::Record {
                id,
                decision,
                text,
                scope,
                source,
                session,
                metadata,
                ..
            } => {
                let mut row = Row::new();
                row.insert("kind".to_string(), Value::String("record".to_string()));
                row.insert("id".to_string(), Value::from(id as u64));
                row.insert(
                    "decision".to_string(),
                    Value::String(decision.name().to_string()),
                );
                row.insert("text".to_string(), Value::String(text));
                row.insert("scope".to_string(), Value::String(scope));
                row.insert(
                    "source".to_string(),
                    source.map_or(Value::Null, Value::String),
                );
                row.insert("session".to_string(), Value::from(session as u64));
                let meta: serde_json::Map<String, Value> = metadata
                    .into_iter()
                    .map(|(k, v)| (k, Value::String(v)))
                    .collect();
                row.insert("metadata".to_string(), Value::Object(meta));
                out.push(row);
            }
            JournalEvent::Forget { .. } | JournalEvent::Ledger(_) => {}
        }
    }
    Ok(out)
}
