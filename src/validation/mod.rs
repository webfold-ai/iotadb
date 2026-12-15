//! `iotadb::validation` — expectations as data, checked natively over iotadb's own faces.
//!
//! The shape is taken from the data-validation landscape (Great Expectations, TFDV, DataOps
//! TestGen, Cerberus, JSON Schema) and the implementation is Rust over this store:
//!
//! | what the landscape has | what this module is |
//! |---|---|
//! | an expectation is a declarative object | [`Expectation`] = [`Target`] + [`Expr`] + [`Severity`], serialised as data |
//! | a validation result carries statistics | [`Outcome`] carries `passed`, the measured value and its unit |
//! | a checkpoint runs a suite | [`ExpectationSet::validate`] produces a [`ValidationRun`] |
//! | results are a document | a run is written as an experiment record ([`ValidationRun::to_records`]) |
//! | a column profile / schema inference | [`TableProfile`] over statfold accumulators |
//! | drift between two datasets | [`drift::profile_diff`] with a pre-registered distance and threshold |
//! | a typed anomaly record + a schema | [`Anomaly`] with a closed reason code, and [`TypeCatalogue`] over [`ColumnType`] |
//! | test generation from a profile | [`generate::Proposal`] → [`generate::AcceptedSuite`] (a manifest face) |
//! | JSON Schema for documents | [`json_schema::JsonSchema`] over a documented subset |
//!
//! ## The record mapping
//!
//! A validation run is a `run` record with suite `validation`, target the table/index it checked,
//! `config_digest` the expectation set's digest and `dataset_digest` the profile's manifest
//! digest. Every outcome is two `metric` records owned by that run: `<id>.pass` (1 or 0) and
//! `<id>.measured` (the null fraction, the row count, the df, ...). Because the fingerprint is
//! [`Fingerprint`], `already_ran` answers "was this expectation set already checked against this
//! dataset version?" across every format the record holds.
//!
//! ## What is checked where
//!
//! An expectation's evaluator is a Rust function over a [`Dataset`]: the rows (a table or a
//! document collection), the sealed [`OntologyManifest`] account, and the [`IndexView`] of a
//! shard (term directory, posting pack, segment presence). No Python, no DSL, no second store.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

use crate::experiment::schema::{
    sha256_hex, Fingerprint, MetricRecord, Record, RecordKind, RunRecord,
};
use crate::experiment::writer::ExperimentRecordWriter;
use crate::ontology_manifest::OntologyManifest;

pub mod anomaly;
pub mod drift;
pub mod generate;
pub mod index;
pub mod json_schema;
pub mod profile;
pub mod source;
pub mod stability;

#[cfg(test)]
mod fixture;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod webfold_index;

pub use anomaly::{Anomaly, AnomalyReason, Evidence, EvidenceValue, TypeCatalogue};
pub use drift::{profile_diff, DriftReport, DriftVerdict, DRIFT_THRESHOLD};
pub use generate::{AcceptedSuite, Proposal};
pub use index::IndexView;
pub use json_schema::JsonSchema;
pub use profile::{ColumnProfile, TableProfile};
pub use stability::{compare, psi, rank_auc, StabilityReport, StabilityVerdict, PSI_THRESHOLD};

/// One row of a table or one document of a collection: a column/value map.
pub type Row = BTreeMap<String, Value>;

/// The suite every validation run is recorded under.
pub const SUITE: &str = "validation";
/// The model field of a validation run's fingerprint: the instrument, not a model.
pub const INSTRUMENT: &str = "iotadb-validation";

/// What an expectation is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum Target {
    /// A table (an ontology row kind, or a memory collection).
    Table {
        /// The table's name.
        name: String,
    },
    /// One column of a table.
    Column {
        /// The table's name.
        table: String,
        /// The column's name.
        column: String,
    },
    /// A search index (a lake ref).
    Index {
        /// The shard ref.
        name: String,
    },
    /// A query whose result is checked.
    Query {
        /// The query's name.
        name: String,
    },
    /// A document collection.
    Document {
        /// The collection's name.
        collection: String,
    },
}

impl Target {
    /// A table target.
    #[must_use]
    pub fn table(name: impl Into<String>) -> Self {
        Target::Table { name: name.into() }
    }
    /// A column target.
    #[must_use]
    pub fn column(table: impl Into<String>, column: impl Into<String>) -> Self {
        Target::Column {
            table: table.into(),
            column: column.into(),
        }
    }
    /// An index target.
    #[must_use]
    pub fn index(name: impl Into<String>) -> Self {
        Target::Index { name: name.into() }
    }
    /// A document target.
    #[must_use]
    pub fn document(collection: impl Into<String>) -> Self {
        Target::Document {
            collection: collection.into(),
        }
    }
    /// The target's stable name, used in an expectation id: `column:table.column`.
    #[must_use]
    pub fn slug(&self) -> String {
        match self {
            Target::Table { name } => format!("table:{name}"),
            Target::Column { table, column } => format!("column:{table}.{column}"),
            Target::Index { name } => format!("index:{name}"),
            Target::Query { name } => format!("query:{name}"),
            Target::Document { collection } => format!("document:{collection}"),
        }
    }
    /// The column this target names, when it is a column target.
    #[must_use]
    pub fn column_name(&self) -> Option<&str> {
        match self {
            Target::Column { column, .. } => Some(column),
            _ => None,
        }
    }
    /// The table this target names, when it names one (directly or through a column).
    #[must_use]
    pub fn table_name(&self) -> Option<&str> {
        match self {
            Target::Table { name } => Some(name),
            Target::Column { table, .. } => Some(table),
            _ => None,
        }
    }
}

/// How a failed expectation is treated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// A failure fails the run.
    Fail,
    /// A failure is recorded and the run can still pass.
    Warn,
}

/// The type of a column value, as JSON sees it.
///
/// This enum is the member set of the closed type catalogue ([`TypeCatalogue`]): every
/// declared per-feature type is one of these, and [`ColumnType::ALL`] enumerates them. Adding
/// a type is a code change here (the variant, `of`, `as_str` and `ALL`), never a config value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnType {
    /// JSON null (or an absent column).
    Null,
    /// A boolean.
    Bool,
    /// A number.
    Number,
    /// A string.
    String,
    /// An array.
    Array,
    /// An object.
    Object,
}

impl ColumnType {
    /// Every member of the type catalogue, in declaration order.
    pub const ALL: [ColumnType; 6] = [
        ColumnType::Null,
        ColumnType::Bool,
        ColumnType::Number,
        ColumnType::String,
        ColumnType::Array,
        ColumnType::Object,
    ];

    /// The type of a JSON value.
    #[must_use]
    pub fn of(value: Option<&Value>) -> Self {
        match value {
            None | Some(Value::Null) => ColumnType::Null,
            Some(Value::Bool(_)) => ColumnType::Bool,
            Some(Value::Number(_)) => ColumnType::Number,
            Some(Value::String(_)) => ColumnType::String,
            Some(Value::Array(_)) => ColumnType::Array,
            Some(Value::Object(_)) => ColumnType::Object,
        }
    }
    /// The type's stable name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ColumnType::Null => "null",
            ColumnType::Bool => "bool",
            ColumnType::Number => "number",
            ColumnType::String => "string",
            ColumnType::Array => "array",
            ColumnType::Object => "object",
        }
    }
}

/// The closed expectation vocabulary.
///
/// Every variant is a check this store can answer from its own faces. The enum is closed on
/// purpose: an expectation that is not implemented is not a name that silently passes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Expr {
    /// The row count is within `[min, max]`.
    RowCountBetween {
        /// The inclusive minimum.
        min: u64,
        /// The inclusive maximum.
        max: u64,
    },
    /// The column's non-null fraction is at least `min` (an absent column counts as null).
    ColumnNotNullFractionAtLeast {
        /// The inclusive minimum, in `[0, 1]`.
        min: f64,
    },
    /// Every non-null column value is one of `values` (rendered as text).
    ColumnValuesInSet {
        /// The accepted values.
        values: BTreeSet<String>,
    },
    /// Every non-null column value matches the regular expression.
    ColumnMatchesRegex {
        /// The pattern, compiled by the `regex` crate.
        pattern: String,
    },
    /// Every non-null column value is numeric and within `[min, max]`.
    ColumnBetween {
        /// The inclusive minimum.
        min: f64,
        /// The inclusive maximum.
        max: f64,
    },
    /// No two non-null column values are equal.
    ColumnUnique,
    /// Every non-null column value has this JSON type.
    ColumnTypeIs {
        /// The expected type.
        ty: ColumnType,
    },
    /// At least `min_hit_rate` of the left column's non-null values appear in the right column
    /// (a join hit rate inside one table).
    ReferentialIntegrity {
        /// The referencing column.
        left: String,
        /// The referenced column.
        right: String,
        /// The inclusive minimum hit rate, in `[0, 1]`.
        min_hit_rate: f64,
    },
    /// The newest timestamp in the column is at most `max_age_secs` old at the dataset's clock.
    Freshness {
        /// The timestamp column (unix seconds, or an RFC 3339 string).
        column: String,
        /// The maximum accepted age in seconds.
        max_age_secs: u64,
    },
    /// The term is in the index with a document frequency in range.
    IndexTermExists {
        /// The term.
        term: String,
        /// The inclusive minimum df.
        df_min: u64,
        /// The inclusive maximum df, when bounded.
        df_max: Option<u64>,
    },
    /// The term directory's corpus totals agree with its segment table.
    TermDirectoryDocCountAgrees,
    /// Every segment the directory names is present and opens, and every bucket ordinal is in
    /// the directory's segment table.
    PostingCompleteness,
    /// The sealed ontology manifest's face count/digest account matches the faces recomputed
    /// from the store.
    ManifestFaceDigestsMatchSealed,
    /// The term directory and the posting pack are bound to the shard's current head.
    IndexFreshness,
    /// Each document validates against a JSON Schema (the documented subset).
    DocumentJsonSchema {
        /// The schema.
        schema: JsonSchema,
    },
    /// The dataset's profile is within `max_distance` of the baseline profile, and the baseline
    /// is the one named by `digest` (the old manifest digest).
    DatasetUnchangedFrom {
        /// The expected baseline's manifest digest.
        digest: String,
        /// The maximum per-column distance.
        max_distance: f64,
    },
}

impl Expr {
    /// The expectation's stable name (its serde tag).
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Expr::RowCountBetween { .. } => "row_count_between",
            Expr::ColumnNotNullFractionAtLeast { .. } => "column_not_null_fraction_at_least",
            Expr::ColumnValuesInSet { .. } => "column_values_in_set",
            Expr::ColumnMatchesRegex { .. } => "column_matches_regex",
            Expr::ColumnBetween { .. } => "column_between",
            Expr::ColumnUnique => "column_unique",
            Expr::ColumnTypeIs { .. } => "column_type_is",
            Expr::ReferentialIntegrity { .. } => "referential_integrity",
            Expr::Freshness { .. } => "freshness",
            Expr::IndexTermExists { .. } => "index_term_exists",
            Expr::TermDirectoryDocCountAgrees => "term_directory_doc_count_agrees",
            Expr::PostingCompleteness => "posting_completeness",
            Expr::ManifestFaceDigestsMatchSealed => "manifest_face_digests_match_sealed",
            Expr::IndexFreshness => "index_freshness",
            Expr::DocumentJsonSchema { .. } => "document_json_schema",
            Expr::DatasetUnchangedFrom { .. } => "dataset_unchanged_from",
        }
    }
}

/// One expectation: what to check, how, and how a failure is treated.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Expectation {
    /// What the expectation is about.
    pub target: Target,
    /// The check.
    pub expr: Expr,
    /// Whether a failure fails the run.
    pub severity: Severity,
}

impl Expectation {
    /// A failing expectation.
    #[must_use]
    pub fn new(target: Target, expr: Expr) -> Self {
        Expectation {
            target,
            expr,
            severity: Severity::Fail,
        }
    }
    /// A warning expectation.
    #[must_use]
    pub fn warning(target: Target, expr: Expr) -> Self {
        Expectation {
            target,
            expr,
            severity: Severity::Warn,
        }
    }
    /// The expectation's id: `<target slug>.<expr name>`. Stable across runs.
    #[must_use]
    pub fn id(&self) -> String {
        format!("{}.{}", self.target.slug(), self.expr.name())
    }
    /// The sha256 of the expectation's canonical JSON.
    #[must_use]
    pub fn digest(&self) -> String {
        sha256_hex(&serde_json::to_vec(self).unwrap_or_default())
    }

    /// Check the expectation against a dataset.
    #[must_use]
    pub fn evaluate(&self, ds: &Dataset) -> Outcome {
        let mut outcome = Outcome {
            expectation: self.id(),
            target: self.target.slug(),
            expr: self.expr.name().to_string(),
            severity: self.severity,
            passed: true,
            measured: 0.0,
            unit: "count".to_string(),
            detail: String::new(),
        };
        self.check(ds, &mut outcome);
        outcome
    }

    #[allow(clippy::too_many_lines)]
    fn check(&self, ds: &Dataset, out: &mut Outcome) {
        match &self.expr {
            Expr::RowCountBetween { min, max } => {
                let n = ds.rows.len() as u64;
                out.measured = n as f64;
                out.unit = "rows".to_string();
                out.passed = n >= *min && n <= *max;
                out.detail = format!("row count {n} in [{min}, {max}]");
            }
            Expr::ColumnNotNullFractionAtLeast { min } => {
                let Some(col) = self.target.column_name() else {
                    return out.refuse("a column expression needs a column target");
                };
                let total = ds.rows.len();
                let present = ds
                    .rows
                    .iter()
                    .filter(|r| r.get(col).is_some_and(|v| !v.is_null()))
                    .count();
                let frac = if total == 0 {
                    1.0
                } else {
                    present as f64 / total as f64
                };
                out.measured = frac;
                out.unit = "fraction".to_string();
                out.passed = frac >= *min;
                out.detail = format!("{present}/{total} non-null in `{col}` ({frac:.4})");
            }
            Expr::ColumnValuesInSet { values } => {
                let Some(col) = self.target.column_name() else {
                    return out.refuse("a column expression needs a column target");
                };
                let mut bad = Vec::new();
                let mut seen = 0usize;
                for row in &ds.rows {
                    if let Some(v) = row.get(col).filter(|v| !v.is_null()) {
                        seen += 1;
                        let text = render(v);
                        if !values.contains(&text) {
                            bad.push(text);
                        }
                    }
                }
                out.measured = bad.len() as f64;
                out.unit = "violations".to_string();
                out.passed = bad.is_empty();
                out.detail = format!("{seen} values in `{col}`, {} outside the set", bad.len());
            }
            Expr::ColumnMatchesRegex { pattern } => {
                let Some(col) = self.target.column_name() else {
                    return out.refuse("a column expression needs a column target");
                };
                let re = match regex::Regex::new(pattern) {
                    Ok(re) => re,
                    Err(e) => return out.refuse(&format!("invalid regex `{pattern}`: {e}")),
                };
                let mut bad = 0usize;
                let mut seen = 0usize;
                for row in &ds.rows {
                    if let Some(v) = row.get(col).filter(|v| !v.is_null()) {
                        seen += 1;
                        if !re.is_match(&render(v)) {
                            bad += 1;
                        }
                    }
                }
                out.measured = bad as f64;
                out.unit = "violations".to_string();
                out.passed = bad == 0;
                out.detail = format!("{seen} values in `{col}`, {bad} do not match `{pattern}`");
            }
            Expr::ColumnBetween { min, max } => {
                let Some(col) = self.target.column_name() else {
                    return out.refuse("a column expression needs a column target");
                };
                let mut bad = 0usize;
                let mut seen = 0usize;
                for row in &ds.rows {
                    if let Some(v) = row.get(col).filter(|v| !v.is_null()) {
                        seen += 1;
                        match numeric(v) {
                            Some(x) if x >= *min && x <= *max => {}
                            _ => bad += 1,
                        }
                    }
                }
                out.measured = bad as f64;
                out.unit = "violations".to_string();
                out.passed = bad == 0;
                out.detail = format!("{seen} values in `{col}`, {bad} outside [{min}, {max}]");
            }
            Expr::ColumnUnique => {
                let Some(col) = self.target.column_name() else {
                    return out.refuse("a column expression needs a column target");
                };
                let mut seen = BTreeSet::new();
                let mut dup = 0usize;
                for row in &ds.rows {
                    if let Some(v) = row.get(col).filter(|v| !v.is_null()) {
                        if !seen.insert(render(v)) {
                            dup += 1;
                        }
                    }
                }
                out.measured = dup as f64;
                out.unit = "duplicates".to_string();
                out.passed = dup == 0;
                out.detail = format!("{} duplicates in `{col}`", dup);
            }
            Expr::ColumnTypeIs { ty } => {
                let Some(col) = self.target.column_name() else {
                    return out.refuse("a column expression needs a column target");
                };
                let mut bad = 0usize;
                let mut seen = 0usize;
                for row in &ds.rows {
                    if let Some(v) = row.get(col).filter(|v| !v.is_null()) {
                        seen += 1;
                        if ColumnType::of(Some(v)) != *ty {
                            bad += 1;
                        }
                    }
                }
                out.measured = bad as f64;
                out.unit = "violations".to_string();
                out.passed = bad == 0;
                out.detail = format!("{seen} values in `{col}`, {bad} are not `{}`", ty.as_str());
            }
            Expr::ReferentialIntegrity {
                left,
                right,
                min_hit_rate,
            } => {
                let right_values: BTreeSet<String> = ds
                    .rows
                    .iter()
                    .filter_map(|r| r.get(right).filter(|v| !v.is_null()).map(render))
                    .collect();
                let mut checked = 0usize;
                let mut hit = 0usize;
                for row in &ds.rows {
                    if let Some(v) = row.get(left).filter(|v| !v.is_null()) {
                        checked += 1;
                        if right_values.contains(&render(v)) {
                            hit += 1;
                        }
                    }
                }
                let rate = if checked == 0 {
                    1.0
                } else {
                    hit as f64 / checked as f64
                };
                out.measured = rate;
                out.unit = "fraction".to_string();
                out.passed = rate >= *min_hit_rate;
                out.detail =
                    format!("{hit}/{checked} `{left}` values found in `{right}` ({rate:.4})");
            }
            Expr::Freshness {
                column,
                max_age_secs,
            } => {
                let newest = ds
                    .rows
                    .iter()
                    .filter_map(|r| r.get(column))
                    .filter_map(timestamp)
                    .max();
                match newest {
                    Some(ts) => {
                        let age = ds.now_unix.saturating_sub(ts);
                        out.measured = age as f64;
                        out.unit = "seconds".to_string();
                        out.passed = age <= *max_age_secs;
                        out.detail =
                            format!("newest `{column}` is {age}s old (max {max_age_secs}s)");
                    }
                    None => out.refuse(&format!("no timestamp value in `{column}`")),
                }
            }
            Expr::IndexTermExists {
                term,
                df_min,
                df_max,
            } => {
                let Some(index) = &ds.index else {
                    return out.refuse("no index view in this dataset");
                };
                match index.term_df(term) {
                    Some(df) => {
                        out.measured = df as f64;
                        out.unit = "documents".to_string();
                        out.passed = df >= *df_min && df_max.is_none_or(|m| df <= m);
                        out.detail = format!("term `{term}` has df {df}");
                    }
                    None => out.refuse(&format!("term `{term}` is not in the term directory")),
                }
            }
            Expr::TermDirectoryDocCountAgrees => {
                let Some(index) = &ds.index else {
                    return out.refuse("no index view in this dataset");
                };
                let (docs, tokens) = index.segment_totals();
                out.measured = index.directory.n_docs as f64;
                out.unit = "documents".to_string();
                out.passed =
                    docs == index.directory.n_docs && tokens == index.directory.total_tokens;
                out.detail = format!(
                    "directory says {} docs / {} tokens; segments say {docs} / {tokens}",
                    index.directory.n_docs, index.directory.total_tokens
                );
            }
            Expr::PostingCompleteness => {
                let Some(index) = &ds.index else {
                    return out.refuse("no index view in this dataset");
                };
                let missing = index.missing_segments();
                let bad_ordinals = index.bad_bucket_ordinals();
                out.measured = (missing + bad_ordinals) as f64;
                out.unit = "defects".to_string();
                out.passed = missing == 0 && bad_ordinals == 0;
                out.detail = format!(
                    "{missing} missing segment chunks, {bad_ordinals} out-of-range ordinals"
                );
            }
            Expr::ManifestFaceDigestsMatchSealed => {
                let Some(index) = &ds.index else {
                    return out.refuse("no index view in this dataset");
                };
                let Some(sealed) = &index.manifest else {
                    return out.refuse("no sealed manifest in this index view");
                };
                match index.recomputed_manifest() {
                    Some(now) => {
                        out.measured = face_mismatches(sealed, now) as f64;
                        out.unit = "faces".to_string();
                        out.passed = *now == *sealed;
                        out.detail =
                            format!("sealed state {} vs recomputed {}", sealed.state, now.state);
                    }
                    None => out.refuse("the index's refs could not be resolved"),
                }
            }
            Expr::IndexFreshness => {
                let Some(index) = &ds.index else {
                    return out.refuse("no index view in this dataset");
                };
                out.measured = if index.is_fresh() { 1.0 } else { 0.0 };
                out.unit = "bool".to_string();
                out.passed = index.is_fresh();
                out.detail = format!(
                    "directory bound to head: {}, posting pack bound: {}",
                    index.directory.head == index.head,
                    index.pack_bound_to_head
                );
            }
            Expr::DocumentJsonSchema { schema } => {
                let mut bad = Vec::new();
                for (i, doc) in ds.rows.iter().enumerate() {
                    let value = Value::Object(doc.clone().into_iter().collect());
                    let errors = schema.errors(&value);
                    if !errors.is_empty() {
                        bad.push(format!("row {i}: {}", errors.join("; ")));
                    }
                }
                out.measured = bad.len() as f64;
                out.unit = "documents".to_string();
                out.passed = bad.is_empty();
                out.detail = if bad.is_empty() {
                    format!("{} documents validate", ds.rows.len())
                } else {
                    bad.join(" | ")
                };
            }
            Expr::DatasetUnchangedFrom {
                digest,
                max_distance,
            } => {
                let Some(base) = &ds.baseline else {
                    return out.refuse("no baseline profile in this dataset");
                };
                let now = TableProfile::from_rows(&ds.name, &ds.rows, &ds.dataset_digest);
                let report = drift::profile_diff_with_threshold(base, &now, *max_distance);
                out.measured = report.max_distance();
                out.unit = "distance".to_string();
                out.passed =
                    base.manifest_digest == *digest && report.verdict == DriftVerdict::Stable;
                out.detail = format!(
                    "baseline {} (expected {digest}), max distance {:.4}, threshold {max_distance}",
                    base.manifest_digest,
                    report.max_distance()
                );
            }
        }
    }
}

impl Outcome {
    fn refuse(&mut self, why: &str) {
        self.passed = false;
        self.measured = f64::NAN;
        self.detail = format!("refused: {why}");
    }
}

fn face_mismatches(a: &OntologyManifest, b: &OntologyManifest) -> usize {
    let mut n = usize::from(a.state != b.state);
    for face in ["rows", "edges", "posting", "counts", "log"] {
        if a.face(face) != b.face(face) {
            n += 1;
        }
    }
    n
}

/// Render a JSON value as the text expectations compare: strings as themselves, scalars by
/// their JSON spelling, containers as canonical JSON.
#[must_use]
pub fn render(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A JSON value as a number, when it is one (a numeric string counts).
#[must_use]
pub fn numeric(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

/// A JSON value as a unix-second timestamp: a number, a numeric string, or RFC 3339.
#[must_use]
pub fn timestamp(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().filter(|x| *x >= 0.0).map(|x| x as u64)),
        Value::String(s) => {
            if let Ok(n) = s.parse::<u64>() {
                return Some(n);
            }
            chrono::DateTime::parse_from_rfc3339(s)
                .ok()
                .and_then(|d| u64::try_from(d.timestamp()).ok())
        }
        _ => None,
    }
}

/// The result of one expectation.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    /// The expectation's id (unique inside a run).
    pub expectation: String,
    /// The target's slug.
    pub target: String,
    /// The expression's name.
    pub expr: String,
    /// How the failure is treated.
    pub severity: Severity,
    /// Whether it passed.
    pub passed: bool,
    /// The measured value (the null fraction, the row count, the df, ...), `NaN` when refused.
    pub measured: f64,
    /// The unit of [`Outcome::measured`].
    pub unit: String,
    /// A human-readable account of what was seen.
    pub detail: String,
}

/// A named set of expectations: the suite a checkpoint runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExpectationSet {
    /// The suite's name.
    pub name: String,
    /// Its expectations.
    pub expectations: Vec<Expectation>,
    /// The closed per-feature type catalogue the run consults beside the expectations.
    ///
    /// Defaulted on deserialisation, so a suite written before the catalogue existed reads
    /// with an empty one (which checks nothing).
    #[serde(default)]
    pub catalogue: TypeCatalogue,
}

impl ExpectationSet {
    /// A suite with no type catalogue.
    #[must_use]
    pub fn new(name: impl Into<String>, expectations: Vec<Expectation>) -> Self {
        ExpectationSet {
            name: name.into(),
            expectations,
            catalogue: TypeCatalogue::new(),
        }
    }

    /// The same suite with a closed type catalogue attached.
    #[must_use]
    pub fn with_catalogue(mut self, catalogue: TypeCatalogue) -> Self {
        self.catalogue = catalogue;
        self
    }
    /// The digest over the set: expectation JSON sorted by id, so the order of the vector is
    /// not part of the identity.
    #[must_use]
    pub fn digest(&self) -> String {
        let mut lines: Vec<String> = self
            .expectations
            .iter()
            .map(|e| format!("{}\t{}", e.id(), e.digest()))
            .collect();
        lines.sort_unstable();
        // An empty catalogue adds no line, so every suite written before it existed keeps its
        // digest (and its recorded runs stay `already_ran`).
        if !self.catalogue.is_empty() {
            lines.push(format!("catalogue\t{}", self.catalogue.digest()));
        }
        sha256_hex(lines.join("\n").as_bytes())
    }
    /// Run every expectation against `ds` at `started_at` (unix seconds).
    ///
    /// The catalogue, when one is declared, is checked over the dataset's rows as well: its
    /// findings are the run's structured type anomalies.
    #[must_use]
    pub fn validate(&self, ds: &Dataset, started_at: u64) -> ValidationRun {
        let mut outcomes = Vec::with_capacity(self.expectations.len());
        let mut ids: BTreeMap<String, u32> = BTreeMap::new();
        for expectation in &self.expectations {
            let mut outcome = expectation.evaluate(ds);
            let n = ids.entry(outcome.expectation.clone()).or_insert(0);
            *n += 1;
            if *n > 1 {
                outcome.expectation = format!("{}#{n}", outcome.expectation);
            }
            outcomes.push(outcome);
        }
        let type_anomalies = self.catalogue.check_rows(&ds.name, &ds.rows);
        ValidationRun {
            target: ds.name.clone(),
            suite_name: self.name.clone(),
            config_digest: self.digest(),
            dataset_digest: if ds.dataset_digest.is_empty() {
                "unknown".to_string()
            } else {
                ds.dataset_digest.clone()
            },
            started_at,
            finished_at: started_at,
            outcomes,
            type_anomalies,
        }
    }
}

/// One validation run: the suite, the dataset version, and every outcome.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidationRun {
    /// What was checked (a table, an index shard, a collection).
    pub target: String,
    /// The suite's name.
    pub suite_name: String,
    /// The expectation set's digest.
    pub config_digest: String,
    /// The manifest/profile digest of the dataset that was checked.
    pub dataset_digest: String,
    /// When the run started (unix seconds).
    pub started_at: u64,
    /// When the run finished (unix seconds).
    pub finished_at: u64,
    /// One outcome per expectation.
    pub outcomes: Vec<Outcome>,
    /// The type catalogue's findings, in addition to the outcomes' (empty when no catalogue
    /// is declared or every value matches it).
    pub type_anomalies: Vec<Anomaly>,
}

impl ValidationRun {
    /// The run's fingerprint: suite `validation`, the target, the instrument, the expectation
    /// set's digest, the dataset's digest.
    #[must_use]
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::new(
            SUITE,
            &self.target,
            INSTRUMENT,
            &self.config_digest,
            &self.dataset_digest,
        )
    }
    /// The run id: `validation:<target>:<fingerprint key prefix>`.
    #[must_use]
    pub fn run_id(&self) -> String {
        let key = self.fingerprint().key();
        format!("{SUITE}:{}:{}", self.target, &key[..16])
    }
    /// How many outcomes passed.
    #[must_use]
    pub fn passed(&self) -> usize {
        self.outcomes.iter().filter(|o| o.passed).count()
    }
    /// How many findings failed at `fail` severity: failed outcomes plus the type
    /// catalogue's `fail` anomalies.
    #[must_use]
    pub fn failed(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| !o.passed && o.severity == Severity::Fail)
            .count()
            + self
                .type_anomalies
                .iter()
                .filter(|a| a.severity == Severity::Fail)
                .count()
    }
    /// How many findings failed at `warn` severity.
    #[must_use]
    pub fn warnings(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| !o.passed && o.severity == Severity::Warn)
            .count()
            + self
                .type_anomalies
                .iter()
                .filter(|a| a.severity == Severity::Warn)
                .count()
    }
    /// The pass fraction of every finding, in `[0, 1]`: passed outcomes over outcomes plus the
    /// type catalogue's anomalies.
    #[must_use]
    pub fn score(&self) -> f64 {
        let findings = self.outcomes.len() + self.type_anomalies.len();
        if findings == 0 {
            return 1.0;
        }
        self.passed() as f64 / findings as f64
    }
    /// Every anomaly the run found: the failed outcomes as records, then the type
    /// catalogue's own.
    #[must_use]
    pub fn anomalies(&self) -> Vec<Anomaly> {
        let mut anomalies: Vec<Anomaly> = self
            .outcomes
            .iter()
            .filter_map(Anomaly::from_outcome)
            .collect();
        anomalies.extend(self.type_anomalies.iter().cloned());
        anomalies
    }
    /// The anomalies at one severity.
    #[must_use]
    pub fn anomalies_by_severity(&self, severity: Severity) -> Vec<Anomaly> {
        self.anomalies()
            .into_iter()
            .filter(|a| a.severity == severity)
            .collect()
    }
    /// The anomalies carrying one reason code.
    #[must_use]
    pub fn anomalies_by_reason(&self, reason: AnomalyReason) -> Vec<Anomaly> {
        self.anomalies()
            .into_iter()
            .filter(|a| a.reason == reason)
            .collect()
    }
    /// `completed` when no failing expectation failed, `failed` otherwise.
    #[must_use]
    pub fn status(&self) -> &'static str {
        if self.failed() == 0 {
            "completed"
        } else {
            "failed"
        }
    }

    /// The experiment records this run is: one run plus two metrics per outcome.
    #[must_use]
    pub fn to_records(&self) -> Vec<Record> {
        let fingerprint = self.fingerprint();
        let run_id = self.run_id();
        let mut run = RunRecord::new(run_id.clone(), &fingerprint, SUITE, &self.suite_name);
        run.started_at = Some(self.started_at);
        run.finished_at = Some(self.finished_at);
        run.status = self.status().to_string();
        run.score = Some(self.score());
        run.score_units = Some("pass_fraction".to_string());
        run.n_attempts =
            u32::try_from(self.outcomes.len() + self.type_anomalies.len()).unwrap_or(u32::MAX);
        let mut records = vec![Record::Run(run)];
        for (i, outcome) in self.outcomes.iter().enumerate() {
            let mut pass = MetricRecord::new(
                &run_id,
                RecordKind::Run,
                &format!("{}.pass", outcome.expectation),
                if outcome.passed { 1.0 } else { 0.0 },
            );
            pass.unit = Some("bool".to_string());
            pass.higher_is_better = Some(true);
            pass.step = Some(i as i64);
            records.push(Record::Metric(pass));

            if outcome.measured.is_finite() {
                let mut measured = MetricRecord::new(
                    &run_id,
                    RecordKind::Run,
                    &format!("{}.measured", outcome.expectation),
                    outcome.measured,
                );
                measured.unit = Some(outcome.unit.clone());
                measured.step = Some(i as i64);
                records.push(Record::Metric(measured));
            }
        }
        for (j, anomaly) in self.type_anomalies.iter().enumerate() {
            let mut record = MetricRecord::new(
                &run_id,
                RecordKind::Run,
                &format!("anomaly.{j}.{}", anomaly.code()),
                1.0,
            );
            record.unit = Some("bool".to_string());
            record.step = Some((self.outcomes.len() + j) as i64);
            record.payload = serde_json::to_string(anomaly).ok();
            records.push(Record::Metric(record));
        }
        records
    }

    /// Write the run through the one experiment writer. Returns the fingerprint.
    ///
    /// The stream is the fingerprint's key, so a reader's `already_ran` (a prefix query on the
    /// stream) finds exactly this run's records.
    ///
    /// # Errors
    /// Returns an error when the lake or the event log cannot be written.
    pub fn record(&self, writer: &mut ExperimentRecordWriter) -> std::io::Result<String> {
        let fingerprint = self.fingerprint();
        writer.append_records(&fingerprint.key(), &self.to_records())?;
        Ok(fingerprint.key())
    }
}

/// The input an expectation is checked against.
#[derive(Clone, Debug, Default)]
pub struct Dataset {
    /// The table/collection/shard name.
    pub name: String,
    /// The rows or documents.
    pub rows: Vec<Row>,
    /// The digest of the dataset version (a manifest digest when there is one).
    pub dataset_digest: String,
    /// The sealed ontology account, when the dataset is a sealed lake.
    pub manifest: Option<OntologyManifest>,
    /// The search-index view, when the dataset is an index shard.
    pub index: Option<IndexView>,
    /// An earlier profile, for [`Expr::DatasetUnchangedFrom`].
    pub baseline: Option<TableProfile>,
    /// The clock freshness checks are made against (unix seconds).
    pub now_unix: u64,
}

impl Dataset {
    /// A dataset of rows.
    #[must_use]
    pub fn rows(name: impl Into<String>, rows: Vec<Row>) -> Self {
        Dataset {
            name: name.into(),
            rows,
            ..Dataset::default()
        }
    }
    /// Set the dataset version digest.
    #[must_use]
    pub fn with_digest(mut self, digest: impl Into<String>) -> Self {
        self.dataset_digest = digest.into();
        self
    }
    /// Set the sealed manifest.
    #[must_use]
    pub fn with_manifest(mut self, manifest: OntologyManifest) -> Self {
        self.manifest = Some(manifest);
        self
    }
    /// Set the index view.
    #[must_use]
    pub fn with_index(mut self, index: IndexView) -> Self {
        self.index = Some(index);
        self
    }
    /// Set the baseline profile.
    #[must_use]
    pub fn with_baseline(mut self, baseline: TableProfile) -> Self {
        self.baseline = Some(baseline);
        self
    }
    /// Set the clock freshness checks use.
    #[must_use]
    pub fn at(mut self, now_unix: u64) -> Self {
        self.now_unix = now_unix;
        self
    }
}

#[cfg(test)]
mod inline_tests {
    use super::*;
    use serde_json::json;

    fn row(pairs: &[(&str, Value)]) -> Row {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn row_expectations_measure_what_they_claim() {
        let ds = Dataset::rows(
            "t",
            vec![
                row(&[("n", json!(1)), ("s", json!("a"))]),
                row(&[("n", json!(2)), ("s", json!("b"))]),
                row(&[("s", json!(null))]),
            ],
        );
        let count = Expectation::new(Target::table("t"), Expr::RowCountBetween { min: 2, max: 4 });
        assert!(count.evaluate(&ds).passed);
        let too_many =
            Expectation::new(Target::table("t"), Expr::RowCountBetween { min: 4, max: 9 });
        assert!(!too_many.evaluate(&ds).passed);

        let not_null = Expectation::new(
            Target::column("t", "n"),
            Expr::ColumnNotNullFractionAtLeast { min: 0.5 },
        );
        let outcome = not_null.evaluate(&ds);
        assert!(outcome.passed, "2 of 3 rows carry n");
        assert!((outcome.measured - 2.0 / 3.0).abs() < 1e-9);

        let uniq = Expectation::new(Target::column("t", "n"), Expr::ColumnUnique);
        assert!(uniq.evaluate(&ds).passed);
        let set = Expectation::new(
            Target::column("t", "s"),
            Expr::ColumnValuesInSet {
                values: ["a".to_string(), "b".to_string()].into(),
            },
        );
        assert!(
            set.evaluate(&ds).passed,
            "null is not a member and not a violation"
        );
        let regex = Expectation::new(
            Target::column("t", "s"),
            Expr::ColumnMatchesRegex {
                pattern: "^[ab]$".to_string(),
            },
        );
        assert!(regex.evaluate(&ds).passed);
    }

    #[test]
    fn severity_decides_the_run_status() {
        let ds = Dataset::rows("t", vec![row(&[("n", json!(1))])]);
        let warn = ExpectationSet::new(
            "warn",
            vec![Expectation::warning(
                Target::table("t"),
                Expr::RowCountBetween { min: 5, max: 9 },
            )],
        );
        let run = warn.validate(&ds, 1);
        assert_eq!(run.status(), "completed");
        assert_eq!(run.warnings(), 1);
        assert_eq!(run.failed(), 0);

        let fail = ExpectationSet::new(
            "fail",
            vec![Expectation::new(
                Target::table("t"),
                Expr::RowCountBetween { min: 5, max: 9 },
            )],
        );
        assert_eq!(fail.validate(&ds, 1).status(), "failed");
    }

    #[test]
    fn the_set_digest_is_order_independent_and_the_run_maps_to_records() {
        let a = Expectation::new(Target::table("t"), Expr::RowCountBetween { min: 1, max: 2 });
        let b = Expectation::new(Target::column("t", "x"), Expr::ColumnUnique);
        let one = ExpectationSet::new("s", vec![a.clone(), b.clone()]);
        let two = ExpectationSet::new("s", vec![b, a]);
        assert_eq!(one.digest(), two.digest());

        let ds = Dataset::rows("t", vec![row(&[("x", json!("v"))])]).with_digest("ds-digest");
        let run = one.validate(&ds, 10);
        let records = run.to_records();
        assert!(matches!(records[0], Record::Run(_)));
        assert_eq!(records.len(), 1 + 2 * run.outcomes.len());
        let fp = run.fingerprint();
        assert_eq!(fp.suite, SUITE);
        assert_eq!(fp.dataset_digest, "ds-digest");
        assert_eq!(fp.config_digest, one.digest());
        assert_eq!(run.run_id(), format!("validation:t:{}", &fp.key()[..16]));
    }

    #[test]
    fn timestamps_parse_from_numbers_strings_and_rfc3339() {
        assert_eq!(timestamp(&json!(1_700_000_000)), Some(1_700_000_000));
        assert_eq!(timestamp(&json!("1700000000")), Some(1_700_000_000));
        assert_eq!(
            timestamp(&json!("2023-11-14T22:13:20Z")),
            Some(1_700_000_000)
        );
        assert_eq!(timestamp(&json!("not a time")), None);
    }
}
