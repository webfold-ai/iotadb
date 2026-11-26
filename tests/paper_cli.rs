//! `iotadb-paper` end to end: the binary compiles a clean draft, and writes nothing when a claim is refused.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("paper-cli-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const DRAFT: &str = r#"{
  "title": "A paper",
  "sections": [
    {"narrative": "We asked whether a closed form could replace a loop. See [@heuer]."},
    {"claim": "C-1"},
    {"limitations": ["One machine. One split."]}
  ],
  "references": [{"key": "heuer", "title": "Psychology of Intelligence Analysis", "authors": ["Heuer"], "year": 1999}]
}"#;

fn claims(status: &str) -> String {
    format!(
        r#"[{{"id": "C-1", "status": "{status}", "evidence": ["evidence/run-7/receipt.json"],
  "metadata": {{
    "claim.confidence": "MODERATE",
    "claim.recheck_triggers": "harness revision changes",
    "claim.approved_wording.technical": "The fold scored 6.16 nats per token on the held-out split.",
    "claim.approved_wording.public": "The method beat the baseline on one held-out test."
  }}}}]"#
    )
}

fn run(dir: &Path, claims_json: &str, extra: &[&str]) -> Output {
    std::fs::write(dir.join("draft.json"), DRAFT).unwrap();
    std::fs::write(dir.join("claims.json"), claims_json).unwrap();
    Command::new(env!("CARGO_BIN_EXE_iotadb-paper"))
        .args([
            "--draft",
            "draft.json",
            "--claims",
            "claims.json",
            "--out",
            "out",
        ])
        .args(extra)
        .current_dir(dir)
        .output()
        .unwrap()
}

#[test]
fn a_clean_draft_compiles_to_markdown_and_bibtex() {
    let dir = scratch("clean");
    let out = run(&dir, &claims("tested"), &[]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let md = std::fs::read_to_string(dir.join("out/paper.md")).unwrap();
    assert!(md.contains("The fold scored 6.16 nats per token"), "{md}");
    assert!(md.contains("[claim C-1; evidence: evidence/run-7/receipt.json]"));
    let bib = std::fs::read_to_string(dir.join("out/references.bib")).unwrap();
    assert!(bib.starts_with("@misc{heuer,"), "{bib}");
}

#[test]
fn the_public_audience_gets_the_public_wording() {
    let dir = scratch("public");
    let out = run(&dir, &claims("established"), &["--audience", "public"]);
    assert!(out.status.success());
    let md = std::fs::read_to_string(dir.join("out/paper.md")).unwrap();
    assert!(
        md.contains("beat the baseline") && !md.contains("6.16"),
        "{md}"
    );
}

#[test]
fn a_refused_claim_exits_1_and_writes_nothing() {
    let dir = scratch("refused");
    let out = run(&dir, &claims("supported"), &[]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("StatusTooLow"), "{err}");
    assert!(
        !dir.join("out").exists(),
        "a refused draft must not leave an output directory"
    );
}

#[test]
fn bad_usage_and_bad_input_exit_2() {
    let dir = scratch("usage");
    let none = Command::new(env!("CARGO_BIN_EXE_iotadb-paper"))
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(none.status.code(), Some(2));
    let bad_status = run(&dir, &claims("certain"), &[]);
    assert_eq!(bad_status.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&bad_status.stderr)
        .contains("not suggested, supported, tested or established"));
    let bad_audience = run(&dir, &claims("tested"), &["--audience", "everyone"]);
    assert_eq!(bad_audience.status.code(), Some(2));
}
