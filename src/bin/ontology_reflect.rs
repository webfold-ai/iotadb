//! ontology_reflect — the reflective ontology CLI (sangdb).
//!
//! Ported from `Webfold/biota` `bin/src/ontology_reflect.rs` (it was the only
//! non-duplicate piece of biota's ontology copy), retargeted at `sangdb::ontology` (imports) and the shipped `assets/ontologies/` core (default path;
//! it used to read `$FOLD_ROOT/benchmarks/intl/`). One fix: a leading `--flag` is no longer taken as the core path.
//!
//!   ontology_reflect [core.json]                 — list the reflected object types
//!   ontology_reflect [core.json] --emit [out.json] — write static core + reflected
//!                                                  types as merged JSON
//!   ontology_reflect [core.json] --union a.json b.json… [--out o.json]
//!                                                — fold domain ontologies INTO the core
//!
//! `--union` exists because the workspace carried five rival catalogues — UNIVERSAL, MEDICAL,
//! MANUFACTURING, GRID and MARKET — each of which reads like the complete one. An agent (or a
//! person) had to guess which was authoritative, and the answer was "none of them". Measured
//! against the 185-type core: MEDICAL had 16 types absent, MANUFACTURING 6, GRID 2, MARKET 0.
//! One catalogue, one answer.
//!
//! Defaults: core.json = `assets/ontologies/UNIVERSAL_ONTOLOGY.json` (the static
//! core, shipped in this crate), out.json = the core's sibling `UNIVERSAL_ONTOLOGY_REFLECTED.json`. The
//! static core file is never overwritten. Models registered in *this* process
//! (opsfold's `schema_registry::register_all`) are what get reflected; the live
//! overlay in opsfold's ontologist is the runtime face.

use sangdb::ontology::OntologyStore;
use sangdb::ontology::{emit_merged, reflect_object_types};
use std::path::PathBuf;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let core_arg = args.get(1).filter(|a| !a.starts_with("--")).cloned().unwrap_or_else(|| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/assets/ontologies/UNIVERSAL_ONTOLOGY.json").to_string()
    });
    let core = PathBuf::from(&core_arg);
    let emit = args.iter().any(|a| a == "--emit");
    let out = args
        .iter()
        .position(|a| a == "--emit")
        .and_then(|i| args.get(i + 1))
        .filter(|p| !p.starts_with("--"))
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let mut p = core.clone();
            p.set_file_name("UNIVERSAL_ONTOLOGY_REFLECTED.json");
            p
        });

    if !core.exists() {
        eprintln!("core ontology not found: {}", core.display());
        std::process::exit(1);
    }

    if let Some(i) = args.iter().position(|a| a == "--union") {
        let domains: Vec<PathBuf> = args[i + 1..]
            .iter()
            .take_while(|a| !a.starts_with("--"))
            .map(PathBuf::from)
            .collect();
        if domains.is_empty() {
            eprintln!("--union needs at least one domain ontology path");
            std::process::exit(1);
        }
        let out = args
            .iter()
            .position(|a| a == "--out")
            .and_then(|j| args.get(j + 1))
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let mut p = core.clone();
                p.set_file_name("UNIVERSAL_ONTOLOGY_UNIONED.json");
                p
            });
        match sangdb::ontology::union_ontologies(&core, &domains, &out, !args.iter().any(|a| a == "--no-namespace")) {
            Ok(r) => {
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
                if !r.collisions.is_empty() {
                    // Reported, never auto-resolved: a grid `Market` and a financial `Market` are
                    // different types, and picking a winner silently loses one of them.
                    println!("\n{} COLLISION(S) — resolved by namespacing ({} id(s) renamed):", r.collisions.len(), r.namespaced);
                    for c in &r.collisions {
                        println!("  ! {c}");
                    }
                    
                }
            }
            Err(e) => {
                eprintln!("union failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    if emit {
        match emit_merged(&core, &out) {
            Ok(added) => {
                println!(
                    "emitted {} reflected object type(s) onto {} → {}",
                    added,
                    core.display(),
                    out.display()
                );
            }
            Err(e) => {
                eprintln!("emit failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    // List face: show what the overlay would add, live against the store.
    let body = std::fs::read_to_string(&core).unwrap_or_default();
    let mut store = OntologyStore::with_ontology_defaults();
    if !body.is_empty() {
        if let Ok(term) = hashtrinity::codec::syntax::parse_surface(
            hashtrinity::codec::syntax::Surface::Json,
            &body,
        ) {
            if let Ok(onto) = sangdb::ontology::lift_ontology(&term) {
                store.load_ontology(&onto);
                println!(
                    "static core: {} object types, {} link types",
                    onto.object_types.len(),
                    onto.link_types.len()
                );
            }
        }
    }
    let tables = sangdb::sangorm_onto::tables();
    let reflected = reflect_object_types();
    println!("registered sangorm models: {}", tables.len());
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
}
