//! Local Git provenance for MemoryFold, using existing Zoetrope session inventory.
//!
//! Git stores only bounded metadata. Provider transcripts remain in their native
//! local stores; publishing a Git ref never silently publishes prompts or tool
//! output. Zoetrope supplies session identity; this module accepts its JSON
//! inventory and does not invent another agent transcript format.

use crate::memory::json_compat::{parse_json, to_json, Value};
use wirefold::codec::syntax::{field, AsTerm, SyntaxError, SyntaxTerm};
use wirefold::Term;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const REF_PREFIX: &str = "refs/memoryfold/checkpoints";
const NOTE_REF: &str = "memoryfold";
const MAX_SESSIONS: usize = 64;
const MAX_INVENTORY_BYTES: usize = 32 * 1024 * 1024;
const MAX_CHANGED_FILES: usize = 10_000;
const MAX_SOURCE_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Debug, Term, PartialEq, Eq)]
pub struct SessionEvidence {
    pub provider: String,
    pub session_id: String,
    /// `asserted` means the operator supplied `provider:id`; `candidate` means
    /// the provider's current directory matched this Git worktree.
    pub link: String,
    pub source_sha256: Option<String>,
    pub source_bytes: Option<u64>,
    pub updated_at: Option<String>,
    pub event_count: usize,
}

#[derive(Clone, Debug, Term)]
pub struct Checkpoint {
    pub version: u32,
    pub commit: String,
    pub parent: Option<String>,
    pub branch: Option<String>,
    pub worktree: String,
    pub created_at: String,
    pub changed_files: Vec<String>,
    pub sessions: Vec<SessionEvidence>,
}

#[derive(Clone, Debug, Term)]
pub struct LineExplanation {
    pub file: String,
    pub line: u32,
    pub commit: String,
    pub subject: String,
    pub author: String,
    pub committed_at: String,
    pub diff: String,
    pub diff_truncated: bool,
    pub checkpoint: Option<Checkpoint>,
}

#[derive(Clone)]
struct ZoetropeSession {
    id: String,
    provider: String,
    directory: String,
    source_path: String,
    updated_at: Option<String>,
    /// Missing `timeline` in the Zoetrope response means no turns recorded yet, not a parse
    /// error — `#[derive(Term)]`'s generated `Vec<_>` decode has no notion of a field default
    /// (a missing list is a hard error, matching every OTHER required field), so this one field
    /// gets a hand-written `AsTerm` impl instead of the derive.
    timeline: Vec<Value>,
}

fn opt_str_to_term(v: &Option<String>) -> SyntaxTerm {
    match v {
        Some(s) => AsTerm::to_term(s),
        None => SyntaxTerm::Nb,
    }
}

fn opt_str_from_term(term: &SyntaxTerm) -> Result<Option<String>, SyntaxError> {
    match term {
        SyntaxTerm::Nb => Ok(None),
        t => String::from_term(t).map(Some),
    }
}

impl AsTerm for ZoetropeSession {
    fn to_term(&self) -> SyntaxTerm {
        SyntaxTerm::Bu(vec![
            ("id".to_string(), AsTerm::to_term(&self.id)),
            ("provider".to_string(), AsTerm::to_term(&self.provider)),
            ("directory".to_string(), AsTerm::to_term(&self.directory)),
            (
                "source_path".to_string(),
                AsTerm::to_term(&self.source_path),
            ),
            ("updated_at".to_string(), opt_str_to_term(&self.updated_at)),
            (
                "timeline".to_string(),
                SyntaxTerm::Fourth(self.timeline.iter().map(AsTerm::to_term).collect()),
            ),
        ])
    }

    fn from_term(term: &SyntaxTerm) -> Result<Self, SyntaxError> {
        let SyntaxTerm::Bu(fields) = term else {
            return Err(SyntaxError::new("expected a B/U object"));
        };
        let timeline = match field(fields, "timeline") {
            Some(SyntaxTerm::Fourth(items)) => items
                .iter()
                .map(Value::from_term)
                .collect::<Result<Vec<_>, _>>()?,
            Some(SyntaxTerm::Nb) | None => Vec::new(),
            Some(_) => return Err(SyntaxError::new("timeline must be a list")),
        };
        Ok(ZoetropeSession {
            id: String::from_term(field(fields, "id").unwrap_or(&SyntaxTerm::Nb))?,
            provider: String::from_term(field(fields, "provider").unwrap_or(&SyntaxTerm::Nb))?,
            directory: String::from_term(field(fields, "directory").unwrap_or(&SyntaxTerm::Nb))?,
            source_path: String::from_term(
                field(fields, "source_path").unwrap_or(&SyntaxTerm::Nb),
            )?,
            updated_at: opt_str_from_term(field(fields, "updated_at").unwrap_or(&SyntaxTerm::Nb))?,
            timeline,
        })
    }
}

#[derive(Term)]
struct Inventory {
    sessions: Vec<ZoetropeSession>,
}

fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("git {args:?}: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| format!("git output was not UTF-8: {e}"))
}

fn git_stdin(repo: &Path, args: &[&str], body: &[u8]) -> Result<String, String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("git {args:?}: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("git stdin unavailable")?
        .write_all(body)
        .map_err(|e| format!("write git stdin: {e}"))?;
    let output = child
        .wait_with_output()
        .map_err(|e| format!("wait for git: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| format!("git output was not UTF-8: {e}"))
}

pub fn repo_root(path: &Path) -> Result<PathBuf, String> {
    let root = git(path, &["rev-parse", "--show-toplevel"])?;
    fs::canonicalize(root.trim()).map_err(|e| format!("canonicalize repository: {e}"))
}

fn canonical_session_dir(session: &ZoetropeSession) -> Option<PathBuf> {
    fs::canonicalize(&session.directory).ok()
}

fn source_digest(path: &str) -> (Option<String>, Option<u64>) {
    let Ok(meta) = fs::metadata(path) else {
        return (None, None);
    };
    if !meta.is_file() || meta.len() > MAX_SOURCE_BYTES {
        return (None, Some(meta.len()));
    }
    let Ok(mut file) = fs::File::open(path) else {
        return (None, Some(meta.len()));
    };
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut read_total = 0u64;
    loop {
        let Ok(count) = std::io::Read::read(&mut file, &mut buffer) else {
            return (None, Some(meta.len()));
        };
        if count == 0 {
            break;
        }
        read_total += count as u64;
        if read_total > MAX_SOURCE_BYTES {
            return (None, Some(read_total));
        }
        digest.update(&buffer[..count]);
    }
    (Some(format!("{:x}", digest.finalize())), Some(read_total))
}

fn verified_source_hits(
    path: &Path,
    bytes: u64,
    needle: &str,
    limit: usize,
) -> Option<(String, Vec<(usize, String)>)> {
    use std::io::BufRead;
    if bytes > MAX_SOURCE_BYTES || limit == 0 {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut reader = std::io::BufReader::new(file);
    let mut digest = Sha256::new();
    let mut remaining = bytes;
    let mut line_no = 0usize;
    let mut line = Vec::new();
    let mut hits = Vec::new();
    while remaining > 0 {
        line.clear();
        let count = reader.read_until(b'\n', &mut line).ok()?;
        if count == 0 || count as u64 > remaining {
            return None;
        }
        remaining -= count as u64;
        digest.update(&line);
        line_no += 1;
        if let Ok(text) = std::str::from_utf8(&line) {
            if text.to_lowercase().contains(needle) && hits.len() < limit {
                hits.push((
                    line_no,
                    text.trim_end_matches(['\r', '\n'])
                        .chars()
                        .take(240)
                        .collect(),
                ));
            }
        }
    }
    Some((format!("{:x}", digest.finalize()), hits))
}

fn inventory(response: &str) -> Result<Vec<ZoetropeSession>, String> {
    if response.len() > MAX_INVENTORY_BYTES {
        return Err("Zoetrope session inventory exceeds 32 MiB".into());
    }
    let sessions = parse_json::<Inventory>(response)
        .map_err(|e| format!("Zoetrope session inventory: {e}"))?
        .sessions;
    if sessions.len() > MAX_SESSIONS {
        return Err(format!(
            "Zoetrope inventory exceeds {MAX_SESSIONS} sessions"
        ));
    }
    if sessions.iter().any(|s| {
        s.provider.is_empty() || s.provider.len() > 128 || s.id.is_empty() || s.id.len() > 512
    }) {
        return Err("Zoetrope inventory has an invalid provider or session ID".into());
    }
    Ok(sessions)
}

fn evidence(session: &ZoetropeSession, link: &str) -> SessionEvidence {
    let (source_sha256, source_bytes) = source_digest(&session.source_path);
    SessionEvidence {
        provider: session.provider.clone(),
        session_id: session.id.clone(),
        link: link.to_owned(),
        source_sha256,
        source_bytes,
        updated_at: session.updated_at.clone(),
        event_count: session.timeline.len(),
    }
}

fn select_sessions(
    repo: &Path,
    commitish: &str,
    inventory_json: &str,
    asserted: &[String],
) -> Result<Vec<SessionEvidence>, String> {
    let mut sessions = Vec::new();
    let commit_time: i64 = git(repo, &["show", "-s", "--format=%ct", commitish])?
        .trim()
        .parse()
        .map_err(|e| format!("commit timestamp: {e}"))?;
    let parent_spec = format!("{commitish}^");
    let parent_time: i64 = git(repo, &["show", "-s", "--format=%ct", &parent_spec])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(commit_time - 7 * 86_400);
    let lower_bound = parent_time.max(commit_time - 7 * 86_400);
    let discovered = inventory(inventory_json)?;
    if asserted.len() > MAX_SESSIONS {
        return Err("too many asserted sessions".into());
    }
    for want in asserted {
        let (provider, session_id) = want.split_once(':').ok_or("session must be provider:id")?;
        if provider.is_empty()
            || provider.len() > 128
            || session_id.is_empty()
            || session_id.len() > 512
            || !provider
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
            || !session_id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
        {
            return Err(format!("invalid provider or session id in {want:?}"));
        }
    }
    for session in discovered {
        let key = format!("{}:{}", session.provider, session.id);
        let is_asserted = asserted.iter().any(|want| want == &key);
        let in_repo = canonical_session_dir(&session)
            .is_some_and(|directory| directory == repo || directory.starts_with(repo));
        let updated = session
            .updated_at
            .as_deref()
            .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok())
            .map(|date| date.timestamp())
            .or_else(|| {
                fs::metadata(&session.source_path)
                    .ok()?
                    .modified()
                    .ok()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|d| d.as_secs() as i64)
            });
        let recent = updated.is_some_and(|time| time >= lower_bound && time <= commit_time + 300);
        if is_asserted || (asserted.is_empty() && in_repo && recent) {
            sessions.push(evidence(
                &session,
                if is_asserted { "asserted" } else { "candidate" },
            ));
        }
    }
    for want in asserted {
        if !sessions
            .iter()
            .any(|s| format!("{}:{}", s.provider, s.session_id) == *want)
        {
            return Err(format!(
                "session {want:?} was not found in Zoetrope's current inventory"
            ));
        }
    }
    sessions.sort_by(|a, b| (&a.provider, &a.session_id).cmp(&(&b.provider, &b.session_id)));
    Ok(sessions)
}

/// Snapshot the current commit and selected local sessions into one independent
/// Git blob ref. A Git note connects the code commit to the checkpoint ref.
pub fn checkpoint(
    path: &Path,
    inventory_json: &str,
    asserted: &[String],
) -> Result<Checkpoint, String> {
    checkpoint_for_commit(path, "HEAD", inventory_json, asserted)
}

/// Explicitly attach provider sessions to a selected historical commit.
pub fn attach(
    path: &Path,
    commitish: &str,
    inventory_json: &str,
    asserted: &[String],
) -> Result<Checkpoint, String> {
    if asserted.is_empty() {
        return Err("attach requires at least one --session provider:id".into());
    }
    checkpoint_for_commit(path, commitish, inventory_json, asserted)
}

fn checkpoint_for_commit(
    path: &Path,
    commitish: &str,
    inventory_json: &str,
    asserted: &[String],
) -> Result<Checkpoint, String> {
    let repo = repo_root(path)?;
    let commitish = git(
        &repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{commitish}^{{commit}}"),
        ],
    )?;
    let commitish = commitish.trim();
    let sessions = select_sessions(&repo, commitish, inventory_json, asserted)?;
    if sessions.is_empty() {
        return Err(
            "no sessions matched this worktree; pass --session provider:id to attach explicitly"
                .into(),
        );
    }
    store_checkpoint(&repo, commitish, sessions)
}

fn store_checkpoint(
    repo: &Path,
    commitish: &str,
    sessions: Vec<SessionEvidence>,
) -> Result<Checkpoint, String> {
    let commit = git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{commitish}^{{commit}}"),
        ],
    )?
    .trim()
    .to_owned();
    let parent = git(repo, &["rev-list", "--parents", "-n", "1", &commit])?
        .split_whitespace()
        .nth(1)
        .map(str::to_owned);
    let branch = git(&repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_owned());
    let created_at = git(&repo, &["show", "-s", "--format=%cI", &commit])?
        .trim()
        .to_owned();
    let changed_files: Vec<String> = git(
        &repo,
        &[
            "diff-tree",
            "--root",
            "--no-commit-id",
            "--name-only",
            "-r",
            &commit,
        ],
    )?
    .lines()
    .map(str::to_owned)
    .collect();
    if changed_files.len() > MAX_CHANGED_FILES || changed_files.iter().any(|path| path.len() > 4096)
    {
        return Err("commit changed-file list exceeds MemoryFold's metadata bounds".into());
    }
    let worktree_hash = format!("{:x}", Sha256::digest(repo.to_string_lossy().as_bytes()));
    let checkpoint = Checkpoint {
        version: 1,
        commit: commit.clone(),
        parent,
        branch,
        worktree: worktree_hash,
        created_at,
        changed_files,
        sessions,
    };
    let body = to_json(&checkpoint).into_bytes();
    let oid = git_stdin(&repo, &["hash-object", "-w", "--stdin"], &body)?
        .trim()
        .to_owned();
    let ref_name = format!("{REF_PREFIX}/{commit}");
    // Idempotent if the snapshot is unchanged. A newer explicit attach can update
    // the ref, while the note always points at its current object.
    git(&repo, &["update-ref", &ref_name, &oid])?;
    let note = format!("MemoryFold-Checkpoint: {ref_name}\nObject: {oid}\n");
    git_stdin(
        &repo,
        &["notes", "--ref", NOTE_REF, "add", "-f", "-F", "-", &commit],
        note.as_bytes(),
    )?;
    Ok(checkpoint)
}

pub fn read_checkpoint(path: &Path, commitish: &str) -> Result<Checkpoint, String> {
    let repo = repo_root(path)?;
    let commit = git(
        &repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{commitish}^{{commit}}"),
        ],
    )?;
    let ref_name = format!("{REF_PREFIX}/{}", commit.trim());
    let body = git(&repo, &["cat-file", "blob", &ref_name])?;
    let result: Checkpoint = parse_json(&body).map_err(|e| format!("checkpoint JSON: {e}"))?;
    if result.version != 1 || result.commit != commit.trim() {
        return Err("checkpoint version or commit did not match the Git ref".into());
    }
    Ok(result)
}

pub fn list(path: &Path) -> Result<Vec<Checkpoint>, String> {
    let repo = repo_root(path)?;
    let refs = git(&repo, &["for-each-ref", "--format=%(refname)", REF_PREFIX])?;
    let mut out = Vec::new();
    for reference in refs.lines() {
        let body = git(&repo, &["cat-file", "blob", reference])?;
        let checkpoint: Checkpoint = parse_json(&body).map_err(|e| format!("{reference}: {e}"))?;
        out.push(checkpoint);
    }
    out.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.commit.cmp(&b.commit))
    });
    Ok(out)
}

/// Find commits whose bounded metadata matches the query. Transcript bodies
/// remain local and are searched only when `search_source` is called explicitly.
pub fn search(path: &Path, query: &str) -> Result<Vec<Checkpoint>, String> {
    if query.trim().is_empty() {
        return Err("search query must not be empty".into());
    }
    let needle = query.to_lowercase();
    Ok(list(path)?
        .into_iter()
        .filter(|c| {
            c.commit.contains(&needle)
                || c.changed_files
                    .iter()
                    .any(|p| p.to_lowercase().contains(&needle))
                || c.sessions.iter().any(|s| {
                    format!("{}:{}", s.provider, s.session_id)
                        .to_lowercase()
                        .contains(&needle)
                })
        })
        .collect())
}

pub fn why(path: &Path, file: &str, line: u32) -> Result<Checkpoint, String> {
    let repo = repo_root(path)?;
    let line_arg = format!("{line},{line}");
    let blame = git(
        &repo,
        &["blame", "--porcelain", "-L", &line_arg, "--", file],
    )?;
    let commit = blame
        .split_whitespace()
        .next()
        .ok_or("git blame returned no commit")?;
    read_checkpoint(&repo, commit)
}

/// Return the Git change that last touched a line and its optional MemoryFold
/// session checkpoint. Diff output is clipped before it reaches an agent client.
pub fn explain_line(path: &Path, file: &str, line: u32) -> Result<LineExplanation, String> {
    if line == 0 || file.is_empty() {
        return Err("explain requires a repository file and a positive line number".into());
    }
    let repo = repo_root(path)?;
    let line_arg = format!("{line},{line}");
    let blame = git(
        &repo,
        &["blame", "--porcelain", "-L", &line_arg, "--", file],
    )?;
    let commit = blame
        .split_whitespace()
        .next()
        .ok_or("git blame returned no commit")?
        .to_owned();
    let fields = git(&repo, &["show", "-s", "--format=%s%x00%an%x00%cI", &commit])?;
    let mut fields = fields.trim_end_matches('\n').split('\0');
    let subject = fields.next().unwrap_or_default().to_owned();
    let author = fields.next().unwrap_or_default().to_owned();
    let committed_at = fields.next().unwrap_or_default().to_owned();
    let diff = git(
        &repo,
        &[
            "show",
            "--format=",
            "--no-ext-diff",
            "--unified=8",
            &commit,
            "--",
            file,
        ],
    )?;
    const MAX_DIFF_BYTES: usize = 64 * 1024;
    let mut clipped = diff.len().min(MAX_DIFF_BYTES);
    while !diff.is_char_boundary(clipped) {
        clipped -= 1;
    }
    let checkpoint = match git(
        &repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{REF_PREFIX}/{commit}^{{blob}}"),
        ],
    ) {
        Ok(_) => Some(read_checkpoint(&repo, &commit)?),
        Err(_) => None,
    };
    Ok(LineExplanation {
        file: file.to_owned(),
        line,
        commit,
        subject,
        author,
        committed_at,
        diff: diff[..clipped].to_owned(),
        diff_truncated: clipped < diff.len(),
        checkpoint,
    })
}

/// Local-only bounded source search. Lines are returned with native source
/// locations, and no source bytes are written to a Git object or remote.
pub fn search_source(
    path: &Path,
    inventory_json: &str,
    query: &str,
    max_hits: usize,
) -> Result<Vec<String>, String> {
    if query.trim().is_empty() || max_hits == 0 {
        return Err("search query and max_hits must be non-empty".into());
    }
    let needle = query.to_lowercase();
    let mut hits = Vec::new();
    let live_sessions = inventory(inventory_json)?;
    for checkpoint in list(path)? {
        for session in checkpoint.sessions {
            for live in live_sessions
                .iter()
                .filter(|live| live.id == session.session_id && live.provider == session.provider)
            {
                let source = PathBuf::from(&live.source_path);
                let Some(recorded_bytes) = session.source_bytes else {
                    continue;
                };
                let Some((digest, lines)) =
                    verified_source_hits(&source, recorded_bytes, &needle, max_hits)
                else {
                    continue;
                };
                if Some(digest) != session.source_sha256 {
                    continue;
                }
                for (line_no, excerpt) in lines {
                    hits.push(format!(
                        "{}:{} [{}:{} @ {}] {}",
                        source.display(),
                        line_no,
                        session.provider,
                        session.session_id,
                        checkpoint.commit,
                        excerpt
                    ));
                    if hits.len() >= max_hits {
                        return Ok(hits);
                    }
                }
            }
        }
    }
    Ok(hits)
}

pub fn install_post_commit_hook(path: &Path, executable: &Path) -> Result<PathBuf, String> {
    let repo = repo_root(path)?;
    let hook = match git(&repo, &["config", "--get", "core.hooksPath"]) {
        Ok(configured) => PathBuf::from(configured.trim()).join("post-commit"),
        Err(_) => {
            PathBuf::from(git(&repo, &["rev-parse", "--git-path", "hooks/post-commit"])?.trim())
        }
    };
    let hook = if hook.is_absolute() {
        hook
    } else {
        repo.join(hook)
    };
    let begin = "# memoryfold-history:begin";
    if hook.exists()
        && fs::read_to_string(&hook)
            .map_err(|e| e.to_string())?
            .contains(begin)
    {
        return Ok(hook);
    }
    if let Some(parent) = hook.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&hook)
        .map_err(|e| format!("open hook: {e}"))?;
    if file.metadata().map_err(|e| e.to_string())?.len() == 0 {
        writeln!(file, "#!/bin/sh").map_err(|e| e.to_string())?;
    }
    let escaped = executable.to_string_lossy().replace('\'', "'\\''");
    writeln!(
        file,
        "\n{begin}\n'{escaped}' history checkpoint >/dev/null || true\n# memoryfold-history:end"
    )
    .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = file.metadata().map_err(|e| e.to_string())?.permissions();
        permissions.set_mode(permissions.mode() | 0o111);
        fs::set_permissions(&hook, permissions).map_err(|e| e.to_string())?;
    }
    Ok(hook)
}

/// Roll the worktree back to a previously captured checkpoint state.
///
/// Cline calls this "restore to any step" and it is the feature that made an
/// autonomous agent trustworthy in the IDE. The earlier agent could snapshot and search
/// but could not roll back — that asymmetry is what this closes.
///
/// Behaviour, deliberately conservative:
/// - `commit` must be a real commit that carries a checkpoint (verified via
///   [`read_checkpoint`]), so restore always references a captured state, not
///   an arbitrary commit.
/// - Refuses when the worktree has uncommitted changes: restoring over dirty
///   state would destroy work.
/// - The restore is applied as a plain `git reset --hard <commit>`, reported
///   with the old and new head so callers can audit. It does not create a
///   safety checkpoint of the pre-restore state implicitly.
/// - `--files` mode restores only the checkpoint's `changed_files` instead of
///   the whole tree.
pub fn restore(
    path: &Path,
    commitish: &str,
    files_only: bool,
) -> Result<RestoreReport, String> {
    let repo = repo_root(path)?;
    // The commitish must carry a checkpoint — restoring to a commit with no
    // captured sessions is not a checkpoint restore.
    let checkpoint = read_checkpoint(&repo, commitish)?;

    // Refuse on dirty worktree: hard error, not a warning.
    let status = git(
        &repo,
        &["status", "--porcelain", "--untracked-files=no"],
    )?;
    if !status.trim().is_empty() {
        return Err(
            "worktree has uncommitted changes; commit or checkpoint before restore".into(),
        );
    }

    let old_head = git(&repo, &["rev-parse", "HEAD"])?.trim().to_owned();
    if files_only {
        if checkpoint.changed_files.is_empty() {
            return Err("checkpoint records no changed files; nothing to restore".into());
        }
        let mut argv: Vec<&str> = vec!["checkout", checkpoint.commit.as_str(), "--"];
        for f in &checkpoint.changed_files {
            argv.push(f);
        }
        git(&repo, &argv)?;
    } else {
        git(&repo, &["reset", "--hard", checkpoint.commit.as_str()])?;
    }
    let new_head = git(&repo, &["rev-parse", "HEAD"])?.trim().to_owned();
    Ok(RestoreReport {
        restored_to: checkpoint.commit,
        previous_head: old_head,
        head_after: new_head,
        files_only,
        restored_files: if files_only { checkpoint.changed_files.len() } else { 0 },
    })
}

/// What [`restore`] did, rendered to the caller for evidence.
#[derive(Clone, Debug, Term)]
pub struct RestoreReport {
    pub restored_to: String,
    pub previous_head: String,
    pub head_after: String,
    pub files_only: bool,
    pub restored_files: usize,
}

const BENCH_REF_PREFIX: &str = "refs/memoryfold/bench";

/// Snapshot the current worktree state for the bench revert-loop CLI.
///
/// pi-autoresearch's edit → measure → keep/revert pattern, implemented against
/// pure Git refs (no Zoetrope session dependency — bench loops have no agent
/// session to attach). The snapshot captures both HEAD and a `git stash create`
/// tree of any dirty tracked changes, stored under `refs/memoryfold/bench/<head>`
/// so the same commit can be re-snapshotted without colliding on the ref.
///
/// Conservative by construction:
/// - Refuses if the index has unmerged entries (mid-merge is never a clean
///   baseline).
/// - Allows a clean tree (`stash` is empty); the snapshot is then a HEAD-only
///   marker so the bench loop's "revert" is a no-op rather than a destructive
///   `reset --hard` against an unknown starting state.
/// - Refuses if a snapshot for this HEAD already exists with a different dirty
///   state (overwriting would silently lose the previous loop's baseline).
pub fn bench_snapshot(path: &Path) -> Result<BenchSnapshot, String> {
    let repo = repo_root(path)?;
    if !git(&repo, &["ls-files", "-u", "-z"])?.is_empty() {
        return Err("bench snapshot: unmerged index entries".into());
    }
    let head = git(&repo, &["rev-parse", "--verify", "--end-of-options", "HEAD"])?
        .trim()
        .to_owned();
    if head.is_empty() {
        return Err("bench snapshot: HEAD has no commit yet".into());
    }
    let stash = git(&repo, &["stash", "create"])?.trim().to_owned();
    let ref_name = format!("{BENCH_REF_PREFIX}/{head}");
    if let Ok(existing) = git(&repo, &["rev-parse", "--verify", ref_name.as_str()]) {
        let existing = existing.trim();
        // Refuse to clobber a previously captured DIRTY snapshot with a
        // different dirty tree. A clean baseline (existing == HEAD) is the
        // no-op placeholder and may be silently upgraded when the loop moves
        // to a real dirty tree; an identical re-snapshot is also idempotent.
        let existing_is_dirty = !existing.is_empty() && existing != head;
        if existing_is_dirty && existing != stash && !stash.is_empty() {
            return Err(format!(
                "bench snapshot: a different snapshot for {head} already exists at {ref_name}; \
                 restore or list first"
            ));
        }
    }
    let workdir_clean = stash.is_empty();
    if !stash.is_empty() {
        git(&repo, &["update-ref", ref_name.as_str(), stash.as_str()])?;
    } else {
        // Clean worktree: record HEAD as the ref so subsequent restore has a
        // stable handle.
        git(&repo, &["update-ref", ref_name.as_str(), head.as_str()])?;
    }
    Ok(BenchSnapshot {
        ref_name,
        head,
        stash,
        workdir_clean,
    })
}

/// Revert a worktree to a [`BenchSnapshot`].
///
/// `Files` mode checks out only the dirty-state tree, leaving HEAD alone.
/// `Full` mode resets HEAD to the snapshot and then checks the tree out, so
/// committed state added during the loop is also undone.
pub fn bench_restore(
    path: &Path,
    snapshot: &BenchSnapshot,
    mode: BenchRestoreMode,
) -> Result<(), String> {
    let repo = repo_root(path)?;
    if !git(&repo, &["ls-files", "-u", "-z"])?.is_empty() {
        return Err("bench restore: unmerged index entries; resolve the merge first".into());
    }
    let stash_oid = git(&repo, &["rev-parse", "--verify", &snapshot.ref_name])?
        .trim()
        .to_owned();
    match mode {
        BenchRestoreMode::Files => {
            if !snapshot.stash.is_empty() {
                git(&repo, &["checkout", &stash_oid, "--", "."])?;
            }
        }
        BenchRestoreMode::Full => {
            git(&repo, &["reset", "--hard", &snapshot.head])?;
            if !snapshot.stash.is_empty() {
                git(&repo, &["checkout", &stash_oid, "--", "."])?;
            }
        }
    }
    Ok(())
}

/// Discard a [`BenchSnapshot`] ref. The CLI does this only after the loop
/// decided to keep the change (otherwise the snapshot stays for the next
/// attempt at the same HEAD).
pub fn bench_drop(path: &Path, snapshot: &BenchSnapshot) -> Result<(), String> {
    let repo = repo_root(path)?;
    let _ = git(&repo, &["update-ref", "-d", &snapshot.ref_name]);
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BenchSnapshot {
    pub ref_name: String,
    pub head: String,
    pub stash: String,
    pub workdir_clean: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BenchRestoreMode {
    Files,
    Full,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_round_trips_and_blame_finds_session() {
        let repo = std::env::temp_dir().join(format!(
            "memoryfold-history-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        git(&repo, &["config", "user.name", "History Test"]).unwrap();
        git(&repo, &["config", "user.email", "history@example.invalid"]).unwrap();
        fs::write(repo.join("example.rs"), "fn answer() -> u8 { 42 }\n").unwrap();
        git(&repo, &["add", "example.rs"]).unwrap();
        git(&repo, &["commit", "-qm", "create answer"]).unwrap();
        let record = SessionEvidence {
            provider: "codex".into(),
            session_id: "session-1".into(),
            link: "asserted".into(),
            source_sha256: None,
            source_bytes: None,
            updated_at: None,
            event_count: 2,
        };
        let checkpoint = store_checkpoint(&repo, "HEAD", vec![record]).unwrap();
        assert_eq!(
            read_checkpoint(&repo, "HEAD").unwrap().commit,
            checkpoint.commit
        );
        assert_eq!(
            why(&repo, "example.rs", 1).unwrap().sessions[0].session_id,
            "session-1"
        );
        let explanation = explain_line(&repo, "example.rs", 1).unwrap();
        assert_eq!(explanation.commit, checkpoint.commit);
        assert!(explanation.diff.contains("fn answer()"));
        assert_eq!(
            explanation.checkpoint.unwrap().sessions[0].session_id,
            "session-1"
        );
        assert_eq!(search(&repo, "example.rs").unwrap().len(), 1);
        assert_eq!(list(&repo).unwrap().len(), 1);
        let note = git(&repo, &["notes", "--ref", NOTE_REF, "show", "HEAD"]).unwrap();
        assert!(note.contains("MemoryFold-Checkpoint: refs/memoryfold/checkpoints/"));
        fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn appended_source_keeps_the_checkpointed_prefix_verifiable() {
        let path = std::env::temp_dir().join(format!(
            "memoryfold-source-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&path, "first turn\n").unwrap();
        let (digest, bytes) = source_digest(path.to_str().unwrap());
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"second turn\n")
            .unwrap();
        let (prefix_digest, hits) =
            verified_source_hits(&path, bytes.unwrap(), "first", 10).unwrap();
        assert_eq!(Some(prefix_digest), digest);
        assert_eq!(hits, vec![(1, "first turn".into())]);
        fs::remove_file(path).unwrap();
    }

    fn bench_repo() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "memoryfold-bench-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]).unwrap();
        git(&dir, &["config", "user.name", "Bench"]).unwrap();
        git(&dir, &["config", "user.email", "bench@example.invalid"]).unwrap();
        fs::write(dir.join("metric.txt"), "0.50\n").unwrap();
        git(&dir, &["add", "metric.txt"]).unwrap();
        git(&dir, &["commit", "-qm", "base"]).unwrap();
        dir
    }

    #[test]
    fn bench_snapshot_captures_dirty_state_and_full_restore_reverts_it() {
        let dir = bench_repo();
        // Snapshot a clean worktree — allowed; ref points at HEAD.
        let clean = bench_snapshot(&dir).unwrap();
        assert!(clean.workdir_clean);
        assert_eq!(clean.stash, "");
        // Make the loop's "change" dirty the worktree, then snapshot again.
        fs::write(dir.join("metric.txt"), "0.10\n").unwrap();
        let dirty = bench_snapshot(&dir).unwrap();
        assert!(!dirty.workdir_clean);
        assert_ne!(dirty.stash, "");
        // Pretend the loop committed a regression on top of the dirty change.
        fs::write(dir.join("metric.txt"), "0.99\n").unwrap();
        git(&dir, &["add", "metric.txt"]).unwrap();
        git(&dir, &["commit", "-qm", "worse"]).unwrap();
        // Full restore rolls HEAD back and reapplies the pre-loop dirty state.
        bench_restore(&dir, &dirty, BenchRestoreMode::Full).unwrap();
        let restored = fs::read_to_string(dir.join("metric.txt")).unwrap();
        assert_eq!(restored, "0.10\n");
        let head_after = git(&dir, &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(head_after.trim(), dirty.head);
        // Re-snapshotting the same dirty tree is idempotent.
        bench_drop(&dir, &dirty).unwrap();
        fs::write(dir.join("metric.txt"), "0.10\n").unwrap();
        let again = bench_snapshot(&dir).unwrap();
        bench_drop(&dir, &again).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bench_snapshot_refuses_to_clobber_a_different_dirty_tree_at_the_same_head() {
        let dir = bench_repo();
        // Capture a clean HEAD-marker baseline (no dirty changes yet).
        let clean = bench_snapshot(&dir).unwrap();
        assert!(clean.workdir_clean);
        // First dirty tree snapshot — allowed (upgrades the clean marker).
        fs::write(dir.join("metric.txt"), "0.05\n").unwrap();
        let dirty_one = bench_snapshot(&dir).unwrap();
        assert!(!dirty_one.workdir_clean);
        // Replace the working tree with a SECOND different dirty tree at the
        // same HEAD. The existing ref still points at the first dirty tree,
        // so the upgrade must refuse.
        fs::write(dir.join("metric.txt"), "0.07\n").unwrap();
        let err = bench_snapshot(&dir).unwrap_err();
        assert!(err.contains("a different snapshot"), "got: {err}");
        bench_drop(&dir, &clean).ok();
        bench_drop(&dir, &dirty_one).ok();
        fs::remove_dir_all(dir).unwrap();
    }
}
