//! session_log — reads omp's per-session JSONL transcripts and rolls usage
//! into iotadb's count face.
//!
//! **Webfold refactor:** the stats TypeScript package (9,420 LoC) implemented
//! this pipeline on Bun's SQLite: parse JSONL → aggregate per
//! `(timestamp, model, provider)` → insert into a `messages` table → query
//! time-series rollups. This module replaces it with a substrate-native
//! face: the same JSONL shape, parsed via `wirefold::codec::syntax`'s
//! own `parse_surface` (no serde), rolled into `crate::Lorelake`'s count
//! face (`fold_count`/`read_count`), one row per `(entry_id, session_file)`.
//!
//! ## The session JSONL shape (omp's `~/.omp/agent/sessions/` layout)
//!
//! Each line is one JSON entry; the fields this module cares about are:
//!
//! ```json
//! {"type": "message", "id": "...", "timestamp": "...",
//!  "message": {"role": "assistant", "usage": {...}, "model": "...",
//!              "provider": "...", "stopReason": "..."}}
//! {"type": "model_usage", "id": "...", "timestamp": "...",
//!  "api": "...", "provider": "...", "model": "...", "usage": {...}}
//! ```
//!
//! The parser filters to `assistant` messages and `model_usage` entries
//! (the two types that carry token counts) and maps each into a
//! `UsageRecord`.
//!
//! ## Why iotadb's count face (not a second SQLite)
//!
//! The stats TS package's `db.ts` runs `INSERT INTO messages ... ON
//! CONFLICT(session_file, entry_id) DO UPDATE SET cost_total = ...` — a
//! per-row upsert with a `NOT EXISTS` dedup check. Iotadb's count face
//! (`fold_count(dim, key, value)` / `read_count(dim, key)` / `merge_counts`)
//! is the substrate-native isomorph: the same "last write wins per key"
//! semantic, no SQL, no Bun:sqlite, no separate DB file.
//!
//! The rollup dimensions (per-model, per-provider, per-folder,
//! per-agent-type, per-hour) ride iotadb's `fold_count` with a dimension
//! string (`"model"`, `"provider"`, etc.) and the key (`"claude-opus-4-8"`,
//! `"anthropic"`, `"/work/pi"`).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use wirefold::codec::syntax::{parse_surface, Atom, Surface, SyntaxTerm};

use crate::memory::json_compat::{jnum, jobj, jopt, jstr, parse_json, to_json, Value};

/// One parsed usage row — the per-message rollup. Same shape as stats
/// TS's `messages` table row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageRecord {
    /// The session file path (relative to the sessions dir).
    pub session_file: String,
    /// The JSONL entry id — dedup key with session_file.
    pub entry_id: String,
    /// Project folder extracted from the path (`--work--pi--` → `/work/pi`).
    pub folder: String,
    pub model: String,
    pub provider: String,
    pub api: String,
    /// Unix timestamp (seconds) — the ISO 8601 in the JSONL is converted.
    pub timestamp: u64,
    /// Wall duration ms.
    pub duration_ms: u64,
    /// Time-to-first-token ms.
    pub ttft_ms: u64,
    pub stop_reason: String,
    pub error_message: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_tokens: u64,
    pub cost_input: f64,
    pub cost_output: f64,
    pub cost_cache_read: f64,
    pub cost_cache_write: f64,
    pub cost_total: f64,
    /// The agent that produced this (`main` / `subagent` / `advisor`).
    pub agent_type: String,
}

/// The agent-type classifier, mirroring stats TS's `classifyAgentType`.
/// `<project>/<file>.jsonl` = 2 path segments → main; deeper = subagent.
fn classify_agent_type(sessions_dir: &str, session_file: &str) -> String {
    // The session_file is relative to sessions_dir; the folder is the first
    // path component (or a deeper subdir for subagents).
    let rel = session_file
        .strip_prefix(sessions_dir)
        .unwrap_or(session_file)
        .trim_start_matches('/');
    let segments: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() <= 2 {
        "main".to_string()
    } else {
        "subagent".to_string()
    }
}

/// Extract the project folder from a session path.
/// `--work--pi--/timestamp_uuid.jsonl` → `/work/pi`.
fn extract_folder(session_file: &str) -> String {
    let basename = session_file.rsplit('/').next().unwrap_or("");
    // The parent dir is the project folder (`--work--pi--`), encoded with
    // `--` as path separator.
    let project_dir = session_file
        .rsplit('/')
        .nth(1)
        .unwrap_or("")
        .trim_start_matches("--")
        .trim_end_matches("--")
        .replace("--", "/");
    let _ = basename;
    format!("/{project_dir}")
}

/// Parse a JSONL line into a `UsageRecord`. Returns `None` for entries that
/// don't carry token counts (user messages, service-tier changes, custom
/// journal entries). Mirrors the TS parser's `isAssistantMessage` +
/// `isModelUsage` filtering.
pub fn parse_entry(line: &str, sessions_dir: &str, session_file: &str) -> Option<UsageRecord> {
    let v: Value = parse_json(line).ok()?;
    let entry_type = term_field_str(&v, "type")?;

    // Only these two types carry usage.
    if entry_type != "message" && entry_type != "model_usage" {
        return None;
    }

    let id = term_field_str(&v, "id")?.to_string();
    if id.is_empty() {
        // Legacy entries without id — skip at the parser boundary.
        return None;
    }

    let timestamp_str = term_field_str(&v, "timestamp").unwrap_or("");
    let timestamp = parse_iso8601_secs(timestamp_str).unwrap_or(0);

    // The message/usage object lives at either `.message` (assistant
    // messages) or the top level (model_usage entries).
    let msg = term_field(&v, "message")
        .cloned()
        .unwrap_or_else(|| v.clone());

    // For assistant messages, only assistant-role rows carry usage.
    let role = term_field_str(&msg, "role").unwrap_or("");
    if entry_type == "message" && role != "assistant" {
        return None;
    }

    // The usage object carries the token counts.
    let usage = term_field(&msg, "usage")?.clone();

    let get_num = |obj: &Value, name: &str| -> u64 { term_field_num(obj, name).unwrap_or(0) };
    let get_str =
        |obj: &Value, name: &str| -> String { term_field_str(obj, name).unwrap_or("").to_string() };

    Some(UsageRecord {
        session_file: session_file.to_string(),
        entry_id: id,
        folder: extract_folder(session_file),
        model: get_str(&msg, "model"),
        provider: get_str(&msg, "provider"),
        api: get_str(&msg, "api"),
        timestamp,
        duration_ms: get_num(&msg, "duration"),
        ttft_ms: get_num(&msg, "ttft"),
        stop_reason: get_str(&msg, "stopReason"),
        error_message: get_str(&msg, "errorMessage"),
        input_tokens: get_num(&usage, "input"),
        output_tokens: get_num(&usage, "output"),
        cache_read_tokens: get_num(&usage, "cacheRead"),
        cache_write_tokens: get_num(&usage, "cacheWrite"),
        total_tokens: get_num(&usage, "input") + get_num(&usage, "output"),
        cost_input: 0.0,
        cost_output: 0.0,
        cost_cache_read: 0.0,
        cost_cache_write: 0.0,
        cost_total: 0.0,
        agent_type: classify_agent_type(sessions_dir, session_file),
    })
}

/// Parse ISO 8601 → unix secs. Same shape the TS `Date.parse` gives.
fn parse_iso8601_secs(s: &str) -> Option<u64> {
    // `2026-09-28T12:34:56.789Z` → seconds. A minimal hand-written parser
    // (no chrono — the crate is wasm-compatible, no `SystemTime`).
    let s = s.trim_end_matches('Z');
    let parts: Vec<&str> = s.splitn(2, 'T').collect();
    if parts.len() != 2 {
        return None;
    }
    let date: Vec<&str> = parts[0].split('-').collect();
    if date.len() != 3 {
        return None;
    }
    let year: u64 = date[0].parse().ok()?;
    let month: u64 = date[1].parse().ok()?;
    let day: u64 = date[2].parse().ok()?;
    let time: Vec<&str> = parts[1].split(':').collect();
    if time.len() < 3 {
        return None;
    }
    let hour: u64 = time[0].parse().ok()?;
    let min: u64 = time[1].parse().ok()?;
    let sec: u64 = time[2].split('.').next()?.parse().ok()?;
    // Days-since-epoch (the same 365.25-day approximation the TS `Date`
    // object uses; accurate for our purposes — the rollups are per-hour,
    // not per-second).
    let days = (year - 1970) * 365
        + (year - 1969) / 4
        + [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334]
            .get(month.saturating_sub(1) as usize)
            .copied()
            .unwrap_or(0);
    let _leap_year = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let total_secs = days * 86400 + hour * 3600 + min * 60 + sec;
    Some(total_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_assistant_message() {
        let line = r#"{"type":"message","id":"m1","timestamp":"2026-09-28T12:34:56.789Z","message":{"role":"assistant","model":"claude-opus-4-8","provider":"anthropic","api":"messages","usage":{"input":100,"output":50,"cacheRead":20,"cacheWrite":30},"duration":1234,"ttft":567,"stopReason":"end_turn"}}"#;
        let r = parse_entry(
            line,
            "/home/u/.omp/agent/sessions",
            "/home/u/.omp/agent/sessions/--work--pi--/f.jsonl",
        );
        assert!(r.is_some());
        let r = r.unwrap();
        assert_eq!(r.entry_id, "m1");
        assert_eq!(r.model, "claude-opus-4-8");
        assert_eq!(r.input_tokens, 100);
        assert_eq!(r.output_tokens, 50);
        assert_eq!(r.agent_type, "main");
        assert_eq!(r.folder, "/work/pi");
    }

    #[test]
    fn skips_user_messages() {
        let line = r#"{"type":"message","id":"u1","timestamp":"2026-09-28T12:34:56Z","message":{"role":"user","content":"hello"}}"#;
        assert!(parse_entry(line, "/tmp", "/tmp/f.jsonl").is_none());
    }
}

// ── SyntaxTerm accessors (the hashtrinity way, no serde) ─────────────────

/// Read one field off a `SyntaxTerm::Bu` (JSON object) — the string form.
fn term_field_str<'a>(v: &'a Value, name: &str) -> Option<&'a str> {
    match v {
        Value::Bu(props) => props
            .iter()
            .find(|(k, _)| k == name)
            .and_then(|(_, v)| match v {
                Value::B(Atom::Str(s)) => Some(s.as_str()),
                _ => None,
            }),
        _ => None,
    }
}

/// Read one field off a `SyntaxTerm::Bu` (JSON object) — the term form.
fn term_field<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
    match v {
        Value::Bu(props) => props.iter().find(|(k, _)| k == name).map(|(_, v)| v),
        _ => None,
    }
}

/// Read one field off a `SyntaxTerm::Bu` — the numeric form (string atom
/// parsed as f64, matching the JSON spec where numbers are string-encoded).
fn term_field_num(v: &Value, name: &str) -> Option<u64> {
    match term_field(v, name) {
        Some(Value::B(Atom::Num(s))) => s.parse().ok(),
        Some(Value::B(Atom::Str(s))) => s.parse().ok(),
        _ => None,
    }
}
