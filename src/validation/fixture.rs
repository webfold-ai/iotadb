//! The lake-profile fixture: re-derive two `TableProfile`s from the harness's deterministic
//! synthetic corpus and check the committed projection and drift report byte-for-byte.
//!
//! The corpus is Orca item 306's harness corpus ([`crate::corpus_ingest::synthetic`]), not WET
//! data: it is a pure function of its parameters, so the fixture re-derives exactly instead of
//! downloading. The committed fixture never carries the exact value sets: low-cardinality
//! columns are one exact row each, and free-text columns are segment-level rows in their place.
//! The 6M profile is a run receipt (`measure_the_6m_lake_profile`), never a committed fixture.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

use super::drift::{profile_diff, DriftKind, DriftReport, DriftVerdict, DRIFT_THRESHOLD};
use super::profile::ColumnProfile;
use super::profile::TableProfile;
use super::Row;
use crate::corpus_ingest::synthetic::{self, CorpusParams};

const FIXTURE: &str = include_str!("fixtures/lake_profile_1m.json");
const TABLE: &str = "lake";
const FIXTURE_PATH: &str = "src/validation/fixtures/lake_profile_1m.json";

/// The fixture document. `generator`/`variants`/`projection` are the inputs; `profiles` and
/// `diff` are the committed golden values the test re-derives.
#[derive(Serialize, Deserialize)]
struct Fixture {
    generator: Generator,
    variants: BTreeMap<String, Variant>,
    projection: Projection,
    profiles: BTreeMap<String, Value>,
    diff: Value,
}

/// The corpus identity: the parameters the corpus is a pure function of, plus the algorithm
/// constants, recorded so a silent change to the generator fails this test.
#[derive(Serialize, Deserialize)]
struct Generator {
    source: String,
    segments: u64,
    params: CorpusParams,
    algorithm: Algorithm,
}

/// The generator constants that are not runtime parameters.
#[derive(Serialize, Deserialize)]
struct Algorithm {
    vocabulary: usize,
    pad_bytes: usize,
    host_divisor: u64,
    cyclone_every: u64,
    climate_every: u64,
    koala_every: u64,
    koala_below: u64,
    date: String,
}

/// A deterministic version of the corpus: rows at or after `tail_from` are transformed.
#[derive(Clone, Serialize, Deserialize)]
struct Variant {
    manifest_digest: String,
    tail_from: u64,
    null_date_in_tail: bool,
    marker_in_tail: Option<String>,
    body_bytes_scale_in_tail: f64,
    text_suffix_in_tail: String,
    extra_column_in_tail: Option<String>,
}

/// Which columns get an exact row and which get segment-level rows.
#[derive(Serialize, Deserialize)]
struct Projection {
    exact: Vec<String>,
    segments: Vec<String>,
}

/// A profile derived from the corpus, with the segment rows the fixture keeps for free-text
/// columns in place of their exact value sets.
struct Derived {
    profile: TableProfile,
    segments: BTreeMap<String, Vec<Value>>,
    merged: BTreeMap<String, Value>,
}

/// Length statistics of one column's non-null values, the projection of a free-text column.
#[derive(Clone, Copy, Default)]
struct LenStats {
    count: u64,
    sum: u64,
    min: Option<u64>,
    max: Option<u64>,
}

impl LenStats {
    fn push(&mut self, value: Option<&Value>) {
        let Some(value) = value.filter(|v| !v.is_null()) else {
            return;
        };
        let len = match value {
            Value::String(s) => s.len() as u64,
            other => other.to_string().len() as u64,
        };
        self.count += 1;
        self.sum += len;
        self.min = Some(self.min.map_or(len, |m| m.min(len)));
        self.max = Some(self.max.map_or(len, |m| m.max(len)));
    }
    fn merge(&mut self, other: LenStats) {
        self.count += other.count;
        self.sum += other.sum;
        if let Some(m) = other.min {
            self.min = Some(self.min.map_or(m, |x| x.min(m)));
        }
        if let Some(m) = other.max {
            self.max = Some(self.max.map_or(m, |x| x.max(m)));
        }
    }
    fn mean(&self) -> Option<f64> {
        (self.count > 0).then(|| self.sum as f64 / self.count as f64)
    }
    fn as_json(&self) -> Value {
        json!({"min_len": self.min, "max_len": self.max, "mean_len": self.mean()})
    }
}

fn marker_of(text: &str) -> &'static str {
    if text.contains("cyclone") {
        "cyclone"
    } else if text.contains("climate") {
        "climate"
    } else if text.contains("koala") {
        "koala"
    } else {
        "none"
    }
}

fn derive(generator: &Generator, variant: &Variant, projection: &Projection) -> Derived {
    let docs = generator.params.docs;
    let segments = generator.segments.max(1);
    let per = docs / segments;
    let mut merged: Option<TableProfile> = None;
    let mut segment_rows: BTreeMap<String, Vec<Value>> = projection
        .segments
        .iter()
        .map(|c| (c.clone(), Vec::new()))
        .collect();
    let mut merged_len: BTreeMap<String, LenStats> = projection
        .segments
        .iter()
        .map(|c| (c.clone(), LenStats::default()))
        .collect();
    for segment in 0..segments {
        let start = segment * per;
        let end = if segment + 1 == segments {
            docs
        } else {
            (segment + 1) * per
        };
        let rows: Vec<Row> = (start..end)
            .map(|doc| row_of(doc, variant, &generator.params))
            .collect();
        let profile = TableProfile::from_rows(TABLE, &rows, &variant.manifest_digest);
        for column in &projection.segments {
            let mut stats = LenStats::default();
            for row in &rows {
                stats.push(row.get(column));
            }
            merged_len.get_mut(column).expect("projected").merge(stats);
            let column_profile = profile.column(column).expect("a profiled column");
            segment_rows
                .get_mut(column)
                .expect("projected")
                .push(json!({
                    "segment": segment,
                    "rows": rows.len(),
                    "count": column_profile.count,
                    "nulls": column_profile.nulls,
                    "distinct": column_profile.distinct.len(),
                    "min_len": stats.min,
                    "max_len": stats.max,
                    "mean_len": stats.mean(),
                }));
        }
        merged = Some(match merged {
            Some(m) => m.merge(&profile),
            None => profile,
        });
    }
    let profile = merged.expect("at least one segment");
    let merged_rows: BTreeMap<String, Value> = projection
        .segments
        .iter()
        .map(|column| {
            let p = profile.column(column).expect("a profiled column");
            let mut row = Map::new();
            row.insert("count".to_string(), json!(p.count));
            row.insert("nulls".to_string(), json!(p.nulls));
            row.insert("distinct".to_string(), json!(p.distinct.len()));
            if let Value::Object(len) = merged_len[column].as_json() {
                row.extend(len);
            }
            (column.clone(), Value::Object(row))
        })
        .collect();
    Derived {
        profile,
        segments: segment_rows,
        merged: merged_rows,
    }
}

/// `row_of` with the generator parameters threaded through.
fn row_of(doc: u64, variant: &Variant, params: &CorpusParams) -> Row {
    let record = synthetic::document(doc, params);
    let tail = doc >= variant.tail_from;
    let mut row = Row::new();
    row.insert("url".to_string(), json!(record.url));
    row.insert("warc_record_id".to_string(), json!(record.warc_record_id));
    row.insert(
        "warc_date".to_string(),
        if tail && variant.null_date_in_tail {
            Value::Null
        } else {
            json!(record.warc_date)
        },
    );
    let mut text = record.html_or_text;
    if tail {
        text.push_str(&variant.text_suffix_in_tail);
    }
    row.insert(
        "marker".to_string(),
        json!(if tail {
            variant
                .marker_in_tail
                .clone()
                .unwrap_or_else(|| marker_of(&text).to_string())
        } else {
            marker_of(&text).to_string()
        }),
    );
    let bytes = if tail {
        (text.len() as f64 * variant.body_bytes_scale_in_tail) as u64
    } else {
        text.len() as u64
    };
    row.insert("body_bytes".to_string(), json!(bytes));
    row.insert("html_or_text".to_string(), json!(text));
    if tail {
        if let Some(column) = &variant.extra_column_in_tail {
            row.insert(column.clone(), json!("qld"));
        }
    }
    row
}

fn project(derived: &Derived, projection: &Projection) -> Value {
    let mut columns = Map::new();
    for column in &projection.exact {
        let row = derived
            .profile
            .column(column)
            .map_or(Value::Null, ColumnProfile::to_json);
        columns.insert(column.clone(), json!({"mode": "exact", "row": row}));
    }
    for column in &projection.segments {
        columns.insert(
            column.clone(),
            json!({
                "mode": "segments",
                "merged": derived.merged[column],
                "rows": derived.segments[column],
            }),
        );
    }
    round_floats(json!({
        "table": derived.profile.table,
        "row_count": derived.profile.row_count,
        "manifest_digest": derived.profile.manifest_digest,
        "columns": columns,
    }))
}

fn diff_json(report: &DriftReport) -> Value {
    round_floats(json!({
        "old_digest": report.old_digest,
        "new_digest": report.new_digest,
        "threshold": report.threshold,
        "verdict": match report.verdict {
            DriftVerdict::Stable => "stable",
            DriftVerdict::Drift => "drift",
        },
        "max_distance": report.max_distance(),
        "columns": report.columns.iter().map(|c| json!({
            "column": c.column,
            "distance": c.distance,
            "kind": c.kind.as_str(),
            "old_not_null": c.old_not_null,
            "new_not_null": c.new_not_null,
        })).collect::<Vec<_>>(),
    }))
}

/// The projection rounds every non-integer number to nine decimals: the summaries are
/// floating-point accumulations, and nine decimals is far coarser than their spread across
/// builds while still far finer than any drift the threshold distinguishes. Counts, strings and
/// integer-valued numbers are untouched.
fn round_floats(value: Value) -> Value {
    match value {
        Value::Number(n) => match n.as_f64() {
            Some(x) if x.fract() != 0.0 => {
                let f = 1e9;
                match serde_json::Number::from_f64((x * f).round() / f) {
                    Some(rounded) => Value::Number(rounded),
                    None => Value::Number(n),
                }
            }
            _ => Value::Number(n),
        },
        Value::Array(items) => Value::Array(items.into_iter().map(round_floats).collect()),
        Value::Object(map) => {
            Value::Object(map.into_iter().map(|(k, v)| (k, round_floats(v))).collect())
        }
        other => other,
    }
}

/// The whole fixture document and the drift reports (the fixture's pair and the identity
/// control), re-derived in one pass.
fn derive_all() -> (Fixture, DriftReport, DriftReport) {
    let current: Fixture = serde_json::from_str(FIXTURE).expect("the fixture parses");
    // The algorithm constants are committed with the fixture; a changed generator fails here.
    assert_eq!(
        current.generator.algorithm.vocabulary,
        synthetic::VOCABULARY
    );
    assert_eq!(current.generator.algorithm.pad_bytes, synthetic::PAD_BYTES);
    assert_eq!(
        current.generator.algorithm.host_divisor,
        synthetic::HOST_DIVISOR
    );
    assert_eq!(
        current.generator.algorithm.cyclone_every,
        synthetic::CYCLONE_EVERY
    );
    assert_eq!(
        current.generator.algorithm.climate_every,
        synthetic::CLIMATE_EVERY
    );
    assert_eq!(
        current.generator.algorithm.koala_every,
        synthetic::KOALA_EVERY
    );
    assert_eq!(
        current.generator.algorithm.koala_below,
        synthetic::KOALA_BELOW
    );
    assert_eq!(current.generator.algorithm.date, synthetic::DATE);

    let base = derive(
        &current.generator,
        &current.variants["base"],
        &current.projection,
    );
    let head = derive(
        &current.generator,
        &current.variants["head"],
        &current.projection,
    );
    let diff = profile_diff(&base.profile, &head.profile);
    let same = profile_diff(&base.profile, &base.profile);
    let mut profiles = BTreeMap::new();
    profiles.insert("base".to_string(), project(&base, &current.projection));
    profiles.insert("head".to_string(), project(&head, &current.projection));
    let fixture = Fixture {
        generator: current.generator,
        variants: current.variants,
        projection: current.projection,
        profiles,
        diff: diff_json(&diff),
    };
    (fixture, diff, same)
}

/// The whole fixture document, re-derived.
fn rederive() -> Fixture {
    derive_all().0
}

#[test]
fn the_lake_profile_fixture_re_derives() {
    let committed: Fixture = serde_json::from_str(FIXTURE).expect("the fixture parses");
    let (derived, report, same) = derive_all();
    let committed_base = round_floats(committed.profiles["base"].clone());
    let committed_head = round_floats(committed.profiles["head"].clone());
    let committed_diff = round_floats(committed.diff.clone());
    assert_eq!(derived.profiles["base"], committed_base, "base profile");
    assert_eq!(derived.profiles["head"], committed_head, "head profile");
    assert_eq!(derived.diff, committed_diff, "drift report");

    // Independent of the golden file: the fixture must exercise a real drift and a control.
    assert_eq!(report.verdict, DriftVerdict::Drift);
    assert_eq!(report.threshold, DRIFT_THRESHOLD);
    assert!(
        report.columns.iter().any(|c| c.column == "body_bytes"
            && c.kind == DriftKind::Numeric
            && c.distance > DRIFT_THRESHOLD),
        "a numeric column drifts: {:?}",
        report.columns
    );
    assert!(
        report
            .columns
            .iter()
            .any(|c| c.column == "warc_record_id" && c.distance == 0.0),
        "an untouched column is a control: {:?}",
        report.columns
    );
    assert_eq!(same.max_distance(), 0.0);
    assert_eq!(same.verdict, DriftVerdict::Stable);
}

/// Regenerate the golden values in the fixture (the inputs stay as committed).
///
/// `cargo test -p iotadb --lib regenerate_the_lake_profile_fixture -- --ignored`
#[test]
#[ignore = "regenerates the committed fixture; run explicitly"]
fn regenerate_the_lake_profile_fixture() {
    let started = std::time::Instant::now();
    let derived = rederive();
    let mut document = serde_json::to_value(&derived).expect("the fixture serialises");
    // Keep the input blocks in their committed order and the golden values after them.
    if let Some(object) = document.as_object_mut() {
        object.remove("generator");
        object.remove("variants");
        object.remove("projection");
    }
    let current: Value = serde_json::from_str(FIXTURE).expect("the fixture parses");
    let mut out = Map::new();
    for key in ["generator", "variants", "projection"] {
        out.insert(key.to_string(), current[key].clone());
    }
    if let Some(object) = document.as_object() {
        for (key, value) in object {
            out.insert(key.clone(), value.clone());
        }
    }
    let text = serde_json::to_string_pretty(&Value::Object(out)).expect("serialises");
    std::fs::write(FIXTURE_PATH, text + "\n").expect("writes the fixture");
    eprintln!("wrote {FIXTURE_PATH} in {}s", started.elapsed().as_secs());
}

/// The 6M run receipt: the same generator at deployment scale, printed for the PR body. Its
/// numbers are quoted, never committed as a fixture.
///
/// `cargo test -p iotadb --lib measure_the_6m_lake_profile -- --ignored --nocapture`
#[test]
#[ignore = "6M run receipt; quote the numbers in the PR body"]
fn measure_the_6m_lake_profile() {
    let committed: Fixture = serde_json::from_str(FIXTURE).expect("the fixture parses");
    let params = CorpusParams {
        docs: 6_000_000,
        ..committed.generator.params.clone()
    };
    let segments = 60u64;
    let per = params.docs / segments;
    let started = std::time::Instant::now();
    // Stream segment by segment: the exact columns accumulate into a small merged profile,
    // and the free-text columns keep only their per-segment summary (never their value sets),
    // so the receipt is bounded at deployment scale instead of holding two 6M profiles.
    let mut exact: Option<TableProfile> = None;
    let mut free: BTreeMap<String, (u64, u64, LenStats, u64, u64)> = committed
        .projection
        .segments
        .iter()
        .map(|c| (c.clone(), (0, 0, LenStats::default(), u64::MAX, 0)))
        .collect();
    for segment in 0..segments {
        let start = segment * per;
        let end = if segment + 1 == segments {
            params.docs
        } else {
            (segment + 1) * per
        };
        let rows: Vec<Row> = (start..end)
            .map(|doc| row_of(doc, &committed.variants["base"], &params))
            .collect();
        let exact_rows: Vec<Row> = rows
            .iter()
            .map(|row| {
                row.iter()
                    .filter(|(name, _)| committed.projection.exact.contains(name))
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect()
            })
            .collect();
        let exact_profile = TableProfile::from_rows(
            TABLE,
            &exact_rows,
            &committed.variants["base"].manifest_digest,
        );
        exact = Some(match exact {
            Some(merged) => merged.merge(&exact_profile),
            None => exact_profile,
        });
        let full =
            TableProfile::from_rows(TABLE, &rows, &committed.variants["base"].manifest_digest);
        for column in &committed.projection.segments {
            let profile = full.column(column).expect("a profiled column");
            let mut lengths = LenStats::default();
            for row in &rows {
                lengths.push(row.get(column));
            }
            let entry = free.get_mut(column).expect("projected");
            entry.0 += profile.count;
            entry.1 += profile.nulls;
            entry.2.merge(lengths);
            entry.3 = entry.3.min(profile.distinct.len() as u64);
            entry.4 = entry.4.max(profile.distinct.len() as u64);
        }
    }
    let exact = exact.expect("at least one segment");
    let columns: Vec<Value> = exact
        .columns
        .values()
        .map(|c| receipt(&c.column, c))
        .collect();
    let free_text: BTreeMap<String, Value> = free
        .iter()
        .map(
            |(name, (count, nulls, lengths, distinct_min, distinct_max))| {
                (
                    name.clone(),
                    json!({
                        "count": count,
                        "nulls": nulls,
                        "segment_distinct_min": distinct_min,
                        "segment_distinct_max": distinct_max,
                        "min_len": lengths.min,
                        "max_len": lengths.max,
                        "mean_len": lengths.mean(),
                    }),
                )
            },
        )
        .collect();
    println!(
        "{}",
        json!({
            "receipt": "lake profile at 6M (segments streamed, free text never merged into sets)",
            "rows": params.docs,
            "segments": segments,
            "elapsed_secs": started.elapsed().as_secs(),
            "exact_columns": columns,
            "free_text_columns": free_text,
        })
    );
}

fn receipt(name: &str, column: &ColumnProfile) -> Value {
    json!({
        "column": name,
        "count": column.count,
        "nulls": column.nulls,
        "distinct": column.distinct.len(),
        "mean": column.moments.mean(),
        "std_dev": column.moments.std_dev(),
        "p50": column.sketch.quantile(0.50),
        "p99": column.sketch.quantile(0.99),
    })
}
