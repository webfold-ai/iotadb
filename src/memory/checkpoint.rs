//! Searchable room projection of a Git agent-session checkpoint.
//!
//! Git owns the checkpoint and native agent stores own transcripts. This module
//! files only bounded provenance coordinates through the existing room drawer.

use crate::memory::json_compat::{
    jarr, jnum, jobj, jopt, jstr, parse_json, to_json, TermExt, Value,
};
use crate::memory::room::core::{Drawer, RoomError, RoomStore};

fn invalid(reason: &str) -> RoomError {
    RoomError::DrawerDenied(format!("invalid Git checkpoint: {reason}"))
}

/// File an existing Git checkpoint as a searchable MemoryFold drawer. The
/// projection deliberately selects metadata fields; unrecognized fields,
/// including transcript content, never enter the room store.
pub fn file_git_checkpoint(
    store: &mut RoomStore,
    room_id: &str,
    repo_id: &str,
    checkpoint_ref: &str,
    metadata_json: &str,
    run_id: &str,
    at: u64,
) -> Result<Drawer, RoomError> {
    if repo_id.trim().is_empty() || repo_id.len() > 512 {
        return Err(invalid("repo_id is empty or too long"));
    }
    if metadata_json.len() > 2 * 1024 * 1024 {
        return Err(invalid("metadata exceeds 2 MiB"));
    }
    let value: Value = parse_json(metadata_json).map_err(|_| invalid("metadata is not JSON"))?;
    if !matches!(value, Value::Bu(_)) {
        return Err(invalid("metadata is not an object"));
    }
    let object = &value;
    let commit = object
        .get("commit")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("commit is missing"))?;
    if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("commit is not a full Git object ID"));
    }
    if !checkpoint_ref.starts_with("refs/")
        || !checkpoint_ref.contains("/checkpoints/")
        || checkpoint_ref.rsplit('/').next() != Some(commit)
    {
        return Err(invalid("ref does not name this commit's checkpoint"));
    }
    let version = object
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("version is missing"))?;
    if version != 1 {
        return Err(invalid("unsupported checkpoint version"));
    }
    let files = object
        .get("changed_files")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("changed_files is missing"))?;
    if files.len() > 10_000
        || files
            .iter()
            .any(|file| file.as_str().is_none_or(|s| s.len() > 4096))
    {
        return Err(invalid("changed_files is invalid or unbounded"));
    }
    let sessions = object
        .get("sessions")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("sessions is missing"))?;
    if sessions.len() > 64 {
        return Err(invalid("too many sessions"));
    }
    let session_refs: Result<Vec<Value>, RoomError> = sessions
        .iter()
        .map(|session| {
            let provider = session
                .get("provider")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("session provider is missing"))?;
            let session_id = session
                .get("session_id")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("session id is missing"))?;
            if provider.is_empty()
                || session_id.is_empty()
                || provider.len() > 128
                || session_id.len() > 512
            {
                return Err(invalid("session coordinate is empty or too long"));
            }
            Ok(jobj(vec![
                ("provider", jstr(provider)),
                ("session_id", jstr(session_id)),
                (
                    "link",
                    jopt(session.get("link").and_then(Value::as_str).map(jstr)),
                ),
                (
                    "source_sha256",
                    jopt(
                        session
                            .get("source_sha256")
                            .and_then(Value::as_str)
                            .map(jstr),
                    ),
                ),
                (
                    "source_bytes",
                    jopt(
                        session
                            .get("source_bytes")
                            .and_then(Value::as_u64)
                            .map(jnum),
                    ),
                ),
            ]))
        })
        .collect();
    let body = to_json(&jobj(vec![
        ("kind", jstr("git-agent-checkpoint")),
        ("repo_id", jstr(repo_id)),
        ("checkpoint_ref", jstr(checkpoint_ref)),
        ("commit", jstr(commit)),
        (
            "parent",
            jopt(object.get("parent").and_then(Value::as_str).map(jstr)),
        ),
        (
            "branch",
            jopt(object.get("branch").and_then(Value::as_str).map(jstr)),
        ),
        (
            "created_at",
            jopt(object.get("created_at").and_then(Value::as_str).map(jstr)),
        ),
        ("changed_files", jarr(files.clone())),
        ("sessions", jarr(session_refs?)),
    ]));
    store.put_drawer(
        room_id,
        &format!("git-checkpoint:{commit}"),
        &body,
        run_id,
        at,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::room::core::{DrawerQuery, RoomKind};

    #[test]
    fn checkpoint_survives_reopen_and_excludes_transcript() {
        let dir = std::env::temp_dir().join(format!("memfold-checkpoint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = RoomStore::open(dir.clone());
        store
            .create_room("repo".into(), "Repo".into(), RoomKind::Company, "".into())
            .unwrap();
        let commit = "a".repeat(40);
        let reference = format!("refs/syndesi/checkpoints/{commit}");
        let metadata = format!(
            r#"{{
            "version": 1,
            "commit": "{commit}",
            "changed_files": ["src/parse.rs"],
            "sessions": [{{"provider":"codex","session_id":"session-1","source_sha256":"digest","transcript":"secret prompt"}}],
            "transcript": "secret prompt"
        }}"#
        );
        let drawer = file_git_checkpoint(
            &mut store,
            "repo",
            "forge/repo",
            &reference,
            &metadata,
            "",
            42,
        )
        .unwrap();
        let reopened = RoomStore::open(dir.clone());
        let body = reopened.drawer_body(&drawer.id).unwrap();
        assert!(body.contains("src/parse.rs"));
        assert!(body.contains("session-1"));
        assert!(!body.contains("secret prompt"));
        let hit = reopened
            .scoped_search(&DrawerQuery {
                scope: "repo".into(),
                terms: vec!["parse".into()],
                keyword_weight: 1,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hit.hits.len(), 1);
        assert_eq!(hit.hits[0].drawer.id, drawer.id);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ref_must_match_commit() {
        let mut store = RoomStore::open(std::env::temp_dir());
        let commit = "a".repeat(40);
        let metadata =
            format!(r#"{{"version":1,"commit":"{commit}","changed_files":[],"sessions":[]}}"#);
        assert!(file_git_checkpoint(
            &mut store,
            "repo",
            "repo",
            "refs/syndesi/checkpoints/wrong",
            &metadata,
            "",
            0
        )
        .is_err());
    }

    #[test]
    fn oversized_metadata_is_rejected_before_parsing() {
        let mut store = RoomStore::open(std::env::temp_dir());
        let oversized = " ".repeat(2 * 1024 * 1024 + 1);
        assert!(file_git_checkpoint(
            &mut store,
            "repo",
            "repo",
            "refs/x/checkpoints/abc",
            &oversized,
            "",
            0
        )
        .is_err());
    }
}
