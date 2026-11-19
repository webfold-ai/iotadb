//! `sangdb-bench-eval` — end-to-end correctness regressions.
//! Reads JSON spec files under `eval/` and runs the corresponding scenario
//! against a live biota-sheets server, producing a manifest + passing/
//! failing summary. Used by `scripts/run-evals.sh`.

#![forbid(unsafe_code)]

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// `eval/<scenario>.json` — the input spec.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalSpec {
    pub name: String,
    pub description: String,
    pub base_url: String,
    pub steps: Vec<EvalStep>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalStep {
    pub label: String,
    /// POST /... endpoint to call. The body is the value of `value`.
    pub endpoint: String,
    pub query: String,
    pub value: Option<String>,
    /// Optional body-form fields for endpoints that read the body.
    pub body: Option<String>,
    pub expect_status: u16,
    /// Free-text property the response body should satisfy — e.g.
    /// "winning_episode matches server-A:100".
    pub expect_body_contains: Option<String>,
    pub crdt_property_check: Option<CrdtCheck>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CrdtCheck {
    /// Number of competing entries to insert.
    pub competing_n: usize,
    /// Number of random orderings to test.
    pub runs: usize,
}

/// Read an EvalSpec from disk.
pub fn read_spec(path: &Path) -> Result<EvalSpec> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read spec {}", path.display()))?;
    let spec: EvalSpec = serde_json::from_str(&raw)
        .with_context(|| format!("parse spec {}", path.display()))?;
    Ok(spec)
}

/// Drive an EvalSpec step by step. Returns true iff every step's
/// assertion (status, body, or CRDT) holds.
pub fn run_spec(spec: &EvalSpec) -> Result<EvalReport> {
    use sangdb_bench_crdt::property_test_runs;
    let mut pass = Vec::new();
    let mut fail = Vec::new();
    for step in &spec.steps {
        // Network call
        let url = format!("{}{}", spec.base_url, step.endpoint);
        let mut req = if step.endpoint.contains("?") {
            // multiple endpoints; just append the query
            format!("{}{}", spec.base_url, step.endpoint)
        } else {
            format!("{}?{}", url, step.query)
        };
        // Split query/body for body=... endpoints
        let body = step.body.clone()
            .or_else(|| step.value.clone()).unwrap_or_default();
        let result = ureq_post(&mut req, &step.query, &body);
        match result {
            Ok((status, body_text)) if status == step.expect_status => {
                if let Some(needle) = &step.expect_body_contains {
                    if !body_text.contains(needle.as_str()) {
                        fail.push((step.label.clone(),
                                  format!("body missing {needle:?}; got: {body_text}")));
                        continue;
                    }
                }
                if let Some(check) = &step.crdt_property_check {
                    let (held, total) = property_test_runs(check.competing_n, check.runs);
                    if held != total {
                        fail.push((step.label.clone(),
                                  format!("CRDT property: {held}/{total} held")));
                        continue;
                    }
                }
                pass.push(step.label.clone());
            }
            Ok((status, body_text)) => {
                fail.push((step.label.clone(),
                          format!("status {status} (expected {}) — body: {body_text}",
                                  step.expect_status)));
            }
            Err(e) => {
                fail.push((step.label.clone(),
                          format!("network error: {e}")));
            }
        }
    }
    Ok(EvalReport {
        spec_name: spec.name.clone(),
        n_pass: pass.len(),
        n_fail: fail.len(),
        failed_steps: fail,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EvalReport {
    pub spec_name: String,
    pub n_pass: usize,
    pub n_fail: usize,
    pub failed_steps: Vec<(String, String)>,
}

fn ureq_post(url: &mut String, query: &str, body: &str)
    -> std::io::Result<(u16, String)>
{
    if !query.is_empty() {
        // Re-build the URL so query appears in expected order.
        if url.contains('?') {
            // already has one from the spec; do nothing.
        } else {
            url.push('?');
            url.push_str(query);
        }
    }
    let mut stream = std::net::TcpStream::connect(
        url.trim_start_matches("http://").splitn(2, '/').next()
           .map(|h| (h.to_string(), 80u16))
           .unwrap_or_else(|| ("127.0.0.1".to_string(), 80u16))
    )?;
    use std::io::Write;
    let path = url.splitn(2, '/').nth(1).map(|p| format!("/{p}")).unwrap_or_else(|| "/".to_string());
    let mut req = String::new();
    req.push_str(if body.is_empty() { "GET" } else { "POST" });
    req.push(' ');
    req.push_str(&path);
    req.push_str(" HTTP/1.1\r\nHost: localhost\r\n");
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("Connection: close\r\n\r\n");
    if !body.is_empty() {
        req.push_str(body);
    }
    stream.write_all(req.as_bytes())?;
    // Read response
    use std::io::Read;
    let mut resp = String::new();
    stream.read_to_string(&mut resp)?;
    let mut parts = resp.splitn(2, "\r\n\r\n");
    let head = parts.next().unwrap_or("");
    let body = parts.next().unwrap_or("").to_string();
    let status_line = head.lines().next().unwrap_or("");
    let status: u16 = status_line.split_whitespace().nth(1)
        .and_then(|x| x.parse().ok()).unwrap_or(0);
    Ok((status, body))
}
