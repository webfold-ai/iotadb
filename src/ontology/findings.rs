//! findings — the security-finding record as an ontology object type (Orca item 949, slice 2).
//!
//! The upstream findings table (0security `packages/engine/src/storage/schema.ts`, matrix row
//! S01) lands here as a `finding` object type in the shared ontology store, the same home the
//! SonarQube-grade `issue` uses ([`super::codebase_memory`]): one schema, one store, provenance
//! explicit. Scanning stays in talon — this module is the record, its ingest parsing and its
//! provenance materialisation, not an engine.
//!
//! Three producer shapes are accepted, the matrix rows S01/S02's list:
//!
//! * SARIF 2.1.0 — the web scanner's format and the external interchange
//!   ([`parse_sarif_findings`]);
//! * scan JSON Lines — talon-scan's default output ([`parse_scan_jsonl_findings`]);
//! * a manual or caretaker-review finding object ([`FindingRecord`] directly, with field
//!   aliases for the caretaker `ReviewFinding` names `path`/`explanation`/`start_line`).
//!
//! [`parse_findings_payload`] is the one entry the HTTP ingest route calls; it sniffs the
//! shape and lifts every producer into [`FindingRecord`]s.
//!
//! Provenance is the `mod.rs` triple, written per ingest: one [`DataSource`] row per upload
//! (the repository and source labels of row S02), one [`Episode`] per finding (the raw record
//! as received), one [`Extraction`] per finding, and a `source_of` edge from the episode to
//! the finding entity. The fingerprint is the dedup identity: the same fingerprint in the same
//! scope lands on the same entity (the store's set face), so a re-ingest updates the record and
//! replays its provenance instead of duplicating it.

use crate::ontology::{
    canonical_key, canonical_subject_id, graph_snapshot_to_ontology, DataSource, Entity, Episode,
    Extraction, GraphEdgeSnapshot, GraphNodeSnapshot, GraphSnapshot, Ontology, OntologyStore,
    Property, PropertyValue, Relationship, SearchField, SourceType, SOURCE_OF,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt;

/// The object type id the record lands under. Declared through the graph bridge beside the
/// `issue` type; entities carry it as their `schema_id`.
pub const FINDING_TYPE_ID: &str = "finding";

/// A finding whose root cause another shares. Upstream `variantOf`; the edge lands only when
/// the variant's own entity exists, and the fingerprint list on the record is the durable fact
/// either way.
pub const FINDING_VARIANT_OF: &str = "variant_of";

/// The severity vocabulary. SARIF's four levels map into it at parse time (stated in
/// [`sarif_level_to_severity`], never inferred at read time).
pub const FINDING_SEVERITIES: [&str; 6] = ["critical", "high", "medium", "low", "info", "none"];

/// The triage vocabulary — upstream `findingTriageStatuses`. Triage state and expiry are
/// finding properties (matrix row s06 ports the ranking and approver model onto this record).
pub const FINDING_TRIAGE_STATES: [&str; 3] = ["new", "accepted", "suppressed"];

/// The workflow vocabulary — upstream `findingWorkflowStatuses`.
pub const FINDING_WORKFLOW_STATES: [&str; 8] = [
    "backlog",
    "todo",
    "agent_review",
    "in_progress",
    "human_review",
    "blocked",
    "done",
    "cancelled",
];

/// The pipeline vocabulary — upstream `findingStatuses`.
pub const FINDING_STATUSES: [&str; 7] = [
    "discovered",
    "verified",
    "confirmed",
    "scored",
    "reported",
    "fixed",
    "false-positive",
];

/// One finding record — the upstream findings columns. The two machine producers' field
/// names (`rule`/`evidence`/`url` from talon JSONL, `path`/`explanation`/`start_line`/`repo`
/// from caretaker review) are folded onto these names by [`normalized_record_object`] before
/// deserialisation — a code lift, not serde aliases, so a producer line carrying both names
/// (`url` and `file` on the same talon JSONL record) has a defined precedence (the record's
/// own name wins) instead of a duplicate-field error. `fingerprint` is the dedup identity;
/// the parsers derive one when the producer does not carry it ([`derive_fingerprint`]).
/// `source` is the S02 label of the CI job or machine that sent the finding — the route
/// envelope fills it, not the scan body (talon JSONL's own `source` names where in a response
/// a match was made and is not the same fact).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FindingRecord {
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub triage_status: String,
    #[serde(default)]
    pub triage_note: String,
    #[serde(default)]
    pub triage_expires_at: String,
    #[serde(default)]
    pub triage_approver: String,
    #[serde(default)]
    pub workflow_status: String,
    #[serde(default)]
    pub workflow_assignee: String,
    /// CVSS-like 0-100 score, upstream `score`. Distinct from the 0-10 `cvss_score`.
    #[serde(default)]
    pub score: Option<f64>,
    /// 0.0-1.0 agent-assessed confidence, upstream `confidence`.
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub cvss_vector: String,
    #[serde(default)]
    pub cvss_score: Option<f64>,
    #[serde(default)]
    pub evidence_request: String,
    #[serde(default)]
    pub evidence_response: String,
    #[serde(default)]
    pub evidence_analysis: String,
    #[serde(default)]
    pub poc_steps: Vec<String>,
    /// The last verification result attached to the finding, upstream `verificationResult` —
    /// an opaque JSON document (or pre-stringified blob) carried whole, never queried per
    /// predicate, exactly like upstream.
    #[serde(default)]
    pub verification_result: Value,
    /// The reproduction recipe and harness result, upstream `reproduction`.
    #[serde(default)]
    pub reproduction: Value,
    /// Fingerprints of findings whose root cause this one shares, upstream `variantOf`'s
    /// targets.
    #[serde(default)]
    pub variants: Vec<String>,
    /// Per-scan post-process rank, upstream `findingRank`.
    #[serde(default)]
    pub rank: Option<i64>,
    /// The scanner that produced the finding when it was imported; empty for manual records.
    #[serde(default)]
    pub tool: String,
    /// Repository the finding was sent from (`owner/name`), upstream `repo`.
    #[serde(default)]
    pub repository: String,
    /// The CI job or machine label that sent it, upstream `source`.
    #[serde(default)]
    pub source: String,
    /// Primary artifact location: a file path for tree scans, a URL for web scans.
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub end_line: Option<u32>,
    /// When the finding was observed, ISO-8601 as the producer wrote it; the ingest time
    /// fills it when absent.
    #[serde(default)]
    pub observed_at: String,
}

/// An ingest error. One variant per failure mode — never a bare "bad payload".
#[derive(Clone, Debug, PartialEq)]
pub enum FindingIngestError {
    /// The payload named a format it could not parse as.
    Parse(String),
    /// It parsed, but a record is outside the record's own contract.
    Invalid(String),
}

impl fmt::Display for FindingIngestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FindingIngestError::Parse(m) => write!(f, "parse error: {m}"),
            FindingIngestError::Invalid(m) => write!(f, "invalid finding: {m}"),
        }
    }
}

impl std::error::Error for FindingIngestError {}

/// The one entry the ingest route calls: sniff the payload shape and lift it into records.
/// An array is a list of record objects; an object with `runs` is a SARIF log; an object with
/// a `findings` list is a report document (talon's JSON report, caretaker's findings report);
/// any other object is one record; a string is JSON (SARIF or a report) or JSON Lines.
pub fn parse_findings_payload(payload: &Value) -> Result<Vec<FindingRecord>, FindingIngestError> {
    match payload {
        Value::Array(items) => items.iter().map(record_from_value).collect(),
        Value::Object(map) => {
            if map.contains_key("runs") {
                return sarif_doc_to_findings(payload);
            }
            if let Some(list) = map.get("findings").and_then(Value::as_array) {
                return list.iter().map(record_from_value).collect();
            }
            Ok(vec![record_from_value(payload)?])
        }
        Value::String(text) => parse_findings_text(text),
        _ => Err(FindingIngestError::Invalid(
            "payload must be an object, array or string".into(),
        )),
    }
}

/// A string payload: one JSON document (SARIF log, report or record) or JSON Lines. A leading
/// `[` or `{` means JSON — a document that fails to parse there is a parse error, never
/// silently re-read as lines.
pub fn parse_findings_text(text: &str) -> Result<Vec<FindingRecord>, FindingIngestError> {
    let trimmed = text.trim_start();
    if trimmed.starts_with('[') {
        let doc: Value = serde_json::from_str(text)
            .map_err(|e| FindingIngestError::Parse(format!("JSON payload: {e}")))?;
        return parse_findings_payload(&doc);
    }
    if trimmed.starts_with('{') {
        // One JSON document or JSON Lines whose first line is itself an object: try the
        // whole payload first; when that fails, the line-by-line read decides — a JSONL
        // feed re-reads, a genuinely malformed document reports the whole-document error.
        return match serde_json::from_str::<Value>(text) {
            Ok(doc) => parse_findings_payload(&doc),
            Err(doc_err) => match parse_scan_jsonl_findings(text) {
                Ok(records) if !records.is_empty() => Ok(records),
                _ => Err(FindingIngestError::Parse(format!(
                    "JSON payload: {doc_err}"
                ))),
            },
        };
    }
    parse_scan_jsonl_findings(text)
}

/// SARIF 2.1.0 → finding records.
pub fn parse_sarif_findings(text: &str) -> Result<Vec<FindingRecord>, FindingIngestError> {
    let doc: Value = serde_json::from_str(text)
        .map_err(|e| FindingIngestError::Parse(format!("SARIF log: {e}")))?;
    sarif_doc_to_findings(&doc)
}

/// talon-scan's JSON Lines → finding records. Blank lines and `#` comments are skipped so a
/// curated hand-written feed works the same as the scanner's.
pub fn parse_scan_jsonl_findings(text: &str) -> Result<Vec<FindingRecord>, FindingIngestError> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let v: Value = serde_json::from_str(line)
            .map_err(|e| FindingIngestError::Parse(format!("JSONL line {}: {e}", n + 1)))?;
        out.push(record_from_value(&v)?);
    }
    Ok(out)
}

/// Derive a stable fingerprint from a finding's identifying parts. SHA-256, hex, 32 chars —
/// the same parts in the same order always derive the same id, which is the whole dedup
/// contract; the order is (tool, category, file, line, title, description).
pub fn derive_fingerprint(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            hasher.update([0x1F]);
        }
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(32);
    for byte in &digest[..16] {
        out.push_str(&format!("{byte:02X}"));
    }
    out
}

/// SARIF level → severity. Stated, not inferred: error→high, warning→medium, note→low,
/// anything else (including `none`)→info. A tool that means `critical` publishes its own
/// severity in rule properties and the record keeps that in `cvss_score`/`score`.
fn sarif_level_to_severity(level: &str) -> String {
    match level {
        "error" => "high",
        "warning" => "medium",
        "note" => "low",
        _ => "info",
    }
    .to_string()
}

fn sarif_doc_to_findings(doc: &Value) -> Result<Vec<FindingRecord>, FindingIngestError> {
    let runs = doc
        .get("runs")
        .and_then(Value::as_array)
        .ok_or_else(|| FindingIngestError::Invalid("SARIF log carries no runs array".into()))?;
    let mut out = Vec::new();
    for run in runs {
        let tool = run
            .pointer("/tool/driver/name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let rules = run.pointer("/tool/driver/rules").and_then(Value::as_array);
        for result in run
            .get("results")
            .and_then(Value::as_array)
            .map(|rs| rs.as_slice())
            .unwrap_or(&[])
        {
            let category = result
                .get("ruleId")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            // Resolve rule metadata by id first, then by index; SARIF allows either.
            let rule = result
                .get("ruleId")
                .and_then(Value::as_str)
                .and_then(|id| {
                    rules.and_then(|rs| {
                        rs.iter()
                            .find(|r| r.get("id").and_then(Value::as_str) == Some(id))
                    })
                })
                .or_else(|| {
                    let idx = result
                        .get("ruleIndex")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)?;
                    rules.and_then(|rs| rs.get(idx))
                });
            let title = rule
                .and_then(|r| {
                    r.pointer("/shortDescription/text")
                        .or_else(|| r.pointer("/fullDescription/text"))
                })
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let cvss_score = rule
                .and_then(|r| r.pointer("/properties/security-severity"))
                .and_then(Value::as_f64);
            let severity = sarif_level_to_severity(
                result
                    .get("level")
                    .and_then(Value::as_str)
                    .unwrap_or("warning"),
            );
            let message = result
                .pointer("/message/text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let location = result
                .get("locations")
                .and_then(Value::as_array)
                .and_then(|ls| ls.first());
            let file = location
                .and_then(|l| l.pointer("/physicalLocation/artifactLocation/uri"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let line = location
                .and_then(|l| l.pointer("/physicalLocation/region/startLine"))
                .and_then(Value::as_u64)
                .map(|n| n as u32);
            let fingerprint = result
                .get("partialFingerprints")
                .and_then(Value::as_object)
                .and_then(|m| m.values().next())
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    derive_fingerprint(&[
                        &tool,
                        &category,
                        &file,
                        &line.map(|l| l.to_string()).unwrap_or_default(),
                        &message,
                    ])
                });
            out.push(FindingRecord {
                fingerprint,
                title,
                description: message,
                severity,
                category,
                tool: tool.clone(),
                file,
                line,
                cvss_score,
                ..Default::default()
            });
        }
    }
    Ok(out)
}

fn record_from_value(item: &Value) -> Result<FindingRecord, FindingIngestError> {
    if !item.is_object() {
        return Err(FindingIngestError::Invalid(
            "each finding must be a JSON object".into(),
        ));
    }
    let mut record: FindingRecord = serde_json::from_value(normalized_record_object(item))
        .map_err(|e| FindingIngestError::Invalid(format!("finding record: {e}")))?;
    if record.fingerprint.trim().is_empty() {
        record.fingerprint = derive_fingerprint(&[
            &record.tool,
            &record.category,
            &record.file,
            &record.line.map(|l| l.to_string()).unwrap_or_default(),
            &record.title,
            &record.description,
        ]);
    }
    validate_record(&record)?;
    Ok(record)
}

fn validate_record(r: &FindingRecord) -> Result<(), FindingIngestError> {
    if r.fingerprint.len() > 256 {
        return Err(FindingIngestError::Invalid(
            "finding fingerprint exceeds 256 characters".into(),
        ));
    }
    if r.severity.is_empty() || !FINDING_SEVERITIES.contains(&r.severity.as_str()) {
        return Err(FindingIngestError::Invalid(format!(
            "finding severity {:?} is outside the vocabulary",
            r.severity
        )));
    }
    if !r.status.is_empty() && !FINDING_STATUSES.contains(&r.status.as_str()) {
        return Err(FindingIngestError::Invalid(format!(
            "finding status {:?} is outside the vocabulary",
            r.status
        )));
    }
    if !r.triage_status.is_empty() && !FINDING_TRIAGE_STATES.contains(&r.triage_status.as_str()) {
        return Err(FindingIngestError::Invalid(format!(
            "triage status {:?} is outside the vocabulary",
            r.triage_status
        )));
    }
    if !r.workflow_status.is_empty()
        && !FINDING_WORKFLOW_STATES.contains(&r.workflow_status.as_str())
    {
        return Err(FindingIngestError::Invalid(format!(
            "workflow status {:?} is outside the vocabulary",
            r.workflow_status
        )));
    }
    if r.title.len() > 512
        || r.description.len() > 8192
        || r.category.len() > 256
        || r.poc_steps.len() > 64
        || r.variants.len() > 64
        || r.poc_steps.iter().any(|s| s.len() > 4096)
        || r.variants.iter().any(|s| s.len() > 256)
        || r.triage_note.len() > 4096
        || r.triage_approver.len() > 256
        || r.cvss_vector.len() > 256
        || r.evidence_request.len() > 8192
        || r.evidence_response.len() > 8192
        || r.evidence_analysis.len() > 8192
    {
        return Err(FindingIngestError::Invalid(
            "finding record exceeds bounds".into(),
        ));
    }
    Ok(())
}

/// The producer field names and the record names they fill. The record's own name wins
/// when both appear; among aliases of one target, the first present wins.
const FIELD_ALIASES: [(&str, &str); 7] = [
    ("rule", "category"),
    ("evidence", "description"),
    ("explanation", "description"),
    ("url", "file"),
    ("path", "file"),
    ("start_line", "line"),
    ("repo", "repository"),
];

/// Fold [`FIELD_ALIASES`] onto the record's own names so deserialisation sees one name per
/// field, whatever the producer called it.
fn normalized_record_object(item: &Value) -> Value {
    let Some(obj) = item.as_object() else {
        return item.clone();
    };
    let mut out = obj.clone();
    for (alias, target) in FIELD_ALIASES {
        if obj.contains_key(target) {
            continue;
        }
        if let Some(value) = obj.get(alias) {
            out.entry(target.to_string())
                .or_insert_with(|| value.clone());
        }
    }
    Value::Object(out)
}

fn field(name: &str, kind: &str) -> SearchField {
    SearchField {
        name: name.to_string(),
        kind: kind.to_string(),
    }
}

/// The `finding` object type as one [`Ontology`], loadable through
/// `OntologyStore::load_ontology` (upsert-by-id) before any instance lands. Declared through
/// the same graph bridge the quality corpus uses — node label `finding`, self-edge
/// `variant_of` — so the type sits in the shared vocabulary beside `issue`, not in a private
/// schema. The bridge maps only scalar kinds; the array and object properties (`poc_steps`,
/// `variants`, `verification_result`, `reproduction`) declare kind `json`, which falls back to
/// the string base type while their instance values stay first-class `PropertyValue::Array`
/// /`::Object` documents.
pub fn findings_ontology() -> Ontology {
    graph_snapshot_to_ontology(&GraphSnapshot {
        engine: "iotadb.findings".into(),
        nodes: vec![GraphNodeSnapshot {
            label: FINDING_TYPE_ID.into(),
            properties: vec![
                field("fingerprint", "string"),
                field("title", "string"),
                field("description", "string"),
                field("severity", "string"),
                field("category", "string"),
                field("status", "string"),
                field("triage_status", "string"),
                field("triage_expires_at", "datetime"),
                field("triage_note", "string"),
                field("triage_approver", "string"),
                field("workflow_status", "string"),
                field("workflow_assignee", "string"),
                field("score", "number"),
                field("confidence", "number"),
                field("cvss_vector", "string"),
                field("cvss_score", "number"),
                field("evidence_request", "string"),
                field("evidence_response", "string"),
                field("evidence_analysis", "string"),
                field("poc_steps", "json"),
                field("verification_result", "json"),
                field("reproduction", "json"),
                field("variants", "json"),
                field("rank", "number"),
                field("tool", "string"),
                field("repository", "string"),
                field("source", "string"),
                field("file", "string"),
                field("line", "number"),
                field("end_line", "number"),
                field("observed_at", "datetime"),
            ],
        }],
        edges: vec![GraphEdgeSnapshot {
            name: FINDING_VARIANT_OF.into(),
            from_label: FINDING_TYPE_ID.into(),
            to_label: FINDING_TYPE_ID.into(),
            properties: vec![],
        }],
    })
}

fn value_to_property_value(v: &Value) -> PropertyValue {
    match v {
        Value::Null => PropertyValue::Null,
        Value::Bool(b) => PropertyValue::Boolean(*b),
        Value::Number(n) => PropertyValue::Number(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => PropertyValue::Text(s.clone()),
        Value::Array(items) => PropertyValue::Array(
            items
                .iter()
                .map(value_to_property_value)
                .collect::<Vec<PropertyValue>>(),
        ),
        Value::Object(map) => PropertyValue::Object(
            map.iter()
                .map(|(k, val)| Property::new(k.clone(), value_to_property_value(val)))
                .collect(),
        ),
    }
}

fn optional_text(value: &str) -> PropertyValue {
    if value.is_empty() {
        PropertyValue::Null
    } else {
        PropertyValue::Text(value.to_string())
    }
}

fn optional_number(value: Option<f64>) -> PropertyValue {
    value
        .map(PropertyValue::Number)
        .unwrap_or(PropertyValue::Null)
}

/// The record's upstream columns as entity properties — every declared field present, `Null`
/// for the absent ones, the same all-shape the quality `issue` writes for its optional line.
fn finding_properties(record: &FindingRecord, received_at: &str) -> Vec<Property> {
    let observed_at = if record.observed_at.is_empty() {
        received_at
    } else {
        &record.observed_at
    };
    let empty = Value::Null;
    vec![
        Property::new(
            "fingerprint",
            PropertyValue::String(record.fingerprint.clone()),
        ),
        Property::new("title", optional_text(&record.title)),
        Property::new("description", optional_text(&record.description)),
        Property::new("severity", PropertyValue::Enum(record.severity.clone())),
        Property::new("category", optional_text(&record.category)),
        Property::new(
            "status",
            PropertyValue::Enum(if record.status.is_empty() {
                "discovered".into()
            } else {
                record.status.clone()
            }),
        ),
        Property::new(
            "triage_status",
            PropertyValue::Enum(if record.triage_status.is_empty() {
                "new".into()
            } else {
                record.triage_status.clone()
            }),
        ),
        Property::new(
            "triage_expires_at",
            optional_text(&record.triage_expires_at),
        ),
        Property::new("triage_note", optional_text(&record.triage_note)),
        Property::new("triage_approver", optional_text(&record.triage_approver)),
        Property::new(
            "workflow_status",
            PropertyValue::Enum(if record.workflow_status.is_empty() {
                "backlog".into()
            } else {
                record.workflow_status.clone()
            }),
        ),
        Property::new(
            "workflow_assignee",
            optional_text(&record.workflow_assignee),
        ),
        Property::new("score", optional_number(record.score)),
        Property::new("confidence", optional_number(record.confidence)),
        Property::new("cvss_vector", optional_text(&record.cvss_vector)),
        Property::new("cvss_score", optional_number(record.cvss_score)),
        Property::new("evidence_request", optional_text(&record.evidence_request)),
        Property::new(
            "evidence_response",
            optional_text(&record.evidence_response),
        ),
        Property::new(
            "evidence_analysis",
            optional_text(&record.evidence_analysis),
        ),
        Property::new(
            "poc_steps",
            PropertyValue::Array(
                record
                    .poc_steps
                    .iter()
                    .map(|s| PropertyValue::Text(s.clone()))
                    .collect(),
            ),
        ),
        Property::new(
            "verification_result",
            value_to_property_value(if record.verification_result.is_null() {
                &empty
            } else {
                &record.verification_result
            }),
        ),
        Property::new(
            "reproduction",
            value_to_property_value(if record.reproduction.is_null() {
                &empty
            } else {
                &record.reproduction
            }),
        ),
        Property::new(
            "variants",
            PropertyValue::Array(
                record
                    .variants
                    .iter()
                    .map(|s| PropertyValue::String(s.clone()))
                    .collect(),
            ),
        ),
        Property::new(
            "rank",
            record
                .rank
                .map(|r| PropertyValue::Number(r as f64))
                .unwrap_or(PropertyValue::Null),
        ),
        Property::new("tool", optional_text(&record.tool)),
        Property::new(
            "repository",
            optional_text(if record.repository.is_empty() {
                ""
            } else {
                &record.repository
            }),
        ),
        Property::new("source", optional_text(&record.source)),
        Property::new("file", optional_text(&record.file)),
        Property::new("line", optional_number(record.line.map(|l| l as f64))),
        Property::new(
            "end_line",
            optional_number(record.end_line.map(|l| l as f64)),
        ),
        Property::new("observed_at", PropertyValue::Date(observed_at.to_string())),
    ]
}

/// What one finding landed as. `created` distinguishes the first ingest of a fingerprint from
/// a re-ingest (the set face updates the record, never duplicates it).
pub struct FindingLanded {
    pub entity_id: String,
    pub created: bool,
    /// Rows written for this finding: the entity, the data source, the episode, the extraction.
    pub rows: usize,
    /// Edges written: one `source_of` per finding plus one `variant_of` per existing variant.
    pub edges: usize,
}

/// The provenance an ingest carries, per finding. `upload_id` is content-derived by the route
/// (the same payload re-sent lands on the same data source), `raw` is the record as received
/// (the episode's content), `verified` records whether the caller vouches for the source.
pub struct FindingProvenance<'a> {
    pub upload_id: &'a str,
    pub source_label: &'a str,
    pub repository: &'a str,
    pub raw: &'a str,
    pub verified: bool,
    pub received_at: &'a str,
}

/// Materialise ONE finding record into the shared ontology store with its provenance triple:
/// a [`DataSource`] row (repository + source label), an [`Episode`] row (the raw record), an
/// [`Extraction`] row, the `finding` entity itself, and the `source_of`/`variant_of` edges.
/// The fingerprint is the identity: the same fingerprint in the same scope lands on the same
/// entity (the store's set face), so a re-ingest updates and replays rather than duplicates.
pub fn load_finding_instances(
    store: &mut OntologyStore,
    scope: &str,
    record: &FindingRecord,
    provenance: &FindingProvenance,
) -> Result<FindingLanded, String> {
    let key = canonical_key(&record.fingerprint)
        .ok_or_else(|| "invalid finding fingerprint".to_string())?;
    let entity_id = canonical_subject_id(scope, FINDING_TYPE_ID, &key)
        .ok_or_else(|| "invalid findings scope".to_string())?;
    // The type catalogue lands before any instance, every time: load_ontology is upsert-by-id,
    // so a fresh store (server restart, new scope) gets the `finding` type without a separate
    // bootstrap step.
    store.load_ontology(&findings_ontology());

    let ds_id = format!("ds:{scope}:{}", provenance.upload_id);
    let episode_id = format!("ep:{scope}:{}:{key}", provenance.upload_id);
    let extraction_id = format!("ex:{scope}:{}:{key}", provenance.upload_id);
    let received_at = provenance.received_at;

    let created = store.get_row::<Entity>("entity", &entity_id).is_none();

    let data_source = DataSource {
        source_id: ds_id.clone(),
        source_type: SourceType::Api,
        url: None,
        title: Some(format!("findings ingest from {}", provenance.source_label)),
        accessed_at: received_at.to_string(),
        raw_text: String::new(),
        redacted_text: String::new(),
        pii_findings: Vec::new(),
    };
    let episode = Episode::new(episode_id.clone(), ds_id.clone())
        .with_content(provenance.raw)
        .verified(provenance.verified)
        .tagged(FINDING_TYPE_ID)
        .tagged("finding-ingest");
    let entity = Entity::canonical(
        scope,
        FINDING_TYPE_ID,
        &key,
        FINDING_TYPE_ID,
        format!(
            "ingest:{}:{}",
            provenance.source_label, provenance.upload_id
        ),
        finding_properties(record, received_at),
        record.confidence.unwrap_or(1.0),
        received_at,
    )
    .ok_or_else(|| "invalid finding identity".to_string())?;
    let extraction = Extraction {
        extraction_id: extraction_id.clone(),
        schema_id: FINDING_TYPE_ID.to_string(),
        source_id: ds_id.clone(),
        root_entity: entity.clone(),
        confidence: entity.confidence,
        pii_findings: Vec::new(),
        extracted_at: received_at.to_string(),
    };

    store.put_row("data_source", &ds_id, &data_source);
    store.put_row("episode", &episode_id, &episode);
    store.put_row("entity", &entity.entity_id, &entity);
    store.index_name(&entity.entity_id, "entity", &entity.entity_id);
    store.put_row("extraction", &extraction_id, &extraction);

    store.put_relationship(Relationship::new(
        format!("{episode_id}:{SOURCE_OF}:{entity_id}"),
        episode_id.clone(),
        entity_id.clone(),
        SOURCE_OF,
        Vec::new(),
    ));
    let mut edges = 1usize;
    for variant in &record.variants {
        let Some(vkey) = canonical_key(variant) else {
            continue;
        };
        let Some(variant_id) = canonical_subject_id(scope, FINDING_TYPE_ID, &vkey) else {
            continue;
        };
        // The edge lands only when the variant's own entity exists in this scope; a forward
        // reference to a not-yet-ingested variant stays on the record's fingerprint list.
        if variant_id != entity_id && store.get_row::<Entity>("entity", &variant_id).is_some() {
            store.put_relationship(Relationship::new(
                format!("{entity_id}:{FINDING_VARIANT_OF}:{variant_id}"),
                entity_id.clone(),
                variant_id.clone(),
                FINDING_VARIANT_OF,
                Vec::new(),
            ));
            edges += 1;
        }
    }

    Ok(FindingLanded {
        entity_id,
        created,
        rows: 4,
        edges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ontology::PropertyValue;

    fn talon_sarif() -> String {
        serde_json::json!({
            "version": "2.1.0",
            "runs": [{
                "tool": {"driver": {
                    "name": "talon-scan",
                    "rules": [{
                        "id": "SS-WEB-HDR-001",
                        "shortDescription": {"text": "Security header missing"},
                        "properties": {"security-severity": 7.5}
                    }]
                }},
                "results": [{
                    "ruleId": "SS-WEB-HDR-001",
                    "level": "warning",
                    "message": {"text": "x-frame-options header is missing"},
                    "locations": [{"physicalLocation": {
                        "artifactLocation": {"uri": "https://acme.test/"},
                        "region": {"startLine": 1}
                    }}],
                    "partialFingerprints": {"talonWebV1": "abcd1234abcd1234"}
                }]
            }]
        })
        .to_string()
    }

    #[test]
    fn sarif_results_lift_with_rule_titles_and_scores() {
        let records = parse_sarif_findings(&talon_sarif()).unwrap();
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert_eq!(r.fingerprint, "abcd1234abcd1234");
        assert_eq!(r.category, "SS-WEB-HDR-001");
        assert_eq!(r.title, "Security header missing");
        assert_eq!(r.severity, "medium");
        assert_eq!(r.tool, "talon-scan");
        assert_eq!(r.file, "https://acme.test/");
        assert_eq!(r.line, Some(1));
        assert_eq!(r.cvss_score, Some(7.5));
        assert_eq!(r.description, "x-frame-options header is missing");
    }

    #[test]
    fn sarif_results_without_fingerprints_derive_a_stable_one() {
        let mut doc: Value = serde_json::from_str(&talon_sarif()).unwrap();
        doc["runs"][0]["results"][0]
            .as_object_mut()
            .unwrap()
            .remove("partialFingerprints");
        let text = doc.to_string();
        let first = parse_sarif_findings(&text).unwrap().remove(0).fingerprint;
        let second = parse_sarif_findings(&text).unwrap().remove(0).fingerprint;
        assert_eq!(
            first, second,
            "the same result derives the same fingerprint"
        );
        assert_eq!(first.len(), 32);
    }

    #[test]
    fn sarif_levels_map_into_the_severity_vocabulary() {
        for (level, want) in [
            ("error", "high"),
            ("warning", "medium"),
            ("note", "low"),
            ("none", "info"),
        ] {
            let doc = serde_json::json!({
                "runs": [{"results": [{"ruleId": "R", "level": level, "message": {"text": "m"}}]}]
            });
            let r = sarif_doc_to_findings(&doc).unwrap().remove(0);
            assert_eq!(r.severity, want, "level {level}");
        }
    }

    #[test]
    fn scan_jsonl_lines_lift_with_derived_fingerprints() {
        let line = r#"{"rule":"ssh-private-key-exfil","severity":"critical","advisory":"Move the key out of the tree","title":"Private key committed","url":"https://acme.test/repo","source":"body","file":"deploy/id_rsa","evidence":"BEGIN OPENSSH PRIVATE KEY","reference":"docs/rules","cwe":"CWE-321"}"#;
        let records = parse_scan_jsonl_findings(line).unwrap();
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert_eq!(r.category, "ssh-private-key-exfil");
        assert_eq!(r.severity, "critical");
        assert_eq!(r.description, "BEGIN OPENSSH PRIVATE KEY");
        assert_eq!(r.file, "deploy/id_rsa");
        assert_eq!(r.title, "Private key committed");
        assert!(!r.fingerprint.is_empty());
        // The same line re-read derives the same fingerprint.
        let again = parse_scan_jsonl_findings(line).unwrap().remove(0);
        assert_eq!(again.fingerprint, r.fingerprint);
    }

    #[test]
    fn caretaker_shaped_records_lift_through_the_aliases() {
        let v = serde_json::json!({
            "fingerprint": "caretaker-fp-1",
            "path": "src/lib.rs",
            "start_line": 42,
            "severity": "high",
            "category": "unwrap-in-prod",
            "title": "unwrap in production path",
            "explanation": "A panic on malformed input",
        });
        let r = parse_findings_payload(&v).unwrap().remove(0);
        assert_eq!(r.fingerprint, "caretaker-fp-1");
        assert_eq!(r.file, "src/lib.rs");
        assert_eq!(r.line, Some(42));
        assert_eq!(r.severity, "high");
        assert_eq!(r.description, "A panic on malformed input");
    }

    #[test]
    fn a_report_document_with_a_findings_list_lifts_each_entry() {
        let v = serde_json::json!({
            "schema": "talon.web.report/1",
            "summary": {"findings": 2},
            "findings": [
                {"rule": "r1", "severity": "low", "evidence": "a"},
                {"rule": "r2", "severity": "medium", "evidence": "b"}
            ]
        });
        let records = parse_findings_payload(&v).unwrap();
        assert_eq!(records.len(), 2);
        assert_ne!(records[0].fingerprint, records[1].fingerprint);
    }

    #[test]
    fn records_outside_the_vocabulary_are_refused_by_name() {
        let bad = serde_json::json!({"fingerprint": "fp", "severity": "moderate"});
        let err = parse_findings_payload(&bad).unwrap_err();
        assert!(
            err.to_string().contains("severity"),
            "the error names the field: {err}"
        );
    }

    fn finding_record(fingerprint: &str, severity: &str) -> FindingRecord {
        FindingRecord {
            fingerprint: fingerprint.to_string(),
            severity: severity.to_string(),
            title: format!("Finding {fingerprint}"),
            ..Default::default()
        }
    }

    fn provenance<'a>(raw: &'a str) -> FindingProvenance<'a> {
        FindingProvenance {
            upload_id: "upload-1",
            source_label: "talon-scan",
            repository: "acme/widgets",
            raw,
            verified: false,
            received_at: "2026-12-26T00:00:00Z",
        }
    }

    #[test]
    fn findings_ontology_declares_the_finding_type_and_variant_edge() {
        let o = findings_ontology();
        let types: Vec<&str> = o
            .object_types
            .iter()
            .map(|t| t.object_type_id.as_str())
            .collect();
        assert!(types.contains(&FINDING_TYPE_ID));
        assert_eq!(o.link_types.len(), 1);
        assert_eq!(o.link_types[0].link_type_id, FINDING_VARIANT_OF);
        let props: Vec<&str> = o.object_types[0]
            .property_types
            .iter()
            .map(|p| p.property_type_id.as_str())
            .collect();
        for name in ["fingerprint", "severity", "triage_expires_at", "cvss_score"] {
            assert!(props.contains(&name), "property {name} is declared");
        }
    }

    #[test]
    fn a_finding_lands_with_its_provenance_triple() {
        let mut store = OntologyStore::with_ontology_defaults();
        let record = finding_record("fp-1", "high");
        let raw = serde_json::to_string(&record).unwrap();
        let landed =
            load_finding_instances(&mut store, "acme", &record, &provenance(&raw)).unwrap();
        assert!(landed.created);
        assert_eq!(landed.rows, 4);

        let entity: Entity = store
            .get_row("entity", &landed.entity_id)
            .expect("finding entity materialised");
        assert_eq!(entity.schema_id, FINDING_TYPE_ID);
        assert_eq!(
            entity.property("severity").and_then(|v| match v {
                PropertyValue::Enum(s) => Some(s.as_str()),
                _ => None,
            }),
            Some("high")
        );
        assert!(store
            .get_row::<Episode>("episode", "ep:acme:upload-1:fp-1")
            .is_some());
        assert!(store
            .get_row::<DataSource>("data_source", "ds:acme:upload-1")
            .is_some());
        assert!(store
            .get_row::<Extraction>("extraction", "ex:acme:upload-1:fp-1")
            .is_some());

        // The provenance walk: episode → source_of → finding entity.
        let edges = store.relationships_from("ep:acme:upload-1:fp-1");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].relationship_type, SOURCE_OF);
        assert_eq!(edges[0].to_entity_id, landed.entity_id);
    }

    #[test]
    fn the_same_fingerprint_lands_once_and_updates() {
        let mut store = OntologyStore::with_ontology_defaults();
        let scope = "acme";
        let record = finding_record("fp-1", "high");
        let raw = serde_json::to_string(&record).unwrap();
        let first = load_finding_instances(&mut store, scope, &record, &provenance(&raw)).unwrap();
        let second = load_finding_instances(&mut store, scope, &record, &provenance(&raw)).unwrap();
        assert!(first.created);
        assert!(!second.created, "the re-ingest updates, never duplicates");
        assert_eq!(first.entity_id, second.entity_id);
        let entity_rows = store
            .rows
            .iter()
            .filter(|((kind, id), _)| kind == "entity" && id.starts_with("acme/finding/"))
            .count();
        assert_eq!(entity_rows, 1);

        // A changed record on the same fingerprint replaces the properties (the set face).
        let mut updated = record.clone();
        updated.severity = "critical".into();
        let raw2 = serde_json::to_string(&updated).unwrap();
        let third =
            load_finding_instances(&mut store, scope, &updated, &provenance(&raw2)).unwrap();
        assert!(!third.created);
        let entity: Entity = store.get_row("entity", &third.entity_id).unwrap();
        assert_eq!(
            entity.property("severity").and_then(|v| match v {
                PropertyValue::Enum(s) => Some(s.as_str()),
                _ => None,
            }),
            Some("critical")
        );
    }

    #[test]
    fn the_same_fingerprint_in_another_scope_lands_separately() {
        let mut store = OntologyStore::with_ontology_defaults();
        let record = finding_record("fp-1", "high");
        let raw = serde_json::to_string(&record).unwrap();
        let a = load_finding_instances(&mut store, "acme", &record, &provenance(&raw)).unwrap();
        let b = load_finding_instances(&mut store, "other", &record, &provenance(&raw)).unwrap();
        assert_ne!(a.entity_id, b.entity_id);
        assert!(b.created);
    }

    #[test]
    fn variant_edges_link_existing_variants_only() {
        let mut store = OntologyStore::with_ontology_defaults();
        let scope = "acme";

        // The variant is ingested before its base exists: a forward reference stays on the
        // fingerprint list, no edge yet.
        let mut variant = finding_record("fp-var", "medium");
        variant.variants = vec!["fp-base".into(), "fp-ghost".into()];
        let variant_raw = serde_json::to_string(&variant).unwrap();
        let variant_landed =
            load_finding_instances(&mut store, scope, &variant, &provenance(&variant_raw)).unwrap();
        assert!(store
            .relationships_from(&variant_landed.entity_id)
            .is_empty());

        // The base lands...
        let base = finding_record("fp-base", "medium");
        let base_raw = serde_json::to_string(&base).unwrap();
        let base_landed =
            load_finding_instances(&mut store, scope, &base, &provenance(&base_raw)).unwrap();
        // ...and the variant's re-ingest links them; `fp-ghost` was never ingested, so the
        // edge is exactly the one.
        let again =
            load_finding_instances(&mut store, scope, &variant, &provenance(&variant_raw)).unwrap();
        let edges = store.relationships_from(&again.entity_id);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].relationship_type, FINDING_VARIANT_OF);
        assert_eq!(edges[0].to_entity_id, base_landed.entity_id);
        assert!(store.relationships_from(&base_landed.entity_id).is_empty());
    }

    #[test]
    fn provenance_survives_a_seal_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = OntologyStore::with_ontology_defaults();
        let record = finding_record("fp-1", "high");
        let raw = serde_json::to_string(&record).unwrap();
        let landed =
            load_finding_instances(&mut store, "acme", &record, &provenance(&raw)).unwrap();
        crate::seal_to_dir(&store, dir.path()).expect("seal");

        let reloaded = crate::load_from_dir(64 * 1024, 256 * 1024, 1024 * 1024, dir.path())
            .expect("reload")
            .expect("store present");
        let entity: Entity = reloaded
            .get_row("entity", &landed.entity_id)
            .expect("finding entity rehydrated");
        assert_eq!(
            entity
                .property("fingerprint")
                .and_then(PropertyValue::as_string),
            Some("fp-1")
        );
        let episode: Episode = reloaded
            .get_row("episode", "ep:acme:upload-1:fp-1")
            .expect("episode rehydrated");
        assert!(!episode.verified);
        assert_eq!(episode.source_id, "ds:acme:upload-1");
        let edges = reloaded.relationships_from("ep:acme:upload-1:fp-1");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].relationship_type, SOURCE_OF);
    }
}
