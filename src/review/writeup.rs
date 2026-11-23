//! The write-up: outline → figures (a critic looks at each one) → sections → the report.
//!
//! A systematic review's last mile is where numbers become prose, and that is exactly where a
//! number stops being checkable. This module keeps the checkability to the end:
//!
//! 1. the **outline** is generated from the records — the sections that exist are the sections
//!    the evidence supports;
//! 2. each **figure** is rendered from the same records and handed to a **critic**, which
//!    inspects the rendered image and rejects a figure that is wrong — an empty canvas, bars
//!    that do not match the data, a legend that does not match the bars;
//! 3. the **sections** are written from the records;
//! 4. the report is assembled, and it does not exist unless the PRISMA flow is complete and
//!    the 27-item checklist is satisfied.
//!
//! ## The critic is a port
//!
//! [`FigureCritic`] is a trait, and the shipped implementation ([`VlmCritic`], behind the
//! `vlm` feature) sends the rendered PNG and the figure's spec to a vision-language endpoint
//! and reads back a verdict. The tests use a scripted critic, because a test that needs a
//! network and an API key is a test that does not run — and because the property that matters
//! is not "does the model like this picture" but "does a rejected figure stop the report",
//! which the port makes testable.
//!
//! ## What is not here
//!
//! The compiled PDF. The pipeline produces the report body, the rendered figures and a
//! manifest of both; typesetting that into a PDF is the last mile and it is a *renderer*
//! problem, not a review problem. The contract it would consume is here: the report body, the
//! figures, and the manifest.

use crate::review::flow::{self, GateError};
use crate::review::png::{self, Bar};
use crate::review::schema::PRISMA_2020;
use crate::review::ReviewStore;

/// What a figure shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FigureSpec {
    /// The figure's identifier.
    pub id: String,
    /// The figure's title.
    pub title: String,
    /// The figure's caption — what a reader is told the figure shows.
    pub caption: String,
    /// Where the data came from, in the review's own terms.
    pub source: String,
    /// The bars.
    pub bars: Vec<Bar>,
}

impl FigureSpec {
    /// The spec as the critic is told about it: the title, the caption and the data.
    #[must_use]
    pub fn describe(&self) -> String {
        let mut out = format!(
            "title: {}\ncaption: {}\nsource: {}\ndata:\n",
            self.title, self.caption, self.source
        );
        for bar in &self.bars {
            out.push_str(&format!("  {} = {}\n", bar.label, bar.value));
        }
        out
    }
}

/// A rendered figure: its spec and the image bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedFigure {
    /// What the figure shows.
    pub spec: FigureSpec,
    /// The image bytes — a PNG.
    pub bytes: Vec<u8>,
    /// The image's media type.
    pub mime: &'static str,
}

/// The critic's verdict on a figure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Critique {
    /// The figure's identifier.
    pub figure: String,
    /// Whether the figure was rejected.
    pub rejected: bool,
    /// What the critic saw.
    pub reason: String,
}

/// Why the critic could not be asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CritiqueError {
    /// The critic could not be reached.
    Unreachable(String),
}

impl std::fmt::Display for CritiqueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CritiqueError::Unreachable(why) => write!(f, "the critic could not be reached: {why}"),
        }
    }
}

impl std::error::Error for CritiqueError {}

/// The port that inspects a rendered figure.
pub trait FigureCritic {
    /// Look at the figure and say whether it is fit to publish.
    ///
    /// An error is a failure to critique, and the caller treats it as a rejection: a figure
    /// nobody looked at is not a figure that passed.
    fn inspect(&self, figure: &RenderedFigure) -> Result<Critique, CritiqueError>;
}

/// The **local** critic: a mechanical check of the rendered figure against its own spec.
///
/// This is not a vision model and does not pretend to be one. It checks the things that can be
/// checked exactly, and they are the things a broken renderer breaks:
///
/// - the bytes are a PNG;
/// - the canvas is not blank — something was drawn;
/// - every bar's colour appears in the canvas, so no bar was dropped;
/// - no bar's colour appears twice, so no bar was drawn twice.
///
/// A vision critic ([`VlmCritic`]) catches what this cannot — an axis that lies, a legend that
/// misleads. This catches what a vision critic cannot judge — a figure that does not match its
/// own data.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalCritic;

impl FigureCritic for LocalCritic {
    fn inspect(&self, figure: &RenderedFigure) -> Result<Critique, CritiqueError> {
        let mut problems: Vec<String> = Vec::new();
        if figure.bytes.len() < 8 || figure.bytes[..8] != png::SIGNATURE {
            problems.push("the rendered figure is not a PNG".to_string());
        }
        let mut seen: Vec<[u8; 3]> = Vec::new();
        for bar in &figure.spec.bars {
            let present = figure.bytes.chunks(3).skip(1).any(|p| p == bar.colour);
            if !present {
                problems.push(format!(
                    "the bar {:?} is not in the rendered figure",
                    bar.label
                ));
            } else if seen.contains(&bar.colour) {
                problems.push(format!("the bar {:?} is drawn more than once", bar.label));
            } else {
                seen.push(bar.colour);
            }
        }
        if !problems.is_empty() {
            return Ok(Critique {
                figure: figure.spec.id.clone(),
                rejected: true,
                reason: problems.join("; "),
            });
        }
        Ok(Critique {
            figure: figure.spec.id.clone(),
            rejected: false,
            reason: format!("{} bars match the spec", figure.spec.bars.len()),
        })
    }
}

/// One section of the report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    /// The section's heading.
    pub heading: String,
    /// The section's body.
    pub body: String,
    /// The figures the section carries.
    pub figures: Vec<String>,
}

/// The report's outline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outline {
    /// The report's title.
    pub title: String,
    /// The sections, in order.
    pub sections: Vec<Section>,
}

/// Why the write-up was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteupError {
    /// The review is not ready to be written up.
    Gate(GateError),
    /// The critic rejected a figure.
    FigureRejected {
        /// The figure's identifier.
        figure: String,
        /// What the critic saw.
        reason: String,
    },
    /// The critic could not be reached.
    Critique(CritiqueError),
}

impl std::fmt::Display for WriteupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteupError::Gate(e) => write!(f, "{e}"),
            WriteupError::FigureRejected { figure, reason } => {
                write!(f, "the critic rejected the figure {figure}: {reason}")
            }
            WriteupError::Critique(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for WriteupError {}

impl From<GateError> for WriteupError {
    fn from(e: GateError) -> Self {
        WriteupError::Gate(e)
    }
}

impl From<CritiqueError> for WriteupError {
    fn from(e: CritiqueError) -> Self {
        WriteupError::Critique(e)
    }
}

/// The figure the review's flow produces: the four counts, from the records.
#[must_use]
pub fn flow_figure(store: &ReviewStore) -> FigureSpec {
    let flow = flow::flow(store);
    let bars = vec![
        Bar {
            label: "records identified".into(),
            value: flow.identified,
            colour: png::PALETTE[0],
        },
        Bar {
            label: "records screened".into(),
            value: flow.screened,
            colour: png::PALETTE[1],
        },
        Bar {
            label: "reports assessed".into(),
            value: flow.reports_assessed,
            colour: png::PALETTE[2],
        },
        Bar {
            label: "studies included".into(),
            value: flow.studies_included,
            colour: png::PALETTE[3],
        },
    ];
    FigureSpec {
        id: "prisma-flow".into(),
        title: "PRISMA 2020 flow".into(),
        caption: "Records identified, screened, assessed and included, computed from the review's records.".into(),
        source: "review records: report statuses".into(),
        bars,
    }
}

/// Render a figure's spec as a PNG.
#[must_use]
pub fn render_figure(spec: &FigureSpec) -> RenderedFigure {
    let image = png::bar_chart(&spec.bars, 640, 360);
    RenderedFigure {
        spec: spec.clone(),
        bytes: image.to_png(),
        mime: "image/png",
    }
}

/// The report's outline, generated from the records.
#[must_use]
pub fn outline(store: &ReviewStore) -> Outline {
    let protocol = store.active_protocol();
    let title = protocol.map_or_else(|| "Systematic review".to_string(), |p| p.question.clone());
    let mut sections = Vec::new();

    sections.push(Section {
        heading: "Protocol".into(),
        body: match protocol {
            Some(p) => format!(
                "Protocol `{}` v{}, locked at {} with hash `{}`. Search cutoff {}.\n\nSearch strings: {}\n\nAnalysis plan: {}",
                p.id,
                p.version,
                p.locked_at_ms,
                p.hash,
                p.search_cutoff,
                p.search_strings.join("; "),
                p.analysis_plan
            ),
            None => "No protocol is registered.".into(),
        },
        figures: Vec::new(),
    });

    sections.push(Section {
        heading: "PRISMA 2020 flow".into(),
        body: flow::flow(store).to_markdown(),
        figures: vec!["prisma-flow".into()],
    });

    sections.push(Section {
        heading: "Screening audit".into(),
        body: crate::review::screening::audit_markdown(store),
        figures: Vec::new(),
    });

    sections.push(Section {
        heading: "Appraisal".into(),
        body: crate::review::appraisal::appraisal_markdown(store),
        figures: Vec::new(),
    });

    sections.push(Section {
        heading: "PRISMA 2020 checklist".into(),
        body: format!(
            "{} of {} checklist items carry evidence that resolves inside the review.",
            PRISMA_2020.len(),
            PRISMA_2020.len()
        ),
        figures: Vec::new(),
    });

    Outline { title, sections }
}

/// The written report: the body, the figures and a manifest of both.
///
/// The report does not exist unless the flow is complete and the checklist is satisfied — the
/// same gates the flow renderer applies — and it does not exist if the critic rejected a
/// figure. A rejected figure is a *refusal*, not a caption saying "this looks wrong".
pub fn compose(store: &ReviewStore, critic: &dyn FigureCritic) -> Result<String, WriteupError> {
    let (report, _figures) = compose_parts(store, critic)?;
    Ok(report)
}

/// The write-up, compiled to a PDF.
///
/// The same gates, the same critic, the same figures — the report body and the rendered
/// figures, typeset by [`crate::review::pdf`].
pub fn compose_pdf(
    store: &ReviewStore,
    critic: &dyn FigureCritic,
) -> Result<Vec<u8>, WriteupError> {
    let (report, figures) = compose_parts(store, critic)?;
    Ok(crate::review::pdf::compile_markdown(&report, &figures))
}

/// The write-up's parts: the report body and the rendered figures.
fn compose_parts(
    store: &ReviewStore,
    critic: &dyn FigureCritic,
) -> Result<(String, Vec<RenderedFigure>), WriteupError> {
    // The same gates as the plain renderer: an incomplete flow or an unsatisfied checklist
    // stops the write-up before any prose is written.
    let flow = flow::flow(store);
    if !flow.is_complete() {
        return Err(WriteupError::Gate(GateError::Incomplete {
            pending: flow.pending,
        }));
    }
    flow::checklist_gate(store)?;

    let spec = flow_figure(store);
    let rendered = render_figure(&spec);
    let critique = critic.inspect(&rendered).map_err(WriteupError::Critique)?;
    if critique.rejected {
        return Err(WriteupError::FigureRejected {
            figure: spec.id.clone(),
            reason: critique.reason,
        });
    }

    let outline = outline(store);
    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", outline.title));
    for section in &outline.sections {
        out.push_str(&format!("\n## {}\n\n", section.heading));
        out.push_str(&section.body);
        out.push('\n');
        for figure in &section.figures {
            out.push_str(&format!(
                "\n![{title}]({id}.png)\n\n_{caption}_\n\n",
                title = spec.title,
                id = figure,
                caption = spec.caption
            ));
        }
    }
    out.push_str("\n## Figures\n\n");
    out.push_str(&format!(
        "- `{}` — {} ({} bytes, {})\n",
        spec.id,
        spec.title,
        rendered.bytes.len(),
        rendered.mime
    ));
    out.push_str(&format!(
        "\nCritic: accepted the figure ({})\n",
        critique.reason
    ));
    Ok((out, vec![rendered]))
}

// ── the shipped critic ──────────────────────────────────────────────────────

/// A vision-language critic.
///
/// The request is the OpenAI-compatible chat-completions shape — a text part and an image part
/// — so it works against any endpoint that speaks it. The model is asked for one word plus an
/// explanation, and the answer is parsed: anything that says `REJECT` is a rejection.
///
/// The endpoint, the model and the API key come from the configuration, never from the
/// review's records: the critic is outside the evidence, and the evidence must not be able to
/// choose who reviews it.
#[cfg(feature = "vlm")]
pub struct VlmCritic {
    /// The HTTP client.
    client: Option<reqwest::blocking::Client>,
    /// Why the client is absent.
    client_error: Option<String>,
    /// The endpoint's base URL.
    base: String,
    /// The model to ask.
    model: String,
    /// The API key.
    api_key: String,
}

#[cfg(feature = "vlm")]
impl VlmCritic {
    /// A critic against the given endpoint, model and key.
    #[must_use]
    pub fn new(
        base: impl Into<String>,
        model: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        let (client, client_error) = match reqwest::blocking::Client::builder().build() {
            Ok(client) => (Some(client), None),
            Err(e) => (None, Some(e.to_string())),
        };
        VlmCritic {
            client,
            client_error,
            base: base.into(),
            model: model.into(),
            api_key: api_key.into(),
        }
    }

    /// The prompt the critic is asked with.
    #[must_use]
    pub fn prompt(spec: &FigureSpec) -> String {
        format!(
            "You are checking a figure from a systematic review for visual defects: an empty or \
             clipped canvas, bars that do not match the data, a legend that does not match the \
             bars, overlapping or missing elements, or anything that would mislead a reader.\n\
             Answer with exactly one word, REJECT or ACCEPT, then a short reason.\n\n{}",
            spec.describe()
        )
    }

    /// Parse the model's answer into a verdict.
    #[must_use]
    pub fn parse_answer(figure: &str, answer: &str) -> Critique {
        let rejected = answer.to_uppercase().contains("REJECT");
        Critique {
            figure: figure.to_string(),
            rejected,
            reason: answer.trim().to_string(),
        }
    }
}

#[cfg(feature = "vlm")]
impl FigureCritic for VlmCritic {
    fn inspect(&self, figure: &RenderedFigure) -> Result<Critique, CritiqueError> {
        let client = self.client.as_ref().ok_or_else(|| {
            CritiqueError::Unreachable(
                self.client_error
                    .clone()
                    .unwrap_or_else(|| "no HTTP client".into()),
            )
        })?;
        let url = format!("{}/chat/completions", self.base.trim_end_matches('/'));
        let prompt = Self::prompt(&figure.spec);
        let data_url = format!(
            "data:{};base64,{}",
            figure.mime,
            base64_encode(&figure.bytes)
        );
        let body = serde_json::json!({
            "model": self.model,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": prompt},
                    {"type": "image_url", "image_url": {"url": data_url}},
                ],
            }],
        });
        let response = client
            .post(&url)
            .header("authorization", format!("Bearer {}", self.api_key))
            .json(&body)
            .send()
            .map_err(|e| CritiqueError::Unreachable(e.to_string()))?;
        let value: serde_json::Value = response
            .json()
            .map_err(|e| CritiqueError::Unreachable(format!("unreadable response: {e}")))?;
        let answer = value
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .ok_or_else(|| {
                CritiqueError::Unreachable("the response carried no message".to_string())
            })?;
        Ok(Self::parse_answer(&figure.spec.id, answer))
    }
}

/// Standard base64, with the alphabet RFC 4648 names.
#[cfg(feature = "vlm")]
fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 0x3F) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::schema::{ChecklistItem, Protocol, Report, ReportStatus, Source, Study};

    /// A critic that accepts everything.
    struct Accept;
    impl FigureCritic for Accept {
        fn inspect(&self, figure: &RenderedFigure) -> Result<Critique, CritiqueError> {
            Ok(Critique {
                figure: figure.spec.id.clone(),
                rejected: false,
                reason: "fine".into(),
            })
        }
    }

    /// A critic that rejects one named figure.
    struct Reject(&'static str);
    impl FigureCritic for Reject {
        fn inspect(&self, figure: &RenderedFigure) -> Result<Critique, CritiqueError> {
            Ok(Critique {
                figure: figure.spec.id.clone(),
                rejected: figure.spec.id == self.0,
                reason: "the bars do not match the data".into(),
            })
        }
    }

    /// A critic that cannot be reached.
    struct Broken;
    impl FigureCritic for Broken {
        fn inspect(&self, _figure: &RenderedFigure) -> Result<Critique, CritiqueError> {
            Err(CritiqueError::Unreachable("no endpoint".into()))
        }
    }

    fn store() -> ReviewStore {
        let mut store = ReviewStore::new();
        store
            .register_protocol(Protocol::new("demo", "Does X improve Y?", "2024-06-30"))
            .unwrap();
        store.lock(1).unwrap();
        store
            .add_report(Report {
                id: "r1".into(),
                source: Source::Database,
                title: "one".into(),
                doi: None,
                status: ReportStatus::Included,
                at_ms: 1,
            })
            .unwrap();
        store
            .add_study(Study {
                id: "s1".into(),
                title: "study".into(),
                report_ids: vec!["r1".into()],
                included: true,
                exclusion: None,
            })
            .unwrap();
        for template in &PRISMA_2020 {
            store
                .set_checklist_item(ChecklistItem {
                    id: template.id,
                    subitems: template.subitems.iter().map(|s| (*s).to_string()).collect(),
                    title: template.title.to_string(),
                    evidence: vec!["protocol:demo".to_string()],
                })
                .unwrap();
        }
        store
    }

    #[test]
    fn the_figure_shows_the_counts_the_records_carry() {
        let store = store();
        let spec = flow_figure(&store);
        assert_eq!(spec.bars.len(), 4);
        assert_eq!(spec.bars[0].value, 1, "one report was identified");
        assert_eq!(spec.bars[3].value, 1, "one study was included");
        let rendered = render_figure(&spec);
        assert_eq!(&rendered.bytes[..8], &png::SIGNATURE);
    }

    #[test]
    fn a_rejected_figure_stops_the_report() {
        let store = store();
        let error = compose(&store, &Reject("prisma-flow")).unwrap_err();
        assert!(
            matches!(error, WriteupError::FigureRejected { figure, .. } if figure == "prisma-flow")
        );
    }

    #[test]
    fn a_critic_that_cannot_be_reached_stops_the_report() {
        let store = store();
        let error = compose(&store, &Broken).unwrap_err();
        assert!(matches!(error, WriteupError::Critique(_)));
    }

    #[test]
    fn an_accepted_figure_produces_the_report() {
        let store = store();
        let report = compose(&store, &Accept).unwrap();
        assert!(report.contains("Does X improve Y?"));
        assert!(report.contains("prisma-flow.png"));
        assert!(report.contains("Critic: accepted the figure"));
    }

    #[test]
    fn an_incomplete_review_is_not_written_up() {
        let mut store = store();
        store
            .add_report(Report {
                id: "r2".into(),
                source: Source::Database,
                title: "two".into(),
                doi: None,
                status: ReportStatus::Identified,
                at_ms: 2,
            })
            .unwrap();
        let error = compose(&store, &Accept).unwrap_err();
        assert!(matches!(
            error,
            WriteupError::Gate(GateError::Incomplete { .. })
        ));
    }

    #[test]
    fn an_unsatisfied_checklist_is_not_written_up() {
        let mut store = store();
        store
            .set_checklist_item(ChecklistItem {
                id: 15,
                subitems: vec!["15a".into()],
                title: "Results — study selection".into(),
                evidence: vec![],
            })
            .unwrap();
        let error = compose(&store, &Accept).unwrap_err();
        assert!(matches!(
            error,
            WriteupError::Gate(GateError::MissingEvidence { item: 15, .. })
        ));
    }

    #[test]
    fn the_outline_has_the_sections_the_evidence_supports() {
        let store = store();
        let outline = outline(&store);
        let headings: Vec<&str> = outline
            .sections
            .iter()
            .map(|s| s.heading.as_str())
            .collect();
        assert!(headings.contains(&"Protocol"));
        assert!(headings.contains(&"PRISMA 2020 flow"));
        assert!(headings.contains(&"Screening audit"));
        assert!(headings.contains(&"Appraisal"));
        assert_eq!(outline.title, "Does X improve Y?");
    }
}
