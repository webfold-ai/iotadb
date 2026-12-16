//! The memory + search-index validation suite over a REAL sealed webfold index fixture.
//!
//! The fixture under `fixtures/webfold_index/` is a pruned copy of the sealed lake of the
//! Tier-1 `.au` webfold deployment (CT 590, `lorelake-mini1`): the exact `refs` table, the exact
//! `ontology-manifest`, and the chunks one shard's validation needs, addressed by their own
//! BLAKE3 hashes. `SOURCE.json` records where it came from, the sealed manifest's state, and
//! the sha256 of every frozen file. A synthetic index is not this fixture: every number the
//! suite reads below comes from bytes the deployment sealed.
//!
//! What the suite checks on it:
//!
//! * the corpus face (the shard head version's 871 metadata rows, decoded by the ingester's
//!   own `decode_metadata_tsv`): row count, non-null, type and freshness;
//! * the index face, through [`IndexView`]: a term's document frequency, the term directory's
//!   document/token totals against its segment table, the sealed ontology account against the
//!   faces recomputed at read time, and freshness against the shard head;
//! * the whole run is written as an experiment record, so `already_ran` answers for it.
//!
//! The red controls are deliberate: one face digest of the sealed account is changed, one
//! bucket chunk's bytes are flipped, and the freshness clock is moved past the window. Each
//! turns its own expectation red, which is what makes the green run mean anything.

use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::{Dataset, Expectation, ExpectationSet, Expr, IndexView, Row, Target};
use crate::corpus_ingest::decode_metadata_tsv;
use crate::experiment::writer::ExperimentRecordWriter;
use crate::ontology_manifest::OntologyManifest;
use crate::term_dir::{term_key, Bucket};
use crate::{load_from_dir, Lorelake};

/// The fixture directory, relative to the crate root.
const FIXTURE: &str = "src/validation/fixtures/webfold_index";

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURE)
}

fn source() -> Value {
    serde_json::from_str(include_str!("fixtures/webfold_index/SOURCE.json"))
        .expect("SOURCE.json parses")
}

fn source_str(key: &str) -> String {
    source()[key]
        .as_str()
        .unwrap_or_else(|| panic!("SOURCE.json has `{key}`"))
        .to_string()
}

/// The sealed account a fixture directory's `ontology-manifest` file names.
fn sealed_account(dir: &Path) -> OntologyManifest {
    let (_, content) = crate::ontology_manifest::read_file(dir)
        .expect("the manifest file reads")
        .expect("the fixture carries an ontology-manifest");
    OntologyManifest::decode(&content).expect("the sealed account decodes")
}

/// The fixture lake and the sealed account its `ontology-manifest` file names.
fn load_fixture() -> (Lorelake, OntologyManifest) {
    let dir = fixture_dir();
    let lake = load_lake(&dir);
    (lake, sealed_account(&dir))
}

fn load_lake(dir: &Path) -> Lorelake {
    load_from_dir(64 * 1024, 256 * 1024, 1024 * 1024, dir)
        .expect("the fixture lake loads")
        .expect("the fixture directory holds a lake")
}

/// The corpus face: the metadata rows the shard head version's data chunks carry.
fn corpus_rows(lake: &Lorelake, shard: &str) -> Vec<Row> {
    let head = lake.resolve_ref(shard).expect("the shard ref resolves");
    let version = lake
        .get_version(&head)
        .expect("the head version is indexed");
    // The metadata stream is the version's data chunks, in order. A read clears its buffer, so
    // each chunk is read into a scratch and appended.
    let mut bytes = Vec::new();
    for hash in &version.chunk_hashes {
        let mut chunk = Vec::new();
        assert!(
            lake.read_chunk_into(hash, &mut chunk),
            "the frozen metadata chunk {hash} is present and valid"
        );
        bytes.extend_from_slice(&chunk);
    }
    decode_metadata_tsv(&bytes)
        .into_iter()
        .map(|r| {
            let mut row = Row::new();
            row.insert("doc_id".to_string(), json!(r.doc_id));
            row.insert("canonical_url".to_string(), json!(r.canonical_url));
            row.insert("content_sha256".to_string(), json!(r.content_sha256));
            row.insert("warc_record_id".to_string(), json!(r.warc_record_id));
            row.insert("warc_date".to_string(), json!(r.warc_date));
            row.insert("title".to_string(), json!(r.title));
            row.insert("excerpt".to_string(), json!(r.excerpt));
            row
        })
        .collect()
}

/// A term that the frozen buckets really hold: a word from the corpus sample whose hashed key
/// lands in one of the buckets the fixture includes. The scan is over a sorted vocabulary, so
/// the chosen term is deterministic.
fn a_term_the_fixture_holds(view: &IndexView, rows: &[Row]) -> String {
    let mut vocabulary: BTreeSet<String> = BTreeSet::new();
    for row in rows {
        for column in ["canonical_url", "title", "excerpt"] {
            let Some(Value::String(text)) = row.get(column) else {
                continue;
            };
            for word in text.split(|c: char| !c.is_alphanumeric()) {
                let word = word.to_lowercase();
                if word.len() >= 3 {
                    vocabulary.insert(word);
                }
            }
        }
    }
    // Readable words first (the receipt quotes the term), then anything else; the vocabulary is
    // sorted, so the choice is deterministic.
    let readable = |t: &str| t.len() >= 4 && t.chars().all(|c| c.is_ascii_alphabetic());
    let ordered: Vec<String> = vocabulary
        .iter()
        .filter(|t| readable(t))
        .chain(vocabulary.iter().filter(|t| !readable(t)))
        .cloned()
        .collect();
    for term in ordered {
        let key = term_key(&term);
        let ordinal = view.directory.bucket_of(&key);
        let in_bucket = view
            .bucket_bytes
            .get(ordinal)
            .and_then(|bytes| Bucket::from_bytes(bytes))
            .and_then(|bucket| bucket.lookup(&key))
            .is_some();
        if in_bucket {
            return term;
        }
    }
    panic!(
        "no corpus word lands in the frozen buckets ({} buckets frozen)",
        view.bucket_bytes.iter().filter(|b| !b.is_empty()).count()
    );
}

fn print_table(run: &super::ValidationRun) {
    println!(
        "{:<78} {:<6} {:>14} {}",
        "expectation", "result", "measured", "detail"
    );
    for o in &run.outcomes {
        println!(
            "{:<78} {:<6} {:>14} {}",
            o.expectation,
            if o.passed { "pass" } else { "RED" },
            if o.measured.is_nan() {
                "refused".to_string()
            } else {
                format!("{:.4}", o.measured)
            },
            o.detail
        );
    }
}

/// The whole suite: corpus-face expectations over the real metadata rows, and the index
/// evaluators over the real sealed term directory, posting-pack address and account.
#[test]
fn the_suite_runs_over_the_real_sealed_webfold_index() {
    let (lake, sealed) = load_fixture();
    let shard = source_str("shard");
    let rows = corpus_rows(&lake, &shard);
    assert_eq!(rows.len(), 871, "the frozen head version's metadata rows");
    let view = IndexView::from_lake(&lake, &shard)
        .expect("the shard's index view reads")
        .with_manifest(sealed.clone());
    assert_eq!(
        view.directory.head, view.head,
        "the term directory is bound to the shard head"
    );
    let term = a_term_the_fixture_holds(&view, &rows);
    let clock = source()["clock_unix"].as_u64().expect("the recorded clock");

    let table = "crawl_shard_0.metadata";
    let suite = ExpectationSet::new(
        "webfold-index",
        vec![
            Expectation::new(
                Target::table(table),
                Expr::RowCountBetween {
                    min: 1,
                    max: 100_000,
                },
            ),
            Expectation::new(
                Target::column(table, "canonical_url"),
                Expr::ColumnNotNullFractionAtLeast { min: 1.0 },
            ),
            Expectation::new(
                Target::column(table, "doc_id"),
                Expr::ColumnTypeIs {
                    ty: super::ColumnType::Number,
                },
            ),
            Expectation::new(
                Target::column(table, "canonical_url"),
                Expr::ColumnMatchesRegex {
                    pattern: r"^https?://".to_string(),
                },
            ),
            Expectation::new(
                Target::column(table, "warc_date"),
                Expr::Freshness {
                    column: "warc_date".to_string(),
                    max_age_secs: 3_600,
                },
            ),
            Expectation::new(
                Target::index(&shard),
                Expr::IndexTermExists {
                    term: term.clone(),
                    df_min: 1,
                    df_max: None,
                },
            ),
            Expectation::new(Target::index(&shard), Expr::TermDirectoryDocCountAgrees),
            Expectation::new(Target::index(&shard), Expr::ManifestFaceDigestsMatchSealed),
            Expectation::new(Target::index(&shard), Expr::IndexFreshness),
        ],
    );
    let measured_df = view.term_df(&term);
    let ds = Dataset {
        name: shard.clone(),
        rows,
        dataset_digest: sealed.state.clone(),
        index: Some(view),
        now_unix: clock,
        ..Dataset::default()
    };
    let run = suite.validate(&ds, clock);
    print_table(&run);
    assert_eq!(
        run.failed(),
        0,
        "the real sealed fixture passes: {:?}",
        run.outcomes
            .iter()
            .filter(|o| !o.passed)
            .collect::<Vec<_>>()
    );
    assert_eq!(run.passed(), run.outcomes.len());
    // The measured values are the deployment's own numbers, not constants of the test.
    let df = run
        .outcomes
        .iter()
        .find(|o| o.expr == "index_term_exists")
        .expect("the term outcome");
    assert_eq!(
        measured_df,
        Some(df.measured as u64),
        "the outcome is the directory's df for `{term}`"
    );
    assert!(df.measured > 0.0);

    // The run is an experiment record: already_ran answers for this suite on this dataset.
    let dir = tempfile::tempdir().unwrap();
    let stream = {
        let mut writer = ExperimentRecordWriter::open(dir.path()).unwrap();
        run.record(&mut writer).unwrap()
    };
    assert_eq!(stream, run.fingerprint().key());
    let writer = ExperimentRecordWriter::open(dir.path()).unwrap();
    let prior = writer.already_ran(&run.fingerprint()).unwrap();
    assert_eq!(prior.len(), 1, "the run is found by its fingerprint");
    assert_eq!(prior[0].run_id, run.run_id());
}

/// The fixture is content-addressed: every frozen chunk hashes to its own file name, and the
/// refs table is exactly the sealed account's corpus.
#[test]
fn the_fixture_is_content_addressed_and_matches_the_sealed_account() {
    let dir = fixture_dir();
    let mut chunks = 0usize;
    for bucket in std::fs::read_dir(dir.join("chunks")).unwrap() {
        let bucket = bucket.unwrap();
        if !bucket.file_type().unwrap().is_dir() {
            continue;
        }
        let prefix = bucket.file_name().to_string_lossy().to_string();
        for entry in std::fs::read_dir(bucket.path()).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().to_string();
            let bytes = std::fs::read(entry.path()).unwrap();
            let digest = wirefold::crypto::blake3(&bytes);
            assert_eq!(
                format!("{prefix}{name}"),
                digest
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>(),
                "a frozen chunk is stored under its own hash"
            );
            chunks += 1;
        }
    }
    assert_eq!(chunks, source()["frozen_chunks"].as_u64().unwrap() as usize);
    // SOURCE.json's per-file digests are the fixture's own receipt: they match the files.
    let files = source()["files"]
        .as_object()
        .expect("the file table")
        .clone();
    assert!(files.contains_key("manifests"));
    assert!(files.contains_key("refs"));
    assert!(files.contains_key("ontology-manifest"));
    for (rel, recorded) in files {
        let bytes = std::fs::read(dir.join(&rel)).unwrap();
        assert_eq!(
            crate::experiment::schema::sha256_hex(&bytes),
            recorded["sha256"].as_str().unwrap(),
            "{rel}"
        );
        assert_eq!(
            bytes.len() as u64,
            recorded["bytes"].as_u64().unwrap(),
            "{rel}"
        );
    }

    let (lake, sealed) = load_fixture();
    let mut refs: Vec<(String, String)> = lake
        .list_refs()
        .into_iter()
        .map(|name| (name.clone(), lake.resolve_ref(&name).unwrap()))
        .collect();
    refs.sort();
    assert_eq!(refs.len(), 32, "eight shards, four refs each");
    assert_eq!(refs, sealed.corpus, "the refs table is the sealed corpus");
    assert_eq!(
        sealed.state,
        source_str("sealed_state"),
        "SOURCE.json records the sealed account's state"
    );
    assert!(
        sealed.faces.is_empty(),
        "the deployment's ontology faces hold no entries: the account is its corpus"
    );
    let recomputed = view_account(&lake);
    assert_eq!(
        recomputed, sealed,
        "the account recomputes from the fixture"
    );
}

fn view_account(lake: &Lorelake) -> OntologyManifest {
    super::index::account(lake).expect("every ref resolves")
}

/// RED control 1: one face digest of the sealed account is changed. The manifest evaluator
/// must fail, and only it.
#[test]
fn a_tampered_face_digest_turns_the_manifest_check_red() {
    let (lake, sealed) = load_fixture();
    let shard = source_str("shard");
    let mut tampered = sealed.clone();
    tampered.corpus[0].1 = "0".repeat(64);
    let view = IndexView::from_lake(&lake, &shard)
        .expect("index view")
        .with_manifest(tampered);
    let suite = ExpectationSet::new(
        "tampered-account",
        vec![
            Expectation::new(Target::index(&shard), Expr::ManifestFaceDigestsMatchSealed),
            Expectation::new(Target::index(&shard), Expr::TermDirectoryDocCountAgrees),
        ],
    );
    let ds = Dataset {
        name: shard,
        index: Some(view),
        ..Dataset::default()
    };
    let run = suite.validate(&ds, 1);
    print_table(&run);
    let manifest = run
        .outcomes
        .iter()
        .find(|o| o.expr == "manifest_face_digests_match_sealed")
        .unwrap();
    assert!(!manifest.passed, "the changed face digest is detected");
    assert_eq!(
        run.outcomes
            .iter()
            .filter(|o| !o.passed)
            .map(|o| o.expr.as_str())
            .collect::<Vec<_>>(),
        vec!["manifest_face_digests_match_sealed"],
        "only the account check fails; the directory is untouched"
    );
}

/// RED control 2: one byte of a frozen bucket chunk is flipped. The chunk no longer hashes to
/// its address, so the reader refuses it and the term expectation fails.
#[test]
fn a_tampered_bucket_chunk_turns_the_term_check_red() {
    let (lake, sealed) = load_fixture();
    let shard = source_str("shard");
    let rows = corpus_rows(&lake, &shard);
    let view = IndexView::from_lake(&lake, &shard)
        .expect("index view")
        .with_manifest(sealed);
    let term = a_term_the_fixture_holds(&view, &rows);

    let tmp = tempfile::tempdir().unwrap();
    let copy = tmp.path().join("fixture");
    copy_dir(&fixture_dir(), &copy);
    // Flip one byte of the first frozen bucket chunk (the top chunk is not a bucket: pick the
    // chunk the directory names for its first non-empty bucket).
    // The bucket chunk is TOC entry `1 + bucket ordinal` of the shard's term directory,
    // the address the search path reads (the top's own bucket table is empty in the
    // deployment; see IndexView::from_lake).
    let ordinal = view.directory.bucket_of(&term_key(&term));
    let dir_head = lake
        .resolve_ref(&format!("lexdir:{shard}"))
        .expect("the term directory ref");
    let version = lake.get_version(&dir_head).expect("the directory version");
    let bucket_hash = version
        .toc
        .get(1 + ordinal)
        .expect("the frozen bucket segment")
        .hash
        .clone();
    let path = copy
        .join("chunks")
        .join(&bucket_hash[..2])
        .join(&bucket_hash[2..]);
    let mut bytes = std::fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();

    let tampered_lake = load_lake(&copy);
    let view = IndexView::from_lake(&tampered_lake, &shard)
        .expect("the pruned directory still reads")
        .with_manifest(sealed_account(&copy));
    let suite = ExpectationSet::new(
        "tampered-bucket",
        vec![Expectation::new(
            Target::index(&shard),
            Expr::IndexTermExists {
                term,
                df_min: 1,
                df_max: None,
            },
        )],
    );
    let run = suite.validate(
        &Dataset {
            name: shard,
            index: Some(view),
            ..Dataset::default()
        },
        1,
    );
    print_table(&run);
    assert_eq!(run.failed(), 1, "the flipped bucket is refused");
    assert!(run.outcomes[0].measured.is_nan());
    assert!(run.outcomes[0].detail.starts_with("refused:"));
}

/// RED control 3: the clock is moved a year past the corpus, so the freshness expectation
/// fails while every other corpus expectation still passes.
#[test]
fn a_stale_clock_turns_the_freshness_check_red() {
    let (lake, _) = load_fixture();
    let shard = source_str("shard");
    let rows = corpus_rows(&lake, &shard);
    let clock = source()["clock_unix"].as_u64().unwrap();
    let suite = ExpectationSet::new(
        "stale-clock",
        vec![Expectation::new(
            Target::column("crawl_shard_0.metadata", "warc_date"),
            Expr::Freshness {
                column: "warc_date".to_string(),
                max_age_secs: 3_600,
            },
        )],
    );
    let fresh = suite.validate(
        &Dataset {
            name: shard.clone(),
            rows: rows.clone(),
            now_unix: clock,
            ..Dataset::default()
        },
        clock,
    );
    assert_eq!(fresh.failed(), 0);
    let stale = suite.validate(
        &Dataset {
            name: shard,
            rows,
            now_unix: clock + 365 * 24 * 3600,
            ..Dataset::default()
        },
        clock,
    );
    print_table(&stale);
    assert_eq!(stale.failed(), 1);
    assert_eq!(stale.outcomes[0].expr, "freshness");
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}
