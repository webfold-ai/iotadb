//! Compiles a paper draft from claims, refusing any claim a reader could not check (WF-RD-001 §16.4).
//!
//! What it is: a pure function from a [`Draft`] and a set of [`ClaimRecord`]s to Markdown. A draft is a list
//! of sections: narrative prose, controlled prose, a reference to a claim by id, and a limitations list. The
//! compiler writes narrative and controlled prose as given and writes a claim only as its approved wording.
//!
//! What it guarantees (CREATE-001 to CREATE-008):
//!
//! * a claim is rendered only when its status is `tested` or `established` (CREATE-001);
//! * a claim is rendered only as its `approved_wording` for the chosen audience, verbatim (CREATE-002), so the
//!   compiler cannot make a claim stronger than it was approved;
//! * a claim with no evidence entry is refused (CREATE-003);
//! * each rendered claim carries its id and its evidence references (CREATE-005), and the conditions it was
//!   observed under travel with it;
//! * a withdrawn claim, an unpublished claim, a claim whose published fields break a rule, and an unknown id
//!   are refused;
//! * controlled prose is marked, and a controlled sentence over 20 words is refused (LANG-005, LANG-016);
//! * a draft with no non-empty limitations section is refused (CREATE-008);
//! * every refusal is reported, not only the first.
//!
//! What it does not do: it does not decide a claim's status, check that wording is true, or fetch evidence.
//! Narrative prose is exempt from length limits (LANG-014). A digit in narrative prose is reported as a
//! warning, because the compiler cannot tell a result from a section number (CREATE-007).

use super::claims::Status;
use super::claims_published::{
    is_withdrawal, published_from_metadata, withdrawal_reason, PublishedError,
};

/// One claim, as the latest record of its chain in the journal.
#[derive(Clone, Debug)]
pub struct ClaimRecord {
    /// The claim id (the id of the first record of the chain).
    pub id: String,
    /// Its status, from the evidence log and the promotion rule.
    pub status: Status,
    /// The record's metadata, including the `claim.` keys.
    pub metadata: Vec<(String, String)>,
    /// Evidence references: receipt paths, citations, reproduction commands. Empty means no evidence entry.
    pub evidence: Vec<String>,
}

/// Which approved wording to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Audience {
    Technical,
    Public,
}

/// One section of a draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Section {
    /// Explanation and argument. Any length (LANG-014).
    Narrative(String),
    /// Requirements, steps and reproduction. Marked, and held to 20 words a sentence (LANG-005, LANG-016).
    Controlled(String),
    /// A claim, by id. Rendered only as its approved wording.
    Claim(String),
    /// The limitations and failures, one per item (CREATE-008).
    Limitations(Vec<String>),
}

/// A paper draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    pub title: String,
    pub sections: Vec<Section>,
}

/// Why a draft was not compiled. All of them are reported together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    UnknownClaim(String),
    /// The latest record of the claim withdraws it. A blank reason is `None`.
    Withdrawn {
        id: String,
        reason: Option<String>,
    },
    /// The claim carries no published fields, so it has no approved wording.
    NoApprovedWording(String),
    /// The claim's published fields break a rule.
    NotPublishable {
        id: String,
        error: PublishedError,
    },
    /// The claim's status is below `tested`.
    StatusTooLow {
        id: String,
        status: Status,
    },
    NoEvidence(String),
    /// A controlled-prose sentence has more words than the limit.
    ControlledSentenceTooLong {
        words: usize,
        sentence: String,
    },
    /// The draft has no limitations section, or its limitations are empty.
    NoLimitations,
}

/// The compiled paper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compiled {
    pub markdown: String,
    /// Things worth a person's eye that are not refusals.
    pub warnings: Vec<String>,
    /// The ids of the claims that were rendered, in order.
    pub claims_used: Vec<String>,
}

/// The longest controlled-prose sentence, in words (LANG-005).
pub const CONTROLLED_MAX_WORDS: usize = 20;

fn sentences(text: &str) -> impl Iterator<Item = &str> {
    text.split(['.', '!', '?', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn render_claim(
    c: &ClaimRecord,
    audience: Audience,
    refusals: &mut Vec<Refusal>,
) -> Option<String> {
    if is_withdrawal(&c.metadata) {
        refusals.push(Refusal::Withdrawn {
            id: c.id.clone(),
            reason: withdrawal_reason(&c.metadata).map(str::to_string),
        });
        return None;
    }
    let published = match published_from_metadata(&c.metadata) {
        Ok(Some(p)) => p,
        Ok(None) => {
            refusals.push(Refusal::NoApprovedWording(c.id.clone()));
            return None;
        }
        Err(error) => {
            refusals.push(Refusal::NotPublishable {
                id: c.id.clone(),
                error,
            });
            return None;
        }
    };
    let mut ok = true;
    if c.status < Status::Tested {
        refusals.push(Refusal::StatusTooLow {
            id: c.id.clone(),
            status: c.status,
        });
        ok = false;
    }
    if c.evidence.is_empty() {
        refusals.push(Refusal::NoEvidence(c.id.clone()));
        ok = false;
    }
    if !ok {
        return None;
    }
    let wording = match audience {
        Audience::Technical => &published.technical,
        Audience::Public => &published.public,
    };
    let mut out = format!(
        "{wording} [claim {}; evidence: {}]",
        c.id,
        c.evidence.join(", ")
    );
    if let Some(conditions) = &published.conditions {
        out.push_str(&format!("\n\n*Conditions: {conditions}*"));
    }
    Some(out)
}

/// Compiles `draft`. `claims` holds the latest record of each claim chain.
///
/// # Errors
///
/// Every [`Refusal`] found, in section order. Nothing is rendered when there is any.
pub fn compile(
    draft: &Draft,
    claims: &[ClaimRecord],
    audience: Audience,
) -> Result<Compiled, Vec<Refusal>> {
    let mut refusals = Vec::new();
    let mut warnings = Vec::new();
    let mut claims_used = Vec::new();
    let mut body = format!("# {}\n", draft.title);
    let mut has_limitations = false;

    for section in &draft.sections {
        match section {
            Section::Narrative(text) => {
                if text.chars().any(|c| c.is_ascii_digit()) {
                    warnings.push(format!(
                        "narrative states a digit; check it against a claim record (CREATE-007): {}",
                        text.lines().next().unwrap_or("")
                    ));
                }
                body.push_str(&format!("\n{text}\n"));
            }
            Section::Controlled(text) => {
                for s in sentences(text) {
                    let words = s.split_whitespace().count();
                    if words > CONTROLLED_MAX_WORDS {
                        refusals.push(Refusal::ControlledSentenceTooLong {
                            words,
                            sentence: s.to_string(),
                        });
                    }
                }
                body.push_str(&format!(
                    "\n<!-- controlled-prose -->\n{text}\n<!-- /controlled-prose -->\n"
                ));
            }
            Section::Claim(id) => match claims.iter().find(|c| &c.id == id) {
                None => refusals.push(Refusal::UnknownClaim(id.clone())),
                Some(c) => {
                    if let Some(text) = render_claim(c, audience, &mut refusals) {
                        claims_used.push(c.id.clone());
                        body.push_str(&format!("\n{text}\n"));
                    }
                }
            },
            Section::Limitations(items) => {
                let items: Vec<&str> = items
                    .iter()
                    .map(|i| i.trim())
                    .filter(|i| !i.is_empty())
                    .collect();
                if items.is_empty() {
                    continue;
                }
                has_limitations = true;
                body.push_str("\n## Limitations\n\n");
                for i in items {
                    body.push_str(&format!("- {i}\n"));
                }
            }
        }
    }
    if !has_limitations {
        refusals.push(Refusal::NoLimitations);
    }
    if refusals.is_empty() {
        Ok(Compiled {
            markdown: body,
            warnings,
            claims_used,
        })
    } else {
        Err(refusals)
    }
}

#[cfg(test)]
mod tests {
    use super::super::claims_published::keys;
    use super::*;

    fn published_md() -> Vec<(String, String)> {
        [
            (keys::CONFIDENCE, "MODERATE"),
            (keys::RECHECK_TRIGGERS, "harness revision changes"),
            (
                keys::WORDING_TECHNICAL,
                "The fold scored 6.16 nats per token on the held-out split.",
            ),
            (
                keys::WORDING_PUBLIC,
                "The method beat the baseline on one held-out test.",
            ),
            (keys::CONDITIONS, "one machine, one split"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
    }

    fn claim(id: &str, status: Status) -> ClaimRecord {
        ClaimRecord {
            id: id.into(),
            status,
            metadata: published_md(),
            evidence: vec!["evidence/run-7/receipt.json".into()],
        }
    }

    fn draft(sections: Vec<Section>) -> Draft {
        Draft {
            title: "A paper".into(),
            sections,
        }
    }

    fn ok_sections(claim_id: &str) -> Vec<Section> {
        vec![
            Section::Narrative("We asked whether a closed form could replace a loop.".into()),
            Section::Claim(claim_id.into()),
            Section::Limitations(vec!["One machine. One split.".into()]),
        ]
    }

    #[test]
    fn a_tested_published_claim_is_rendered_as_its_approved_wording_with_its_evidence() {
        let c = claim("C-1", Status::Tested);
        let out = compile(&draft(ok_sections("C-1")), &[c], Audience::Technical).unwrap();
        assert!(out
            .markdown
            .contains("The fold scored 6.16 nats per token on the held-out split."));
        assert!(out
            .markdown
            .contains("[claim C-1; evidence: evidence/run-7/receipt.json]"));
        assert!(out
            .markdown
            .contains("*Conditions: one machine, one split*"));
        assert!(out.markdown.contains("## Limitations"));
        assert_eq!(out.claims_used, vec!["C-1".to_string()]);
    }

    #[test]
    fn the_public_audience_gets_the_public_wording_and_never_the_technical_one() {
        let c = claim("C-1", Status::Established);
        let out = compile(&draft(ok_sections("C-1")), &[c], Audience::Public).unwrap();
        assert!(out.markdown.contains("The method beat the baseline"));
        assert!(!out.markdown.contains("6.16 nats"));
    }

    #[test]
    fn a_claim_below_tested_is_refused() {
        for s in [Status::Suggested, Status::Supported] {
            let c = claim("C-1", s);
            let e = compile(&draft(ok_sections("C-1")), &[c], Audience::Technical).unwrap_err();
            assert!(
                e.contains(&Refusal::StatusTooLow {
                    id: "C-1".into(),
                    status: s
                }),
                "{s:?}"
            );
        }
    }

    #[test]
    fn a_claim_with_no_evidence_entry_is_refused() {
        let mut c = claim("C-1", Status::Tested);
        c.evidence.clear();
        let e = compile(&draft(ok_sections("C-1")), &[c], Audience::Technical).unwrap_err();
        assert!(e.contains(&Refusal::NoEvidence("C-1".into())));
    }

    #[test]
    fn an_unknown_claim_an_unpublished_claim_and_a_broken_one_are_each_refused() {
        let e = compile(&draft(ok_sections("C-9")), &[], Audience::Technical).unwrap_err();
        assert!(e.contains(&Refusal::UnknownClaim("C-9".into())));

        let mut bare = claim("C-1", Status::Tested);
        bare.metadata.clear();
        let e = compile(&draft(ok_sections("C-1")), &[bare], Audience::Technical).unwrap_err();
        assert!(e.contains(&Refusal::NoApprovedWording("C-1".into())));

        let mut broken = claim("C-1", Status::Tested);
        broken.metadata.retain(|(k, _)| k != keys::CONFIDENCE);
        let e = compile(&draft(ok_sections("C-1")), &[broken], Audience::Technical).unwrap_err();
        assert!(matches!(
            e.as_slice(),
            [Refusal::NotPublishable { error: PublishedError::Missing(k), .. }] if *k == keys::CONFIDENCE
        ));
    }

    #[test]
    fn a_withdrawn_claim_is_refused_with_its_reason() {
        let mut c = claim("C-1", Status::Tested);
        c.metadata
            .push((keys::WITHDRAWN.into(), "the split leaked".into()));
        let e = compile(&draft(ok_sections("C-1")), &[c], Audience::Technical).unwrap_err();
        assert!(e.contains(&Refusal::Withdrawn {
            id: "C-1".into(),
            reason: Some("the split leaked".into())
        }));
    }

    #[test]
    fn a_draft_with_no_limitations_is_refused() {
        let c = claim("C-1", Status::Tested);
        let sections = vec![Section::Claim("C-1".into())];
        let e = compile(&draft(sections), &[c.clone()], Audience::Technical).unwrap_err();
        assert!(e.contains(&Refusal::NoLimitations));
        let sections = vec![
            Section::Claim("C-1".into()),
            Section::Limitations(vec!["  ".into()]),
        ];
        let e = compile(&draft(sections), &[c], Audience::Technical).unwrap_err();
        assert!(e.contains(&Refusal::NoLimitations));
    }

    #[test]
    fn controlled_prose_is_marked_and_held_to_twenty_words_but_narrative_is_not() {
        let long = "word ".repeat(40);
        let narrative_ok = compile(
            &draft(vec![
                Section::Narrative(format!("{long}.")),
                Section::Limitations(vec!["none known".into()]),
            ]),
            &[],
            Audience::Technical,
        )
        .unwrap();
        assert!(!narrative_ok.markdown.contains("controlled-prose"));

        let ok = compile(
            &draft(vec![
                Section::Controlled("Run the harness. Compare against the baseline.".into()),
                Section::Limitations(vec!["none known".into()]),
            ]),
            &[],
            Audience::Technical,
        )
        .unwrap();
        assert!(ok.markdown.contains("<!-- controlled-prose -->"));

        let e = compile(
            &draft(vec![
                Section::Controlled(format!("{long}.")),
                Section::Limitations(vec!["none known".into()]),
            ]),
            &[],
            Audience::Technical,
        )
        .unwrap_err();
        assert!(matches!(
            e.as_slice(),
            [Refusal::ControlledSentenceTooLong { words: 40, .. }]
        ));
    }

    #[test]
    fn every_refusal_is_reported_not_only_the_first() {
        let e = compile(
            &draft(vec![
                Section::Claim("C-1".into()),
                Section::Claim("C-2".into()),
            ]),
            &[],
            Audience::Technical,
        )
        .unwrap_err();
        assert_eq!(e.len(), 3, "{e:?}"); // two unknown claims and no limitations
    }

    #[test]
    fn a_digit_in_narrative_is_a_warning_and_not_a_refusal() {
        let c = claim("C-1", Status::Tested);
        let mut s = ok_sections("C-1");
        s[0] = Section::Narrative("We reached 99% accuracy.".into());
        let out = compile(&draft(s), &[c], Audience::Technical).unwrap();
        assert_eq!(out.warnings.len(), 1);
    }

    #[test]
    fn nothing_is_rendered_when_anything_is_refused() {
        let good = claim("C-1", Status::Tested);
        let e = compile(
            &draft(vec![
                Section::Claim("C-1".into()),
                Section::Claim("C-9".into()),
                Section::Limitations(vec!["x".into()]),
            ]),
            &[good],
            Audience::Technical,
        );
        assert!(e.is_err());
    }
}
