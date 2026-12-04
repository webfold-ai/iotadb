//! Session transcripts as a searchable document tree.
//!
//! A session transcript is JSONL: one record per line, each a chat turn or a bookkeeping
//! record. Three shapes are in the wild and they differ in *where the turn's text lives*:
//!
//! - **Claude Code** — `{"type":"user"|"assistant","message":{"role":…,"content":…}}`,
//!   where `content` is a string or a block array (`text`, `thinking`, `tool_use`).
//! - **Codex** — `{"type":"response_item","payload":{"type":"message"|"agent_message",
//!   "role":…,"content":[{"type":"output_text"|"input_text","text":…}]}}`.
//! - **Pi** — `{"type":"message","message":{"role":…,"content":[…]}}`, where the blocks are
//!   `text`, `thinking` and `toolCall`.
//!
//! This module reads all three into one shape — a turn with a role, a timestamp and its text —
//! and builds a [`DocTree`] whose sections are the turns. That is what lets the *same* tree-walk
//! retrieval that serves a markdown document serve a transcript: the agent queries a turn, and
//! only the matching turn comes back, instead of the whole file.
//!
//! The tree is built over a rendered source (the turns as a readable document), not over the raw
//! JSONL: the BM25 index must see words, not JSON punctuation.

use serde_json::Value;

use crate::memory::doctree::{DocNode, DocTree, PageRange};

/// One chat turn, read out of a transcript record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    /// `user`, `assistant`, `toolResult`, … as the agent named it.
    pub role: String,
    /// The record's timestamp, when it carried one.
    pub timestamp: Option<String>,
    /// The turn's text: message text, thinking text, and a rendered line per tool call.
    pub text: String,
    /// 0-based line of the record in the transcript.
    pub line: usize,
}

impl Turn {
    /// The heading a turn gets in the tree: who spoke, and when.
    #[must_use]
    pub fn heading(&self) -> String {
        match &self.timestamp {
            Some(ts) => format!("{} @ {ts}", self.role),
            None => self.role.clone(),
        }
    }
}

/// Read the turns out of a transcript (JSONL). Records that are not turns are skipped.
#[must_use]
pub fn parse_turns(text: &str) -> Vec<Turn> {
    let mut turns = Vec::new();
    for (line_no, raw) in text.lines().enumerate() {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if let Some(turn) = claude_turn(&value) {
            turns.push(Turn { line: line_no, ..turn });
        } else if let Some(turn) = codex_turn(&value) {
            turns.push(Turn { line: line_no, ..turn });
        } else if let Some(turn) = pi_turn(&value) {
            turns.push(Turn { line: line_no, ..turn });
        }
    }
    turns
}

/// Claude Code: the turn is the record's `type`, and the text is in `message.content`.
fn claude_turn(value: &Value) -> Option<Turn> {
    let kind = value.get("type")?.as_str()?;
    if !matches!(kind, "user" | "assistant") {
        return None;
    }
    let message = value.get("message")?;
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or(kind)
        .to_owned();
    let text = content_text(message.get("content")?);
    if text.trim().is_empty() {
        return None;
    }
    Some(Turn {
        role,
        timestamp: value
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned),
        text,
        line: 0,
    })
}

/// Codex: a `response_item` whose payload is a message (or a dispatched agent's message).
fn codex_turn(value: &Value) -> Option<Turn> {
    if value.get("type")?.as_str()? != "response_item" {
        return None;
    }
    let payload = value.get("payload")?;
    let kind = payload.get("type")?.as_str()?;
    if !matches!(kind, "message" | "agent_message") {
        return None;
    }
    let role = payload
        .get("role")
        .or_else(|| payload.get("author"))
        .and_then(Value::as_str)
        .unwrap_or("assistant")
        .to_owned();
    let text = content_text(payload.get("content")?);
    if text.trim().is_empty() {
        return None;
    }
    Some(Turn {
        role,
        timestamp: value
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned),
        text,
        line: 0,
    })
}

/// Pi: a `message` record whose turn is inside the `message` envelope.
fn pi_turn(value: &Value) -> Option<Turn> {
    if value.get("type")?.as_str()? != "message" {
        return None;
    }
    let message = value.get("message")?;
    let role = message.get("role")?.as_str()?.to_owned();
    let text = content_text(message.get("content")?);
    if text.trim().is_empty() {
        return None;
    }
    Some(Turn {
        role,
        timestamp: value
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned),
        text,
        line: 0,
    })
}

/// The text of a content value: a string, or a block array.
fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            let mut parts: Vec<String> = Vec::new();
            for block in blocks {
                let Some(kind) = block.get("type").and_then(Value::as_str) else {
                    continue;
                };
                match kind {
                    "text" | "output_text" | "input_text" => {
                        if let Some(t) = block.get("text").and_then(Value::as_str) {
                            parts.push(t.to_owned());
                        }
                    }
                    "thinking" => {
                        if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                            parts.push(format!("[thinking] {t}"));
                        }
                    }
                    "tool_use" | "toolCall" => {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let arg = block
                            .get("input")
                            .or_else(|| block.get("arguments"))
                            .map(|v| v.to_string())
                            .unwrap_or_default();
                        parts.push(format!("[tool {name}] {arg}"));
                    }
                    "tool_result" | "toolResult" => {
                        let t = block
                            .get("content")
                            .map(|v| match v {
                                Value::String(s) => s.clone(),
                                other => other.to_string(),
                            })
                            .unwrap_or_default();
                        parts.push(format!("[tool result] {t}"));
                    }
                    _ => {}
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

/// Build a document tree whose sections are a transcript's turns.
///
/// The tree's source is the transcript rendered as a readable document, so `section_text` gives
/// back the turn's words and the BM25 index sees words rather than JSON punctuation.
#[must_use]
pub fn transcript_tree(text: &str) -> DocTree {
    turns_to_tree(&parse_turns(text))
}

/// Build a document tree whose sections are the given turns.
///
/// The tree's source is the turns rendered as a readable document, so `section_text` gives back
/// the turn's words and the BM25 index sees words rather than JSON punctuation.
#[must_use]
pub fn turns_to_tree(turns: &[Turn]) -> DocTree {
    let mut rendered = String::new();
    let mut nodes: Vec<DocNode> = vec![DocNode {
        id: 0,
        parent: None,
        children: Vec::new(),
        title: "Transcript".to_owned(),
        depth: 0,
        summary: String::new(),
        page_range: PageRange::default(),
        byte_range: (0, 0),
        text_range: (0, 0),
        subtree_pages: 0,
    }];
    for turn in turns {
        let heading = turn.heading();
        let start = rendered.len();
        rendered.push_str(&heading);
        rendered.push_str("\n\n");
        rendered.push_str(&turn.text);
        rendered.push_str("\n\n");
        let end = rendered.len();
        let id = nodes.len();
        nodes.push(DocNode {
            id,
            parent: Some(0),
            children: Vec::new(),
            title: heading,
            depth: 1,
            summary: String::new(),
            page_range: PageRange { start: 1, end: 1 },
            byte_range: (start, end),
            text_range: (turn.line, turn.line + 1),
            subtree_pages: 1,
        });
        nodes[0].children.push(id);
    }
    DocTree::from_structure(rendered, nodes)
}

/// Where the raw session transcripts live, per agent family.
pub const SESSION_ROOTS: &[(&str, &str)] = &[
    ("claude", ".claude/projects"),
    ("codex", ".codex/sessions"),
    ("pi", ".pi/agent/sessions"),
];

/// The transcript files under `home`, newest first.
///
/// Bounded on purpose: this is the scan behind a single query, not an index build. The caller
/// decides how many files to look at; the point is that a session query reads transcripts
/// through this one path instead of every agent walking the trees itself.
#[must_use]
pub fn recent_transcripts(home: &std::path::Path, providers: &[String], limit: usize) -> Vec<std::path::PathBuf> {
    let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = Vec::new();
    for (family, rel) in SESSION_ROOTS {
        if !providers.is_empty() && !providers.iter().any(|p| p == family) {
            continue;
        }
        let root = home.join(rel);
        collect_jsonl(&root, &mut files, 0);
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files.into_iter().take(limit).map(|(_, p)| p).collect()
}

/// Collect `*.jsonl` under `dir`, newest first. Bounded in depth so a symlink cannot loop.
fn collect_jsonl(
    dir: &std::path::Path,
    out: &mut Vec<(std::time::SystemTime, std::path::PathBuf)>,
    depth: usize,
) {
    if depth > 6 || out.len() > 20_000 {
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
            collect_jsonl(&path, out, depth + 1);
        } else if kind.is_file() {
            let is_jsonl = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
            if is_jsonl {
                if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                    out.push((modified, path));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE: &str = concat!(
        "{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"2026-10-02T10:03:19Z\",\"message\":{\"role\":\"user\",\"content\":\"how do we price usage\"}}\n",
        "{\"type\":\"assistant\",\"uuid\":\"a1\",\"timestamp\":\"2026-10-02T10:03:25Z\",\"message\":{\"role\":\"assistant\",\"content\":[",
        "{\"type\":\"thinking\",\"thinking\":\"the meter decides\"},",
        "{\"type\":\"text\",\"text\":\"we bill per event\"},",
        "{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Read\",\"input\":{\"file_path\":\"x.rs\"}}]}}\n",
        "{\"type\":\"ai-title\",\"title\":\"not a turn\"}\n",
    );

    const CODEX: &str = concat!(
        "{\"type\":\"response_item\",\"timestamp\":\"t0\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"the corpus facts live in iotadb\"}]}}\n",
        "{\"type\":\"response_item\",\"timestamp\":\"t1\",\"payload\":{\"type\":\"reasoning\",\"summary\":[]}}\n",
    );

    const PI: &str = concat!(
        "{\"type\":\"session\",\"version\":3,\"id\":\"s\",\"timestamp\":\"2026-10-02T10:03:18Z\",\"cwd\":\"/x\"}\n",
        "{\"type\":\"message\",\"id\":\"m1\",\"timestamp\":\"2026-10-02T10:03:19Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"what did we decide about corpus facts\"}]}}\n",
        "{\"type\":\"message\",\"id\":\"m2\",\"timestamp\":\"2026-10-02T10:03:30Z\",\"message\":{\"role\":\"assistant\",\"content\":[",
        "{\"type\":\"thinking\",\"thinking\":\"check the corpus\"},",
        "{\"type\":\"text\",\"text\":\"we indexed the corpus\"},",
        "{\"type\":\"toolCall\",\"id\":\"call_1\",\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}]}}\n",
    );

    #[test]
    fn claude_turns_are_read() {
        let turns = parse_turns(CLAUDE);
        assert_eq!(turns.len(), 2, "the ai-title record is not a turn");
        assert_eq!(turns[0].role, "user");
        assert_eq!(turns[0].text, "how do we price usage");
        assert_eq!(turns[0].timestamp.as_deref(), Some("2026-10-02T10:03:19Z"));
        assert!(turns[1].text.contains("[thinking] the meter decides"));
        assert!(turns[1].text.contains("we bill per event"));
        assert!(turns[1].text.contains("[tool Read]"));
    }

    #[test]
    fn codex_turns_are_read() {
        let turns = parse_turns(CODEX);
        assert_eq!(turns.len(), 1, "a reasoning-only record is not a turn");
        assert_eq!(turns[0].role, "assistant");
        assert!(turns[0].text.contains("corpus facts live in iotadb"));
    }

    #[test]
    fn pi_turns_are_read() {
        let turns = parse_turns(PI);
        assert_eq!(turns.len(), 2, "the session record is not a turn");
        assert_eq!(turns[0].role, "user");
        assert!(turns[1].text.contains("[thinking] check the corpus"));
        assert!(turns[1].text.contains("we indexed the corpus"));
        assert!(turns[1].text.contains("[tool bash]"));
    }

    #[test]
    fn a_transcript_becomes_a_tree_whose_sections_are_the_turns() {
        let tree = transcript_tree(PI);
        assert_eq!(tree.len(), 3, "root plus two turns");
        assert_eq!(tree.root().title, "Transcript");
        assert_eq!(tree.node(1).expect("first turn").title, "user @ 2026-10-02T10:03:19Z");
        assert!(tree
            .section_text(1)
            .contains("what did we decide about corpus facts"));
    }

    #[test]
    fn a_transcript_is_searchable_the_way_a_document_is() {
        let tree = transcript_tree(PI);
        let mut params = crate::memory::doctree::WalkParams::default();
        params.max_hits = 5;
        let hits = tree.search("corpus facts", params);
        assert!(!hits.is_empty(), "the turn mentioning corpus facts must be found");
        assert!(
            hits.iter().any(|h| h.title.contains("user")),
            "the user turn must be the hit: {hits:?}"
        );
    }
}
