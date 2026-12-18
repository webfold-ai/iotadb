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

// ---------------------------------------------------------------------------
// --store: the claims come from the memory journal
// ---------------------------------------------------------------------------

use iotadb::memory::claims::{keys, Evidence};
use iotadb::memory::claims_published::keys as pkeys;
use iotadb::memory::journal::{Journal, JournalEvent, KvlogJournal, RecordDecision, KVLOG_COLL};

const STORE_DRAFT_FMT: &str = r#"{"title": "A paper", "sections": [{"narrative": "We asked."}, {"claim": "ROOT"}, {"limitations": ["One machine."]}]}"#;

fn md(
    root: usize,
    prev: Option<usize>,
    log: &[Evidence],
    extra: &[(&str, &str)],
) -> Vec<(String, String)> {
    let mut m = vec![
        (keys::ROOT.to_string(), root.to_string()),
        (keys::SUBJECT.to_string(), "fold".into()),
        (keys::RELATION.to_string(), "beats".into()),
        (keys::OBJECT.to_string(), "baseline".into()),
        (keys::VALID_TIME.to_string(), "2026".into()),
        (
            keys::LOG.to_string(),
            log.iter().map(|e| e.encode()).collect::<Vec<_>>().join(";"),
        ),
    ];
    if let Some(p) = prev {
        m.push((keys::PREV.to_string(), p.to_string()));
    }
    m.extend(
        extra
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string())),
    );
    m
}

/// One step after creation: the evidence entries and extra metadata pairs.
type ClaimStep<'a> = (Vec<Evidence>, Vec<(&'a str, &'a str)>);

/// Writes a claim chain to a real journal and returns the claim id. `steps` are (log, extra metadata) after creation.
fn write_claim(dir: &Path, steps: &[ClaimStep<'_>]) -> usize {
    let mut j = KvlogJournal::open(dir, KVLOG_COLL).unwrap();
    let append = |j: &mut KvlogJournal, decision, metadata| {
        let (_, id) = j
            .append(JournalEvent::Record {
                id: 0,
                decision,
                text: "fold beats baseline".into(),
                scope: "claims".into(),
                source: None,
                session: 0,
                metadata,
                access: iotadb::memory::access::Access::default(),
            })
            .unwrap();
        id
    };
    // A fresh journal assigns id 0 to its first record, and the creation record names itself as the root.
    let root = append(&mut j, RecordDecision::Add, md(0, None, &[], &[]));
    assert_eq!(root, 0, "a fresh journal assigns id 0 to the first record");
    let mut prev = root;
    for (log, extra) in steps {
        prev = append(
            &mut j,
            RecordDecision::Supersede { supersedes: prev },
            md(root, Some(prev), log, extra),
        );
    }
    root
}

const SRC: Evidence = Evidence::Source { in_context: true };
const RUN: Evidence = Evidence::Run {
    baseline: true,
    controls: true,
};

fn publication() -> Vec<(&'static str, &'static str)> {
    vec![
        (pkeys::CONFIDENCE, "MODERATE"),
        (pkeys::RECHECK_TRIGGERS, "harness revision changes"),
        (
            pkeys::WORDING_TECHNICAL,
            "The fold scored 6.16 nats per token on the held-out split.",
        ),
        (
            pkeys::WORDING_PUBLIC,
            "The method beat the baseline on one held-out test.",
        ),
    ]
}

fn run_store(dir: &Path, store: &Path, claim: usize) -> Output {
    std::fs::write(
        dir.join("draft.json"),
        STORE_DRAFT_FMT.replace("ROOT", &claim.to_string()),
    )
    .unwrap();
    Command::new(env!("CARGO_BIN_EXE_iotadb-paper"))
        .args(["--draft", "draft.json", "--store"])
        .arg(store)
        .args(["--out", "out"])
        .current_dir(dir)
        .output()
        .unwrap()
}

#[test]
fn the_store_feeds_the_compiler_and_the_approved_wording_is_what_gets_printed() {
    let dir = scratch("store-ok");
    let store = dir.join("store");
    let id = write_claim(
        &store,
        &[
            (vec![SRC], vec![]),
            (vec![SRC, RUN], vec![("claim.note", "results/run-7.json")]),
            (vec![SRC, RUN], publication()),
        ],
    );
    let out = run_store(&dir, &store, id);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let paper = std::fs::read_to_string(dir.join("out/paper.md")).unwrap();
    assert!(
        paper.contains("The fold scored 6.16 nats per token on the held-out split."),
        "{paper}"
    );
}

#[test]
fn a_store_claim_that_is_unpublished_or_untested_or_withdrawn_is_refused_and_nothing_is_written() {
    // no approval on record
    let dir = scratch("store-unpublished");
    let store = dir.join("store");
    let id = write_claim(&store, &[(vec![SRC], vec![]), (vec![SRC, RUN], vec![])]);
    let out = run_store(&dir, &store, id);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("NoApprovedWording"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!dir.join("out").exists());
    // approved but only supported
    let dir = scratch("store-untested");
    let store = dir.join("store");
    let id = write_claim(&store, &[(vec![SRC], publication())]);
    let out = run_store(&dir, &store, id);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("StatusTooLow"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!dir.join("out").exists());
    // approved, tested, then withdrawn
    let dir = scratch("store-withdrawn");
    let store = dir.join("store");
    let mut withdrawn = publication();
    withdrawn.push((pkeys::WITHDRAWN, "the baseline was mislabelled"));
    let id = write_claim(
        &store,
        &[
            (vec![SRC], vec![]),
            (vec![SRC, RUN], publication()),
            (vec![SRC, RUN], withdrawn),
        ],
    );
    let out = run_store(&dir, &store, id);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Withdrawn"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!dir.join("out").exists());
}

#[test]
fn a_missing_store_or_both_sources_is_an_input_error_not_an_empty_paper() {
    let dir = scratch("store-missing");
    let out = run_store(&dir, &dir.join("no-such-store"), 0);
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !dir.join("no-such-store").exists(),
        "a read must not create a store"
    );
    assert!(!dir.join("out").exists());
    std::fs::write(dir.join("claims.json"), "[]").unwrap();
    let both = Command::new(env!("CARGO_BIN_EXE_iotadb-paper"))
        .args([
            "--draft",
            "draft.json",
            "--claims",
            "claims.json",
            "--store",
            "x",
            "--out",
            "out",
        ])
        .current_dir(&dir)
        .output()
        .unwrap();
    assert_eq!(both.status.code(), Some(2));
}
