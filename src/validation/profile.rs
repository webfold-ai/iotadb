//! The table profile: per column, the statfold accumulator summary.
//!
//! A profile is a record like any other measurement: it names the manifest digest it was
//! computed against, so a profile of a changed dataset is a different profile even when the
//! numbers happen to coincide.
//!
//! The accumulators are [`statfold`]'s, and they are monoids with an inverse:
//!
//! * [`Moments`] carries the numeric count, mean and variance (Welford, Chan merge);
//! * [`DdSketch`] carries the distribution as a relative-error quantile sketch.
//!
//! Count, nulls, distinct, min and max are ordinary monoids (sum, set union, min, max) kept
//! beside them. Distinct is exact here on purpose: a profile is a small, human-accepted
//! document, and an exact set makes the categorical distance in [`super::drift`] exact too.

use serde_json::{json, Value};
use statfold::{DdSketch, Moments};
use std::collections::{BTreeMap, BTreeSet};

use crate::experiment::schema::{sha256_hex, MetricRecord, RecordKind};

use super::{numeric, render, ColumnType, Row};

/// The relative error of the distribution sketch.
pub const SKETCH_ALPHA: f64 = 0.01;

/// One column's summary.
#[derive(Clone, Debug)]
pub struct ColumnProfile {
    /// The column's name.
    pub column: String,
    /// How many rows the column was observed on (every row: an absent column is a null).
    pub count: u64,
    /// How many of those were null or absent.
    pub nulls: u64,
    /// The distinct non-null values, rendered as text (exact, so it merges by union).
    pub distinct: BTreeSet<String>,
    /// How many non-null values of each JSON type were seen (a monoid: sum per type).
    pub types: BTreeMap<String, u64>,
    /// The smallest non-null value (numeric order when both sides are numeric, else lexical).
    pub min: Option<String>,
    /// The largest non-null value.
    pub max: Option<String>,
    /// The numeric moments.
    pub moments: Moments,
    /// The distribution sketch.
    pub sketch: DdSketch,
}

impl ColumnProfile {
    /// An empty profile for `column`.
    #[must_use]
    pub fn new(column: impl Into<String>) -> Self {
        ColumnProfile {
            column: column.into(),
            count: 0,
            nulls: 0,
            distinct: BTreeSet::new(),
            types: BTreeMap::new(),
            min: None,
            max: None,
            moments: Moments::new(),
            sketch: DdSketch::new(SKETCH_ALPHA),
        }
    }

    /// Fold one observation.
    pub fn push(&mut self, value: Option<&Value>) {
        self.count += 1;
        let Some(value) = value.filter(|v| !v.is_null()) else {
            self.nulls += 1;
            return;
        };
        *self
            .types
            .entry(ColumnType::of(Some(value)).as_str().to_string())
            .or_insert(0) += 1;
        let text = render(value);
        let ordered = OrderedValue(text.clone());
        self.min = Some(match self.min.take() {
            Some(prev) if OrderedValue(prev.clone()) <= ordered => prev,
            _ => text.clone(),
        });
        self.max = Some(match self.max.take() {
            Some(prev) if OrderedValue(prev.clone()) >= ordered => prev,
            _ => text.clone(),
        });
        self.distinct.insert(text);
        if let Some(x) = numeric(value) {
            self.moments.push(x);
            let _ = self.sketch.insert(x);
        }
    }

    /// Merge another profile of the same column. Order-free: every component is a monoid.
    pub fn merge(&mut self, other: &ColumnProfile) {
        self.count += other.count;
        self.nulls += other.nulls;
        self.distinct.extend(other.distinct.iter().cloned());
        for (kind, n) in &other.types {
            *self.types.entry(kind.clone()).or_insert(0) += n;
        }
        self.min = min_ordered(self.min.take(), other.min.clone());
        self.max = max_ordered(self.max.take(), other.max.clone());
        self.moments.merge(&other.moments);
        let _ = self.sketch.merge(&other.sketch);
    }

    /// The non-null fraction.
    #[must_use]
    pub fn not_null_fraction(&self) -> f64 {
        if self.count == 0 {
            return 1.0;
        }
        (self.count - self.nulls) as f64 / self.count as f64
    }

    /// The dominant non-null type, or `null` for an all-null column.
    #[must_use]
    pub fn dominant_type(&self) -> ColumnType {
        if self.types.is_empty() {
            return ColumnType::Null;
        }
        let (name, _) = self
            .types
            .iter()
            .max_by_key(|(name, n)| (**n, std::cmp::Reverse(name.as_str())))
            .expect("types is not empty");
        match name.as_str() {
            "bool" => ColumnType::Bool,
            "number" => ColumnType::Number,
            "string" => ColumnType::String,
            "array" => ColumnType::Array,
            "object" => ColumnType::Object,
            _ => ColumnType::Null,
        }
    }

    /// The profile as JSON: the sketch is summarised by its quantiles, the moments by their
    /// statistics, so the document is readable and stable.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "column": self.column,
            "count": self.count,
            "nulls": self.nulls,
            "not_null_fraction": self.not_null_fraction(),
            "distinct": self.distinct.len(),
            "min": self.min,
            "max": self.max,
            "numeric": {
                "n": self.moments.n(),
                "mean": self.moments.mean(),
                "variance": self.moments.variance(),
                "std_dev": self.moments.std_dev(),
            },
            "sketch": {
                "alpha": self.sketch.alpha(),
                "count": self.sketch.count(),
                "p01": self.sketch.quantile(0.01),
                "p50": self.sketch.quantile(0.50),
                "p99": self.sketch.quantile(0.99),
            },
        })
    }
}

/// A value ordered numerically when both sides parse as numbers, lexically otherwise.
#[derive(Clone, Debug, PartialEq)]
struct OrderedValue(String);

impl PartialOrd for OrderedValue {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Eq for OrderedValue {}
impl Ord for OrderedValue {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self.0.parse::<f64>(), other.0.parse::<f64>()) {
            (Ok(a), Ok(b)) => a.partial_cmp(&b).unwrap_or(std::cmp::Ordering::Equal),
            _ => self.0.cmp(&other.0),
        }
    }
}

fn min_ordered(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if OrderedValue(b.clone()) < OrderedValue(a.clone()) {
            b
        } else {
            a
        }),
        (a, b) => a.or(b),
    }
}
fn max_ordered(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(if OrderedValue(b.clone()) > OrderedValue(a.clone()) {
            b
        } else {
            a
        }),
        (a, b) => a.or(b),
    }
}

/// One table's profile: the row count, every column's summary, and the manifest digest it was
/// computed against.
#[derive(Clone, Debug)]
pub struct TableProfile {
    /// The table's name.
    pub table: String,
    /// How many rows were profiled.
    pub row_count: u64,
    /// Column name → summary, sorted by name so the digest is order-free.
    pub columns: BTreeMap<String, ColumnProfile>,
    /// The digest of the dataset version the profile describes.
    pub manifest_digest: String,
}

impl TableProfile {
    /// Profile rows against a dataset digest.
    #[must_use]
    pub fn from_rows(
        table: impl Into<String>,
        rows: &[Row],
        manifest_digest: impl Into<String>,
    ) -> Self {
        let table = table.into();
        let manifest_digest = manifest_digest.into();
        // Every column of the table first, so a column that appears late still counts the
        // rows before it as nulls: the denominator is the row count for every column.
        let mut names: BTreeSet<String> = BTreeSet::new();
        for row in rows {
            names.extend(row.keys().cloned());
        }
        let mut columns: BTreeMap<String, ColumnProfile> = names
            .into_iter()
            .map(|name| (name.clone(), ColumnProfile::new(name)))
            .collect();
        for row in rows {
            for (name, profile) in &mut columns {
                profile.push(row.get(name));
            }
        }
        TableProfile {
            table,
            row_count: rows.len() as u64,
            columns,
            manifest_digest,
        }
    }

    /// Merge two profiles of the same table against the same manifest digest.
    #[must_use]
    pub fn merge(mut self, other: &TableProfile) -> Self {
        self.row_count += other.row_count;
        for (name, column) in &other.columns {
            self.columns
                .entry(name.clone())
                .and_modify(|c| c.merge(column))
                .or_insert_with(|| column.clone());
        }
        self
    }

    /// The profile as canonical JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut columns: Vec<Value> = self.columns.values().map(ColumnProfile::to_json).collect();
        columns.sort_by(|a, b| a["column"].as_str().cmp(&b["column"].as_str()));
        json!({
            "table": self.table,
            "row_count": self.row_count,
            "manifest_digest": self.manifest_digest,
            "columns": columns,
        })
    }

    /// The profile's digest: sha256 of its canonical JSON.
    #[must_use]
    pub fn digest(&self) -> String {
        sha256_hex(&serde_json::to_vec(&self.to_json()).unwrap_or_default())
    }

    /// The profile as a `metric` record: value = row count, payload = the profile's JSON.
    #[must_use]
    pub fn to_metric(&self, owner_id: &str) -> MetricRecord {
        let mut metric =
            MetricRecord::new(owner_id, RecordKind::Run, "profile", self.row_count as f64);
        metric.unit = Some("rows".to_string());
        metric.payload =
            Some(serde_json::to_string(&self.to_json()).unwrap_or_else(|_| "{}".to_string()));
        metric
    }

    /// One column's profile.
    #[must_use]
    pub fn column(&self, name: &str) -> Option<&ColumnProfile> {
        self.columns.get(name)
    }
}
