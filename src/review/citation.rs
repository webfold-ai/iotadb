//! The citation gate: every reference authenticated, or the build does not happen.
//!
//! A reference in a systematic review is a claim that a piece of evidence exists and says
//! something. Three things break that claim, and all three are checked here:
//!
//! | what | what the gate does |
//! |---|---|
//! | the reference cannot be verified | **rejects the build** |
//! | the reference is retracted | **rejects the build** |
//! | the reference post-dates the protocol's search cutoff | **rejects the build** |
//!
//! Every one of those is a *rejection*, never a warning. A build that warns about a fabricated
//! DOI and then publishes the manuscript anyway has published the fabrication; the only safe
//! behaviour is to not produce the artifact. That is why the gate returns an error rather than a
//! report with a rejection list: the caller cannot accidentally ignore it.
//!
//! ## Where the answers come from
//!
//! [`ReferenceResolver`] is the port. Authentication against **Semantic Scholar** is the shipped
//! implementation ([`SemanticScholarResolver`], behind the `citations` feature): it resolves the
//! DOI to a paper and reads its title, year and external identifiers.
//!
//! Retraction is a **separate port** ([`RetractionCheck`]) because Semantic Scholar's paper
//! endpoint does not carry a retraction flag — a resolver that answered "not retracted" for
//! everything would be making the claim up, and the gate would inherit the lie. The shipped
//! implementation reads Crossref's `relation` links, which do carry it
//! ([`CrossrefRetractionCheck`]). **An unreachable retraction source is a failure, not a pass**:
//! `UnknownRetractions` is the default and it refuses, so a deployment that has not wired a
//! retraction source rejects every reference rather than waving them through.
//!
//! The tests never touch the network: the gate is exercised through the port, with a scripted
//! resolver. That is deliberate — a gate whose correctness depends on a live third party cannot
//! be a gate.

use crate::review::schema::{Protocol, Reference};
use crate::review::ReviewStore;

/// What a resolver established about a DOI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedReference {
    /// The DOI, normalised.
    pub doi: String,
    /// The title the resolver holds.
    pub title: String,
    /// The publication year.
    pub year: u32,
    /// Whether the work is retracted.
    pub retracted: bool,
}

/// Why a reference could not be verified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveError {
    /// The resolver has no record of this DOI.
    NotFound,
    /// The resolver could not be reached, or answered something unusable.
    Unreachable(String),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResolveError::NotFound => write!(f, "not found"),
            ResolveError::Unreachable(why) => write!(f, "unreachable: {why}"),
        }
    }
}

impl std::error::Error for ResolveError {}

/// The port the gate authenticates references through.
pub trait ReferenceResolver {
    /// Resolve one DOI.
    ///
    /// An error is a **failure to verify**, never a pass: the gate turns it into a rejection.
    fn resolve(&self, doi: &str) -> Result<VerifiedReference, ResolveError>;
}

/// The port that answers "is this work retracted?".
pub trait RetractionCheck {
    /// Whether the DOI's work is retracted.
    ///
    /// An error means "not established", which the gate treats as a rejection.
    fn is_retracted(&self, doi: &str) -> Result<bool, ResolveError>;
}

/// The retraction port's default: it establishes nothing, so every reference is rejected.
///
/// This is the fail-closed default on purpose. A gate wired without a retraction source must
/// stop the build, not wave the references through on the assumption that they are fine.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnknownRetractions;

impl RetractionCheck for UnknownRetractions {
    fn is_retracted(&self, doi: &str) -> Result<bool, ResolveError> {
        Err(ResolveError::Unreachable(format!(
            "no retraction source is configured: {doi} cannot be cleared"
        )))
    }
}

/// Why a reference was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rejection {
    /// The reference could not be verified against the resolver.
    Unverifiable {
        /// The citation key.
        key: String,
        /// The DOI that failed.
        doi: String,
        /// Why it failed.
        reason: String,
    },
    /// The work is retracted.
    Retracted {
        /// The citation key.
        key: String,
        /// The DOI of the retracted work.
        doi: String,
    },
    /// The work post-dates the protocol's search cutoff.
    PostCutoff {
        /// The citation key.
        key: String,
        /// The DOI.
        doi: String,
        /// The publication year.
        year: u32,
        /// The cutoff year.
        cutoff: u32,
    },
    /// The reference carries no DOI, so there is nothing to authenticate.
    MissingDoi {
        /// The citation key.
        key: String,
    },
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Rejection::Unverifiable { key, doi, reason } => {
                write!(f, "{key} ({doi}): unverifiable — {reason}")
            }
            Rejection::Retracted { key, doi } => write!(f, "{key} ({doi}): retracted"),
            Rejection::PostCutoff {
                key,
                doi,
                year,
                cutoff,
            } => {
                write!(
                    f,
                    "{key} ({doi}): published {year}, after the search cutoff {cutoff}"
                )
            }
            Rejection::MissingDoi { key } => write!(f, "{key}: no DOI to authenticate"),
        }
    }
}

/// The gate's report — returned only when every reference passed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateReport {
    /// How many references were checked.
    pub checked: usize,
    /// The citation keys that passed.
    pub accepted: Vec<String>,
}

/// Why the gate refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateError {
    /// The gate has no cutoff to check against, or the cutoff is unparseable.
    NoCutoff {
        /// The protocol's identifier.
        protocol: String,
        /// The cutoff as recorded.
        cutoff: String,
    },
    /// The protocol is not locked.
    Protocol(crate::review::protocol::ProtocolError),
    /// References were rejected. The build stops here.
    Rejected {
        /// Every rejection, in the order the references were checked.
        rejections: Vec<Rejection>,
    },
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GateError::NoCutoff { protocol, cutoff } => {
                write!(f, "protocol {protocol} has no usable search cutoff ({cutoff:?}): the gate cannot run")
            }
            GateError::Protocol(e) => write!(f, "{e}"),
            GateError::Rejected { rejections } => {
                write!(
                    f,
                    "{} reference(s) failed the citation gate:",
                    rejections.len()
                )?;
                for rejection in rejections {
                    write!(f, "\n  - {rejection}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for GateError {}

/// Normalise a DOI: lower case, no resolver prefix, no `doi:` scheme.
#[must_use]
pub fn normalize_doi(doi: &str) -> String {
    let trimmed = doi.trim();
    let stripped = trimmed
        .strip_prefix("https://doi.org/")
        .or_else(|| trimmed.strip_prefix("http://doi.org/"))
        .or_else(|| trimmed.strip_prefix("https://dx.doi.org/"))
        .or_else(|| trimmed.strip_prefix("doi:"))
        .unwrap_or(trimmed);
    stripped.trim().to_lowercase()
}

/// Authenticate every reference in the review, or refuse.
///
/// The protocol supplies the cutoff and must be locked: a cutoff that can move after the
/// literature was searched is not a cutoff. The resolver authenticates each reference; the
/// retraction check clears each one. **Any** failure is a rejection, and any rejection is an
/// error: the caller cannot proceed.
pub fn gate(
    store: &ReviewStore,
    resolver: &dyn ReferenceResolver,
    retractions: &dyn RetractionCheck,
    protocol: &Protocol,
) -> Result<GateReport, GateError> {
    crate::review::protocol::verify_protocol(protocol).map_err(GateError::Protocol)?;
    let Some(cutoff) = protocol.cutoff_year() else {
        return Err(GateError::NoCutoff {
            protocol: protocol.id.clone(),
            cutoff: protocol.search_cutoff.clone(),
        });
    };

    let mut accepted = Vec::new();
    let mut rejections = Vec::new();
    let references: Vec<Reference> = store.references.iter().map(|(_, r)| r.clone()).collect();
    for reference in &references {
        let doi = normalize_doi(&reference.doi);
        if doi.is_empty() {
            rejections.push(Rejection::MissingDoi {
                key: reference.key.clone(),
            });
            continue;
        }
        let verified = match resolver.resolve(&doi) {
            Ok(verified) => verified,
            Err(e) => {
                rejections.push(Rejection::Unverifiable {
                    key: reference.key.clone(),
                    doi,
                    reason: e.to_string(),
                });
                continue;
            }
        };
        if verified.retracted {
            rejections.push(Rejection::Retracted {
                key: reference.key.clone(),
                doi,
            });
            continue;
        }
        // The retraction check is a separate question from "does this DOI resolve", and it is
        // asked anyway: a resolver that answers "not retracted" for everything would otherwise
        // pass the gate by saying nothing useful.
        match retractions.is_retracted(&doi) {
            Ok(true) => {
                rejections.push(Rejection::Retracted {
                    key: reference.key.clone(),
                    doi,
                });
                continue;
            }
            Ok(false) => {}
            Err(e) => {
                rejections.push(Rejection::Unverifiable {
                    key: reference.key.clone(),
                    doi,
                    reason: e.to_string(),
                });
                continue;
            }
        }
        if verified.year > cutoff {
            rejections.push(Rejection::PostCutoff {
                key: reference.key.clone(),
                doi,
                year: verified.year,
                cutoff,
            });
            continue;
        }
        accepted.push(reference.key.clone());
    }

    if rejections.is_empty() {
        Ok(GateReport {
            checked: references.len(),
            accepted,
        })
    } else {
        Err(GateError::Rejected { rejections })
    }
}

/// A resolver that cannot resolve anything.
///
/// The default when the `citations` feature is off: the gate then rejects every reference,
/// which is the fail-closed behaviour, not a pass.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnavailableResolver;

impl ReferenceResolver for UnavailableResolver {
    fn resolve(&self, doi: &str) -> Result<VerifiedReference, ResolveError> {
        Err(ResolveError::Unreachable(format!(
            "no resolver is configured: {doi} cannot be authenticated"
        )))
    }
}

/// A resolver that answers from a script — for tests, and for a review whose references have
/// already been authenticated offline.
#[derive(Clone, Debug, Default)]
pub struct ScriptedResolver {
    /// The answers, by normalised DOI.
    pub known: std::collections::BTreeMap<String, VerifiedReference>,
    /// The DOIs that must fail to resolve.
    pub unknown: Vec<String>,
}

impl ReferenceResolver for ScriptedResolver {
    fn resolve(&self, doi: &str) -> Result<VerifiedReference, ResolveError> {
        let key = normalize_doi(doi);
        if self.unknown.iter().any(|d| normalize_doi(d) == key) {
            return Err(ResolveError::NotFound);
        }
        self.known.get(&key).cloned().ok_or(ResolveError::NotFound)
    }
}

/// A retraction check that answers from a script.
#[derive(Clone, Debug, Default)]
pub struct ScriptedRetractions {
    /// The retracted DOIs.
    pub retracted: Vec<String>,
}

impl RetractionCheck for ScriptedRetractions {
    fn is_retracted(&self, doi: &str) -> Result<bool, ResolveError> {
        let key = normalize_doi(doi);
        Ok(self.retracted.iter().any(|d| normalize_doi(d) == key))
    }
}

// ── the shipped clients ─────────────────────────────────────────────────────

/// The Semantic Scholar client: `GET /graph/v1/paper/DOI:{doi}`.
///
/// The request asks for `title,year,externalIds` — the fields the gate needs and no more.
/// The response's DOI is compared against the one asked for: a resolver that answers with a
/// different work is a failure to verify, not a near miss.
///
/// The client is **blocking**, because the gate is: a build gate that has to be awaited inside
/// a test is a build gate that gets skipped. The blocking client is created through its builder
/// so a TLS backend that will not initialise is an *error the resolver reports*, not a panic in
/// a constructor.
#[cfg(feature = "citations")]
pub struct SemanticScholarResolver {
    /// The HTTP client, absent when the TLS backend would not initialise.
    client: Option<reqwest::blocking::Client>,
    /// Why the client is absent.
    client_error: Option<String>,
    /// The API base URL.
    base: String,
}

#[cfg(feature = "citations")]
impl SemanticScholarResolver {
    /// A resolver against the public Graph API.
    #[must_use]
    pub fn new() -> Self {
        Self::with_base("https://api.semanticscholar.org/graph/v1")
    }

    /// A resolver against a different base URL — a mirror, or a test server.
    #[must_use]
    pub fn with_base(base: impl Into<String>) -> Self {
        let (client, client_error) = match reqwest::blocking::Client::builder().build() {
            Ok(client) => (Some(client), None),
            Err(e) => (None, Some(e.to_string())),
        };
        SemanticScholarResolver {
            client,
            client_error,
            base: base.into(),
        }
    }
}

#[cfg(feature = "citations")]
impl Default for SemanticScholarResolver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "citations")]
impl ReferenceResolver for SemanticScholarResolver {
    fn resolve(&self, doi: &str) -> Result<VerifiedReference, ResolveError> {
        let url = format!(
            "{}/paper/DOI:{}?fields=title,year,externalIds",
            self.base, doi
        );
        let client = self.client.as_ref().ok_or_else(|| {
            ResolveError::Unreachable(
                self.client_error
                    .clone()
                    .unwrap_or_else(|| "no HTTP client".into()),
            )
        })?;
        let response = client
            .get(&url)
            .send()
            .map_err(|e| ResolveError::Unreachable(e.to_string()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ResolveError::NotFound);
        }
        let body: serde_json::Value = response
            .json()
            .map_err(|e| ResolveError::Unreachable(format!("unreadable response: {e}")))?;
        let title = body.get("title").and_then(|v| v.as_str()).ok_or_else(|| {
            ResolveError::Unreachable("the response carried no title".to_string())
        })?;
        let year = body
            .get("year")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| ResolveError::Unreachable("the response carried no year".to_string()))?;
        let answered_doi = body
            .get("externalIds")
            .and_then(|v| v.get("DOI"))
            .and_then(|v| v.as_str())
            .map(normalize_doi);
        if let Some(answered) = answered_doi {
            if answered != normalize_doi(doi) {
                return Err(ResolveError::Unreachable(format!(
                    "the resolver answered with {answered}, not {doi}"
                )));
            }
        }
        Ok(VerifiedReference {
            doi: normalize_doi(doi),
            title: title.to_string(),
            year: u32::try_from(year).unwrap_or(0),
            // Semantic Scholar's paper endpoint carries no retraction flag; retraction is
            // established by the separate `RetractionCheck` port.
            retracted: false,
        })
    }
}

/// The Crossref retraction check: `GET /api.crossref.org/works/{doi}`.
///
/// Crossref records a retraction in the work's `relation` — an `is-retracted-by` link, or an
/// `update-to` entry whose `type` is `retraction`. Both are read; either one marks the work
/// retracted.
#[cfg(feature = "citations")]
pub struct CrossrefRetractionCheck {
    /// The HTTP client, absent when the TLS backend would not initialise.
    client: Option<reqwest::blocking::Client>,
    /// Why the client is absent.
    client_error: Option<String>,
    /// The API base URL.
    base: String,
}

#[cfg(feature = "citations")]
impl CrossrefRetractionCheck {
    /// A check against the public Crossref API.
    #[must_use]
    pub fn new() -> Self {
        Self::with_base("https://api.crossref.org")
    }

    /// A check against a different base URL — a mirror, or a test server.
    #[must_use]
    pub fn with_base(base: impl Into<String>) -> Self {
        let (client, client_error) = match reqwest::blocking::Client::builder().build() {
            Ok(client) => (Some(client), None),
            Err(e) => (None, Some(e.to_string())),
        };
        CrossrefRetractionCheck {
            client,
            client_error,
            base: base.into(),
        }
    }
}

#[cfg(feature = "citations")]
impl Default for CrossrefRetractionCheck {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "citations")]
impl RetractionCheck for CrossrefRetractionCheck {
    fn is_retracted(&self, doi: &str) -> Result<bool, ResolveError> {
        let url = format!("{}/works/{doi}", self.base);
        let client = self.client.as_ref().ok_or_else(|| {
            ResolveError::Unreachable(
                self.client_error
                    .clone()
                    .unwrap_or_else(|| "no HTTP client".to_string()),
            )
        })?;
        let response = client
            .get(&url)
            .send()
            .map_err(|e| ResolveError::Unreachable(e.to_string()))?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            // Crossref does not hold the work at all: it cannot be retracted either, but the
            // resolver port is the one that says whether the work exists.
            return Ok(false);
        }
        let body: serde_json::Value = response
            .json()
            .map_err(|e| ResolveError::Unreachable(format!("unreadable response: {e}")))?;
        let relation = body.get("message").and_then(|m| m.get("relation"));
        let Some(relation) = relation else {
            return Ok(false);
        };
        let retracted_by = relation
            .get("is-retracted-by")
            .and_then(|v| v.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false);
        let update_to = relation
            .get("update-to")
            .and_then(|v| v.as_array())
            .map(|entries| {
                entries
                    .iter()
                    .any(|e| e.get("type").and_then(|t| t.as_str()) == Some("retraction"))
            })
            .unwrap_or(false);
        Ok(retracted_by || update_to)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::schema::Protocol;

    fn store_with_reference(key: &str, doi: &str) -> ReviewStore {
        let mut store = ReviewStore::new();
        store
            .register_protocol(Protocol::new("demo", "q", "2024-06-30"))
            .unwrap();
        store.lock(1).unwrap();
        store
            .add_reference(Reference {
                key: key.into(),
                doi: doi.into(),
                title: "a work".into(),
                year: 2020,
                evidence: vec![],
            })
            .unwrap();
        store
    }

    fn protocol(store: &ReviewStore) -> Protocol {
        store.active_protocol().cloned().unwrap()
    }

    fn resolver_with(doi: &str, year: u32) -> ScriptedResolver {
        let mut resolver = ScriptedResolver::default();
        resolver.known.insert(
            normalize_doi(doi),
            VerifiedReference {
                doi: normalize_doi(doi),
                title: "a work".into(),
                year,
                retracted: false,
            },
        );
        resolver
    }

    #[test]
    fn an_unverifiable_doi_fails_the_build() {
        let store = store_with_reference("smith2020", "10.1000/does-not-exist");
        let resolver = ScriptedResolver::default();
        let retractions = ScriptedRetractions::default();
        let error = gate(&store, &resolver, &retractions, &protocol(&store)).unwrap_err();
        match error {
            GateError::Rejected { rejections } => {
                assert_eq!(rejections.len(), 1);
                assert!(
                    matches!(&rejections[0], Rejection::Unverifiable { key, .. } if key == "smith2020")
                );
            }
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    #[test]
    fn a_retracted_reference_fails_the_build() {
        let store = store_with_reference("smith2020", "10.1000/real");
        let resolver = resolver_with("10.1000/real", 2020);
        let mut retractions = ScriptedRetractions::default();
        retractions.retracted.push("10.1000/real".into());
        let error = gate(&store, &resolver, &retractions, &protocol(&store)).unwrap_err();
        assert!(matches!(error, GateError::Rejected { .. }));
    }

    #[test]
    fn a_post_cutoff_reference_fails_the_build() {
        let store = store_with_reference("late2025", "10.1000/late");
        let resolver = resolver_with("10.1000/late", 2025);
        let retractions = ScriptedRetractions::default();
        let error = gate(&store, &resolver, &retractions, &protocol(&store)).unwrap_err();
        match error {
            GateError::Rejected { rejections } => {
                assert!(matches!(
                    &rejections[0],
                    Rejection::PostCutoff {
                        year: 2025,
                        cutoff: 2024,
                        ..
                    }
                ));
            }
            other => panic!("expected a post-cutoff rejection, got {other:?}"),
        }
    }

    #[test]
    fn a_reference_with_no_doi_fails_the_build() {
        let store = store_with_reference("anonymous", "");
        let resolver = ScriptedResolver::default();
        let retractions = ScriptedRetractions::default();
        let error = gate(&store, &resolver, &retractions, &protocol(&store)).unwrap_err();
        assert!(
            matches!(error, GateError::Rejected { rejections } if matches!(rejections[0], Rejection::MissingDoi { .. }))
        );
    }

    #[test]
    fn an_unreachable_retraction_source_fails_the_build() {
        let store = store_with_reference("smith2020", "10.1000/real");
        let resolver = resolver_with("10.1000/real", 2020);
        let retractions = UnknownRetractions;
        let error = gate(&store, &resolver, &retractions, &protocol(&store)).unwrap_err();
        match error {
            GateError::Rejected { rejections } => {
                assert!(matches!(&rejections[0], Rejection::Unverifiable { .. }));
            }
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    #[test]
    fn a_clean_review_passes_the_gate() {
        let store = store_with_reference("smith2020", "https://doi.org/10.1000/REAL");
        let resolver = resolver_with("10.1000/real", 2020);
        let retractions = ScriptedRetractions::default();
        let report = gate(&store, &resolver, &retractions, &protocol(&store)).unwrap();
        assert_eq!(report.checked, 1);
        assert_eq!(report.accepted, vec!["smith2020".to_string()]);
    }

    #[test]
    fn a_gate_with_no_usable_cutoff_refuses_to_run() {
        let mut store = ReviewStore::new();
        store
            .register_protocol(Protocol::new("demo", "q", "not-a-date"))
            .unwrap();
        store.lock(1).unwrap();
        let protocol = store.active_protocol().cloned().unwrap();
        let resolver = ScriptedResolver::default();
        let retractions = ScriptedRetractions::default();
        let error = gate(&store, &resolver, &retractions, &protocol).unwrap_err();
        assert!(
            matches!(error, GateError::NoCutoff { .. }),
            "error was {error:?}"
        );
    }

    #[test]
    fn dois_are_normalised_before_they_are_looked_up() {
        assert_eq!(normalize_doi("https://doi.org/10.1000/ABC"), "10.1000/abc");
        assert_eq!(normalize_doi("doi:10.1000/ABC"), "10.1000/abc");
        assert_eq!(normalize_doi("  10.1000/abc "), "10.1000/abc");
    }
}
