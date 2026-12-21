//! The six source adapters.
//!
//! One adapter per format (peregrine-agent, caretaker-evidence, agent-evals, the experiment
//! binaries, MLflow's file store, and ATIF v2.0 / Harbor); each turns its format into
//! [`NormalizedRun`]s and knows nothing about the store. The helpers here are the bits two adapters
//! share: the `key=value` and `label: value` line parsers the two stdout formats use, and the file
//! digest.

pub mod agent_evals;
pub mod atif;
pub mod caretaker;
pub mod experiments_bin;
pub mod mlflow;
pub mod peregrine;

use std::path::{Path, PathBuf};

use crate::experiment::schema::sha256_hex;

/// One `key=value` or `label: value` pair from a captured stdout.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyValue {
    /// The normalised key ("mean_cer", "accuracy", ...).
    pub key: String,
    /// The raw value, trimmed.
    pub value: String,
}

/// The number a value starts with, and the unit it carries.
#[derive(Clone, Debug, PartialEq)]
pub struct Number {
    /// The number.
    pub value: f64,
    /// The unit ("percent", "ms", "us", ...) when the value carried one.
    pub unit: Option<String>,
}

/// Parse a captured stdout into `key=value` / `label: value` pairs.
///
/// The separator is the first `=` or `:` in the line, whichever comes first; a line with
/// neither is not a pair and is skipped. Box-drawing and rule lines (`───`, `│`) are skipped by
/// the same rule, so a table does not become a metric.
///
/// A line may hold **several** pairs — the agent-evals table prints `benchmark=mmlu
/// family=reasoning` on one line — so a value that is followed by a `word=` token is split and
/// the rest is parsed again. A token only counts as a key when it *starts* like one
/// (`family=…`), so a URL with a query string (`http://x?a=b`) is left alone.
pub(crate) fn parse_kv(text: &str) -> Vec<KeyValue> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim();
        while let Some(sep) = rest.find(['=', ':']) {
            let (key, tail) = rest.split_at(sep);
            let value = &tail[1..];
            let key = normalize_key(key);
            if key.is_empty() {
                break;
            }
            match next_key_token(value) {
                Some((at, _token)) => {
                    let (first, remainder) = value.split_at(at);
                    out.push(KeyValue {
                        key,
                        value: first.trim().to_string(),
                    });
                    rest = remainder.trim_start();
                }
                None => {
                    let value = value.trim();
                    if !value.is_empty() {
                        out.push(KeyValue {
                            key,
                            value: value.to_string(),
                        });
                    }
                    break;
                }
            }
        }
    }
    out
}

/// The next `word=` token inside a value: its byte offset in the value and the token itself.
fn next_key_token(value: &str) -> Option<(usize, &str)> {
    let bytes = value.as_bytes();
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
        let token = &value[start..i];
        if start > 0 && is_key_token(token) {
            return Some((start, token));
        }
    }
    None
}

/// Whether a token looks like `word=` — a key at the start of the token.
fn is_key_token(token: &str) -> bool {
    let Some(eq) = token.find('=') else {
        return false;
    };
    if eq == 0 {
        return false;
    }
    let key = &token[..eq];
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// Normalise a label into a metric name: lower case, every run of non-alphanumerics one `_`.
pub(crate) fn normalize_key(key: &str) -> String {
    let mut out = String::new();
    let mut pending = false;
    for ch in key.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            if pending && !out.is_empty() {
                out.push('_');
            }
            pending = false;
            out.push(ch.to_ascii_lowercase());
        } else {
            pending = true;
        }
    }
    out
}

/// The number a value starts with, with the unit it carries.
pub(crate) fn leading_number(value: &str) -> Option<Number> {
    let trimmed = value.trim();
    let mut end = 0;
    let bytes = trimmed.as_bytes();
    let mut seen_digit = false;
    while end < bytes.len() {
        let c = bytes[end] as char;
        if c.is_ascii_digit() || (end == 0 && (c == '-' || c == '+')) {
            seen_digit = true;
            end += 1;
        } else if c == '.' && seen_digit && !trimmed[..end].ends_with('.') {
            end += 1;
        } else {
            break;
        }
    }
    if !seen_digit {
        return None;
    }
    let number: f64 = trimmed[..end].parse().ok()?;
    let rest = trimmed[end..].trim();
    let unit = if rest.starts_with('%') {
        Some("percent".to_string())
    } else if rest.starts_with("ms") {
        Some("ms".to_string())
    } else if rest.starts_with('µ') || rest.starts_with("us") {
        Some("us".to_string())
    } else if rest.starts_with("s ") || rest == "s" {
        Some("s".to_string())
    } else {
        None
    };
    Some(Number {
        value: number,
        unit,
    })
}

/// The sha256 of a file, when it can be read.
pub(crate) fn file_digest(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| sha256_hex(&b))
}

/// The sidecar beside a captured stdout: `<stdout>.meta.json`, or `meta.json` in the directory.
///
/// The sidecar is the **one** contract for "what ran this": `bin`, `model`, `argv`, `dataset`,
/// `binary_sha256`, `source_sha256`. Two adapters that read the same stdout read the same
/// sidecar, so the experiment identity they compute is the same — which is what lets the query
/// match a run recorded through two different formats.
pub(crate) fn meta_for(stdout: &Path, root: &Path) -> Option<serde_json::Value> {
    // Both sidecar spellings: `results.meta.json` (the extension replaced) and
    // `results.json.meta.json` (the whole file name plus `.meta.json`), then the directory's own
    // `meta.json`.
    let mut appended = stdout.as_os_str().to_os_string();
    appended.push(".meta.json");
    let candidates = [
        stdout.with_extension("meta.json"),
        PathBuf::from(appended),
        root.join("meta.json"),
    ];
    for c in candidates {
        if c.is_file() {
            if let Ok(v) = crate::experiment::source::read_json(&c) {
                return Some(v);
            }
        }
    }
    None
}

/// The configuration digest a sidecar implies: `sha256(binary ‖ source ‖ argv)` when it names
/// them, and the `unknown` sentinel when it does not.
pub(crate) fn config_digest(meta: Option<&serde_json::Value>) -> String {
    let argv = meta
        .and_then(|m| m.get("argv"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let binary = meta
        .and_then(|m| m.get("binary_sha256"))
        .and_then(|v| v.as_str());
    let source = meta
        .and_then(|m| m.get("source_sha256"))
        .and_then(|v| v.as_str());
    match (binary, source) {
        (Some(b), Some(s)) => sha256_hex(format!("{b}\0{s}\0{argv}").as_bytes()),
        (Some(b), None) => sha256_hex(format!("{b}\0{argv}").as_bytes()),
        (None, Some(s)) => sha256_hex(format!("{s}\0{argv}").as_bytes()),
        (None, None) if !argv.is_empty() => sha256_hex(argv.as_bytes()),
        _ => "unknown".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_separator_styles_parse() {
        let text = "dataset=/tmp/mmlu.jsonl\nbenchmark=mmlu family=reasoning\nmean CER:  2.68%  (column_ocr was 85%)\n";
        let pairs = parse_kv(text);
        let get = |k: &str| pairs.iter().find(|p| p.key == k).map(|p| p.value.clone());
        assert_eq!(get("dataset").as_deref(), Some("/tmp/mmlu.jsonl"));
        assert_eq!(get("benchmark").as_deref(), Some("mmlu"));
        assert_eq!(get("family").as_deref(), Some("reasoning"));
        assert_eq!(
            get("mean_cer").as_deref(),
            Some("2.68%  (column_ocr was 85%)")
        );
    }

    #[test]
    fn a_table_line_is_not_a_metric() {
        let text = "┌──────────┐\n│ SURVIVOR │\n└──────────┘\n";
        assert!(parse_kv(text).is_empty());
    }

    #[test]
    fn a_number_carries_its_unit() {
        assert_eq!(
            leading_number("2.68%"),
            Some(Number {
                value: 2.68,
                unit: Some("percent".into())
            })
        );
        assert_eq!(
            leading_number("83 ms"),
            Some(Number {
                value: 83.0,
                unit: Some("ms".into())
            })
        );
        assert_eq!(
            leading_number("120"),
            Some(Number {
                value: 120.0,
                unit: None
            })
        );
        assert_eq!(leading_number("held-out"), None);
    }

    #[test]
    fn keys_normalise_to_metric_names() {
        assert_eq!(normalize_key("mean CER"), "mean_cer");
        assert_eq!(normalize_key("Held-out lines"), "held_out_lines");
        assert_eq!(normalize_key("  "), "");
    }

    #[test]
    fn both_sidecar_spellings_are_read() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("meta-for-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let results = dir.join("results.json");
        std::fs::write(&results, "{}").unwrap();
        std::fs::write(
            dir.join("results.json.meta.json"),
            serde_json::json!({"model": "route-a"}).to_string(),
        )
        .unwrap();
        assert_eq!(
            meta_for(&results, &dir)
                .and_then(|m| m.get("model").and_then(|v| v.as_str()).map(str::to_string)),
            Some("route-a".to_string())
        );
        std::fs::rename(
            dir.join("results.json.meta.json"),
            dir.join("results.meta.json"),
        )
        .unwrap();
        assert_eq!(
            meta_for(&results, &dir)
                .and_then(|m| m.get("model").and_then(|v| v.as_str()).map(str::to_string)),
            Some("route-a".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
