//! `review` — the PRISMA 2020 review pipeline, from the records to the report.
//!
//! The review's records live in an iotadb lake. This binary reads them back, checks the
//! `.chain` digest, and answers the questions a reviewer asks: what is the flow, what did the
//! screeners agree on, what is the certainty, does the report render, do the references pass
//! the gate.
//!
//! ```text
//!   review flow   <lake-dir> <ref>          the PRISMA flow, computed from the records
//!   review audit  <lake-dir> <ref>          the screening audit (kappa per round) and the appraisal
//!   review render <lake-dir> <ref>          the report — refused unless the gates pass
//!   review chain  <lake-dir> <ref>          the .chain digest verdict
//!   review seal   <lake-dir> <ref> <out>    seal the lake to a directory
//!   review gate   <lake-dir> <ref>          the citation gate (needs --features citations)
//! ```
//!
//! Every command that reads the lake **verifies the digest chain first**: a review whose
//! records no longer hash to their checkpoint is refused, not reported.

use std::path::Path;
use std::process::ExitCode;

use iotadb::review::citation::{self, ReferenceResolver, RetractionCheck};
use iotadb::review::flow;
use iotadb::review::log::{self, ChainStatus};
use iotadb::review::screening;
use iotadb::review::writeup;
use iotadb::review::ReviewStore;

/// The lake's chunk geometry. The reader must use the same sizes the writer did.
const CHUNK: (usize, usize, usize) = (64, 256, 1024);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!("{}", usage());
        return ExitCode::from(2);
    }
    let command = args[1].clone();
    let lake_dir = Path::new(&args[2]);
    let reference = args[3].clone();

    match command.as_str() {
        "flow" => with_store(lake_dir, &reference, |store| {
            let flow = flow::flow(store);
            print!("{}", flow.to_markdown());
            if !flow.is_complete() {
                eprintln!("the flow is incomplete: {:?} still in flight", flow.pending);
                return false;
            }
            true
        }),
        "audit" => with_store(lake_dir, &reference, |store| {
            print!("## Screening audit\n\n{}", screening::audit_markdown(store));
            print!(
                "\n## Appraisal\n\n{}",
                iotadb::review::appraisal::appraisal_markdown(store)
            );
            true
        }),
        "render" => with_store(lake_dir, &reference, |store| {
            match flow::render_report(store) {
                Ok(report) => {
                    print!("{report}");
                    true
                }
                Err(e) => {
                    eprintln!("the report was refused: {e}");
                    false
                }
            }
        }),
        "writeup" => with_store(lake_dir, &reference, |store| {
            match writeup::compose(store, critic().as_ref()) {
                Ok(report) => {
                    print!("{report}");
                    true
                }
                Err(e) => {
                    eprintln!("the write-up was refused: {e}");
                    false
                }
            }
        }),
        "chain" => {
            let lake = match load_lake(lake_dir) {
                Ok(Some(lake)) => lake,
                Ok(None) => {
                    eprintln!("{} holds no lake", lake_dir.display());
                    return ExitCode::from(2);
                }
                Err(e) => {
                    eprintln!("cannot read {}: {e}", lake_dir.display());
                    return ExitCode::from(2);
                }
            };
            match ReviewStore::read(&lake, &reference) {
                Ok((records, status)) => {
                    println!("{} records", records.len());
                    println!("{}", describe(&status));
                    match status.require_verified(&reference) {
                        Ok(()) => ExitCode::SUCCESS,
                        Err(e) => {
                            eprintln!("{e}");
                            ExitCode::FAILURE
                        }
                    }
                }
                Err(e) => {
                    eprintln!("cannot read the records: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "seal" => {
            if args.len() < 5 {
                eprintln!("{}", usage());
                return ExitCode::from(2);
            }
            let out = Path::new(&args[4]);
            let lake = match load_lake(lake_dir) {
                Ok(Some(lake)) => lake,
                Ok(None) => {
                    eprintln!("{} holds no lake", lake_dir.display());
                    return ExitCode::from(2);
                }
                Err(e) => {
                    eprintln!("cannot read {}: {e}", lake_dir.display());
                    return ExitCode::from(2);
                }
            };
            match log::seal(&lake, out) {
                Ok(report) => {
                    println!(
                        "sealed: {} chunks written, {} versions",
                        report.chunks_written, report.versions
                    );
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("cannot seal: {e}");
                    ExitCode::FAILURE
                }
            }
        }
        "gate" => {
            let lake = match load_lake(lake_dir) {
                Ok(Some(lake)) => lake,
                Ok(None) => {
                    eprintln!("{} holds no lake", lake_dir.display());
                    return ExitCode::from(2);
                }
                Err(e) => {
                    eprintln!("cannot read {}: {e}", lake_dir.display());
                    return ExitCode::from(2);
                }
            };
            let (records, status) = match ReviewStore::read(&lake, &reference) {
                Ok(parts) => parts,
                Err(e) => {
                    eprintln!("cannot read the records: {e}");
                    return ExitCode::FAILURE;
                }
            };
            if let Err(e) = status.require_verified(&reference) {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
            let store = ReviewStore::replay(records);
            let Some(protocol) = store.active_protocol() else {
                eprintln!("the review has no protocol");
                return ExitCode::FAILURE;
            };
            match citation::gate(&store, &resolver(), &retractions(), protocol) {
                Ok(report) => {
                    println!("{} reference(s) authenticated", report.checked);
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::FAILURE
                }
            }
        }
        other => {
            eprintln!("unknown command {other}\n{}", usage());
            ExitCode::from(2)
        }
    }
}

/// The usage text.
fn usage() -> String {
    "usage: review <flow|audit|render|writeup|chain|seal|gate> <lake-dir> <ref> [out]".to_string()
}

/// Load a lake from a directory.
fn load_lake(dir: &Path) -> std::io::Result<Option<iotadb::Lorelake>> {
    iotadb::review::log::load_with(dir, CHUNK)
}

/// Read the records, verify the chain, and hand the replayed store to `body`.
///
/// The chain is verified **before** the body runs: a review whose records do not match their
/// checkpoint is refused, and nothing is printed from it.
fn with_store<F>(lake_dir: &Path, reference: &str, body: F) -> ExitCode
where
    F: FnOnce(&ReviewStore) -> bool,
{
    let lake = match load_lake(lake_dir) {
        Ok(Some(lake)) => lake,
        Ok(None) => {
            eprintln!("{} holds no lake", lake_dir.display());
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("cannot read {}: {e}", lake_dir.display());
            return ExitCode::from(2);
        }
    };
    let (records, status) = match ReviewStore::read(&lake, reference) {
        Ok(parts) => parts,
        Err(e) => {
            eprintln!("cannot read the records: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = status.require_verified(reference) {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    let store = ReviewStore::replay(records);
    if body(&store) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// The critic the write-up uses.
///
/// The local critic checks the rendered figure against its own spec — every bar drawn once, in
/// its own colour, on a canvas that is not blank. With the `vlm` feature and the environment
/// variables below set, the vision critic is used instead.
#[cfg(feature = "vlm")]
fn critic() -> Box<dyn writeup::FigureCritic> {
    match (
        std::env::var("REVIEW_VLM_ENDPOINT"),
        std::env::var("REVIEW_VLM_MODEL"),
        std::env::var("REVIEW_VLM_API_KEY"),
    ) {
        (Ok(base), Ok(model), Ok(key)) => Box::new(writeup::VlmCritic::new(base, model, key)),
        _ => Box::new(writeup::LocalCritic),
    }
}

/// The critic the write-up uses, without the `vlm` feature.
#[cfg(not(feature = "vlm"))]
fn critic() -> Box<dyn writeup::FigureCritic> {
    Box::new(writeup::LocalCritic)
}

/// The resolver the citation gate uses.
#[cfg(feature = "citations")]
fn resolver() -> impl ReferenceResolver {
    citation::SemanticScholarResolver::new()
}

/// The retraction check the citation gate uses.
#[cfg(feature = "citations")]
fn retractions() -> impl RetractionCheck {
    citation::CrossrefRetractionCheck::new()
}

/// Without the `citations` feature there is no live resolver, so the gate refuses every
/// reference — fail closed, exactly as the gate does in the library.
#[cfg(not(feature = "citations"))]
fn resolver() -> impl ReferenceResolver {
    citation::UnavailableResolver
}

/// The retraction check without the `citations` feature.
#[cfg(not(feature = "citations"))]
fn retractions() -> impl RetractionCheck {
    citation::UnknownRetractions
}

/// The chain status's short form, for the `chain` command.
fn describe(status: &ChainStatus) -> String {
    match status {
        ChainStatus::Unchained => "unchained".into(),
        ChainStatus::Verified { covered, found, .. } => {
            format!("verified: {covered} covered, {found} found")
        }
        ChainStatus::LostTail {
            expected_count,
            found_count,
        } => {
            format!("lost tail: {expected_count} expected, {found_count} found")
        }
        ChainStatus::Diverged { .. } => "diverged".into(),
    }
}
