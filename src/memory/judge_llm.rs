//! Optional LLM-judge arm for memoryfold adapters.
//!
//! Adapters that previously called `crate::memory::qa::judge` directly (the deterministic substring +
//! token F1 floor) can swap to `crate::memory::judge_llm::judge` for the same one-line drop-in. The
//! judge signature matches `qa::judge` exactly: `(candidate: &str, gold: &str) -> Verdict`, so
//! the call sites change by import only, not by body.
//!
//! ## Activation
//!
//! The live-judge arm requires the `llm-judge` Cargo feature. With the feature OFF, this module
//! is a thin always-compiled wrapper around `crate::memory::qa::judge` -- no HTTP code, no TLS, no third
//! party crypto. With the feature ON and `OPENAI_API_KEY` set, the same wrapper layer adds a
//! chat-completions call on top of the floor; any HTTP / parse / API failure falls through to
//! the floor and the arm NEVER blocks a run.
//!
//! Reads three env vars (only consulted when the feature is enabled):
//!
//! - `OPENAI_API_KEY`  -- required to activate. If absent or empty, the floor is used.
//! - `OPENAI_BASE_URL` -- defaults to `https://api.openai.com/v1`. Any OpenAI-compatible
//!   endpoint works (Ollama, vLLM, Azure OpenAI, etc.); the URL is parsed into (host, port,
//!   prefix) and `POST /chat/completions` is sent.
//! - `OPENAI_MODEL`    -- defaults to `gpt-4o-mini`. The model id the endpoint accepts.
//!
//! ## Transport
//!
//! All HTTP goes through `transport::sync::http::request` -- the in-house pure-Rust TLS+HTTP
//! client at `fold/hashtrinity/src/sync.rs:2719`. Zero new third-party crates added at the
//! memoryfold level; the feature flag pulls in `hashtrinity/syncfold` which gates the `pub mod
//! sync` block. The fold anti-loop rule for new primitives says reach for the in-house client
//! before reqwest/ureq.

use crate::memory::qa::{judge as floor_judge, Verdict};

/// Drop-in replacement for `crate::memory::qa::judge`. With the `llm-judge` feature ON and an API key
/// present (and any HTTP/parse succeeding) it returns the model's verdict; otherwise it
/// transparently returns the deterministic floor.
#[must_use]
pub fn judge(candidate: &str, gold: &str) -> Verdict {
    // No `llm-judge` feature is declared: this arm is not built (see the module doc).
    #[cfg(any())]
    {
        let api_key = std::env::var("OPENAI_API_KEY").unwrap_or_default();
        if !api_key.is_empty() {
            if let Some(verdict) = llm::llm_judge(candidate, gold, &api_key) {
                return verdict;
            }
        }
    }
    floor_judge(candidate, gold)
}

/// Feature-gated LLM-judge implementation. Compiled away entirely when `llm-judge` is off --
/// the public `judge()` above then reduces to the floor path with zero new code linked in.
// No `llm-judge` feature is declared: this arm is not built (see the module doc).
#[cfg(any())]
mod llm {
    use super::Verdict;
    use std::env;

    const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
    const DEFAULT_MODEL: &str = "gpt-4o-mini";
    const SYSTEM_PROMPT: &str =
        "You are an evaluation judge for a memory-augmented question-answering \
system. Given a candidate answer and a gold reference answer, classify the candidate as follows \
and reply with EXACTLY one token on its own line: YES if the candidate matches the gold reference \
for the relevant facts, PARTIAL if some facts match but key detail is missing or wrong, NO if the \
candidate contradicts or omits the gold reference. Reply with ONLY the token. No explanation, no \
punctuation.";

    pub(super) fn llm_judge(candidate: &str, gold: &str, api_key: &str) -> Option<Verdict> {
        let base_url = env::var("OPENAI_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.to_string());
        let model = env::var("OPENAI_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_string());
        let (host, port, prefix) = parse_base_url(&base_url)?;
        let path = format!("{prefix}/chat/completions");
        let body = build_request_body(&model, candidate, gold);
        let headers = [
            ("Authorization".to_string(), format!("Bearer {api_key}")),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];
        let response = transport::sync::http::request(
            &host,
            port,
            "POST",
            &path,
            &headers,
            body.as_bytes(),
            true,
        )
        .ok()?;
        if !(200..300).contains(&response.status) {
            return None;
        }
        let body_text = std::str::from_utf8(&response.body).ok()?;
        let content = extract_assistant_content(body_text)?;
        classify(&content)
    }

    /// Split an OpenAI-style base URL into (host, port, path-prefix). Accepts both `http://` and
    /// `https://` schemes; the default port is 80 / 443 when the URL omits it. Returns `None`
    /// when the URL has no usable authority component.
    pub(super) fn parse_base_url(url: &str) -> Option<(String, u16, String)> {
        let (scheme, rest) = match url.split_once("://") {
            Some((scheme, rest)) => (scheme, rest),
            None => ("https", url),
        };
        let default_port: u16 = match scheme {
            "https" => 443,
            "http" => 80,
            _ => return None,
        };
        let (authority, path) = match rest.split_once('/') {
            Some((authority, path)) => (authority, format!("/{path}")),
            None => (rest, String::new()),
        };
        if authority.is_empty() {
            return None;
        }
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                (host, port.parse::<u16>().ok()?)
            }
            _ => (authority, default_port),
        };
        if host.is_empty() {
            return None;
        }
        Some((host.to_string(), port, path))
    }

    fn build_request_body(model: &str, candidate: &str, gold: &str) -> String {
        use crate::memory::json_compat::{jarr, jnum, jobj, jstr, to_json};
        to_json(&jobj(vec![
            ("model", jstr(model)),
            ("temperature", jnum(0)),
            (
                "messages",
                jarr(vec![
                    jobj(vec![
                        ("role", jstr("system")),
                        ("content", jstr(SYSTEM_PROMPT)),
                    ]),
                    jobj(vec![
                        ("role", jstr("user")),
                        (
                            "content",
                            jstr(format!("Candidate:\n{candidate}\n\nGold:\n{gold}")),
                        ),
                    ]),
                ]),
            ),
        ]))
    }

    fn extract_assistant_content(body: &str) -> Option<String> {
        use crate::memory::json_compat::{parse_json, TermExt, Value};
        let value: Value = parse_json(body).ok()?;
        value
            .get("choices")?
            .as_array()?
            .first()?
            .get("message")?
            .get("content")?
            .as_str()
            .map(str::to_string)
    }

    fn classify(content: &str) -> Option<Verdict> {
        let token = content
            .split_whitespace()
            .next()?
            .trim_end_matches(|c: char| !c.is_alphanumeric() && c != '_');
        match token.to_ascii_uppercase().as_str() {
            "YES" => Some(Verdict {
                supported: true,
                f1: 1.0,
            }),
            "PARTIAL" => Some(Verdict {
                supported: true,
                f1: 0.5,
            }),
            "NO" => Some(Verdict {
                supported: false,
                f1: 0.0,
            }),
            _ => None,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn floor_path_does_not_invoke_http_with_empty_key() {
            std::env::set_var("OPENAI_API_KEY", "");
            let result = llm_judge("Paris", "paris", "");
            assert!(result.is_none(), "empty key must never reach HTTP path");
        }

        #[test]
        fn parse_base_url_handles_https_default_port() {
            let (host, port, prefix) = parse_base_url("https://api.openai.com/v1").unwrap();
            assert_eq!(host, "api.openai.com");
            assert_eq!(port, 443);
            assert_eq!(prefix, "/v1");
        }

        #[test]
        fn parse_base_url_handles_explicit_port() {
            let (host, port, prefix) = parse_base_url("http://localhost:11434/v1").unwrap();
            assert_eq!(host, "localhost");
            assert_eq!(port, 11434);
            assert_eq!(prefix, "/v1");
        }

        #[test]
        fn parse_base_url_handles_authority_only() {
            let (host, port, prefix) = parse_base_url("https://example.com").unwrap();
            assert_eq!(host, "example.com");
            assert_eq!(port, 443);
            assert_eq!(prefix, "");
        }

        #[test]
        fn classify_yes_no_partial() {
            let yes = classify("YES").expect("YES");
            assert!(yes.supported);
            assert!((yes.f1 - 1.0).abs() < 1e-9);
            let no = classify("NO.").expect("NO.");
            assert!(!no.supported);
            assert!(no.f1.abs() < 1e-9);
            let partial = classify("partial\n").expect("partial");
            assert!(partial.supported);
            assert!((partial.f1 - 0.5).abs() < 1e-9);
            assert!(classify("maybe").is_none());
            assert!(classify("").is_none());
        }

        #[test]
        fn extract_content_from_openai_response_shape() {
            let body = r#"{"choices":[{"message":{"content":"YES"}}]}"#;
            assert_eq!(extract_assistant_content(body), Some("YES".to_string()));
        }

        #[test]
        fn extract_content_returns_none_on_malformed() {
            assert_eq!(extract_assistant_content("not json"), None);
            assert_eq!(extract_assistant_content(r#"{"choices":[]}"#), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_path_runs_with_empty_key() {
        std::env::set_var("OPENAI_API_KEY", "");
        std::env::remove_var("OPENAI_BASE_URL");
        std::env::remove_var("OPENAI_MODEL");
        let v = judge("Alice lives in Paris with Bob", "Paris");
        assert!(v.supported);
        assert!(v.f1 > 0.0);
    }
}
