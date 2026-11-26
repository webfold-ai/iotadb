//! `iotadb-paper`: compile a paper draft from claims, refusing any claim a reader could not check.
//!
//! A thin command over `iotadb::memory::paper::compile` (WF-RD-001 section 16.4). Any agent can call it
//! from a shell; it holds no policy of its own.
//!
//! ```text
//! iotadb-paper --draft draft.json --claims claims.json --audience technical --out out/
//! ```
//!
//! `draft.json` is a `Draft` (title, sections, references). `claims.json` is an array of
//! `{"id": "C-1", "status": "tested", "metadata": {"claim.confidence": "MODERATE", ...}, "evidence": ["..."]}`,
//! the latest record of each claim chain. On success it writes `out/paper.md` and, when the draft has
//! references, `out/references.bib`, prints warnings to stderr and exits 0. When anything is refused it prints
//! each refusal to stderr, writes **nothing** and exits 1. A usage or input error exits 2.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use iotadb::memory::claims::Status;
use iotadb::memory::paper::{compile, Audience, ClaimRecord, Draft};

#[derive(serde::Deserialize)]
struct ClaimIn {
    id: String,
    status: String,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    #[serde(default)]
    evidence: Vec<String>,
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("iotadb-paper: {msg}");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(draft), Some(claims), Some(out)) = (
        arg(&args, "--draft"),
        arg(&args, "--claims"),
        arg(&args, "--out"),
    ) else {
        return fail(
            "usage: iotadb-paper --draft <draft.json> --claims <claims.json> [--audience technical|public] --out <dir>",
        );
    };
    let audience = match arg(&args, "--audience").as_deref() {
        None | Some("technical") => Audience::Technical,
        Some("public") => Audience::Public,
        Some(other) => {
            return fail(&format!(
                "--audience must be technical or public, not {other:?}"
            ))
        }
    };

    let draft: Draft = match std::fs::read_to_string(&draft)
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
    {
        Ok(d) => d,
        Err(e) => return fail(&format!("cannot read the draft {draft}: {e}")),
    };
    let claims_in: Vec<ClaimIn> = match std::fs::read_to_string(&claims)
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str(&s).map_err(|e| e.to_string()))
    {
        Ok(c) => c,
        Err(e) => return fail(&format!("cannot read the claims {claims}: {e}")),
    };
    let mut records = Vec::with_capacity(claims_in.len());
    for c in claims_in {
        let Some(status) = Status::parse(&c.status) else {
            return fail(&format!(
                "claim {}: status {:?} is not suggested, supported, tested or established",
                c.id, c.status
            ));
        };
        records.push(ClaimRecord {
            id: c.id,
            status,
            metadata: c.metadata.into_iter().collect(),
            evidence: c.evidence,
        });
    }

    match compile(&draft, &records, audience) {
        Err(refusals) => {
            for r in &refusals {
                eprintln!("refused: {r:?}");
            }
            eprintln!(
                "iotadb-paper: {} refusal(s); nothing written",
                refusals.len()
            );
            ExitCode::from(1)
        }
        Ok(done) => {
            let dir = PathBuf::from(out);
            if let Err(e) = std::fs::create_dir_all(&dir) {
                return fail(&format!("cannot create {}: {e}", dir.display()));
            }
            if let Err(e) = std::fs::write(dir.join("paper.md"), &done.markdown) {
                return fail(&format!("cannot write paper.md: {e}"));
            }
            if !done.bibtex.is_empty() {
                if let Err(e) = std::fs::write(dir.join("references.bib"), &done.bibtex) {
                    return fail(&format!("cannot write references.bib: {e}"));
                }
            }
            for w in &done.warnings {
                eprintln!("warning: {w}");
            }
            println!(
                "wrote {} ({} claim(s) rendered)",
                dir.join("paper.md").display(),
                done.claims_used.len()
            );
            ExitCode::SUCCESS
        }
    }
}
