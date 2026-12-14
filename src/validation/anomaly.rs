//! Anomaly records and the closed type catalogue.
//!
//! The shape is taken from TFDV's `AnomalyProto` (Apache-2.0): an anomaly is a typed record -
//! the feature path it is about, a severity, a reason code and the evidence that produced it -
//! never a sentence to be parsed later. The catalogue is the other half of TFDV's schema idea:
//! every checked feature has a declared set of types, and a value whose type is outside that set
//! is itself an anomaly rather than a guess.
//!
//! ## The record
//!
//! ```text
//! Anomaly { path, severity, reason, evidence }
//! path     = the feature path, e.g. "users.email" or "source:clicks.au"
//! severity = fail | warn                      (the run's existing Severity)
//! reason   = AnomalyReason                   (a closed enum, below)
//! evidence = Evidence                       (named, typed fields - numbers, counts, text)
//! ```
//!
//! `AnomalyReason` is closed on purpose: a reason that is not a variant cannot be written, and
//! [`AnomalyReason::ALL`] enumerates every one. [`Evidence`] is a map of named
//! [`EvidenceValue`]s, so a reader asks for `evidence.as_number("psi")` or
//! `evidence.get("observed_type")` instead of matching on prose.
//!
//! ## The closed type catalogue
//!
//! [`TypeCatalogue`] declares, per table and column, the set of [`ColumnType`]s that column may
//! hold. [`ColumnType`] is the member set, and it is closed at compile time: the six JSON types
//! plus null, enumerated by [`ColumnType::ALL`]. A declaration can only name members of that
//! set, so no configuration value can introduce a seventh type - adding one is a code change to
//! the enum (its `of`, `as_str` and `ALL`), reviewed like any other. `check_rows` reads a table
//! against the declarations and answers with anomalies:
//!
//! * a value whose type is not declared for its column - one record per (column, observed type),
//!   carrying the declared set, the observed type, how many rows violated it and the first row;
//! * a column that appears in the rows but has no declaration - one record per column.
//!
//! The catalogue is a `BTreeMap` of `BTreeMap` of `BTreeSet`, so its digest is order-free and a
//! declaration's change is visible in the expectation set's digest.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use super::{ColumnType, Outcome, Row, Severity};
use crate::experiment::schema::sha256_hex;

/// Why an anomaly was raised: the closed reason-code catalogue.
///
/// The set is enumerable at compile time ([`AnomalyReason::ALL`]) and serialised by its stable
/// snake-case code. A reason outside this enum cannot be written, which is what keeps a record
/// queryable: every consumer can match every code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnomalyReason {
    /// A declared expectation did not pass.
    ExpectationFailed,
    /// A value's type is outside its feature's declared type set.
    TypeMismatch,
    /// A feature in the data has no declared type.
    UndeclaredFeature,
    /// A score distribution shifted beyond the pre-registered PSI threshold.
    DistributionShift,
    /// A ranking moved beyond the pre-registered rank-AUC delta.
    RankingMoved,
    /// A source has rows on one side of a comparison only.
    OneSidedSource,
}

impl AnomalyReason {
    /// Every reason code, in declaration order.
    pub const ALL: [AnomalyReason; 6] = [
        AnomalyReason::ExpectationFailed,
        AnomalyReason::TypeMismatch,
        AnomalyReason::UndeclaredFeature,
        AnomalyReason::DistributionShift,
        AnomalyReason::RankingMoved,
        AnomalyReason::OneSidedSource,
    ];

    /// The stable code written in the record.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            AnomalyReason::ExpectationFailed => "expectation_failed",
            AnomalyReason::TypeMismatch => "type_mismatch",
            AnomalyReason::UndeclaredFeature => "undeclared_feature",
            AnomalyReason::DistributionShift => "distribution_shift",
            AnomalyReason::RankingMoved => "ranking_moved",
            AnomalyReason::OneSidedSource => "one_sided_source",
        }
    }

    /// The reason an outcome's expression carries.
    ///
    /// The mapping is closed over the expression names the validation face writes: the
    /// stability reads have their own reasons, and every other expression is a failed
    /// expectation.
    #[must_use]
    pub fn of_expr(expr: &str) -> Self {
        match expr {
            "population_stability" | "stability" => AnomalyReason::DistributionShift,
            "rank_ordered_auc" => AnomalyReason::RankingMoved,
            "source_present" => AnomalyReason::OneSidedSource,
            _ => AnomalyReason::ExpectationFailed,
        }
    }
}

/// One typed evidence value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum EvidenceValue {
    /// A measured statistic (a PSI, a distance, a fraction).
    Number(f64),
    /// A cardinality (rows, violations).
    Count(u64),
    /// A name or a rendered value.
    Text(String),
    /// A flag.
    Bool(bool),
}

/// The evidence a record carries: named, typed fields. Insertion order is not part of it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Evidence {
    fields: BTreeMap<String, EvidenceValue>,
}

impl Evidence {
    /// Empty evidence.
    #[must_use]
    pub fn new() -> Self {
        Evidence {
            fields: BTreeMap::new(),
        }
    }

    /// Add a measured number.
    #[must_use]
    pub fn number(mut self, key: &str, value: f64) -> Self {
        self.fields
            .insert(key.to_string(), EvidenceValue::Number(value));
        self
    }

    /// Add a count.
    #[must_use]
    pub fn count(mut self, key: &str, value: u64) -> Self {
        self.fields
            .insert(key.to_string(), EvidenceValue::Count(value));
        self
    }

    /// Add a text field.
    #[must_use]
    pub fn text(mut self, key: &str, value: impl Into<String>) -> Self {
        self.fields
            .insert(key.to_string(), EvidenceValue::Text(value.into()));
        self
    }

    /// Add a flag.
    #[must_use]
    pub fn bool(mut self, key: &str, value: bool) -> Self {
        self.fields
            .insert(key.to_string(), EvidenceValue::Bool(value));
        self
    }

    /// One field.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&EvidenceValue> {
        self.fields.get(key)
    }

    /// One field as a number.
    #[must_use]
    pub fn as_number(&self, key: &str) -> Option<f64> {
        match self.fields.get(key) {
            Some(EvidenceValue::Number(x)) => Some(*x),
            _ => None,
        }
    }

    /// One field as a count.
    #[must_use]
    pub fn as_count(&self, key: &str) -> Option<u64> {
        match self.fields.get(key) {
            Some(EvidenceValue::Count(x)) => Some(*x),
            _ => None,
        }
    }

    /// One field as text.
    #[must_use]
    pub fn as_text(&self, key: &str) -> Option<&str> {
        match self.fields.get(key) {
            Some(EvidenceValue::Text(x)) => Some(x),
            _ => None,
        }
    }

    /// Whether nothing is recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// The fields, in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &EvidenceValue)> {
        self.fields.iter()
    }
}

/// One structured anomaly: the feature path, the severity, the reason code and the evidence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Anomaly {
    /// The feature path the anomaly is about.
    pub path: String,
    /// How the anomaly is treated.
    pub severity: Severity,
    /// The closed reason code.
    pub reason: AnomalyReason,
    /// The typed evidence that produced it.
    pub evidence: Evidence,
}

impl Anomaly {
    /// An anomaly with empty evidence.
    #[must_use]
    pub fn new(path: impl Into<String>, severity: Severity, reason: AnomalyReason) -> Self {
        Anomaly {
            path: path.into(),
            severity,
            reason,
            evidence: Evidence::new(),
        }
    }

    /// The same anomaly with evidence attached.
    #[must_use]
    pub fn with_evidence(mut self, evidence: Evidence) -> Self {
        self.evidence = evidence;
        self
    }

    /// The stable reason code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        self.reason.code()
    }

    /// The anomaly a failed outcome is, `None` when the outcome passed.
    ///
    /// The path is the outcome's target, the severity and reason are its own, and the evidence
    /// carries the measured value (when finite), its unit and the expectation's id.
    #[must_use]
    pub fn from_outcome(outcome: &Outcome) -> Option<Self> {
        if outcome.passed {
            return None;
        }
        let mut evidence = Evidence::new().text("unit", &outcome.unit);
        if outcome.measured.is_finite() {
            evidence = evidence.number("measured", outcome.measured);
        }
        Some(
            Anomaly::new(
                outcome.target.clone(),
                outcome.severity,
                AnomalyReason::of_expr(&outcome.expr),
            )
            .with_evidence(evidence.text("expectation", &outcome.expectation)),
        )
    }
}

/// The closed per-feature type catalogue: table -> column -> the declared type set.
///
/// A declaration names a subset of [`ColumnType`], whose members are fixed at compile time.
/// The map is ordered at every level, so two catalogues with the same declarations have the
/// same digest whatever order they were built in.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TypeCatalogue {
    tables: BTreeMap<String, BTreeMap<String, BTreeSet<ColumnType>>>,
}

impl TypeCatalogue {
    /// An empty catalogue: every feature would be undeclared.
    #[must_use]
    pub fn new() -> Self {
        TypeCatalogue {
            tables: BTreeMap::new(),
        }
    }

    /// Whether nothing is declared.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// Declare the set of types `column` of `table` may hold.
    ///
    /// Re-declaring a column replaces its set. An empty set is a declaration no value can
    /// satisfy, which is the honest way to say "this column must not exist".
    pub fn declare(
        &mut self,
        table: impl Into<String>,
        column: impl Into<String>,
        allowed: impl IntoIterator<Item = ColumnType>,
    ) -> &mut Self {
        self.tables
            .entry(table.into())
            .or_default()
            .insert(column.into(), allowed.into_iter().collect());
        self
    }

    /// The declared set for one feature, `None` when it is not declared.
    #[must_use]
    pub fn declared(&self, table: &str, column: &str) -> Option<&BTreeSet<ColumnType>> {
        self.tables
            .get(table)
            .and_then(|columns| columns.get(column))
    }

    /// Every declared feature of one table, in column order.
    pub fn features(&self, table: &str) -> impl Iterator<Item = (&String, &BTreeSet<ColumnType>)> {
        self.tables.get(table).into_iter().flat_map(BTreeMap::iter)
    }

    /// The digest of the declarations: sorted `table<TAB>column<TAB>comma-separated types`.
    #[must_use]
    pub fn digest(&self) -> String {
        let mut lines = Vec::new();
        for (table, columns) in &self.tables {
            for (column, types) in columns {
                let mut names: Vec<&str> = types.iter().map(|t| t.as_str()).collect();
                names.sort_unstable();
                lines.push(format!("{table}\t{column}\t{}", names.join(",")));
            }
        }
        lines.sort_unstable();
        sha256_hex(lines.join("\n").as_bytes())
    }

    /// Check a table's rows against the declarations for that table.
    ///
    /// Returns one [`AnomalyReason::TypeMismatch`] record per (column, observed type) that a
    /// declaration refuses - the declared set, the observed type, the violating row count and
    /// the first violating row in the evidence - and one [`AnomalyReason::UndeclaredFeature`]
    /// record per column that appears in the rows with no declaration for the table. Columns of
    /// other tables are not checked here.
    #[must_use]
    pub fn check_rows(&self, table: &str, rows: &[Row]) -> Vec<Anomaly> {
        let Some(features) = self.tables.get(table) else {
            return Vec::new();
        };
        let mut violations: BTreeMap<(&str, ColumnType), (u64, usize)> = BTreeMap::new();
        let mut seen: BTreeMap<&str, u64> = BTreeMap::new();
        for (i, row) in rows.iter().enumerate() {
            for (column, allowed) in features {
                let observed = ColumnType::of(row.get(column));
                if !allowed.contains(&observed) {
                    let entry = violations
                        .entry((column.as_str(), observed))
                        .or_insert((0, i));
                    entry.0 += 1;
                }
            }
            for column in row.keys() {
                *seen.entry(column.as_str()).or_insert(0) += 1;
            }
        }
        let mut anomalies = Vec::with_capacity(violations.len() + seen.len());
        for ((column, observed), (count, first_row)) in violations {
            let declared = &features[column];
            let expected: Vec<&str> = declared.iter().map(|t| t.as_str()).collect();
            anomalies.push(
                Anomaly::new(
                    format!("{table}.{column}"),
                    Severity::Fail,
                    AnomalyReason::TypeMismatch,
                )
                .with_evidence(
                    Evidence::new()
                        .text("observed_type", observed.as_str())
                        .text("expected_types", expected.join(","))
                        .count("rows", count)
                        .count("first_row", u64::try_from(first_row).unwrap_or(u64::MAX)),
                ),
            );
        }
        for (column, rows_with) in seen {
            if !features.contains_key(column) {
                anomalies.push(
                    Anomaly::new(
                        format!("{table}.{column}"),
                        Severity::Warn,
                        AnomalyReason::UndeclaredFeature,
                    )
                    .with_evidence(Evidence::new().count("rows", rows_with)),
                );
            }
        }
        anomalies
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(pairs: &[(&str, serde_json::Value)]) -> Row {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn the_reason_catalogue_is_closed_and_enumerable() {
        assert_eq!(AnomalyReason::ALL.len(), 6);
        let mut codes: Vec<&str> = AnomalyReason::ALL.iter().map(|r| r.code()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(
            codes.len(),
            AnomalyReason::ALL.len(),
            "every code is distinct"
        );
        for reason in AnomalyReason::ALL {
            let json = serde_json::to_string(&reason).expect("a reason serialises");
            let back: AnomalyReason = serde_json::from_str(&json).expect("and reads back");
            assert_eq!(back, reason);
            assert!(
                json.contains(reason.code()),
                "{json} carries {}",
                reason.code()
            );
        }
        assert_eq!(
            AnomalyReason::of_expr("population_stability"),
            AnomalyReason::DistributionShift
        );
        assert_eq!(
            AnomalyReason::of_expr("rank_ordered_auc"),
            AnomalyReason::RankingMoved
        );
        assert_eq!(
            AnomalyReason::of_expr("source_present"),
            AnomalyReason::OneSidedSource
        );
        assert_eq!(
            AnomalyReason::of_expr("column_unique"),
            AnomalyReason::ExpectationFailed
        );
    }

    #[test]
    fn the_type_catalogue_flags_a_value_outside_the_declared_set() {
        let mut catalogue = TypeCatalogue::new();
        catalogue.declare("users", "age", [ColumnType::Number, ColumnType::Null]);
        let rows = vec![
            row(&[("age", serde_json::json!(31))]),
            row(&[("age", serde_json::json!("old"))]),
            row(&[("age", serde_json::json!(null))]),
            row(&[("age", serde_json::json!(42.5))]),
            row(&[("age", serde_json::json!("older"))]),
        ];
        let anomalies = catalogue.check_rows("users", &rows);
        assert_eq!(
            anomalies.len(),
            1,
            "one record per (column, observed type): {anomalies:?}"
        );
        let a = &anomalies[0];
        assert_eq!(a.path, "users.age");
        assert_eq!(a.severity, Severity::Fail);
        assert_eq!(a.reason, AnomalyReason::TypeMismatch);
        assert_eq!(a.code(), "type_mismatch");
        assert_eq!(a.evidence.as_text("observed_type"), Some("string"));
        assert_eq!(a.evidence.as_text("expected_types"), Some("null,number"));
        assert_eq!(a.evidence.as_count("rows"), Some(2), "both strings counted");
        assert_eq!(
            a.evidence.as_count("first_row"),
            Some(1),
            "the first violating row"
        );
        // A column with no declaration is a different reason, and a table with no
        // declarations checks nothing.
        let undeclared =
            catalogue.check_rows("users", &[row(&[("nickname", serde_json::json!("bo"))])]);
        assert_eq!(undeclared.len(), 1);
        assert_eq!(undeclared[0].reason, AnomalyReason::UndeclaredFeature);
        assert_eq!(undeclared[0].severity, Severity::Warn);
        assert!(catalogue.check_rows("other", &rows).is_empty());
    }

    #[test]
    fn a_declared_null_only_column_reports_every_absent_value() {
        let mut catalogue = TypeCatalogue::new();
        catalogue.declare("t", "must_exist", [ColumnType::String]);
        let rows = vec![
            row(&[("other", serde_json::json!(1))]),
            row(&[("other", serde_json::json!(2))]),
        ];
        let anomalies = catalogue.check_rows("t", &rows);
        let mismatch = anomalies
            .iter()
            .find(|a| a.reason == AnomalyReason::TypeMismatch)
            .expect("an absent column reads as null, which the declaration refuses");
        assert_eq!(mismatch.evidence.as_text("observed_type"), Some("null"));
        assert_eq!(mismatch.evidence.as_count("rows"), Some(2));
    }

    #[test]
    fn the_catalogue_digest_is_order_free_and_reads_every_declaration() {
        let mut a = TypeCatalogue::new();
        a.declare("t", "x", [ColumnType::Number, ColumnType::Null]);
        a.declare("t", "y", [ColumnType::String]);
        let mut b = TypeCatalogue::new();
        b.declare("t", "y", [ColumnType::String]);
        b.declare("t", "x", [ColumnType::Null, ColumnType::Number]);
        assert_eq!(a.digest(), b.digest(), "declaration order is not identity");
        b.declare("t", "x", [ColumnType::Number]);
        assert_ne!(a.digest(), b.digest(), "a type set is identity");
        assert_eq!(a.declared("t", "x").map(BTreeSet::len), Some(2));
        assert!(a.declared("t", "z").is_none());
        assert!(TypeCatalogue::new().is_empty());
        assert!(!a.is_empty());
        assert_eq!(a.features("t").count(), 2);
    }

    #[test]
    fn the_member_set_is_the_column_type_enum() {
        assert_eq!(ColumnType::ALL.len(), 6);
        let mut names: Vec<&str> = ColumnType::ALL.iter().map(|t| t.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 6, "every member has one name");
        for ty in ColumnType::ALL {
            let value = match ty {
                ColumnType::Null => serde_json::Value::Null,
                ColumnType::Bool => serde_json::Value::Bool(true),
                ColumnType::Number => serde_json::json!(1),
                ColumnType::String => serde_json::json!("s"),
                ColumnType::Array => serde_json::json!([]),
                ColumnType::Object => serde_json::json!({}),
            };
            assert_eq!(ColumnType::of(Some(&value)), ty);
        }
    }
}
