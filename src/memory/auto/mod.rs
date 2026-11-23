//! Webfold auto substrate — moved out of the `auto/` repo.
//!
//! Hosts the Webfold ports of the rust crates that lived in
//! `auto/crates/` (auto-passes, auto-runtime, auto-model, auto-dsl,
//! auto-frontier, etc.). Per the user's directive:
//!
//!   move ... out of the auto folder and into the webfold ecosystem
//!   (verdict, memoryfold, conduit, webfold agent based on fork of
//!   omp.sh rust core etc).
//!
//! Today this module hosts:
//!
//! - `rrsi` — the RRSI harness search loop (Xia et al., arXiv:2609.24972).
//!   Reuses `modelfold::auto::contract::{differential_replay,
//!   regex_scope_check}` for the per-trial correctness check and the
//!   leakage screen. The noise-adjusted floor (`delta`) was sourced from
//!   `auto_runtime::Guard::build_conformal`; that port is Phase 2.
//!
//! The WebfoldCoding adapter (`Domain::WebfoldCoding` in RRSI's
//! original layout) lives in webfold-coding-agent because it bridges the
//! harness search loop into pi-coding-agent's `ExtensionAPI` — that
//! adapter is Webfold-runtime-specific.

pub mod rrsi;
