//! The ATIF v2.0 and Harbor adapter: consolidated trajectories, streaming event logs, and Harbor
//! trial/job directories (including ATIF v1.x `trajectory.json`).
//!
//! Supported shapes:
//!
//! - Consolidated ATIF v2.0 `.atif.jsonl` files (`meta` line with `schema_version` starting
//!   `"ATIF-v2"` and `document_type`/`content_type` of `"trajectories"`, `"trajectory"`, or
//!   `"consolidated"`, followed by `session`, `trajectory`, `step`, `action`, and `extension`
//!   records).
//! - Streaming ATIF v2.0 `.atif-e.jsonl` files (`meta` line with `document_type`/`content_type`
//!   of `"events"`, or headerless event streams), supporting both official `EventRecord` envelopes
//!   (`{"type":"event","event":{...}}` with `response_id` deduplication and `branch.after_event_id`
//!   displacement) and flat lifecycle events (`session_start`, `trajectory_start`, `step_start`,
//!   `message`, `action_call`, `action_result`, `step_end`, `trajectory_end`, `session_end`).
//! - ATIF v1.x monolithic `trajectory.json` files (`schema_version` starting `"ATIF-v1."` with a
//!   `steps` array).
//! - Harbor trial directories containing `result.json` plus a trajectory file (either directly in
//!   the trial directory or under `agent/`), preferring `.atif.jsonl` over `.atif-e.jsonl` over
//!   `trajectory.json`.
//! - Harbor job directories containing one or more trial subdirectories (discovered recursively):
//!   one [`RunRecord`] for the job, one [`ShardRecord`] per trial, and one [`AttemptRecord`] per
//!   trajectory.
//! - Directories of standalone ATIF files: non-ATIF sidecars (`*.meta.json`, `meta.json`, logs,
//!   unrelated JSON/JSONL) are skipped, and empty directories fail closed with
//!   [`AdapterError::Shape`].
//!
//! Inner extensions (`org.opentelemetry.trace`, `com.harborframework.evaluation`,
//! `ai.webfold.trace-ledger`, `ai.webfold.trace_ledger`, `ai.webfold.telos`) are persisted as
//! [`AnnotationRecord`] rows. Transport-only outer `event.extensions` on streaming `EventRecord`
//! lines are never promoted.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::experiment::adapters::{config_digest, file_digest, meta_for};
use crate::experiment::schema::{
    sha256_hex, AnnotationRecord, AttemptRecord, Fingerprint, Identity, MetricRecord, RecordKind,
    RunRecord, ShardRecord, UNKNOWN,
};
use crate::experiment::source::{
    as_f64, as_str, as_u64, first_str, read_json, AdapterError, NormalizedRun, SourceAdapter,
    SourceArtifact, SourceFormat,
};

const HARBOR_EVAL_NS: &str = "com.harborframework.evaluation";
const OTEL_TRACE_NS: &str = "org.opentelemetry.trace";
const WEBFOLD_SAFETY_NS: &str = "ai.webfold.safety";
const WEBFOLD_TRACE_LEDGER_NS: &str = "ai.webfold.trace-ledger";
const WEBFOLD_TRACE_LEDGER_ALT_NS: &str = "ai.webfold.trace_ledger";
const WEBFOLD_TELOS_NS: &str = "ai.webfold.telos";

const PRESERVED_EXT_NAMESPACES: &[&str] = &[
    HARBOR_EVAL_NS,
    WEBFOLD_TRACE_LEDGER_NS,
    WEBFOLD_TRACE_LEDGER_ALT_NS,
    WEBFOLD_TELOS_NS,
];

const FLAT_EVENT_TYPES: &[&str] = &[
    "session_start",
    "trajectory_start",
    "step_start",
    "message",
    "action_call",
    "action_result",
    "step_end",
    "trajectory_end",
    "session_end",
];

/// Reads ATIF v2.0 files, ATIF v1.x trajectories, and Harbor trial/job directories.
pub struct AtifV2Adapter;

impl SourceAdapter for AtifV2Adapter {
    fn format(&self) -> SourceFormat {
        SourceFormat::AtifV2
    }

    fn absorb(&self, path: &Path) -> Result<Vec<NormalizedRun>, AdapterError> {
        if path.is_file() {
            let root = path.parent().unwrap_or(Path::new("."));
            return Ok(vec![absorb_standalone_file(path, root)?]);
        }
        if !path.is_dir() {
            // Surface NotFound / permission errors cleanly via std::fs::metadata.
            std::fs::metadata(path)?;
            return Err(AdapterError::Shape(format!(
                "{} is neither a file nor a directory",
                path.display()
            )));
        }

        if let Some(traj_path) = find_trial_trajectory(path) {
            return Ok(vec![absorb_harbor_trial(path, &traj_path)?]);
        }

        let trial_dirs = discover_harbor_trials(path)?;
        if !trial_dirs.is_empty() {
            return Ok(vec![absorb_harbor_job(path, &trial_dirs)?]);
        }

        let files = atif_files(path)?;
        if files.is_empty() {
            return Err(AdapterError::Shape(format!(
                "{} holds no ATIF v2.0 or Harbor sources",
                path.display()
            )));
        }
        files
            .iter()
            .map(|file| absorb_standalone_file(file, path))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DocMode {
    Consolidated,
    Events,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileKind {
    AtifV2Ndjson,
    AtifV1Json,
}

#[derive(Clone, Debug, Default)]
struct TokenMetrics {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    cost_usd: Option<f64>,
    duration_ms: Option<f64>,
    total_steps: Option<u64>,
    total_llm_calls: Option<u64>,
}

impl TokenMetrics {
    fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
            && self.reasoning_tokens.is_none()
            && self.cost_usd.is_none()
            && self.duration_ms.is_none()
            && self.total_steps.is_none()
            && self.total_llm_calls.is_none()
    }

    fn merge_patch(&mut self, other: &TokenMetrics) {
        if let Some(v) = other.input_tokens {
            self.input_tokens = Some(v);
        }
        if let Some(v) = other.output_tokens {
            self.output_tokens = Some(v);
        }
        if let Some(v) = other.cache_read_tokens {
            self.cache_read_tokens = Some(v);
        }
        if let Some(v) = other.cache_write_tokens {
            self.cache_write_tokens = Some(v);
        }
        if let Some(v) = other.reasoning_tokens {
            self.reasoning_tokens = Some(v);
        }
        if let Some(v) = other.cost_usd {
            self.cost_usd = Some(v);
        }
        if let Some(v) = other.duration_ms {
            self.duration_ms = Some(v);
        }
        if let Some(v) = other.total_steps {
            self.total_steps = Some(v);
        }
        if let Some(v) = other.total_llm_calls {
            self.total_llm_calls = Some(v);
        }
    }

    fn add_from(&mut self, other: &TokenMetrics) {
        add_opt_u64(&mut self.input_tokens, other.input_tokens);
        add_opt_u64(&mut self.output_tokens, other.output_tokens);
        add_opt_u64(&mut self.cache_read_tokens, other.cache_read_tokens);
        add_opt_u64(&mut self.cache_write_tokens, other.cache_write_tokens);
        add_opt_u64(&mut self.reasoning_tokens, other.reasoning_tokens);
        add_opt_f64(&mut self.cost_usd, other.cost_usd);
        add_opt_f64(&mut self.duration_ms, other.duration_ms);
        add_opt_u64(&mut self.total_steps, other.total_steps);
        add_opt_u64(&mut self.total_llm_calls, other.total_llm_calls);
    }

    fn fill_missing_from(&mut self, fallback: &TokenMetrics) {
        if self.input_tokens.is_none() {
            self.input_tokens = fallback.input_tokens;
        }
        if self.output_tokens.is_none() {
            self.output_tokens = fallback.output_tokens;
        }
        if self.cache_read_tokens.is_none() {
            self.cache_read_tokens = fallback.cache_read_tokens;
        }
        if self.cache_write_tokens.is_none() {
            self.cache_write_tokens = fallback.cache_write_tokens;
        }
        if self.reasoning_tokens.is_none() {
            self.reasoning_tokens = fallback.reasoning_tokens;
        }
        if self.cost_usd.is_none() {
            self.cost_usd = fallback.cost_usd;
        }
        if self.duration_ms.is_none() {
            self.duration_ms = fallback.duration_ms;
        }
        if self.total_steps.is_none() {
            self.total_steps = fallback.total_steps;
        }
        if self.total_llm_calls.is_none() {
            self.total_llm_calls = fallback.total_llm_calls;
        }
    }

    fn total_tokens(&self) -> Option<u64> {
        match (self.input_tokens, self.output_tokens) {
            (Some(i), Some(o)) => Some(i.saturating_add(o)),
            (Some(i), None) => Some(i),
            (None, Some(o)) => Some(o),
            (None, None) => None,
        }
    }
}

fn add_opt_u64(dst: &mut Option<u64>, src: Option<u64>) {
    if let Some(v) = src {
        *dst = Some(dst.unwrap_or(0).saturating_add(v));
    }
}

fn add_opt_f64(dst: &mut Option<f64>, src: Option<f64>) {
    if let Some(v) = src {
        *dst = Some(dst.unwrap_or(0.0) + v);
    }
}

#[derive(Clone, Debug, Default)]
struct ActionAcc {
    action_id: String,
    event_ids: Vec<String>,
    metrics: TokenMetrics,
    end_ms: Option<i64>,
    extensions: Vec<(String, Value)>,
}

#[derive(Clone, Debug, Default)]
struct StepAcc {
    step_id: Option<u64>,
    response_id: Option<String>,
    source: Option<String>,
    model: Option<String>,
    stop_reason: Option<String>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    metrics: TokenMetrics,
    event_ids: Vec<String>,
    actions: Vec<ActionAcc>,
    extensions: Vec<(String, Value)>,
}

#[derive(Clone, Debug, Default)]
struct TrajAcc {
    trajectory_id: String,
    title: Option<String>,
    status: Option<String>,
    agent_name: Option<String>,
    agent_version: Option<String>,
    model: Option<String>,
    git_head: Option<String>,
    parent_trajectory_id: Option<String>,
    parent_reason: Option<String>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    final_metrics: TokenMetrics,
    steps: Vec<StepAcc>,
    extensions: Vec<(String, Value)>,
    extra: Option<Map<String, Value>>,
    response_to_step: BTreeMap<String, usize>,
    branch_seq: u32,
}

#[derive(Clone, Debug, Default)]
struct SessionAcc {
    session_id: Option<String>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    final_metrics: TokenMetrics,
    extensions: Vec<(String, Value)>,
}

#[derive(Clone, Debug)]
struct ParsedDoc {
    kind: FileKind,
    session: SessionAcc,
    traj_order: Vec<String>,
    trajs: BTreeMap<String, TrajAcc>,
    timeline_secs: Vec<u64>,
    raw_bytes: Vec<u8>,
    media_type: &'static str,
}

impl ParsedDoc {
    fn ensure_traj(&mut self, trajectory_id: &str) -> &mut TrajAcc {
        if !self.trajs.contains_key(trajectory_id) {
            self.traj_order.push(trajectory_id.to_string());
            self.trajs.insert(
                trajectory_id.to_string(),
                TrajAcc {
                    trajectory_id: trajectory_id.to_string(),
                    ..TrajAcc::default()
                },
            );
        }
        self.trajs
            .get_mut(trajectory_id)
            .expect("trajectory was just inserted")
    }

    fn record_timestamp(&mut self, ts: Option<&str>) -> Option<i64> {
        let ms = ts.and_then(rfc3339_to_ms)?;
        if ms >= 0 {
            self.timeline_secs.push((ms / 1000) as u64);
        }
        Some(ms)
    }

    fn first_model(&self) -> Option<String> {
        for tid in &self.traj_order {
            if let Some(traj) = self.trajs.get(tid) {
                if let Some(m) = &traj.model {
                    return Some(m.clone());
                }
                for step in &traj.steps {
                    if let Some(m) = &step.model {
                        return Some(m.clone());
                    }
                }
            }
        }
        None
    }

    fn all_extensions(&self) -> Vec<&(String, Value)> {
        let mut out = Vec::new();
        for ext in &self.session.extensions {
            out.push(ext);
        }
        for tid in &self.traj_order {
            if let Some(traj) = self.trajs.get(tid) {
                for ext in &traj.extensions {
                    out.push(ext);
                }
                for step in &traj.steps {
                    for ext in &step.extensions {
                        out.push(ext);
                    }
                    for action in &step.actions {
                        for ext in &action.extensions {
                            out.push(ext);
                        }
                    }
                }
            }
        }
        out
    }

    fn first_extra_str(&self, keys: &[&str]) -> Option<String> {
        for tid in &self.traj_order {
            if let Some(extra) = self.trajs.get(tid).and_then(|t| t.extra.as_ref()) {
                for key in keys {
                    if let Some(val) = extra.get(*key).and_then(non_empty_str) {
                        return Some(val);
                    }
                }
            }
        }
        None
    }

    fn first_ext_str(&self, namespaces: &[&str], keys: &[&str]) -> Option<String> {
        let exts = self.all_extensions();
        for ns in namespaces {
            for (ext_ns, data) in &exts {
                if ext_ns != ns {
                    continue;
                }
                for key in keys {
                    if let Some(val) = data.get(*key).and_then(non_empty_str) {
                        return Some(val);
                    }
                }
            }
        }
        None
    }
}

fn non_empty_str(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn is_v2_schema_version(s: &str) -> bool {
    if s == "ATIF-v2" {
        return true;
    }
    let Some(rest) = s.strip_prefix("ATIF-v2.") else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

fn is_v1_schema_version(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("ATIF-v1.") else {
        return false;
    };
    !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

fn parse_doc_mode_value(s: &str) -> Option<DocMode> {
    match s.trim() {
        "trajectories" | "trajectory" | "consolidated" => Some(DocMode::Consolidated),
        "events" => Some(DocMode::Events),
        _ => None,
    }
}

fn is_flat_event_type(s: &str) -> bool {
    FLAT_EVENT_TYPES.contains(&s)
}

fn find_trial_trajectory(dir: &Path) -> Option<PathBuf> {
    let candidates = [
        dir.join("trajectory.atif.jsonl"),
        dir.join("trajectory.atif-e.jsonl"),
        dir.join("trajectory.json"),
        dir.join("agent").join("trajectory.atif.jsonl"),
        dir.join("agent").join("trajectory.atif-e.jsonl"),
        dir.join("agent").join("trajectory.json"),
    ];
    for c in candidates {
        if c.is_file() {
            return Some(c);
        }
    }
    if dir.join("result.json").is_file() {
        for base in [dir.to_path_buf(), dir.join("agent")] {
            if !base.is_dir() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&base) else {
                continue;
            };
            let mut files: Vec<PathBuf> = entries
                .filter_map(std::result::Result::ok)
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .collect();
            files.sort();
            if let Some(p) = files
                .iter()
                .find(|p| has_suffix(p, ".atif.jsonl"))
                .or_else(|| files.iter().find(|p| has_suffix(p, ".atif-e.jsonl")))
            {
                return Some(p.clone());
            }
        }
    }
    None
}

fn discover_harbor_trials(root: &Path) -> Result<Vec<PathBuf>, AdapterError> {
    let mut subdirs: Vec<PathBuf> = std::fs::read_dir(root)?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    subdirs.sort();

    let mut out = Vec::new();
    for sub in subdirs {
        if find_trial_trajectory(&sub).is_some() {
            out.push(sub);
        } else {
            out.extend(discover_harbor_trials(&sub)?);
        }
    }
    Ok(out)
}

fn has_suffix(path: &Path, suffix: &str) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().ends_with(suffix))
        .unwrap_or(false)
}

fn is_sidecar_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().map(|n| n.to_string_lossy()) else {
        return true;
    };
    name == "meta.json"
        || name.ends_with(".meta.json")
        || name == "config.json"
        || name.ends_with(".log")
        || name.ends_with(".txt")
        || name.ends_with(".md")
}

fn atif_files(dir: &Path) -> Result<Vec<PathBuf>, AdapterError> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    entries.sort();

    let mut out = Vec::new();
    for p in entries {
        if has_suffix(&p, ".atif.jsonl") || has_suffix(&p, ".atif-e.jsonl") {
            out.push(p);
            continue;
        }
        if is_sidecar_filename(&p) {
            continue;
        }
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        if ext != "json" && ext != "jsonl" {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else {
            continue;
        };
        if looks_like_atif(&text) {
            out.push(p);
        }
    }
    Ok(out)
}

fn looks_like_atif(text: &str) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Ok(doc) = serde_json::from_str::<Value>(trimmed) {
        if doc
            .get("schema_version")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("ATIF-"))
        {
            return true;
        }
        if let Some(t) = doc.get("type").and_then(Value::as_str) {
            if t == "meta" {
                let sv = doc
                    .get("meta")
                    .and_then(|m| m.get("schema_version"))
                    .or_else(|| doc.get("schema_version"))
                    .and_then(Value::as_str);
                return sv.is_some_and(|s| s.starts_with("ATIF-"));
            }
            if t == "event" && doc.get("event").is_some_and(Value::is_object) {
                return true;
            }
            if is_flat_event_type(t) {
                return true;
            }
        }
        return false;
    }
    let Some(first_line) = trimmed.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return false;
    };
    let Ok(first) = serde_json::from_str::<Value>(first_line) else {
        return false;
    };
    match first.get("type").and_then(Value::as_str) {
        Some("meta") => {
            let sv = first
                .get("meta")
                .and_then(|m| m.get("schema_version"))
                .or_else(|| first.get("schema_version"))
                .and_then(Value::as_str);
            sv.is_some_and(|s| s.starts_with("ATIF-"))
        }
        Some("event") => first.get("event").is_some_and(Value::is_object),
        Some(t) => is_flat_event_type(t),
        None => false,
    }
}

fn read_atif_file(path: &Path) -> Result<ParsedDoc, AdapterError> {
    let raw_bytes = std::fs::read(path)?;
    let text = std::str::from_utf8(&raw_bytes)
        .map_err(|e| AdapterError::Shape(format!("{}: invalid UTF-8: {e}", path.display())))?;
    parse_atif_text(path, raw_bytes.clone(), text)
}

fn parse_atif_text(path: &Path, raw_bytes: Vec<u8>, text: &str) -> Result<ParsedDoc, AdapterError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let non_empty: Vec<(usize, &str)> = text
        .lines()
        .enumerate()
        .filter_map(|(idx, line)| {
            let t = line.trim();
            if t.is_empty() {
                None
            } else {
                Some((idx + 1, t))
            }
        })
        .collect();
    if non_empty.is_empty() {
        return Err(AdapterError::Shape(format!(
            "{}: empty ATIF input",
            path.display()
        )));
    }

    let first_parsed = serde_json::from_str::<Value>(non_empty[0].1);
    let first = match first_parsed {
        Ok(v) => v,
        Err(line_err) => {
            if let Ok(full) = serde_json::from_str::<Value>(text.trim()) {
                return parse_v1_doc(path, raw_bytes, &full);
            }
            return Err(AdapterError::Shape(format!(
                "{}:{}: {line_err}",
                path.display(),
                non_empty[0].0
            )));
        }
    };

    if !first.is_object() {
        return Err(AdapterError::Shape(format!(
            "{}:{}: expected JSON object",
            path.display(),
            non_empty[0].0
        )));
    }

    // Single JSON object without `type` -> ATIF v1.x document (or invalid schema error).
    if non_empty.len() == 1 && first.get("type").is_none() && first.get("schema_version").is_some()
    {
        return parse_v1_doc(path, raw_bytes, &first);
    }

    let mut records: Vec<(usize, Value)> = Vec::with_capacity(non_empty.len());
    records.push((non_empty[0].0, first));
    for (line_no, line) in &non_empty[1..] {
        let val: Value = serde_json::from_str(line)
            .map_err(|e| AdapterError::Shape(format!("{}:{line_no}: {e}", path.display())))?;
        if !val.is_object() {
            return Err(AdapterError::Shape(format!(
                "{}:{line_no}: expected JSON object",
                path.display()
            )));
        }
        records.push((*line_no, val));
    }

    let (first_line_no, first_rec) = &records[0];
    let first_type = first_rec.get("type").and_then(Value::as_str);

    let mut doc = ParsedDoc {
        kind: FileKind::AtifV2Ndjson,
        session: SessionAcc::default(),
        traj_order: Vec::new(),
        trajs: BTreeMap::new(),
        timeline_secs: Vec::new(),
        raw_bytes,
        media_type: "application/x-ndjson",
    };

    let (mode, start_idx) = match first_type {
        Some("meta") => {
            let meta_obj = if let Some(m) = first_rec.get("meta") {
                m.as_object().ok_or_else(|| {
                    AdapterError::Shape(format!(
                        "{}:{first_line_no}: meta must be an object",
                        path.display()
                    ))
                })?
            } else {
                first_rec.as_object().expect("checked object")
            };
            let schema_version = meta_obj
                .get("schema_version")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    AdapterError::Shape(format!(
                        "{}:{first_line_no}: meta missing schema_version",
                        path.display()
                    ))
                })?;
            if !is_v2_schema_version(schema_version) {
                return Err(AdapterError::Shape(format!(
                    "{}:{first_line_no}: unsupported ATIF schema_version {schema_version:?}",
                    path.display()
                )));
            }
            let doc_mode = meta_obj
                .get("document_type")
                .and_then(Value::as_str)
                .map(|s| {
                    parse_doc_mode_value(s).ok_or_else(|| {
                        AdapterError::Shape(format!(
                            "{}:{first_line_no}: unsupported document_type {s:?}",
                            path.display()
                        ))
                    })
                })
                .transpose()?;
            let content_mode = meta_obj
                .get("content_type")
                .and_then(Value::as_str)
                .map(|s| {
                    parse_doc_mode_value(s).ok_or_else(|| {
                        AdapterError::Shape(format!(
                            "{}:{first_line_no}: unsupported content_type {s:?}",
                            path.display()
                        ))
                    })
                })
                .transpose()?;
            let mode = match (doc_mode, content_mode) {
                (Some(a), Some(b)) if a != b => {
                    return Err(AdapterError::Shape(format!(
                        "{}:{first_line_no}: conflicting document_type and content_type",
                        path.display()
                    )));
                }
                (Some(a), _) | (None, Some(a)) => a,
                (None, None) => {
                    return Err(AdapterError::Shape(format!(
                        "{}:{first_line_no}: meta missing document_type/content_type",
                        path.display()
                    )));
                }
            };
            doc.record_timestamp(meta_obj.get("create_time").and_then(Value::as_str));
            if let Some(exts) = meta_obj.get("extensions").and_then(Value::as_object) {
                collect_extensions(exts, &mut doc.session.extensions);
            }
            (mode, 1)
        }
        Some("event") => (DocMode::Events, 0),
        Some(t) if is_flat_event_type(t) => (DocMode::Events, 0),
        _ => {
            if let Some(sv) = first_rec.get("schema_version").and_then(Value::as_str) {
                return Err(AdapterError::Shape(format!(
                    "{}:{first_line_no}: unsupported ATIF schema_version {sv:?}",
                    path.display()
                )));
            }
            return Err(AdapterError::Shape(format!(
                "{}:{first_line_no}: expected ATIF v2.0 meta or event record",
                path.display()
            )));
        }
    };

    match mode {
        DocMode::Consolidated => parse_consolidated_records(path, &records[start_idx..], &mut doc)?,
        DocMode::Events => parse_event_records(path, &records[start_idx..], &mut doc)?,
    }

    if doc.trajs.is_empty() {
        return Err(AdapterError::Shape(format!(
            "{}: ATIF document contains no trajectory records",
            path.display()
        )));
    }
    doc.timeline_secs.sort_unstable();
    doc.timeline_secs.dedup();
    Ok(doc)
}

fn parse_consolidated_records(
    path: &Path,
    records: &[(usize, Value)],
    doc: &mut ParsedDoc,
) -> Result<(), AdapterError> {
    let mut saw_trajectory = false;
    for (line_no, rec) in records {
        let rtype = rec.get("type").and_then(Value::as_str).ok_or_else(|| {
            AdapterError::Shape(format!("{}:{line_no}: missing type", path.display()))
        })?;
        match rtype {
            "session" => {
                if let Some(sid) = rec.get("session_id").and_then(non_empty_str) {
                    doc.session.session_id = Some(sid);
                }
                let payload = rec.get("session").unwrap_or(rec);
                patch_session(payload, doc);
            }
            "trajectory" => {
                saw_trajectory = true;
                if let Some(sid) = rec.get("session_id").and_then(non_empty_str) {
                    if doc.session.session_id.is_none() {
                        doc.session.session_id = Some(sid);
                    }
                }
                let tid = rec
                    .get("trajectory_id")
                    .and_then(non_empty_str)
                    .or_else(|| doc.session.session_id.clone())
                    .ok_or_else(|| {
                        AdapterError::Shape(format!(
                            "{}:{line_no}: trajectory missing trajectory_id",
                            path.display()
                        ))
                    })?;
                let payload = rec.get("trajectory").unwrap_or(rec);
                let start_ms = doc.record_timestamp(as_str(payload, "start_time").as_deref());
                let end_ms = doc.record_timestamp(as_str(payload, "end_time").as_deref());
                let traj = doc.ensure_traj(&tid);
                patch_trajectory(traj, payload, start_ms, end_ms);
            }
            "step" => {
                if let Some(sid) = rec.get("session_id").and_then(non_empty_str) {
                    if doc.session.session_id.is_none() {
                        doc.session.session_id = Some(sid);
                    }
                }
                let tid = rec
                    .get("trajectory_id")
                    .and_then(non_empty_str)
                    .or_else(|| doc.traj_order.last().cloned())
                    .ok_or_else(|| {
                        AdapterError::Shape(format!(
                            "{}:{line_no}: step missing trajectory_id",
                            path.display()
                        ))
                    })?;
                let payload = rec.get("step").unwrap_or(rec);
                let start_ms = doc.record_timestamp(as_str(payload, "start_time").as_deref());
                let end_ms = doc.record_timestamp(as_str(payload, "end_time").as_deref());
                let mut action_times = Vec::new();
                if let Some(actions) = payload.get("actions").and_then(Value::as_array) {
                    for a in actions {
                        action_times.push(doc.record_timestamp(as_str(a, "end_time").as_deref()));
                        let _ = doc.record_timestamp(as_str(a, "start_time").as_deref());
                    }
                }
                let traj = doc.ensure_traj(&tid);
                let step = build_step_acc(payload, None, start_ms, end_ms, &action_times);
                let idx = traj.steps.len();
                if let Some(rid) = &step.response_id {
                    traj.response_to_step.insert(rid.clone(), idx);
                }
                traj.steps.push(step);
            }
            "action" => {
                let tid = rec
                    .get("trajectory_id")
                    .and_then(non_empty_str)
                    .or_else(|| doc.traj_order.last().cloned())
                    .ok_or_else(|| {
                        AdapterError::Shape(format!(
                            "{}:{line_no}: action missing trajectory_id",
                            path.display()
                        ))
                    })?;
                let payload = rec.get("action").unwrap_or(rec);
                let step_id = as_u64(rec, "step_id").or_else(|| as_u64(payload, "step_id"));
                let start_ms = doc.record_timestamp(as_str(payload, "start_time").as_deref());
                let _ = start_ms;
                let end_ms = doc.record_timestamp(as_str(payload, "end_time").as_deref());
                let traj = doc.ensure_traj(&tid);
                fold_action_into_traj(traj, payload, step_id, None, end_ms);
            }
            "extension" => {
                let ext = rec.get("extension").unwrap_or(rec);
                let Some(ns) = as_str(ext, "namespace").filter(|s| !s.is_empty()) else {
                    return Err(AdapterError::Shape(format!(
                        "{}:{line_no}: extension missing namespace",
                        path.display()
                    )));
                };
                let data = ext.get("data").cloned().unwrap_or(Value::Null);
                if let Some(tid) = rec.get("trajectory_id").and_then(non_empty_str) {
                    let traj = doc.ensure_traj(&tid);
                    traj.extensions.push((ns, data));
                } else {
                    doc.session.extensions.push((ns, data));
                }
            }
            other => {
                return Err(AdapterError::Shape(format!(
                    "{}:{line_no}: unexpected record type {other:?} in consolidated ATIF v2.0 file",
                    path.display()
                )));
            }
        }
    }
    if !saw_trajectory {
        return Err(AdapterError::Shape(format!(
            "{}: consolidated ATIF v2.0 file holds no trajectory records",
            path.display()
        )));
    }
    Ok(())
}

fn parse_event_records(
    path: &Path,
    records: &[(usize, Value)],
    doc: &mut ParsedDoc,
) -> Result<(), AdapterError> {
    for (line_no, rec) in records {
        let rtype = rec.get("type").and_then(Value::as_str).ok_or_else(|| {
            AdapterError::Shape(format!("{}:{line_no}: missing type", path.display()))
        })?;
        match rtype {
            "event" => {
                let ev = rec.get("event").and_then(Value::as_object).ok_or_else(|| {
                    AdapterError::Shape(format!(
                        "{}:{line_no}: event record missing event object",
                        path.display()
                    ))
                })?;
                let ev_id = ev
                    .get("event_id")
                    .and_then(non_empty_str)
                    .unwrap_or_default();
                let ev_ts_ms = doc.record_timestamp(ev.get("timestamp").and_then(Value::as_str));
                let ev_response_id = ev.get("response_id").and_then(non_empty_str);

                if let Some(sid) = rec.get("session_id").and_then(non_empty_str) {
                    if doc.session.session_id.is_none() {
                        doc.session.session_id = Some(sid);
                    }
                }

                // Intentionally ignore outer transport-only `ev.get("extensions")`.
                if let Some(session_patch) = ev.get("session") {
                    patch_session(session_patch, doc);
                    continue;
                }

                let tid = rec
                    .get("trajectory_id")
                    .and_then(non_empty_str)
                    .or_else(|| doc.traj_order.last().cloned())
                    .ok_or_else(|| {
                        AdapterError::Shape(format!(
                            "{}:{line_no}: event missing trajectory_id",
                            path.display()
                        ))
                    })?;

                if let Some(branch) = ev.get("branch").and_then(Value::as_object) {
                    if let Some(after_id) = branch.get("after_event_id").and_then(non_empty_str) {
                        let reason = branch
                            .get("reason")
                            .and_then(non_empty_str)
                            .unwrap_or_else(|| "branch".to_string());
                        apply_branch(doc, &tid, &after_id, &reason);
                    }
                }

                if let Some(traj_patch) = ev.get("trajectory") {
                    let s = doc
                        .record_timestamp(as_str(traj_patch, "start_time").as_deref())
                        .or(ev_ts_ms);
                    let e = doc
                        .record_timestamp(as_str(traj_patch, "end_time").as_deref())
                        .or(ev_ts_ms);
                    let traj = doc.ensure_traj(&tid);
                    patch_trajectory(traj, traj_patch, s, e);
                }

                if let Some(step_ev) = ev.get("step") {
                    let s = doc
                        .record_timestamp(as_str(step_ev, "start_time").as_deref())
                        .or(ev_ts_ms);
                    let e = doc
                        .record_timestamp(as_str(step_ev, "end_time").as_deref())
                        .or(ev_ts_ms);
                    let mut action_times = Vec::new();
                    if let Some(actions) = step_ev.get("actions").and_then(Value::as_array) {
                        for a in actions {
                            let _ = doc.record_timestamp(as_str(a, "start_time").as_deref());
                            action_times
                                .push(doc.record_timestamp(as_str(a, "end_time").as_deref()).or(e));
                        }
                    }
                    let traj = doc.ensure_traj(&tid);
                    fold_step_event(
                        traj,
                        step_ev,
                        if ev_id.is_empty() {
                            None
                        } else {
                            Some(ev_id.as_str())
                        },
                        ev_response_id.as_deref(),
                        s,
                        e,
                        &action_times,
                    );
                }

                if let Some(action_ev) = ev.get("action") {
                    let _ = doc.record_timestamp(as_str(action_ev, "start_time").as_deref());
                    let e = doc
                        .record_timestamp(as_str(action_ev, "end_time").as_deref())
                        .or(ev_ts_ms);
                    let traj = doc.ensure_traj(&tid);
                    fold_action_into_traj(
                        traj,
                        action_ev,
                        as_u64(action_ev, "step_id"),
                        if ev_id.is_empty() {
                            None
                        } else {
                            Some(ev_id.as_str())
                        },
                        e,
                    );
                }
            }
            "extension" => {
                let ext = rec.get("extension").unwrap_or(rec);
                let Some(ns) = as_str(ext, "namespace").filter(|s| !s.is_empty()) else {
                    return Err(AdapterError::Shape(format!(
                        "{}:{line_no}: extension missing namespace",
                        path.display()
                    )));
                };
                let data = ext.get("data").cloned().unwrap_or(Value::Null);
                if let Some(tid) = rec.get("trajectory_id").and_then(non_empty_str) {
                    let traj = doc.ensure_traj(&tid);
                    traj.extensions.push((ns, data));
                } else {
                    doc.session.extensions.push((ns, data));
                }
            }
            t if is_flat_event_type(t) => {
                parse_flat_event(t, rec, doc);
            }
            other => {
                return Err(AdapterError::Shape(format!(
                    "{}:{line_no}: unexpected record type {other:?} in ATIF v2.0 events file",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

fn parse_flat_event(event_type: &str, rec: &Value, doc: &mut ParsedDoc) {
    let ts_ms = doc.record_timestamp(as_str(rec, "timestamp").as_deref());
    let start_ms = doc
        .record_timestamp(as_str(rec, "start_time").as_deref())
        .or(ts_ms);
    let end_ms = doc
        .record_timestamp(as_str(rec, "end_time").as_deref())
        .or(ts_ms);

    if let Some(sid) = rec.get("session_id").and_then(non_empty_str) {
        if doc.session.session_id.is_none() {
            doc.session.session_id = Some(sid);
        }
    }

    match event_type {
        "session_start" | "session_end" => {
            doc.session.start_ms = min_opt(doc.session.start_ms, start_ms);
            doc.session.end_ms = max_opt(doc.session.end_ms, end_ms);
            patch_session(rec, doc);
        }
        "trajectory_start" | "trajectory_end" => {
            let tid = rec
                .get("trajectory_id")
                .and_then(non_empty_str)
                .or_else(|| doc.traj_order.last().cloned())
                .or_else(|| doc.session.session_id.clone())
                .unwrap_or_else(|| "default".to_string());
            let traj = doc.ensure_traj(&tid);
            patch_trajectory(traj, rec, start_ms, end_ms);
        }
        "step_start" | "message" | "step_end" => {
            let tid = rec
                .get("trajectory_id")
                .and_then(non_empty_str)
                .or_else(|| doc.traj_order.last().cloned())
                .or_else(|| doc.session.session_id.clone())
                .unwrap_or_else(|| "default".to_string());
            let step_id = as_u64(rec, "step_id");
            let response_id = rec
                .get("response_id")
                .and_then(non_empty_str)
                .or_else(|| rec.pointer("/metrics/response_id").and_then(non_empty_str));
            let traj = doc.ensure_traj(&tid);
            let existing_idx = if let Some(sid) = step_id {
                traj.steps.iter().rposition(|s| s.step_id == Some(sid))
            } else if let Some(rid) = response_id.as_deref() {
                traj.response_to_step.get(rid).copied()
            } else if event_type == "step_end" {
                traj.steps.len().checked_sub(1)
            } else {
                None
            };
            if let Some(idx) = existing_idx {
                let step = &mut traj.steps[idx];
                step.start_ms = min_opt(step.start_ms, start_ms);
                step.end_ms = max_opt(step.end_ms, end_ms);
                if let Some(src) = rec
                    .get("source")
                    .or_else(|| rec.get("role"))
                    .and_then(non_empty_str)
                {
                    step.source = Some(src);
                }
                if let Some(m) = extract_model(rec) {
                    step.model = Some(m);
                }
                if let Some(sr) = rec.get("stop_reason").and_then(non_empty_str) {
                    step.stop_reason = Some(sr);
                }
                if let Some(m) = rec.get("metrics") {
                    step.metrics.merge_patch(&parse_step_metrics(m));
                }
                if let Some(exts) = rec.get("extensions").and_then(Value::as_object) {
                    collect_extensions(exts, &mut step.extensions);
                }
                if let Some(rid) = response_id {
                    step.response_id = Some(rid.clone());
                    traj.response_to_step.insert(rid, idx);
                }
            } else {
                let mut step = build_step_acc(rec, response_id.as_deref(), start_ms, end_ms, &[]);
                if step.source.is_none() {
                    step.source = rec.get("role").and_then(non_empty_str);
                }
                let idx = traj.steps.len();
                if let Some(rid) = &step.response_id {
                    traj.response_to_step.insert(rid.clone(), idx);
                }
                traj.steps.push(step);
            }
        }
        "action_call" | "action_result" => {
            let tid = rec
                .get("trajectory_id")
                .and_then(non_empty_str)
                .or_else(|| doc.traj_order.last().cloned())
                .or_else(|| doc.session.session_id.clone())
                .unwrap_or_else(|| "default".to_string());
            let step_id = as_u64(rec, "step_id");
            let ev_id = rec.get("event_id").and_then(non_empty_str);
            let traj = doc.ensure_traj(&tid);
            fold_action_into_traj(traj, rec, step_id, ev_id.as_deref(), end_ms);
        }
        _ => {}
    }
}

fn parse_v1_doc(
    path: &Path,
    raw_bytes: Vec<u8>,
    doc_val: &Value,
) -> Result<ParsedDoc, AdapterError> {
    let schema_version = doc_val
        .get("schema_version")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AdapterError::Shape(format!("{}: missing schema_version", path.display()))
        })?;
    if !is_v1_schema_version(schema_version) {
        return Err(AdapterError::Shape(format!(
            "{}: unsupported ATIF schema_version {schema_version:?}",
            path.display()
        )));
    }
    let Some(steps) = doc_val.get("steps").and_then(Value::as_array) else {
        return Err(AdapterError::Shape(format!(
            "{}: ATIF v1 document missing steps array",
            path.display()
        )));
    };

    let mut doc = ParsedDoc {
        kind: FileKind::AtifV1Json,
        session: SessionAcc::default(),
        traj_order: Vec::new(),
        trajs: BTreeMap::new(),
        timeline_secs: Vec::new(),
        raw_bytes,
        media_type: "application/json",
    };
    if let Some(sid) = doc_val.get("session_id").and_then(non_empty_str) {
        doc.session.session_id = Some(sid);
    }
    let root_tid = doc_val
        .get("trajectory_id")
        .and_then(non_empty_str)
        .or_else(|| doc.session.session_id.clone())
        .unwrap_or_else(|| "v1-main".to_string());
    ingest_v1_trajectory(&mut doc, &root_tid, doc_val, steps, None);
    doc.timeline_secs.sort_unstable();
    doc.timeline_secs.dedup();
    Ok(doc)
}

fn ingest_v1_trajectory(
    doc: &mut ParsedDoc,
    tid: &str,
    v: &Value,
    steps: &[Value],
    parent_tid: Option<&str>,
) {
    let mut step_accs = Vec::new();
    let mut first_ms = None;
    let mut last_ms = None;
    for step_val in steps {
        let ts_ms = doc.record_timestamp(as_str(step_val, "timestamp").as_deref());
        let s = doc
            .record_timestamp(as_str(step_val, "start_time").as_deref())
            .or(ts_ms);
        let e = doc
            .record_timestamp(as_str(step_val, "end_time").as_deref())
            .or(ts_ms);
        first_ms = min_opt(first_ms, s);
        last_ms = max_opt(last_ms, e);
        step_accs.push(build_step_acc(step_val, None, s, e, &[]));
    }

    let traj = doc.ensure_traj(tid);
    if let Some(parent) = parent_tid {
        traj.parent_trajectory_id = Some(parent.to_string());
        traj.parent_reason = Some("subagent".to_string());
    }
    traj.title = first_str(v, &["title"]);
    traj.status = first_str(v, &["status"]);
    if let Some(agent) = v.get("agent") {
        traj.agent_name = as_str(agent, "name");
        traj.agent_version = as_str(agent, "version");
        traj.model = extract_model(agent);
        if let Some(commit) = agent.pointer("/extra/git/commit").and_then(non_empty_str) {
            traj.git_head = Some(commit);
        }
    }
    if let Some(fm) = v.get("final_metrics") {
        traj.final_metrics.merge_patch(&parse_final_metrics(fm));
    }
    if let Some(extra) = v.get("extra").and_then(Value::as_object) {
        traj.extra = Some(extra.clone());
    }
    if let Some(exts) = v.get("extensions").and_then(Value::as_object) {
        collect_extensions(exts, &mut traj.extensions);
    }
    traj.start_ms = min_opt(traj.start_ms, first_ms);
    traj.end_ms = max_opt(traj.end_ms, last_ms);
    traj.steps = step_accs;

    if let Some(subs) = v.get("subagent_trajectories").and_then(Value::as_array) {
        for (i, sub) in subs.iter().enumerate() {
            if let Some(sub_steps) = sub.get("steps").and_then(Value::as_array) {
                let sub_tid = sub
                    .get("trajectory_id")
                    .and_then(non_empty_str)
                    .unwrap_or_else(|| format!("{tid}#subagent-{}", i + 1));
                ingest_v1_trajectory(doc, &sub_tid, sub, sub_steps, Some(tid));
            }
        }
    }
}

fn patch_session(v: &Value, doc: &mut ParsedDoc) {
    let s = doc.record_timestamp(as_str(v, "start_time").as_deref());
    let e = doc.record_timestamp(as_str(v, "end_time").as_deref());
    doc.session.start_ms = min_opt(doc.session.start_ms, s);
    doc.session.end_ms = max_opt(doc.session.end_ms, e);
    if let Some(fm) = v.get("final_metrics") {
        doc.session
            .final_metrics
            .merge_patch(&parse_final_metrics(fm));
    }
    if let Some(exts) = v.get("extensions").and_then(Value::as_object) {
        collect_extensions(exts, &mut doc.session.extensions);
    }
}

fn patch_trajectory(traj: &mut TrajAcc, v: &Value, start_ms: Option<i64>, end_ms: Option<i64>) {
    traj.start_ms = min_opt(traj.start_ms, start_ms);
    traj.end_ms = max_opt(traj.end_ms, end_ms);
    if let Some(title) = v.get("title").and_then(non_empty_str) {
        traj.title = Some(title);
    }
    if let Some(status) = v.get("status").and_then(non_empty_str) {
        traj.status = Some(status);
    }
    if let Some(parent) = v.get("parent_trajectory_id").and_then(non_empty_str) {
        traj.parent_trajectory_id = Some(parent);
    }
    if let Some(reason) = v.get("parent_reason").and_then(non_empty_str) {
        traj.parent_reason = Some(reason);
    }
    if let Some(agent) = v.get("agent") {
        if let Some(name) = agent.get("name").and_then(non_empty_str) {
            traj.agent_name = Some(name);
        }
        if let Some(ver) = agent.get("version").and_then(non_empty_str) {
            traj.agent_version = Some(ver);
        }
        if let Some(model) = extract_model(agent) {
            traj.model = Some(model);
        }
    } else if let Some(model) = extract_model(v) {
        traj.model = Some(model);
    }
    if let Some(envs) = v.get("environments").and_then(Value::as_array) {
        for env in envs {
            if let Some(commit) = env.pointer("/vcs/commit").and_then(non_empty_str) {
                if traj.git_head.is_none() {
                    traj.git_head = Some(commit);
                }
            }
        }
    }
    if let Some(fm) = v.get("final_metrics") {
        traj.final_metrics.merge_patch(&parse_final_metrics(fm));
    }
    if let Some(exts) = v.get("extensions").and_then(Value::as_object) {
        collect_extensions(exts, &mut traj.extensions);
    }
}

fn apply_branch(doc: &mut ParsedDoc, tid: &str, after_event_id: &str, reason: &str) {
    let Some(traj) = doc.trajs.get_mut(tid) else {
        return;
    };
    let Some(anchor_idx) = traj.steps.iter().rposition(|step| {
        step.event_ids.iter().any(|e| e == after_event_id)
            || step
                .actions
                .iter()
                .any(|a| a.event_ids.iter().any(|e| e == after_event_id))
    }) else {
        return;
    };
    if anchor_idx + 1 >= traj.steps.len() {
        return;
    }

    let displaced = traj.steps.split_off(anchor_idx + 1);
    for step in &displaced {
        if let Some(rid) = &step.response_id {
            traj.response_to_step.remove(rid);
        }
    }
    traj.branch_seq += 1;
    let mut seq = traj.branch_seq;
    let agent_name = traj.agent_name.clone();
    let agent_version = traj.agent_version.clone();
    let model = traj.model.clone();
    let git_head = traj.git_head.clone();
    let child_tid = loop {
        let cand = format!("{tid}#{reason}-{seq}");
        if !doc.trajs.contains_key(&cand) {
            break cand;
        }
        seq += 1;
    };
    let child_status = displaced
        .last()
        .and_then(|s| s.stop_reason.as_deref())
        .map(|sr| match sr {
            "cancelled" => "cancelled".to_string(),
            "completed" => "completed".to_string(),
            other => other.to_string(),
        });
    let mut child_start = None;
    let mut child_end = None;
    for s in &displaced {
        child_start = min_opt(child_start, s.start_ms);
        child_end = max_opt(child_end, s.end_ms);
    }
    let child = TrajAcc {
        trajectory_id: child_tid.clone(),
        title: None,
        status: child_status,
        agent_name,
        agent_version,
        model,
        git_head,
        parent_trajectory_id: Some(tid.to_string()),
        parent_reason: Some(reason.to_string()),
        start_ms: child_start,
        end_ms: child_end,
        final_metrics: TokenMetrics::default(),
        steps: displaced,
        extensions: Vec::new(),
        extra: None,
        response_to_step: BTreeMap::new(),
        branch_seq: 0,
    };
    doc.traj_order.push(child_tid.clone());
    doc.trajs.insert(child_tid, child);
}

fn build_step_acc(
    v: &Value,
    ev_response_id: Option<&str>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    action_end_times: &[Option<i64>],
) -> StepAcc {
    let response_id = ev_response_id
        .map(str::to_string)
        .or_else(|| v.pointer("/metrics/response_id").and_then(non_empty_str));
    let mut event_ids = string_array(v.get("event_ids"));
    if let Some(eid) = v.get("event_id").and_then(non_empty_str) {
        if !event_ids.contains(&eid) {
            event_ids.push(eid);
        }
    }
    let mut actions = Vec::new();
    let mut max_end = end_ms;
    if let Some(arr) = v.get("actions").and_then(Value::as_array) {
        for (i, a) in arr.iter().enumerate() {
            let a_end = action_end_times.get(i).copied().unwrap_or(None);
            max_end = max_opt(max_end, a_end);
            let mut acc = ActionAcc {
                action_id: a
                    .get("action_id")
                    .and_then(non_empty_str)
                    .unwrap_or_default(),
                event_ids: string_array(a.get("event_ids")),
                metrics: a.get("metrics").map(parse_step_metrics).unwrap_or_default(),
                end_ms: a_end,
                extensions: Vec::new(),
            };
            if let Some(exts) = a.get("extensions").and_then(Value::as_object) {
                collect_extensions(exts, &mut acc.extensions);
            }
            actions.push(acc);
        }
    }
    let mut extensions = Vec::new();
    if let Some(exts) = v.get("extensions").and_then(Value::as_object) {
        collect_extensions(exts, &mut extensions);
    }
    StepAcc {
        step_id: as_u64(v, "step_id"),
        response_id,
        source: v.get("source").and_then(non_empty_str),
        model: extract_model(v),
        stop_reason: v.get("stop_reason").and_then(non_empty_str),
        start_ms,
        end_ms: max_end,
        metrics: v.get("metrics").map(parse_step_metrics).unwrap_or_default(),
        event_ids,
        actions,
        extensions,
    }
}

fn fold_step_event(
    traj: &mut TrajAcc,
    step_ev: &Value,
    ev_id: Option<&str>,
    ev_response_id: Option<&str>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    action_end_times: &[Option<i64>],
) {
    let incoming = build_step_acc(step_ev, ev_response_id, start_ms, end_ms, action_end_times);
    if let Some(rid) = incoming.response_id.as_deref() {
        if let Some(&idx) = traj.response_to_step.get(rid) {
            if let Some(existing) = traj.steps.get_mut(idx) {
                if let Some(id) = ev_id {
                    if !existing.event_ids.iter().any(|e| e == id) {
                        existing.event_ids.push(id.to_string());
                    }
                }
                existing.start_ms = min_opt(existing.start_ms, incoming.start_ms);
                existing.end_ms = max_opt(existing.end_ms, incoming.end_ms);
                if incoming.model.is_some() {
                    existing.model = incoming.model;
                }
                if incoming.stop_reason.is_some() {
                    existing.stop_reason = incoming.stop_reason;
                }
                existing.metrics.merge_patch(&incoming.metrics);
                for act in incoming.actions {
                    merge_action(&mut existing.actions, act);
                }
                existing.extensions.extend(incoming.extensions);
                return;
            }
        }
    }
    let mut step = incoming;
    if let Some(id) = ev_id {
        if !step.event_ids.iter().any(|e| e == id) {
            step.event_ids.push(id.to_string());
        }
    }
    let idx = traj.steps.len();
    if let Some(rid) = &step.response_id {
        traj.response_to_step.insert(rid.clone(), idx);
    }
    traj.steps.push(step);
}

fn fold_action_into_traj(
    traj: &mut TrajAcc,
    action_ev: &Value,
    step_id: Option<u64>,
    ev_id: Option<&str>,
    end_ms: Option<i64>,
) {
    let action_id = action_ev
        .get("action_id")
        .and_then(non_empty_str)
        .unwrap_or_default();
    let mut event_ids = string_array(action_ev.get("event_ids"));
    if let Some(id) = ev_id {
        if !event_ids.contains(&id.to_string()) {
            event_ids.push(id.to_string());
        }
    }
    let mut extensions = Vec::new();
    if let Some(exts) = action_ev.get("extensions").and_then(Value::as_object) {
        collect_extensions(exts, &mut extensions);
    }
    let acc = ActionAcc {
        action_id: action_id.clone(),
        event_ids,
        metrics: action_ev
            .get("metrics")
            .map(parse_step_metrics)
            .unwrap_or_default(),
        end_ms,
        extensions,
    };

    let target_idx = if let Some(sid) = step_id {
        traj.steps.iter().rposition(|s| s.step_id == Some(sid))
    } else if !action_id.is_empty() {
        traj.steps
            .iter()
            .rposition(|s| s.actions.iter().any(|a| a.action_id == action_id))
    } else {
        None
    }
    .or_else(|| traj.steps.len().checked_sub(1));

    if let Some(idx) = target_idx {
        let step = &mut traj.steps[idx];
        step.end_ms = max_opt(step.end_ms, end_ms);
        merge_action(&mut step.actions, acc);
    } else {
        traj.extensions.extend(acc.extensions);
    }
}

fn merge_action(list: &mut Vec<ActionAcc>, incoming: ActionAcc) {
    if !incoming.action_id.is_empty() {
        if let Some(existing) = list.iter_mut().find(|a| a.action_id == incoming.action_id) {
            for eid in incoming.event_ids {
                if !existing.event_ids.contains(&eid) {
                    existing.event_ids.push(eid);
                }
            }
            existing.metrics.merge_patch(&incoming.metrics);
            existing.end_ms = max_opt(existing.end_ms, incoming.end_ms);
            existing.extensions.extend(incoming.extensions);
            return;
        }
    }
    list.push(incoming);
}

fn collect_extensions(exts: &Map<String, Value>, out: &mut Vec<(String, Value)>) {
    for (ns, data) in exts {
        if !ns.trim().is_empty() {
            out.push((ns.clone(), data.clone()));
        }
    }
}

fn extract_model(v: &Value) -> Option<String> {
    v.pointer("/model/name")
        .and_then(non_empty_str)
        .or_else(|| v.get("model_name").and_then(non_empty_str))
        .or_else(|| v.get("model").and_then(non_empty_str))
}

fn parse_step_metrics(v: &Value) -> TokenMetrics {
    TokenMetrics {
        input_tokens: as_u64(v, "input_tokens").or_else(|| as_u64(v, "prompt_tokens")),
        output_tokens: as_u64(v, "output_tokens").or_else(|| as_u64(v, "completion_tokens")),
        cache_read_tokens: as_u64(v, "cache_read_tokens").or_else(|| as_u64(v, "cached_tokens")),
        cache_write_tokens: as_u64(v, "cache_write_tokens"),
        reasoning_tokens: as_u64(v, "reasoning_tokens"),
        cost_usd: as_f64(v, "cost_usd"),
        duration_ms: as_f64(v, "duration_ms"),
        total_steps: None,
        total_llm_calls: None,
    }
}

fn parse_final_metrics(v: &Value) -> TokenMetrics {
    TokenMetrics {
        input_tokens: as_u64(v, "total_input_tokens").or_else(|| as_u64(v, "total_prompt_tokens")),
        output_tokens: as_u64(v, "total_output_tokens")
            .or_else(|| as_u64(v, "total_completion_tokens")),
        cache_read_tokens: as_u64(v, "total_cache_read_tokens")
            .or_else(|| as_u64(v, "total_cached_tokens")),
        cache_write_tokens: as_u64(v, "total_cache_write_tokens"),
        reasoning_tokens: as_u64(v, "total_reasoning_tokens"),
        cost_usd: as_f64(v, "total_cost_usd"),
        duration_ms: as_f64(v, "total_duration_ms"),
        total_steps: as_u64(v, "total_steps"),
        total_llm_calls: as_u64(v, "total_llm_calls"),
    }
}

fn string_array(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(non_empty_str).collect())
        .unwrap_or_default()
}

fn min_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn max_opt(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn rfc3339_to_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn sanitize_run_id_part(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        // `writer.rs::suite_of` splits owner ids on '#' and '@'.
        if ch == '#' || ch == '@' || ch.is_whitespace() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    out
}

fn canonical_json_value(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, val)| (k.clone(), canonical_json_value(val)))
                .collect();
            let mut out = Map::new();
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json_value).collect()),
        other => other.clone(),
    }
}

fn canonical_json(v: &Value) -> String {
    serde_json::to_string(&canonical_json_value(v)).unwrap_or_else(|_| "null".to_string())
}

fn compute_traj_metrics(traj: &TrajAcc) -> (TokenMetrics, Option<i64>, Option<i64>) {
    let mut step_sum = TokenMetrics::default();
    let mut step_start = None;
    let mut step_end = None;
    let mut step_dur_sum = 0.0f64;
    let mut saw_step_dur = false;
    let mut llm_calls = 0u64;

    for step in &traj.steps {
        step_start = min_opt(step_start, step.start_ms);
        step_end = max_opt(step_end, step.end_ms);
        if !step.metrics.is_empty() {
            step_sum.add_from(&step.metrics);
            llm_calls += 1;
            if let Some(d) = step.metrics.duration_ms {
                step_dur_sum += d;
                saw_step_dur = true;
            }
        }
        for act in &step.actions {
            step_end = max_opt(step_end, act.end_ms);
            if !act.metrics.is_empty() {
                step_sum.add_from(&act.metrics);
                llm_calls += 1;
                if let Some(d) = act.metrics.duration_ms {
                    step_dur_sum += d;
                    saw_step_dur = true;
                }
            }
        }
    }
    step_sum.total_steps = Some(traj.steps.len() as u64);
    if llm_calls > 0 {
        step_sum.total_llm_calls = Some(llm_calls);
    }
    let start_ms = min_opt(traj.start_ms, step_start);
    let end_ms = max_opt(traj.end_ms, step_end);
    if let (Some(s), Some(e)) = (start_ms, end_ms) {
        if e >= s {
            step_sum.duration_ms = Some((e - s) as f64);
        }
    } else if saw_step_dur {
        step_sum.duration_ms = Some(step_dur_sum);
    }

    let mut effective = traj.final_metrics.clone();
    effective.fill_missing_from(&step_sum);
    (effective, start_ms, end_ms)
}

fn build_fingerprint(
    doc: Option<&ParsedDoc>,
    meta: Option<&Value>,
    harbor_result: Option<&Value>,
    job_result: Option<&Value>,
) -> Fingerprint {
    let suite = meta
        .and_then(|m| first_str(m, &["suite", "family"]))
        .or_else(|| job_result.and_then(|r| first_str(r, &["suite", "source", "job_name"])))
        .or_else(|| harbor_result.and_then(|r| first_str(r, &["source"])))
        .or_else(|| doc.and_then(|d| d.first_ext_str(&[HARBOR_EVAL_NS], &["suite", "benchmark"])))
        .or_else(|| doc.and_then(|d| d.first_ext_str(&[WEBFOLD_SAFETY_NS], &["family"])))
        .or_else(|| {
            doc.and_then(|d| {
                d.first_ext_str(
                    &[
                        WEBFOLD_TELOS_NS,
                        WEBFOLD_TRACE_LEDGER_NS,
                        WEBFOLD_TRACE_LEDGER_ALT_NS,
                    ],
                    &["suite", "family"],
                )
            })
        })
        .or_else(|| doc.and_then(|d| d.first_extra_str(&["suite", "family", "benchmark"])))
        .unwrap_or_else(|| UNKNOWN.to_string());

    let target = meta
        .and_then(|m| first_str(m, &["target", "benchmark", "benchmark_id"]))
        .or_else(|| harbor_result.and_then(|r| first_str(r, &["task_name"])))
        .or_else(|| {
            harbor_result
                .and_then(|r| r.pointer("/task_id/path"))
                .and_then(non_empty_str)
        })
        .or_else(|| doc.and_then(|d| d.first_ext_str(&[HARBOR_EVAL_NS], &["target", "task_id"])))
        .or_else(|| {
            doc.and_then(|d| {
                d.first_ext_str(
                    &[
                        WEBFOLD_TELOS_NS,
                        WEBFOLD_TRACE_LEDGER_NS,
                        WEBFOLD_TRACE_LEDGER_ALT_NS,
                    ],
                    &["target", "task_id", "benchmark_id"],
                )
            })
        })
        .or_else(|| doc.and_then(|d| d.first_extra_str(&["target", "task_id", "benchmark_id"])))
        .unwrap_or_else(|| UNKNOWN.to_string());

    let model = meta
        .and_then(|m| first_str(m, &["model"]))
        .or_else(|| doc.and_then(ParsedDoc::first_model))
        .or_else(|| {
            harbor_result
                .and_then(|r| r.pointer("/config/agent/model_name"))
                .and_then(non_empty_str)
        })
        .or_else(|| {
            harbor_result
                .and_then(|r| r.pointer("/agent_info/model_info/name"))
                .and_then(non_empty_str)
        })
        .unwrap_or_else(|| UNKNOWN.to_string());

    let meta_cfg = config_digest(meta);
    let config_digest_val = meta
        .and_then(|m| m.get("config_digest"))
        .and_then(non_empty_str)
        .or_else(|| {
            if meta_cfg != UNKNOWN {
                Some(meta_cfg)
            } else {
                None
            }
        })
        .or_else(|| {
            doc.and_then(|d| {
                d.first_ext_str(
                    &[
                        HARBOR_EVAL_NS,
                        WEBFOLD_TELOS_NS,
                        WEBFOLD_TRACE_LEDGER_NS,
                        WEBFOLD_TRACE_LEDGER_ALT_NS,
                    ],
                    &["config_digest"],
                )
            })
        })
        .or_else(|| doc.and_then(|d| d.first_extra_str(&["config_digest"])))
        .or_else(|| {
            harbor_result
                .and_then(|r| r.get("config"))
                .filter(|c| c.as_object().is_some_and(|o| !o.is_empty()))
                .map(|c| sha256_hex(canonical_json(c).as_bytes()))
        })
        .or_else(|| {
            job_result
                .and_then(|r| r.get("config"))
                .filter(|c| c.as_object().is_some_and(|o| !o.is_empty()))
                .map(|c| sha256_hex(canonical_json(c).as_bytes()))
        })
        .unwrap_or_else(|| UNKNOWN.to_string());

    let dataset_digest_val = meta
        .and_then(|m| m.get("dataset_digest"))
        .and_then(non_empty_str)
        .or_else(|| {
            meta.and_then(|m| m.get("dataset"))
                .and_then(Value::as_str)
                .and_then(|p| file_digest(Path::new(p)))
        })
        .or_else(|| {
            doc.and_then(|d| {
                d.first_ext_str(
                    &[
                        HARBOR_EVAL_NS,
                        WEBFOLD_TELOS_NS,
                        WEBFOLD_TRACE_LEDGER_NS,
                        WEBFOLD_TRACE_LEDGER_ALT_NS,
                    ],
                    &["dataset_digest"],
                )
            })
        })
        .or_else(|| doc.and_then(|d| d.first_extra_str(&["dataset_digest"])))
        .or_else(|| harbor_result.and_then(|r| first_str(r, &["task_checksum"])))
        .unwrap_or_else(|| UNKNOWN.to_string());

    let mut fp = Fingerprint::new(suite, target, model, config_digest_val, dataset_digest_val);
    let source_digest_val = meta
        .and_then(|m| m.get("source_digest"))
        .and_then(non_empty_str)
        .or_else(|| {
            doc.and_then(|d| {
                d.first_ext_str(
                    &[
                        HARBOR_EVAL_NS,
                        WEBFOLD_TELOS_NS,
                        WEBFOLD_TRACE_LEDGER_NS,
                        WEBFOLD_TRACE_LEDGER_ALT_NS,
                    ],
                    &["source_digest"],
                )
            })
        })
        .or_else(|| doc.and_then(|d| d.first_extra_str(&["source_digest"])));
    if let Some(sd) = source_digest_val {
        fp = fp.with_source_digest(sd);
    }
    fp
}

fn push_metric(
    metrics: &mut Vec<MetricRecord>,
    owner_id: &str,
    owner_kind: RecordKind,
    name: &str,
    value: f64,
    unit: Option<&str>,
    higher_is_better: Option<bool>,
) {
    let mut m = MetricRecord::new(owner_id, owner_kind, name, value);
    m.unit = unit.map(str::to_string);
    m.higher_is_better = higher_is_better;
    metrics.push(m);
}

fn emit_token_metrics(
    metrics: &mut Vec<MetricRecord>,
    owner_id: &str,
    owner_kind: RecordKind,
    tm: &TokenMetrics,
) {
    if let Some(v) = tm.input_tokens {
        push_metric(
            metrics,
            owner_id,
            owner_kind,
            "tokens_prompt",
            v as f64,
            Some("count"),
            None,
        );
    }
    if let Some(v) = tm.output_tokens {
        push_metric(
            metrics,
            owner_id,
            owner_kind,
            "tokens_completion",
            v as f64,
            Some("count"),
            None,
        );
    }
    if let Some(v) = tm.cache_read_tokens {
        push_metric(
            metrics,
            owner_id,
            owner_kind,
            "tokens_cached",
            v as f64,
            Some("count"),
            None,
        );
    }
    if let Some(v) = tm.total_tokens() {
        push_metric(
            metrics,
            owner_id,
            owner_kind,
            "tokens_total",
            v as f64,
            Some("count"),
            None,
        );
    }
    if let Some(v) = tm.cache_write_tokens {
        push_metric(
            metrics,
            owner_id,
            owner_kind,
            "tokens_cache_write",
            v as f64,
            Some("count"),
            None,
        );
    }
    if let Some(v) = tm.reasoning_tokens {
        push_metric(
            metrics,
            owner_id,
            owner_kind,
            "tokens_reasoning",
            v as f64,
            Some("count"),
            None,
        );
    }
    if let Some(v) = tm.cost_usd {
        push_metric(
            metrics,
            owner_id,
            owner_kind,
            "cost_usd",
            v,
            Some("usd"),
            Some(false),
        );
    }
    if let Some(v) = tm.total_steps {
        push_metric(
            metrics,
            owner_id,
            owner_kind,
            "total_steps",
            v as f64,
            Some("count"),
            None,
        );
    }
    if let Some(v) = tm.total_llm_calls {
        push_metric(
            metrics,
            owner_id,
            owner_kind,
            "total_llm_calls",
            v as f64,
            Some("count"),
            None,
        );
    }
    if let Some(v) = tm.duration_ms {
        push_metric(
            metrics,
            owner_id,
            owner_kind,
            "total_duration_ms",
            v,
            Some("ms"),
            Some(false),
        );
    }
}

fn emit_extension_annotations(
    out: &mut Vec<AnnotationRecord>,
    owner_id: &str,
    exts: &[(String, Value)],
) {
    for (ns, data) in exts {
        if ns == OTEL_TRACE_NS {
            for (field, aliases) in [
                ("trace_id", ["trace_id", "otel_trace_id", "traceId"]),
                ("span_id", ["span_id", "otel_span_id", "spanId"]),
                (
                    "parent_span_id",
                    ["parent_span_id", "otel_parent_span_id", "parentSpanId"],
                ),
            ] {
                if let Some(val) = aliases
                    .iter()
                    .find_map(|k| data.get(*k).and_then(non_empty_str))
                {
                    out.push(AnnotationRecord::new(
                        owner_id,
                        "tag",
                        &format!("{OTEL_TRACE_NS}.{field}"),
                        &val,
                    ));
                }
            }
        } else if PRESERVED_EXT_NAMESPACES.contains(&ns.as_str()) {
            out.push(AnnotationRecord::new(
                owner_id,
                "tag",
                ns,
                &canonical_json(data),
            ));
        }
    }
}

fn dedup_annotations(annotations: &mut Vec<AnnotationRecord>) {
    let mut seen = BTreeSet::new();
    annotations.retain(|a| seen.insert(a.annotation_id.clone()));
}

fn extract_harbor_rewards(harbor_result: &Value) -> (Option<f64>, Vec<(String, f64)>) {
    let Some(rewards) = harbor_result
        .pointer("/verifier_result/rewards")
        .and_then(Value::as_object)
    else {
        return (None, Vec::new());
    };
    let mut primary = None;
    let mut named = Vec::new();
    let mut all_vals = Vec::new();
    for (k, v) in rewards {
        let Some(num) = v.as_f64() else {
            continue;
        };
        all_vals.push(num);
        if k == "reward" {
            primary = Some(num);
        } else {
            named.push((k.clone(), num));
        }
    }
    if primary.is_none() && !all_vals.is_empty() {
        primary = Some(all_vals.iter().sum::<f64>() / all_vals.len() as f64);
    }
    (primary, named)
}

fn extract_eval_ext_reward(traj: &TrajAcc) -> (Option<f64>, Option<f64>, Vec<(String, f64)>) {
    let mut reward = None;
    let mut score = None;
    let mut breakdown = Vec::new();
    for (ns, data) in &traj.extensions {
        if ns == HARBOR_EVAL_NS {
            if reward.is_none() {
                reward = as_f64(data, "reward").or_else(|| {
                    data.get("correct")
                        .and_then(Value::as_bool)
                        .map(|b| if b { 1.0 } else { 0.0 })
                });
            }
            if score.is_none() {
                score = as_f64(data, "score");
            }
            if let Some(bd) = data.get("breakdown").and_then(Value::as_object) {
                for (k, v) in bd {
                    if let Some(num) = v.as_f64() {
                        breakdown.push((k.clone(), num));
                    }
                }
            }
        } else if ns == WEBFOLD_SAFETY_NS && reward.is_none() {
            reward = data
                .get("pass")
                .and_then(Value::as_bool)
                .map(|b| if b { 1.0 } else { 0.0 });
        }
    }
    (reward, score, breakdown)
}

fn materialize_attempts(
    run_id: &str,
    shard_id: Option<&str>,
    start_index: u32,
    doc: &ParsedDoc,
    harbor_result: Option<&Value>,
    normalized: &mut NormalizedRun,
) -> (Vec<String>, TokenMetrics, Option<i64>, Option<i64>) {
    let harbor_task = harbor_result.and_then(|r| first_str(r, &["task_name"]));
    let harbor_model = harbor_result
        .and_then(|r| r.pointer("/config/agent/model_name"))
        .and_then(non_empty_str)
        .or_else(|| {
            harbor_result
                .and_then(|r| r.pointer("/agent_info/model_info/name"))
                .and_then(non_empty_str)
        });
    let harbor_exception = harbor_result
        .and_then(|r| r.pointer("/exception_info/exception_type"))
        .and_then(non_empty_str);
    let harbor_start_ms = harbor_result
        .and_then(|r| as_str(r, "started_at"))
        .and_then(|s| rfc3339_to_ms(&s));
    let harbor_end_ms = harbor_result
        .and_then(|r| as_str(r, "finished_at"))
        .and_then(|s| rfc3339_to_ms(&s));
    let (harbor_reward, harbor_named_rewards) = harbor_result
        .map(extract_harbor_rewards)
        .unwrap_or((None, Vec::new()));

    let mut attempt_ids = Vec::new();
    let mut rolled = TokenMetrics::default();
    let mut min_start = harbor_start_ms;
    let mut max_end = harbor_end_ms;
    let mut total_steps = 0u64;
    let mut total_llm_calls = 0u64;

    for (offset, tid) in doc.traj_order.iter().enumerate() {
        let traj = &doc.trajs[tid];
        let (tm, t_start_ms, t_end_ms) = compute_traj_metrics(traj);
        let eff_start_ms = min_opt(t_start_ms, harbor_start_ms);
        let eff_end_ms = max_opt(t_end_ms, harbor_end_ms);
        min_start = min_opt(min_start, eff_start_ms);
        max_end = max_opt(max_end, eff_end_ms);

        let task = harbor_task
            .clone()
            .or_else(|| {
                traj.extensions
                    .iter()
                    .find(|(ns, _)| ns == HARBOR_EVAL_NS)
                    .and_then(|(_, d)| as_str(d, "task_id"))
            })
            .or_else(|| traj.title.clone())
            .unwrap_or_else(|| tid.clone());

        let last_stop = traj
            .steps
            .iter()
            .rev()
            .find(|s| s.source.as_deref() == Some("agent"))
            .and_then(|s| s.stop_reason.clone())
            .or_else(|| traj.steps.iter().rev().find_map(|s| s.stop_reason.clone()));

        let terminal = traj
            .status
            .as_deref()
            .map(str::to_lowercase)
            .or_else(|| harbor_exception.clone())
            .or_else(|| last_stop.as_deref().map(str::to_lowercase))
            .unwrap_or_else(|| {
                if !traj.steps.is_empty() {
                    "completed".to_string()
                } else {
                    UNKNOWN.to_string()
                }
            });

        let (ext_reward, ext_score, ext_breakdown) = extract_eval_ext_reward(traj);
        let reward = harbor_reward.or(ext_reward).or(ext_score);

        let mut attempt = AttemptRecord::new(run_id, start_index + offset as u32, &task);
        attempt.shard_id = shard_id.map(str::to_string);
        attempt.terminal = terminal;
        attempt.reward = reward;
        attempt.graded = reward.is_some();
        attempt.grading_status = Some(
            if attempt.graded {
                "observed"
            } else {
                "ungraded"
            }
            .to_string(),
        );
        attempt.model = traj
            .model
            .clone()
            .or_else(|| traj.steps.iter().find_map(|s| s.model.clone()))
            .or_else(|| harbor_model.clone());
        attempt.wall_ms = tm
            .duration_ms
            .filter(|d| *d >= 0.0 && d.is_finite())
            .map(|d| d.round() as u64)
            .or_else(|| {
                eff_start_ms
                    .zip(eff_end_ms)
                    .filter(|(s, e)| e >= s)
                    .map(|(s, e)| (e - s) as u64)
            });
        attempt.events = Some(traj.steps.len() as u64);
        attempt.started_at = eff_start_ms.filter(|m| *m >= 0).map(|m| (m / 1000) as u64);
        attempt.finished_at = eff_end_ms.filter(|m| *m >= 0).map(|m| (m / 1000) as u64);

        let aid = attempt.attempt_id.clone();
        emit_token_metrics(&mut normalized.metrics, &aid, RecordKind::Attempt, &tm);
        if let Some(r) = reward {
            push_metric(
                &mut normalized.metrics,
                &aid,
                RecordKind::Attempt,
                "reward",
                r,
                Some("ratio"),
                Some(true),
            );
        }
        if let Some(sc) = ext_score {
            push_metric(
                &mut normalized.metrics,
                &aid,
                RecordKind::Attempt,
                "score",
                sc,
                Some("ratio"),
                Some(true),
            );
        }
        let mut seen_named = BTreeSet::new();
        for (name, val) in &harbor_named_rewards {
            if seen_named.insert(name.clone()) {
                push_metric(
                    &mut normalized.metrics,
                    &aid,
                    RecordKind::Attempt,
                    &format!("verifier_{name}"),
                    *val,
                    Some("ratio"),
                    Some(true),
                );
            }
        }
        for (name, val) in &ext_breakdown {
            if seen_named.insert(name.clone()) {
                push_metric(
                    &mut normalized.metrics,
                    &aid,
                    RecordKind::Attempt,
                    &format!("verifier_{name}"),
                    *val,
                    Some("ratio"),
                    Some(true),
                );
            }
        }

        // Info annotations for lineage, agent identity, and stop reason.
        normalized.annotations.push(AnnotationRecord::new(
            &aid,
            "info",
            "trajectory_id",
            &traj.trajectory_id,
        ));
        if let Some(name) = &traj.agent_name {
            normalized
                .annotations
                .push(AnnotationRecord::new(&aid, "info", "agent_name", name));
        }
        if let Some(ver) = &traj.agent_version {
            normalized
                .annotations
                .push(AnnotationRecord::new(&aid, "info", "agent_version", ver));
        }
        if let Some(sr) = &last_stop {
            normalized
                .annotations
                .push(AnnotationRecord::new(&aid, "info", "stop_reason", sr));
        }
        if let Some(parent) = &traj.parent_trajectory_id {
            normalized.annotations.push(AnnotationRecord::new(
                &aid,
                "info",
                "parent_trajectory_id",
                parent,
            ));
        }
        if let Some(reason) = &traj.parent_reason {
            normalized.annotations.push(AnnotationRecord::new(
                &aid,
                "info",
                "parent_reason",
                reason,
            ));
        }

        // Inner extensions only (trajectory, step, action, top-level extension records).
        emit_extension_annotations(&mut normalized.annotations, &aid, &traj.extensions);
        for step in &traj.steps {
            emit_extension_annotations(&mut normalized.annotations, &aid, &step.extensions);
            for act in &step.actions {
                emit_extension_annotations(&mut normalized.annotations, &aid, &act.extensions);
            }
        }

        add_opt_u64(&mut rolled.input_tokens, tm.input_tokens);
        add_opt_u64(&mut rolled.output_tokens, tm.output_tokens);
        add_opt_u64(&mut rolled.cache_read_tokens, tm.cache_read_tokens);
        add_opt_u64(&mut rolled.cache_write_tokens, tm.cache_write_tokens);
        add_opt_u64(&mut rolled.reasoning_tokens, tm.reasoning_tokens);
        add_opt_f64(&mut rolled.cost_usd, tm.cost_usd);
        if let Some(s) = tm.total_steps {
            total_steps = total_steps.saturating_add(s);
        }
        if let Some(c) = tm.total_llm_calls {
            total_llm_calls = total_llm_calls.saturating_add(c);
        }

        attempt_ids.push(aid);
        normalized.attempts.push(attempt);
    }

    if total_steps > 0 || !doc.traj_order.is_empty() {
        rolled.total_steps = Some(total_steps);
    }
    if total_llm_calls > 0 {
        rolled.total_llm_calls = Some(total_llm_calls);
    }
    if let (Some(s), Some(e)) = (min_start, max_end) {
        if e >= s {
            rolled.duration_ms = Some((e - s) as f64);
        }
    }
    (attempt_ids, rolled, min_start, max_end)
}

fn derive_run_status(attempts: &[AttemptRecord]) -> String {
    if attempts.is_empty() {
        return UNKNOWN.to_string();
    }
    let completed = attempts
        .iter()
        .filter(|a| a.terminal == "completed" || a.terminal == "ok" || a.terminal == "pass")
        .count();
    if completed == attempts.len() {
        "completed".to_string()
    } else if completed > 0 {
        "partial".to_string()
    } else {
        attempts[0].terminal.clone()
    }
}

fn absorb_standalone_file(path: &Path, root: &Path) -> Result<NormalizedRun, AdapterError> {
    let doc = read_atif_file(path)?;
    let meta = meta_for(path, root);
    let fp = build_fingerprint(Some(&doc), meta.as_ref(), None, None);

    let suffix = doc
        .session
        .session_id
        .as_deref()
        .or_else(|| doc.traj_order.first().map(String::as_str))
        .map(sanitize_run_id_part)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("file:{}", &sha256_hex(&doc.raw_bytes)[..12]));
    let run_id = format!("atif-v2:{suffix}");

    let mut run = RunRecord::new(
        run_id.clone(),
        &fp,
        SourceFormat::AtifV2.as_str(),
        &path.display().to_string(),
    );
    let first_traj = doc.traj_order.first().and_then(|id| doc.trajs.get(id));
    run.identity = Identity {
        binary_sha256: meta.as_ref().and_then(|m| as_str(m, "binary_sha256")),
        source_sha256: meta.as_ref().and_then(|m| as_str(m, "source_sha256")),
        git_head: first_traj.and_then(|t| t.git_head.clone()),
        mode: Some(
            match doc.kind {
                FileKind::AtifV2Ndjson => "atif-v2",
                FileKind::AtifV1Json => "atif-v1",
            }
            .to_string(),
        ),
        ..Identity::default()
    };

    let mut normalized = NormalizedRun {
        run,
        attempts: Vec::new(),
        shards: Vec::new(),
        artifacts: Vec::new(),
        metrics: Vec::new(),
        annotations: Vec::new(),
        timeline: doc.timeline_secs.clone(),
    };

    let (_, rolled, min_start, max_end) =
        materialize_attempts(&run_id, None, 0, &doc, None, &mut normalized);

    let mut run_metrics = doc.session.final_metrics.clone();
    run_metrics.fill_missing_from(&rolled);
    let run_start_ms = min_opt(doc.session.start_ms, min_start);
    let run_end_ms = max_opt(doc.session.end_ms, max_end);
    if run_metrics.duration_ms.is_none() {
        if let (Some(s), Some(e)) = (run_start_ms, run_end_ms) {
            if e >= s {
                run_metrics.duration_ms = Some((e - s) as f64);
            }
        }
    }
    emit_token_metrics(
        &mut normalized.metrics,
        &run_id,
        RecordKind::Run,
        &run_metrics,
    );

    normalized.run.started_at = run_start_ms.filter(|m| *m >= 0).map(|m| (m / 1000) as u64);
    normalized.run.finished_at = run_end_ms.filter(|m| *m >= 0).map(|m| (m / 1000) as u64);
    normalized.run.n_attempts = normalized.attempts.len() as u32;
    normalized.run.status = derive_run_status(&normalized.attempts);
    let rewards: Vec<f64> = normalized
        .attempts
        .iter()
        .filter_map(|a| a.reward)
        .collect();
    if !rewards.is_empty() {
        let mean = rewards.iter().sum::<f64>() / rewards.len() as f64;
        normalized.run.score = Some(mean);
        normalized.run.score_units = Some("ratio".to_string());
        push_metric(
            &mut normalized.metrics,
            &run_id,
            RecordKind::Run,
            "score",
            mean,
            Some("ratio"),
            Some(true),
        );
    }

    emit_extension_annotations(
        &mut normalized.annotations,
        &run_id,
        &doc.session.extensions,
    );
    dedup_annotations(&mut normalized.annotations);

    let role = if doc.kind == FileKind::AtifV1Json {
        "trajectory.json"
    } else {
        "trajectory"
    };
    normalized.artifacts.push(
        SourceArtifact::new(role, doc.media_type, doc.raw_bytes)
            .with_source_path(path.display().to_string()),
    );

    Ok(normalized)
}

fn absorb_harbor_trial(trial_dir: &Path, traj_path: &Path) -> Result<NormalizedRun, AdapterError> {
    let result_path = trial_dir.join("result.json");
    let (harbor_result, result_bytes) = if result_path.is_file() {
        let val = read_json(&result_path)?;
        let bytes = std::fs::read(&result_path)?;
        (Some(val), Some(bytes))
    } else {
        (None, None)
    };
    let mut doc = read_atif_file(traj_path)?;
    if let Some(r) = &harbor_result {
        doc.record_timestamp(as_str(r, "started_at").as_deref());
        doc.record_timestamp(as_str(r, "finished_at").as_deref());
        doc.timeline_secs.sort_unstable();
        doc.timeline_secs.dedup();
    }

    let meta = meta_for(traj_path, trial_dir);
    let fp = build_fingerprint(Some(&doc), meta.as_ref(), harbor_result.as_ref(), None);

    let dir_name = trial_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "trial".to_string());
    let suffix = harbor_result
        .as_ref()
        .and_then(|r| first_str(r, &["id", "trial_name"]))
        .or_else(|| doc.session.session_id.clone())
        .or_else(|| doc.traj_order.first().cloned())
        .map(|s| sanitize_run_id_part(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            format!(
                "{}:{}",
                sanitize_run_id_part(&dir_name),
                &sha256_hex(&doc.raw_bytes)[..12]
            )
        });
    let run_id = format!("atif-v2:{suffix}");

    let mut run = RunRecord::new(
        run_id.clone(),
        &fp,
        SourceFormat::AtifV2.as_str(),
        &trial_dir.display().to_string(),
    );
    let first_traj = doc.traj_order.first().and_then(|id| doc.trajs.get(id));
    run.identity = Identity {
        binary_sha256: meta.as_ref().and_then(|m| as_str(m, "binary_sha256")),
        source_sha256: meta.as_ref().and_then(|m| as_str(m, "source_sha256")),
        git_head: first_traj.and_then(|t| t.git_head.clone()),
        mode: Some("harbor".to_string()),
        ..Identity::default()
    };

    let mut normalized = NormalizedRun {
        run,
        attempts: Vec::new(),
        shards: Vec::new(),
        artifacts: Vec::new(),
        metrics: Vec::new(),
        annotations: Vec::new(),
        timeline: doc.timeline_secs.clone(),
    };

    let (attempt_ids, rolled, min_start, max_end) = materialize_attempts(
        &run_id,
        None,
        0,
        &doc,
        harbor_result.as_ref(),
        &mut normalized,
    );

    let mut run_metrics = doc.session.final_metrics.clone();
    run_metrics.fill_missing_from(&rolled);
    let run_start_ms = min_opt(doc.session.start_ms, min_start);
    let run_end_ms = max_opt(doc.session.end_ms, max_end);
    if run_metrics.duration_ms.is_none() {
        if let (Some(s), Some(e)) = (run_start_ms, run_end_ms) {
            if e >= s {
                run_metrics.duration_ms = Some((e - s) as f64);
            }
        }
    }
    emit_token_metrics(
        &mut normalized.metrics,
        &run_id,
        RecordKind::Run,
        &run_metrics,
    );

    normalized.run.started_at = run_start_ms.filter(|m| *m >= 0).map(|m| (m / 1000) as u64);
    normalized.run.finished_at = run_end_ms.filter(|m| *m >= 0).map(|m| (m / 1000) as u64);
    normalized.run.n_attempts = normalized.attempts.len() as u32;
    normalized.run.status = derive_run_status(&normalized.attempts);
    let rewards: Vec<f64> = normalized
        .attempts
        .iter()
        .filter_map(|a| a.reward)
        .collect();
    if !rewards.is_empty() {
        let mean = rewards.iter().sum::<f64>() / rewards.len() as f64;
        normalized.run.score = Some(mean);
        normalized.run.score_units = Some("ratio".to_string());
        push_metric(
            &mut normalized.metrics,
            &run_id,
            RecordKind::Run,
            "score",
            mean,
            Some("ratio"),
            Some(true),
        );
    }

    emit_extension_annotations(
        &mut normalized.annotations,
        &run_id,
        &doc.session.extensions,
    );
    dedup_annotations(&mut normalized.annotations);

    let owner = attempt_ids
        .first()
        .cloned()
        .unwrap_or_else(|| run_id.clone());
    let traj_role = if doc.kind == FileKind::AtifV1Json {
        "trajectory.json"
    } else {
        "trajectory"
    };
    normalized.artifacts.push(
        SourceArtifact::new(traj_role, doc.media_type, doc.raw_bytes)
            .with_owner(owner.clone())
            .with_source_path(traj_path.display().to_string()),
    );
    if let Some(bytes) = result_bytes {
        normalized.artifacts.push(
            SourceArtifact::new("result.json", "application/json", bytes)
                .with_owner(owner)
                .with_source_path(result_path.display().to_string()),
        );
    }

    Ok(normalized)
}

fn absorb_harbor_job(
    job_dir: &Path,
    trial_dirs: &[PathBuf],
) -> Result<NormalizedRun, AdapterError> {
    let job_result_path = job_dir.join("result.json");
    let (job_result, job_result_bytes) = if job_result_path.is_file() {
        let val = read_json(&job_result_path)?;
        let bytes = std::fs::read(&job_result_path)?;
        (Some(val), Some(bytes))
    } else {
        (None, None)
    };

    struct LoadedTrial {
        dir: PathBuf,
        traj_path: PathBuf,
        doc: ParsedDoc,
        result: Option<Value>,
        result_bytes: Option<Vec<u8>>,
    }

    let mut trials = Vec::with_capacity(trial_dirs.len());
    let mut trial_hash_input = String::new();
    for dir in trial_dirs {
        let traj_path = find_trial_trajectory(dir).ok_or_else(|| {
            AdapterError::Shape(format!("{}: missing trajectory file", dir.display()))
        })?;
        let res_path = dir.join("result.json");
        let (result, result_bytes) = if res_path.is_file() {
            let val = read_json(&res_path)?;
            let bytes = std::fs::read(&res_path)?;
            (Some(val), Some(bytes))
        } else {
            (None, None)
        };
        let mut doc = read_atif_file(&traj_path)?;
        if let Some(r) = &result {
            doc.record_timestamp(as_str(r, "started_at").as_deref());
            doc.record_timestamp(as_str(r, "finished_at").as_deref());
            doc.timeline_secs.sort_unstable();
            doc.timeline_secs.dedup();
        }
        trial_hash_input.push_str(&sha256_hex(&doc.raw_bytes));
        trial_hash_input.push('\n');
        trials.push(LoadedTrial {
            dir: dir.clone(),
            traj_path,
            doc,
            result,
            result_bytes,
        });
    }

    let first = &trials[0];
    let meta = meta_for(job_dir, job_dir);
    let fp = build_fingerprint(
        Some(&first.doc),
        meta.as_ref(),
        first.result.as_ref(),
        job_result.as_ref(),
    );

    let dir_name = job_dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "job".to_string());
    let suffix = job_result
        .as_ref()
        .and_then(|r| first_str(r, &["id", "job_name"]))
        .map(|s| sanitize_run_id_part(&s))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            format!(
                "{}:{}",
                sanitize_run_id_part(&dir_name),
                &sha256_hex(trial_hash_input.as_bytes())[..12]
            )
        });
    let run_id = format!("atif-v2:job:{suffix}");

    let mut run = RunRecord::new(
        run_id.clone(),
        &fp,
        SourceFormat::AtifV2.as_str(),
        &job_dir.display().to_string(),
    );
    let first_traj = first
        .doc
        .traj_order
        .first()
        .and_then(|id| first.doc.trajs.get(id));
    run.identity = Identity {
        binary_sha256: meta.as_ref().and_then(|m| as_str(m, "binary_sha256")),
        source_sha256: meta.as_ref().and_then(|m| as_str(m, "source_sha256")),
        git_head: first_traj.and_then(|t| t.git_head.clone()),
        mode: Some("harbor-job".to_string()),
        ..Identity::default()
    };

    let mut normalized = NormalizedRun {
        run,
        attempts: Vec::new(),
        shards: Vec::new(),
        artifacts: Vec::new(),
        metrics: Vec::new(),
        annotations: Vec::new(),
        timeline: Vec::new(),
    };

    if let Some(bytes) = job_result_bytes {
        normalized.artifacts.push(
            SourceArtifact::new("job_result", "application/json", bytes)
                .with_source_path(job_result_path.display().to_string()),
        );
    }

    let mut attempt_idx = 0u32;
    let mut rolled_all = TokenMetrics::default();
    let mut total_steps = 0u64;
    let mut total_llm_calls = 0u64;
    let mut job_start = job_result
        .as_ref()
        .and_then(|r| as_str(r, "started_at"))
        .and_then(|s| rfc3339_to_ms(&s));
    let mut job_end = job_result
        .as_ref()
        .and_then(|r| as_str(r, "finished_at"))
        .and_then(|s| rfc3339_to_ms(&s));
    if let Some(ms) = job_start.filter(|m| *m >= 0) {
        normalized.timeline.push((ms / 1000) as u64);
    }
    if let Some(ms) = job_end.filter(|m| *m >= 0) {
        normalized.timeline.push((ms / 1000) as u64);
    }

    for (shard_idx, trial) in trials.into_iter().enumerate() {
        let mut shard = ShardRecord::new(&run_id, shard_idx as u32, "trial");
        let (attempt_ids, trial_rolled, t_start, t_end) = materialize_attempts(
            &run_id,
            Some(&shard.shard_id),
            attempt_idx,
            &trial.doc,
            trial.result.as_ref(),
            &mut normalized,
        );
        let shard_attempts = &normalized.attempts[attempt_idx as usize..];
        shard.replica = trial
            .result
            .as_ref()
            .and_then(|r| first_str(r, &["trial_name"]))
            .or_else(|| {
                trial
                    .dir
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
            });
        shard.status = derive_run_status(shard_attempts);
        shard.items = Some(attempt_ids.len() as u64);
        shard.started_at = t_start.filter(|m| *m >= 0).map(|m| (m / 1000) as u64);
        shard.finished_at = t_end.filter(|m| *m >= 0).map(|m| (m / 1000) as u64);

        let shard_rewards: Vec<f64> = shard_attempts.iter().filter_map(|a| a.reward).collect();
        if !shard_rewards.is_empty() {
            let mean = shard_rewards.iter().sum::<f64>() / shard_rewards.len() as f64;
            push_metric(
                &mut normalized.metrics,
                &shard.shard_id,
                RecordKind::Shard,
                "score",
                mean,
                Some("ratio"),
                Some(true),
            );
        }

        let owner = attempt_ids
            .first()
            .cloned()
            .unwrap_or_else(|| shard.shard_id.clone());
        let traj_role = if trial.doc.kind == FileKind::AtifV1Json {
            "trajectory.json"
        } else {
            "trajectory"
        };
        normalized.artifacts.push(
            SourceArtifact::new(traj_role, trial.doc.media_type, trial.doc.raw_bytes)
                .with_owner(owner.clone())
                .with_source_path(trial.traj_path.display().to_string()),
        );
        if let Some(bytes) = trial.result_bytes {
            normalized.artifacts.push(
                SourceArtifact::new("result.json", "application/json", bytes)
                    .with_owner(owner)
                    .with_source_path(trial.dir.join("result.json").display().to_string()),
            );
        }

        emit_extension_annotations(
            &mut normalized.annotations,
            &shard.shard_id,
            &trial.doc.session.extensions,
        );

        normalized.timeline.extend(trial.doc.timeline_secs);
        add_opt_u64(&mut rolled_all.input_tokens, trial_rolled.input_tokens);
        add_opt_u64(&mut rolled_all.output_tokens, trial_rolled.output_tokens);
        add_opt_u64(
            &mut rolled_all.cache_read_tokens,
            trial_rolled.cache_read_tokens,
        );
        add_opt_u64(
            &mut rolled_all.cache_write_tokens,
            trial_rolled.cache_write_tokens,
        );
        add_opt_u64(
            &mut rolled_all.reasoning_tokens,
            trial_rolled.reasoning_tokens,
        );
        add_opt_f64(&mut rolled_all.cost_usd, trial_rolled.cost_usd);
        if let Some(s) = trial_rolled.total_steps {
            total_steps = total_steps.saturating_add(s);
        }
        if let Some(c) = trial_rolled.total_llm_calls {
            total_llm_calls = total_llm_calls.saturating_add(c);
        }
        job_start = min_opt(job_start, t_start);
        job_end = max_opt(job_end, t_end);
        attempt_idx += attempt_ids.len() as u32;
        normalized.shards.push(shard);
    }

    rolled_all.total_steps = Some(total_steps);
    if total_llm_calls > 0 {
        rolled_all.total_llm_calls = Some(total_llm_calls);
    }
    if let (Some(s), Some(e)) = (job_start, job_end) {
        if e >= s {
            rolled_all.duration_ms = Some((e - s) as f64);
        }
    }
    emit_token_metrics(
        &mut normalized.metrics,
        &run_id,
        RecordKind::Run,
        &rolled_all,
    );

    normalized.timeline.sort_unstable();
    normalized.timeline.dedup();
    normalized.run.started_at = job_start.filter(|m| *m >= 0).map(|m| (m / 1000) as u64);
    normalized.run.finished_at = job_end.filter(|m| *m >= 0).map(|m| (m / 1000) as u64);
    normalized.run.n_attempts = normalized.attempts.len() as u32;
    normalized.run.status = derive_run_status(&normalized.attempts);
    let rewards: Vec<f64> = normalized
        .attempts
        .iter()
        .filter_map(|a| a.reward)
        .collect();
    if !rewards.is_empty() {
        let mean = rewards.iter().sum::<f64>() / rewards.len() as f64;
        normalized.run.score = Some(mean);
        normalized.run.score_units = Some("ratio".to_string());
        push_metric(
            &mut normalized.metrics,
            &run_id,
            RecordKind::Run,
            "score",
            mean,
            Some("ratio"),
            Some(true),
        );
    }
    dedup_annotations(&mut normalized.annotations);
    Ok(normalized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::experiment::schema::Record;
    use crate::experiment::writer::ExperimentRecordWriter;

    fn metric_value(run: &NormalizedRun, owner: &str, name: &str) -> Option<f64> {
        run.metrics
            .iter()
            .find(|m| m.owner_id == owner && m.name == name)
            .map(|m| m.value)
    }

    fn consolidated_fixture() -> &'static str {
        concat!(
            r#"{"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories","create_time":"2026-10-30T18:00:07Z"}}"#,
            "\n",
            r#"{"type":"session","session_id":"sess-1","session":{"start_time":"2026-10-30T18:00:01Z","end_time":"2026-10-30T18:00:06Z","final_metrics":{"total_input_tokens":3800,"total_output_tokens":75,"total_cache_read_tokens":3400,"total_cost_usd":0.0023,"total_steps":4,"total_llm_calls":3,"total_duration_ms":5000.0}}}"#,
            "\n",
            r#"{"type":"trajectory","session_id":"sess-1","trajectory_id":"traj-1","trajectory":{"status":"completed","start_time":"2026-10-30T18:00:01Z","end_time":"2026-10-30T18:00:06Z","agent":{"name":"runner","version":"2.0.0","model":{"name":"model-alpha"}},"environments":[{"os":"linux","vcs":{"commit":"abc123"}}],"final_metrics":{"total_input_tokens":2500,"total_output_tokens":65,"total_cache_read_tokens":2200,"total_cost_usd":0.0023,"total_steps":3,"total_llm_calls":2,"total_duration_ms":5000.0}}}"#,
            "\n",
            r#"{"type":"step","session_id":"sess-1","trajectory_id":"traj-1","step":{"step_id":1,"source":"user","start_time":"2026-10-30T18:00:01Z","end_time":"2026-10-30T18:00:01Z","content":[{"type":"text","text":"Run tests."}]}}"#,
            "\n",
            r#"{"type":"step","session_id":"sess-1","trajectory_id":"traj-1","step":{"step_id":2,"source":"agent","start_time":"2026-10-30T18:00:02Z","end_time":"2026-10-30T18:00:04Z","stop_reason":"tools","metrics":{"input_tokens":1200,"output_tokens":45,"cache_read_tokens":1000,"cost_usd":0.0015}}}"#,
            "\n",
            r#"{"type":"step","session_id":"sess-1","trajectory_id":"traj-1","step":{"step_id":3,"source":"agent","start_time":"2026-10-30T18:00:06Z","end_time":"2026-10-30T18:00:06Z","stop_reason":"completed","metrics":{"input_tokens":1300,"output_tokens":20,"cache_read_tokens":1200,"cost_usd":0.0008}}}"#,
            "\n",
            r#"{"type":"trajectory","session_id":"sess-1","trajectory_id":"traj-1#retry-1","trajectory":{"parent_trajectory_id":"traj-1","parent_reason":"retry","status":"cancelled","start_time":"2026-10-30T18:00:05Z","end_time":"2026-10-30T18:00:05Z","agent":{"name":"runner","model":{"name":"model-alpha"}},"final_metrics":{"total_input_tokens":1300,"total_output_tokens":10,"total_cache_read_tokens":1200,"total_steps":1,"total_llm_calls":1,"total_duration_ms":0.0}}}"#,
            "\n",
            r#"{"type":"step","session_id":"sess-1","trajectory_id":"traj-1#retry-1","step":{"step_id":3,"source":"agent","start_time":"2026-10-30T18:00:05Z","end_time":"2026-10-30T18:00:05Z","stop_reason":"cancelled","metrics":{"input_tokens":1300,"output_tokens":10,"cache_read_tokens":1200}}}"#,
            "\n"
        )
    }

    fn events_fixture() -> &'static str {
        concat!(
            r#"{"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"events","create_time":"2026-10-30T18:00:00Z"}}"#,
            "\n",
            r#"{"type":"event","session_id":"sess-ev","trajectory_id":"traj-1","event":{"event_id":"ev-0","timestamp":"2026-10-30T18:00:00Z","trajectory":{"agent":{"name":"runner","model":{"name":"model-alpha"}}},"extensions":{"org.opentelemetry.trace":{"trace_id":"outer-should-drop","span_id":"outer-span-drop"}}}}"#,
            "\n",
            r#"{"type":"event","session_id":"sess-ev","trajectory_id":"traj-1","event":{"event_id":"ev-1","timestamp":"2026-10-30T18:00:01Z","step":{"source":"user","content":[{"text":"Run check."}]}}}"#,
            "\n",
            r#"{"type":"event","session_id":"sess-ev","trajectory_id":"traj-1","event":{"event_id":"ev-2","timestamp":"2026-10-30T18:00:02Z","response_id":"msg_01","step":{"source":"agent","metrics":{"input_tokens":1200,"output_tokens":0,"cache_read_tokens":1000}}}}"#,
            "\n",
            r#"{"type":"event","session_id":"sess-ev","trajectory_id":"traj-1","event":{"event_id":"ev-3","timestamp":"2026-10-30T18:00:03Z","response_id":"msg_01","step":{"source":"agent","stop_reason":"tools","actions":[{"action_id":"act_1","type":"tool","name":"shell"}],"metrics":{"input_tokens":1200,"output_tokens":45,"cache_read_tokens":1000,"cost_usd":0.0015}}}}"#,
            "\n",
            r#"{"type":"event","session_id":"sess-ev","trajectory_id":"traj-1","event":{"event_id":"ev-4","timestamp":"2026-10-30T18:00:04Z","action":{"action_id":"act_1","end_time":"2026-10-30T18:00:04Z"}}}"#,
            "\n",
            r#"{"type":"event","session_id":"sess-ev","trajectory_id":"traj-1","event":{"event_id":"ev-5","timestamp":"2026-10-30T18:00:05Z","response_id":"msg_bad","step":{"source":"agent","stop_reason":"cancelled","metrics":{"input_tokens":1300,"output_tokens":10,"cache_read_tokens":1200}}}}"#,
            "\n",
            r#"{"type":"event","session_id":"sess-ev","trajectory_id":"traj-1","event":{"event_id":"ev-6","branch":{"after_event_id":"ev-4","reason":"retry"},"timestamp":"2026-10-30T18:00:06Z","response_id":"msg_02","step":{"source":"agent","stop_reason":"completed","metrics":{"input_tokens":1300,"output_tokens":20,"cache_read_tokens":1200,"cost_usd":0.0008}}}}"#,
            "\n",
            r#"{"type":"event","session_id":"sess-ev","trajectory_id":"traj-1","event":{"event_id":"ev-7","timestamp":"2026-10-30T18:00:06Z","trajectory":{"status":"completed"}}}"#,
            "\n"
        )
    }

    fn harbor_result_json() -> Value {
        serde_json::json!({
            "schema_version": 1,
            "id": "00000000-0000-4000-8000-000000000730",
            "task_name": "auth-fix",
            "trial_name": "auth-fix__trial_01",
            "task_id": { "path": "tasks/auth-fix" },
            "source": "terminal-bench@2.0",
            "task_checksum": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "config": {
                "task": { "path": "tasks/auth-fix" },
                "agent": { "name": "harbor-runner", "model_name": "model-alpha" }
            },
            "agent_info": {
                "name": "harbor-runner",
                "version": "2.0.0",
                "model_info": { "name": "model-alpha", "provider": "example" }
            },
            "verifier_result": {
                "rewards": {
                    "pytest": 1.0,
                    "reward": 0.75
                }
            },
            "started_at": "2026-10-30T17:00:00Z",
            "finished_at": "2026-10-30T17:00:12Z"
        })
    }

    fn v1_fixture() -> Value {
        serde_json::json!({
            "schema_version": "ATIF-v1.6",
            "session_id": "sess-v16",
            "agent": {
                "name": "v1-runner",
                "version": "1.6.0",
                "model_name": "model-v1",
                "extra": { "git": { "commit": "deadbeef" } }
            },
            "steps": [
                {
                    "step_id": 1,
                    "timestamp": "2026-10-30T12:00:00Z",
                    "source": "user",
                    "message": "Fix bug."
                },
                {
                    "step_id": 2,
                    "timestamp": "2026-10-30T12:00:04Z",
                    "source": "agent",
                    "model_name": "model-v1",
                    "metrics": {
                        "prompt_tokens": 120,
                        "completion_tokens": 40,
                        "cached_tokens": 20,
                        "cost_usd": 0.0012
                    }
                }
            ],
            "final_metrics": {
                "total_prompt_tokens": 120,
                "total_completion_tokens": 40,
                "total_cached_tokens": 20,
                "total_cost_usd": 0.0012,
                "total_steps": 2
            },
            "extra": { "suite": "swe-bench", "target": "bug-1" }
        })
    }

    #[test]
    fn consolidated_atif_v2_maps_trajectories_metrics_artifacts_and_timeline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.atif.jsonl");
        std::fs::write(&path, consolidated_fixture()).unwrap();

        let runs = AtifV2Adapter.absorb(&path).unwrap();
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run.run.run_id, "atif-v2:sess-1");
        assert_eq!(run.run.source_format, "atif-v2");
        assert_eq!(run.run.model, "model-alpha");
        assert_eq!(run.run.identity.git_head.as_deref(), Some("abc123"));
        assert_eq!(run.run.status, "partial");
        assert_eq!(run.run.n_attempts, 2);
        assert_eq!(run.attempts.len(), 2);
        assert_eq!(run.attempts[0].terminal, "completed");
        assert_eq!(run.attempts[0].wall_ms, Some(5000));
        assert_eq!(run.attempts[1].terminal, "cancelled");

        // Run metrics: cached tokens are already included in input_tokens, never double-counted.
        assert_eq!(
            metric_value(run, &run.run.run_id, "tokens_prompt"),
            Some(3800.0)
        );
        assert_eq!(
            metric_value(run, &run.run.run_id, "tokens_completion"),
            Some(75.0)
        );
        assert_eq!(
            metric_value(run, &run.run.run_id, "tokens_cached"),
            Some(3400.0)
        );
        assert_eq!(
            metric_value(run, &run.run.run_id, "tokens_total"),
            Some(3875.0)
        );
        assert_eq!(metric_value(run, &run.run.run_id, "cost_usd"), Some(0.0023));
        assert_eq!(metric_value(run, &run.run.run_id, "total_steps"), Some(4.0));
        assert_eq!(
            metric_value(run, &run.run.run_id, "total_duration_ms"),
            Some(5000.0)
        );

        assert_eq!(run.artifacts.len(), 1);
        assert_eq!(run.artifacts[0].media_type, "application/x-ndjson");
        assert_eq!(
            run.artifacts[0].digest,
            sha256_hex(consolidated_fixture().as_bytes())
        );
        assert!(run.timeline.contains(&1_793_383_201));
        assert!(run.timeline.contains(&1_793_383_206));
        assert_eq!(run.run.started_at, Some(1_793_383_201));
        assert_eq!(run.run.finished_at, Some(1_793_383_206));
    }

    #[test]
    fn streaming_atif_v2_events_deduplicates_response_id_and_handles_branch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stream.atif-e.jsonl");
        std::fs::write(&path, events_fixture()).unwrap();

        let runs = AtifV2Adapter.absorb(&path).unwrap();
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run.attempts.len(), 2);

        let main = &run.attempts[0];
        let displaced = &run.attempts[1];
        assert_eq!(main.terminal, "completed");
        assert_eq!(displaced.terminal, "cancelled");
        // msg_01 appeared in ev-2 and ev-3: input_tokens must remain 1200 + 1300 = 2500 (not 3700).
        assert_eq!(
            metric_value(run, &main.attempt_id, "tokens_prompt"),
            Some(2500.0)
        );
        assert_eq!(
            metric_value(run, &main.attempt_id, "tokens_completion"),
            Some(65.0)
        );
        assert_eq!(
            metric_value(run, &main.attempt_id, "tokens_cached"),
            Some(2200.0)
        );
        assert_eq!(
            metric_value(run, &main.attempt_id, "tokens_total"),
            Some(2565.0)
        );
        // Transport-only outer event.extensions must never be promoted.
        assert!(!run
            .annotations
            .iter()
            .any(|a| a.value.contains("outer-should-drop")));
    }

    #[test]
    fn streaming_atif_v2_flat_lifecycle_events_absorb() {
        let text = concat!(
            r#"{"type":"meta","schema_version":"ATIF-v2.0","content_type":"events","create_time":"2026-10-30T19:00:00Z"}"#,
            "\n",
            r#"{"type":"session_start","session_id":"flat-1","timestamp":"2026-10-30T19:00:00Z"}"#,
            "\n",
            r#"{"type":"trajectory_start","session_id":"flat-1","trajectory_id":"t1","timestamp":"2026-10-30T19:00:01Z","agent":{"name":"runner","model":{"name":"model-flat"}}}"#,
            "\n",
            r#"{"type":"step_start","session_id":"flat-1","trajectory_id":"t1","step_id":1,"source":"agent","timestamp":"2026-10-30T19:00:02Z"}"#,
            "\n",
            r#"{"type":"message","session_id":"flat-1","trajectory_id":"t1","step_id":1,"role":"agent","timestamp":"2026-10-30T19:00:02Z"}"#,
            "\n",
            r#"{"type":"action_call","session_id":"flat-1","trajectory_id":"t1","step_id":1,"action_id":"a1","timestamp":"2026-10-30T19:00:03Z"}"#,
            "\n",
            r#"{"type":"action_result","session_id":"flat-1","trajectory_id":"t1","step_id":1,"action_id":"a1","timestamp":"2026-10-30T19:00:04Z"}"#,
            "\n",
            r#"{"type":"step_end","session_id":"flat-1","trajectory_id":"t1","step_id":1,"stop_reason":"completed","timestamp":"2026-10-30T19:00:05Z","metrics":{"input_tokens":100,"output_tokens":25,"cache_read_tokens":40,"cost_usd":0.0}}"#,
            "\n",
            r#"{"type":"trajectory_end","session_id":"flat-1","trajectory_id":"t1","status":"completed","timestamp":"2026-10-30T19:00:05Z"}"#,
            "\n",
            r#"{"type":"session_end","session_id":"flat-1","timestamp":"2026-10-30T19:00:06Z"}"#,
            "\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flat.atif-e.jsonl");
        std::fs::write(&path, text).unwrap();

        let runs = AtifV2Adapter.absorb(&path).unwrap();
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run.run.run_id, "atif-v2:flat-1");
        assert_eq!(run.run.model, "model-flat");
        assert_eq!(run.run.status, "completed");
        assert_eq!(
            metric_value(run, &run.run.run_id, "tokens_prompt"),
            Some(100.0)
        );
        assert_eq!(
            metric_value(run, &run.run.run_id, "tokens_completion"),
            Some(25.0)
        );
        assert_eq!(
            metric_value(run, &run.run.run_id, "tokens_total"),
            Some(125.0)
        );
        assert_eq!(metric_value(run, &run.run.run_id, "cost_usd"), Some(0.0));
        assert_eq!(metric_value(run, &run.run.run_id, "total_steps"), Some(1.0));
    }

    #[test]
    fn harbor_trial_dir_absorbs_result_and_trajectory_and_rewards() {
        for nested in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let traj_dir = if nested {
                let a = dir.path().join("agent");
                std::fs::create_dir_all(&a).unwrap();
                a
            } else {
                dir.path().to_path_buf()
            };
            std::fs::write(
                dir.path().join("result.json"),
                serde_json::to_vec(&harbor_result_json()).unwrap(),
            )
            .unwrap();
            std::fs::write(
                traj_dir.join("trajectory.atif.jsonl"),
                consolidated_fixture(),
            )
            .unwrap();

            let runs = AtifV2Adapter.absorb(dir.path()).unwrap();
            assert_eq!(runs.len(), 1);
            let run = &runs[0];
            assert_eq!(
                run.run.run_id,
                "atif-v2:00000000-0000-4000-8000-000000000730"
            );
            assert_eq!(run.run.suite, "terminal-bench@2.0");
            assert_eq!(run.run.target, "auth-fix");
            assert_eq!(run.run.model, "model-alpha");
            assert_eq!(
                run.run.dataset_digest,
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            );
            assert_eq!(run.run.score, Some(0.75));
            assert_eq!(run.attempts[0].reward, Some(0.75));
            assert!(run.attempts[0].graded);
            assert_eq!(
                metric_value(run, &run.attempts[0].attempt_id, "verifier_pytest"),
                Some(1.0)
            );
            assert_eq!(run.artifacts.len(), 2);
            assert!(run
                .artifacts
                .iter()
                .any(|a| a.media_type == "application/x-ndjson"));
            assert!(run
                .artifacts
                .iter()
                .any(|a| a.role == "result.json" && a.media_type == "application/json"));
        }
    }

    #[test]
    fn harbor_job_dir_creates_shards_and_skips_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let job_dir = dir.path().join("job-01");
        let trial_a = job_dir.join("trial-a");
        let trial_b = job_dir.join("trial-b");
        std::fs::create_dir_all(trial_a.join("agent")).unwrap();
        std::fs::create_dir_all(&trial_b).unwrap();

        std::fs::write(job_dir.join("job.log"), "harbor log line\n").unwrap();
        std::fs::write(
            job_dir.join("result.json"),
            serde_json::json!({"id": "job-uuid-1", "job_name": "bench-job"}).to_string(),
        )
        .unwrap();

        let mut res_a = harbor_result_json();
        res_a["verifier_result"]["rewards"]["reward"] = serde_json::json!(1.0);
        std::fs::write(trial_a.join("result.json"), res_a.to_string()).unwrap();
        std::fs::write(
            trial_a.join("agent").join("trajectory.atif.jsonl"),
            consolidated_fixture(),
        )
        .unwrap();

        let mut res_b = harbor_result_json();
        res_b["id"] = serde_json::json!("trial-b-id");
        res_b["verifier_result"]["rewards"]["reward"] = serde_json::json!(0.0);
        std::fs::write(trial_b.join("result.json"), res_b.to_string()).unwrap();
        std::fs::write(
            trial_b.join("trajectory.json"),
            serde_json::to_vec(&v1_fixture()).unwrap(),
        )
        .unwrap();

        let runs = AtifV2Adapter.absorb(&job_dir).unwrap();
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run.run.run_id, "atif-v2:job:job-uuid-1");
        assert_eq!(run.shards.len(), 2);
        assert_eq!(run.attempts.len(), 3);
        assert_eq!(
            run.attempts[0].shard_id.as_deref(),
            Some(run.shards[0].shard_id.as_str())
        );
        assert_eq!(
            run.attempts[2].shard_id.as_deref(),
            Some(run.shards[1].shard_id.as_str())
        );
        assert!(run.artifacts.iter().any(|a| a.role == "job_result"));
        assert!(run.run.score.is_some());
    }

    #[test]
    fn harbor_v1_trajectory_json_absorbs() {
        let dir = tempfile::tempdir().unwrap();
        let traj = dir.path().join("trajectory.json");
        std::fs::write(&traj, serde_json::to_vec_pretty(&v1_fixture()).unwrap()).unwrap();

        let runs = AtifV2Adapter.absorb(&traj).unwrap();
        assert_eq!(runs.len(), 1);
        let run = &runs[0];
        assert_eq!(run.run.suite, "swe-bench");
        assert_eq!(run.run.target, "bug-1");
        assert_eq!(run.run.model, "model-v1");
        assert_eq!(run.run.identity.git_head.as_deref(), Some("deadbeef"));
        assert_eq!(
            metric_value(run, &run.run.run_id, "tokens_prompt"),
            Some(120.0)
        );
        assert_eq!(
            metric_value(run, &run.run.run_id, "tokens_completion"),
            Some(40.0)
        );
        assert_eq!(
            metric_value(run, &run.run.run_id, "tokens_cached"),
            Some(20.0)
        );
        assert_eq!(
            metric_value(run, &run.run.run_id, "tokens_total"),
            Some(160.0)
        );
        assert_eq!(run.artifacts[0].media_type, "application/json");
    }

    #[test]
    fn directory_scan_skips_non_atif_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("run.atif.jsonl"), consolidated_fixture()).unwrap();
        std::fs::write(dir.path().join("debug.log"), "not json\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "human notes\n").unwrap();
        std::fs::write(
            dir.path().join("run.atif.jsonl.meta.json"),
            serde_json::json!({"suite": "s", "target": "t"}).to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("extra.json"),
            serde_json::json!({"unrelated": true}).to_string(),
        )
        .unwrap();

        let runs = AtifV2Adapter.absorb(dir.path()).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].run.suite, "s");
        assert_eq!(runs[0].run.target, "t");
    }

    #[test]
    fn corrupt_and_unsupported_inputs_fail_closed_with_shape_error() {
        let dir = tempfile::tempdir().unwrap();

        let corrupt = dir.path().join("corrupt.atif.jsonl");
        std::fs::write(&corrupt, "{not valid json\n").unwrap();
        assert!(matches!(
            AtifV2Adapter.absorb(&corrupt),
            Err(AdapterError::Shape(_))
        ));

        let bad_ver = dir.path().join("badver.atif.jsonl");
        std::fs::write(
            &bad_ver,
            r#"{"type":"meta","meta":{"schema_version":"ATIF-v9.0","document_type":"trajectories"}}"#,
        )
        .unwrap();
        assert!(matches!(
            AtifV2Adapter.absorb(&bad_ver),
            Err(AdapterError::Shape(_))
        ));

        let no_traj = dir.path().join("notraj.atif.jsonl");
        std::fs::write(
            &no_traj,
            concat!(
                r#"{"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories"}}"#,
                "\n",
                r#"{"type":"session","session_id":"s1","session":{}}"#,
                "\n"
            ),
        )
        .unwrap();
        assert!(matches!(
            AtifV2Adapter.absorb(&no_traj),
            Err(AdapterError::Shape(_))
        ));

        let empty_events = dir.path().join("empty.atif-e.jsonl");
        std::fs::write(
            &empty_events,
            r#"{"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"events"}}"#,
        )
        .unwrap();
        assert!(matches!(
            AtifV2Adapter.absorb(&empty_events),
            Err(AdapterError::Shape(_))
        ));

        let empty_dir = dir.path().join("empty-dir");
        std::fs::create_dir_all(&empty_dir).unwrap();
        std::fs::write(empty_dir.join("notes.txt"), "sidecar only\n").unwrap();
        assert!(matches!(
            AtifV2Adapter.absorb(&empty_dir),
            Err(AdapterError::Shape(_))
        ));

        let bad_trial = dir.path().join("bad-trial");
        std::fs::create_dir_all(&bad_trial).unwrap();
        std::fs::write(
            bad_trial.join("trajectory.atif.jsonl"),
            consolidated_fixture(),
        )
        .unwrap();
        std::fs::write(bad_trial.join("result.json"), "{broken").unwrap();
        assert!(matches!(
            AtifV2Adapter.absorb(&bad_trial),
            Err(AdapterError::Shape(_))
        ));
    }

    #[test]
    fn inner_extensions_preserved_and_outer_event_extensions_dropped() {
        let text = concat!(
            r#"{"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"events","create_time":"2026-10-30T18:00:00Z"}}"#,
            "\n",
            r#"{"type":"event","session_id":"sess-ext","trajectory_id":"t-ext","event":{"event_id":"e1","timestamp":"2026-10-30T18:00:01Z","trajectory":{"agent":{"name":"runner","model":{"name":"m1"}},"status":"completed","extensions":{"org.opentelemetry.trace":{"trace_id":"tr-111","span_id":"sp-111","parent_span_id":"sp-000"},"com.harborframework.evaluation":{"reward":1.0,"benchmark":"tb"},"ai.webfold.trace-ledger":{"receipt":"rcpt-1"},"ai.webfold.telos":{"task":"demo"}}},"extensions":{"org.opentelemetry.trace":{"trace_id":"outer-drop","span_id":"outer-sp-drop"}}}}"#,
            "\n",
            r#"{"type":"event","session_id":"sess-ext","trajectory_id":"t-ext","event":{"event_id":"e2","timestamp":"2026-10-30T18:00:02Z","step":{"source":"agent","stop_reason":"completed","extensions":{"ai.webfold.trace_ledger":{"entry":"ent-2"}}}}}"#,
            "\n"
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ext.atif-e.jsonl");
        std::fs::write(&path, text).unwrap();

        let runs = AtifV2Adapter.absorb(&path).unwrap();
        let anns = &runs[0].annotations;
        assert!(anns
            .iter()
            .any(|a| a.key == "org.opentelemetry.trace.trace_id" && a.value == "tr-111"));
        assert!(anns
            .iter()
            .any(|a| a.key == "org.opentelemetry.trace.span_id" && a.value == "sp-111"));
        assert!(anns
            .iter()
            .any(|a| a.key == "org.opentelemetry.trace.parent_span_id" && a.value == "sp-000"));
        assert!(anns
            .iter()
            .any(|a| a.key == HARBOR_EVAL_NS && a.value.contains("\"benchmark\":\"tb\"")));
        assert!(anns
            .iter()
            .any(|a| a.key == WEBFOLD_TRACE_LEDGER_NS && a.value.contains("rcpt-1")));
        assert!(anns
            .iter()
            .any(|a| a.key == WEBFOLD_TRACE_LEDGER_ALT_NS && a.value.contains("ent-2")));
        assert!(anns
            .iter()
            .any(|a| a.key == WEBFOLD_TELOS_NS && a.value.contains("demo")));
        assert!(!anns.iter().any(|a| a.value.contains("outer-drop")));
    }

    #[test]
    fn reingest_is_idempotent_and_annotations_persist_through_writer() {
        let dir = tempfile::tempdir().unwrap();
        let store_dir = dir.path().join("store");
        let src = dir.path().join("run.atif.jsonl");
        let with_ext = format!(
            "{}{}",
            consolidated_fixture(),
            r#"{"type":"extension","session_id":"sess-1","trajectory_id":"traj-1","extension":{"namespace":"org.opentelemetry.trace","data":{"trace_id":"t-reingest","span_id":"s-reingest"}}}"#
        );
        std::fs::write(&src, format!("{with_ext}\n")).unwrap();

        let first = {
            let mut writer = ExperimentRecordWriter::open(&store_dir).unwrap();
            let r1 = writer.absorb(SourceFormat::AtifV2, &src).unwrap();
            let r2 = writer.absorb(SourceFormat::AtifV2, &src).unwrap();
            assert_eq!(r1.duplicates, 0);
            assert_eq!(r2.records, r1.records);
            assert_eq!(r2.duplicates, r2.records);
            assert_eq!(writer.count_records().unwrap(), r1.records);
            writer.seal().unwrap();
            r1
        };

        let reopened = ExperimentRecordWriter::open(&store_dir).unwrap();
        assert_eq!(reopened.count_records().unwrap(), first.records);
        assert_eq!(
            reopened
                .runs_in_window(1_793_383_200, 1_793_383_210)
                .unwrap(),
            vec!["atif-v2:sess-1".to_string()]
        );
        let records = reopened.records_with_rev().unwrap();
        assert!(records.iter().any(|(_, r)| matches!(
            r,
            Record::Annotation(a)
                if a.key == "org.opentelemetry.trace.trace_id" && a.value == "t-reingest"
        )));
    }

    #[test]
    fn cross_format_fingerprint_matches_agent_evals_and_missing_fields_stay_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let dataset = dir.path().join("dataset.jsonl");
        std::fs::write(&dataset, "{\"q\":1}\n").unwrap();
        let src_tree = dir.path().join("crate-a");
        std::fs::create_dir_all(src_tree.join("src")).unwrap();
        std::fs::write(src_tree.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();

        let meta_json = serde_json::json!({
            "family": "reasoning",
            "target": "mmlu",
            "model": "model-alpha",
            "argv": "--bench mmlu",
            "binary_sha256": "aaaaaaaaaaaaaaaa",
            "source_sha256": "bbbbbbbbbbbbbbbb",
            "dataset": dataset.display().to_string(),
        })
        .to_string();

        let ae_path = dir.path().join("eval.stdout");
        std::fs::write(
            &ae_path,
            format!(
                "dataset={}\nbenchmark=mmlu family=reasoning\naccuracy=0.80\n---METRICS_REPORT---\n{{\"benchmark_id\":\"mmlu\",\"runner\":\"model-alpha\",\"queries\":1}}\n",
                dataset.display()
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("eval.stdout.meta.json"), &meta_json).unwrap();

        let atif_path = dir.path().join("run.atif.jsonl");
        std::fs::write(&atif_path, consolidated_fixture()).unwrap();
        std::fs::write(dir.path().join("run.atif.jsonl.meta.json"), &meta_json).unwrap();

        let store_dir = dir.path().join("store");
        let mut writer = ExperimentRecordWriter::open(&store_dir).unwrap();
        let r_ae = writer
            .absorb_with_sources(SourceFormat::AgentEvals, &ae_path, &[&src_tree])
            .unwrap();
        let r_atif = writer
            .absorb_with_sources(SourceFormat::AtifV2, &atif_path, &[&src_tree])
            .unwrap();
        assert_eq!(r_ae.fingerprints[0], r_atif.fingerprints[0]);

        let expected_cfg = config_digest(Some(&serde_json::from_str(&meta_json).unwrap()));
        let expected_ds = file_digest(&dataset).unwrap();
        let expected_src = crate::experiment::source_digest::source_digest(&[&src_tree]).unwrap();
        let fp = Fingerprint::new(
            "reasoning",
            "mmlu",
            "model-alpha",
            expected_cfg,
            expected_ds,
        )
        .with_source_digest(expected_src);
        let prior = writer.already_ran(&fp).unwrap();
        assert_eq!(prior.len(), 2);
        let formats: BTreeSet<&str> = prior.iter().map(|p| p.source_format.as_str()).collect();
        assert_eq!(formats, BTreeSet::from(["agent-evals", "atif-v2"]));

        // Fail-closed: bare ATIF without suite/target/model/config/dataset stays UNKNOWN.
        let bare = dir.path().join("bare.atif.jsonl");
        std::fs::write(
            &bare,
            concat!(
                r#"{"type":"meta","meta":{"schema_version":"ATIF-v2.0","document_type":"trajectories"}}"#,
                "\n",
                r#"{"type":"trajectory","trajectory_id":"bare-t1","trajectory":{"agent":{"name":"runner-only"},"status":"completed"}}"#,
                "\n"
            ),
        )
        .unwrap();
        let bare_run = &AtifV2Adapter.absorb(&bare).unwrap()[0];
        assert_eq!(bare_run.run.suite, UNKNOWN);
        assert_eq!(bare_run.run.target, UNKNOWN);
        assert_eq!(bare_run.run.model, UNKNOWN);
        assert_eq!(bare_run.run.config_digest, UNKNOWN);
        assert_eq!(bare_run.run.dataset_digest, UNKNOWN);
        assert_eq!(bare_run.run.source_digest, UNKNOWN);
    }
}
