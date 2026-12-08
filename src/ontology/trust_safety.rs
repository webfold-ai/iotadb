//! The trust & safety ontology — one catalogue for the six domains a self-hosted T&S stack has
//! to hold at once: application-layer threat, financial crime/AML, identity & KYC, content
//! moderation, privacy & consent, and IAM.
//!
//! # This is not a port
//!
//! Tirreno (application-layer threat), Marble (AML rules/cases), Ballerine (KYC/workflows) and
//! Ojuri (real-time payment-fraud scoring: an ONNX/XGBoost model behind a millisecond verdict, a
//! velocity/graph profile worker, a drift monitor, and an LLM-written investigation narrative) are
//! read here only as a **map of the problem space**. None of their code, schemas or storage
//! choices came across. What this module contains is the *types and relations* such a stack needs;
//! the engines that fill them are later work on fold's own primitives.
//!
//! # The spine is the whole point
//!
//! Six domains, one party. A `user_account` in the threat domain, a `counterparty` in AML, an
//! `identity_claim` in KYC, a `principal` in IAM, an author in content and a requester in privacy
//! are **facets of one [`trust_safety.subject`]**, not six copies of a person. So this catalogue
//! has a seventh space, `ts.spine`, holding the types every domain shares:
//!
//! | spine type | what it absorbs |
//! |---|---|
//! | `subject` | the party itself; each domain links its facet to it (`ts.lt.*_is_subject`) |
//! | `identifier` | the normalised join key (email/device/IP/card token/document number) that lets a device, an IP, an instrument and a document pivot two subjects together — resolution stays auditable instead of being a hidden merge |
//! | `risk_score` | one score type for every scorer, threat *and* AML *and* content — the Tirreno risk score, the Ojuri model verdict and the classifier confidence are the same row shape with a different scored object |
//! | `detection_model` | the deployed scoring artefact + its drift state, shared by the payment model and the content classifier |
//! | `analyst_verdict` | the single human adjudication record. The Tirreno "analyst verdict", the AML "disposition" and the content "human review decision" are one type with different `disposition` values; a per-domain copy would have been three tables that can never be counted together |
//! | `case` | the container an alert, an investigation, a review or a data-subject request escalates into, in any domain |
//! | `enforcement_action` | the executed consequence — suspend, freeze, remove, ban, step-up — regardless of which domain decided it |
//!
//! The cross-domain link types are where the design earns its keep, and they are deliberate:
//! `session_issuance → login_session` (IAM issues, the threat engine observes), `login_event →
//! authentication_factor` ("the events the risk engines consume"), `transaction → login_session`
//! (an account takeover and a payment are the same incident seen twice), `data_subject_request →
//! verification_outcome` (you may not action an erasure you have not identity-proofed), and
//! `dsr_fulfilment → case` (AML record-keeping is what legally blocks that erasure).
//!
//! # Naming
//!
//! Ids are prefixed `trust_safety.` the way `civic.rs` prefixes `civic.`, so nothing here is
//! namespaced at merge time. Names are still chosen precisely against the core catalogue, which
//! already owns `account`, `session`, `instrument`, `policy`, `credential`, `alert`, `identity`,
//! `claim`, `signal`, `watchlist` and `model`: hence `user_account`, `login_session`,
//! `payment_instrument`, `moderation_policy`/`authorization_policy`, `detection_rule`,
//! `screening_list`, `detection_model`. Three names are kept *deliberately* even though the core
//! has the bare word — `trust_safety.alert`, `trust_safety.credential`, `trust_safety.case` —
//! because in this domain they are terms of art (an AML alert is not a monitoring alert) and the
//! prefix already separates them.
//!
//! # Standards this is built to carry (reviewed 2026-08-18)
//!
//! The catalogue is deliberately **regime-neutral with regime-shaped fields**: nothing here encodes
//! one country's rule, but every field a regulator makes you able to produce exists. The review
//! below is what each standard demanded and where it landed.
//!
//! **ISO/IEC.** `PropertyType`/`ValueType` is an ISO/IEC 11179 metadata-registry split (data
//! element ↔ value domain), which is why enums are value types and not Rust enums. `assurance_level`
//! carries ISO/IEC 29115 LoA1–4 beside NIST and eIDAS; `principal`/`credential`/`authentication_factor`
//! follow ISO/IEC 24760 (identity, partial identity, credential as distinct things). `liveness_check`
//! is ISO/IEC 30107-3 presentation-attack detection — PAD level, APCER/BPCER and the PAI species are
//! recorded, because "liveness passed" without the attack-instrument class is not a measurement.
//! `identity_document` follows ICAO Doc 9303 / ISO/IEC 7501 for eMRTD (MRZ, passive authentication,
//! CSCA trust anchor) and ISO/IEC 18013-5 for mobile driving licences. `transaction` is ISO 20022
//! (`pacs`/`pain` message type, UETR, end-to-end id, ExternalPurposeCode) over ISO 4217 currency,
//! ISO 3166 countries and ISO 8601 instants. `risk_score`/`case` use ISO 31000 + Guide 73 vocabulary
//! (likelihood × consequence, risk owner, treatment). `detection_model` carries the ISO/IEC 42001
//! (AI management system) and ISO/IEC 23894 artefacts — and ISO/IEC 27701 is the reason
//! `processing_purpose` is a records-of-processing row rather than a comment.
//!
//! **Australia.** AML/CTF Act 2006 + AUSTRAC: `investigation.report_type` covers SMR/TTR/IFTI with
//! `report_due_at` (the clocks differ per report and per regulator), `tipping_off_restricted` is the
//! s123 offence, and `case.retention_hold` is the 7-year record-keeping duty that beats an erasure
//! request. Privacy Act 1988 + the 13 APPs: note there is **no general erasure right** — APP 11.2 is
//! destroy-or-de-identify, so `dsr_fulfilment` records de-identification as a first-class outcome
//! rather than pretending an Art-17 erasure happened; APP 8 cross-border is an accountability model,
//! carried as its own `transfer_mechanism` value. Notifiable Data Breaches (30-day assessment) is
//! `personal_data_breach`. Digital ID Act 2024 + Digital ID (Accreditation) Rules 2024 replaced TDIF
//! as the accreditation scheme, so `assurance_level.scheme` is `agdis_au` with IP1–IP4 / CL1–CL3
//! (`tdif` kept only as a legacy value). Online Safety Act 2021: `moderation_policy` carries the
//! eSafety removal-notice deadline in hours and the class 1/class 2 classification scheme; the
//! under-16 social-media rule is `consent_grant.assessed_age_band` + `age_assurance_method`. The
//! Scams Prevention Framework Act 2025 is `transaction_decision.scam_*`.
//!
//! **United States.** BSA/FinCEN: SAR and CTR are `report_type` values with their own deadlines;
//! OFAC screening adds `screening_hit.ownership_derived` for the 50 Percent Rule (a hit against an
//! entity that is not itself listed), and blocked/rejected reporting is a due-date on the hit.
//! NIST SP 800-63-4 (final, August 2025) is the `scheme` default: IAL/AAL/FAL as three separate
//! dimensions, syncable passkeys reaching AAL2, `phishing_resistant` as its own boolean on the
//! factor. FCRA/ECOA adverse-action is `risk_score.adverse_action_notice_required` +
//! `reason_codes` — a decline you cannot explain in reason codes is a decline you cannot send.
//! §230/DMCA §512, the TAKE IT DOWN Act's 48-hour NCII window and COPPA parental consent all land in
//! `moderation_policy` + `content_report` + `consent_grant.parental_consent`. PCI DSS is why
//! `payment_instrument.token` says "never a PAN". State privacy laws add `opt_out_of_sale_sharing`
//! and `limit_sensitive_pi_use` request types; Illinois BIPA is why the biometric template has its
//! own retention field.
//!
//! **EU/GDPR.** Art 6 bases and Art 9 special-category conditions are `lawful_basis`; Art 7(3)
//! withdrawal, Art 12–22 rights and Art 22 automated decisions are `consent_grant` and
//! `data_subject_request.request_type`; Art 30 records of processing IS `processing_purpose`; Art 35
//! DPIA and Art 44–49 transfers are fields on it; **Art 33/34 breach notification (72 hours) was a
//! real gap and is now `personal_data_breach`**. DSA: Art 16 notice-and-action was the other real
//! gap — `content_report` carries the trusted-flagger status, acknowledgement and decision clock;
//! Art 17 statements of reasons and Art 20/21 redress were already on `appeal`. EU AI Act:
//! `detection_model.ai_act_risk_class`, `human_oversight_mode` and `log_retention_days` (Art 12/14),
//! with the note that fraud detection in financial services is treated differently from Annex III
//! credit scoring — which is a `risk_class` value, not an assumption baked into code. PSD2/PSD3 SCA
//! and its exemptions, plus Verification of Payee, are on `transaction_decision` and
//! `payment_instrument.name_match_state`.
//!
//! **China.** PIPL is not GDPR with different words and the ontology must not pretend otherwise:
//! there is **no legitimate-interests basis**, so `lawful_basis.basis` carries PIPL's own grounds
//! (HR management, news reporting/public interest, publicly available information, public-health
//! emergency), and `separate_consent_required` (单独同意) is a field because sensitive PI, onward
//! provision, public disclosure and export each need their own consent rather than a bundled one.
//! Art 24 gives a right to **refuse** a solely-automated decision, not merely to have it explained —
//! both are request types. Cross-border export is a three-way choice (CAC security assessment,
//! standard contract filing, certification) and is a `transfer_mechanism` value, not a boolean.
//! The Data Security Law's important-data classification is `processing_purpose.data_classification`;
//! the Cybersecurity Law's real-name requirement is a `verification_attempt.method`; the algorithm
//! filing and generative-AI registration are `detection_model.algorithm_filing_ref`; and the
//! synthetic-content labelling rules (explicit label + implicit metadata) are
//! `content_item.provenance_signal`, which is also where C2PA Content Credentials sit.
//!
//! **What this review did NOT do**: it did not add a compliance engine. Nothing here decides which
//! regime applies — `subject.applicable_regimes` names them and the rules that read it come later.
//!
//! # Data, not logic
//!
//! Every rule, threshold and scoring policy below is a **property**, not a Rust enum or a struct.
//! There is no `Verdict` type, no `RiskBand` enum: bands are `FieldType::Enum` values on a
//! `ValueType`, so filtering, grouping and the actions that set them come from the ontology rather
//! than from a match arm. Rules and scoring engines are the next phase.

use crate::ontology::*;

/// Object types in this ontology where every row is, or directly indexes, personal data — the same
/// governance list shape as `civic::PII_GOVERNED_OBJECT_TYPES` (named differently here only
/// because both are re-exported through one glob).
///
/// A trust & safety stack is *made* of personal data, so this list is long by construction. It is
/// the set a redaction/aggregation gate checks membership in; `trust_safety.identifier` is on it
/// even though it stores hashes, because a hash of a phone number is still personal data.
pub const TRUST_SAFETY_PII_GOVERNED: &[&str] = &[
    "trust_safety.subject",
    "trust_safety.identifier",
    "trust_safety.user_account",
    "trust_safety.device_fingerprint",
    "trust_safety.network_origin",
    "trust_safety.counterparty",
    "trust_safety.payment_instrument",
    "trust_safety.identity_claim",
    "trust_safety.identity_document",
    "trust_safety.liveness_check",
    "trust_safety.content_item",
    "trust_safety.pii_detection",
    "trust_safety.data_subject_request",
    "trust_safety.personal_data_breach",
    "trust_safety.content_report",
    "trust_safety.principal",
    "trust_safety.credential",
];

fn value_type(id: &str, name: &str, base: FieldType) -> ValueType {
    ValueType {
        value_type_id: id.to_string(),
        name: name.to_string(),
        description: String::new(),
        base_type: base,
        constraints: Vec::new(),
    }
}

fn prop(id: &str, name: &str, vt: ValueType, required: bool, description: &str) -> PropertyType {
    PropertyType {
        property_type_id: id.to_string(),
        name: name.to_string(),
        description: description.to_string(),
        value_type: vt,
        required,
        primary_key: name == "id",
        shared: false,
    }
}

fn ot(
    id: &str,
    name: &str,
    space: &str,
    description: &str,
    props: Vec<PropertyType>,
    links: &[&str],
) -> ObjectType {
    ObjectType {
        object_type_id: id.to_string(),
        name: name.to_string(),
        description: description.to_string(),
        space_id: space.to_string(),
        extends: None,
        property_types: props,
        link_type_ids: links.iter().map(|s| s.to_string()).collect(),
        action_type_ids: Vec::new(),
        dataset_ids: Vec::new(),
        model_ids: Vec::new(),
    }
}

fn link(
    id: &str,
    name: &str,
    from: &str,
    to: &str,
    card: Cardinality,
    description: &str,
) -> LinkType {
    LinkType {
        link_type_id: id.to_string(),
        name: name.to_string(),
        description: description.to_string(),
        from_object_type_id: from.to_string(),
        to_object_type_id: to.to_string(),
        cardinality: card,
        specializes: None,
    }
}

/// A facet link: a domain-local view of a party pointing at the one [`subject`] it is a view of.
/// All six of these specialize [`TRUST_SAFETY_FACET_OF`], which is what makes "show me everything about this
/// party" a single walk instead of six joins nobody remembers to write.
fn facet_link(id: &str, from: &str, description: &str) -> LinkType {
    LinkType {
        link_type_id: id.to_string(),
        name: "facet_of".to_string(),
        description: description.to_string(),
        from_object_type_id: from.to_string(),
        to_object_type_id: "trust_safety.subject".to_string(),
        cardinality: Cardinality::ManyToOne,
        specializes: Some(TRUST_SAFETY_FACET_OF.to_string()),
    }
}

/// The abstract root of the facet hierarchy. Declared subject→subject because the parent of the
/// specialization tree is the identity case (a subject is trivially its own facet, and this link
/// is also the entity-resolution alias edge); the six concrete facet links carry the real
/// from-types.
pub const TRUST_SAFETY_FACET_OF: &str = "trust_safety.lt.facet_of";

/// The six spaces this catalogue partitions into, plus the spine. Exposed so a caller can filter
/// the merged global ontology back down to one domain without string-matching ids.
pub const TRUST_SAFETY_SPACES: &[&str] = &[
    "ts.spine",
    "ts.threat",
    "ts.financial_crime",
    "ts.identity",
    "ts.content",
    "ts.privacy",
    "ts.iam",
];

/// The trust & safety catalogue: 7 spaces, 52 object types, and the link set that makes them one
/// graph rather than six. See the module docs for the spine argument and for the standards review
/// (ISO/IEC, Australia, US, GDPR/EU, China) that shaped the regime-facing fields.
pub fn trust_safety_ontology() -> Ontology {
    // ── value types ─────────────────────────────────────────────────────────
    let text = || value_type("ts.vt.text", "Text", FieldType::String);
    let long_text = || value_type("ts.vt.long_text", "Long text", FieldType::Text);
    let number = || value_type("ts.vt.number", "Number", FieldType::Number);
    let boolean = || value_type("ts.vt.boolean", "Boolean", FieldType::Boolean);
    let date = || value_type("ts.vt.date", "Date", FieldType::Date);
    let datetime = || value_type("ts.vt.datetime", "DateTime", FieldType::Date);
    let json = || value_type("ts.vt.json", "JSON blob (serialised)", FieldType::Text);
    let string_array = || {
        value_type(
            "ts.vt.string_array",
            "String array",
            FieldType::Array(vec![FieldType::String]),
        )
    };
    let subject_kind = || {
        value_type(
            "ts.vt.subject_kind",
            "Subject kind",
            FieldType::Enum(vec![
                "natural_person".into(),
                "legal_entity".into(),
                "machine_identity".into(),
                "group".into(),
                "unknown".into(),
            ]),
        )
    };
    let identifier_kind = || {
        value_type(
            "ts.vt.identifier_kind",
            "Identifier kind",
            FieldType::Enum(vec![
                "email".into(),
                "phone".into(),
                "device_hash".into(),
                "ip".into(),
                "asn".into(),
                "card_token".into(),
                "bank_account".into(),
                "crypto_address".into(),
                "government_id".into(),
                "handle".into(),
                "cookie".into(),
                "api_key".into(),
                "name_hash".into(),
            ]),
        )
    };
    let risk_band = || {
        value_type(
            "ts.vt.risk_band",
            "Risk band",
            FieldType::Enum(vec![
                "minimal".into(),
                "low".into(),
                "medium".into(),
                "high".into(),
                "severe".into(),
            ]),
        )
    };
    let decision_outcome = || {
        value_type(
            "ts.vt.decision_outcome",
            "Decision outcome",
            FieldType::Enum(vec![
                "allow".into(),
                "review".into(),
                "step_up".into(),
                "block".into(),
                "quarantine".into(),
            ]),
        )
    };
    let disposition = || {
        value_type(
            "ts.vt.disposition",
            "Disposition",
            FieldType::Enum(vec![
                "true_positive".into(),
                "false_positive".into(),
                "inconclusive".into(),
                "confirmed_fraud".into(),
                "no_action".into(),
                "escalated".into(),
                "sar_filed".into(),
                "upheld".into(),
                "overturned".into(),
                "partially_upheld".into(),
            ]),
        )
    };
    let enforcement_kind = || {
        value_type(
            "ts.vt.enforcement_kind",
            "Enforcement kind",
            FieldType::Enum(vec![
                "warn".into(),
                "label".into(),
                "throttle".into(),
                "step_up".into(),
                "restrict_visibility".into(),
                "remove_content".into(),
                "suspend_account".into(),
                "ban_account".into(),
                "close_account".into(),
                "block_payment".into(),
                "freeze_funds".into(),
                "report_to_authority".into(),
            ]),
        )
    };
    let case_status = || {
        value_type(
            "ts.vt.case_status",
            "Case status",
            FieldType::Enum(vec![
                "open".into(),
                "triage".into(),
                "investigating".into(),
                "pending_review".into(),
                "escalated".into(),
                "closed".into(),
                "reopened".into(),
            ]),
        )
    };
    let lifecycle_status = || {
        value_type(
            "ts.vt.lifecycle_status",
            "Lifecycle status",
            FieldType::Enum(vec![
                "pending".into(),
                "active".into(),
                "inactive".into(),
                "suspended".into(),
                "expired".into(),
                "revoked".into(),
            ]),
        )
    };
    let pii_class = || {
        value_type(
            "ts.vt.pii_class",
            "PII class",
            FieldType::Enum(vec![
                "name".into(),
                "email".into(),
                "phone".into(),
                "postal_address".into(),
                "government_id".into(),
                "financial".into(),
                "health".into(),
                "biometric".into(),
                "location".into(),
                "sexual_orientation".into(),
                "religion".into(),
                "political_opinion".into(),
                "criminal_record".into(),
                "child_data".into(),
            ]),
        )
    };
    // Regimes, as a value set rather than a Rust enum — the field `subject.applicable_regimes`
    // and `lawful_basis.regime` both read it, and adding a jurisdiction must never be a code change.
    let regime = || {
        value_type(
            "ts.vt.regime",
            "Regulatory regime",
            FieldType::Enum(vec![
                "gdpr_eu".into(),
                "uk_gdpr".into(),
                "privacy_act_au".into(),
                "aml_ctf_act_au".into(),
                "online_safety_act_au".into(),
                "scams_prevention_framework_au".into(),
                "digital_id_act_au".into(),
                "bsa_fincen_us".into(),
                "ofac_us".into(),
                "ccpa_cpra_us".into(),
                "coppa_us".into(),
                "fcra_ecoa_us".into(),
                "bipa_us".into(),
                "dsa_eu".into(),
                "ai_act_eu".into(),
                "psd2_psd3_eu".into(),
                "amlr_eu".into(),
                "pipl_cn".into(),
                "dsl_cn".into(),
                "csl_cn".into(),
                "cn_content_governance".into(),
                "pdpa_sg".into(),
                "lgpd_br".into(),
                "pipeda_ca".into(),
                "fatf_global".into(),
            ]),
        )
    };
    // Cross-border transfer mechanisms. A boolean `cross_border` is the classic modelling error:
    // the three regimes below authorise transfer by *different named instruments*, and which one
    // was relied on is the question an auditor asks first.
    let transfer_mechanism = || {
        value_type(
            "ts.vt.transfer_mechanism",
            "Cross-border transfer mechanism",
            FieldType::Enum(vec![
                "adequacy_decision".into(),
                "eu_standard_contractual_clauses".into(),
                "binding_corporate_rules".into(),
                "derogation_art49".into(),
                "uk_idta".into(),
                "app8_accountability_au".into(),
                "cac_security_assessment_cn".into(),
                "cn_standard_contract_filing".into(),
                "pipl_certification_cn".into(),
                "data_privacy_framework_us".into(),
                "consent_only".into(),
                "none_domestic_only".into(),
            ]),
        )
    };
    // EU AI Act risk classes, carried as data because the classification is contested per use case
    // and must be re-stated per model, never inferred by the code that runs the model.
    let ai_risk_class = || {
        value_type(
            "ts.vt.ai_risk_class",
            "AI risk class",
            FieldType::Enum(vec![
                "prohibited".into(),
                "high_risk_annex_iii".into(),
                "high_risk_biometric".into(),
                "fraud_detection_financial".into(),
                "limited_risk_transparency".into(),
                "minimal_risk".into(),
                "out_of_scope".into(),
                "unclassified".into(),
            ]),
        )
    };

    // ═══ spine ══════════════════════════════════════════════════════════════

    let subject = ot(
        "trust_safety.subject",
        "Subject",
        "ts.spine",
        "THE PARTY. The one row every domain's facet resolves to — the account holder, the \
         counterparty, the KYC applicant, the IAM principal, the content author and the data \
         subject are all views of this. Never duplicated per domain; joined by facet links. \
         Resolution is evidence-backed (see `identifier` and `resolution_confidence`), not a \
         silent merge.",
        vec![
            prop("trust_safety.subject.id", "id", text(), true, "Canonical id: subject:<tenant>:<uuid>. Stable across every facet and every merge; a merge records an alias edge rather than rewriting ids."),
            prop("trust_safety.subject.subject_kind", "subject_kind", subject_kind(), true, "Natural person, legal entity, machine identity, group, or not yet determined."),
            prop("trust_safety.subject.tenant_id", "tenant_id", text(), true, "Owning tenant. Cross-tenant resolution is a policy decision, never a default."),
            prop("trust_safety.subject.display_label", "display_label", text(), false, "Best-known label for analyst UI. PII — redacted on output unless the caller is authorised."),
            prop("trust_safety.subject.jurisdiction", "jurisdiction", text(), false, "ISO 3166-1 alpha-2 country/region governing this subject's data and obligations."),
            prop("trust_safety.subject.applicable_regimes", "applicable_regimes", string_array(), false, "Every regime that reaches this party — `ts.vt.regime` values. THE field the whole standards review turns on: one subject is routinely under GDPR and PIPL and the AML/CTF Act at once, the obligations conflict (erasure vs 7-year record-keeping), and a stack that stores one `jurisdiction` string cannot even state the conflict."),
            prop("trust_safety.subject.primary_regime", "primary_regime", regime(), false, "The regime whose deadlines drive the SLAs on this party's cases and requests, where a choice has been made and recorded."),
            prop("trust_safety.subject.risk_tier", "risk_tier", risk_band(), false, "Standing risk tier, distinct from any single `risk_score`: the slow-moving classification (e.g. AML customer risk rating)."),
            prop("trust_safety.subject.status", "status", lifecycle_status(), false, "Current standing across the platform, after any enforcement."),
            prop("trust_safety.subject.first_seen", "first_seen", datetime(), false, ""),
            prop("trust_safety.subject.last_seen", "last_seen", datetime(), false, ""),
            prop("trust_safety.subject.resolution_confidence", "resolution_confidence", number(), false, "0..1 — how strongly the facets attached here are believed to be the same party. Below the review threshold, the facets stay linked but the merge is not asserted."),
            prop("trust_safety.subject.facet_count", "facet_count", number(), false, "How many domain facets currently resolve here. A jump is itself a signal."),
        ],
        &["trust_safety.lt.facet_of", "trust_safety.lt.subject_alias"],
    );

    let identifier = ot(
        "trust_safety.identifier",
        "Identifier",
        "ts.spine",
        "A NORMALISED OBSERVED IDENTIFIER — the join key. An email, a device hash, an IP, a card \
         token, a document number, a wallet address. This is the type that makes cross-domain \
         resolution auditable: two subjects share a device fingerprint OR a card token OR an \
         issuing-document number, and the shared identifier row is the evidence for saying so. \
         Stored hashed by default; a hash of a phone number is still personal data.",
        vec![
            prop("trust_safety.identifier.id", "id", text(), true, "Canonical id: ident:<kind>:<hash>."),
            prop("trust_safety.identifier.identifier_kind", "identifier_kind", identifier_kind(), true, ""),
            prop("trust_safety.identifier.value_hash", "value_hash", text(), true, "Keyed hash of the normalised value. The raw value is held only where a lawful basis and a purpose exist for it."),
            prop("trust_safety.identifier.value_normalised", "value_normalised", text(), false, "Normalised plaintext where retention is permitted (e.g. an ASN, a public wallet address). Empty for anything PII-bearing."),
            prop("trust_safety.identifier.normalisation", "normalisation", text(), false, "The rule applied — gmail dot/plus folding, E.164, lowercase-trim, BIN-only, IP /24 truncation. Two systems that normalise differently do not share a key."),
            prop("trust_safety.identifier.subject_count", "subject_count", number(), false, "How many subjects this identifier currently touches. High counts are either shared infrastructure (a NAT, a corporate proxy) or a fraud ring; the distinction is what the risk engine is for."),
            prop("trust_safety.identifier.first_seen", "first_seen", datetime(), false, ""),
            prop("trust_safety.identifier.last_seen", "last_seen", datetime(), false, ""),
            prop("trust_safety.identifier.blocklist_state", "blocklist_state", text(), false, "none | watch | blocked, with the reason carried in the enforcement action that set it."),
            prop("trust_safety.identifier.pii", "pii", boolean(), true, "Always true for person-bearing kinds. Drives redaction-on-output and the no-bulk-export rule."),
        ],
        &["trust_safety.lt.identifier_of"],
    );

    let risk_score = ot(
        "trust_safety.risk_score",
        "Risk score",
        "ts.spine",
        "ONE SCORE TYPE FOR EVERY DOMAIN. The Tirreno-style account risk score, the millisecond \
         payment-fraud verdict (the Ojuri shape: an ONNX model behind a p99 in the tens of \
         microseconds), and a content classifier's confidence are the same row with a different \
         scored object. Keeping one type is what lets 'all scores on this subject, from every \
         engine, on one timeline' be a walk rather than a union of six schemas.",
        vec![
            prop("trust_safety.risk_score.id", "id", text(), true, "Canonical id: score:<engine>:<uuid>."),
            prop("trust_safety.risk_score.subject_id", "subject_id", text(), false, "The party this score is about."),
            prop("trust_safety.risk_score.scored_object_type", "scored_object_type", text(), true, "The object_type_id of what was scored — trust_safety.transaction, trust_safety.login_session, trust_safety.content_item, trust_safety.user_account. Polymorphic on purpose; the typed links exist for the three hot targets."),
            prop("trust_safety.risk_score.scored_object_id", "scored_object_id", text(), true, ""),
            prop("trust_safety.risk_score.score", "score", number(), true, "Raw score as emitted. Not assumed to be a probability — see `calibration`."),
            prop("trust_safety.risk_score.band", "band", risk_band(), false, "Bucketed score, the thing policies are written against."),
            prop("trust_safety.risk_score.threshold", "threshold", number(), false, "The threshold in force when this score was taken. Recorded per score because thresholds move and a decision must be re-explainable at its own moment."),
            prop("trust_safety.risk_score.calibration", "calibration", text(), false, "raw | platt | isotonic | none — how `score` maps to a probability."),
            prop("trust_safety.risk_score.reason_codes", "reason_codes", string_array(), false, "Ranked contributing factors. The minimum an adverse-action notice and an analyst both need."),
            prop("trust_safety.risk_score.feature_snapshot", "feature_snapshot", json(), false, "The feature vector as seen at scoring time, serialised. Without it, a score cannot be reproduced after the profile moves."),
            prop("trust_safety.risk_score.computed_at", "computed_at", datetime(), true, ""),
            prop("trust_safety.risk_score.latency_us", "latency_us", number(), false, "Inline scoring is a latency budget, not a batch job; the budget belongs in the data."),
            prop("trust_safety.risk_score.mode", "mode", text(), false, "live | shadow | backtest. A shadow score must never be able to act."),
            prop("trust_safety.risk_score.adverse_action_notice_required", "adverse_action_notice_required", boolean(), false, "FCRA/ECOA (US) and equivalent: where this score drove a decline against a person, a notice with specific reasons is owed. The flag exists so the obligation is attached to the score, not remembered by a team."),
            prop("trust_safety.risk_score.human_review_available", "human_review_available", boolean(), false, "GDPR Art 22(3) and PIPL Art 24: a solely-automated decision with legal or similarly significant effect must be contestable by a human. False here on a live decision is a compliance defect, and a queryable one."),
            prop("trust_safety.risk_score.likelihood", "likelihood", number(), false, "ISO 31000 / Guide 73 decomposition, kept beside the composite: likelihood of the event."),
            prop("trust_safety.risk_score.consequence", "consequence", number(), false, "ISO 31000 / Guide 73: magnitude if it occurs, in the tenant's base currency where it is monetisable. Score-only risk hides that a 0.9 on a $5 payment is not a 0.9 on a $50,000 one."),
        ],
        &[
            "trust_safety.lt.score_of_subject",
            "trust_safety.lt.score_by_model",
            "trust_safety.lt.score_of_transaction",
            "trust_safety.lt.score_of_session",
            "trust_safety.lt.score_of_content",
        ],
    );

    let detection_model = ot(
        "trust_safety.detection_model",
        "Detection model",
        "ts.spine",
        "A DEPLOYED SCORING ARTEFACT and its drift state — shared by the payment-fraud model and \
         the content classifier because monitoring, champion/challenger and retraining are the \
         same lifecycle either way. Named `detection_model` rather than `model` to sit beside the \
         core catalogue's generic `model` without colliding.",
        vec![
            prop("trust_safety.detection_model.id", "id", text(), true, "Canonical id: model:<family>:<version>."),
            prop("trust_safety.detection_model.name", "name", text(), true, ""),
            prop("trust_safety.detection_model.family", "family", text(), false, "payment_fraud | account_takeover | bot_detection | content_classifier | aml_anomaly | screening_matcher."),
            prop("trust_safety.detection_model.kind", "kind", text(), false, "gbdt | linear | ridge_fold | rule_ensemble | embedding_knn | llm — the mechanism, recorded because governance questions differ per mechanism."),
            prop("trust_safety.detection_model.version", "version", text(), true, ""),
            prop("trust_safety.detection_model.artefact_ref", "artefact_ref", text(), false, "Where the weights live (ONNX blob, coefficient table, fold basis)."),
            prop("trust_safety.detection_model.deployed_at", "deployed_at", datetime(), false, ""),
            prop("trust_safety.detection_model.role", "role", text(), false, "champion | challenger | shadow | retired."),
            prop("trust_safety.detection_model.training_snapshot", "training_snapshot", text(), false, "The dataset/window the fit was taken over. A model without one cannot be audited."),
            prop("trust_safety.detection_model.baseline_metric", "baseline_metric", json(), false, "Held-out quality at deployment — the baseline column every later claim is compared against."),
            prop("trust_safety.detection_model.drift_metric", "drift_metric", number(), false, "Current population/performance drift (PSI, KS, or AUC delta — named in `drift_measure`)."),
            prop("trust_safety.detection_model.drift_measure", "drift_measure", text(), false, ""),
            prop("trust_safety.detection_model.drift_threshold", "drift_threshold", number(), false, "The value at which retraining is triggered."),
            prop("trust_safety.detection_model.last_retrained_at", "last_retrained_at", datetime(), false, ""),
            prop("trust_safety.detection_model.owner", "owner", text(), false, ""),
            prop("trust_safety.detection_model.ai_act_risk_class", "ai_act_risk_class", ai_risk_class(), false, "EU AI Act classification, restated per model. Biometric identification and creditworthiness scoring sit in Annex III; fraud detection in financial services is treated differently — which is exactly why this is a recorded value and not something the runtime infers."),
            prop("trust_safety.detection_model.human_oversight_mode", "human_oversight_mode", text(), false, "AI Act Art 14: human_in_the_loop | human_on_the_loop | human_in_command | none. `none` on a high-risk class is the finding."),
            prop("trust_safety.detection_model.log_retention_days", "log_retention_days", number(), false, "AI Act Art 12/19 automatic logging retention. Also the practical floor for reproducing any score this model emitted."),
            prop("trust_safety.detection_model.conformity_assessment_ref", "conformity_assessment_ref", text(), false, "Conformity assessment / declaration, where the class requires one."),
            prop("trust_safety.detection_model.algorithm_filing_ref", "algorithm_filing_ref", text(), false, "China: the CAC algorithm filing number (recommendation algorithms and generative AI must be filed before service). Unfilled is a deployment blocker in that market, not a nice-to-have."),
            prop("trust_safety.detection_model.bias_assessment_ref", "bias_assessment_ref", text(), false, "ISO/IEC 24027 / NIST AI RMF fairness evaluation, and the artefact a bias-audit law asks to see."),
            prop("trust_safety.detection_model.management_system_ref", "management_system_ref", text(), false, "ISO/IEC 42001 AIMS record this model is governed under, if any."),
            prop("trust_safety.detection_model.training_data_provenance", "training_data_provenance", text(), false, "Where the training data came from and under which lawful basis — the question asked of every fraud model trained on customer behaviour."),
        ],
        &[],
    );

    let analyst_verdict = ot(
        "trust_safety.analyst_verdict",
        "Analyst verdict",
        "ts.spine",
        "THE SINGLE HUMAN ADJUDICATION RECORD. The threat analyst's verdict on a signal, the AML \
         disposition on a case, and the moderator's decision on a piece of content are ONE type \
         with different `disposition` values — three per-domain copies would be three tables that \
         can never be counted together, and analyst agreement/overturn rate is exactly the number \
         you need across all three. The review *task* lives in its own domain type (e.g. \
         `human_review`); the decision lands here.",
        vec![
            prop("trust_safety.analyst_verdict.id", "id", text(), true, "Canonical id: verdict:<uuid>."),
            prop("trust_safety.analyst_verdict.subject_id", "subject_id", text(), false, "The party adjudicated, where there is one."),
            prop("trust_safety.analyst_verdict.adjudicated_object_type", "adjudicated_object_type", text(), true, "object_type_id of what was decided on — a signal, an alert, a case, a content item, a screening hit."),
            prop("trust_safety.analyst_verdict.adjudicated_object_id", "adjudicated_object_id", text(), true, ""),
            prop("trust_safety.analyst_verdict.disposition", "disposition", disposition(), true, "The decision itself, in one vocabulary across all six domains."),
            prop("trust_safety.analyst_verdict.rationale", "rationale", long_text(), false, "Why. Required in practice for anything appealable or reportable."),
            prop("trust_safety.analyst_verdict.policy_ref", "policy_ref", text(), false, "The moderation policy, AML scenario or IAM policy the decision was taken under."),
            prop("trust_safety.analyst_verdict.analyst_ref", "analyst_ref", text(), false, "Pseudonymous analyst id. Never the analyst's name in the row itself — moderator safety."),
            prop("trust_safety.analyst_verdict.decided_at", "decided_at", datetime(), true, ""),
            prop("trust_safety.analyst_verdict.time_to_decision_s", "time_to_decision_s", number(), false, ""),
            prop("trust_safety.analyst_verdict.agreed_with_engine", "agreed_with_engine", boolean(), false, "Did the human uphold the automated call? The label the next model fit trains on, and the honest measure of the engine."),
            prop("trust_safety.analyst_verdict.overturns_verdict_id", "overturns_verdict_id", text(), false, "Prior verdict this one replaces (appeal, QA sample, escalation)."),
            prop("trust_safety.analyst_verdict.appealable", "appealable", boolean(), false, ""),
            prop("trust_safety.analyst_verdict.four_eyes", "four_eyes", boolean(), false, "Whether a second independent analyst was required and obtained."),
        ],
        &[
            "trust_safety.lt.verdict_of_subject",
            "trust_safety.lt.verdict_in_case",
        ],
    );

    let case = ot(
        "trust_safety.case",
        "Case",
        "ts.spine",
        "THE CONTAINER anything escalates into, in any domain: a cluster of AML alerts, an \
         account-takeover incident, a repeat-offender moderation file, or a data-subject request \
         that needs handling. Deliberately kept at `trust_safety.case` beside the core \
         catalogue's own words because the case file is the unit of regulatory work.",
        vec![
            prop("trust_safety.case.id", "id", text(), true, "Canonical id: case:<tenant>:<seq>."),
            prop("trust_safety.case.subject_id", "subject_id", text(), false, ""),
            prop("trust_safety.case.case_type", "case_type", text(), false, "aml | fraud | account_takeover | abuse | content | privacy_dsr | sanctions — which domain opened it, not which domains it now touches."),
            prop("trust_safety.case.title", "title", text(), false, ""),
            prop("trust_safety.case.status", "status", case_status(), true, ""),
            prop("trust_safety.case.priority", "priority", risk_band(), false, ""),
            prop("trust_safety.case.opened_at", "opened_at", datetime(), true, ""),
            prop("trust_safety.case.sla_due_at", "sla_due_at", datetime(), false, "Regulatory clocks are hard deadlines (SAR filing windows, DSR response periods), so the deadline is a field, not a convention."),
            prop("trust_safety.case.closed_at", "closed_at", datetime(), false, ""),
            prop("trust_safety.case.assigned_to", "assigned_to", text(), false, ""),
            prop("trust_safety.case.alert_count", "alert_count", number(), false, ""),
            prop("trust_safety.case.retention_hold", "retention_hold", boolean(), false, "If set, records attached here survive an erasure request — the AML record-keeping obligation beating the privacy one, recorded rather than argued about."),
        ],
        &["trust_safety.lt.case_of_subject"],
    );

    let enforcement_action = ot(
        "trust_safety.enforcement_action",
        "Enforcement action",
        "ts.spine",
        "THE EXECUTED CONSEQUENCE, whichever domain decided it — suspend, ban, remove, throttle, \
         freeze funds, force step-up, file a report. One type because the questions asked of it \
         are domain-independent: was it proportionate, was it reversed, was it appealed, and was \
         the subject told.",
        vec![
            prop("trust_safety.enforcement_action.id", "id", text(), true, "Canonical id: action:<uuid>."),
            prop("trust_safety.enforcement_action.subject_id", "subject_id", text(), false, ""),
            prop("trust_safety.enforcement_action.action_kind", "action_kind", enforcement_kind(), true, ""),
            prop("trust_safety.enforcement_action.target_object_type", "target_object_type", text(), false, "What the action landed on — an account, a content item, a payment, an identifier."),
            prop("trust_safety.enforcement_action.target_object_id", "target_object_id", text(), false, ""),
            prop("trust_safety.enforcement_action.decided_by", "decided_by", text(), false, "engine | rule | analyst | policy_auto — automated enforcement is a distinct regulatory category and must be distinguishable after the fact."),
            prop("trust_safety.enforcement_action.applied_at", "applied_at", datetime(), true, ""),
            prop("trust_safety.enforcement_action.expires_at", "expires_at", datetime(), false, "For time-boxed actions (a 7-day suspension)."),
            prop("trust_safety.enforcement_action.reversed_at", "reversed_at", datetime(), false, ""),
            prop("trust_safety.enforcement_action.reversal_reason", "reversal_reason", text(), false, ""),
            prop("trust_safety.enforcement_action.notified_subject", "notified_subject", boolean(), false, "Was a statement of reasons served."),
            prop("trust_safety.enforcement_action.notice_ref", "notice_ref", text(), false, ""),
            prop("trust_safety.enforcement_action.legal_basis", "legal_basis", text(), false, "Terms-of-service clause, statute or regulator instruction relied on."),
        ],
        &[
            "trust_safety.lt.action_on_subject",
            "trust_safety.lt.action_from_verdict",
            "trust_safety.lt.action_on_content",
        ],
    );

    // ═══ threat — the application-layer (Tirreno) shape ══════════════════════

    let user_account = ot(
        "trust_safety.user_account",
        "User account",
        "ts.threat",
        "The platform-local account: the threat domain's facet of a subject. Named `user_account` \
         because the core catalogue already owns `account` for the ledger sense.",
        vec![
            prop("trust_safety.user_account.id", "id", text(), true, "Canonical id: acct:<tenant>:<local-id>."),
            prop("trust_safety.user_account.subject_id", "subject_id", text(), true, "The party. See `ts.lt.account_is_subject`."),
            prop("trust_safety.user_account.handle", "handle", text(), false, ""),
            prop("trust_safety.user_account.email_hash", "email_hash", text(), false, "Hashed; the raw address lives once, on an `identifier` row."),
            prop("trust_safety.user_account.email_domain", "email_domain", text(), false, "Kept in the clear because domain reputation (disposable providers, freshly-registered domains) is a first-class signal and is not itself personal."),
            prop("trust_safety.user_account.created_at", "created_at", datetime(), true, ""),
            prop("trust_safety.user_account.signup_channel", "signup_channel", text(), false, "web | ios | android | api | invite | oauth:<idp>."),
            prop("trust_safety.user_account.signup_origin_id", "signup_origin_id", text(), false, "The network origin the account was created from — the single most reused signal in fake-account clustering."),
            prop("trust_safety.user_account.status", "status", lifecycle_status(), true, ""),
            prop("trust_safety.user_account.trust_tier", "trust_tier", text(), false, "new | probation | established | trusted | vip — cheap prior that gates how aggressively other signals act."),
            prop("trust_safety.user_account.kyc_level", "kyc_level", text(), false, "How far this account got through identity proofing; resolves to an `assurance_level`."),
            prop("trust_safety.user_account.lifetime_value", "lifetime_value", number(), false, "Exposure if wrong, in tenant base currency. A risk decision without an exposure number is not a decision."),
            prop("trust_safety.user_account.last_active_at", "last_active_at", datetime(), false, ""),
        ],
        &[
            "trust_safety.lt.account_is_subject",
            "trust_safety.lt.account_principal",
        ],
    );

    let login_session = ot(
        "trust_safety.login_session",
        "Login session",
        "ts.threat",
        "An authenticated session as the risk engine SEES it (the IAM side that minted it is \
         `session_issuance`). Named `login_session` to leave the core catalogue's generic \
         `session` alone.",
        vec![
            prop("trust_safety.login_session.id", "id", text(), true, "Canonical id: sess:<tenant>:<uuid>."),
            prop("trust_safety.login_session.account_id", "account_id", text(), true, ""),
            prop("trust_safety.login_session.device_fingerprint_id", "device_fingerprint_id", text(), false, ""),
            prop("trust_safety.login_session.origin_id", "origin_id", text(), false, ""),
            prop("trust_safety.login_session.started_at", "started_at", datetime(), true, ""),
            prop("trust_safety.login_session.ended_at", "ended_at", datetime(), false, ""),
            prop("trust_safety.login_session.end_reason", "end_reason", text(), false, "logout | expiry | revoked | forced_by_enforcement."),
            prop("trust_safety.login_session.auth_method", "auth_method", text(), false, "password | passkey | oauth | magic_link | sso | api_key."),
            prop("trust_safety.login_session.mfa_satisfied", "mfa_satisfied", boolean(), false, ""),
            prop("trust_safety.login_session.user_agent", "user_agent", text(), false, ""),
            prop("trust_safety.login_session.declared_timezone", "declared_timezone", text(), false, "Client-declared; disagreement with the origin's geography is the cheapest proxy signal there is."),
            prop("trust_safety.login_session.page_views", "page_views", number(), false, ""),
            prop("trust_safety.login_session.interaction_entropy", "interaction_entropy", number(), false, "Behavioural-biometric summary (timing/motion variance). Low entropy is automation."),
            prop("trust_safety.login_session.impossible_travel_km_h", "impossible_travel_km_h", number(), false, "Implied velocity from the previous session's origin."),
        ],
        &[
            "trust_safety.lt.session_of_account",
            "trust_safety.lt.session_device",
            "trust_safety.lt.session_origin",
        ],
    );

    let device_fingerprint = ot(
        "trust_safety.device_fingerprint",
        "Device fingerprint",
        "ts.threat",
        "A client-device fingerprint. One of the four identifier pivots that cluster subjects \
         across domains (device, network origin, payment instrument, identity document).",
        vec![
            prop("trust_safety.device_fingerprint.id", "id", text(), true, "Canonical id: fp:<hash>."),
            prop("trust_safety.device_fingerprint.fingerprint_hash", "fingerprint_hash", text(), true, "Composite hash. Stable-but-not-unique by nature; treated as evidence, never as identity."),
            prop("trust_safety.device_fingerprint.os", "os", text(), false, ""),
            prop("trust_safety.device_fingerprint.browser", "browser", text(), false, ""),
            prop("trust_safety.device_fingerprint.screen", "screen", text(), false, ""),
            prop("trust_safety.device_fingerprint.canvas_hash", "canvas_hash", text(), false, ""),
            prop("trust_safety.device_fingerprint.webgl_hash", "webgl_hash", text(), false, ""),
            prop("trust_safety.device_fingerprint.font_hash", "font_hash", text(), false, ""),
            prop("trust_safety.device_fingerprint.headless_suspected", "headless_suspected", boolean(), false, "Automation tells — missing APIs, impossible property combinations."),
            prop("trust_safety.device_fingerprint.emulator_suspected", "emulator_suspected", boolean(), false, ""),
            prop("trust_safety.device_fingerprint.spoofing_suspected", "spoofing_suspected", boolean(), false, "Fingerprint components mutually inconsistent — an anti-detect browser."),
            prop("trust_safety.device_fingerprint.account_count", "account_count", number(), false, "Accounts seen on this device. The multi-accounting number."),
            prop("trust_safety.device_fingerprint.first_seen", "first_seen", datetime(), false, ""),
            prop("trust_safety.device_fingerprint.last_seen", "last_seen", datetime(), false, ""),
        ],
        &[
            "trust_safety.lt.device_identifier",
            "trust_safety.lt.device_seen_on_account",
        ],
    );

    let network_origin = ot(
        "trust_safety.network_origin",
        "Network origin",
        "ts.threat",
        "Where a request came from — IP plus its ASN/hosting context. Named `network_origin` \
         rather than `ip` because the ASN, not the address, is the durable signal (addresses \
         rotate; the hosting provider does not).",
        vec![
            prop("trust_safety.network_origin.id", "id", text(), true, "Canonical id: origin:<ip-hash-or-prefix>."),
            prop("trust_safety.network_origin.ip_hash", "ip_hash", text(), false, "Hashed full address."),
            prop("trust_safety.network_origin.ip_prefix", "ip_prefix", text(), false, "Truncated network (/24, /48) — retained in the clear where the full address is not."),
            prop("trust_safety.network_origin.asn", "asn", text(), false, ""),
            prop("trust_safety.network_origin.as_org", "as_org", text(), false, ""),
            prop("trust_safety.network_origin.country", "country", text(), false, ""),
            prop("trust_safety.network_origin.region", "region", text(), false, ""),
            prop("trust_safety.network_origin.is_hosting", "is_hosting", boolean(), false, "Datacentre range — consumer traffic should not originate here."),
            prop("trust_safety.network_origin.is_vpn", "is_vpn", boolean(), false, ""),
            prop("trust_safety.network_origin.is_tor", "is_tor", boolean(), false, ""),
            prop("trust_safety.network_origin.is_residential_proxy", "is_residential_proxy", boolean(), false, "The expensive one to detect and the one that matters most."),
            prop("trust_safety.network_origin.reputation_score", "reputation_score", number(), false, ""),
            prop("trust_safety.network_origin.subject_count", "subject_count", number(), false, ""),
            prop("trust_safety.network_origin.first_seen", "first_seen", datetime(), false, ""),
            prop("trust_safety.network_origin.last_seen", "last_seen", datetime(), false, ""),
        ],
        &["trust_safety.lt.origin_identifier"],
    );

    let login_event = ot(
        "trust_safety.login_event",
        "Login event",
        "ts.threat",
        "One authentication attempt, success or failure. The highest-volume event in the stack and \
         the raw material of credential-stuffing and ATO detection.",
        vec![
            prop("trust_safety.login_event.id", "id", text(), true, "Canonical id: login:<uuid>."),
            prop("trust_safety.login_event.account_id", "account_id", text(), false, "Absent when the attempt named an account that does not exist — itself an enumeration signal."),
            prop("trust_safety.login_event.session_id", "session_id", text(), false, "Set only on success."),
            prop("trust_safety.login_event.origin_id", "origin_id", text(), false, ""),
            prop("trust_safety.login_event.device_fingerprint_id", "device_fingerprint_id", text(), false, ""),
            prop("trust_safety.login_event.ts", "ts", datetime(), true, ""),
            prop("trust_safety.login_event.outcome", "outcome", text(), true, "success | bad_password | unknown_account | mfa_failed | mfa_required | locked_out | challenged | blocked."),
            prop("trust_safety.login_event.factor_used", "factor_used", text(), false, "Which authentication factor was presented; resolves to an `authentication_factor`."),
            prop("trust_safety.login_event.failure_streak", "failure_streak", number(), false, ""),
            prop("trust_safety.login_event.attempts_from_origin_1h", "attempts_from_origin_1h", number(), false, "Velocity at the origin — the credential-stuffing feature."),
            prop("trust_safety.login_event.distinct_accounts_from_origin_1h", "distinct_accounts_from_origin_1h", number(), false, "Spraying: many accounts, one origin."),
            prop("trust_safety.login_event.new_device", "new_device", boolean(), false, ""),
        ],
        &[
            "trust_safety.lt.login_in_session",
            "trust_safety.lt.login_of_account",
            "trust_safety.lt.login_used_factor",
        ],
    );

    let ato_signal = ot(
        "trust_safety.account_takeover_signal",
        "Account-takeover signal",
        "ts.threat",
        "An emitted indication that an account is being taken over — a detector output, not a \
         conclusion. The conclusion is an `analyst_verdict`.",
        vec![
            prop("trust_safety.account_takeover_signal.id", "id", text(), true, "Canonical id: ato:<uuid>."),
            prop("trust_safety.account_takeover_signal.account_id", "account_id", text(), true, ""),
            prop("trust_safety.account_takeover_signal.session_id", "session_id", text(), false, ""),
            prop("trust_safety.account_takeover_signal.signal_type", "signal_type", text(), true, "impossible_travel | credential_stuffing | session_hijack | sim_swap | password_reset_abuse | mfa_fatigue | device_change | email_change_then_payout | dormant_reactivation."),
            prop("trust_safety.account_takeover_signal.confidence", "confidence", number(), false, "0..1."),
            prop("trust_safety.account_takeover_signal.severity", "severity", risk_band(), false, ""),
            prop("trust_safety.account_takeover_signal.evidence", "evidence", json(), false, "The facts that fired it, serialised — the analyst reads this, not the code."),
            prop("trust_safety.account_takeover_signal.detected_at", "detected_at", datetime(), true, ""),
            prop("trust_safety.account_takeover_signal.detector_ref", "detector_ref", text(), false, "Rule or model that emitted it."),
            prop("trust_safety.account_takeover_signal.auto_actioned", "auto_actioned", boolean(), false, ""),
        ],
        &[
            "trust_safety.lt.ato_of_account",
            "trust_safety.lt.ato_in_session",
            "trust_safety.lt.ato_verdict",
        ],
    );

    let fake_account_signal = ot(
        "trust_safety.fake_account_signal",
        "Fake-account signal",
        "ts.threat",
        "An indication that an account is not a genuine distinct human — bulk registration, \
         synthetic identity, farm behaviour. Carries a cluster id because fake accounts are only \
         ever interesting in groups.",
        vec![
            prop("trust_safety.fake_account_signal.id", "id", text(), true, "Canonical id: fake:<uuid>."),
            prop("trust_safety.fake_account_signal.account_id", "account_id", text(), true, ""),
            prop("trust_safety.fake_account_signal.signal_type", "signal_type", text(), true, "disposable_email | bulk_registration | shared_device | shared_instrument | name_entropy | bot_signup | synthetic_identity | referral_farming | reused_document."),
            prop("trust_safety.fake_account_signal.confidence", "confidence", number(), false, ""),
            prop("trust_safety.fake_account_signal.cluster_id", "cluster_id", text(), false, "The ring this account is placed in. Two accounts sharing a cluster share an identifier — the edge is inspectable, not a black-box grouping."),
            prop("trust_safety.fake_account_signal.cluster_size", "cluster_size", number(), false, ""),
            prop("trust_safety.fake_account_signal.pivot_identifier_id", "pivot_identifier_id", text(), false, "The identifier that joined this account to the cluster."),
            prop("trust_safety.fake_account_signal.detected_at", "detected_at", datetime(), true, ""),
            prop("trust_safety.fake_account_signal.detector_ref", "detector_ref", text(), false, ""),
        ],
        &[
            "trust_safety.lt.fake_of_account",
            "trust_safety.lt.fake_pivot_identifier",
            "trust_safety.lt.fake_verdict",
        ],
    );

    let abuse_event = ot(
        "trust_safety.abuse_event",
        "Application-logic abuse event",
        "ts.threat",
        "Abuse of the product's own rules rather than of its authentication — promo stacking, \
         refund abuse, scraping, API enumeration, free-tier farming. The category most stacks have \
         nowhere to put, which is why it goes uncounted.",
        vec![
            prop("trust_safety.abuse_event.id", "id", text(), true, "Canonical id: abuse:<uuid>."),
            prop("trust_safety.abuse_event.account_id", "account_id", text(), false, ""),
            prop("trust_safety.abuse_event.session_id", "session_id", text(), false, ""),
            prop("trust_safety.abuse_event.abuse_type", "abuse_type", text(), true, "promo_abuse | coupon_stacking | refund_abuse | chargeback_abuse | scraping | api_enumeration | free_tier_farming | multi_accounting | spam | resource_exhaustion | referral_fraud."),
            prop("trust_safety.abuse_event.endpoint", "endpoint", text(), false, "The route or product surface abused."),
            prop("trust_safety.abuse_event.ts", "ts", datetime(), true, ""),
            prop("trust_safety.abuse_event.rate", "rate", number(), false, "Observed rate against the permitted rate."),
            prop("trust_safety.abuse_event.rate_limit", "rate_limit", number(), false, ""),
            prop("trust_safety.abuse_event.monetary_exposure", "monetary_exposure", number(), false, "What the abuse costs if unstopped — the field that makes this domain comparable with payment fraud."),
            prop("trust_safety.abuse_event.currency", "currency", text(), false, ""),
            prop("trust_safety.abuse_event.detector_ref", "detector_ref", text(), false, ""),
        ],
        &[
            "trust_safety.lt.abuse_of_account",
            "trust_safety.lt.abuse_in_session",
        ],
    );

    // ═══ financial crime / AML — the Marble + Ojuri shape ════════════════════

    let transaction = ot(
        "trust_safety.transaction",
        "Transaction",
        "ts.financial_crime",
        "A movement of value. The object the real-time engine must decide on before it completes, \
         and the object the AML rules re-read in aggregate afterwards — the same row serving both \
         the millisecond path and the batch path.",
        vec![
            prop("trust_safety.transaction.id", "id", text(), true, "Canonical id: txn:<tenant>:<ref>."),
            prop("trust_safety.transaction.subject_id", "subject_id", text(), true, "The party moving the value."),
            prop("trust_safety.transaction.instrument_id", "instrument_id", text(), false, ""),
            prop("trust_safety.transaction.counterparty_id", "counterparty_id", text(), false, ""),
            prop("trust_safety.transaction.ts", "ts", datetime(), true, ""),
            prop("trust_safety.transaction.amount", "amount", number(), true, ""),
            prop("trust_safety.transaction.currency", "currency", text(), true, ""),
            prop("trust_safety.transaction.amount_base", "amount_base", number(), false, "Converted to the tenant's base currency at the rate in force — thresholds are written in one currency."),
            prop("trust_safety.transaction.direction", "direction", text(), true, "inbound | outbound | internal."),
            prop("trust_safety.transaction.channel", "channel", text(), false, "card_present | card_not_present | bank_transfer | instant_payment | wallet | crypto | cash | cheque."),
            prop("trust_safety.transaction.mcc", "mcc", text(), false, "Merchant category code."),
            prop("trust_safety.transaction.merchant_ref", "merchant_ref", text(), false, ""),
            prop("trust_safety.transaction.origin_country", "origin_country", text(), false, ""),
            prop("trust_safety.transaction.destination_country", "destination_country", text(), false, ""),
            prop("trust_safety.transaction.status", "status", text(), true, "pending | authorised | settled | declined | reversed | chargeback."),
            prop("trust_safety.transaction.is_first_to_counterparty", "is_first_to_counterparty", boolean(), false, "First payment to a new payee — the single strongest APP-scam feature."),
            prop("trust_safety.transaction.iso20022_message_type", "iso20022_message_type", text(), false, "ISO 20022 message this came from — pacs.008 | pacs.004 | pain.001 | camt.053 | camt.054. The lingua franca of every modern rail, and the reason the fields below are named as they are."),
            prop("trust_safety.transaction.end_to_end_id", "end_to_end_id", text(), false, "ISO 20022 EndToEndIdentification — survives the whole chain, so it is the join key for a payment seen at two institutions."),
            prop("trust_safety.transaction.uetr", "uetr", text(), false, "Unique end-to-end transaction reference (UUIDv4), the tracker id on cross-border payments."),
            prop("trust_safety.transaction.purpose_code", "purpose_code", text(), false, "ISO 20022 ExternalPurposeCode (SALA, SUPP, TRAD…). A purpose code that disagrees with the observed behaviour is a classic laundering tell."),
            prop("trust_safety.transaction.remittance_information", "remittance_information", text(), false, "Structured or unstructured remittance data. Free-text here is where scam narratives and PII both show up."),
            prop("trust_safety.transaction.travel_rule_complete", "travel_rule_complete", boolean(), false, "FATF Recommendation 16: originator AND beneficiary information present and complete. Incomplete is itself a reportable condition on the receiving side."),
            prop("trust_safety.transaction.travel_rule_ref", "travel_rule_ref", text(), false, "The travel-rule payload/protocol reference (IVMS101 message, TRP/OpenVASP envelope) for crypto rails."),
            prop("trust_safety.transaction.threshold_report_required", "threshold_report_required", boolean(), false, "Crosses a statutory reporting threshold (AUSTRAC TTR, FinCEN CTR, PBOC large-value). Computed per regime — the amounts differ and so do the currencies, which is why this is a flag and not a hard-coded number."),
        ],
        &[
            "trust_safety.lt.transaction_of_subject",
            "trust_safety.lt.transaction_instrument",
            "trust_safety.lt.transaction_counterparty",
            "trust_safety.lt.transaction_account",
            "trust_safety.lt.transaction_session",
        ],
    );

    let payment_instrument = ot(
        "trust_safety.payment_instrument",
        "Payment instrument",
        "ts.financial_crime",
        "The means of payment — card token, bank account, wallet, crypto address. An identifier \
         pivot: one instrument across many subjects is a bust-out or a stolen-card ring. Named \
         `payment_instrument` because the core catalogue's `instrument` is the securities sense.",
        vec![
            prop(
                "trust_safety.payment_instrument.id",
                "id",
                text(),
                true,
                "Canonical id: instr:<kind>:<token>.",
            ),
            prop(
                "trust_safety.payment_instrument.instrument_kind",
                "instrument_kind",
                text(),
                true,
                "card | bank_account | wallet | crypto_address | voucher | direct_debit.",
            ),
            prop(
                "trust_safety.payment_instrument.token",
                "token",
                text(),
                true,
                "Network token or vault reference. Never a PAN.",
            ),
            prop(
                "trust_safety.payment_instrument.bin",
                "bin",
                text(),
                false,
                "Issuer BIN — prepaid/virtual/commercial flags come from here.",
            ),
            prop(
                "trust_safety.payment_instrument.issuer",
                "issuer",
                text(),
                false,
                "",
            ),
            prop(
                "trust_safety.payment_instrument.issuer_country",
                "issuer_country",
                text(),
                false,
                "",
            ),
            prop(
                "trust_safety.payment_instrument.is_prepaid",
                "is_prepaid",
                boolean(),
                false,
                "",
            ),
            prop(
                "trust_safety.payment_instrument.is_virtual",
                "is_virtual",
                boolean(),
                false,
                "",
            ),
            prop(
                "trust_safety.payment_instrument.holder_name_hash",
                "holder_name_hash",
                text(),
                false,
                "Compared against the identity claim, not displayed.",
            ),
            prop(
                "trust_safety.payment_instrument.name_match_state",
                "name_match_state",
                text(),
                false,
                "match | close | mismatch | unchecked — confirmation-of-payee.",
            ),
            prop(
                "trust_safety.payment_instrument.added_at",
                "added_at",
                datetime(),
                false,
                "",
            ),
            prop(
                "trust_safety.payment_instrument.verification_state",
                "verification_state",
                text(),
                false,
                "unconfirmed | micro_deposit | 3ds_verified | penny_drop | issuer_confirmed.",
            ),
            prop(
                "trust_safety.payment_instrument.subject_count",
                "subject_count",
                number(),
                false,
                "How many subjects have presented this instrument.",
            ),
            prop(
                "trust_safety.payment_instrument.status",
                "status",
                lifecycle_status(),
                false,
                "",
            ),
        ],
        &[
            "trust_safety.lt.instrument_held_by",
            "trust_safety.lt.instrument_identifier",
        ],
    );

    let counterparty = ot(
        "trust_safety.counterparty",
        "Counterparty",
        "ts.financial_crime",
        "The other side of a transaction — the AML domain's facet of a party. When the \
         counterparty is also a customer, this row and their `user_account` resolve to the SAME \
         `subject`; that is the entire reason the spine exists.",
        vec![
            prop("trust_safety.counterparty.id", "id", text(), true, "Canonical id: cpty:<scheme>:<ref>."),
            prop("trust_safety.counterparty.subject_id", "subject_id", text(), false, "Set once resolved; empty for a genuinely external party."),
            prop("trust_safety.counterparty.name", "name", text(), false, "As presented on the payment. Deliberately not normalised away — screening matches against what was actually sent."),
            prop("trust_safety.counterparty.counterparty_kind", "counterparty_kind", text(), false, "individual | business | financial_institution | exchange | government | unknown."),
            prop("trust_safety.counterparty.jurisdiction", "jurisdiction", text(), false, ""),
            prop("trust_safety.counterparty.account_ref_hash", "account_ref_hash", text(), false, "Hashed IBAN/account/address."),
            prop("trust_safety.counterparty.relationship", "relationship", text(), false, "payer | payee | beneficial_owner | intermediary."),
            prop("trust_safety.counterparty.is_internal", "is_internal", boolean(), false, "Both sides on-platform — an internal transfer that never leaves, and a favourite laundering path."),
            prop("trust_safety.counterparty.risk_rating", "risk_rating", risk_band(), false, ""),
            prop("trust_safety.counterparty.first_seen", "first_seen", datetime(), false, ""),
            prop("trust_safety.counterparty.transaction_count", "transaction_count", number(), false, ""),
        ],
        &["trust_safety.lt.counterparty_is_subject"],
    );

    let detection_rule = ot(
        "trust_safety.detection_rule",
        "Detection rule",
        "ts.financial_crime",
        "A declared detection scenario — the Marble shape: authored, versioned, deployable to \
         shadow before live, and measured on its own trigger and false-positive rates. The logic \
         is referenced, never embedded as Rust: rules are data.",
        vec![
            prop("trust_safety.detection_rule.id", "id", text(), true, "Canonical id: rule:<family>:<name>:<version>."),
            prop("trust_safety.detection_rule.name", "name", text(), true, ""),
            prop("trust_safety.detection_rule.scenario", "scenario", text(), false, "structuring | rapid_movement | high_risk_jurisdiction | dormant_then_active | round_amount | velocity | mule_pattern | sanctions_evasion | card_testing."),
            prop("trust_safety.detection_rule.version", "version", text(), true, ""),
            prop("trust_safety.detection_rule.logic_ref", "logic_ref", text(), true, "Where the predicate lives (an expression id, a fold spec). Data, not a match arm."),
            prop("trust_safety.detection_rule.severity", "severity", risk_band(), false, ""),
            prop("trust_safety.detection_rule.score_weight", "score_weight", number(), false, "Contribution to a composite risk score when it fires."),
            prop("trust_safety.detection_rule.status", "status", text(), true, "draft | shadow | live | retired."),
            prop("trust_safety.detection_rule.effective_from", "effective_from", datetime(), false, ""),
            prop("trust_safety.detection_rule.effective_to", "effective_to", datetime(), false, ""),
            prop("trust_safety.detection_rule.owner", "owner", text(), false, ""),
            prop("trust_safety.detection_rule.regulatory_ref", "regulatory_ref", text(), false, "The obligation it discharges — a rule nobody can trace to an obligation is a rule nobody will retire."),
            prop("trust_safety.detection_rule.trigger_rate", "trigger_rate", number(), false, "Fires per thousand evaluations, current window."),
            prop("trust_safety.detection_rule.false_positive_rate", "false_positive_rate", number(), false, "From analyst verdicts, not from a guess."),
        ],
        &[],
    );

    let rule_evaluation = ot(
        "trust_safety.rule_evaluation",
        "Rule evaluation",
        "ts.financial_crime",
        "One rule run against one object, recorded whether it hit or missed. Misses are kept on \
         purpose: 'which rules did NOT fire on this transaction' is the question every post-mortem \
         and every shadow-mode comparison asks.",
        vec![
            prop("trust_safety.rule_evaluation.id", "id", text(), true, "Canonical id: eval:<uuid>."),
            prop("trust_safety.rule_evaluation.rule_id", "rule_id", text(), true, ""),
            prop("trust_safety.rule_evaluation.rule_version", "rule_version", text(), false, "Pinned at evaluation time — the rule will change and this row must stay explainable."),
            prop("trust_safety.rule_evaluation.evaluated_object_type", "evaluated_object_type", text(), true, ""),
            prop("trust_safety.rule_evaluation.evaluated_object_id", "evaluated_object_id", text(), true, ""),
            prop("trust_safety.rule_evaluation.subject_id", "subject_id", text(), false, ""),
            prop("trust_safety.rule_evaluation.outcome", "outcome", text(), true, "hit | miss | error | skipped."),
            prop("trust_safety.rule_evaluation.score_contribution", "score_contribution", number(), false, ""),
            prop("trust_safety.rule_evaluation.evidence", "evidence", json(), false, "The bound values that made it hit."),
            prop("trust_safety.rule_evaluation.evaluated_at", "evaluated_at", datetime(), true, ""),
            prop("trust_safety.rule_evaluation.latency_us", "latency_us", number(), false, ""),
            prop("trust_safety.rule_evaluation.mode", "mode", text(), false, "live | shadow | backtest."),
        ],
        &[
            "trust_safety.lt.evaluation_of_rule",
            "trust_safety.lt.evaluation_of_transaction",
        ],
    );

    let alert = ot(
        "trust_safety.alert",
        "Alert",
        "ts.financial_crime",
        "Something crossed a threshold and a human now owes it attention. Deliberately \
         `trust_safety.alert` beside the core catalogue's monitoring `alert`: an AML alert has an \
         SLA, a disposition and a regulator behind it.",
        vec![
            prop(
                "trust_safety.alert.id",
                "id",
                text(),
                true,
                "Canonical id: alert:<tenant>:<seq>.",
            ),
            prop(
                "trust_safety.alert.subject_id",
                "subject_id",
                text(),
                false,
                "",
            ),
            prop(
                "trust_safety.alert.trigger_kind",
                "trigger_kind",
                text(),
                true,
                "rule | model | screening | manual | external_referral.",
            ),
            prop(
                "trust_safety.alert.trigger_ref",
                "trigger_ref",
                text(),
                false,
                "The rule, model or list that produced it.",
            ),
            prop(
                "trust_safety.alert.severity",
                "severity",
                risk_band(),
                true,
                "",
            ),
            prop(
                "trust_safety.alert.opened_at",
                "opened_at",
                datetime(),
                true,
                "",
            ),
            prop(
                "trust_safety.alert.sla_due_at",
                "sla_due_at",
                datetime(),
                false,
                "",
            ),
            prop(
                "trust_safety.alert.status",
                "status",
                case_status(),
                true,
                "",
            ),
            prop(
                "trust_safety.alert.case_id",
                "case_id",
                text(),
                false,
                "Alerts aggregate into a case; an alert with no case is an alert nobody owns.",
            ),
            prop(
                "trust_safety.alert.aggregated_count",
                "aggregated_count",
                number(),
                false,
                "Duplicate firings folded into this one row.",
            ),
            prop(
                "trust_safety.alert.exposure_amount",
                "exposure_amount",
                number(),
                false,
                "",
            ),
        ],
        &[
            "trust_safety.lt.alert_in_case",
            "trust_safety.lt.alert_from_rule",
            "trust_safety.lt.alert_from_abuse",
        ],
    );

    let transaction_decision = ot(
        "trust_safety.transaction_decision",
        "Transaction decision",
        "ts.financial_crime",
        "The inline verdict — allow / review / step-up / block — taken while the payment is still \
         open, on a latency budget (the Ojuri shape: a model inference in tens of microseconds \
         inside a single-digit-millisecond response). Distinct from `enforcement_action`, which is \
         the durable consequence: this one is a fork in a request.",
        vec![
            prop("trust_safety.transaction_decision.id", "id", text(), true, "Canonical id: decision:<uuid>."),
            prop("trust_safety.transaction_decision.transaction_id", "transaction_id", text(), true, ""),
            prop("trust_safety.transaction_decision.outcome", "outcome", decision_outcome(), true, ""),
            prop("trust_safety.transaction_decision.score_id", "score_id", text(), false, "The risk score relied on."),
            prop("trust_safety.transaction_decision.rule_hits", "rule_hits", string_array(), false, "Rule ids that fired, in precedence order."),
            prop("trust_safety.transaction_decision.reason_codes", "reason_codes", string_array(), false, ""),
            prop("trust_safety.transaction_decision.decided_by", "decided_by", text(), false, "model | rule | policy | analyst | fallback — `fallback` meaning the engine timed out and the safe default applied, which must be visible."),
            prop("trust_safety.transaction_decision.decided_at", "decided_at", datetime(), true, ""),
            prop("trust_safety.transaction_decision.latency_ms", "latency_ms", number(), false, ""),
            prop("trust_safety.transaction_decision.policy_version", "policy_version", text(), false, ""),
            prop("trust_safety.transaction_decision.overridden_by_verdict_id", "overridden_by_verdict_id", text(), false, "Set when a human later reversed it — the label the next model fit learns from."),
            prop("trust_safety.transaction_decision.sca_applied", "sca_applied", boolean(), false, "PSD2/PSD3 (EU): was strong customer authentication performed. The single field that decides who bears the loss."),
            prop("trust_safety.transaction_decision.sca_exemption", "sca_exemption", text(), false, "low_value | recurring | trusted_beneficiary | transaction_risk_analysis | corporate | delegated | none. Claiming the TRA exemption binds you to a published fraud rate — so the exemption claimed must be stored per decision, not per policy."),
            prop("trust_safety.transaction_decision.three_ds_version", "three_ds_version", text(), false, "EMV 3-D Secure version and outcome, where the rail has one."),
            prop("trust_safety.transaction_decision.liability_holder", "liability_holder", text(), false, "issuer | acquirer | merchant | customer | platform — under Reg E (US), the ePayments Code (AU) or PSD2 (EU) the answer differs, and it must be decided at decision time rather than reconstructed during a dispute."),
            prop("trust_safety.transaction_decision.scam_suspected", "scam_suspected", boolean(), false, "Australia's Scams Prevention Framework Act 2025 and the UK APP reimbursement rules: a payment the customer *authorised* but was deceived into. Distinct from fraud — the customer is the victim and the controls are prevention, warning and disruption, not decline."),
            prop("trust_safety.transaction_decision.scam_typology", "scam_typology", text(), false, "investment | romance | invoice_redirection | impersonation_authority | remote_access | purchase | employment | crypto_recovery."),
            prop("trust_safety.transaction_decision.warning_shown", "warning_shown", text(), false, "Which interstitial/warning the customer was given before proceeding — evidence for both the reimbursement question and the regulator's effectiveness question."),
        ],
        &[
            "trust_safety.lt.decision_of_transaction",
            "trust_safety.lt.decision_used_score",
        ],
    );

    let screening_list = ot(
        "trust_safety.screening_list",
        "Screening list",
        "ts.financial_crime",
        "A sanctions / PEP / adverse-media / internal list, as a versioned artefact. Versioned \
         because 'were they on the list on the day we paid them' is the only question that matters \
         after the fact.",
        vec![
            prop("trust_safety.screening_list.id", "id", text(), true, "Canonical id: list:<provider>:<name>."),
            prop("trust_safety.screening_list.name", "name", text(), true, "OFAC SDN | OFAC SSI | EU Consolidated | UN 1267 | UK OFSI | DFAT Consolidated (AU) | MOFCOM Unreliable Entity List (CN) | internal_blocklist | pep_register | adverse_media."),
            prop("trust_safety.screening_list.list_type", "list_type", text(), true, "sanctions | counter_sanctions | export_control | pep | adverse_media | internal | law_enforcement. `counter_sanctions` is not a rounding error: China's Anti-Foreign Sanctions Law and unreliable-entity listings can make complying with one regime a breach of another, and a stack that cannot even name the second list cannot surface the conflict."),
            prop("trust_safety.screening_list.provider", "provider", text(), false, ""),
            prop("trust_safety.screening_list.jurisdiction", "jurisdiction", text(), false, ""),
            prop("trust_safety.screening_list.version", "version", text(), true, ""),
            prop("trust_safety.screening_list.refreshed_at", "refreshed_at", datetime(), false, "Staleness is a finding in its own right."),
            prop("trust_safety.screening_list.entry_count", "entry_count", number(), false, ""),
            prop("trust_safety.screening_list.source_url", "source_url", text(), false, ""),
        ],
        &[],
    );

    let screening_hit = ot(
        "trust_safety.screening_hit",
        "Screening hit",
        "ts.financial_crime",
        "A name match against a list — sanctions or PEP. Almost always a false positive on first \
         pass, which is why the match mechanics (`match_type`, `match_score`) are recorded next to \
         the disposition rather than thrown away.",
        vec![
            prop("trust_safety.screening_hit.id", "id", text(), true, "Canonical id: hit:<uuid>."),
            prop("trust_safety.screening_hit.subject_id", "subject_id", text(), false, ""),
            prop("trust_safety.screening_hit.counterparty_id", "counterparty_id", text(), false, ""),
            prop("trust_safety.screening_hit.list_id", "list_id", text(), true, ""),
            prop("trust_safety.screening_hit.list_version", "list_version", text(), false, "Pinned — see `screening_list`."),
            prop("trust_safety.screening_hit.matched_entry_ref", "matched_entry_ref", text(), false, ""),
            prop("trust_safety.screening_hit.matched_name", "matched_name", text(), false, ""),
            prop("trust_safety.screening_hit.match_score", "match_score", number(), false, "0..1."),
            prop("trust_safety.screening_hit.match_type", "match_type", text(), false, "exact | fuzzy | phonetic | alias | transliteration | dob_only."),
            prop("trust_safety.screening_hit.hit_type", "hit_type", text(), true, "sanction | pep | relative_close_associate | adverse_media | internal_block."),
            prop("trust_safety.screening_hit.status", "status", text(), true, "pending | true_match | false_positive | discounted."),
            prop("trust_safety.screening_hit.screened_at", "screened_at", datetime(), true, ""),
            prop("trust_safety.screening_hit.whitelist_until", "whitelist_until", datetime(), false, "A discounted hit stays discounted until the list version changes — otherwise the same false positive is re-worked forever."),
            prop("trust_safety.screening_hit.ownership_derived", "ownership_derived", boolean(), false, "OFAC's 50 Percent Rule (and its EU/UK analogues): the party is NOT itself listed, but is owned 50%+ by parties who are. Blocking is still required, the name match will never fire, and the derivation chain is the evidence — so it needs its own flag."),
            prop("trust_safety.screening_hit.ownership_chain", "ownership_chain", json(), false, "The ownership/control path that produced an `ownership_derived` hit, serialised."),
            prop("trust_safety.screening_hit.blocked_property_report_due_at", "blocked_property_report_due_at", datetime(), false, "Blocked/rejected transaction reporting deadline (OFAC: within 10 business days; annual report thereafter). A separate clock from the SAR one, on a separate object, because they are separately enforceable."),
        ],
        &[
            "trust_safety.lt.hit_against_list",
            "trust_safety.lt.hit_on_counterparty",
            "trust_safety.lt.hit_on_subject",
        ],
    );

    let investigation = ot(
        "trust_safety.investigation",
        "Investigation",
        "ts.financial_crime",
        "The analyst work on a case: what was looked at, what was concluded, whether a report was \
         filed. `generated_by` distinguishes a human narrative from an LLM-drafted one (the Ojuri \
         FIA shape) — a drafted narrative is a starting point and must never be recorded as a \
         human conclusion.",
        vec![
            prop("trust_safety.investigation.id", "id", text(), true, "Canonical id: inv:<uuid>."),
            prop("trust_safety.investigation.case_id", "case_id", text(), true, ""),
            prop("trust_safety.investigation.opened_at", "opened_at", datetime(), true, ""),
            prop("trust_safety.investigation.closed_at", "closed_at", datetime(), false, ""),
            prop("trust_safety.investigation.analyst_ref", "analyst_ref", text(), false, ""),
            prop("trust_safety.investigation.narrative", "narrative", long_text(), false, "The written account. Goes to the regulator largely as written."),
            prop("trust_safety.investigation.generated_by", "generated_by", text(), false, "analyst | llm_draft | llm_draft_analyst_edited. An unedited draft is not a conclusion."),
            prop("trust_safety.investigation.evidence_refs", "evidence_refs", string_array(), false, "Object ids examined — transactions, sessions, documents, content."),
            prop("trust_safety.investigation.hours_spent", "hours_spent", number(), false, ""),
            prop("trust_safety.investigation.report_filed", "report_filed", boolean(), false, "SAR/SMR/STR filed."),
            prop("trust_safety.investigation.report_type", "report_type", text(), false, "sar_us | ctr_us | smr_au | ttr_au | ifti_au | str_eu | str_cn | sar_uk | none. Each has its own clock and its own regulator; one boolean cannot carry that."),
            prop("trust_safety.investigation.regulator", "regulator", text(), false, "fincen_us | austrac_au | camlmac_cn | fiu_eu | nca_uk — who it goes to."),
            prop("trust_safety.investigation.report_due_at", "report_due_at", datetime(), false, "The statutory filing deadline. Deadlines differ per report type AND per regime (a suspicious-matter clock is not a threshold-report clock), so the date is computed once and stored, never re-derived in a UI."),
            prop("trust_safety.investigation.report_reference", "report_reference", text(), false, ""),
            prop("trust_safety.investigation.report_filed_at", "report_filed_at", datetime(), false, ""),
            prop("trust_safety.investigation.tipping_off_restricted", "tipping_off_restricted", boolean(), false, "If set, the subject may not be told — this row's existence is itself restricted, and any notification or DSR export must honour it."),
        ],
        &["trust_safety.lt.investigation_in_case"],
    );

    let behaviour_profile = ot(
        "trust_safety.behaviour_profile",
        "Behaviour profile",
        "ts.financial_crime",
        "A subject's rolling behavioural aggregate over a window — counts, sums, distinct \
         counterparties, graph degree (the Ojuri PAA shape: velocity profiles and a payment graph \
         kept hot so the inline scorer reads a coordinate instead of recomputing a scan). This is \
         the feature side of the spine: one profile type feeds the payment scorer, the ATO \
         detector and the abuse detector.",
        vec![
            prop("trust_safety.behaviour_profile.id", "id", text(), true, "Canonical id: profile:<subject>:<window>."),
            prop("trust_safety.behaviour_profile.subject_id", "subject_id", text(), true, ""),
            prop("trust_safety.behaviour_profile.window", "window", text(), true, "1h | 24h | 7d | 30d | lifetime."),
            prop("trust_safety.behaviour_profile.event_count", "event_count", number(), false, ""),
            prop("trust_safety.behaviour_profile.amount_sum", "amount_sum", number(), false, ""),
            prop("trust_safety.behaviour_profile.amount_mean", "amount_mean", number(), false, ""),
            prop("trust_safety.behaviour_profile.amount_zscore", "amount_zscore", number(), false, "Against this subject's own history, not the population's — the population mean is not the customer."),
            prop("trust_safety.behaviour_profile.distinct_instruments", "distinct_instruments", number(), false, ""),
            prop("trust_safety.behaviour_profile.distinct_counterparties", "distinct_counterparties", number(), false, ""),
            prop("trust_safety.behaviour_profile.distinct_devices", "distinct_devices", number(), false, ""),
            prop("trust_safety.behaviour_profile.distinct_origins", "distinct_origins", number(), false, ""),
            prop("trust_safety.behaviour_profile.graph_degree", "graph_degree", number(), false, "Degree in the payment graph."),
            prop("trust_safety.behaviour_profile.graph_component_size", "graph_component_size", number(), false, "Size of the connected component — mule networks show up here before they show up anywhere else."),
            prop("trust_safety.behaviour_profile.computed_at", "computed_at", datetime(), true, ""),
            prop("trust_safety.behaviour_profile.staleness_s", "staleness_s", number(), false, "How old the aggregate was when read. A stale profile silently degrades every score built on it."),
        ],
        &["trust_safety.lt.profile_of_subject"],
    );

    // ═══ identity & KYC ══════════════════════════════════════════════════════

    let identity_claim = ot(
        "trust_safety.identity_claim",
        "Identity claim",
        "ts.identity",
        "WHO SOMEONE SAYS THEY ARE — asserted, not established. The identity domain's facet of a \
         subject. Kept strictly separate from `verification_outcome`, which is what was actually \
         proven: conflating the two is how unconfirmed data ends up trusted.",
        vec![
            prop("trust_safety.identity_claim.id", "id", text(), true, "Canonical id: claim:<uuid>."),
            prop("trust_safety.identity_claim.subject_id", "subject_id", text(), true, ""),
            prop("trust_safety.identity_claim.claimed_name", "claimed_name", text(), false, "PII."),
            prop("trust_safety.identity_claim.claimed_dob_hash", "claimed_dob_hash", text(), false, "Hashed; matched, never browsed."),
            prop("trust_safety.identity_claim.claimed_address", "claimed_address", text(), false, "PII."),
            prop("trust_safety.identity_claim.nationality", "nationality", text(), false, ""),
            prop("trust_safety.identity_claim.tax_residency", "tax_residency", text(), false, ""),
            prop("trust_safety.identity_claim.claim_source", "claim_source", text(), true, "self_asserted | document | authoritative_registry | third_party_idp | relying_party_assertion."),
            prop("trust_safety.identity_claim.claimed_at", "claimed_at", datetime(), true, ""),
            prop("trust_safety.identity_claim.is_business_claim", "is_business_claim", boolean(), false, "KYB rather than KYC — the beneficial-ownership chain hangs off this."),
            prop("trust_safety.identity_claim.beneficial_owner_of", "beneficial_owner_of", text(), false, "Subject id of the legal entity this natural person ultimately owns."),
            prop("trust_safety.identity_claim.pii", "pii", boolean(), true, "Always true."),
        ],
        &["trust_safety.lt.claim_is_subject"],
    );

    let identity_document = ot(
        "trust_safety.identity_document",
        "Identity document",
        "ts.identity",
        "A document presented to support a claim, with its type and ISSUING AUTHORITY — the \
         authority matters as much as the type, since acceptance rules and forgery rates are \
         per-issuer, not per-document-class. Also an identifier pivot: one document number across \
         two subjects is either an error or a synthetic identity.",
        vec![
            prop("trust_safety.identity_document.id", "id", text(), true, "Canonical id: doc:<type>:<hash>."),
            prop("trust_safety.identity_document.claim_id", "claim_id", text(), true, ""),
            prop("trust_safety.identity_document.doc_type", "doc_type", text(), true, "passport | drivers_licence | national_id | residence_permit | birth_certificate | utility_bill | bank_statement | company_extract."),
            prop("trust_safety.identity_document.issuing_authority", "issuing_authority", text(), false, "The body that issued it (e.g. 'Service Tasmania', 'DFAT')."),
            prop("trust_safety.identity_document.issuing_country", "issuing_country", text(), false, ""),
            prop("trust_safety.identity_document.document_number_hash", "document_number_hash", text(), false, ""),
            prop("trust_safety.identity_document.issued_at", "issued_at", date(), false, ""),
            prop("trust_safety.identity_document.expires_at", "expires_at", date(), false, ""),
            prop("trust_safety.identity_document.mrz_present", "mrz_present", boolean(), false, "Machine-readable zone parsed and checksum-valid."),
            prop("trust_safety.identity_document.chip_verified", "chip_verified", boolean(), false, "NFC/eMRTD chip read and its signature validated — the only cryptographic proof in the whole document flow."),
            prop("trust_safety.identity_document.authenticity_score", "authenticity_score", number(), false, ""),
            prop("trust_safety.identity_document.tamper_flags", "tamper_flags", string_array(), false, "font_mismatch | photo_substitution | digital_manipulation | template_mismatch | screen_capture."),
            prop("trust_safety.identity_document.image_ref", "image_ref", text(), false, "Where the scan lives. Retention on this field is the shortest in the catalogue."),
            prop("trust_safety.identity_document.doc_format", "doc_format", text(), false, "physical | emrtd_chip | mdl_iso18013_5 | eudi_pid | verifiable_credential | scanned_copy. A cryptographically-verifiable mDL and a photo of a licence are not the same evidence and must not share a confidence scale."),
            prop("trust_safety.identity_document.issuing_authority_code", "issuing_authority_code", text(), false, "ICAO Doc 9303 three-letter issuing state/authority code, where applicable."),
            prop("trust_safety.identity_document.passive_authentication_passed", "passive_authentication_passed", boolean(), false, "ICAO 9303 passive authentication: the chip's Document Security Object verified against a trusted CSCA certificate. This — not `authenticity_score` — is the only cryptographic proof the document is genuine."),
            prop("trust_safety.identity_document.chip_clone_check", "chip_clone_check", boolean(), false, "Active/chip authentication passed: the chip proved possession of its private key, so it is not a clone of a genuine chip's data."),
            prop("trust_safety.identity_document.csca_trust_anchor", "csca_trust_anchor", text(), false, "Which country-signing certificate the verification chained to. A pass against an untrusted anchor is not a pass."),
            prop("trust_safety.identity_document.iso18013_5_verified", "iso18013_5_verified", boolean(), false, "Mobile driving licence presented and its issuer signature verified per ISO/IEC 18013-5, with selective disclosure of only the requested attributes."),
        ],
        &[
            "trust_safety.lt.document_of_claim",
            "trust_safety.lt.document_identifier",
        ],
    );

    let verification_attempt = ot(
        "trust_safety.verification_attempt",
        "Verification attempt",
        "ts.identity",
        "One run at proving a claim — the workflow instance. Attempts are kept individually, \
         including abandoned ones: retry patterns are themselves a fraud signal (six attempts, six \
         different documents).",
        vec![
            prop("trust_safety.verification_attempt.id", "id", text(), true, "Canonical id: vattempt:<uuid>."),
            prop("trust_safety.verification_attempt.subject_id", "subject_id", text(), true, ""),
            prop("trust_safety.verification_attempt.claim_id", "claim_id", text(), false, ""),
            prop("trust_safety.verification_attempt.method", "method", text(), true, "document | database_lookup | biometric | knowledge_based | bank_account | credit_file | video_interview | real_name_registry_cn | digital_id_broker | wallet_credential. `real_name_registry_cn` is the Cybersecurity Law's real-name requirement for messaging/publishing services — a verification the platform is compelled to perform, which is a materially different thing from one it chose to, and the ontology should not flatten the two."),
            prop("trust_safety.verification_attempt.provider", "provider", text(), false, "The IDV vendor or registry used. Named rather than assumed, because acceptance rates differ per provider and per country."),
            prop("trust_safety.verification_attempt.started_at", "started_at", datetime(), true, ""),
            prop("trust_safety.verification_attempt.completed_at", "completed_at", datetime(), false, ""),
            prop("trust_safety.verification_attempt.status", "status", text(), true, "started | abandoned | completed | error | expired."),
            prop("trust_safety.verification_attempt.retry_index", "retry_index", number(), false, "Nth attempt for this subject."),
            prop("trust_safety.verification_attempt.origin_id", "origin_id", text(), false, "Where it was performed from — a KYC completed over a residential proxy is not the same event."),
            prop("trust_safety.verification_attempt.device_fingerprint_id", "device_fingerprint_id", text(), false, ""),
            prop("trust_safety.verification_attempt.cost", "cost", number(), false, "Per-check cost; the reason step-up must be targeted."),
        ],
        &[
            "trust_safety.lt.attempt_of_claim",
            "trust_safety.lt.attempt_on_device",
        ],
    );

    let liveness_check = ot(
        "trust_safety.liveness_check",
        "Liveness check",
        "ts.identity",
        "The biometric leg: is there a real person here now, and are they the person on the \
         document. Split out from `verification_attempt` because the failure modes are their own \
         (injection, deepfake, replay) and moving fast enough that they need their own row shape.",
        vec![
            prop("trust_safety.liveness_check.id", "id", text(), true, "Canonical id: liveness:<uuid>."),
            prop("trust_safety.liveness_check.attempt_id", "attempt_id", text(), true, ""),
            prop("trust_safety.liveness_check.modality", "modality", text(), true, "passive | active_challenge | video | voice."),
            prop("trust_safety.liveness_check.liveness_score", "liveness_score", number(), false, ""),
            prop("trust_safety.liveness_check.face_match_score", "face_match_score", number(), false, "Against the document portrait."),
            prop("trust_safety.liveness_check.passed", "passed", boolean(), true, ""),
            prop("trust_safety.liveness_check.spoof_suspected", "spoof_suspected", text(), false, "none | printed_photo | screen_replay | mask | deepfake | camera_injection — injection attacks bypass the camera entirely and are not detectable from the image alone."),
            prop("trust_safety.liveness_check.injection_detected", "injection_detected", boolean(), false, "Virtual-camera / stream-tampering detection, separate from image analysis."),
            prop("trust_safety.liveness_check.checked_at", "checked_at", datetime(), true, ""),
            prop("trust_safety.liveness_check.biometric_template_ref", "biometric_template_ref", text(), false, "Special-category data under most regimes; reference only, and subject to its own retention rule."),
            prop("trust_safety.liveness_check.pad_level", "pad_level", text(), false, "ISO/IEC 30107-3 presentation-attack-detection level the check is evaluated at — level_1 | level_2 | level_3 | unevaluated. `unevaluated` is the honest default and most vendor 'liveness' claims belong there."),
            prop("trust_safety.liveness_check.pai_species", "pai_species", text(), false, "ISO/IEC 30107 presentation-attack-instrument species the detector was tested against (paper print, 2D screen, silicone mask, latex, injected video). Detection rates are per species; a single 'spoof score' with no species is not a measurement."),
            prop("trust_safety.liveness_check.apcer", "apcer", number(), false, "Attack presentation classification error rate — attacks wrongly accepted, at the operating threshold used here."),
            prop("trust_safety.liveness_check.bpcer", "bpcer", number(), false, "Bona-fide presentation classification error rate — genuine users wrongly rejected. Carried beside APCER because a vendor quoting only one of them has chosen which failure to hide, and the rejected-genuine number is the accessibility harm."),
            prop("trust_safety.liveness_check.biometric_retention_days", "biometric_retention_days", number(), false, "Retention for the template/image specifically. Illinois BIPA requires a published schedule and destruction on purpose completion; several regimes treat biometrics as special-category with their own condition — so this cannot inherit the generic purpose retention."),
            prop("trust_safety.liveness_check.template_destroyed_at", "template_destroyed_at", datetime(), false, "When the biometric template was actually destroyed. The proof, as opposed to the policy."),
        ],
        &["trust_safety.lt.liveness_of_attempt"],
    );

    let verification_outcome = ot(
        "trust_safety.verification_outcome",
        "Verification outcome",
        "ts.identity",
        "WHAT WAS ACTUALLY PROVEN, and to what standard. The one row the rest of the stack is \
         allowed to trust — a payment step-up, a session's assurance level and a data-subject \
         request's identity check all read this, not the claim.",
        vec![
            prop("trust_safety.verification_outcome.id", "id", text(), true, "Canonical id: voutcome:<uuid>."),
            prop("trust_safety.verification_outcome.attempt_id", "attempt_id", text(), true, ""),
            prop("trust_safety.verification_outcome.subject_id", "subject_id", text(), true, ""),
            prop("trust_safety.verification_outcome.result", "result", text(), true, "verified | failed | inconclusive | manual_review | expired."),
            prop("trust_safety.verification_outcome.verified_attributes", "verified_attributes", string_array(), false, "Exactly which attributes were proven — name, dob, address, document_validity, liveness. 'Verified' with no attribute list is a claim, not a proof."),
            prop("trust_safety.verification_outcome.assurance_level_id", "assurance_level_id", text(), false, ""),
            prop("trust_safety.verification_outcome.reason_codes", "reason_codes", string_array(), false, ""),
            prop("trust_safety.verification_outcome.verified_at", "verified_at", datetime(), true, ""),
            prop("trust_safety.verification_outcome.expires_at", "expires_at", datetime(), false, "Verification decays; periodic refresh is an obligation, not a courtesy."),
            prop("trust_safety.verification_outcome.manual_verdict_id", "manual_verdict_id", text(), false, "Set when a human decided it — the spine verdict."),
        ],
        &[
            "trust_safety.lt.outcome_of_attempt",
            "trust_safety.lt.outcome_assurance",
        ],
    );

    let assurance_level = ot(
        "trust_safety.assurance_level",
        "Assurance level",
        "ts.identity",
        "The named standard a verification reached — NIST SP 800-63-4 IAL/AAL/FAL, eIDAS \
         low/substantial/high, ISO/IEC 29115 LoA, and Australia's AGDIS identity-proofing and \
         credential levels. A scheme-neutral row so a policy can say 'this action needs IAL2' \
         without the policy engine knowing what IAL2 means.",
        vec![
            prop("trust_safety.assurance_level.id", "id", text(), true, "Canonical id: assurance:<scheme>:<level>."),
            prop("trust_safety.assurance_level.scheme", "scheme", text(), true, "nist_800_63_4 | eidas2 | iso_iec_29115 | agdis_au | internal. `agdis_au` is the Digital ID Act 2024 + Digital ID (Accreditation) Rules 2024 scheme, which superseded TDIF as Australia's accreditation framework — `tdif` remains a legal value only for historical rows."),
            prop("trust_safety.assurance_level.level", "level", text(), true, "NIST SP 800-63-4 (final, Aug 2025): ial1..ial3 | aal1..aal3 | fal1..fal3. eIDAS: low | substantial | high. ISO/IEC 29115: loa1..loa4. AGDIS: ip1 | ip1_plus | ip2 | ip2_plus | ip3 | ip4 for proofing, cl1 | cl2 | cl3 for credentials."),
            prop("trust_safety.assurance_level.dimension", "dimension", text(), false, "identity | authenticator | federation — 800-63-4 keeps these three deliberately independent, and conflating identity assurance with authenticator assurance is the most common error in this space (a passport-verified account behind an SMS OTP is IAL2/AAL1, not 'level 2')."),
            prop("trust_safety.assurance_level.description", "description", long_text(), false, ""),
            prop("trust_safety.assurance_level.requires_document", "requires_document", boolean(), false, ""),
            prop("trust_safety.assurance_level.requires_liveness", "requires_liveness", boolean(), false, ""),
            prop("trust_safety.assurance_level.requires_phishing_resistant_factor", "requires_phishing_resistant_factor", boolean(), false, ""),
            prop("trust_safety.assurance_level.valid_for_days", "valid_for_days", number(), false, ""),
        ],
        &[],
    );

    // ═══ content moderation ══════════════════════════════════════════════════

    let content_item = ot(
        "trust_safety.content_item",
        "Content item",
        "ts.content",
        "A piece of user-generated content — text, image, video, audio, link or a profile field. \
         The author is a `subject`, which is what lets 'this account's payment risk' and 'this \
         account's content history' be one view.",
        vec![
            prop("trust_safety.content_item.id", "id", text(), true, "Canonical id: content:<tenant>:<uuid>."),
            prop("trust_safety.content_item.subject_id", "subject_id", text(), false, "Author."),
            prop("trust_safety.content_item.modality", "modality", text(), true, "text | image | video | audio | link | profile_field | livestream."),
            prop("trust_safety.content_item.surface", "surface", text(), false, "post | comment | direct_message | listing | review | bio | group. A DM and a broadcast post carry very different policy weight."),
            prop("trust_safety.content_item.published_at", "published_at", datetime(), true, ""),
            prop("trust_safety.content_item.language", "language", text(), false, "ISO 639-1. Classifier quality is per-language and pretending otherwise is how low-resource languages go unmoderated."),
            prop("trust_safety.content_item.content_hash", "content_hash", text(), false, "Perceptual hash for images/video — the basis for known-bad matching without storing the original."),
            prop("trust_safety.content_item.storage_ref", "storage_ref", text(), false, ""),
            prop("trust_safety.content_item.parent_content_id", "parent_content_id", text(), false, "Reply/quote parent."),
            prop("trust_safety.content_item.visibility", "visibility", text(), false, "public | followers | group | private | removed | restricted."),
            prop("trust_safety.content_item.reach", "reach", number(), false, "Impressions to date. Proportionality of enforcement scales with this."),
            prop("trust_safety.content_item.report_count", "report_count", number(), false, "User reports received."),
            prop("trust_safety.content_item.is_minor_context", "is_minor_context", boolean(), false, "Author or subject believed to be a minor — changes the applicable rules entirely."),
            prop("trust_safety.content_item.synthetic_media", "synthetic_media", text(), false, "none | ai_generated | ai_modified | deepfake_suspected | unknown. China's synthetic-content labelling measures and the EU AI Act's Art 50 transparency duty both make this a compulsory property of the content, not a moderation opinion about it."),
            prop("trust_safety.content_item.provenance_signal", "provenance_signal", text(), false, "c2pa_manifest | explicit_label | implicit_metadata_label | watermark | none. China requires BOTH an explicit user-visible label and an implicit metadata one; C2PA Content Credentials is the industry-standard carrier. Recording which signal is present is what makes stripped-provenance detectable."),
            prop("trust_safety.content_item.c2pa_manifest_ref", "c2pa_manifest_ref", text(), false, "The Content Credentials manifest, and whether its chain validated."),
            prop("trust_safety.content_item.classification_rating", "classification_rating", text(), false, "National classification where one applies — Australia's class_1a | class_1b | class_2 material under the Online Safety Act, or an equivalent scheme. Statutory removal duties key off this, not off the platform's own category."),
            prop("trust_safety.content_item.origin_regime_scope", "origin_regime_scope", string_array(), false, "Which regimes' content rules reach this item, given where it was posted and where it is visible. Global removal of locally-unlawful content is itself a harm, so the scope is data."),
        ],
        &[
            "trust_safety.lt.content_by_subject",
            "trust_safety.lt.content_parent",
        ],
    );

    let moderation_policy = ot(
        "trust_safety.moderation_policy",
        "Moderation policy",
        "ts.content",
        "A written rule content is judged against, versioned and jurisdiction-scoped. Named \
         `moderation_policy` to sit beside the core catalogue's generic `policy` and this \
         catalogue's `authorization_policy`.",
        vec![
            prop("trust_safety.moderation_policy.id", "id", text(), true, "Canonical id: modpolicy:<category>:<version>."),
            prop("trust_safety.moderation_policy.name", "name", text(), true, ""),
            prop("trust_safety.moderation_policy.category", "category", text(), true, "csae | terrorism | violence | hate | harassment | self_harm | nudity | fraud_scam | spam | ip_infringement | misinformation | regulated_goods."),
            prop("trust_safety.moderation_policy.version", "version", text(), true, ""),
            prop("trust_safety.moderation_policy.text", "text", long_text(), false, "The policy as published to users. Enforcement against an unpublished rule is not defensible."),
            prop("trust_safety.moderation_policy.jurisdiction_scope", "jurisdiction_scope", string_array(), false, "Where it applies. Some obligations are local (DSA, OSA) and global enforcement of a local rule is itself a harm."),
            prop("trust_safety.moderation_policy.legal_basis", "legal_basis", text(), false, "The statute or code behind it, where there is one."),
            prop("trust_safety.moderation_policy.default_action", "default_action", enforcement_kind(), false, ""),
            prop("trust_safety.moderation_policy.escalate_to_authority", "escalate_to_authority", boolean(), false, "Mandatory-reporting categories."),
            prop("trust_safety.moderation_policy.effective_from", "effective_from", datetime(), false, ""),
            prop("trust_safety.moderation_policy.appealable", "appealable", boolean(), false, ""),
            prop("trust_safety.moderation_policy.regulatory_regime", "regulatory_regime", string_array(), false, "`ts.vt.regime` values this policy discharges an obligation under — dsa_eu, online_safety_act_au, cn_content_governance, coppa_us and so on. A policy that traces to no obligation and no published rule is one nobody can defend or retire."),
            prop("trust_safety.moderation_policy.statutory_removal_hours", "statutory_removal_hours", number(), false, "Hard legal deadline once notified, where one exists: an eSafety removal notice runs in 24 hours, the US TAKE IT DOWN Act gives 48 for NCII. A number, because an SLA that lives in a runbook is an SLA that is missed."),
            prop("trust_safety.moderation_policy.classification_scheme_ref", "classification_scheme_ref", text(), false, "The external classification scheme this category maps to (e.g. the Australian National Classification Scheme's class 1/class 2)."),
            prop("trust_safety.moderation_policy.transparency_reportable", "transparency_reportable", boolean(), false, "Enforcement under this policy must appear in a periodic transparency report (DSA Art 15/42, OSA). Setting it here is what makes the report a query instead of a project."),
            prop("trust_safety.moderation_policy.minor_specific", "minor_specific", boolean(), false, "Applies only, or more strictly, where a minor is involved — minors' modes, age-appropriate design, under-16 rules."),
        ],
        &[],
    );

    let classifier_verdict = ot(
        "trust_safety.classifier_verdict",
        "Classifier verdict",
        "ts.content",
        "An automated call on one content item against one policy, WITH ITS SCORE and the \
         threshold in force. Uses the spine's `detection_model` — the same lifecycle type as the \
         payment-fraud model, because a drifting content classifier and a drifting fraud model are \
         the same operational problem.",
        vec![
            prop("trust_safety.classifier_verdict.id", "id", text(), true, "Canonical id: cverdict:<uuid>."),
            prop("trust_safety.classifier_verdict.content_id", "content_id", text(), true, ""),
            prop("trust_safety.classifier_verdict.policy_id", "policy_id", text(), false, ""),
            prop("trust_safety.classifier_verdict.model_id", "model_id", text(), false, ""),
            prop("trust_safety.classifier_verdict.label", "label", text(), true, "The predicted policy category, or `none`."),
            prop("trust_safety.classifier_verdict.score", "score", number(), true, ""),
            prop("trust_safety.classifier_verdict.threshold", "threshold", number(), false, "In force at the time — thresholds are tuned continuously and old verdicts must remain explainable."),
            prop("trust_safety.classifier_verdict.action_band", "action_band", text(), false, "auto_remove | queue_for_review | monitor | no_action — the band, not the raw score, is what policy is written against."),
            prop("trust_safety.classifier_verdict.explanation", "explanation", long_text(), false, "Spans, regions or tokens that drove the call."),
            prop("trust_safety.classifier_verdict.classified_at", "classified_at", datetime(), true, ""),
            prop("trust_safety.classifier_verdict.latency_ms", "latency_ms", number(), false, ""),
            prop("trust_safety.classifier_verdict.hash_match_ref", "hash_match_ref", text(), false, "Known-bad hash-list match, if any. A hash match is evidence of a different kind from a classifier score and must not be averaged with one."),
        ],
        &[
            "trust_safety.lt.classifier_on_content",
            "trust_safety.lt.classifier_policy",
            "trust_safety.lt.classifier_model",
        ],
    );

    let human_review = ot(
        "trust_safety.human_review",
        "Human review",
        "ts.content",
        "The review TASK — queue, assignment, SLA, reviewer welfare. The decision it produces is a \
         spine `analyst_verdict`, deliberately not duplicated here: separating the task from the \
         decision is what makes queue health and decision quality separately measurable.",
        vec![
            prop("trust_safety.human_review.id", "id", text(), true, "Canonical id: review:<uuid>."),
            prop("trust_safety.human_review.content_id", "content_id", text(), true, ""),
            prop("trust_safety.human_review.classifier_verdict_id", "classifier_verdict_id", text(), false, "What the machine said before the human looked — kept so agreement rate is computable."),
            prop("trust_safety.human_review.queue", "queue", text(), false, "Which queue it landed in; queues are where routing policy becomes visible."),
            prop("trust_safety.human_review.priority", "priority", risk_band(), false, ""),
            prop("trust_safety.human_review.enqueued_at", "enqueued_at", datetime(), true, ""),
            prop("trust_safety.human_review.assigned_at", "assigned_at", datetime(), false, ""),
            prop("trust_safety.human_review.completed_at", "completed_at", datetime(), false, ""),
            prop("trust_safety.human_review.sla_due_at", "sla_due_at", datetime(), false, ""),
            prop("trust_safety.human_review.reviewer_ref", "reviewer_ref", text(), false, "Pseudonymous."),
            prop("trust_safety.human_review.verdict_id", "verdict_id", text(), false, "The spine analyst_verdict this task produced."),
            prop("trust_safety.human_review.double_blind", "double_blind", boolean(), false, "Was a second independent reviewer used (high-severity categories)."),
            prop("trust_safety.human_review.exposure_category", "exposure_category", text(), false, "Graphic-content exposure class for reviewer welfare rotation. A T&S ontology that cannot express this cannot manage the people doing the work."),
        ],
        &[
            "trust_safety.lt.review_of_content",
            "trust_safety.lt.review_of_classifier",
            "trust_safety.lt.review_verdict",
        ],
    );

    let content_report = ot(
        "trust_safety.content_report",
        "Content report (notice)",
        "ts.content",
        "A NOTICE that content is unlawful or violating — from a user, a trusted flagger, a \
         regulator or law enforcement. Added by the standards review: the catalogue had a \
         `report_count` integer, which is exactly the shape that cannot satisfy a notice-and-action \
         regime. The DSA requires each notice to be acknowledged, decided, and answered with a \
         statement of reasons, with trusted-flagger notices prioritised; a counter is not a notice.",
        vec![
            prop("trust_safety.content_report.id", "id", text(), true, "Canonical id: report:<tenant>:<seq>."),
            prop("trust_safety.content_report.content_id", "content_id", text(), true, ""),
            prop("trust_safety.content_report.reporter_subject_id", "reporter_subject_id", text(), false, "Empty for anonymous notices, which several regimes require you to accept."),
            prop("trust_safety.content_report.reporter_kind", "reporter_kind", text(), true, "user | trusted_flagger | regulator | law_enforcement | rights_holder | automated_detector | internal."),
            prop("trust_safety.content_report.trusted_flagger_ref", "trusted_flagger_ref", text(), false, "Accreditation reference. Trusted-flagger notices must be handled with priority, so the status has to be on the notice, not in a reviewer's head."),
            prop("trust_safety.content_report.category", "category", text(), true, "The policy category alleged."),
            prop("trust_safety.content_report.legal_ground", "legal_ground", text(), false, "For unlawfulness notices: the law said to be broken, and the jurisdiction. A takedown for illegality needs a statute; a takedown for policy needs a policy."),
            prop("trust_safety.content_report.statement", "statement", long_text(), false, "The reporter's explanation, in their words."),
            prop("trust_safety.content_report.notice_complete", "notice_complete", boolean(), false, "Whether the notice carries everything the regime requires (identification of the content, reasons, contact details, good-faith statement). An incomplete notice does not start the clock."),
            prop("trust_safety.content_report.submitted_at", "submitted_at", datetime(), true, ""),
            prop("trust_safety.content_report.acknowledged_at", "acknowledged_at", datetime(), false, "Confirmation of receipt is itself an obligation."),
            prop("trust_safety.content_report.decision_due_at", "decision_due_at", datetime(), false, "Where a statutory deadline applies (a 24-hour removal notice, a 48-hour NCII window), the clock lands here."),
            prop("trust_safety.content_report.decided_at", "decided_at", datetime(), false, ""),
            prop("trust_safety.content_report.verdict_id", "verdict_id", text(), false, "The spine `analyst_verdict` that resolved it — same decision type as an AML disposition."),
            prop("trust_safety.content_report.statement_of_reasons_ref", "statement_of_reasons_ref", text(), false, "The reasons served on the affected user, and where required, submitted to a public transparency database."),
            prop("trust_safety.content_report.bad_faith_flag", "bad_faith_flag", boolean(), false, "Mass or malicious reporting — brigading is abuse of the moderation system itself, and the DSA lets you suspend frequent submitters of manifestly unfounded notices."),
        ],
        &[
            "trust_safety.lt.report_of_content",
            "trust_safety.lt.report_by_subject",
            "trust_safety.lt.report_verdict",
        ],
    );

    let appeal = ot(
        "trust_safety.appeal",
        "Appeal",
        "ts.content",
        "The subject contests a decision. Points at the spine `analyst_verdict` and the spine \
         `enforcement_action`, so an appeal against a payment block and an appeal against a \
         content removal are the same object — which is both correct and what redress regimes \
         (DSA statements of reasons, out-of-court settlement) actually require.",
        vec![
            prop("trust_safety.appeal.id", "id", text(), true, "Canonical id: appeal:<uuid>."),
            prop("trust_safety.appeal.subject_id", "subject_id", text(), true, ""),
            prop("trust_safety.appeal.contested_verdict_id", "contested_verdict_id", text(), false, ""),
            prop("trust_safety.appeal.contested_action_id", "contested_action_id", text(), false, ""),
            prop("trust_safety.appeal.content_id", "content_id", text(), false, ""),
            prop("trust_safety.appeal.submitted_at", "submitted_at", datetime(), true, ""),
            prop("trust_safety.appeal.grounds", "grounds", long_text(), false, "In the subject's own words."),
            prop("trust_safety.appeal.channel", "channel", text(), false, "in_product | email | regulator | out_of_court_body."),
            prop("trust_safety.appeal.status", "status", case_status(), true, ""),
            prop("trust_safety.appeal.due_at", "due_at", datetime(), false, "Statutory response window."),
            prop("trust_safety.appeal.resolved_at", "resolved_at", datetime(), false, ""),
            prop("trust_safety.appeal.resolution", "resolution", disposition(), false, "upheld | overturned | partially_upheld — overturn rate is the honest measure of the enforcement pipeline."),
            prop("trust_safety.appeal.statement_of_reasons_ref", "statement_of_reasons_ref", text(), false, ""),
        ],
        &[
            "trust_safety.lt.appeal_contests_verdict",
            "trust_safety.lt.appeal_contests_action",
        ],
    );

    // ═══ privacy & consent ═══════════════════════════════════════════════════

    let consent_grant = ot(
        "trust_safety.consent_grant",
        "Consent grant",
        "ts.privacy",
        "One subject permitting one purpose, at a moment, through a recorded interface. Consent is \
         per-purpose by construction here — a single global 'consented' boolean is the failure \
         mode this type exists to prevent.",
        vec![
            prop("trust_safety.consent_grant.id", "id", text(), true, "Canonical id: consent:<uuid>."),
            prop("trust_safety.consent_grant.subject_id", "subject_id", text(), true, ""),
            prop("trust_safety.consent_grant.purpose_id", "purpose_id", text(), true, ""),
            prop("trust_safety.consent_grant.granted_at", "granted_at", datetime(), true, ""),
            prop("trust_safety.consent_grant.withdrawn_at", "withdrawn_at", datetime(), false, "Withdrawal must be as easy as granting; the timestamp is what proves it happened."),
            prop("trust_safety.consent_grant.is_active", "is_active", boolean(), true, ""),
            prop("trust_safety.consent_grant.expires_at", "expires_at", datetime(), false, ""),
            prop("trust_safety.consent_grant.channel", "channel", text(), false, "web_banner | in_app | api | paper | verbal_recorded."),
            prop("trust_safety.consent_grant.ui_version", "ui_version", text(), false, "The exact wording/layout shown. Evidence of freely-given, informed consent is the interface, not the checkbox."),
            prop("trust_safety.consent_grant.evidence_ref", "evidence_ref", text(), false, ""),
            prop("trust_safety.consent_grant.data_categories", "data_categories", string_array(), false, "Which classes of data the grant covers."),
            prop("trust_safety.consent_grant.granted_by_proxy", "granted_by_proxy", text(), false, "Guardian/authorised representative, where the subject cannot consent themselves."),
            prop("trust_safety.consent_grant.consent_type", "consent_type", text(), false, "opt_in | opt_out | explicit | implied | written | verbal | parental | separate. ISO/IEC 29184's notice-and-consent vocabulary; the type determines what evidence is sufficient."),
            prop("trust_safety.consent_grant.separate_consent", "separate_consent", boolean(), false, "PIPL 单独同意: China requires a SEPARATE consent — not a bundled acceptance — for sensitive personal information, provision to third parties, public disclosure, and cross-border export. A stack with one consent flag per purpose still fails this unless it can show the consent stood alone."),
            prop("trust_safety.consent_grant.parental_consent", "parental_consent", boolean(), false, "Verifiable parental consent obtained (COPPA and equivalents). Paired with `verification_method_ref`, because 'verifiable' is the operative word."),
            prop("trust_safety.consent_grant.age_assurance_method", "age_assurance_method", text(), false, "self_declared | document | facial_age_estimation | inference | verified_parent | government_id | none. Australia's under-16 social-media rule, the UK OSA and several US state laws all now require this, and the method chosen carries its own privacy cost — which is exactly why it must be recorded rather than assumed."),
            prop("trust_safety.consent_grant.assessed_age_band", "assessed_age_band", text(), false, "under_13 | 13_15 | 16_17 | adult | unknown. Bands rather than a date of birth: the minimum data that answers the legal question."),
            prop("trust_safety.consent_grant.signal_source", "signal_source", text(), false, "ui | global_privacy_control | iab_tcf | api | contract. A GPC browser signal is a legally-recognised opt-out in several US states; recording that the machine, not the person, sent it is part of honouring it."),
            prop("trust_safety.consent_grant.notice_ref", "notice_ref", text(), false, "The privacy notice version in force when consent was taken (ISO/IEC 29184). Consent to a notice you can no longer produce is not evidence."),
        ],
        &[
            "trust_safety.lt.consent_of_subject",
            "trust_safety.lt.consent_for_purpose",
        ],
    );

    let processing_purpose = ot(
        "trust_safety.processing_purpose",
        "Processing purpose",
        "ts.privacy",
        "WHY data is processed, with the retention and sharing that follow from it. Every PII \
         detection and every consent grant points here; a purpose nothing points to is data \
         processed for no declared reason.",
        vec![
            prop("trust_safety.processing_purpose.id", "id", text(), true, "Canonical id: purpose:<slug>."),
            prop("trust_safety.processing_purpose.name", "name", text(), true, ""),
            prop("trust_safety.processing_purpose.description", "description", long_text(), false, ""),
            prop("trust_safety.processing_purpose.lawful_basis_id", "lawful_basis_id", text(), false, ""),
            prop("trust_safety.processing_purpose.data_categories", "data_categories", string_array(), false, ""),
            prop("trust_safety.processing_purpose.retention_days", "retention_days", number(), false, "The number that makes deletion automatable instead of aspirational."),
            prop("trust_safety.processing_purpose.retention_basis", "retention_basis", text(), false, "Why that long — e.g. 7-year AML record-keeping."),
            prop("trust_safety.processing_purpose.recipients", "recipients", string_array(), false, "Third parties data reaches under this purpose."),
            prop("trust_safety.processing_purpose.cross_border", "cross_border", string_array(), false, "Destination countries (ISO 3166-1 alpha-2)."),
            prop("trust_safety.processing_purpose.transfer_mechanism", "transfer_mechanism", transfer_mechanism(), false, "WHICH instrument authorises the export — adequacy, SCCs, BCRs, an Art 49 derogation, APP 8 accountability, or one of China's three (CAC security assessment, standard-contract filing, certification). The first question of any transfer audit, and a boolean cannot answer it."),
            prop("trust_safety.processing_purpose.transfer_impact_assessment_ref", "transfer_impact_assessment_ref", text(), false, "The TIA/PIPIA behind the transfer, where the mechanism requires one."),
            prop("trust_safety.processing_purpose.data_classification", "data_classification", text(), false, "general | important | core — China's Data Security Law classification, which drives localisation and export approval independently of whether the data is personal at all. Empty outside that regime."),
            prop("trust_safety.processing_purpose.localisation_required", "localisation_required", boolean(), false, "The data may not leave the jurisdiction (CIIO/volume thresholds under Chinese law, sectoral rules elsewhere). A hard constraint on where any of this is stored, so it belongs on the purpose, not in a deployment doc."),
            prop("trust_safety.processing_purpose.controller", "controller", text(), false, ""),
            prop("trust_safety.processing_purpose.processor", "processor", text(), false, ""),
            prop("trust_safety.processing_purpose.dpia_ref", "dpia_ref", text(), false, "Impact assessment, required for high-risk processing — and automated fraud scoring generally is."),
            prop("trust_safety.processing_purpose.automated_decision_making", "automated_decision_making", boolean(), false, "Triggers the right to human review of a decision made solely by machine (GDPR Art 22) and, under PIPL Art 24, a right to REFUSE it outright — a stronger remedy that the request types below carry separately."),
            prop("trust_safety.processing_purpose.record_of_processing_ref", "record_of_processing_ref", text(), false, "This row IS the GDPR Art 30 record of processing / ISO/IEC 27701 inventory entry; the field points at the published register where one is maintained separately."),
        ],
        &["trust_safety.lt.purpose_basis"],
    );

    let lawful_basis = ot(
        "trust_safety.lawful_basis",
        "Lawful basis",
        "ts.privacy",
        "The legal ground relied on, per regime. Separate from `processing_purpose` because one \
         purpose can rest on different grounds in different jurisdictions, and because 'legitimate \
         interests' carries an assessment that must be storable.",
        vec![
            prop("trust_safety.lawful_basis.id", "id", text(), true, "Canonical id: basis:<regime>:<basis>."),
            prop("trust_safety.lawful_basis.regime", "regime", regime(), true, "Which law this ground exists under. A `ts.vt.regime` value, because the SET of available grounds differs per regime — see `basis`."),
            prop("trust_safety.lawful_basis.basis", "basis", text(), true, "GDPR Art 6: consent | contract | legal_obligation | vital_interests | public_task | legitimate_interests. PIPL Art 13 is NOT the same list — it adds hr_management, news_reporting_public_interest, publicly_available_information and public_health_emergency, and it has NO legitimate-interests ground at all. Modelling PIPL as GDPR-with-different-words is the single most common China compliance error, so the value set is deliberately per-regime rather than a shared enum."),
            prop("trust_safety.lawful_basis.justification", "justification", long_text(), false, ""),
            prop("trust_safety.lawful_basis.assessment_ref", "assessment_ref", text(), false, "The LIA/balancing test where the basis is legitimate interests."),
            prop("trust_safety.lawful_basis.special_category_condition", "special_category_condition", text(), false, "The additional condition required for biometric/health/criminal data — liveness checks land here."),
            prop("trust_safety.lawful_basis.effective_from", "effective_from", datetime(), false, ""),
            prop("trust_safety.lawful_basis.withdrawable", "withdrawable", boolean(), false, "Only consent is; recording it stops 'withdraw consent' being offered where it means nothing."),
            prop("trust_safety.lawful_basis.separate_consent_required", "separate_consent_required", boolean(), false, "PIPL: this ground requires a standalone consent rather than acceptance of a bundled notice. Paired with `consent_grant.separate_consent`, which is the evidence."),
            prop("trust_safety.lawful_basis.erasure_right_available", "erasure_right_available", boolean(), false, "Whether the regime grants a general erasure right at all. Australia's APPs do NOT — APP 11.2 is destroy-or-de-identify when no longer needed, which is a different obligation with a different trigger. Recording the difference stops the product offering a right that does not exist and hiding a duty that does."),
        ],
        &[],
    );

    let pii_detection = ot(
        "trust_safety.pii_detection",
        "PII detection",
        "ts.privacy",
        "Personal data FOUND somewhere it was not declared — in a content item, a support ticket, a \
         log, a free-text field. The bridge between the privacy domain and everything else: the \
         detector runs over content the moderation domain already holds.",
        vec![
            prop("trust_safety.pii_detection.id", "id", text(), true, "Canonical id: piidet:<uuid>."),
            prop("trust_safety.pii_detection.subject_id", "subject_id", text(), false, "The person the data is ABOUT, where identifiable — often not the author."),
            prop("trust_safety.pii_detection.located_object_type", "located_object_type", text(), true, ""),
            prop("trust_safety.pii_detection.located_object_id", "located_object_id", text(), true, ""),
            prop("trust_safety.pii_detection.field_path", "field_path", text(), false, ""),
            prop("trust_safety.pii_detection.span", "span", text(), false, "Offset/region within the value."),
            prop("trust_safety.pii_detection.pii_class", "pii_class", pii_class(), true, ""),
            prop("trust_safety.pii_detection.special_category", "special_category", boolean(), false, "Health, biometric, sexual orientation, religion, political opinion, criminal record — a stricter condition applies."),
            prop("trust_safety.pii_detection.detector", "detector", text(), false, "regex | checksum | ner | classifier | manual."),
            prop("trust_safety.pii_detection.confidence", "confidence", number(), false, ""),
            prop("trust_safety.pii_detection.detected_at", "detected_at", datetime(), true, ""),
            prop("trust_safety.pii_detection.remediated", "remediated", boolean(), false, ""),
        ],
        &[
            "trust_safety.lt.pii_in_content",
            "trust_safety.lt.pii_of_subject",
        ],
    );

    let anonymisation_action = ot(
        "trust_safety.anonymisation_action",
        "Anonymisation action",
        "ts.privacy",
        "What was done about a detection — redact, mask, tokenise, generalise, k-anonymise, add \
         noise. `reversible` is the field that decides whether the result is pseudonymisation \
         (still personal data) or anonymisation (not); most stacks record the technique and skip \
         the distinction that actually matters.",
        vec![
            prop("trust_safety.anonymisation_action.id", "id", text(), true, "Canonical id: anon:<uuid>."),
            prop("trust_safety.anonymisation_action.detection_id", "detection_id", text(), false, ""),
            prop("trust_safety.anonymisation_action.target_object_type", "target_object_type", text(), false, ""),
            prop("trust_safety.anonymisation_action.target_object_id", "target_object_id", text(), false, ""),
            prop("trust_safety.anonymisation_action.technique", "technique", text(), true, "redaction | masking | tokenisation | pseudonymisation | generalisation | k_anonymity | differential_privacy | synthetic_substitution | deletion."),
            prop("trust_safety.anonymisation_action.parameters", "parameters", json(), false, "k, epsilon, generalisation lattice level — the numbers that make the guarantee checkable."),
            prop("trust_safety.anonymisation_action.reversible", "reversible", boolean(), true, "If true this is pseudonymisation and the data is STILL personal data. The single most consequential boolean in this space."),
            prop("trust_safety.anonymisation_action.key_custodian", "key_custodian", text(), false, "Who holds the re-identification key, where one exists."),
            prop("trust_safety.anonymisation_action.residual_risk", "residual_risk", number(), false, "Estimated re-identification risk after the action."),
            prop("trust_safety.anonymisation_action.applied_at", "applied_at", datetime(), true, ""),
            prop("trust_safety.anonymisation_action.applied_by", "applied_by", text(), false, "pipeline | analyst | scheduled_retention."),
        ],
        &["trust_safety.lt.anonymisation_of_detection"],
    );

    let data_subject_request = ot(
        "trust_safety.data_subject_request",
        "Data-subject request",
        "ts.privacy",
        "Access, erasure, rectification, portability, restriction, objection. The type that makes \
         the spine non-optional: to fulfil one you must find every facet of the subject across all \
         six domains, and to action one you must first have PROVEN who is asking — which is why \
         this links to `verification_outcome`, not to a claim.",
        vec![
            prop("trust_safety.data_subject_request.id", "id", text(), true, "Canonical id: dsr:<tenant>:<seq>."),
            prop("trust_safety.data_subject_request.subject_id", "subject_id", text(), true, ""),
            prop("trust_safety.data_subject_request.request_type", "request_type", text(), true, "access | copy | erasure | de_identification | rectification | portability | restriction | objection | withdraw_consent | automated_decision_explanation | automated_decision_refusal | opt_out_of_sale_sharing | limit_sensitive_pi_use | deceased_person_access. The tail is not padding: PIPL Art 24 gives a right to REFUSE a solely-automated decision (not just to have it explained), Art 49 gives next-of-kin rights over a deceased person's data, CPRA gives sale/sharing opt-out and sensitive-use limitation, and Australia gives de-identification where it gives no erasure. A stack with six request types silently drops four regimes' rights."),
            prop("trust_safety.data_subject_request.regime", "regime", regime(), false, "Which law the request is made under — deadlines, available rights and exemptions all differ, so this drives `due_at` rather than a global constant."),
            prop("trust_safety.data_subject_request.received_at", "received_at", datetime(), true, ""),
            prop("trust_safety.data_subject_request.channel", "channel", text(), false, "in_product | email | postal | regulator | authorised_agent."),
            prop("trust_safety.data_subject_request.identity_verified", "identity_verified", boolean(), true, "Actioning an unconfirmed erasure request IS the attack; actioning an unconfirmed access request is a data breach."),
            prop("trust_safety.data_subject_request.verification_outcome_id", "verification_outcome_id", text(), false, ""),
            prop("trust_safety.data_subject_request.due_at", "due_at", datetime(), false, ""),
            prop("trust_safety.data_subject_request.extended_to", "extended_to", datetime(), false, "Where an extension was claimed and notified."),
            prop("trust_safety.data_subject_request.status", "status", case_status(), true, ""),
            prop("trust_safety.data_subject_request.scope_note", "scope_note", long_text(), false, ""),
        ],
        &[
            "trust_safety.lt.dsr_of_subject",
            "trust_safety.lt.dsr_verified_by",
        ],
    );

    let dsr_fulfilment = ot(
        "trust_safety.dsr_fulfilment",
        "DSR fulfilment",
        "ts.privacy",
        "What was actually done, per system, and — the part everyone omits — what was NOT done and \
         why. An erasure that leaves AML records in place is correct and lawful, but only if the \
         exemption is recorded here rather than silently applied.",
        vec![
            prop("trust_safety.dsr_fulfilment.id", "id", text(), true, "Canonical id: dsrful:<uuid>."),
            prop("trust_safety.dsr_fulfilment.dsr_id", "dsr_id", text(), true, ""),
            prop("trust_safety.dsr_fulfilment.completed_at", "completed_at", datetime(), false, ""),
            prop("trust_safety.dsr_fulfilment.systems_covered", "systems_covered", string_array(), false, "Which stores were walked. A fulfilment that cannot name them has not been verified."),
            prop("trust_safety.dsr_fulfilment.records_exported", "records_exported", number(), false, ""),
            prop("trust_safety.dsr_fulfilment.records_erased", "records_erased", number(), false, ""),
            prop("trust_safety.dsr_fulfilment.records_retained", "records_retained", number(), false, ""),
            prop("trust_safety.dsr_fulfilment.retention_exemption", "retention_exemption", text(), false, "aml_record_keeping | ongoing_investigation | tipping_off_restriction | legal_claim | freedom_of_expression | public_interest | tax | statutory_record."),
            prop("trust_safety.dsr_fulfilment.records_de_identified", "records_de_identified", number(), false, "Records de-identified rather than erased — the Australian APP 11.2 path, and the honest answer wherever erasure is refused but the data still must stop being personal. Counting it separately from `records_erased` is what stops 'de-identified' being reported as 'deleted'."),
            prop("trust_safety.dsr_fulfilment.de_identification_action_id", "de_identification_action_id", text(), false, "The `anonymisation_action` that did it — including whether it was reversible, which decides whether the data is still personal."),
            prop("trust_safety.dsr_fulfilment.retention_hold_case_id", "retention_hold_case_id", text(), false, "The case whose obligation blocks erasure — the financial-crime domain overriding the privacy one, in the open."),
            prop("trust_safety.dsr_fulfilment.export_ref", "export_ref", text(), false, ""),
            prop("trust_safety.dsr_fulfilment.responded_within_sla", "responded_within_sla", boolean(), false, ""),
            prop("trust_safety.dsr_fulfilment.notified_recipients", "notified_recipients", boolean(), false, "Downstream recipients told to erase/rectify too."),
        ],
        &[
            "trust_safety.lt.fulfilment_of_dsr",
            "trust_safety.lt.fulfilment_retention_hold",
        ],
    );

    let personal_data_breach = ot(
        "trust_safety.personal_data_breach",
        "Personal-data breach",
        "ts.privacy",
        "A breach of security leading to accidental or unlawful destruction, loss, alteration, \
         unauthorised disclosure of, or access to personal data — and the notification clocks that \
         follow. Added by the standards review: this was a genuine hole. Every regime in scope has \
         a notification duty on a different clock (GDPR Art 33: 72 hours to the authority; \
         Australia's NDB scheme: 30 days to assess, then notify; PIPL: notify immediately), and a \
         stack that has nowhere to record the assessment start cannot show it met any of them. \
         Deliberately narrower than the core catalogue's generic `incident`: this is the \
         personal-data event with statutory consequences, not an outage.",
        vec![
            prop("trust_safety.personal_data_breach.id", "id", text(), true, "Canonical id: breach:<tenant>:<seq>."),
            prop("trust_safety.personal_data_breach.detected_at", "detected_at", datetime(), true, "When the organisation became AWARE — the moment most clocks start, and the moment most often reconstructed after the fact instead of recorded."),
            prop("trust_safety.personal_data_breach.occurred_at", "occurred_at", datetime(), false, "When it actually happened, where known. The gap between this and `detected_at` is the detection-failure measure."),
            prop("trust_safety.personal_data_breach.assessment_due_at", "assessment_due_at", datetime(), false, "Where the regime gives an assessment window before notification is owed (Australia's 30 days)."),
            prop("trust_safety.personal_data_breach.breach_kind", "breach_kind", text(), true, "confidentiality | integrity | availability — the three-way split the regulators use; an encrypted-backup deletion is an availability breach and still notifiable."),
            prop("trust_safety.personal_data_breach.cause", "cause", text(), false, "external_attack | insider | misconfiguration | lost_device | misdirected_disclosure | vendor | phishing."),
            prop("trust_safety.personal_data_breach.data_categories", "data_categories", string_array(), false, "What was exposed, using the `pii_class` vocabulary. Special-category data changes both the threshold and the remedy."),
            prop("trust_safety.personal_data_breach.affected_subject_count", "affected_subject_count", number(), false, ""),
            prop("trust_safety.personal_data_breach.affected_regimes", "affected_regimes", string_array(), false, "`ts.vt.regime` values triggered. One incident routinely owes notice to several regulators on several clocks, which is precisely why this is an array."),
            prop("trust_safety.personal_data_breach.likely_harm", "likely_harm", risk_band(), false, "The risk-to-individuals assessment that decides whether individuals — not just the regulator — must be told."),
            prop("trust_safety.personal_data_breach.regulator_notified_at", "regulator_notified_at", datetime(), false, ""),
            prop("trust_safety.personal_data_breach.regulator_deadline_at", "regulator_deadline_at", datetime(), false, "The 72-hour (or other) deadline as an absolute instant, computed from `detected_at` per regime."),
            prop("trust_safety.personal_data_breach.subjects_notified_at", "subjects_notified_at", datetime(), false, ""),
            prop("trust_safety.personal_data_breach.notification_delayed_reason", "notification_delayed_reason", long_text(), false, "Late notice is permitted in narrow cases (law-enforcement request, and reasons must be given). Recording the reason is the difference between a defensible delay and a second breach of the law."),
            prop("trust_safety.personal_data_breach.remediation", "remediation", long_text(), false, ""),
            prop("trust_safety.personal_data_breach.case_id", "case_id", text(), false, "The spine case carrying the work."),
        ],
        &[
            "trust_safety.lt.breach_in_case",
            "trust_safety.lt.breach_affects_subject",
        ],
    );

    // ═══ IAM — the events the risk engines consume ═══════════════════════════

    let principal = ot(
        "trust_safety.principal",
        "Principal",
        "ts.iam",
        "The authenticating identity — human, service, workload or API client. The IAM domain's \
         facet of a subject. One human subject may hold several principals (personal, admin, \
         break-glass) and the risk engine needs them separate but resolvable.",
        vec![
            prop(
                "trust_safety.principal.id",
                "id",
                text(),
                true,
                "Canonical id: princ:<realm>:<id>.",
            ),
            prop(
                "trust_safety.principal.subject_id",
                "subject_id",
                text(),
                false,
                "Empty for a pure workload identity with no human behind it.",
            ),
            prop(
                "trust_safety.principal.principal_kind",
                "principal_kind",
                text(),
                true,
                "human | service_account | workload | api_client | machine.",
            ),
            prop(
                "trust_safety.principal.realm",
                "realm",
                text(),
                false,
                "Identity provider / tenant realm.",
            ),
            prop(
                "trust_safety.principal.external_idp_ref",
                "external_idp_ref",
                text(),
                false,
                "Subject id at the upstream IdP, for federated principals.",
            ),
            prop(
                "trust_safety.principal.created_at",
                "created_at",
                datetime(),
                true,
                "",
            ),
            prop(
                "trust_safety.principal.status",
                "status",
                lifecycle_status(),
                true,
                "",
            ),
            prop(
                "trust_safety.principal.is_privileged",
                "is_privileged",
                boolean(),
                false,
                "Admin/break-glass. Different monitoring, different thresholds.",
            ),
            prop(
                "trust_safety.principal.roles",
                "roles",
                string_array(),
                false,
                "",
            ),
            prop(
                "trust_safety.principal.groups",
                "groups",
                string_array(),
                false,
                "",
            ),
            prop(
                "trust_safety.principal.last_authenticated_at",
                "last_authenticated_at",
                datetime(),
                false,
                "",
            ),
            prop(
                "trust_safety.principal.dormant_since",
                "dormant_since",
                datetime(),
                false,
                "Dormant privileged principals are the standing risk nobody looks at.",
            ),
        ],
        &["trust_safety.lt.principal_is_subject"],
    );

    let credential = ot(
        "trust_safety.credential",
        "Credential",
        "ts.iam",
        "Something a principal authenticates WITH — password, API key, certificate, SSH key, \
         client secret, passkey. Deliberately `trust_safety.credential` beside the core \
         catalogue's own `credential`: here the row exists to be risk-scored (age, breach status, \
         rotation debt), not to be issued.",
        vec![
            prop("trust_safety.credential.id", "id", text(), true, "Canonical id: cred:<kind>:<uuid>."),
            prop("trust_safety.credential.principal_id", "principal_id", text(), true, ""),
            prop("trust_safety.credential.credential_kind", "credential_kind", text(), true, "password | api_key | certificate | ssh_key | oauth_client_secret | passkey | personal_access_token."),
            prop("trust_safety.credential.created_at", "created_at", datetime(), true, ""),
            prop("trust_safety.credential.rotated_at", "rotated_at", datetime(), false, ""),
            prop("trust_safety.credential.expires_at", "expires_at", datetime(), false, ""),
            prop("trust_safety.credential.last_used_at", "last_used_at", datetime(), false, "Unused credentials are pure attack surface."),
            prop("trust_safety.credential.hash_algorithm", "hash_algorithm", text(), false, "For stored secrets — argon2id | scrypt | bcrypt | pbkdf2. Never the secret itself, and never a reversible form."),
            prop("trust_safety.credential.breach_flagged", "breach_flagged", boolean(), false, "Seen in a public breach corpus (k-anonymity range query, not an upload)."),
            prop("trust_safety.credential.breach_checked_at", "breach_checked_at", datetime(), false, ""),
            prop("trust_safety.credential.scopes", "scopes", string_array(), false, "For tokens and keys — over-scoped credentials are the blast radius."),
            prop("trust_safety.credential.status", "status", lifecycle_status(), true, ""),
        ],
        &["trust_safety.lt.credential_of_principal"],
    );

    let authentication_factor = ot(
        "trust_safety.authentication_factor",
        "Authentication factor",
        "ts.iam",
        "A registered second factor and — the property that decides whether it is worth anything — \
         whether it is phishing-resistant. SMS OTP and a hardware passkey are not the same control \
         and a risk engine that treats 'MFA: yes' as one bit cannot tell them apart.",
        vec![
            prop("trust_safety.authentication_factor.id", "id", text(), true, "Canonical id: factor:<kind>:<uuid>."),
            prop("trust_safety.authentication_factor.principal_id", "principal_id", text(), true, ""),
            prop("trust_safety.authentication_factor.factor_kind", "factor_kind", text(), true, "totp | webauthn_platform | webauthn_roaming | push_approval | sms_otp | email_otp | hardware_token | biometric_local | recovery_code."),
            prop("trust_safety.authentication_factor.phishing_resistant", "phishing_resistant", boolean(), true, "True only for origin-bound cryptographic factors."),
            prop("trust_safety.authentication_factor.strength", "strength", text(), false, "Maps to an `assurance_level` in the authenticator dimension."),
            prop("trust_safety.authentication_factor.registered_at", "registered_at", datetime(), true, ""),
            prop("trust_safety.authentication_factor.last_verified_at", "last_verified_at", datetime(), false, ""),
            prop("trust_safety.authentication_factor.aaguid", "aaguid", text(), false, "Authenticator model, for WebAuthn — lets policy accept some authenticators and not others."),
            prop("trust_safety.authentication_factor.syncable", "syncable", boolean(), false, "A passkey synced across a provider's cloud rather than bound to one device. NIST SP 800-63-4 admits syncable passkeys at AAL2 but not AAL3 — so 'is it a passkey' is not enough information to place a factor, and this boolean is the difference."),
            prop("trust_safety.authentication_factor.aal_supported", "aal_supported", text(), false, "Highest NIST SP 800-63-4 authenticator assurance level this factor can satisfy — aal1 | aal2 | aal3."),
            prop("trust_safety.authentication_factor.certification", "certification", text(), false, "fido_l1 | fido_l2 | fips_140_3 | common_criteria | none — what the authenticator itself is certified to, which is what AAL3 actually turns on."),
            prop("trust_safety.authentication_factor.status", "status", lifecycle_status(), true, ""),
        ],
        &["trust_safety.lt.factor_of_principal"],
    );

    let mfa_enrollment = ot(
        "trust_safety.mfa_enrollment",
        "MFA enrolment",
        "ts.iam",
        "The act of registering a factor — a high-value event in its own right, because enrolling a \
         new factor is the standard last step of an account takeover. Scored on enrolment, not \
         just on use.",
        vec![
            prop("trust_safety.mfa_enrollment.id", "id", text(), true, "Canonical id: mfaenrol:<uuid>."),
            prop("trust_safety.mfa_enrollment.principal_id", "principal_id", text(), true, ""),
            prop("trust_safety.mfa_enrollment.factor_id", "factor_id", text(), true, ""),
            prop("trust_safety.mfa_enrollment.enrolled_at", "enrolled_at", datetime(), true, ""),
            prop("trust_safety.mfa_enrollment.enrolment_channel", "enrolment_channel", text(), false, "self_service | admin_assisted | recovery_flow | forced_policy. Recovery-flow enrolments are where takeovers hide."),
            prop("trust_safety.mfa_enrollment.enrolment_session_id", "enrolment_session_id", text(), false, "The session it happened in — join to the threat domain."),
            prop("trust_safety.mfa_enrollment.verified", "verified", boolean(), false, "Was the factor round-tripped at enrolment."),
            prop("trust_safety.mfa_enrollment.replaced_factor_id", "replaced_factor_id", text(), false, "Set when this enrolment displaced an existing factor — the exact ATO shape."),
            prop("trust_safety.mfa_enrollment.recovery_codes_issued", "recovery_codes_issued", boolean(), false, ""),
            prop("trust_safety.mfa_enrollment.enrolment_risk_score_id", "enrolment_risk_score_id", text(), false, ""),
            prop("trust_safety.mfa_enrollment.unenrolled_at", "unenrolled_at", datetime(), false, ""),
        ],
        &[
            "trust_safety.lt.enrolment_of_principal",
            "trust_safety.lt.enrolment_of_factor",
        ],
    );

    let authorization_policy = ot(
        "trust_safety.authorization_policy",
        "Authorisation policy",
        "ts.iam",
        "What a principal may do — RBAC/ABAC/ReBAC, as data. Carries the risk conditions that make \
         it a T&S object rather than a plain access-control rule: a policy may require a risk band \
         below a threshold or an assurance level at or above one, which is how the risk engine's \
         output re-enters the authorisation path.",
        vec![
            prop("trust_safety.authorization_policy.id", "id", text(), true, "Canonical id: authzpolicy:<name>:<version>."),
            prop("trust_safety.authorization_policy.name", "name", text(), true, ""),
            prop("trust_safety.authorization_policy.model", "model", text(), false, "rbac | abac | rebac | acl."),
            prop("trust_safety.authorization_policy.effect", "effect", text(), true, "allow | deny."),
            prop("trust_safety.authorization_policy.principals", "principals", string_array(), false, "Roles, groups or principal ids the policy binds."),
            prop("trust_safety.authorization_policy.resources", "resources", string_array(), false, ""),
            prop("trust_safety.authorization_policy.actions", "actions", string_array(), false, ""),
            prop("trust_safety.authorization_policy.conditions", "conditions", json(), false, "Contextual predicates, serialised."),
            prop("trust_safety.authorization_policy.required_assurance_level_id", "required_assurance_level_id", text(), false, "Step-up gate: the identity domain constraining the IAM domain."),
            prop("trust_safety.authorization_policy.max_risk_band", "max_risk_band", risk_band(), false, "Deny above this band — the risk engine feeding back into access control."),
            prop("trust_safety.authorization_policy.version", "version", text(), true, ""),
            prop("trust_safety.authorization_policy.effective_from", "effective_from", datetime(), false, ""),
            prop("trust_safety.authorization_policy.enforcement_point", "enforcement_point", text(), false, "gateway | service | data_layer — a policy with no enforcement point is documentation."),
        ],
        &["trust_safety.lt.policy_binds_principal"],
    );

    let session_issuance = ot(
        "trust_safety.session_issuance",
        "Session issuance",
        "ts.iam",
        "THE BRIDGE. IAM mints a session; the threat domain observes one. This row holds the \
         issuance side — token type, scopes, the authentication context and methods actually used, \
         the assurance level reached — and links 1:1 to the `login_session` the risk engine then \
         scores. Without it, 'how strongly was this session authenticated' is a question the threat \
         domain cannot answer, which is precisely the gap in most stacks.",
        vec![
            prop("trust_safety.session_issuance.id", "id", text(), true, "Canonical id: issue:<uuid>."),
            prop("trust_safety.session_issuance.principal_id", "principal_id", text(), true, ""),
            prop("trust_safety.session_issuance.session_id", "session_id", text(), false, "The observed login_session this minted."),
            prop("trust_safety.session_issuance.issued_at", "issued_at", datetime(), true, ""),
            prop("trust_safety.session_issuance.expires_at", "expires_at", datetime(), false, ""),
            prop("trust_safety.session_issuance.token_type", "token_type", text(), false, "jwt | opaque | refresh | dpop_bound | mtls_bound."),
            prop("trust_safety.session_issuance.sender_constrained", "sender_constrained", boolean(), false, "Bearer tokens can be replayed; sender-constrained ones cannot. A one-bit difference in what a stolen token is worth."),
            prop("trust_safety.session_issuance.scopes", "scopes", string_array(), false, ""),
            prop("trust_safety.session_issuance.acr", "acr", text(), false, "Authentication context class reached."),
            prop("trust_safety.session_issuance.amr", "amr", string_array(), false, "Authentication methods actually used (pwd, otp, hwk, face). The factor list the risk engine consumes."),
            prop("trust_safety.session_issuance.assurance_level_id", "assurance_level_id", text(), false, "Identity assurance carried into the session."),
            prop("trust_safety.session_issuance.issuer", "issuer", text(), false, ""),
            prop("trust_safety.session_issuance.client_id", "client_id", text(), false, ""),
            prop("trust_safety.session_issuance.revoked_at", "revoked_at", datetime(), false, ""),
            prop("trust_safety.session_issuance.revocation_reason", "revocation_reason", text(), false, "logout | admin | risk_signal | credential_rotation | enforcement_action — revocation driven by a risk signal is the loop closing."),
        ],
        &[
            "trust_safety.lt.issuance_of_principal",
            "trust_safety.lt.issuance_session",
            "trust_safety.lt.issuance_assurance",
        ],
    );

    // ═══ link types ══════════════════════════════════════════════════════════

    let link_types = vec![
        // ── the spine: six facets, one subject ──────────────────────────────
        link(
            TRUST_SAFETY_FACET_OF,
            "facet_of",
            "trust_safety.subject",
            "trust_safety.subject",
            Cardinality::ManyToOne,
            "Abstract root of the facet hierarchy: a domain-local view of a party pointing at the one subject it is a view of. Declared subject→subject because the parent case is the identity case; the six concrete links below carry the real from-types.",
        ),
        facet_link(
            "trust_safety.lt.account_is_subject",
            "trust_safety.user_account",
            "THREAT facet. The platform account is a view of the party, not the party.",
        ),
        facet_link(
            "trust_safety.lt.counterparty_is_subject",
            "trust_safety.counterparty",
            "FINANCIAL CRIME facet. Set once a counterparty is resolved to a known party — the moment an external payee becomes a customer you already have a risk history for.",
        ),
        facet_link(
            "trust_safety.lt.claim_is_subject",
            "trust_safety.identity_claim",
            "IDENTITY facet. Several claims may resolve to one subject (a KYC refresh, a corrected name); the claims stay separate, the party does not multiply.",
        ),
        facet_link(
            "trust_safety.lt.principal_is_subject",
            "trust_safety.principal",
            "IAM facet. One human may hold several principals — personal, admin, break-glass — and they resolve to one subject without being merged.",
        ),
        facet_link(
            "trust_safety.lt.content_by_subject",
            "trust_safety.content_item",
            "CONTENT facet. The author. Makes 'this account's payment risk and its content history' one view instead of two products.",
        ),
        facet_link(
            "trust_safety.lt.dsr_of_subject",
            "trust_safety.data_subject_request",
            "PRIVACY facet. The requester — and the reason the spine is not optional: fulfilling an erasure means walking every facet.",
        ),
        link(
            "trust_safety.lt.subject_alias",
            "same_as",
            "trust_safety.subject",
            "trust_safety.subject",
            Cardinality::ManyToMany,
            "Entity-resolution alias. Two subject rows believed to be one party. An edge rather than a rewrite, so a merge is reviewable and reversible; `resolution_confidence` says how strongly.",
        ),
        // ── the identifier pivots ───────────────────────────────────────────
        link(
            "trust_safety.lt.identifier_of",
            "identifies",
            "trust_safety.identifier",
            "trust_safety.subject",
            Cardinality::ManyToMany,
            "The evidence edge under every facet link: a normalised identifier seen against a party. Many-to-many on purpose — an identifier touching many subjects is either shared infrastructure or a ring, and that is a finding, not a modelling error.",
        ),
        link(
            "trust_safety.lt.device_identifier",
            "as_identifier",
            "trust_safety.device_fingerprint",
            "trust_safety.identifier",
            Cardinality::OneToOne,
            "Pivot 1 of 4: the device hash as a join key.",
        ),
        link(
            "trust_safety.lt.origin_identifier",
            "as_identifier",
            "trust_safety.network_origin",
            "trust_safety.identifier",
            Cardinality::OneToOne,
            "Pivot 2 of 4: IP/ASN as a join key.",
        ),
        link(
            "trust_safety.lt.instrument_identifier",
            "as_identifier",
            "trust_safety.payment_instrument",
            "trust_safety.identifier",
            Cardinality::OneToOne,
            "Pivot 3 of 4: the card token / account / wallet as a join key. This is the edge that connects an AML counterparty to a threat-domain account.",
        ),
        link(
            "trust_safety.lt.document_identifier",
            "as_identifier",
            "trust_safety.identity_document",
            "trust_safety.identifier",
            Cardinality::OneToOne,
            "Pivot 4 of 4: the document number as a join key. One document across two subjects is either an error or a synthetic identity.",
        ),
        // ── spine: scores, models, verdicts, cases, enforcement ─────────────
        link("trust_safety.lt.score_of_subject", "scores", "trust_safety.risk_score", "trust_safety.subject", Cardinality::ManyToOne, "Every engine's score on one timeline per party."),
        link("trust_safety.lt.score_by_model", "produced_by", "trust_safety.risk_score", "trust_safety.detection_model", Cardinality::ManyToOne, "Which artefact, at which version, produced this score."),
        link("trust_safety.lt.score_of_transaction", "scores", "trust_safety.risk_score", "trust_safety.transaction", Cardinality::ManyToOne, "The financial-crime target of the shared score type."),
        link("trust_safety.lt.score_of_session", "scores", "trust_safety.risk_score", "trust_safety.login_session", Cardinality::ManyToOne, "The threat-domain target of the shared score type."),
        link("trust_safety.lt.score_of_content", "scores", "trust_safety.risk_score", "trust_safety.content_item", Cardinality::ManyToOne, "The content-domain target of the shared score type."),
        link("trust_safety.lt.verdict_of_subject", "about", "trust_safety.analyst_verdict", "trust_safety.subject", Cardinality::ManyToOne, "Every human decision about a party, in one vocabulary, across all six domains."),
        link("trust_safety.lt.verdict_in_case", "within", "trust_safety.analyst_verdict", "trust_safety.case", Cardinality::ManyToOne, "The AML sense of 'disposition' is this link plus `disposition`."),
        link("trust_safety.lt.case_of_subject", "about", "trust_safety.case", "trust_safety.subject", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.action_on_subject", "against", "trust_safety.enforcement_action", "trust_safety.subject", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.action_from_verdict", "authorised_by", "trust_safety.enforcement_action", "trust_safety.analyst_verdict", Cardinality::ManyToOne, "The decision that justifies the action. An action with no verdict is automated enforcement and must be visible as such."),
        link("trust_safety.lt.action_on_content", "removes", "trust_safety.enforcement_action", "trust_safety.content_item", Cardinality::ManyToOne, "The content-domain target of the shared enforcement type."),
        // ── threat ──────────────────────────────────────────────────────────
        link("trust_safety.lt.account_principal", "authenticates_as", "trust_safety.user_account", "trust_safety.principal", Cardinality::ManyToOne, "CROSS-DOMAIN: the threat domain's account and the IAM domain's principal, joined directly as well as through the subject — the risk engine needs the authentication context without a two-hop walk."),
        link("trust_safety.lt.session_of_account", "belongs_to", "trust_safety.login_session", "trust_safety.user_account", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.session_device", "from_device", "trust_safety.login_session", "trust_safety.device_fingerprint", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.session_origin", "from_origin", "trust_safety.login_session", "trust_safety.network_origin", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.device_seen_on_account", "seen_on", "trust_safety.device_fingerprint", "trust_safety.user_account", Cardinality::ManyToMany, "The multi-accounting edge: one device, many accounts."),
        link("trust_safety.lt.login_in_session", "started", "trust_safety.login_event", "trust_safety.login_session", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.login_of_account", "against", "trust_safety.login_event", "trust_safety.user_account", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.login_used_factor", "used_factor", "trust_safety.login_event", "trust_safety.authentication_factor", Cardinality::ManyToOne, "CROSS-DOMAIN: 'the events the risk engines consume'. Which IAM factor was presented decides whether this login is worth anything — SMS OTP and a passkey are not the same event."),
        link("trust_safety.lt.ato_of_account", "against", "trust_safety.account_takeover_signal", "trust_safety.user_account", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.ato_in_session", "observed_in", "trust_safety.account_takeover_signal", "trust_safety.login_session", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.ato_verdict", "adjudicated_by", "trust_safety.account_takeover_signal", "trust_safety.analyst_verdict", Cardinality::ManyToOne, "The signal is a detector output; the conclusion is a spine verdict."),
        link("trust_safety.lt.fake_of_account", "against", "trust_safety.fake_account_signal", "trust_safety.user_account", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.fake_pivot_identifier", "clustered_on", "trust_safety.fake_account_signal", "trust_safety.identifier", Cardinality::ManyToOne, "Which shared identifier put this account in the ring — the cluster is inspectable, not a black box."),
        link("trust_safety.lt.fake_verdict", "adjudicated_by", "trust_safety.fake_account_signal", "trust_safety.analyst_verdict", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.abuse_of_account", "by", "trust_safety.abuse_event", "trust_safety.user_account", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.abuse_in_session", "observed_in", "trust_safety.abuse_event", "trust_safety.login_session", Cardinality::ManyToOne, ""),
        // ── financial crime ─────────────────────────────────────────────────
        link("trust_safety.lt.transaction_of_subject", "by", "trust_safety.transaction", "trust_safety.subject", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.transaction_instrument", "paid_with", "trust_safety.transaction", "trust_safety.payment_instrument", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.transaction_counterparty", "paid_to", "trust_safety.transaction", "trust_safety.counterparty", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.transaction_account", "from_account", "trust_safety.transaction", "trust_safety.user_account", Cardinality::ManyToOne, "CROSS-DOMAIN: the payment and the platform account it came from."),
        link("trust_safety.lt.transaction_session", "made_in", "trust_safety.transaction", "trust_safety.login_session", Cardinality::ManyToOne, "CROSS-DOMAIN and the highest-value edge in the catalogue: an account takeover and the payment that follows it are one incident seen twice. Without this link the threat domain and the AML domain investigate the same fraud separately and neither sees it whole."),
        link("trust_safety.lt.instrument_held_by", "held_by", "trust_safety.payment_instrument", "trust_safety.subject", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.evaluation_of_rule", "of_rule", "trust_safety.rule_evaluation", "trust_safety.detection_rule", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.evaluation_of_transaction", "on", "trust_safety.rule_evaluation", "trust_safety.transaction", Cardinality::ManyToOne, "Misses recorded as well as hits — 'which rules did not fire' is what every post-mortem asks."),
        link("trust_safety.lt.alert_in_case", "aggregates_into", "trust_safety.alert", "trust_safety.case", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.alert_from_rule", "raised_by", "trust_safety.alert", "trust_safety.detection_rule", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.alert_from_abuse", "raised_by", "trust_safety.alert", "trust_safety.abuse_event", Cardinality::ManyToOne, "CROSS-DOMAIN: application-logic abuse escalating into the financial-crime queue — refund and promo abuse are proceeds like any other."),
        link("trust_safety.lt.decision_of_transaction", "decides", "trust_safety.transaction_decision", "trust_safety.transaction", Cardinality::OneToOne, ""),
        link("trust_safety.lt.decision_used_score", "relied_on", "trust_safety.transaction_decision", "trust_safety.risk_score", Cardinality::ManyToOne, "The inline verdict and the score it was taken from, so a decision stays re-explainable after the model moves."),
        link("trust_safety.lt.hit_against_list", "matched", "trust_safety.screening_hit", "trust_safety.screening_list", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.hit_on_counterparty", "against", "trust_safety.screening_hit", "trust_safety.counterparty", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.hit_on_subject", "against", "trust_safety.screening_hit", "trust_safety.subject", Cardinality::ManyToOne, "Screening runs against the party, so a sanctions hit found through a payment is instantly visible to the identity and content domains too."),
        link("trust_safety.lt.investigation_in_case", "investigates", "trust_safety.investigation", "trust_safety.case", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.profile_of_subject", "profiles", "trust_safety.behaviour_profile", "trust_safety.subject", Cardinality::ManyToOne, "One rolling aggregate per party per window, read by the payment scorer, the ATO detector and the abuse detector alike."),
        // ── identity ────────────────────────────────────────────────────────
        link("trust_safety.lt.document_of_claim", "supports", "trust_safety.identity_document", "trust_safety.identity_claim", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.attempt_of_claim", "proves", "trust_safety.verification_attempt", "trust_safety.identity_claim", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.attempt_on_device", "performed_on", "trust_safety.verification_attempt", "trust_safety.device_fingerprint", Cardinality::ManyToOne, "CROSS-DOMAIN: the device the KYC was done on. A verification completed on a device already clustered into a fake-account ring is not a verification."),
        link("trust_safety.lt.liveness_of_attempt", "part_of", "trust_safety.liveness_check", "trust_safety.verification_attempt", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.outcome_of_attempt", "concludes", "trust_safety.verification_outcome", "trust_safety.verification_attempt", Cardinality::OneToOne, ""),
        link("trust_safety.lt.outcome_assurance", "reached", "trust_safety.verification_outcome", "trust_safety.assurance_level", Cardinality::ManyToOne, ""),
        // ── content ─────────────────────────────────────────────────────────
        link("trust_safety.lt.content_parent", "in_reply_to", "trust_safety.content_item", "trust_safety.content_item", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.classifier_on_content", "classifies", "trust_safety.classifier_verdict", "trust_safety.content_item", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.classifier_policy", "against_policy", "trust_safety.classifier_verdict", "trust_safety.moderation_policy", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.classifier_model", "produced_by", "trust_safety.classifier_verdict", "trust_safety.detection_model", Cardinality::ManyToOne, "CROSS-DOMAIN: the content classifier and the payment-fraud model are the same spine type, so drift, champion/challenger and retraining are one operational surface."),
        link("trust_safety.lt.review_of_content", "reviews", "trust_safety.human_review", "trust_safety.content_item", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.review_of_classifier", "checks", "trust_safety.human_review", "trust_safety.classifier_verdict", Cardinality::ManyToOne, "What the machine said before the human looked."),
        link("trust_safety.lt.review_verdict", "decided", "trust_safety.human_review", "trust_safety.analyst_verdict", Cardinality::OneToOne, "The task produced a decision; the decision lives on the spine, next to the AML disposition and the threat verdict."),
        link("trust_safety.lt.appeal_contests_verdict", "contests", "trust_safety.appeal", "trust_safety.analyst_verdict", Cardinality::ManyToOne, "Appeals point at the spine verdict, so appealing a payment block and appealing a content removal are one mechanism."),
        link("trust_safety.lt.appeal_contests_action", "contests", "trust_safety.appeal", "trust_safety.enforcement_action", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.report_of_content", "reports", "trust_safety.content_report", "trust_safety.content_item", Cardinality::ManyToOne, "Notice-and-action: each notice is its own row against the content, so acknowledgement, deadline and statement of reasons are per-notice rather than a counter."),
        link("trust_safety.lt.report_by_subject", "submitted_by", "trust_safety.content_report", "trust_safety.subject", Cardinality::ManyToOne, "The reporter is a party too — which is what makes brigading and malicious-notice abuse visible as behaviour on the spine rather than invisible."),
        link("trust_safety.lt.report_verdict", "resolved_by", "trust_safety.content_report", "trust_safety.analyst_verdict", Cardinality::ManyToOne, "A notice is resolved by the same spine verdict type as an AML disposition, so notice-decision timeliness is countable next to every other decision."),
        // ── privacy ─────────────────────────────────────────────────────────
        link("trust_safety.lt.consent_of_subject", "granted_by", "trust_safety.consent_grant", "trust_safety.subject", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.consent_for_purpose", "permits", "trust_safety.consent_grant", "trust_safety.processing_purpose", Cardinality::ManyToOne, "Consent is per-purpose by construction; a single global 'consented' flag is the failure this edge prevents."),
        link("trust_safety.lt.purpose_basis", "rests_on", "trust_safety.processing_purpose", "trust_safety.lawful_basis", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.pii_in_content", "found_in", "trust_safety.pii_detection", "trust_safety.content_item", Cardinality::ManyToOne, "CROSS-DOMAIN: the privacy scanner running over what the moderation domain already holds — doxxing is simultaneously a policy violation and a personal-data incident, and one row should serve both."),
        link("trust_safety.lt.pii_of_subject", "about", "trust_safety.pii_detection", "trust_safety.subject", Cardinality::ManyToOne, "The person the data is ABOUT, who is frequently not the author."),
        link("trust_safety.lt.anonymisation_of_detection", "remediates", "trust_safety.anonymisation_action", "trust_safety.pii_detection", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.dsr_verified_by", "identity_proven_by", "trust_safety.data_subject_request", "trust_safety.verification_outcome", Cardinality::ManyToOne, "CROSS-DOMAIN: no erasure or access without proven identity. Points at the verification OUTCOME, never at the claim — the whole point of separating the two."),
        link("trust_safety.lt.fulfilment_of_dsr", "fulfils", "trust_safety.dsr_fulfilment", "trust_safety.data_subject_request", Cardinality::OneToOne, ""),
        link("trust_safety.lt.fulfilment_retention_hold", "blocked_by", "trust_safety.dsr_fulfilment", "trust_safety.case", Cardinality::ManyToOne, "CROSS-DOMAIN: AML record-keeping legally blocking an erasure. Modelled as an edge so the override is recorded in the open rather than applied silently in code."),
        link("trust_safety.lt.breach_in_case", "worked_as", "trust_safety.personal_data_breach", "trust_safety.case", Cardinality::ManyToOne, "The breach's investigation runs as a spine case, with the same SLA machinery as an AML case — different regulator, identical shape."),
        link("trust_safety.lt.breach_affects_subject", "affects", "trust_safety.personal_data_breach", "trust_safety.subject", Cardinality::ManyToMany, "Who has to be told. Many-to-many because the notification duty is per individual, and 'which of my parties were in that breach' must be a walk, not a spreadsheet."),
        // ── iam ─────────────────────────────────────────────────────────────
        link("trust_safety.lt.credential_of_principal", "held_by", "trust_safety.credential", "trust_safety.principal", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.factor_of_principal", "registered_to", "trust_safety.authentication_factor", "trust_safety.principal", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.enrolment_of_principal", "enrols", "trust_safety.mfa_enrollment", "trust_safety.principal", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.enrolment_of_factor", "registers", "trust_safety.mfa_enrollment", "trust_safety.authentication_factor", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.policy_binds_principal", "binds", "trust_safety.authorization_policy", "trust_safety.principal", Cardinality::ManyToMany, ""),
        link("trust_safety.lt.issuance_of_principal", "issued_to", "trust_safety.session_issuance", "trust_safety.principal", Cardinality::ManyToOne, ""),
        link("trust_safety.lt.issuance_session", "minted", "trust_safety.session_issuance", "trust_safety.login_session", Cardinality::OneToOne, "CROSS-DOMAIN: IAM issues, the threat engine observes. The 1:1 that makes 'how strongly was this session authenticated' answerable from the risk side."),
        link("trust_safety.lt.issuance_assurance", "at_assurance", "trust_safety.session_issuance", "trust_safety.assurance_level", Cardinality::ManyToOne, "CROSS-DOMAIN: KYC assurance carried into every session, so an authorisation policy can demand a level rather than a checkbox."),
    ];

    let space = |id: &str, name: &str, description: &str| Space {
        space_id: id.to_string(),
        name: name.to_string(),
        description: description.to_string(),
        created_at: String::new(),
    };

    Ontology {
        ontology_id: "trust_safety".into(),
        name: "Trust & Safety".into(),
        description: "A self-hosted trust & safety catalogue: application-layer threat, financial crime/AML, identity & KYC, content moderation, privacy & consent, and IAM — six domains sharing one spine (subject, identifier, risk_score, detection_model, analyst_verdict, case, enforcement_action) so a party is modelled once and viewed six ways. Types and relations only; rules and scoring are later work on fold's own primitives.".into(),
        spaces: vec![
            space("ts.spine", "T&S spine", "The shared party, identifier, score, model, verdict, case and enforcement types every domain below joins through."),
            space("ts.threat", "Application-layer threat", "Accounts, sessions, devices, network origins, login events, ATO / fake-account / logic-abuse signals."),
            space("ts.financial_crime", "Financial crime & AML", "Transactions, instruments, counterparties, rules and their evaluations, alerts, investigations, screening, and the inline allow/block/review decision."),
            space("ts.identity", "Identity & KYC", "Claims, documents and issuing authorities, verification attempts, liveness, outcomes and assurance levels."),
            space("ts.content", "Content moderation", "Content items and their provenance, policies, classifier verdicts, the human review queue, notices (notice-and-action) and appeals."),
            space("ts.privacy", "Privacy & consent", "Consent grants, purposes and lawful bases, cross-border transfer mechanisms, PII detection and anonymisation, data-subject requests and their fulfilment, and personal-data breaches with their notification clocks."),
            space("ts.iam", "Identity & access management", "Principals, credentials, factors, MFA enrolment, authorisation policy and session issuance — the events the risk engines consume."),
        ],
        object_types: vec![
            // spine
            subject, identifier, risk_score, detection_model, analyst_verdict, case, enforcement_action,
            // threat
            user_account, login_session, device_fingerprint, network_origin, login_event, ato_signal,
            fake_account_signal, abuse_event,
            // financial crime
            transaction, payment_instrument, counterparty, detection_rule, rule_evaluation, alert,
            transaction_decision, screening_list, screening_hit, investigation, behaviour_profile,
            // identity
            identity_claim, identity_document, verification_attempt, liveness_check,
            verification_outcome, assurance_level,
            // content
            content_item, moderation_policy, classifier_verdict, human_review, content_report,
            appeal,
            // privacy
            consent_grant, processing_purpose, lawful_basis, pii_detection, anonymisation_action,
            data_subject_request, dsr_fulfilment, personal_data_breach,
            // iam
            principal, credential, authentication_factor, mfa_enrollment, authorization_policy,
            session_issuance,
        ],
        value_types: vec![
            text(), long_text(), number(), boolean(), date(), datetime(), json(), string_array(),
            subject_kind(), identifier_kind(), risk_band(), decision_outcome(), disposition(),
            enforcement_kind(), case_status(), lifecycle_status(), pii_class(), regime(),
            transfer_mechanism(), ai_risk_class(),
        ],
        link_types,
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    }
}

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::{trust_safety_ontology, TRUST_SAFETY_SPACES};
    use crate::ontology::OntologyStore;

    #[test]
    fn the_catalogue_loads_into_the_store_as_rows() {
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_ontology(&trust_safety_ontology());
        for id in [
            "trust_safety.subject",
            "trust_safety.identifier",
            "trust_safety.user_account",
            "trust_safety.transaction",
            "trust_safety.identity_claim",
            "trust_safety.content_item",
            "trust_safety.data_subject_request",
            "trust_safety.principal",
        ] {
            assert!(
                store
                    .get_row::<crate::ontology::ObjectType>("object_type", id)
                    .is_some(),
                "{id} did not land"
            );
        }
    }

    #[test]
    fn every_link_an_object_names_actually_exists() {
        let ont = trust_safety_ontology();
        for ot in &ont.object_types {
            for l in &ot.link_type_ids {
                assert!(
                    ont.link_types.iter().any(|lt| &lt.link_type_id == l),
                    "{} names missing link {l}",
                    ot.name
                );
            }
        }
    }

    #[test]
    fn every_link_endpoint_is_a_declared_object_type() {
        let ont = trust_safety_ontology();
        let known = |id: &String| ont.object_types.iter().any(|o| &o.object_type_id == id);
        for lt in &ont.link_types {
            assert!(
                known(&lt.from_object_type_id),
                "{}: unknown from",
                lt.link_type_id
            );
            assert!(
                known(&lt.to_object_type_id),
                "{}: unknown to",
                lt.link_type_id
            );
        }
    }

    #[test]
    fn every_object_sits_in_a_declared_space() {
        let ont = trust_safety_ontology();
        for o in &ont.object_types {
            assert!(
                ont.spaces.iter().any(|s| s.space_id == o.space_id),
                "{} is in undeclared space {}",
                o.object_type_id,
                o.space_id
            );
            assert!(
                TRUST_SAFETY_SPACES.contains(&o.space_id.as_str()),
                "{} off-list",
                o.space_id
            );
        }
    }

    /// The point of the catalogue: each of the six domain spaces reaches the spine. If a domain
    /// ever ends up with no link into `ts.spine`, it has become its own silo and this fails.
    #[test]
    fn every_domain_space_links_into_the_spine() {
        let ont = trust_safety_ontology();
        let space_of = |id: &str| {
            ont.object_types
                .iter()
                .find(|o| o.object_type_id == id)
                .map(|o| o.space_id.clone())
                .unwrap_or_default()
        };
        for domain in TRUST_SAFETY_SPACES.iter().filter(|s| **s != "ts.spine") {
            let reaches = ont.link_types.iter().any(|lt| {
                space_of(&lt.from_object_type_id) == *domain
                    && space_of(&lt.to_object_type_id) == "ts.spine"
            });
            assert!(reaches, "{domain} has no link into the spine");
        }
    }

    /// Six facets, one subject — and they all specialize the same root.
    #[test]
    fn all_six_facet_links_specialize_the_root() {
        let ont = trust_safety_ontology();
        let facets: Vec<_> = ont
            .link_types
            .iter()
            .filter(|lt| lt.specializes.as_deref() == Some(super::TRUST_SAFETY_FACET_OF))
            .collect();
        assert_eq!(facets.len(), 6, "expected one facet link per domain");
        for f in &facets {
            assert_eq!(f.to_object_type_id, "trust_safety.subject");
        }
    }

    #[test]
    fn no_object_type_id_collides_with_a_sibling() {
        let ont = trust_safety_ontology();
        let mut ids: Vec<&str> = ont
            .object_types
            .iter()
            .map(|o| o.object_type_id.as_str())
            .collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(before, ids.len(), "duplicate object_type_id");
        assert!(
            ont.object_types
                .iter()
                .all(|o| o.object_type_id.starts_with("trust_safety.")),
            "every id is namespaced by construction"
        );
    }
}
