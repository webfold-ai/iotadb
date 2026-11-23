//! The civic/open-data ontology, ported from the earlier ontology crate (Place, Org, Person,
//! Document, Observation, Dataset — the 6 of that repo's 12 documented entity types that
//! actually have a JSON-Schema definition; the other 6 — Event, Index, Hazard, LandUse,
//! Asset, Scheme — are named in `ONTOLOGY.md` but were never implemented there, so there
//! is nothing to port for them yet).
//!
//! What did NOT come across, and why:
//!
//! - The source repo's provenance model is `{field}_source`/`{field}_as_of` **columns** on a
//!   Postgres/Iceberg table, compiled from `fusion/*.toml` by its `fusion-compile` tool. This
//!   module keeps the fields themselves but drops the column-pair mechanism — `super::provenance`
//!   already does the same job as a graph walk over `Relationships` (episode → fact, multi-source,
//!   temporal, policy-checkable), which is strictly more expressive than one source per field.
//!   Use `provenance::support(rel, episode, "civic.place:abc:postcode", at, why)` etc. per field
//!   that needs it, keyed off the entity id + field name.
//! - The `x-pii` / `x-redact-on-output` / `x-no-aggregation` flags on Person are real governance
//!   rules, not decoration — see [`PII_GOVERNED_OBJECT_TYPES`] below for why they're a plain
//!   list here rather than new fields on `ObjectType`.
//! - `fusion-compile`, `entity-resolve`, `disclosure-control`, `staging-clean`, `app-compile`,
//!   and `ontology-runtime` (the six Rust tools/services that compiled TOML configs to SQL and
//!   served it over Postgres/Spice) are not ported. They're a second phase: what they compute
//!   (fusion joins, entity-resolution crosswalks, k-anonymity, typed staging) is real and worth
//!   keeping, but the target changes from "SQL against Postgres" to "iotadb's own faces" —
//!   that's a rewrite of the compilation target, not a copy of the tool.

use crate::ontology::*;

/// Object types in this ontology where every row is personal data (ported from the civic
/// ontology's `x-pii` + `x-redact-on-output` + `x-no-aggregation`, which travel together on
/// every type that carries any of them today).
///
/// Kept as a plain list rather than new fields on `ObjectType`: that struct is constructed as a
/// literal in 16+ places across this crate (`ontology_store/import.rs`, `owl.rs`, `dbx_ontology.rs`,
/// `market.rs`, the `universal_onto` example, …), so adding required fields there is a
/// crate-wide change, not a civic-ontology one. A caller that needs to gate on "is this PII"
/// checks membership here — same shape as `tracker_ontology`'s `priority` being a value set
/// instead of a Rust enum: the rule is data, not a struct.
///
/// Non-goals inherited unchanged from the source schema's `x-non-goals` on Person: no
/// Person-to-Person link tables, no address/contact/financial/behavioural properties on Person,
/// no bulk export, no lookup/enrichment API keyed on a named individual.
pub const PII_GOVERNED_OBJECT_TYPES: &[&str] = &["civic.person"];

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
    description: &str,
    props: Vec<PropertyType>,
    links: &[&str],
) -> ObjectType {
    ObjectType {
        object_type_id: id.to_string(),
        name: name.to_string(),
        description: description.to_string(),
        space_id: "civic".to_string(),
        extends: None,
        property_types: props,
        link_type_ids: links.iter().map(|s| s.to_string()).collect(),
        action_type_ids: Vec::new(),
        dataset_ids: Vec::new(),
        model_ids: Vec::new(),
    }
}

fn link(id: &str, name: &str, from: &str, to: &str, card: Cardinality) -> LinkType {
    LinkType {
        link_type_id: id.to_string(),
        name: name.to_string(),
        description: String::new(),
        from_object_type_id: from.to_string(),
        to_object_type_id: to.to_string(),
        cardinality: card,
        specializes: None,
    }
}

/// The civic ontology: Place, Org, Person, Document, Observation, Dataset — the Tasmanian/
/// Australian open-data entity model, on iotadb instead of Postgres/Iceberg.
///
/// `id`, `alt_ids`, and the two enum fields (`place_type`, `doc_type`) carry their source
/// `pattern`/`enum` constraints as free text in `description` rather than a new
/// `FieldConstraint::Regex` wiring for `alt_ids`'s open-ended map shape, which `FieldType` has
/// no variant for today (`String`/`Number`/`Boolean`/`Date`/`Url`/`Email`/`Phone`/`Text`/
/// `Enum`/`Object`/`Array` — no `Map`). Geometry (`Place.geom`) and nested distributions
/// (`Dataset.distributions`) are ported the same way, as `Text` carrying serialised JSON —
/// faithful to the source schema's field set, not yet to its nesting.
pub fn civic_ontology() -> Ontology {
    let text = || value_type("civic.vt.text", "Text", FieldType::String);
    let number = || value_type("civic.vt.number", "Number", FieldType::Number);
    let boolean = || value_type("civic.vt.boolean", "Boolean", FieldType::Boolean);
    let date = || value_type("civic.vt.date", "Date", FieldType::Date);
    let datetime = || value_type("civic.vt.datetime", "DateTime", FieldType::Date);
    let alt_ids = || {
        value_type(
            "civic.vt.alt_ids",
            "Alt ids (source-scheme -> id map, as JSON)",
            FieldType::Text,
        )
    };
    let place_type = || {
        value_type(
            "civic.vt.place_type",
            "Place type",
            FieldType::Enum(vec![
                "address".into(),
                "parcel".into(),
                "locality".into(),
                "lga".into(),
                "sa1".into(),
                "sa2".into(),
                "sa3".into(),
                "sa4".into(),
                "state".into(),
                "meshblock".into(),
                "region".into(),
                "point".into(),
            ]),
        )
    };
    let doc_type = || {
        value_type(
            "civic.vt.doc_type",
            "Document type",
            FieldType::Enum(vec![
                "research_output".into(),
                "dataset_resource".into(),
                "tender".into(),
                "development_application".into(),
                "report".into(),
                "legislation".into(),
                "news_article".into(),
                "other".into(),
            ]),
        )
    };
    let string_array = || {
        value_type(
            "civic.vt.string_array",
            "String array",
            FieldType::Array(vec![FieldType::String]),
        )
    };

    let place = ot(
        "civic.place",
        "Place",
        "An address / parcel / locality / LGA / SA2 / region — anything you can put a point or polygon on.",
        vec![
            prop("civic.place.id", "id", text(), true, "Canonical id: place:<scheme>:<value>. Preferred scheme order: gnaf > list > sa1/sa2/lga/postcode > latlon (lat,lon to 5dp)."),
            prop("civic.place.alt_ids", "alt_ids", alt_ids(), false, "Source identifiers this place crosswalks to, e.g. {gnaf_pid, list_pid, sa2, lga_code, postcode}."),
            prop("civic.place.place_type", "place_type", place_type(), true, "What kind of place this row represents."),
            prop("civic.place.label", "label", text(), false, "Human label (formatted address, suburb name, LGA name)."),
            prop("civic.place.geom", "geom", text(), false, "GeoJSON geometry (Point or Polygon/MultiPolygon), WGS-84 unless crs says otherwise, serialised as JSON text."),
            prop("civic.place.crs", "crs", text(), false, "Default EPSG:4326."),
            prop("civic.place.centroid_lat", "centroid_lat", number(), false, ""),
            prop("civic.place.centroid_lon", "centroid_lon", number(), false, ""),
            prop("civic.place.postcode", "postcode", text(), false, ""),
            prop("civic.place.lga_code", "lga_code", text(), false, "ABS LGA code."),
            prop("civic.place.sa2_code", "sa2_code", text(), false, ""),
            prop("civic.place.valid_from", "valid_from", datetime(), false, ""),
            prop("civic.place.valid_to", "valid_to", datetime(), false, ""),
        ],
        &["civic.lt.place_parent"],
    );

    let org = ot(
        "civic.org",
        "Org",
        "A business / agency / not-for-profit — a registered legal entity, from public registers (ABR/ASIC) plus, for research orgs, OpenAlex.",
        vec![
            prop("civic.org.id", "id", text(), true, "Canonical id: org:abn:<abn> (preferred) or org:acn:<acn>."),
            prop("civic.org.alt_ids", "alt_ids", alt_ids(), false, "e.g. {abn, acn, arbn, domain, openalex_institution}."),
            prop("civic.org.name", "name", text(), false, "Registered/legal name."),
            prop("civic.org.trading_names", "trading_names", string_array(), false, ""),
            prop("civic.org.entity_status", "entity_status", text(), false, "Active / cancelled / deregistered etc. (register-specific)."),
            prop("civic.org.entity_type", "entity_type", text(), false, "Company / sole trader / trust / government entity / etc."),
            prop("civic.org.anzsic_code", "anzsic_code", text(), false, "Industry classification; references reference_data.cl_anzsic."),
            prop("civic.org.gst_registered", "gst_registered", boolean(), false, ""),
            prop("civic.org.registration_date", "registration_date", date(), false, ""),
            prop("civic.org.deregistration_date", "deregistration_date", date(), false, ""),
            prop("civic.org.domain", "domain", text(), false, "Registered website domain."),
            prop("civic.org.is_government", "is_government", boolean(), false, ""),
            prop("civic.org.valid_from", "valid_from", datetime(), false, ""),
            prop("civic.org.valid_to", "valid_to", datetime(), false, ""),
        ],
        &["civic.lt.org_place"],
    );

    let person = ot(
        "civic.person",
        "Person",
        "A PUBLIC ROLE-HOLDER attached to an Org — a registered officeholder, or an author of a research output. \
         Deliberately the thinnest entity: exists ONLY so a Document can have authors and an Org can have public \
         officeholders. NOT a queryable population; NOT aggregated into a surveillance graph; enrichment APIs \
         keyed on a named individual are an explicit non-goal. See PII_GOVERNED_OBJECT_TYPES.",
        vec![
            prop("civic.person.id", "id", text(), true, "Canonical id: person:<scheme>:<value> — person:openalex_author:A123, person:orcid:0000-..., or person:role:<salted-hash(name+role+org)> for register-derived roles."),
            prop("civic.person.alt_ids", "alt_ids", alt_ids(), false, "e.g. {openalex_author, orcid}."),
            prop("civic.person.pii", "pii", boolean(), true, "Always true. Marks every row as personal data — drives redaction-on-output and the no-aggregation rule."),
            prop("civic.person.display_name", "display_name", text(), false, "As published in the source. Redacted on output unless the caller is authorised AND the use is permitted (showing a paper's authors, an Org's public officeholders)."),
            prop("civic.person.primary_org_id", "primary_org_id", text(), false, "The Org this role attaches to."),
            prop("civic.person.role", "role", text(), false, "The public role, e.g. 'director', 'secretary', 'author', 'corresponding_author'."),
            prop("civic.person.as_of", "as_of", datetime(), false, "When this role was last observed in the source register."),
        ],
        &[],
    );

    let document = ot(
        "civic.document",
        "Document",
        "A research output / tender / development application / report / dataset-resource-as-document. \
         From OAI-PMH, OpenAlex, DOAJ, arXiv, Trove and, later, web-extract and pdf-extract. Aligns to DataCite.",
        vec![
            prop("civic.document.id", "id", text(), true, "Canonical id: doc:<scheme>:<value>. Preferred scheme order: doi > handle > oai > austender > <council>-da."),
            prop("civic.document.alt_ids", "alt_ids", alt_ids(), false, "e.g. {doi, oai_id, openalex_work, trove_id, arxiv}."),
            prop("civic.document.doc_type", "doc_type", doc_type(), true, ""),
            prop("civic.document.title", "title", text(), false, ""),
            prop("civic.document.abstract", "abstract", text(), false, ""),
            prop("civic.document.publication_date", "publication_date", date(), false, ""),
            prop("civic.document.language", "language", text(), false, "ISO 639-1."),
            prop("civic.document.publisher_org_id", "publisher_org_id", text(), false, "Issuing org (publisher, agency, council)."),
            prop("civic.document.author_person_ids", "author_person_ids", string_array(), false, "Person rows are PII-flagged."),
            prop("civic.document.subject_place_ids", "subject_place_ids", string_array(), false, "Places this document is about."),
            prop("civic.document.subjects", "subjects", string_array(), false, "Free-text/keyword subjects."),
            prop("civic.document.rights", "rights", text(), false, "Licence/rights statement as published."),
            prop("civic.document.url", "url", text(), false, ""),
            prop("civic.document.source_dataset_id", "source_dataset_id", text(), false, "If this is a dataset resource: the Dataset it belongs to."),
        ],
        &["civic.lt.document_publisher", "civic.lt.document_author", "civic.lt.document_subject_place", "civic.lt.document_dataset"],
    );

    let observation = ot(
        "civic.observation",
        "Observation",
        "One point in a time series — a price tick, a grid-intensity reading, a weather observation, a water-quality \
         sample. Skeleton (series definitions/catalogue come with a later index engine). Aligns loosely to W3C/OGC \
         SOSA/SSN (sosa:Observation).",
        vec![
            prop("civic.observation.id", "id", text(), true, "Deterministic key: obs:<series_id>:<place_id>:<ts> (place_id omitted/'-' if the series is not place-bound)."),
            prop("civic.observation.series_id", "series_id", text(), true, "The time series this point belongs to, e.g. nem.intensity.tas1, fuel.unleaded.hobart, bom.obs.094008.airtemp."),
            prop("civic.observation.place_id", "place_id", text(), false, "Place this observation is at (a station, a region, an LGA)."),
            prop("civic.observation.ts", "ts", datetime(), true, "Observation timestamp (the instant the value applies to)."),
            prop("civic.observation.value", "value", text(), true, "The observed value (numeric for most series; kept as text to also hold non-numeric series without a second field)."),
            prop("civic.observation.unit", "unit", text(), false, "e.g. gCO2/kWh, AUD/L, degC."),
            prop("civic.observation.quality", "quality", text(), false, "Source quality flag if any (verbatim from upstream)."),
            prop("civic.observation.feature_of_interest", "feature_of_interest", text(), false, "What is being observed, e.g. 'grid carbon intensity', 'air temperature'."),
        ],
        &["civic.lt.observation_place"],
    );

    let dataset = ot(
        "civic.dataset",
        "Dataset",
        "A catalogue entry — a dataset and its distributions/resources. Maps near-1:1 to DCAT (dcat:Dataset + \
         dcat:Distribution); CKAN already speaks DCAT. The 'catalogue of catalogues' and the anchor every \
         materialised fact points back to for its source.",
        vec![
            prop("civic.dataset.id", "id", text(), true, "Canonical id: dataset:<portal>:<id>, e.g. dataset:data.gov.au:abc-123."),
            prop("civic.dataset.alt_ids", "alt_ids", alt_ids(), false, "e.g. {ckan_id, dcat_uri}."),
            prop("civic.dataset.portal", "portal", text(), true, "The catalogue this came from (data.gov.au, listdata.thelist.tas.gov.au, a council CKAN, …)."),
            prop("civic.dataset.title", "title", text(), true, ""),
            prop("civic.dataset.description", "description", text(), false, ""),
            prop("civic.dataset.publisher_org_id", "publisher_org_id", text(), false, "Publishing agency, where resolvable to an Org."),
            prop("civic.dataset.publisher_name", "publisher_name", text(), false, "Publisher name as published (kept even when unresolvable to an Org)."),
            prop("civic.dataset.license", "license", text(), false, "e.g. CC-BY-4.0, CC-BY-NC, custom."),
            prop("civic.dataset.issued", "issued", datetime(), false, ""),
            prop("civic.dataset.modified", "modified", datetime(), false, ""),
            prop("civic.dataset.themes", "themes", string_array(), false, ""),
            prop("civic.dataset.keywords", "keywords", string_array(), false, ""),
            prop("civic.dataset.spatial_coverage_place_id", "spatial_coverage_place_id", text(), false, "Geographic coverage."),
            prop("civic.dataset.landing_page", "landing_page", text(), false, ""),
            prop("civic.dataset.distributions", "distributions", text(), false, "dcat:Distribution list (url/title/format/media_type/byte_size/license per entry), serialised as JSON."),
        ],
        &["civic.lt.dataset_publisher", "civic.lt.dataset_place"],
    );

    let link_types = vec![
        link(
            "civic.lt.place_parent",
            "parent",
            "civic.place",
            "civic.place",
            Cardinality::ManyToOne,
        ),
        link(
            "civic.lt.org_place",
            "registered_at",
            "civic.org",
            "civic.place",
            Cardinality::ManyToOne,
        ),
        link(
            "civic.lt.document_publisher",
            "published_by",
            "civic.document",
            "civic.org",
            Cardinality::ManyToOne,
        ),
        link(
            "civic.lt.document_author",
            "authored_by",
            "civic.document",
            "civic.person",
            Cardinality::ManyToMany,
        ),
        link(
            "civic.lt.document_subject_place",
            "about",
            "civic.document",
            "civic.place",
            Cardinality::ManyToMany,
        ),
        link(
            "civic.lt.document_dataset",
            "resource_of",
            "civic.document",
            "civic.dataset",
            Cardinality::ManyToOne,
        ),
        link(
            "civic.lt.dataset_publisher",
            "published_by",
            "civic.dataset",
            "civic.org",
            Cardinality::ManyToOne,
        ),
        link(
            "civic.lt.dataset_place",
            "covers",
            "civic.dataset",
            "civic.place",
            Cardinality::ManyToOne,
        ),
        link(
            "civic.lt.observation_place",
            "observed_at",
            "civic.observation",
            "civic.place",
            Cardinality::ManyToOne,
        ),
    ];

    Ontology {
        ontology_id: "civic".into(),
        name: "Civic".into(),
        description: "The Tasmanian/Australian open-data ontology — canonical entity model keyed on public identifiers (ABN, GNAF PID, DOI, postcode/LGA/SA2), with field-level provenance carried via `super::provenance` instead of SQL source/as_of columns.".into(),
        spaces: vec![Space { space_id: "civic".into(), name: "Civic".into(), description: "Australian open-data entities.".into(), created_at: String::new() }],
        object_types: vec![place, org, person, document, observation, dataset],
        value_types: vec![text(), number(), boolean(), date(), datetime(), alt_ids(), place_type(), doc_type(), string_array()],
        link_types,
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    }
}

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::civic_ontology;
    use crate::ontology::OntologyStore;

    #[test]
    fn the_civic_ontology_loads_into_the_store_as_rows() {
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_ontology(&civic_ontology());
        for id in [
            "civic.place",
            "civic.org",
            "civic.person",
            "civic.document",
            "civic.observation",
            "civic.dataset",
        ] {
            assert!(
                store
                    .get_row::<crate::ontology::ObjectType>("object_type", id)
                    .is_some(),
                "{id} did not land"
            );
        }
        assert!(
            !store.search_by_token("object_type", "Person").is_empty(),
            "indexed by name"
        );
    }

    #[test]
    fn every_link_an_object_names_actually_exists() {
        let ont = civic_ontology();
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
    fn person_is_the_only_pii_governed_type_today() {
        assert_eq!(super::PII_GOVERNED_OBJECT_TYPES, &["civic.person"]);
    }
}
