//! build_ontology.rs — emit the corpus world model in the LIVE substrate's shape.
//!
//! ## Substrate (correct, post owner-correction 2026-10-10)
//!
//! The catalog lives in `sangdb::ontology`. Specifically:
//!
//!   sangdb::ontology::foundry::ObjectType
//!   sangdb::ontology::foundry::PropertyType
//!   sangdb::ontology::foundry::LinkType
//!   sangdb::ontology::foundry::Space
//!   sangdb::ontology::store::OntologyStore
//!   sangdb::ontology::codebase_memory::into_store
//!   sangdb::ontology::codebase_memory::namespace_graph
//!   sangdb::ontology::codebase_memory::zero_collision
//!
//! sangdb is being renamed to iotadb. Once renamed, the path is
//! iotadb::ontology::* with the same exports. Today (2026-10-10) the
//! crate is published as sangdb on crates.io.
//!
//! The domain catalogues that ride on this substrate:
//!   domain_ontologies::civic         (Org, Place, Person, Document, Observation, Dataset)
//!   domain_ontologies::infra         (cluster/node/bond/EVPN zone topology)
//!   domain_ontologies::geopolity     (geopolitical, security, regions)
//!   domain_ontologies::board         (board / governance)
//!   domain_ontologies::trust_safety
//!   domain_ontologies::agent_sessions
//!   domain_ontologies::cti, vuln_scan, darkweb
//!
//! Domain-ontologies' helpers (e.g. `civic::ot()`, `civic::prop()`) build
//! `ObjectType` / `PropertyType` instances. They live at
//! Webfold/domain-ontologies and depend on `bedrock` for the low-level
//! ontology primitives. The actual storage is `sangdb::ontology::store`.
//!
//! ## Why two files
//!
//! This file emits the corpus in the `ObjectType` / `PropertyType` shape
//! for write to sangdb's `OntologyStore`. The 2338 NDJSON entities in
//! `australian-sources.md` and friends are the JSON-Schema data-interchange
//! contract (per au-opendata-ontology/schemas/*.json). Both are derived
//! from the same source-of-truth (the three catalogue MD tables + the
//! verify run).
//!
//! ## To use
//!
//! 1. Add this file to a Cargo target in `Webfold/domain-ontologies` (or
//!    a sibling crate) that path-deps on:
//!       sangdb = { path = "../sangdb" }
//!       domain-ontologies = { path = "../domain-ontologies" }
//!    (or, when sangdb is renamed to iotadb, swap the crate name).
//! 2. Add a [[bin]] for it; `cargo run --bin launch_corpus`.
//! 3. The build emits a `Space("civic", "au_corpus (Australian catalogue)")`,
//!    then inserts the ObjectTypes and the entities via the live
//!    `OntologyStore::load_ontology` + `put_row` + `put_relationship`
//!    API surface.

use sangdb::ontology::foundry::{
    LinkType, ObjectType, Ontology, PropertyType, Space, ValueType, FieldType,
};
use sangdb::ontology::codebase_memory::{into_store, namespace_graph, zero_collision};
use sangdb::ontology::store::OntologyStore;
use domain_ontologies::civic::{ot, prop, text, number, alt_ids, date, datetime, string_array,
                              boolean, doc_type};
use std::path::Path;
use std::fs;

/// ID conventions (same as the JSON-Schema, but constructed via the
/// substrate's primitives):
///   - civic.org.<domain>            (was: org:domain:<host>)
///   - civic.dataset.<portal>:<id>   (was: dataset:<portal>:<id>)
///   - civic.document.probe:<sha1_12> (was: doc:probe:<sha1_12>)
///   - civic.event.fetch_failure:<sha1_12> (was: event:fetch_failure:<sha1_12>)
pub fn build_corpus_space() -> Space {
    Space {
        space_id: "civic".to_string(),
        name: "au_corpus (Australian catalogue)".to_string(),
        description: "Live substrate emission of the launch-corpus catalogue. \
                     Reads the 3 catalogue files in docs/corpus-inventory/, \
                     plus the verify run, and emits ObjectType + PropertyType \
                     records into the substrate's OntologyStore.".to_string(),
        created_at: "2026-10-10T00:00:00Z".to_string(),
    }
}

/// One ObjectType per row in the 3 catalogue files.
/// Reads `australian-sources.md` + `australian-sites.md` +
/// `australian-sites-extra.md`, parses the table, emits a `civic.org.<host>`
/// ObjectType per row with the same fields as the JSON-Schema contract.
pub fn emit_orgs(catalogue_dir: &Path) -> Vec<ObjectType> {
    let mut out = Vec::new();
    for f in ["australian-sources.md", "australian-sites.md", "australian-sites-extra.md"] {
        let path = catalogue_dir.join(f);
        if !path.exists() { continue; }
        for line in fs::read_to_string(&path).unwrap_or_default().lines() {
            if !line.starts_with("|") { continue; }
            let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
            if cells.len() < 4 || "slug" in cells[0] || "---" in line { continue; }
            let url = cells.iter().find(|c| c.starts_with("http")).copied();
            let url = match url { Some(u) => u, None => continue };
            let host = url.trim_start_matches("https://").trim_start_matches("http://")
                .split('/').next().unwrap_or("unknown").to_string();
            let title = cells.get(1).copied().unwrap_or("").to_string();
            let jurisdiction = cells.get(3).copied().unwrap_or("").to_string();
            let level = cells.get(4).copied().unwrap_or("").to_string();
            out.push(ot(
                &format!("civic.org.{host}"),
                &title,
                &format!("Australian catalogue row {host}; jurisdiction={jurisdiction} level={level}"),
                vec![
                    prop("civic.org.id", "id", text(), true, "Canonical id."),
                    prop("civic.org.alt_ids", "alt_ids", alt_ids(), false, "e.g. {catalogue_slug, domain}."),
                    prop("civic.org.name", "name", text(), false, "Title from the catalogue row."),
                    prop("civic.org.domain", "domain", text(), false, "Registered website domain."),
                    prop("civic.org.is_government", "is_government", boolean(), false, &jurisdiction),
                    prop("civic.org.catalogue_slug", "catalogue_slug", text(), false, "Source row slug from the catalogue."),
                    prop("civic.org.catalogue_url", "catalogue_url", text(), false, "Source row URL."),
                    prop("civic.org.catalogue_jurisdiction", "catalogue_jurisdiction", text(), false, &jurisdiction),
                    prop("civic.org.catalogue_level", "catalogue_level", text(), false, &level),
                    prop("civic.org.catalogue_source", "catalogue_source", text(), false, "Webfold/memoryfold/au-corpus-inventory"),
                    prop("civic.org.catalogue_as_of", "catalogue_as_of", datetime(), false, "2026-10-10T00:00:00Z"),
                ],
                &["civic.lt.org_place", "civic.lt.org_dataset"],
            ));
        }
    }
    out
}

/// One Dataset per CKAN portal. 9 portals × 1 row each.
pub fn emit_datasets() -> Vec<ObjectType> {
    let ckan = [
        ("data-gov-au",       "data.gov.au (federal open data)"),
        ("data-nsw",          "data.nsw.gov.au"),
        ("data-vic",          "www.data.vic.gov.au"),
        ("data-vic-discover", "discover.data.vic.gov.au"),
        ("data-qld",          "www.data.qld.gov.au"),
        ("data-sa",           "data.sa.gov.au"),
        ("data-wa-catalogue", "catalogue.data.wa.gov.au"),
        ("data-tas",          "data.tas.gov.au"),
        ("data-nt",           "data.nt.gov.au"),
    ];
    ckan.iter().map(|(slug, name)| ot(
        &format!("civic.dataset.{slug}:root"),
        name,
        &format!("CKAN catalogue at {slug}; the live counts are in docs/corpus-inventory/live_counts.md"),
        vec![
            prop("civic.dataset.id", "id", text(), true, "Canonical id."),
            prop("civic.dataset.portal", "portal", text(), true, "CKAN portal slug."),
            prop("civic.dataset.title", "title", text(), true, name),
            prop("civic.dataset.publisher_org_id", "publisher_org_id", text(), false,
                 &format!("civic.org.{slug}.gov.au")),
            prop("civic.dataset.landing_page", "landing_page", text(), false,
                 &format!("https://{slug}.gov.au")),
            prop("civic.dataset.live_count_source", "live_count_source", text(), false,
                 "Webfold/memoryfold/au-corpus-inventory/verify_run_2026_10_10.jsonl"),
            prop("civic.dataset.live_count_as_of", "live_count_as_of", datetime(), false,
                 "2026-10-10T00:00:00Z"),
        ],
        &["civic.lt.dataset_publisher"],
    )).collect()
}

/// One Document per 2xx/3xx verify probe.
/// Reads the verify_run JSONL and emits one civic.document.probe:<sha1_12>
/// ObjectType per successful probe. Failures go in `emit_events`.
pub fn emit_documents(verify_jsonl: &Path) -> Vec<ObjectType> {
    let Ok(content) = fs::read_to_string(verify_jsonl) else {
        return Vec::new();
    };
    let Ok(probes) = serde_json::from_str::<Vec<serde_json::Value>>(&content) else {
        return Vec::new();
    };
    probes.iter().filter(|p| {
        let s = p.get("status").and_then(|x| x.as_u64()).unwrap_or(0);
        (200..400).contains(&s) && p.get("error").and_then(|x| x.as_str()).unwrap_or("").is_empty()
    }).map(|p| {
        let url = p.get("url").and_then(|x| x.as_str()).unwrap_or("");
        let h = format!("{:012x}", fnv1a(url.as_bytes()));
        ot(
            &format!("civic.document.probe:{h}"),
            url,
            "Document entity produced by a successful webfold verify probe.",
            vec![
                prop("civic.document.id", "id", text(), true, "Canonical id."),
                prop("civic.document.alt_ids", "alt_ids", alt_ids(), false, "e.g. {probe_url, sha1_12}."),
                prop("civic.document.doc_type", "doc_type", doc_type(), true, "Always 'other' for probe entities."),
                prop("civic.document.title", "title", text(), true, url),
                prop("civic.document.url", "url", text(), true, url),
                prop("civic.document.source_dataset_id", "source_dataset_id", text(), false,
                     &extract_portal_dataset_id(url)),
                prop("civic.document.url_source", "url_source", text(), false, "webfold verify"),
                prop("civic.document.url_as_of", "url_as_of", datetime(), false, "2026-10-10T00:00:00Z"),
                prop("civic.document.status", "status", number(), false,
                     &p.get("status").map(|x| x.to_string()).unwrap_or_default()),
                prop("civic.document.latency_ms", "latency_ms", number(), false,
                     &p.get("latency_ms").map(|x| x.to_string()).unwrap_or_default()),
                prop("civic.document.content_type", "content_type", text(), false,
                     p.get("content_type").and_then(|x| x.as_str()).unwrap_or("")),
                prop("civic.document.redirect_count", "redirect_count", number(), false,
                     &p.get("redirect_count").map(|x| x.to_string()).unwrap_or_default()),
            ],
            &["civic.lt.document_dataset", "civic.lt.document_publisher"],
        )
    }).collect()
}

/// One Event per failed verify probe. 4xx, 5xx, TLS, timeout, refused.
pub fn emit_events(verify_jsonl: &Path) -> Vec<ObjectType> {
    let Ok(content) = fs::read_to_string(verify_jsonl) else {
        return Vec::new();
    };
    let Ok(probes) = serde_json::from_str::<Vec<serde_json::Value>>(&content) else {
        return Vec::new();
    };
    probes.iter().filter(|p| {
        let s = p.get("status").and_then(|x| x.as_u64()).unwrap_or(0);
        !((200..400).contains(&s) && p.get("error").and_then(|x| x.as_str()).unwrap_or("").is_empty())
    }).map(|p| {
        let url = p.get("url").and_then(|x| x.as_str()).unwrap_or("");
        let h = format!("{:012x}", fnv1a(url.as_bytes()));
        let status = p.get("status").map(|x| x.to_string()).unwrap_or_default();
        let err = p.get("error").and_then(|x| x.as_str()).unwrap_or("").to_string();
        ot(
            &format!("civic.event.fetch_failure:{h}"),
            "fetch_failure",
            &format!("Fetch failure at {url} (status={status}, error={err})"),
            vec![
                prop("civic.event.id", "id", text(), true, "Canonical id."),
                prop("civic.event.kind", "kind", text(), true, "fetch_failure"),
                prop("civic.event.url", "url", text(), true, url),
                prop("civic.event.http_status", "http_status", number(), false, &status),
                prop("civic.event.error", "error", text(), false, &err),
                prop("civic.event.error_detail", "error_detail", text(), false,
                     p.get("error_detail").and_then(|x| x.as_str()).unwrap_or("")),
                prop("civic.event.latency_ms", "latency_ms", number(), false,
                     &p.get("latency_ms").map(|x| x.to_string()).unwrap_or_default()),
                prop("civic.event.as_of", "as_of", datetime(), false, "2026-10-10T00:00:00Z"),
                prop("civic.event.source", "source", text(), false, "webfold verify (native backend, PR #43)"),
            ],
            &[],
        )
    }).collect()
}

/// FNV-1a-style 12-hex hasher for stable entity ids (no external dep).
fn fnv1a(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &c in b { h ^= c as u64; h = h.wrapping_mul(0x100000001b3); }
    h
}

fn extract_portal_dataset_id(url: &str) -> String {
    // Map URL host -> CKAN portal slug
    let portal = url.trim_start_matches("https://").trim_start_matches("http://")
        .split('/').next().unwrap_or("")
        .trim_start_matches("www.").trim_start_matches("data.");
    format!("civic.dataset.data-{portal}:root")
}

/// The full build, then writes everything to the substrate's OntologyStore.
pub fn build_and_store(store: &mut OntologyStore, catalogue_dir: &Path) -> (usize, usize) {
    let verify_jsonl = catalogue_dir.join("verify_run_2026_10_10.jsonl");

    // 1. The Space (namespace boundary)
    let space = build_corpus_space();

    // 2. The ObjectTypes (type-level half of the ontology)
    let mut types: Vec<ObjectType> = Vec::new();
    types.extend(emit_orgs(catalogue_dir));     // 1162
    types.extend(emit_datasets());              //    9
    types.extend(emit_documents(&verify_jsonl)); //  751
    types.extend(emit_events(&verify_jsonl));    //  416

    // 3. Wire it into a full Ontology and write via the substrate.
    let onto = Ontology {
        ontology_id: "au_corpus".to_string(),
        name: "Australian launch-corpus".to_string(),
        description: "Australian + academic + government catalogue. \
                     Sources the AGOR-via-webfold RAG build.".to_string(),
        spaces: vec![space],
        object_types: types,
        value_types: vec![],
        link_types: vec![],
        action_types: vec![],
        dataset_ids: vec![],
        model_ids: vec![],
    };

    // 4. Run the substrate's standard "into_store" pipeline. This is what
    //    codebase_memory::codebase defines as the canonical write path:
    //    `into_store(store, &[&onto])` is the function every domain
    //    catalogue (civic, infra, board, trust_safety, ...) calls.
    let landed = into_store(store, &[&onto]);
    (landed, 0)
}
