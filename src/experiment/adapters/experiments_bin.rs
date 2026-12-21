//! The experiments-bin adapter: the captured stdout of one of the experiment binaries.
//!
//! The bins print a human report, not a machine format:
//!
//! ```text
//! ═══ ocr_evolve — the DeepEncoder as a genome under F ═══
//! images:  40 (75% train / 25% held-out)
//! ─── results ───
//! mean CER:             2.68%  (column_ocr was 85% on OmniDocBench)
//!   evo       patch  2 order 5 → F  0.0123  acc  84.50%  [reject]
//! ```
//!
//! The mapping: the captured stdout is the **run** (of one binary), each `→ … [verdict]` line is
//! an **attempt** (one candidate the evolve loop tried), the `label: value` lines are the
//! **metrics**, and the stdout itself is the **artifact**.
//!
//! A bin's stdout carries no configuration identity, so the fingerprint's config and dataset
//! digests are the `unknown` sentinel unless a `meta.json` sidecar supplies them. That is
//! recorded in the migration note: for this format "did we already run this?" means "did we run
//! this binary, in this variant, before" — the numbers behind it live in the metrics.

use std::path::{Path, PathBuf};

use crate::experiment::adapters::{config_digest, file_digest, leading_number, meta_for, parse_kv};
use crate::experiment::schema::{
    sha256_hex, AttemptRecord, Fingerprint, Identity, MetricRecord, RecordKind, RunRecord,
};
use crate::experiment::source::{
    as_str, AdapterError, NormalizedRun, SourceAdapter, SourceArtifact, SourceFormat,
};

/// Reads an experiment binary's captured stdout.
pub struct ExperimentsBinAdapter;

impl SourceAdapter for ExperimentsBinAdapter {
    fn format(&self) -> SourceFormat {
        SourceFormat::ExperimentsBin
    }

    fn absorb(&self, path: &Path) -> Result<Vec<NormalizedRun>, AdapterError> {
        let files = stdout_files(path)?;
        if files.is_empty() {
            return Err(AdapterError::Shape(format!(
                "{} holds no captured stdout",
                path.display()
            )));
        }
        files.iter().map(|f| absorb_stdout(f, path)).collect()
    }
}

/// The captured stdout files: the file itself, or every file in a directory.
fn stdout_files(path: &Path) -> Result<Vec<PathBuf>, AdapterError> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(path)?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .map(|n| n.to_string_lossy() != "meta.json")
                    .unwrap_or(false)
        })
        .collect();
    files.sort();
    Ok(files)
}

/// The binary's name: the sidecar's `bin`, else the file's stem without a capture suffix.
fn bin_name(stdout: &Path, meta: Option<&serde_json::Value>) -> String {
    if let Some(m) = meta {
        if let Some(b) = as_str(m, "bin") {
            return b;
        }
    }
    let stem = stdout
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "experiment".to_string());
    for suffix in [".stdout", ".out", ".txt", ".log"] {
        if let Some(stripped) = stem.strip_suffix(suffix) {
            return stripped.to_string();
        }
    }
    stem
}

/// Absorb one captured stdout.
fn absorb_stdout(path: &Path, root: &Path) -> Result<NormalizedRun, AdapterError> {
    let text = std::fs::read_to_string(path)?;
    let meta = meta_for(path, root);
    let bin = bin_name(path, meta.as_ref());
    let kv = parse_kv(&text);
    let get = |k: &str| kv.iter().find(|p| p.key == k).map(|p| p.value.clone());

    // The identity, in the vocabulary the record shares across formats: a benchmark family, the
    // benchmark itself, and the runner. A stdout that states them (the agent-evals three-columns
    // header does) is read from there; otherwise the binary's own name and title are used.
    let variant = meta
        .as_ref()
        .and_then(|m| as_str(m, "model"))
        .or_else(|| header_title(&text))
        .unwrap_or_else(|| bin.clone());
    let suite = get("family").unwrap_or_else(|| "experiments-bin".to_string());
    let target = get("benchmark").unwrap_or_else(|| bin.clone());

    let binary_sha256 = meta.as_ref().and_then(|m| as_str(m, "binary_sha256"));
    let source_sha256 = meta.as_ref().and_then(|m| as_str(m, "source_sha256"));
    let dataset = meta
        .as_ref()
        .and_then(|m| as_str(m, "dataset"))
        .or_else(|| get("dataset"));
    let config_digest = config_digest(meta.as_ref());
    let dataset_digest = dataset
        .as_deref()
        .and_then(|p| file_digest(Path::new(p)))
        .unwrap_or_else(|| "unknown".to_string());
    let fingerprint = Fingerprint::new(&suite, &target, &variant, &config_digest, &dataset_digest);

    let run_id = format!(
        "experiments-bin:{bin}:{}",
        &sha256_hex(text.as_bytes())[..12]
    );
    let mut run = RunRecord::new(
        run_id.clone(),
        &fingerprint,
        SourceFormat::ExperimentsBin.as_str(),
        &path.display().to_string(),
    );
    run.identity = Identity {
        binary_sha256,
        source_sha256,
        ..Identity::default()
    };
    run.status = "completed".to_string();

    let mut normalized = NormalizedRun {
        run,
        attempts: Vec::new(),
        shards: Vec::new(),
        artifacts: Vec::new(),
        metrics: Vec::new(),
        annotations: Vec::new(),
        timeline: Vec::new(),
    };
    normalized.artifacts.push(
        SourceArtifact::new("stdout", "text/plain", text.clone().into_bytes())
            .with_source_path(path.display().to_string()),
    );

    // The report's `label: value` lines are the run's metrics.
    for pair in parse_kv(&text) {
        let Some(number) = leading_number(&pair.value) else {
            continue;
        };
        let mut m = MetricRecord::new(&run_id, RecordKind::Run, &pair.key, number.value);
        m.unit = number.unit;
        normalized.metrics.push(m);
    }

    // The evolve-style `→ … [verdict]` lines are the attempts.
    let mut index = 0u32;
    for line in text.lines() {
        let Some((left, right)) = line.split_once('→') else {
            continue;
        };
        let verdict = right
            .rsplit_once('[')
            .and_then(|(_, v)| v.split_once(']'))
            .map(|(v, _)| v.trim().to_lowercase());
        let Some(verdict) = verdict else { continue };
        let task = left
            .split_whitespace()
            .next()
            .unwrap_or("candidate")
            .to_string();
        let mut attempt = AttemptRecord::new(&run_id, index, &task);
        attempt.terminal = verdict;
        attempt.graded = true;
        normalized.attempts.push(attempt.clone());
        for name in ["f", "acc"] {
            let Some(n) = metric_after(right, name) else {
                continue;
            };
            let mut m = MetricRecord::new(&attempt.attempt_id, RecordKind::Attempt, name, n.value);
            m.unit = n.unit;
            m.higher_is_better = Some(name == "acc");
            normalized.metrics.push(m);
        }
        index += 1;
    }
    normalized.run.n_attempts = normalized.attempts.len() as u32;

    Ok(normalized)
}

/// The number after `name` in a line ("F 0.0123", "acc 84.50%").
///
/// The name is matched as a whole token, case-insensitively: the evolve line is
/// `→ F 0.0123  acc 84.50%  [reject]`, where the F is upper case.
fn metric_after(line: &str, name: &str) -> Option<crate::experiment::adapters::Number> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] as char).is_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let start = i;
        while i < bytes.len() && !(bytes[i] as char).is_whitespace() {
            i += 1;
        }
        let token = &line[start..i];
        if token.to_lowercase() == name {
            return leading_number(line[i..].trim_start());
        }
    }
    None
}

/// The title of a `═══ … ═══` header line.
fn header_title(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('═') && !line.starts_with('=') {
            continue;
        }
        let trimmed = line.trim_matches(|c| c == '═' || c == '=').trim();
        if trimmed.is_empty() {
            continue;
        }
        let title = trimmed.split('—').next().unwrap_or(trimmed).trim();
        let title = title.split(" - ").next().unwrap_or(title).trim();
        if !title.is_empty() {
            return Some(title.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_title_is_the_variant() {
        let text = "═══ ocr_evolve — the DeepEncoder as a genome under F ═══\nimages:  40\n";
        assert_eq!(header_title(text).as_deref(), Some("ocr_evolve"));
    }

    #[test]
    fn a_number_after_a_label_is_found() {
        assert_eq!(
            metric_after("F  0.0123  acc  84.50%", "f").map(|n| n.value),
            Some(0.0123)
        );
        assert_eq!(
            metric_after("F  0.0123  acc  84.50%", "acc").map(|n| n.value),
            Some(84.5)
        );
        assert_eq!(metric_after("F  0.0123", "acc"), None);
    }
}
