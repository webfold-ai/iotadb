//! The fields a claim carries before it is published (WF-RD-001 §5).
//!
//! What it is: a small, additive layer over [`super::claims`]. A claim is an ordinary memory record whose
//! metadata lives in the `claim.` namespace, so these keys are protected by [`super::claims::is_claim_key`]
//! like the rest. A claim that carries *any* of them is a **published** claim, and a published claim must
//! carry all of them, correctly.
//!
//! What it guarantees: [`published_from_metadata`] returns `Ok(None)` for a claim that carries none of the
//! fields, and otherwise either a fully checked [`Published`] or a [`PublishedError`] naming the first rule
//! broken. The rules are WF-RD-001's: a confidence of LOW, MODERATE or HIGH; one likelihood term from the
//! ICD 203 scale, never terms from two rows of it; a non-empty list of recheck triggers; approved wording for
//! two audiences; and no sentence that states a confidence level and a likelihood together (ICD 203, 2.b).
//!
//! What it does not do: it does not decide a claim's status (that is [`super::claims::promote`]), it does not
//! check that the wording is true, and it does not render a paper. It never promotes a claim.

/// Metadata keys of a published claim. All are in the `claim.` namespace.
pub mod keys {
    /// `LOW | MODERATE | HIGH`, with the basis stated in the evidence log.
    pub const CONFIDENCE: &str = "claim.confidence";
    /// One ICD 203 likelihood term. Present only for a claim that predicts something.
    pub const LIKELIHOOD: &str = "claim.likelihood";
    /// Changes that make the claim worth re-checking, `;`-joined.
    pub const RECHECK_TRIGGERS: &str = "claim.recheck_triggers";
    /// The sentence a reader of the paper may be given.
    pub const WORDING_TECHNICAL: &str = "claim.approved_wording.technical";
    /// The sentence a non-specialist may be given. It must not be stronger than the technical wording.
    pub const WORDING_PUBLIC: &str = "claim.approved_wording.public";
    /// The conditions the claim was observed under. Never dropped from a conclusion.
    pub const CONDITIONS: &str = "claim.conditions";
    /// Present on a superseding record that withdraws the claim; its value is the reason.
    /// A withdrawal is a record, never a deletion: the journal keeps what was withdrawn and why.
    pub const WITHDRAWN: &str = "claim.withdrawn";
}

/// How sound the evidence and method are. A Webfold scale; ICD 203 requires the basis, not these words.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Confidence {
    Low,
    Moderate,
    High,
}

impl Confidence {
    /// The stored word.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Confidence::Low => "LOW",
            Confidence::Moderate => "MODERATE",
            Confidence::High => "HIGH",
        }
    }

    /// Parses `LOW`, `MODERATE` or `HIGH` (any case). Anything else is `None`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Confidence> {
        match s.trim().to_ascii_uppercase().as_str() {
            "LOW" => Some(Confidence::Low),
            "MODERATE" => Some(Confidence::Moderate),
            "HIGH" => Some(Confidence::High),
            _ => None,
        }
    }
}

/// A degree of likelihood from the ICD 203 scale, remote to nearly certain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Likelihood {
    AlmostNoChance,
    VeryUnlikely,
    Unlikely,
    RoughlyEvenChance,
    Likely,
    VeryLikely,
    AlmostCertain,
}

/// The two rows of terms ICD 203 gives for the same seven degrees. A product must not mix them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Row {
    /// almost no chance, very unlikely, unlikely, roughly even chance, likely, very likely, almost certain(ly).
    Plain,
    /// remote, highly improbable, improbable (improbably), roughly even odds, probable (probably), highly
    /// probable, nearly certain.
    Probability,
}

/// Every term, as it is matched in text, with the degree and row it belongs to. Longer terms come first so
/// that "very unlikely" is read as one term and not as "unlikely".
const TERMS: &[(&str, Likelihood, Row)] = &[
    ("almost no chance", Likelihood::AlmostNoChance, Row::Plain),
    ("very unlikely", Likelihood::VeryUnlikely, Row::Plain),
    (
        "roughly even chance",
        Likelihood::RoughlyEvenChance,
        Row::Plain,
    ),
    ("very likely", Likelihood::VeryLikely, Row::Plain),
    ("almost certainly", Likelihood::AlmostCertain, Row::Plain),
    ("almost certain", Likelihood::AlmostCertain, Row::Plain),
    (
        "highly improbable",
        Likelihood::VeryUnlikely,
        Row::Probability,
    ),
    ("highly probable", Likelihood::VeryLikely, Row::Probability),
    (
        "roughly even odds",
        Likelihood::RoughlyEvenChance,
        Row::Probability,
    ),
    (
        "nearly certain",
        Likelihood::AlmostCertain,
        Row::Probability,
    ),
    ("improbably", Likelihood::Unlikely, Row::Probability),
    ("improbable", Likelihood::Unlikely, Row::Probability),
    ("probably", Likelihood::Likely, Row::Probability),
    ("probable", Likelihood::Likely, Row::Probability),
    ("unlikely", Likelihood::Unlikely, Row::Plain),
    ("remote", Likelihood::AlmostNoChance, Row::Probability),
    ("likely", Likelihood::Likely, Row::Plain),
];

impl Likelihood {
    /// The probability range ICD 203 assigns to this degree, in percent, as `(low, high)`.
    #[must_use]
    pub fn percent(self) -> (u8, u8) {
        match self {
            Likelihood::AlmostNoChance => (1, 5),
            Likelihood::VeryUnlikely => (5, 20),
            Likelihood::Unlikely => (20, 45),
            Likelihood::RoughlyEvenChance => (45, 55),
            Likelihood::Likely => (55, 80),
            Likelihood::VeryLikely => (80, 95),
            Likelihood::AlmostCertain => (95, 99),
        }
    }

    /// Parses exactly one term, with its row. Anything that is not exactly one scale term is `None`.
    #[must_use]
    pub fn parse(s: &str) -> Option<(Likelihood, Row)> {
        let want = normalise(s);
        let want = want.trim();
        TERMS
            .iter()
            .find(|(t, _, _)| *t == want)
            .map(|(_, l, r)| (*l, *r))
    }
}

/// Lower-case text with every non-alphanumeric run turned into one space, so a term can be matched on word
/// boundaries without a regular-expression crate.
fn normalise(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut gap = true;
    for c in s.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
            gap = false;
        } else if !gap {
            out.push(' ');
            gap = true;
        }
    }
    out
}

/// The scale terms found in `text`, by word boundary, each at most once per position.
fn terms_in(text: &str) -> Vec<(Likelihood, Row)> {
    let hay = format!(" {} ", normalise(text));
    let mut found = Vec::new();
    // A masked copy: once a term is matched its words are blanked, so "very unlikely" never also counts as
    // "unlikely".
    let mut masked = hay.clone();
    for (term, l, r) in TERMS {
        let needle = format!(" {term} ");
        while let Some(at) = masked.find(&needle) {
            found.push((*l, *r));
            let blank: String = std::iter::repeat_n(' ', term.len()).collect();
            masked.replace_range(at + 1..at + 1 + term.len(), &blank);
        }
    }
    found
}

/// True when `sentence` states a confidence level ("low", "moderate" or "high" confidence).
fn states_confidence(sentence: &str) -> bool {
    let hay = format!(" {} ", normalise(sentence));
    ["low confidence", "moderate confidence", "high confidence"]
        .iter()
        .any(|p| hay.contains(&format!(" {p} ")))
}

/// Splits wording into sentences on `.`, `!`, `?` and newlines.
fn sentences(text: &str) -> impl Iterator<Item = &str> {
    text.split(['.', '!', '?', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// A published claim, after every rule has passed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Published {
    pub confidence: Confidence,
    pub likelihood: Option<Likelihood>,
    pub recheck_triggers: Vec<String>,
    pub technical: String,
    pub public: String,
    pub conditions: Option<String>,
}

/// The first rule a claim broke.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublishedError {
    /// A required field is absent or empty.
    Missing(&'static str),
    /// `claim.confidence` is not LOW, MODERATE or HIGH.
    BadConfidence(String),
    /// `claim.likelihood` is not exactly one ICD 203 term.
    BadLikelihood(String),
    /// Terms from both rows of the ICD 203 scale appear in one claim.
    MixedRows,
    /// A sentence states a confidence level and a likelihood term together.
    CombinedSentence(&'static str),
}

fn get<'a>(md: &'a [(String, String)], key: &str) -> Option<&'a str> {
    md.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// The reason a claim was withdrawn, when this record withdraws it. A blank reason is not a withdrawal
/// reason: it returns `None`, so a withdrawal without a reason is not honoured silently.
#[must_use]
pub fn withdrawal_reason(md: &[(String, String)]) -> Option<&str> {
    get(md, keys::WITHDRAWN)
        .map(str::trim)
        .filter(|r| !r.is_empty())
}

/// True when the record carries the withdrawal key at all, with or without a reason.
#[must_use]
pub fn is_withdrawal(md: &[(String, String)]) -> bool {
    get(md, keys::WITHDRAWN).is_some()
}

/// Reads and checks the published-claim fields from a record's metadata.
///
/// `Ok(None)` when the claim carries none of the fields; it is not published. When it carries any of
/// `confidence`, `likelihood`, `recheck_triggers` or either wording, it must carry a valid confidence, at
/// least one recheck trigger and both wordings.
///
/// # Errors
///
/// The first [`PublishedError`] found, in the order of the fields above.
pub fn published_from_metadata(
    md: &[(String, String)],
) -> Result<Option<Published>, PublishedError> {
    let present = [
        keys::CONFIDENCE,
        keys::LIKELIHOOD,
        keys::RECHECK_TRIGGERS,
        keys::WORDING_TECHNICAL,
        keys::WORDING_PUBLIC,
    ]
    .iter()
    .any(|k| get(md, k).is_some());
    if !present {
        return Ok(None);
    }

    let confidence = get(md, keys::CONFIDENCE)
        .filter(|v| !v.trim().is_empty())
        .ok_or(PublishedError::Missing(keys::CONFIDENCE))?;
    let confidence = Confidence::parse(confidence)
        .ok_or_else(|| PublishedError::BadConfidence(confidence.to_string()))?;

    let mut rows = Vec::new();
    let likelihood = match get(md, keys::LIKELIHOOD).filter(|v| !v.trim().is_empty()) {
        None => None,
        Some(v) => {
            let (l, row) =
                Likelihood::parse(v).ok_or_else(|| PublishedError::BadLikelihood(v.to_string()))?;
            rows.push(row);
            Some(l)
        }
    };

    let recheck_triggers: Vec<String> = get(md, keys::RECHECK_TRIGGERS)
        .unwrap_or("")
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if recheck_triggers.is_empty() {
        return Err(PublishedError::Missing(keys::RECHECK_TRIGGERS));
    }

    let wording = |key: &'static str| -> Result<String, PublishedError> {
        get(md, key)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .ok_or(PublishedError::Missing(key))
    };
    let technical = wording(keys::WORDING_TECHNICAL)?;
    let public = wording(keys::WORDING_PUBLIC)?;

    for (name, text) in [
        (keys::WORDING_TECHNICAL, &technical),
        (keys::WORDING_PUBLIC, &public),
    ] {
        for sentence in sentences(text) {
            let found = terms_in(sentence);
            if states_confidence(sentence) && !found.is_empty() {
                return Err(PublishedError::CombinedSentence(name));
            }
            rows.extend(found.into_iter().map(|(_, r)| r));
        }
    }
    if rows.contains(&Row::Plain) && rows.contains(&Row::Probability) {
        return Err(PublishedError::MixedRows);
    }

    Ok(Some(Published {
        confidence,
        likelihood,
        recheck_triggers,
        technical,
        public,
        conditions: get(md, keys::CONDITIONS)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    /// A published claim that breaks no rule.
    fn clean() -> Vec<(String, String)> {
        md(&[
            (keys::CONFIDENCE, "MODERATE"),
            (keys::LIKELIHOOD, "likely"),
            (keys::RECHECK_TRIGGERS, "harness revision changes; dataset replaced"),
            (
                keys::WORDING_TECHNICAL,
                "On the held-out split the fold scored 6.16 nats per token. We have moderate confidence in the method.",
            ),
            (
                keys::WORDING_PUBLIC,
                "The method scored better than the baseline on one held-out test.",
            ),
            (keys::CONDITIONS, "C4 dense split, one machine"),
        ])
    }

    fn without(key: &str) -> Vec<(String, String)> {
        clean().into_iter().filter(|(k, _)| k != key).collect()
    }

    fn with(key: &str, value: &str) -> Vec<(String, String)> {
        let mut m = without(key);
        m.push((key.to_string(), value.to_string()));
        m
    }

    #[test]
    fn a_claim_with_none_of_the_fields_is_not_published() {
        let plain = md(&[("claim.subject", "a"), ("claim.status", "tested")]);
        assert_eq!(published_from_metadata(&plain), Ok(None));
        assert_eq!(published_from_metadata(&[]), Ok(None));
    }

    #[test]
    fn a_clean_published_claim_passes_and_reads_back() {
        let p = published_from_metadata(&clean()).unwrap().unwrap();
        assert_eq!(p.confidence, Confidence::Moderate);
        assert_eq!(p.likelihood, Some(Likelihood::Likely));
        assert_eq!(p.recheck_triggers.len(), 2);
        assert_eq!(p.conditions.as_deref(), Some("C4 dense split, one machine"));
    }

    #[test]
    fn the_likelihood_is_optional_for_a_measurement() {
        let m = without(keys::LIKELIHOOD);
        assert!(published_from_metadata(&m)
            .unwrap()
            .unwrap()
            .likelihood
            .is_none());
    }

    #[test]
    fn any_one_field_makes_a_claim_published_and_the_rest_become_required() {
        let only_wording = md(&[(keys::WORDING_PUBLIC, "It works.")]);
        assert_eq!(
            published_from_metadata(&only_wording),
            Err(PublishedError::Missing(keys::CONFIDENCE))
        );
    }

    #[test]
    fn a_missing_required_field_fails_each_in_turn() {
        for key in [
            keys::CONFIDENCE,
            keys::RECHECK_TRIGGERS,
            keys::WORDING_TECHNICAL,
            keys::WORDING_PUBLIC,
        ] {
            assert_eq!(
                published_from_metadata(&without(key)),
                Err(PublishedError::Missing(key)),
                "{key}"
            );
        }
    }

    #[test]
    fn recheck_triggers_that_are_only_separators_count_as_empty() {
        assert_eq!(
            published_from_metadata(&with(keys::RECHECK_TRIGGERS, " ; ;; ")),
            Err(PublishedError::Missing(keys::RECHECK_TRIGGERS))
        );
    }

    #[test]
    fn a_confidence_outside_the_three_words_is_refused() {
        for bad in ["VERY_HIGH", "certain", "medium", "0.9"] {
            assert_eq!(
                published_from_metadata(&with(keys::CONFIDENCE, bad)),
                Err(PublishedError::BadConfidence(bad.to_string())),
                "{bad}"
            );
        }
        assert!(published_from_metadata(&with(keys::CONFIDENCE, "high")).is_ok());
    }

    #[test]
    fn a_likelihood_that_is_not_exactly_one_scale_term_is_refused() {
        for bad in ["sort of likely", "likely, very likely", "maybe", "99%"] {
            assert_eq!(
                published_from_metadata(&with(keys::LIKELIHOOD, bad)),
                Err(PublishedError::BadLikelihood(bad.to_string())),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_synonym_row_is_a_valid_likelihood_on_its_own() {
        for ok in [
            "probably",
            "highly improbable",
            "nearly certain",
            "roughly even odds",
        ] {
            let m = with(keys::LIKELIHOOD, ok);
            // the wording in `clean` uses no scale term, so the claim has one row only
            assert!(published_from_metadata(&m).is_ok(), "{ok}");
        }
    }

    #[test]
    fn a_sentence_that_states_confidence_and_likelihood_together_is_refused() {
        let m = with(
            keys::WORDING_TECHNICAL,
            "We have high confidence that the method is very likely to transfer.",
        );
        assert_eq!(
            published_from_metadata(&m),
            Err(PublishedError::CombinedSentence(keys::WORDING_TECHNICAL))
        );
        let m = with(
            keys::WORDING_PUBLIC,
            "It is almost certain, with low confidence, that this holds.",
        );
        assert_eq!(
            published_from_metadata(&m),
            Err(PublishedError::CombinedSentence(keys::WORDING_PUBLIC))
        );
    }

    #[test]
    fn confidence_and_likelihood_in_separate_sentences_pass() {
        let m = with(
            keys::WORDING_TECHNICAL,
            "The method is likely to transfer. We have moderate confidence in that judgment.",
        );
        assert!(published_from_metadata(&m).is_ok());
    }

    #[test]
    fn terms_from_both_rows_in_one_claim_are_refused() {
        // the stored likelihood is from the plain row; the wording uses the probability row
        let m = with(
            keys::WORDING_PUBLIC,
            "The result is highly improbable on a random split.",
        );
        assert_eq!(published_from_metadata(&m), Err(PublishedError::MixedRows));
        // two rows inside the wording alone
        let m = without(keys::LIKELIHOOD)
            .into_iter()
            .filter(|(k, _)| k != keys::WORDING_PUBLIC)
            .chain([(
                keys::WORDING_PUBLIC.to_string(),
                "It is very likely to hold. A failure is improbable.".to_string(),
            )])
            .collect::<Vec<_>>();
        assert_eq!(published_from_metadata(&m), Err(PublishedError::MixedRows));
    }

    #[test]
    fn a_longer_term_is_read_whole_and_not_as_its_tail() {
        // "very unlikely" must not also count as "unlikely", and "unlikely" must not match inside it
        let found = terms_in("It is very unlikely to fail.");
        assert_eq!(found, vec![(Likelihood::VeryUnlikely, Row::Plain)]);
        let found = terms_in("It is unlikely to fail and very likely to pass.");
        assert_eq!(found.len(), 2);
        // a word that merely contains a term is not the term
        assert!(terms_in("The unlikelihood is irrelevant. Remoteness matters.").is_empty());
    }

    #[test]
    fn the_scale_has_seven_degrees_with_the_published_percent_ranges() {
        let all = [
            Likelihood::AlmostNoChance,
            Likelihood::VeryUnlikely,
            Likelihood::Unlikely,
            Likelihood::RoughlyEvenChance,
            Likelihood::Likely,
            Likelihood::VeryLikely,
            Likelihood::AlmostCertain,
        ];
        let ranges: Vec<_> = all.iter().map(|l| l.percent()).collect();
        assert_eq!(
            ranges,
            vec![
                (1, 5),
                (5, 20),
                (20, 45),
                (45, 55),
                (55, 80),
                (80, 95),
                (95, 99)
            ]
        );
        // the ranges are ordered and do not overlap except at their shared edge
        assert!(ranges.windows(2).all(|w| w[0].1 <= w[1].0));
        assert!(all.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn the_new_keys_are_in_the_protected_claim_namespace() {
        for k in [
            keys::CONFIDENCE,
            keys::LIKELIHOOD,
            keys::RECHECK_TRIGGERS,
            keys::WORDING_TECHNICAL,
            keys::WORDING_PUBLIC,
            keys::CONDITIONS,
        ] {
            assert!(super::super::claims::is_claim_key(k), "{k}");
        }
    }

    #[test]
    fn a_withdrawal_carries_its_reason_and_a_blank_reason_is_not_one() {
        let w = md(&[(keys::WITHDRAWN, "  the split leaked training rows ")]);
        assert!(is_withdrawal(&w));
        assert_eq!(
            withdrawal_reason(&w),
            Some("the split leaked training rows")
        );
        let blank = md(&[(keys::WITHDRAWN, "   ")]);
        assert!(is_withdrawal(&blank));
        assert_eq!(withdrawal_reason(&blank), None);
        assert!(!is_withdrawal(&clean()));
        assert!(super::super::claims::is_claim_key(keys::WITHDRAWN));
    }

    #[test]
    fn this_module_never_changes_a_claims_status() {
        // it only reads metadata; the status comes from the evidence log and `promote`
        let mut m = clean();
        m.push((
            super::super::claims::keys::STATUS.to_string(),
            "suggested".to_string(),
        ));
        assert!(published_from_metadata(&m).is_ok());
        assert_eq!(
            super::super::claims::status_from_metadata(&m),
            super::super::claims::Status::Suggested
        );
    }
}
