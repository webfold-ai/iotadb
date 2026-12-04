//! A bounded deterministic transform pipeline shared by corpus and ontology APIs.
use crate::corpus_explorer::{Explorer, Slice, MAX_LIMIT};
use iotadb::http_stack::{Method, Request, Response, Router, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct Transform {
    #[serde(flatten)]
    source: Slice,
    operations: Vec<Operation>,
    #[serde(default = "json_format")]
    format: String,
}
fn json_format() -> String {
    "json".into()
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Filter {
        field: String,
        contains: String,
    },
    Dedupe {
        by: String,
    },
    ExtractRegex {
        source: String,
        pattern: String,
        target: String,
    },
    Project {
        fields: Vec<String>,
    },
    GroupBy {
        field: String,
    },
}
pub fn safe_regex(pattern: &str) -> Result<regex::Regex, String> {
    if pattern.len() > 1024 {
        return Err("regex exceeds 1024 bytes".into());
    }
    regex::RegexBuilder::new(pattern)
        .size_limit(1024 * 1024)
        .dfa_size_limit(1024 * 1024)
        .nest_limit(32)
        .build()
        .map_err(|e| e.to_string())
}
fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => String::new(),
    }
}
pub fn pipeline(
    mut rows: Vec<Map<String, Value>>,
    operations: Vec<Operation>,
    format: &str,
) -> Result<Value, String> {
    if rows.len() > MAX_LIMIT || operations.len() > 32 {
        return Err("transform capacity exceeded".into());
    }
    if !["json", "jsonl", "csv", "markdown"].contains(&format) {
        return Err("unsupported export format".into());
    }
    let matched = rows.len();
    let mut columns = None;
    for op in operations {
        match op {
            Operation::Filter { field, contains } => {
                rows.retain(|r| text(r.get(&field)).contains(&contains))
            }
            Operation::Dedupe { by } => {
                let mut seen = BTreeSet::new();
                rows.retain(|r| seen.insert(text(r.get(&by))));
            }
            Operation::ExtractRegex {
                source,
                pattern,
                target,
            } => {
                if target.len() > 128 {
                    return Err("target field too long".into());
                }
                let re = safe_regex(&pattern)?;
                for row in &mut rows {
                    let input = text(row.get(&source));
                    let value = re
                        .captures(&input)
                        .and_then(|c| c.get(1).or_else(|| c.get(0)))
                        .map(|m| m.as_str().to_string())
                        .unwrap_or_default();
                    row.insert(target.clone(), Value::String(value));
                }
            }
            Operation::Project { fields } => {
                if fields.len() > 64 || fields.iter().any(|f| f.len() > 128) {
                    return Err("projection exceeds bounds".into());
                }
                for row in &mut rows {
                    *row = fields
                        .iter()
                        .map(|k| (k.clone(), row.get(k).cloned().unwrap_or(Value::Null)))
                        .collect();
                }
                columns = Some(fields);
            }
            Operation::GroupBy { field } => {
                let mut groups = BTreeMap::<String, (Value, usize)>::new();
                for r in rows {
                    let v = r.get(&field).cloned().unwrap_or(Value::Null);
                    let e = groups.entry(v.to_string()).or_insert((v, 0));
                    e.1 += 1;
                }
                rows = groups
                    .into_values()
                    .map(|(v, n)| {
                        [(field.clone(), v), ("count".into(), json!(n))]
                            .into_iter()
                            .collect()
                    })
                    .collect();
                columns = Some(vec![field, "count".into()]);
            }
        }
    }
    let columns = columns.unwrap_or_else(|| {
        rows.iter()
            .flat_map(|r| r.keys().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    });
    let exported = match format {
        "json" => serde_json::to_string(&rows).map_err(|e| e.to_string())?,
        "jsonl" => rows
            .iter()
            .map(|r| serde_json::to_string(r).unwrap() + "\n")
            .collect(),
        "csv" => {
            let quote = |s: String| format!("\"{}\"", s.replace('"', "\"\""));
            let mut out = columns
                .iter()
                .cloned()
                .map(&quote)
                .collect::<Vec<_>>()
                .join(",")
                + "\r\n";
            for r in &rows {
                out += &(columns
                    .iter()
                    .map(|k| quote(text(r.get(k))))
                    .collect::<Vec<_>>()
                    .join(",")
                    + "\r\n");
            }
            out
        }
        "markdown" => {
            let escape = |s: String| s.replace('|', "\\|").replace(['\n', '\r'], " ");
            let mut out = format!(
                "| {} |\n| {} |\n",
                columns
                    .iter()
                    .cloned()
                    .map(&escape)
                    .collect::<Vec<_>>()
                    .join(" | "),
                vec!["---"; columns.len()].join(" | ")
            );
            for r in &rows {
                out += &format!(
                    "| {} |\n",
                    columns
                        .iter()
                        .map(|k| escape(text(r.get(k))))
                        .collect::<Vec<_>>()
                        .join(" | ")
                );
            }
            out
        }
        _ => unreachable!(),
    };
    if exported.len() > 16 * 1024 * 1024 {
        return Err("export exceeds 16 MiB".into());
    }
    Ok(
        json!({"matched_pages":matched,"output_rows":rows.len(),"format":format,"columns":columns,"rows":rows,"exported_text":exported}),
    )
}
async fn handle(e: Explorer, req: Request) -> Response {
    if req.body().len() > 128 * 1024 {
        return crate::corpus_explorer::error("request exceeds 128 KiB");
    }
    let t: Transform = match serde_json::from_slice(req.body()) {
        Ok(t) => t,
        Err(e) => return crate::corpus_explorer::error(e),
    };
    let limit = t.source.limit.unwrap_or(200);
    if limit > MAX_LIMIT {
        return crate::corpus_explorer::error("limit exceeds 2000");
    }
    match e.source(t.source, limit).await.and_then(|pages| {
        pipeline(
            pages
                .into_iter()
                .map(|p| {
                    serde_json::to_value(p)
                        .unwrap()
                        .as_object()
                        .unwrap()
                        .clone()
                })
                .collect(),
            t.operations,
            &t.format,
        )
    }) {
        Ok(v) => crate::corpus_explorer::json(StatusCode::OK, &v),
        Err(e) => crate::corpus_explorer::error(e),
    }
}
pub fn router(e: Explorer) -> Router {
    Router::new().route(Method::POST, "/lake/transform", move |req| {
        let e = e.clone();
        async move { handle(e, req).await }
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn operations_and_exports() {
        for format in ["json", "jsonl", "csv", "markdown"] {
            let rows = vec![
                json!({"url":"/climate/a/","title":"climate"}),
                json!({"url":"/climate/a/","title":"climate"}),
                json!({"url":"/other/","title":"other"}),
            ];
            let result = pipeline(
                rows.into_iter()
                    .map(|r| r.as_object().unwrap().clone())
                    .collect(),
                vec![
                    Operation::Filter {
                        field: "title".into(),
                        contains: "climate".into(),
                    },
                    Operation::Dedupe { by: "url".into() },
                    Operation::ExtractRegex {
                        source: "url".into(),
                        pattern: "/([a-z]+)/".into(),
                        target: "section".into(),
                    },
                    Operation::Project {
                        fields: vec!["section".into()],
                    },
                    Operation::GroupBy {
                        field: "section".into(),
                    },
                ],
                format,
            )
            .unwrap();
            assert_eq!(result["output_rows"], 1);
            assert_eq!(result["rows"][0]["section"], "climate");
            assert_eq!(result["rows"][0]["count"], 1);
            assert!(!result["exported_text"].as_str().unwrap().is_empty());
        }
    }
    #[test]
    fn rejects_large_regex() {
        assert!(safe_regex(&"a".repeat(1025)).is_err());
        assert!(safe_regex("(").is_err());
    }
}
