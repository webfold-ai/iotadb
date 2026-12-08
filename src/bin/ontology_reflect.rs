//! ontology_reflect — the reflective ontology CLI (iotadb).
//!
//! Ported from the in-house `biota` repository's `bin/src/ontology_reflect.rs` (it was the only
//! non-duplicate piece of biota's ontology copy), retargeted at `iotadb::ontology` (imports) and the shipped `assets/ontologies/` core (default path;
//! it used to read `$FOLD_ROOT/benchmarks/intl/`). One fix: a leading `--flag` is no longer taken as the core path.
//!
//!   ontology_reflect [core.json]                 — list the reflected object types
//!   ontology_reflect [core.json] --emit [out.json] — write static core + reflected
//!                                                  types as merged JSON
//!   ontology_reflect [core.json] --union a.json b.json… [--out o.json] [--no-namespace]
//!                                                — fold domain ontologies INTO the core
//!
//! `--union` exists because the workspace carried five rival catalogues — UNIVERSAL, MEDICAL,
//! MANUFACTURING, GRID and MARKET — each of which reads like the complete one. An agent (or a
//! person) had to guess which was authoritative, and the answer was "none of them". Measured
//! against the 185-type core: MEDICAL had 16 types absent, MANUFACTURING 6, GRID 2, MARKET 0.
//! One catalogue, one answer.
//!
//! Defaults: when `core.json` is omitted the static core bundled into this binary
//! (`assets/ontologies/UNIVERSAL_ONTOLOGY.json`) is used, so an installed binary works without its
//! build checkout; default outputs then go to the current directory. With an explicit core, the
//! default output is a sibling file next to it. The static core file is never overwritten.
//!
//! Models registered in *this* process are what get reflected. This standalone binary registers
//! none (the registry is process-local; opsfold's `schema_registry::register_all` runs in the host
//! process), so list mode and `--emit` reflect nothing and say so. Embed the reflection functions
//! in a host that registers its models to see them.

use iotadb::ontology::OntologyStore;
use iotadb::ontology::{emit_merged, reflect_object_types};
use std::path::{Path, PathBuf};

/// The shipped static core, bundled so a copied or installed binary does not depend on the
/// build tree.
const BUNDLED_CORE: &str = include_str!("../../assets/ontologies/UNIVERSAL_ONTOLOGY.json");

/// Remove the materialized bundled core when the run ends, success or failure.
struct TempCore(Option<PathBuf>);

impl Drop for TempCore {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut tmp = TempCore(None);
    if let Err(e) = run(&args, &mut tmp) {
        eprintln!("{e}");
        drop(tmp);
        std::process::exit(1);
    }
}

fn run(args: &[String], tmp: &mut TempCore) -> Result<(), String> {
    let explicit_core = args.get(1).filter(|a| !a.starts_with("--")).cloned();
    let (core, out_dir): (PathBuf, PathBuf) = match explicit_core {
        Some(p) => {
            let core = PathBuf::from(p);
            if !core.exists() {
                return Err(format!("core ontology not found: {}", core.display()));
            }
            let dir = core.parent().map(Path::to_path_buf).unwrap_or_default();
            (core, dir)
        }
        None => {
            let p = std::env::temp_dir()
                .join(format!("iotadb-ontology-core-{}.json", std::process::id()));
            std::fs::write(&p, BUNDLED_CORE)
                .map_err(|e| format!("write bundled core {}: {e}", p.display()))?;
            tmp.0 = Some(p.clone());
            (p, PathBuf::new())
        }
    };
    let emit = args.iter().any(|a| a == "--emit");
    let out = args
        .iter()
        .position(|a| a == "--emit")
        .and_then(|i| args.get(i + 1))
        .filter(|p| !p.starts_with("--"))
        .map(PathBuf::from)
        .unwrap_or_else(|| out_dir.join("UNIVERSAL_ONTOLOGY_REFLECTED.json"));

    if let Some(i) = args.iter().position(|a| a == "--union") {
        let domains: Vec<PathBuf> = args[i + 1..]
            .iter()
            .take_while(|a| !a.starts_with("--"))
            .map(PathBuf::from)
            .collect();
        if domains.is_empty() {
            return Err("--union needs at least one domain ontology path".to_string());
        }
        let out = args
            .iter()
            .position(|a| a == "--out")
            .and_then(|j| args.get(j + 1))
            .map(PathBuf::from)
            .unwrap_or_else(|| out_dir.join("UNIVERSAL_ONTOLOGY_UNIONED.json"));
        let namespace = !args.iter().any(|a| a == "--no-namespace");
        let r = iotadb::ontology::union_ontologies(&core, &domains, &out, namespace)
            .map_err(|e| format!("union failed: {e}"))?;
        for (src, o, l, d) in &r.per_source {
            println!("  + {src}: {o} object type(s), {l} link type(s), {d} dataset(s)");
        }
        println!(
            "union → {} : {} object types, {} link types, {} datasets",
            out.display(),
            r.object_types,
            r.link_types,
            r.datasets
        );
        if r.namespaced > 0 {
            println!(
                "\n{} id(s) renamed to `{{prefix}}.{{id}}` so both the core's and the domain's type survive.",
                r.namespaced
            );
        }
        if !r.collisions.is_empty() {
            // Reported, never auto-resolved: a grid `Market` and a financial `Market` are
            // different types, and picking a winner silently loses one of them. Whatever lands
            // here was NOT resolved: the core's definition was kept and the domain's was dropped
            // (what is left after the optional namespacing pass, or everything with
            // `--no-namespace`).
            println!(
                "\n{} UNRESOLVED COLLISION(S) — the core definition was kept, the domain's was dropped:",
                r.collisions.len()
            );
            for c in &r.collisions {
                println!("  ! {c}");
            }
        }
        return Ok(());
    }

    let registered = iotadb::model_onto::tables().len();
    if registered == 0 {
        eprintln!(
            "note: no iotadb models are registered in this process; this binary reflects nothing beyond the static core"
        );
    }

    if emit {
        let added = emit_merged(&core, &out).map_err(|e| format!("emit failed: {e}"))?;
        println!(
            "emitted {} reflected object type(s) onto {} → {}",
            added,
            core.display(),
            out.display()
        );
        return Ok(());
    }

    // List face: show what the overlay would add, live against the store.
    let body =
        std::fs::read_to_string(&core).map_err(|e| format!("read {}: {e}", core.display()))?;
    let mut store = OntologyStore::with_ontology_defaults();
    let term =
        wirefold::codec::syntax::parse_surface(wirefold::codec::syntax::Surface::Json, &body)
            .map_err(|e| format!("parse {}: {e:?}", core.display()))?;
    let onto = iotadb::ontology::lift_ontology(&term)
        .map_err(|e| format!("lift {}: {e}", core.display()))?;
    store.load_ontology(&onto);
    println!(
        "static core: {} object types, {} link types",
        onto.object_types.len(),
        onto.link_types.len()
    );
    let reflected = reflect_object_types();
    println!("registered iotadb models: {registered}");
    for ot in &reflected {
        let owned = store
            .rows
            .get(&("object_type".to_string(), ot.object_type_id.clone()));
        let conflict = if owned.is_some() { " (core wins)" } else { "" };
        println!(
            "  {:<28} extends={:<12} space={:<10} props={}{}",
            ot.object_type_id,
            ot.extends.as_deref().unwrap_or("-"),
            if ot.space_id.is_empty() {
                "-"
            } else {
                ot.space_id.as_str()
            },
            ot.property_types.len(),
            conflict,
        );
    }
    Ok(())
}
