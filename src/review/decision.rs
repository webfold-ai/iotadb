//! Decision-run records: the typed answers a decision endpoint returns.
//!
//! A decision endpoint answers a typed question with either a **choice** (a label and the
//! probability of every option) or a **`noul`** (how much of the question the endpoint could
//! not reach). Recording those answers is what turns a scored run into an auditable one: the
//! score says how the run went, the records say what the endpoint actually said.
//!
//! ## The shape is the endpoint's, not ours
//!
//! The contract here is the one the endpoint publishes (the decision-index kit's
//! `/v1/systemone` reply):
//!
//! ```text
//!   choice: {"type":"choice","choice":"<label>","probabilities":{"<label>":0.412345,...}}
//!   noul:   {"type":"noul","noul":0.734821}
//! ```
//!
//! Two things the endpoint's author insists on, and that this module keeps:
//!
//! - the `noul` number is **not a calibrated probability**. It is `1 − cone_fraction`
//!   restricted to the supplied criteria — how much of the question the fold could not reach.
//!   It is therefore recorded as [`TypedDecision::cone_residual`], under a name that cannot be
//!   read as a probability, and its doc says so.
//! - the probability row is what the endpoint sent. This module never re-normalises it; it
//!   checks that the row sums to one and **flags** a row that does not, keeping the raw
//!   answer either way.
//!
//! ## The raw answer is the evidence
//!
//! Every record keeps the answer JSON **verbatim**. The parsed fields are a convenience for
//! querying; the raw bytes are what a reader can check against the endpoint. A change to the
//! wire shape therefore cannot invalidate a record that was written under the old one.

use serde::{Deserialize, Serialize};

/// The type of a typed question.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionType {
    /// A choice among named options: the answer carries a label and a probability per option.
    Choice,
    /// A no-unknown-level question: the answer carries how much of the question was not
    /// reachable.
    Noul,
}

impl QuestionType {
    /// The type's stable key.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            QuestionType::Choice => "choice",
            QuestionType::Noul => "noul",
        }
    }
}

/// A run of a decision endpoint: who was asked, where, with what.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionRun {
    /// The run's identifier.
    pub id: String,
    /// The endpoint the run was pointed at.
    pub endpoint: String,
    /// The model string the endpoint reported.
    pub model: String,
    /// The suite that was run (the benchmark edition, the kit, the harness).
    pub suite: String,
    /// When the run started, epoch milliseconds.
    pub started_at_ms: u64,
}

/// One typed answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TypedDecision {
    /// The run the answer belongs to.
    pub run: String,
    /// The question's identifier.
    pub question_id: String,
    /// The question's type.
    pub question_type: QuestionType,
    /// The chosen label, verbatim, for a choice question.
    pub choice: Option<String>,
    /// The probability of every option, as delivered — label and float, in the order sent.
    pub probabilities: Vec<(String, f64)>,
    /// The unreachable fraction for a `noul` question.
    ///
    /// **This is not a calibrated probability.** It is `1 − cone_fraction` restricted to the
    /// supplied criteria: how much of the question the fold could not reach. It is named and
    /// documented as a residual so that nothing downstream reads it as a probability.
    pub cone_residual: Option<f64>,
    /// The answer JSON, verbatim — the evidence.
    pub raw: String,
    /// What is wrong with the answer, if anything. A row that does not sum to one, or a type
    /// this module does not know, is recorded with its raw answer and flagged here.
    pub defect: Option<String>,
}

impl TypedDecision {
    /// The probability of one option, if the answer carried one.
    #[must_use]
    pub fn probability_of(&self, label: &str) -> Option<f64> {
        self.probabilities
            .iter()
            .find(|(l, _)| l == label)
            .map(|(_, p)| *p)
    }

    /// Whether the answer is internally consistent: a choice's probability row sums to one
    /// (within a rounding step), and the chosen label is one of the options.
    #[must_use]
    pub fn is_consistent(&self) -> bool {
        self.defect.is_none()
    }
}

/// Why an answer could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// The answer was not valid JSON.
    Malformed(String),
    /// The answer carried a type this module does not know.
    UnknownType(String),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ParseError::Malformed(why) => write!(f, "the answer is not valid JSON: {why}"),
            ParseError::UnknownType(kind) => write!(f, "the answer has an unknown type: {kind}"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Parse one answer object into a typed decision.
///
/// The answer is recorded as it arrived. A row whose probabilities do not sum to one is
/// **flagged, not fixed**: re-normalising it here would make the evidence disagree with what
/// the endpoint said, which is the one thing an evidence record must never do.
pub fn parse_answer(run: &str, question_id: &str, raw: &str) -> Result<TypedDecision, ParseError> {
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| ParseError::Malformed(e.to_string()))?;
    let kind = value
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ParseError::Malformed("the answer carries no type".to_string()))?;
    let question_type = match kind {
        "choice" => QuestionType::Choice,
        "noul" => QuestionType::Noul,
        other => return Err(ParseError::UnknownType(other.to_string())),
    };

    let mut defect: Option<String> = None;
    let mut choice = None;
    let mut probabilities: Vec<(String, f64)> = Vec::new();
    let mut cone_residual = None;

    match question_type {
        QuestionType::Choice => {
            choice = value
                .get("choice")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if choice.is_none() {
                defect = Some("the choice answer carries no chosen label".into());
            }
            if let Some(map) = value.get("probabilities").and_then(|v| v.as_object()) {
                for (label, probability) in map {
                    let p = probability.as_f64().unwrap_or(f64::NAN);
                    if !p.is_finite() || !(0.0..=1.0).contains(&p) {
                        defect = Some(format!("the probability for {label:?} is not in [0,1]"));
                    }
                    probabilities.push((label.clone(), p));
                }
            } else {
                defect = Some("the choice answer carries no probability map".into());
            }
            if probabilities.is_empty() {
                defect = Some("the choice answer's probability map is empty".into());
            } else {
                let sum: f64 = probabilities.iter().map(|(_, p)| *p).sum();
                // Six-decimal rounding leaves a residue; a thousandth is generous enough for
                // that and tight enough to catch a real defect.
                if (sum - 1.0).abs() > 1e-3 {
                    defect = Some(format!("the probability row sums to {sum:.6}, not 1"));
                }
                if let Some(label) = &choice {
                    if !probabilities.iter().any(|(l, _)| l == label) {
                        defect = Some(format!(
                            "the chosen label {label:?} is not one of the options"
                        ));
                    }
                }
            }
        }
        QuestionType::Noul => match value.get("noul").and_then(|v| v.as_f64()) {
            Some(residual) if residual.is_finite() && (0.0..=1.0).contains(&residual) => {
                cone_residual = Some(residual);
            }
            Some(residual) => {
                defect = Some(format!("the noul residual {residual} is not in [0,1]"));
                cone_residual = Some(residual);
            }
            None => defect = Some("the noul answer carries no residual".into()),
        },
    }

    Ok(TypedDecision {
        run: run.to_string(),
        question_id: question_id.to_string(),
        question_type,
        choice,
        probabilities,
        cone_residual,
        raw: raw.to_string(),
        defect,
    })
}

/// A run's answers, grouped by question.
#[must_use]
pub fn answers_by_question<'a>(
    run: &DecisionRun,
    decisions: &'a [TypedDecision],
) -> Vec<&'a TypedDecision> {
    let mut out: Vec<&TypedDecision> = decisions.iter().filter(|d| d.run == run.id).collect();
    out.sort_by(|a, b| a.question_id.cmp(&b.question_id));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHOICE: &str = r#"{"type":"choice","choice":"how to parse a timestamp in rust","probabilities":{"how to parse a timestamp in rust":0.734821,"how to bake sourdough bread":0.142857,"who won the 1998 world cup":0.122322}}"#;
    const NOUL: &str = r#"{"type":"noul","noul":0.513}"#;

    #[test]
    fn a_choice_answer_is_parsed_into_its_label_and_its_probabilities() {
        let decision = parse_answer("run-1", "q1", CHOICE).unwrap();
        assert_eq!(decision.question_type, QuestionType::Choice);
        assert_eq!(
            decision.choice.as_deref(),
            Some("how to parse a timestamp in rust")
        );
        assert_eq!(decision.probabilities.len(), 3);
        assert_eq!(
            decision.probability_of("how to bake sourdough bread"),
            Some(0.142857)
        );
        assert!(
            decision.is_consistent(),
            "the row sums to one: {:?}",
            decision.defect
        );
        assert!(decision.cone_residual.is_none());
    }

    #[test]
    fn the_raw_answer_is_kept_verbatim() {
        let decision = parse_answer("run-1", "q1", CHOICE).unwrap();
        assert_eq!(decision.raw, CHOICE);
    }

    #[test]
    fn a_noul_answer_is_recorded_as_a_cone_residual_and_not_as_a_probability() {
        let decision = parse_answer("run-1", "q2", NOUL).unwrap();
        assert_eq!(decision.question_type, QuestionType::Noul);
        assert_eq!(decision.cone_residual, Some(0.513));
        assert!(decision.probabilities.is_empty());
        assert!(decision.choice.is_none());
        assert!(decision.is_consistent());
    }

    #[test]
    fn a_probability_row_that_does_not_sum_to_one_is_flagged_and_not_fixed() {
        let raw = r#"{"type":"choice","choice":"a","probabilities":{"a":0.5,"b":0.2}}"#;
        let decision = parse_answer("run-1", "q1", raw).unwrap();
        assert!(!decision.is_consistent());
        assert!(decision.defect.as_deref().unwrap_or("").contains("not 1"));
        // The numbers are exactly what arrived — nothing was re-normalised here.
        assert_eq!(decision.probability_of("a"), Some(0.5));
        assert_eq!(decision.probability_of("b"), Some(0.2));
        assert_eq!(decision.raw, raw);
    }

    #[test]
    fn a_chosen_label_that_is_not_one_of_the_options_is_flagged() {
        let raw = r#"{"type":"choice","choice":"c","probabilities":{"a":0.5,"b":0.5}}"#;
        let decision = parse_answer("run-1", "q1", raw).unwrap();
        assert!(decision.defect.unwrap().contains("not one of the options"));
    }

    #[test]
    fn a_malformed_or_unknown_answer_is_refused_rather_than_guessed() {
        assert!(matches!(
            parse_answer("run-1", "q1", "not json"),
            Err(ParseError::Malformed(_))
        ));
        assert!(matches!(
            parse_answer("run-1", "q1", r#"{"type":"ordinal"}"#),
            Err(ParseError::UnknownType(_))
        ));
    }

    #[test]
    fn the_answers_of_a_run_are_grouped_and_ordered_by_question() {
        let run = DecisionRun {
            id: "run-1".into(),
            endpoint: "http://127.0.0.1:8000".into(),
            model: "peregrine-ng-fold-decider-v1".into(),
            suite: "apolinario/decision-index 0.2.1".into(),
            started_at_ms: 0,
        };
        let a = parse_answer("run-1", "q2", CHOICE).unwrap();
        let b = parse_answer("run-1", "q1", NOUL).unwrap();
        let other = parse_answer("run-2", "q1", NOUL).unwrap();
        let all = vec![a, b, other];
        let grouped = answers_by_question(&run, &all);
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].question_id, "q1");
        assert_eq!(grouped[1].question_id, "q2");
    }
}
