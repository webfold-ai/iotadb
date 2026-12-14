//! Generated expectations: a proposal a human accepts, edits or rejects.
//!
//! The idea is DataOps TestGen's: a table's profile already contains enough information to
//! *propose* its own data-quality tests. The proposal is a document, not a mutation: nothing is
//! enforced until it is accepted, and the accepted set is a versioned manifest face with its own
//! digest.
//!
//! The generated set is deliberately conservative:
//!
//! * row count within ±10% of what was observed;
//! * per column: the observed type, the observed non-null fraction, the observed value range
//!   (numeric) or value set / shape regex (string), and uniqueness when every value differed;
//! * nothing for an all-null column, which is noted instead.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;

use crate::experiment::schema::sha256_hex;
use crate::ontology_manifest::{seal_face, SealedFace};

use super::profile::TableProfile;
use super::{ColumnType, Expectation, ExpectationSet, Expr, Severity, Target};

/// A proposed expectation set: a document for review, not a check that runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Proposal {
    /// The table the proposal is about.
    pub table: String,
    /// The profile digest (or manifest digest) the proposal was generated against.
    pub against: String,
    /// The proposed expectations.
    pub expectations: Vec<Expectation>,
    /// What was deliberately not proposed, and why.
    pub notes: Vec<String>,
}

/// An accepted proposal: the versioned document that is enforced.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AcceptedSuite {
    /// The table the suite is about.
    pub table: String,
    /// The profile digest the suite was generated against.
    pub against: String,
    /// The digest of the proposal that was accepted.
    pub proposal_digest: String,
    /// The accepted expectations (possibly edited after generation).
    pub expectations: Vec<Expectation>,
}

impl Proposal {
    /// Propose a set from a profile.
    #[must_use]
    pub fn from_profile(profile: &TableProfile) -> Self {
        let mut expectations = Vec::new();
        let mut notes = Vec::new();
        let n = profile.row_count;
        let min_rows = n.saturating_mul(9) / 10;
        let max_rows = n.saturating_mul(11).div_ceil(10);
        expectations.push(Expectation::new(
            Target::table(&profile.table),
            Expr::RowCountBetween {
                min: min_rows,
                max: max_rows,
            },
        ));
        notes.push(format!(
            "row count proposed within 10% of the observed {n}: [{min_rows}, {max_rows}]"
        ));

        for column in profile.columns.values() {
            let ty = column.dominant_type();
            if ty == ColumnType::Null {
                notes.push(format!(
                    "column `{}`: all null, nothing proposed",
                    column.column
                ));
                continue;
            }
            let target = Target::column(&profile.table, &column.column);
            expectations.push(Expectation::new(target.clone(), Expr::ColumnTypeIs { ty }));
            let observed = (column.not_null_fraction() * 1000.0).floor() / 1000.0;
            expectations.push(Expectation::new(
                target.clone(),
                Expr::ColumnNotNullFractionAtLeast { min: observed },
            ));
            match ty {
                ColumnType::Number => {
                    if let (Some(lo), Some(hi)) = (
                        column.min.as_deref().and_then(|s| s.parse::<f64>().ok()),
                        column.max.as_deref().and_then(|s| s.parse::<f64>().ok()),
                    ) {
                        expectations.push(Expectation::new(
                            target.clone(),
                            Expr::ColumnBetween { min: lo, max: hi },
                        ));
                    }
                    if column.moments.n() > 1 && column.distinct.len() as u64 == column.moments.n()
                    {
                        expectations.push(Expectation::new(target.clone(), Expr::ColumnUnique));
                    }
                }
                ColumnType::String => {
                    let values: BTreeSet<String> = column.distinct.clone();
                    if values.len() <= 24 {
                        expectations.push(Expectation::new(
                            target.clone(),
                            Expr::ColumnValuesInSet { values },
                        ));
                    } else if !values.is_empty() {
                        expectations.push(Expectation::new(
                            target.clone(),
                            Expr::ColumnMatchesRegex {
                                pattern: shape_regex(&values),
                            },
                        ));
                    }
                    if column.distinct.len() as u64 == column.count - column.nulls {
                        expectations.push(Expectation::new(target.clone(), Expr::ColumnUnique));
                    }
                }
                _ => {}
            }
        }
        Proposal {
            table: profile.table.clone(),
            against: profile.manifest_digest.clone(),
            expectations,
            notes,
        }
    }

    /// The proposal's digest: sha256 over its canonical JSON.
    #[must_use]
    pub fn digest(&self) -> String {
        sha256_hex(&serde_json::to_vec(self).unwrap_or_default())
    }

    /// The proposal as JSON.
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Replace (or remove, with `None`) the expectation whose id is `id`. This is the "edits"
    /// half of accept / edit / reject: an edited proposal is a new document with a new digest.
    pub fn edit(&mut self, id: &str, replacement: Option<Expectation>) {
        let mut out = Vec::with_capacity(self.expectations.len());
        for expectation in std::mem::take(&mut self.expectations) {
            if expectation.id() == id {
                if let Some(new) = replacement.clone() {
                    out.push(new);
                }
            } else {
                out.push(expectation);
            }
        }
        self.expectations = out;
    }

    /// Accept the proposal as-is: the versioned suite that gets enforced.
    #[must_use]
    pub fn accept(self) -> AcceptedSuite {
        let proposal_digest = self.digest();
        AcceptedSuite {
            table: self.table,
            against: self.against,
            proposal_digest,
            expectations: self.expectations,
        }
    }
}

impl AcceptedSuite {
    /// The suite's digest: over (proposal digest, sorted expectations), so an edit changes it.
    #[must_use]
    pub fn digest(&self) -> String {
        self.to_expectation_set("accepted").digest()
    }

    /// The suite as an enforceable expectation set.
    #[must_use]
    pub fn to_expectation_set(&self, name: &str) -> ExpectationSet {
        ExpectationSet::new(name, self.expectations.clone())
    }

    /// The suite as a manifest face: one sorted JSON line per expectation, sealed with
    /// [`seal_face`], whose digest is the suite's identity in the sealed account.
    #[must_use]
    pub fn manifest_face(&self) -> SealedFace {
        let mut lines: Vec<String> = self
            .expectations
            .iter()
            .map(|e| serde_json::to_string(e).unwrap_or_default())
            .collect();
        lines.sort();
        lines.push(format!(
            "suite\t{}\t{}\t{}",
            self.digest(),
            self.table,
            self.against
        ));
        seal_face("validation.suite", lines)
    }

    /// The suite as JSON (the versioned document a manifest face commits).
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "table": self.table,
            "against": self.against,
            "proposal_digest": self.proposal_digest,
            "digest": self.digest(),
            "expectations": self.expectations,
        })
    }
}

impl Severity {
    /// The severity's stable name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Fail => "fail",
            Severity::Warn => "warn",
        }
    }
}

/// A regex describing the *shape* of the observed strings: the character classes present,
/// anchored and repeated. It is an alphabet check, not a grammar; the note says so.
fn shape_regex(values: &BTreeSet<String>) -> String {
    let (mut digit, mut lower, mut upper, mut space) = (false, false, false, false);
    let mut punct: BTreeSet<char> = BTreeSet::new();
    for value in values {
        for c in value.chars() {
            if c.is_ascii_digit() {
                digit = true;
            } else if c.is_ascii_lowercase() {
                lower = true;
            } else if c.is_ascii_uppercase() {
                upper = true;
            } else if c == ' ' {
                space = true;
            } else {
                punct.insert(c);
            }
        }
    }
    let mut classes = String::new();
    if digit {
        classes.push_str("0-9");
    }
    if lower {
        classes.push_str("a-z");
    }
    if upper {
        classes.push_str("A-Z");
    }
    if space {
        classes.push(' ');
    }
    for c in punct {
        classes.push_str(&regex::escape(&c.to_string()));
    }
    if classes.is_empty() {
        "^$".to_string()
    } else {
        format!("^[{classes}]+$")
    }
}
