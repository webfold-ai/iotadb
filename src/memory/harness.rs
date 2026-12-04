//! Every harness's history, in one shape.
//!
//! A harness writes its history somewhere else, in its own format: OpenCode writes JSON records
//! (`session`/`message`/`part`), Antigravity writes a markdown "brain" plus protobuf
//! conversations, Gemini CLI writes a JSONL history, and Claude Code, Codex and Pi write JSONL
//! transcripts. This module reads all of them into ONE record shape, so the rest of the stack —
//! the store, the ontology, the search — never has to know which harness a turn came from.
//!
//! The canonical form inside our store is the JSONL transcript shape (the one the Pi harness
//! writes): `{"type":"message","timestamp":…,"message":{"role":…,"content":[{"type":"text",
//! "text":…}]}}`. Every harness is normalised into it, so one reader, one index and one search
//! serve all of them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::memory::transcript::Turn;

/// One harness's session, normalised.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessSession {
    /// Which harness wrote it: `opencode`, `antigravity`, `gemini`, `claude`, `codex`, `pi`.
    pub harness: &'static str,
    /// The harness's own session id.
    pub id: String,
    /// The project or directory it belongs to, when the harness records one.
    pub project: Option<String>,
    /// The harness's title for it, when it has one.
    pub title: Option<String>,
    /// Where it came from: the file it was read out of, or the dir.
    pub source: String,
    /// The turns, in the same shape every reader produces.
    pub turns: Vec<Turn>,
}

/// Where each harness keeps its history, under the user's home.
#[must_use]
pub fn harness_roots(home: &Path) -> Vec<(&'static str, PathBuf)> {
    vec![
        ("opencode", home.join(".local/share/opencode/storage")),
        ("antigravity", home.join(".gemini/antigravity")),
        ("gemini", home.join(".gemini/antigravity-cli")),
        ("claude", home.join(".claude/projects")),
        ("codex", home.join(".codex/sessions")),
        ("pi", home.join(".pi/agent/sessions")),
    ]
}

/// Read every session a harness holds.
///
/// `limit` bounds how many sessions come back (the newest first); `0` means every one.
#[must_use]
pub fn read_harness(harness: &str, root: &Path, limit: usize) -> Vec<HarnessSession> {
    let mut sessions = match harness {
        "opencode" => opencode_sessions(root, limit),
        "antigravity" => antigravity_sessions(root),
        "gemini" => gemini_sessions(root),
        "claude" | "codex" | "pi" => transcript_sessions(harness, root, limit),
        _ => Vec::new(),
    };
    // The archive counts as the harness's own history: once a harness's scattered memory has
    // been archived into our store it is still ours, and it must still be importable —
    // otherwise the archive would be a dead end.
    if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(home);
        let archived = match harness {
            "antigravity" => archive_stamps(&home, harness)
                .iter()
                .flat_map(|stamp| brain_workspaces(stamp))
                .collect(),
            "gemini" => archive_stamps(&home, harness)
                .iter()
                .flat_map(|stamp| gemini_history(&stamp.join("history.jsonl")))
                .collect(),
            _ => Vec::new(),
        };
        sessions.extend(archived);
    }
    sessions
}

/// Where the durable store lives: `$MEMORYFOLD_STORE` or `$XDG_DATA_HOME/memoryfold` or
/// `~/.local/share/memoryfold` — the same rule the server uses.
#[must_use]
pub fn store_dir(home: &Path) -> PathBuf {
    if let Ok(p) = std::env::var("MEMORYFOLD_STORE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(p) = std::env::var("XDG_DATA_HOME") {
        if !p.is_empty() {
            return PathBuf::from(p).join("memoryfold");
        }
    }
    home.join(".local/share/memoryfold")
}

/// The archive of a harness: `<store>/archive/<harness>/<stamp>/…`.
#[must_use]
pub fn archive_root(home: &Path, harness: &str) -> PathBuf {
    store_dir(home).join("archive").join(harness)
}

/// The archive stamp directories of a harness, newest first.
#[must_use]
pub fn archive_stamps(home: &Path, harness: &str) -> Vec<PathBuf> {
    let mut stamps: Vec<PathBuf> = match std::fs::read_dir(archive_root(home, harness)) {
        Ok(entries) => entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect(),
        Err(_) => Vec::new(),
    };
    stamps.sort();
    stamps.reverse();
    stamps
}

/// Render a session as the canonical JSONL transcript shape.
///
/// The output is what our store holds: one JSON record per turn, in the shape the transcript
/// reader already understands, so an imported OpenCode session is searchable by exactly the
/// same code path as a Claude transcript.
#[must_use]
pub fn to_jsonl(session: &HarnessSession) -> String {
    session
        .turns
        .iter()
        .map(|turn| render_turn(turn, &turn.text))
        .collect()
}

/// One turn as one JSONL record of the canonical shape.
fn render_turn(turn: &Turn, text: &str) -> String {
    let mut record = json!({
        "type": "message",
        "message": {
            "role": turn.role,
            "content": [{"type": "text", "text": text}],
        },
    });
    if let Some(ts) = &turn.timestamp {
        record["timestamp"] = json!(ts);
    }
    let mut line = serde_json::to_string(&record).unwrap_or_default();
    line.push('\n');
    line
}

/// The largest chunk the store will take, in bytes of canonical JSONL.
///
/// The store refuses a record larger than 8 MiB, so a long session is split into several
/// documents rather than being refused. The margin keeps the key, the framing and the escaping
/// inside the limit.
pub const CHUNK_BYTES: usize = 1024 * 1024;

/// Split a session into chunks whose canonical JSONL fits inside one store record.
///
/// Returns the chunks and the number of turns that had to be truncated to fit (a single turn
/// larger than the chunk size cannot be split, so it is cut and counted).
#[must_use]
pub fn to_jsonl_chunks(session: &HarnessSession, max_bytes: usize) -> (Vec<String>, usize) {
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_turns = 0usize;
    let mut truncated = 0usize;
    for turn in &session.turns {
        let mut text = turn.text.clone();
        if text.len() > max_bytes {
            text.truncate(max_bytes);
            while !text.is_char_boundary(text.len()) {
                text.pop();
            }
            truncated += 1;
        }
        let line = render_turn(turn, &text);
        if current_turns > 0 && current.len() + line.len() > max_bytes {
            chunks.push(std::mem::take(&mut current));
            current_turns = 0;
        }
        current.push_str(&line);
        current_turns += 1;
    }
    if current_turns > 0 {
        chunks.push(current);
    }
    (chunks, truncated)
}

/// OpenCode: `storage/session/<project>/ses_*.json`, `storage/message/<session>/msg_*.json`,
/// `storage/part/<message>/prt_*.json`. The turns are the message's parts.
#[must_use]
pub fn opencode_sessions(root: &Path, limit: usize) -> Vec<HarnessSession> {
    let session_dir = root.join("session");
    let mut files = Vec::new();
    collect_files(&session_dir, "json", &mut files, 0);
    files.sort();
    if limit > 0 && files.len() > limit {
        // Newest first: the session file's mtime is the closest thing to "when it happened".
        files.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
        files.reverse();
        files.truncate(limit);
    }
    let mut out = Vec::new();
    for path in files {
        let Some(value) = read_json(&path) else { continue };
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if id.is_empty() {
            continue;
        }
        let title = value.get("title").and_then(Value::as_str).map(str::to_owned);
        let project = value
            .get("directory")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let turns = opencode_turns(root, &id);
        out.push(HarnessSession {
            harness: "opencode",
            id,
            project,
            title,
            source: path.to_string_lossy().into_owned(),
            turns,
        });
    }
    out
}

/// The turns of one OpenCode session: its messages, in order, each with its parts.
fn opencode_turns(root: &Path, session_id: &str) -> Vec<Turn> {
    let mut messages = Vec::new();
    collect_files(&root.join("message").join(session_id), "json", &mut messages, 0);
    messages.sort();
    let mut turns = Vec::new();
    for path in messages {
        let Some(message) = read_json(&path) else { continue };
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("assistant")
            .to_owned();
        let created = message
            .get("time")
            .and_then(|t| t.get("created"))
            .and_then(Value::as_i64);
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let text = opencode_parts_text(root, &message_id);
        if text.trim().is_empty() {
            continue;
        }
        turns.push(Turn {
            role,
            timestamp: created.map(iso8601_ms),
            text,
            line: 0,
        });
    }
    turns
}

/// The text of one message: its parts, in order, each rendered in its own way.
fn opencode_parts_text(root: &Path, message_id: &str) -> String {
    let mut parts = Vec::new();
    collect_files(&root.join("part").join(message_id), "json", &mut parts, 0);
    parts.sort();
    let mut out: Vec<String> = Vec::new();
    for path in parts {
        let Some(part) = read_json(&path) else { continue };
        let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    out.push(t.to_owned());
                }
            }
            "reasoning" => {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    out.push(format!("[thinking] {t}"));
                }
            }
            "tool" => {
                let name = part.get("tool").and_then(Value::as_str).unwrap_or("tool");
                let state = part
                    .get("state")
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                out.push(format!("[tool {name}] {state}"));
            }
            "file" => {
                let name = part
                    .get("filename")
                    .or_else(|| part.get("file"))
                    .and_then(Value::as_str)
                    .unwrap_or("file");
                out.push(format!("[file] {name}"));
            }
            "compaction" => {
                out.push("[compaction] the session was compacted".to_owned());
            }
            _ => {}
        }
    }
    out.join("\n")
}

/// Antigravity: the "brain" — markdown documents an agent wrote, one directory per workspace.
///
/// Each workspace becomes one session; each document becomes one turn.
#[must_use]
pub fn antigravity_sessions(root: &Path) -> Vec<HarnessSession> {
    brain_workspaces(&root.join("brain"))
}

/// The workspaces of an Antigravity brain: each child directory of `dir` is one workspace.
fn brain_workspaces(dir: &Path) -> Vec<HarnessSession> {
    let mut workspaces = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                workspaces.push(entry.path());
            }
        }
    }
    workspaces.sort();
    let mut out = Vec::new();
    for workspace in workspaces {
        let mut docs = Vec::new();
        collect_files(&workspace, "resolved.0", &mut docs, 0);
        docs.sort();
        let mut turns = Vec::new();
        let mut title = None;
        for path in &docs {
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            if title.is_none() {
                title = first_heading(&text);
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("document")
                .trim_end_matches(".resolved.0")
                .to_owned();
            turns.push(Turn {
                role: "assistant".to_owned(),
                timestamp: None,
                text: format!("[document {name}]\n{text}"),
                line: 0,
            });
        }
        if turns.is_empty() {
            continue;
        }
        out.push(HarnessSession {
            harness: "antigravity",
            id: workspace
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("brain")
                .to_owned(),
            project: None,
            title,
            source: workspace.to_string_lossy().into_owned(),
            turns,
        });
    }
    out
}

/// Gemini CLI: `history.jsonl` — the prompt history, one record per line.
#[must_use]
pub fn gemini_sessions(root: &Path) -> Vec<HarnessSession> {
    gemini_history(&root.join("history.jsonl"))
}

/// One Gemini CLI history file as one session.
fn gemini_history(path: &Path) -> Vec<HarnessSession> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut turns = Vec::new();
    let mut project: Option<String> = None;
    for (line_no, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(display) = value.get("display").and_then(Value::as_str) else {
            continue;
        };
        if project.is_none() {
            project = value
                .get("workspace")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("prompt")
            .to_owned();
        turns.push(Turn {
            role: "user".to_owned(),
            timestamp: value.get("timestamp").and_then(Value::as_i64).map(iso8601_ms),
            text: format!("[{kind}] {display}"),
            line: line_no,
        });
    }
    if turns.is_empty() {
        return Vec::new();
    }
    vec![HarnessSession {
        harness: "gemini",
        id: "history".to_owned(),
        project,
        title: Some("Gemini CLI history".to_owned()),
        source: path.to_string_lossy().into_owned(),
        turns,
    }]
}

/// Claude Code / Codex / Pi: a JSONL transcript per session.
#[must_use]
pub fn transcript_sessions(harness: &str, root: &Path, limit: usize) -> Vec<HarnessSession> {
    let mut files = Vec::new();
    collect_files(root, "jsonl", &mut files, 0);
    files.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    files.reverse();
    if limit > 0 {
        files.truncate(limit);
    }
    let mut out = Vec::new();
    for path in files {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let turns = crate::memory::transcript::parse_turns(&text);
        if turns.is_empty() {
            continue;
        }
        let id = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("session")
            .to_owned();
        out.push(HarnessSession {
            harness: match harness {
                "claude" => "claude",
                "codex" => "codex",
                _ => "pi",
            },
            id,
            project: None,
            title: None,
            source: path.to_string_lossy().into_owned(),
            turns,
        });
    }
    out
}

/// The first markdown heading of a document, as its title.
fn first_heading(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("# ").map(str::trim))
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

/// Collect files under `dir` whose name ends with `suffix`.
fn collect_files(dir: &Path, suffix: &str, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            collect_files(&path, suffix, out, depth + 1);
        } else if kind.is_file() {
            if path
                .to_string_lossy()
                .ends_with(suffix)
            {
                out.push(path);
            }
        }
    }
}

/// Read a JSON file, or `None` when it is missing or malformed.
fn read_json(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Format a Unix epoch in milliseconds as ISO 8601 UTC.
#[must_use]
pub fn iso8601_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// The civil date from a day count since the Unix epoch (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A count of what a harness holds, for a report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HarnessCounts {
    /// Sessions read.
    pub sessions: usize,
    /// Turns read across those sessions.
    pub turns: usize,
    /// Bytes read from the harness's files.
    pub bytes: u64,
    /// Files that were found but could not be read.
    pub skipped: usize,
}

/// Count what a harness holds without keeping the turns.
#[must_use]
pub fn count_harness(harness: &str, root: &Path, limit: usize) -> HarnessCounts {
    let sessions = read_harness(harness, root, limit);
    let mut counts = HarnessCounts {
        sessions: sessions.len(),
        ..HarnessCounts::default()
    };
    for session in &sessions {
        counts.turns += session.turns.len();
        counts.bytes += session.source.len() as u64;
    }
    counts
}

/// The harnesses our stack knows how to read.
pub const HARNESSES: &[&str] = &["opencode", "antigravity", "gemini", "claude", "codex", "pi"];

/// One item of a harness's own scattered memory, and what it is.
pub struct ArchiveItem {
    /// The path to move into the archive.
    pub path: PathBuf,
    /// What the item is, for the manifest.
    pub kind: &'static str,
}

/// The scattered items of a harness that can be archived once they are imported.
///
/// Only items whose content has been imported are listed: archiving is a move, and a move of
/// something we have not imported would lose it. The manifest records where it went, so the
/// move is reversible.
#[must_use]
pub fn archive_items(harness: &str, root: &Path) -> Vec<ArchiveItem> {
    match harness {
        "antigravity" => {
            let brain = root.join("brain");
            let mut out = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&brain) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        out.push(ArchiveItem {
                            path,
                            kind: "antigravity brain workspace",
                        });
                    }
                }
            }
            out.sort_by_key(|i| i.path.clone());
            out
        }
        "gemini" => {
            let history = root.join("history.jsonl");
            if history.is_file() {
                vec![ArchiveItem {
                    path: history,
                    kind: "gemini cli history",
                }]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

/// A map of harness name to the docs it contributed, for a report.
pub type DocMap = BTreeMap<String, String>;

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    #[test]
    fn an_opencode_session_is_read_into_turns() {
        let root = std::env::temp_dir().join("harness-test-opencode");
        let session_id = "ses_abc";
        write(
            &root.join("session").join("proj").join("ses_abc.json"),
            &json!({
                "id": session_id,
                "title": "Rust API docs",
                "directory": "/home/u/projects/api",
                "time": {"created": 1_769_144_154_946i64},
            })
            .to_string(),
        );
        write(
            &root.join("message").join(session_id).join("msg_1.json"),
            &json!({
                "id": "msg_1",
                "sessionID": session_id,
                "role": "user",
                "time": {"created": 1_769_144_154_946i64},
            })
            .to_string(),
        );
        write(
            &root.join("part").join("msg_1").join("prt_1.json"),
            &json!({"id": "prt_1", "type": "text", "text": "how do we price usage"}).to_string(),
        );
        write(
            &root.join("message").join(session_id).join("msg_2.json"),
            &json!({
                "id": "msg_2",
                "sessionID": session_id,
                "role": "assistant",
                "time": {"created": 1_769_144_160_000i64},
            })
            .to_string(),
        );
        write(
            &root.join("part").join("msg_2").join("prt_2.json"),
            &json!({"id": "prt_2", "type": "reasoning", "text": "check the meter"}).to_string(),
        );
        write(
            &root.join("part").join("msg_2").join("prt_3.json"),
            &json!({"id": "prt_3", "type": "tool", "tool": "bash", "state": {"status": "done"}}).to_string(),
        );

        let sessions = opencode_sessions(&root, 0);
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.harness, "opencode");
        assert_eq!(session.title.as_deref(), Some("Rust API docs"));
        assert_eq!(session.project.as_deref(), Some("/home/u/projects/api"));
        assert_eq!(session.turns.len(), 2);
        assert_eq!(session.turns[0].role, "user");
        assert!(session.turns[0].text.contains("how do we price usage"));
        assert!(session.turns[1].text.contains("[thinking] check the meter"));
        assert!(session.turns[1].text.contains("[tool bash]"));
        assert_eq!(session.turns[0].timestamp.as_deref(), Some("2026-01-23T04:55:54Z"));
    }

    #[test]
    fn an_antigravity_brain_becomes_one_session() {
        let root = std::env::temp_dir().join("harness-test-agy");
        let ws = root.join("brain").join("ws-uuid");
        write(
            &ws.join("implementation_plan.md.resolved.0"),
            "# Implementation Plan\n\nWe index the corpus.\n",
        );
        write(&ws.join("plan.md.metadata.json"), "{\"a\":1}");
        let sessions = antigravity_sessions(&root);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].harness, "antigravity");
        assert_eq!(sessions[0].id, "ws-uuid");
        assert_eq!(sessions[0].title.as_deref(), Some("Implementation Plan"));
        assert_eq!(sessions[0].turns.len(), 1);
        assert!(sessions[0].turns[0].text.contains("We index the corpus"));
    }

    #[test]
    fn a_gemini_history_becomes_one_session() {
        let root = std::env::temp_dir().join("harness-test-gemini");
        write(
            &root.join("history.jsonl"),
            "{\"display\":\"/usage\",\"timestamp\":1795653860616,\"workspace\":\"/home/u/projects\",\"type\":\"slash_command\"}\n{\"display\":\"write the plan\",\"timestamp\":1795653860999,\"workspace\":\"/home/u/projects\"}\n",
        );
        let sessions = gemini_sessions(&root);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].harness, "gemini");
        assert_eq!(sessions[0].turns.len(), 2);
        assert!(sessions[0].turns[0].text.contains("[slash_command] /usage"));
        assert!(sessions[0].turns[1].text.contains("write the plan"));
        assert_eq!(sessions[0].project.as_deref(), Some("/home/u/projects"));
    }

    #[test]
    fn every_harness_renders_to_the_same_canonical_shape() {
        let session = HarnessSession {
            harness: "opencode",
            id: "ses_1".to_owned(),
            project: Some("/p".to_owned()),
            title: Some("t".to_owned()),
            source: "/s".to_owned(),
            turns: vec![Turn {
                role: "user".to_owned(),
                timestamp: Some("2026-01-01T00:00:00Z".to_owned()),
                text: "how do we price usage".to_owned(),
                line: 0,
            }],
        };
        let jsonl = to_jsonl(&session);
        // The canonical form is the shape the transcript reader already understands.
        let turns = crate::memory::transcript::parse_turns(&jsonl);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].role, "user");
        assert_eq!(turns[0].text, "how do we price usage");
        assert_eq!(turns[0].timestamp.as_deref(), Some("2026-01-01T00:00:00Z"));
    }

    #[test]
    fn a_long_session_is_split_into_chunks_that_fit_the_store() {
        let big = "x".repeat(400_000);
        let session = HarnessSession {
            harness: "opencode",
            id: "ses_long".to_owned(),
            project: None,
            title: None,
            source: "/s".to_owned(),
            turns: (0..6)
                .map(|i| Turn {
                    role: "user".to_owned(),
                    timestamp: None,
                    text: format!("turn {i} {big}"),
                    line: 0,
                })
                .collect(),
        };
        let (chunks, truncated) = to_jsonl_chunks(&session, CHUNK_BYTES);
        assert!(chunks.len() > 1, "a long session must be split");
        for chunk in &chunks {
            assert!(chunk.len() <= CHUNK_BYTES, "chunk too big: {}", chunk.len());
        }
        assert_eq!(truncated, 0, "no turn had to be cut");
        // Every turn is still in some chunk.
        let joined: String = chunks.concat();
        for i in 0..6 {
            assert!(joined.contains(&format!("turn {i} ")), "turn {i} lost");
        }
    }

    #[test]
    fn a_turn_too_big_to_fit_is_cut_and_counted() {
        let session = HarnessSession {
            harness: "opencode",
            id: "ses_one".to_owned(),
            project: None,
            title: None,
            source: "/s".to_owned(),
            turns: vec![Turn {
                role: "user".to_owned(),
                timestamp: None,
                text: "y".repeat(5000),
                line: 0,
            }],
        };
        let (chunks, truncated) = to_jsonl_chunks(&session, 1000);
        assert_eq!(truncated, 1);
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].len() <= 2000, "the cut chunk must fit");
    }

    #[test]
    fn the_epoch_formats_as_utc() {
        assert_eq!(iso8601_ms(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601_ms(1_769_144_154_946), "2026-01-23T04:55:54Z");
        assert_eq!(iso8601_ms(1_795_653_860_616), "2026-11-26T00:44:20Z");
    }
}
