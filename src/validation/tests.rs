//! Tests: the profile is order-free, the drift distance is a metric with a pre-registered
//! threshold, a generated proposal catches a real regression, the index suite runs against a
//! real sealed index, and a validation run is queryable as an experiment record.

use serde_json::json;

use super::drift::{profile_diff, DriftVerdict, DRIFT_THRESHOLD};
use super::generate::Proposal;
use super::json_schema::JsonSchema;
use super::profile::TableProfile;
use super::source::{lake_rows, memory_rows};
use super::{
    AnomalyReason, ColumnType, Dataset, Expectation, ExpectationSet, Expr, IndexView, Severity,
    Target, TypeCatalogue, ValidationRun,
};
use crate::corpus_ingest::{
    build_shard_posting_pack, build_shard_term_directory, ingest_records, IngestConfig, RawRecord,
};
use crate::experiment::writer::ExperimentRecordWriter;
use crate::ontology_manifest::OntologyManifest;
use crate::{load_from_dir, seal_to_dir};

fn row(pairs: &[(&str, serde_json::Value)]) -> super::Row {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect()
}

fn docs() -> Vec<RawRecord> {
    vec![
        RawRecord {
            url: "https://bom.gov.au/climate/warning".to_string(),
            warc_record_id: "urn:uuid:warc-bom-1".to_string(),
            warc_date: "2026-11-28T03:00:00Z".to_string(),
            html_or_text: "<html><head><title>BOM Weather Warning</title></head><body><h1>Severe Tropical Cyclone Warning</h1><p>Category 4 tropical cyclone approaching the Queensland coast.</p></body></html>".to_string(),
            is_html: true,
            title: None,
        },
        RawRecord {
            url: "https://csiro.au/oceans/research".to_string(),
            warc_record_id: "urn:uuid:warc-csiro-2".to_string(),
            warc_date: "2026-11-28T03:05:00Z".to_string(),
            html_or_text: "<html><head><title>CSIRO Marine Observations</title></head><body><h1>Ocean Temperature Sensors</h1><p>Coral reef biodiversity monitoring in tropical Queensland waters.</p></body></html>".to_string(),
            is_html: true,
            title: None,
        },
        RawRecord {
            url: "https://unsw.edu.au/quantum/computing".to_string(),
            warc_record_id: "urn:uuid:warc-unsw-3".to_string(),
            warc_date: "2026-11-28T03:10:00Z".to_string(),
            html_or_text: "<html><head><title>UNSW Quantum Lab</title></head><body><h1>Silicon Spin Qubits</h1><p>Scalable error correction architectures for silicon quantum processors, after the cyclone season.</p></body></html>".to_string(),
            is_html: true,
            title: None,
        },
    ]
}

#[test]
fn the_profile_is_order_free_and_merges() {
    let rows: Vec<super::Row> = (0..40)
        .map(|i| {
            row(&[
                ("x", json!(i)),
                (
                    "label",
                    json!(if i % 3 == 0 {
                        "a"
                    } else if i % 3 == 1 {
                        "b"
                    } else {
                        "c"
                    }),
                ),
                (
                    "maybe",
                    if i % 5 == 0 {
                        json!(null)
                    } else {
                        json!(i * 2)
                    },
                ),
            ])
        })
        .collect();
    let one_shot = TableProfile::from_rows("t", &rows, "manifest");

    // Two shards, merged in both orders: the merge is the monoid's, so the digest is the same.
    let left = TableProfile::from_rows("t", &rows[..17], "manifest");
    let right = TableProfile::from_rows("t", &rows[17..], "manifest");
    let ab = left.clone().merge(&right);
    let ba = right.merge(&left);
    assert_eq!(ab.row_count, ba.row_count);
    assert_eq!(ab.row_count, one_shot.row_count);
    assert_eq!(ab.columns.len(), one_shot.columns.len());
    for (name, column) in &one_shot.columns {
        let merged = ab.column(name).expect("every column survives the merge");
        assert_eq!(merged.count, column.count);
        assert_eq!(merged.nulls, column.nulls);
        assert_eq!(
            merged.distinct, column.distinct,
            "distinct is exact and merges by union"
        );
        assert_eq!(merged.min, column.min);
        assert_eq!(merged.max, column.max);
        assert_eq!(merged.types, column.types);
        assert_eq!(ba.column(name).unwrap().distinct, merged.distinct);
        // statfold's moments merge is "commutative up to rounding": the mean agrees to a
        // tolerance, the discrete monoids above agree exactly.
        match (merged.moments.mean(), column.moments.mean()) {
            (Some(a), Some(b)) => assert!((a - b).abs() < 1e-9, "mean `{name}`: {a} vs {b}"),
            (None, None) => {}
            other => panic!("mean `{name}` disagrees: {other:?}"),
        }
        assert_eq!(merged.sketch.count(), column.sketch.count());
    }
}

#[test]
fn the_drift_distance_is_a_metric_with_a_preregistered_threshold() {
    let base: Vec<super::Row> = (0..200)
        .map(|i| row(&[("n", json!(i)), ("s", json!(format!("v{}", i % 5)))]))
        .collect();
    let old = TableProfile::from_rows("t", &base, "old");
    let same = profile_diff(&old, &old);
    assert_eq!(
        same.max_distance(),
        0.0,
        "a profile has no distance from itself"
    );
    assert_eq!(same.verdict, DriftVerdict::Stable);
    assert_eq!(same.threshold, DRIFT_THRESHOLD);

    // The same distribution shifted: a numeric column's mass moves.
    let shifted: Vec<super::Row> = (0..200)
        .map(|i| row(&[("n", json!(i + 1000)), ("s", json!(format!("v{}", i % 5)))]))
        .collect();
    let new = TableProfile::from_rows("t", &shifted, "new");
    let report = profile_diff(&old, &new);
    let n = report.columns.iter().find(|c| c.column == "n").unwrap();
    assert!(
        n.distance > 0.9,
        "a shifted numeric column is far away: {}",
        n.distance
    );
    assert_eq!(report.verdict, DriftVerdict::Drift);
    assert_eq!(report.drifted().len(), 1, "only `n` moved");

    // Symmetry: the distance does not depend on which side is called old.
    let back = profile_diff(&new, &old);
    assert!((back.max_distance() - report.max_distance()).abs() < 1e-12);

    // A column that disappears is a full distance.
    let dropped: Vec<super::Row> = base
        .iter()
        .map(|r| {
            let mut r = r.clone();
            r.remove("s");
            r
        })
        .collect();
    let missing = profile_diff(&old, &TableProfile::from_rows("t", &dropped, "dropped"));
    assert_eq!(
        missing
            .columns
            .iter()
            .find(|c| c.column == "s")
            .unwrap()
            .distance,
        1.0
    );

    // The report is a validation run, and the unchanged-from expectation evaluates it.
    let suite = ExpectationSet::new(
        "drift",
        vec![Expectation::new(
            Target::table("t"),
            Expr::DatasetUnchangedFrom {
                digest: old.manifest_digest.clone(),
                max_distance: DRIFT_THRESHOLD,
            },
        )],
    );
    let stable = suite.validate(
        &Dataset::rows("t", base.clone())
            .with_digest("new")
            .with_baseline(old.clone()),
        1,
    );
    assert_eq!(stable.failed(), 0, "the same data is unchanged");
    let changed = suite.validate(
        &Dataset::rows("t", shifted.clone())
            .with_digest("new2")
            .with_baseline(old.clone()),
        1,
    );
    assert_eq!(changed.failed(), 1, "the shifted data is not");
    let run = report.to_run("t", 1);
    assert_eq!(run.dataset_digest, "new");
    assert_eq!(
        run.config_digest,
        crate::experiment::schema::sha256_hex(b"unchanged from old")
    );
}

#[test]
fn a_generated_proposal_catches_a_real_regression() {
    let rows: Vec<super::Row> = (0..30)
        .map(|i| {
            row(&[
                ("id", json!(i)),
                ("status", json!(if i % 2 == 0 { "open" } else { "closed" })),
                ("score", json!(i as f64 / 3.0)),
            ])
        })
        .collect();
    let profile = TableProfile::from_rows("items", &rows, "manifest-v1");
    let proposal = Proposal::from_profile(&profile);
    assert!(proposal
        .expectations
        .iter()
        .any(|e| matches!(e.expr, Expr::RowCountBetween { .. })));
    assert!(proposal
        .expectations
        .iter()
        .any(|e| matches!(e.expr, Expr::ColumnValuesInSet { .. })));
    let accepted = proposal.accept();
    let face = accepted.manifest_face();
    assert_eq!(face.face, "validation.suite");
    assert!(face.count > 0);
    assert_eq!(face.digest.len(), 64);

    let suite = accepted.to_expectation_set("accepted");
    let clean = suite.validate(
        &Dataset::rows("items", rows.clone()).with_digest("manifest-v1"),
        1,
    );
    assert_eq!(
        clean.failed(),
        0,
        "the proposal must pass on the data it was generated from: {:?}",
        clean
            .outcomes
            .iter()
            .filter(|o| !o.passed)
            .collect::<Vec<_>>()
    );

    // A regression: a null where there was never one, a status outside the accepted set, and
    // enough extra rows to leave the ±10% row-count band.
    let mut changed = rows;
    for i in 0..10 {
        changed.push(row(&[
            ("id", json!(1000 + i)),
            ("status", json!("quarantined")),
        ]));
    }
    let dirty = suite.validate(
        &Dataset::rows("items", changed).with_digest("manifest-v2"),
        2,
    );
    assert!(dirty.failed() > 0, "the accepted set must catch the change");
    let caught: Vec<&str> = dirty
        .outcomes
        .iter()
        .filter(|o| !o.passed)
        .map(|o| o.expr.as_str())
        .collect();
    assert!(
        caught.contains(&"column_values_in_set"),
        "caught: {caught:?}"
    );
    assert!(caught.contains(&"row_count_between"), "caught: {caught:?}");
}

#[test]
fn the_index_suite_runs_against_a_real_sealed_index() {
    let config = IngestConfig {
        tld: Some(".au".to_string()),
        host_allowlist: None,
        n_shards: 2,
        shard_prefix: "crawl_shard".to_string(),
    };
    let mut corpus = ingest_records(docs(), &config);
    assert_eq!(corpus.stats.docs_indexed, 3);
    let tmp = tempfile::tempdir().unwrap();
    for shard in &corpus.shard_refs {
        build_shard_term_directory(&mut corpus.lake, shard).expect("term directory");
        build_shard_posting_pack(&mut corpus.lake, shard, tmp.path()).expect("posting pack");
    }
    // A real seal, then a reload: the validation reads the sealed directory, not the writer's memory.
    let lake_dir = tmp.path().join("lake");
    let report = seal_to_dir(&corpus.lake, &lake_dir).unwrap();
    let sealed =
        OntologyManifest::decode(&report.ontology.expect("a seal writes a manifest").content)
            .unwrap();
    let lake = load_from_dir(64 * 1024, 256 * 1024, 1024 * 1024, &lake_dir)
        .unwrap()
        .expect("reload");

    let shard = corpus.shard_refs.first().unwrap();
    let view = IndexView::from_lake(&lake, shard)
        .expect("index view")
        .with_manifest(sealed.clone());
    assert!(
        view.term_df("cyclone").is_some(),
        "the fixture really indexed the word"
    );
    assert!(view.missing_segments() == 0);
    assert_eq!(view.bad_bucket_ordinals(), 0);
    assert!(
        view.is_fresh(),
        "directory and posting pack are bound to the head"
    );

    let suite = ExpectationSet::new(
        "index",
        vec![
            Expectation::new(
                Target::index(shard),
                Expr::IndexTermExists {
                    term: "cyclone".to_string(),
                    df_min: 1,
                    df_max: None,
                },
            ),
            Expectation::new(Target::index(shard), Expr::TermDirectoryDocCountAgrees),
            Expectation::new(Target::index(shard), Expr::PostingCompleteness),
            Expectation::new(Target::index(shard), Expr::ManifestFaceDigestsMatchSealed),
            Expectation::new(Target::index(shard), Expr::IndexFreshness),
        ],
    );
    let ds = Dataset {
        name: shard.clone(),
        index: Some(view),
        dataset_digest: sealed.state.clone(),
        ..Dataset::default()
    };
    let run = suite.validate(&ds, 1);
    assert_eq!(
        run.failed(),
        0,
        "the real index passes: {:?}",
        run.outcomes
            .iter()
            .filter(|o| !o.passed)
            .collect::<Vec<_>>()
    );

    // The control: one posting added after the seal, checked against the OLD sealed account.
    let mut tampered = lake.clone();
    tampered
        .posting
        .put("validation-tamper".to_string(), "x".to_string());
    let view = IndexView::from_lake(&tampered, shard)
        .expect("index view")
        .with_manifest(sealed);
    let ds = Dataset {
        name: shard.clone(),
        index: Some(view),
        ..Dataset::default()
    };
    let run = suite.validate(&ds, 2);
    let manifest = run
        .outcomes
        .iter()
        .find(|o| o.expr == "manifest_face_digests_match_sealed")
        .unwrap();
    assert!(
        !manifest.passed,
        "the sealed account no longer matches the faces"
    );
}

#[test]
fn memory_documents_validate_through_the_same_vocabulary() {
    use crate::memory::journal::{Journal, JournalEvent, KvlogJournal};

    let dir = tempfile::tempdir().unwrap();
    let mut journal = KvlogJournal::open(dir.path(), "memoryfold").unwrap();
    for (i, text) in ["alpha note", "beta note", "gamma note"].iter().enumerate() {
        journal
            .append(JournalEvent::Record {
                id: i,
                decision: crate::memory::journal::RecordDecision::Add,
                text: (*text).to_string(),
                scope: "test".to_string(),
                source: None,
                session: 1,
                metadata: vec![("claim.kind".to_string(), "evidence".to_string())],
                access: crate::memory::access::Access::default(),
            })
            .unwrap();
    }
    let rows = memory_rows(dir.path(), "memoryfold").unwrap();
    assert_eq!(rows.len(), 3);
    let ds = Dataset::rows("memoryfold", rows.clone()).with_digest("journal");

    let suite = ExpectationSet::new(
        "memory",
        vec![
            Expectation::new(
                Target::table("memoryfold"),
                Expr::RowCountBetween { min: 1, max: 10 },
            ),
            Expectation::new(
                Target::column("memoryfold", "text"),
                Expr::ColumnNotNullFractionAtLeast { min: 1.0 },
            ),
            Expectation::new(Target::column("memoryfold", "text"), Expr::ColumnUnique),
            Expectation::new(
                Target::document("memoryfold"),
                Expr::DocumentJsonSchema {
                    schema: JsonSchema::new(json!({
                        "type": "object",
                        "required": ["text", "scope", "metadata"],
                        "properties": {
                            "text": { "type": "string", "minLength": 1 },
                            "scope": { "type": "string" },
                            "metadata": { "type": "object" }
                        }
                    })),
                },
            ),
        ],
    );
    let run = suite.validate(&ds, 1);
    assert_eq!(run.failed(), 0, "{:?}", run.outcomes);

    // The generated proposal on this real replayed table, and a regression it catches: a new
    // `scope` value is outside the accepted set.
    let profile = TableProfile::from_rows("memoryfold", &rows, "journal");
    let accepted = Proposal::from_profile(&profile).accept();
    let proposed = accepted.to_expectation_set("proposed");
    let clean = proposed.validate(
        &Dataset::rows("memoryfold", rows.clone()).with_digest("journal"),
        1,
    );
    assert_eq!(
        clean.failed(),
        0,
        "the proposal passes on the table it came from"
    );
    let mut changed = rows;
    changed.push(row(&[
        ("kind", json!("record")),
        ("scope", json!("other")),
        ("text", json!("delta note")),
    ]));
    let dirty = proposed.validate(
        &Dataset::rows("memoryfold", changed).with_digest("journal-2"),
        2,
    );
    assert!(
        dirty
            .outcomes
            .iter()
            .any(|o| !o.passed && o.expr == "column_values_in_set"),
        "the proposal catches the new scope: {:?}",
        dirty
            .outcomes
            .iter()
            .filter(|o| !o.passed)
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_validation_run_is_queryable_as_an_experiment_record() {
    let dir = tempfile::tempdir().unwrap();
    let rows = vec![row(&[("x", json!(1))]), row(&[("x", json!(2))])];
    let suite = ExpectationSet::new(
        "experiment",
        vec![
            Expectation::new(Target::table("t"), Expr::RowCountBetween { min: 1, max: 3 }),
            Expectation::warning(Target::column("t", "x"), Expr::ColumnUnique),
        ],
    );
    let ds = Dataset::rows("t", rows).with_digest("ds-1");
    let run: ValidationRun = suite.validate(&ds, 100);
    let fingerprint = run.fingerprint();

    {
        let mut writer = ExperimentRecordWriter::open(dir.path()).unwrap();
        run.record(&mut writer).unwrap();
    }
    let writer = ExperimentRecordWriter::open(dir.path()).unwrap();
    let prior = writer.already_ran(&fingerprint).unwrap();
    assert_eq!(prior.len(), 1, "the run is found by its fingerprint");
    assert_eq!(prior[0].run_id, run.run_id());
    assert_eq!(prior[0].source_format, "validation");
    assert_eq!(prior[0].score, Some(run.score()));

    // The same expectation set against the same dataset version is already answered.
    let again = suite.validate(&ds, 101);
    assert_eq!(again.fingerprint().key(), fingerprint.key());

    // The records are readable back from the row face, so validation results sit beside every
    // other experiment record under the same schema.
    let recorded = writer.records_with_rev().unwrap();
    let metric_names: Vec<String> = recorded
        .iter()
        .filter_map(|(_, r)| match r {
            crate::experiment::schema::Record::Metric(m) => Some(m.name.clone()),
            _ => None,
        })
        .collect();
    assert!(metric_names.iter().any(|n| n.ends_with(".pass")));
    assert!(metric_names.iter().any(|n| n.ends_with(".measured")));

    // And the row reader sees the run as a table: the experiment record validates itself.
    let rows = lake_rows(writer.lake(), "experiment.run");
    assert_eq!(rows.len(), 1);
    let ds = Dataset::rows("experiments", rows).with_digest("event-log");
    let self_check = ExpectationSet::new(
        "self",
        vec![Expectation::new(
            Target::column("experiments", "status"),
            Expr::ColumnValuesInSet {
                values: ["completed".to_string(), "failed".to_string()].into(),
            },
        )],
    );
    assert_eq!(self_check.validate(&ds, 1).failed(), 0);
}

#[test]
fn a_profile_is_recorded_as_a_metric_payload() {
    let rows = vec![row(&[("x", json!(1))]), row(&[("x", json!(2))])];
    let profile = TableProfile::from_rows("t", &rows, "manifest-v1");
    let metric = profile.to_metric("run-1");
    assert_eq!(metric.name, "profile");
    assert_eq!(metric.value, 2.0);
    assert_eq!(metric.unit.as_deref(), Some("rows"));
    let payload: serde_json::Value = serde_json::from_str(
        metric
            .payload
            .as_deref()
            .expect("a profile carries its payload"),
    )
    .unwrap();
    assert_eq!(payload["manifest_digest"], "manifest-v1");
    assert_eq!(payload["columns"][0]["column"], "x");
    let record = crate::experiment::schema::Record::Metric(metric);
    assert_eq!(
        crate::experiment::schema::Record::from_json(&record.to_json()),
        Some(record)
    );
}

#[test]
fn the_json_schema_subset_checks_what_it_documents() {
    let schema = JsonSchema::new(json!({
        "type": "object",
        "required": ["id", "tags"],
        "properties": {
            "id": { "type": "integer", "minimum": 1 },
            "tags": { "type": "array", "items": { "type": "string" }, "minItems": 1 },
            "note": { "type": ["string", "null"], "maxLength": 5 }
        },
        "additionalProperties": false
    }));
    assert!(schema.is_valid(&json!({"id": 1, "tags": ["a"]})));
    assert!(!schema.is_valid(&json!({"id": 0, "tags": ["a"]})));
    assert!(!schema.is_valid(&json!({"id": 1, "tags": []})));
    assert!(!schema.is_valid(&json!({"id": 1, "tags": ["a"], "extra": true})));
    assert!(!schema.is_valid(&json!({"tags": ["a"]})));
    assert!(schema.is_valid(&json!({"id": 2, "tags": ["a"], "note": null})));
}

#[test]
fn a_validation_run_yields_queryable_anomaly_records() {
    let ds = Dataset::rows(
        "t",
        vec![
            row(&[("n", json!(1)), ("s", json!("a"))]),
            row(&[("n", json!(null)), ("s", json!(2))]),
            row(&[("n", json!(3)), ("s", json!("c"))]),
        ],
    );
    let mut catalogue = TypeCatalogue::new();
    catalogue.declare("t", "n", [ColumnType::Number, ColumnType::Null]);
    catalogue.declare("t", "s", [ColumnType::String]);
    let suite = ExpectationSet::new(
        "suite",
        vec![
            Expectation::new(
                Target::table("t"),
                Expr::RowCountBetween { min: 10, max: 20 },
            ),
            Expectation::warning(
                Target::column("t", "n"),
                Expr::ColumnNotNullFractionAtLeast { min: 1.0 },
            ),
            Expectation::new(Target::column("t", "s"), Expr::ColumnUnique),
        ],
    )
    .with_catalogue(catalogue);
    let run = suite.validate(&ds, 7);

    assert_eq!(run.outcomes.len(), 3);
    let anomalies = run.anomalies();
    assert_eq!(
        anomalies.len(),
        3,
        "two failed outcomes and one type anomaly: {anomalies:?}"
    );
    assert_eq!(run.anomalies_by_severity(Severity::Fail).len(), 2);
    assert_eq!(
        run.anomalies_by_severity(Severity::Warn).len(),
        1,
        "warns: {:?}",
        run.anomalies_by_severity(Severity::Warn)
    );
    assert_eq!(
        run.anomalies_by_reason(AnomalyReason::TypeMismatch).len(),
        1
    );
    assert_eq!(
        run.anomalies_by_reason(AnomalyReason::ExpectationFailed)
            .len(),
        2,
        "the row-count and not-null expectations both failed"
    );
    assert!(
        anomalies
            .iter()
            .all(|a| AnomalyReason::ALL.contains(&a.reason)),
        "every reason is a catalogue member"
    );

    let type_anomaly = &run.anomalies_by_reason(AnomalyReason::TypeMismatch)[0];
    assert_eq!(type_anomaly.path, "t.s");
    assert_eq!(type_anomaly.severity, Severity::Fail);
    assert_eq!(
        type_anomaly.evidence.as_text("observed_type"),
        Some("number")
    );
    assert_eq!(
        type_anomaly.evidence.as_text("expected_types"),
        Some("string")
    );

    let failed_outcome = &run.anomalies_by_reason(AnomalyReason::ExpectationFailed)[0];
    assert_eq!(
        failed_outcome.evidence.as_number("measured"),
        Some(3.0),
        "the row count"
    );
    assert_eq!(failed_outcome.evidence.as_text("unit"), Some("rows"));

    assert_eq!(run.failed(), 2);
    assert_eq!(run.warnings(), 1);
    assert_eq!(run.status(), "failed");

    // The record mapping writes the catalogue's findings beside the outcomes, with the
    // structured anomaly as the metric's payload.
    let records = run.to_records();
    let anomaly_metrics: Vec<_> = records
        .iter()
        .filter_map(|r| match r {
            crate::experiment::schema::Record::Metric(m) if m.name.starts_with("anomaly.") => {
                Some(m)
            }
            _ => None,
        })
        .collect();
    assert_eq!(anomaly_metrics.len(), 1);
    let payload: serde_json::Value =
        serde_json::from_str(anomaly_metrics[0].payload.as_deref().expect("a payload")).unwrap();
    assert_eq!(payload["reason"], json!("type_mismatch"));
    assert_eq!(payload["path"], json!("t.s"));
    assert_eq!(
        payload["evidence"]["observed_type"]["value"],
        json!("number")
    );
}

#[test]
fn the_catalogue_is_part_of_the_suite_digest_only_when_declared() {
    let plain = ExpectationSet::new("s", vec![]);
    assert_eq!(plain.digest(), ExpectationSet::new("s", vec![]).digest());
    let mut catalogue = TypeCatalogue::new();
    catalogue.declare("t", "x", [ColumnType::Number]);
    let with_catalogue = ExpectationSet::new("s", vec![]).with_catalogue(catalogue.clone());
    assert_ne!(
        plain.digest(),
        with_catalogue.digest(),
        "a declaration is configuration"
    );
    let mut same = TypeCatalogue::new();
    same.declare("t", "x", [ColumnType::Number]);
    assert_eq!(
        with_catalogue.digest(),
        ExpectationSet::new("s", vec![])
            .with_catalogue(same)
            .digest()
    );
    // A suite serialised without a catalogue reads back with the empty one.
    let json = serde_json::to_string(&plain).unwrap();
    let back: ExpectationSet = serde_json::from_str(&json).unwrap();
    assert!(back.catalogue.is_empty());
}
