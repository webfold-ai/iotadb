//! The geopolity catalogue — **polity and place at every scale**, from a village to a
//! Lagrange point, as one `Ontology` value.
//!
//! Three things this module insists on, because they are the three that get collapsed
//! whenever "geography" is modelled as a single table with a `level` column:
//!
//! 1. **Containment is a link, never an enum.** There is no `AdminLevel` discriminant. There is
//!    an abstract [`geopolity.locus`] every bounded place `extends`, one root link type
//!    `geopolity.lt.contained_by` (`locus → locus`), and one concrete link per real rung
//!    (`settlement → district`, `district → province`, `province → nation`, `nation → bloc`)
//!    that `specializes` the root. Adding a rung is a row, not a migration; a traversal that
//!    walks `contained_by` walks *every* rung, including the celestial ones, because
//!    `surface_region → celestial_body` and `habitat → surface_region` specialize the same root.
//!    That is the literal meaning of "a habitat on Mars nests the way a town nests in a county".
//! 2. **A jurisdiction is not a place.** [`geopolity.jurisdiction`] is a *competence* — a body of
//!    law and the organ that exercises it. It reaches places (`geopolity.lt.jurisdiction_over`),
//!    it can reach several, several can reach one, and it can reach a region no one has
//!    sovereignty over (the whole point of the space regimes below). Modelling jurisdiction as a
//!    synonym for `nation` is what makes multi-jurisdiction corporate structure unrepresentable.
//! 3. **One company, many jurisdictions.** [`geopolity.legal_entity`] holds no jurisdiction field.
//!    Every jurisdictional fact about a company is its own row with its own validity window:
//!    [`geopolity.incorporation`] (the registration, with the registry id), [`geopolity.branch`]
//!    (the permanent establishment), [`geopolity.registered_office`],
//!    [`geopolity.tax_residence`] (with the basis under which it is claimed). A company
//!    incorporated in one place, tax-resident in a second, branched into a third and owned from a
//!    fourth is four rows, not four nullable columns.
//!
//! The celestial half is the same shape one scale out. [`geopolity.space_regime`] `extends`
//! [`geopolity.treaty_instrument`] — an Outer Space Treaty-shaped regime is a treaty instrument
//! that happens to cover loci that are not on Earth, so the parties/accession machinery is
//! reused rather than re-declared. [`geopolity.claim`] (asserted, disputed, dormant) and
//! [`geopolity.concession`] (granted, to a legal entity, by a jurisdiction) are kept apart on
//! purpose: a claim is what someone says, a concession is what someone granted, and under a
//! non-appropriation regime the first can exist without the second ever being lawful.
//!
//! **This is data.** No new structs, no Rust enums for domain values — the value sets
//! (`settlement_class`, `branch_of_state`, `entity_form`, `orbit_class`, `claim_status`,
//! `residence_basis`, …) are `FieldType::Enum` rows, the same choice `civic_ontology`'s
//! `place_type` makes and for the same reason (`foundry.rs`: "there is no `Priority` enum,
//! no `Team` struct; the shape is rows").
//!
//! Ids are prefixed `geopolity.` throughout, matching `civic.rs`'s convention (prefix ==
//! `ontology_id`), so nothing here collides with the core catalogue's generic names (`actor`,
//! `observation`, `measurement`, `forecast`, `generator`, `substation`, `instrument`,
//! `provider`) and the union's namespacing rule never has to fire.
//!
//! Deliberately NOT here: natural persons. A beneficial owner's identity is a text reference
//! (`owner_person_ref`) pointing at `civic.person`, which is the type that already carries the
//! PII governance (`civic::PII_GOVERNED_OBJECT_TYPES`). Duplicating a person type here would
//! duplicate the redaction rule, and a governance rule that exists twice is a governance rule
//! that is enforced once.

use crate::ontology::*;

/// The four spaces this catalogue partitions into. Order is the reading order: place, then who
/// governs it, then who is registered under it, then the same three one scale out.
pub const GEOPOLITY_SPACES: &[&str] = &[
    "geopolity.terrestrial",
    "geopolity.government",
    "geopolity.corporate",
    "geopolity.celestial",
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
    extends: Option<&str>,
    description: &str,
    props: Vec<PropertyType>,
    links: &[&str],
) -> ObjectType {
    ObjectType {
        object_type_id: id.to_string(),
        name: name.to_string(),
        description: description.to_string(),
        space_id: space.to_string(),
        extends: extends.map(|s| s.to_string()),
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

/// A link that specializes a broader one — the containment spine's rungs, and the treaty-party
/// rung the space regimes reuse.
fn sublink(
    id: &str,
    name: &str,
    from: &str,
    to: &str,
    card: Cardinality,
    parent: &str,
    description: &str,
) -> LinkType {
    LinkType {
        specializes: Some(parent.to_string()),
        ..link(id, name, from, to, card, description)
    }
}

fn space(id: &str, name: &str, description: &str) -> Space {
    Space {
        space_id: id.to_string(),
        name: name.to_string(),
        description: description.to_string(),
        created_at: String::new(),
    }
}

/// The geopolity ontology: administrative levels, government organs, multi-jurisdiction
/// corporate structure, and the planetary/interplanetary analogue of all three — 38 object
/// types over 4 spaces, joined by one containment spine.
///
/// See the module docs for the three modelling commitments (containment as a specializing link
/// type, jurisdiction ≠ place, one company / many jurisdictions) and for what is deliberately
/// absent (natural persons — they stay in `civic`, where the PII rule lives).
pub fn geopolity_ontology() -> Ontology {
    // ── value types ─────────────────────────────────────────────────────────
    let text = || value_type("geopolity.vt.text", "Text", FieldType::String);
    let long_text = || value_type("geopolity.vt.long_text", "Long text", FieldType::Text);
    let number = || value_type("geopolity.vt.number", "Number", FieldType::Number);
    let boolean = || value_type("geopolity.vt.boolean", "Boolean", FieldType::Boolean);
    let date = || value_type("geopolity.vt.date", "Date", FieldType::Date);
    let url = || value_type("geopolity.vt.url", "URL", FieldType::Url);
    let string_array = || {
        value_type(
            "geopolity.vt.string_array",
            "String array",
            FieldType::Array(vec![FieldType::String]),
        )
    };
    let geometry = || {
        value_type(
            "geopolity.vt.geometry",
            "Geometry (GeoJSON / body-fixed polygon, serialised as JSON text)",
            FieldType::Text,
        )
    };
    let alt_ids = || {
        value_type(
            "geopolity.vt.alt_ids",
            "Alt ids (source-scheme -> id map, as JSON)",
            FieldType::Text,
        )
    };
    let settlement_class = || {
        value_type(
            "geopolity.vt.settlement_class",
            "Settlement class",
            FieldType::Enum(vec![
                "hamlet".into(),
                "village".into(),
                "town".into(),
                "suburb".into(),
                "locality".into(),
                "unincorporated".into(),
            ]),
        )
    };
    let branch_of_state = || {
        value_type(
            "geopolity.vt.branch_of_state",
            "Branch of state",
            FieldType::Enum(vec![
                "legislative".into(),
                "executive".into(),
                "judicial".into(),
                "independent".into(),
                "advisory".into(),
            ]),
        )
    };
    let chamber = || {
        value_type(
            "geopolity.vt.chamber",
            "Chamber",
            FieldType::Enum(vec![
                "unicameral".into(),
                "lower".into(),
                "upper".into(),
                "joint".into(),
            ]),
        )
    };
    let jurisdiction_kind = || {
        value_type(
            "geopolity.vt.jurisdiction_kind",
            "Jurisdiction kind",
            FieldType::Enum(vec![
                "general".into(),
                "criminal".into(),
                "civil".into(),
                "administrative".into(),
                "constitutional".into(),
                "tax".into(),
                "corporate_registry".into(),
                "maritime".into(),
                "airspace".into(),
                "orbital".into(),
                "extraterritorial".into(),
            ]),
        )
    };
    let entity_form = || {
        value_type(
            "geopolity.vt.entity_form",
            "Legal entity form",
            FieldType::Enum(vec![
                "public_company".into(),
                "private_company".into(),
                "partnership".into(),
                "limited_partnership".into(),
                "trust".into(),
                "cooperative".into(),
                "foundation".into(),
                "sole_trader".into(),
                "state_owned".into(),
                "intergovernmental".into(),
                "other".into(),
            ]),
        )
    };
    let residence_basis = || {
        value_type(
            "geopolity.vt.residence_basis",
            "Tax residence basis",
            FieldType::Enum(vec![
                "incorporation".into(),
                "central_management_and_control".into(),
                "place_of_effective_management".into(),
                "treaty_tiebreak".into(),
                "permanent_establishment".into(),
                "elected".into(),
            ]),
        )
    };
    let body_class = || {
        value_type(
            "geopolity.vt.body_class",
            "Celestial body class",
            FieldType::Enum(vec![
                "star".into(),
                "planet".into(),
                "dwarf_planet".into(),
                "moon".into(),
                "asteroid".into(),
                "comet".into(),
                "artificial".into(),
            ]),
        )
    };
    let orbit_class = || {
        value_type(
            "geopolity.vt.orbit_class",
            "Orbital regime class",
            FieldType::Enum(vec![
                "leo".into(),
                "meo".into(),
                "geo".into(),
                "gso".into(),
                "heo".into(),
                "polar".into(),
                "sun_synchronous".into(),
                "halo".into(),
                "lagrange".into(),
                "cislunar".into(),
                "heliocentric".into(),
                "surface_proximity".into(),
            ]),
        )
    };
    let mission_phase = || {
        value_type(
            "geopolity.vt.mission_phase",
            "Mission phase",
            FieldType::Enum(vec![
                "proposed".into(),
                "manifested".into(),
                "launched".into(),
                "cruise".into(),
                "operational".into(),
                "extended".into(),
                "complete".into(),
                "lost".into(),
            ]),
        )
    };
    let instrument_status = || {
        value_type(
            "geopolity.vt.instrument_status",
            "Treaty instrument status",
            FieldType::Enum(vec![
                "draft".into(),
                "opened_for_signature".into(),
                "in_force".into(),
                "superseded".into(),
                "denounced".into(),
            ]),
        )
    };
    let claim_status = || {
        value_type(
            "geopolity.vt.claim_status",
            "Claim status",
            FieldType::Enum(vec![
                "asserted".into(),
                "recognised".into(),
                "disputed".into(),
                "dormant".into(),
                "withdrawn".into(),
                "void_under_regime".into(),
            ]),
        )
    };

    // ── §1 terrestrial: the containment spine ───────────────────────────────
    const TERRA: &str = "geopolity.terrestrial";

    let locus = ot(
        "geopolity.locus",
        "Locus",
        TERRA,
        None,
        "ABSTRACT root of the containment spine: any bounded place at any scale, terrestrial or \
         celestial. Never instantiated directly — every place type below `extends` it, which is \
         what lets one traversal of `geopolity.lt.contained_by` walk a suburb up to a bloc and a \
         habitat up to a celestial body without knowing which rung it started on. Carries only \
         what every rung genuinely has: an id, names, a boundary, a validity window.",
        vec![
            prop("geopolity.locus.id", "id", text(), true, "Canonical id: geopolity:<kind>:<scheme>:<value>, e.g. geopolity:nation:iso3166:AUS."),
            prop("geopolity.locus.alt_ids", "alt_ids", alt_ids(), false, "Crosswalk to source schemes (ISO 3166, UN M49, GNAF, NAIF/SPICE id, COSPAR)."),
            prop("geopolity.locus.name", "name", text(), true, "Common name."),
            prop("geopolity.locus.official_name", "official_name", text(), false, "Long/official form."),
            prop("geopolity.locus.boundary", "boundary", geometry(), false, "Boundary polygon. WGS-84 for Earth; body-fixed frame named in `frame` otherwise."),
            prop("geopolity.locus.frame", "frame", text(), false, "Coordinate reference: EPSG:4326 on Earth, else the body-fixed/inertial frame (IAU_MARS, J2000, …)."),
            prop("geopolity.locus.area_km2", "area_km2", number(), false, ""),
            prop("geopolity.locus.established", "established", date(), false, "When this unit came into existence."),
            prop("geopolity.locus.dissolved", "dissolved", date(), false, "When it ceased. Null = current. Boundaries change; rows are not overwritten."),
        ],
        &["geopolity.lt.contained_by"],
    );

    let settlement = ot(
        "geopolity.settlement",
        "Settlement",
        TERRA,
        Some("geopolity.locus"),
        "A town, village, hamlet, suburb or gazetted locality — the smallest inhabited rung. \
         Distinguished from `geopolity.city` by incorporation, not by size: an unincorporated \
         locality of 200,000 is a settlement, a chartered city of 400 is a city.",
        vec![
            prop("geopolity.settlement.id", "id", text(), true, ""),
            prop(
                "geopolity.settlement.settlement_class",
                "settlement_class",
                settlement_class(),
                true,
                "hamlet / village / town / suburb / locality / unincorporated.",
            ),
            prop(
                "geopolity.settlement.population",
                "population",
                number(),
                false,
                "",
            ),
            prop(
                "geopolity.settlement.population_as_of",
                "population_as_of",
                date(),
                false,
                "Census or estimate date — a population with no date is not a measurement.",
            ),
            prop(
                "geopolity.settlement.postal_codes",
                "postal_codes",
                string_array(),
                false,
                "",
            ),
            prop(
                "geopolity.settlement.centroid_lat",
                "centroid_lat",
                number(),
                false,
                "",
            ),
            prop(
                "geopolity.settlement.centroid_lon",
                "centroid_lon",
                number(),
                false,
                "",
            ),
        ],
        &[
            "geopolity.lt.settlement_in_city",
            "geopolity.lt.settlement_in_district",
        ],
    );

    let city = ot(
        "geopolity.city",
        "City",
        TERRA,
        Some("geopolity.locus"),
        "An incorporated municipality — a city, borough, or council area with its own charter and \
         its own government organs (which is why it links to a legislature and an executive of its \
         own, exactly as a nation does).",
        vec![
            prop("geopolity.city.id", "id", text(), true, ""),
            prop(
                "geopolity.city.population",
                "population",
                number(),
                false,
                "",
            ),
            prop(
                "geopolity.city.population_as_of",
                "population_as_of",
                date(),
                false,
                "",
            ),
            prop(
                "geopolity.city.incorporated",
                "incorporated",
                date(),
                false,
                "Date of municipal incorporation.",
            ),
            prop(
                "geopolity.city.charter_ref",
                "charter_ref",
                text(),
                false,
                "The instrument that incorporates it (act, charter, letters patent).",
            ),
            prop(
                "geopolity.city.capital_of_ref",
                "capital_of_ref",
                text(),
                false,
                "Locus id this city is the seat of government for, if any.",
            ),
            prop(
                "geopolity.city.centroid_lat",
                "centroid_lat",
                number(),
                false,
                "",
            ),
            prop(
                "geopolity.city.centroid_lon",
                "centroid_lon",
                number(),
                false,
                "",
            ),
        ],
        &["geopolity.lt.city_in_district"],
    );

    let district = ot(
        "geopolity.district",
        "District",
        TERRA,
        Some("geopolity.locus"),
        "The second-level administrative rung: county, district, shire, prefecture, department, \
         région-arrondissement — whatever the local word is. `level_label` carries the local word \
         so the rung stays comparable across countries without pretending the words are the same.",
        vec![
            prop("geopolity.district.id", "id", text(), true, ""),
            prop(
                "geopolity.district.level_label",
                "level_label",
                text(),
                true,
                "The local term: 'county', 'shire', 'prefecture', 'département', 'raion'.",
            ),
            prop(
                "geopolity.district.admin_code",
                "admin_code",
                text(),
                false,
                "Statistical/administrative code in its national scheme.",
            ),
            prop(
                "geopolity.district.population",
                "population",
                number(),
                false,
                "",
            ),
            prop(
                "geopolity.district.seat_locus_ref",
                "seat_locus_ref",
                text(),
                false,
                "Locus id of the administrative seat.",
            ),
        ],
        &["geopolity.lt.district_in_province"],
    );

    let province = ot(
        "geopolity.province",
        "Province",
        TERRA,
        Some("geopolity.locus"),
        "The first-level subdivision of a nation: state, province, land, canton, oblast, \
         territory. Carries `is_federated` because the difference between a federated state and a \
         delegated territory is the difference between reserved and granted power — and that \
         difference is what its jurisdiction rows will look like.",
        vec![
            prop("geopolity.province.id", "id", text(), true, ""),
            prop("geopolity.province.level_label", "level_label", text(), true, "'state', 'province', 'canton', 'oblast', 'territory'."),
            prop("geopolity.province.iso_3166_2", "iso_3166_2", text(), false, "ISO 3166-2 subdivision code."),
            prop("geopolity.province.is_federated", "is_federated", boolean(), false, "True if it holds reserved constitutional power; false if its powers are delegated and revocable."),
            prop("geopolity.province.population", "population", number(), false, ""),
            prop("geopolity.province.capital_locus_ref", "capital_locus_ref", text(), false, ""),
        ],
        &["geopolity.lt.province_in_nation"],
    );

    let nation = ot(
        "geopolity.nation",
        "Nation",
        TERRA,
        Some("geopolity.locus"),
        "A sovereign state — the rung at which treaty capacity exists. `un_member` and \
         `recognition_note` are here because sovereignty is contested in practice and the \
         catalogue must be able to hold a partially-recognised state without either endorsing or \
         erasing it.",
        vec![
            prop("geopolity.nation.id", "id", text(), true, "geopolity:nation:iso3166:<alpha3> where an alpha-3 exists."),
            prop("geopolity.nation.iso_3166_alpha2", "iso_3166_alpha2", text(), false, ""),
            prop("geopolity.nation.iso_3166_alpha3", "iso_3166_alpha3", text(), false, ""),
            prop("geopolity.nation.un_m49", "un_m49", text(), false, "UN M49 numeric code."),
            prop("geopolity.nation.un_member", "un_member", boolean(), false, ""),
            prop("geopolity.nation.recognition_note", "recognition_note", long_text(), false, "Free text on contested/partial recognition. Deliberately not an enum — the states of recognition are not a closed set."),
            prop("geopolity.nation.capital_locus_ref", "capital_locus_ref", text(), false, ""),
            prop("geopolity.nation.population", "population", number(), false, ""),
            prop("geopolity.nation.currency_code", "currency_code", text(), false, "ISO 4217."),
            prop("geopolity.nation.calling_code", "calling_code", text(), false, ""),
        ],
        &["geopolity.lt.nation_in_bloc"],
    );

    let bloc = ot(
        "geopolity.bloc",
        "Bloc",
        TERRA,
        Some("geopolity.locus"),
        "A supranational bloc: EU, ASEAN, African Union, Mercosur, or the UN itself. On the \
         containment spine because its territory genuinely is the union of its members' territory \
         — but membership is ManyToMany (`geopolity.lt.nation_in_bloc`), so a nation in three \
         blocs is three rows, not a broken tree.",
        vec![
            prop("geopolity.bloc.id", "id", text(), true, ""),
            prop("geopolity.bloc.abbreviation", "abbreviation", text(), false, "EU, AU, ASEAN, UN."),
            prop("geopolity.bloc.founded", "founded", date(), false, ""),
            prop("geopolity.bloc.seat_locus_ref", "seat_locus_ref", text(), false, "Where its institutions sit."),
            prop("geopolity.bloc.has_supranational_law", "has_supranational_law", boolean(), false, "True if its instruments bind members directly (EU regulations) rather than only by domestic enactment."),
            prop("geopolity.bloc.member_count", "member_count", number(), false, ""),
        ],
        &["geopolity.lt.bloc_founded_by"],
    );

    let electoral_division = ot(
        "geopolity.electoral_division",
        "Electoral division",
        TERRA,
        Some("geopolity.locus"),
        "A constituency / electorate / riding / district-for-voting. On the spine because it is a \
         bounded place — but it is NOT an administrative rung: it nests in a nation or province \
         while crossing district and city boundaries freely. Keeping it a locus with its own \
         containment link is what stops it being crushed into the admin hierarchy.",
        vec![
            prop("geopolity.electoral_division.id", "id", text(), true, ""),
            prop(
                "geopolity.electoral_division.division_code",
                "division_code",
                text(),
                false,
                "",
            ),
            prop(
                "geopolity.electoral_division.enrolled_voters",
                "enrolled_voters",
                number(),
                false,
                "",
            ),
            prop(
                "geopolity.electoral_division.magnitude",
                "magnitude",
                number(),
                false,
                "Seats returned. 1 = single-member.",
            ),
            prop(
                "geopolity.electoral_division.redistribution_date",
                "redistribution_date",
                date(),
                false,
                "When these boundaries took effect.",
            ),
        ],
        &["geopolity.lt.division_in_locus"],
    );

    // ── §2 government: organs, offices, jurisdictions ───────────────────────
    const GOV: &str = "geopolity.government";

    let gov_organ = ot(
        "geopolity.gov_organ",
        "Government organ",
        GOV,
        None,
        "ABSTRACT root of the state's institutions — the organ half of the catalogue, mirroring \
         `geopolity.locus`'s place half. Legislature, executive, judiciary, department and agency \
         all `extends` it, so `geopolity.lt.organ_of` (organ → locus) and \
         `geopolity.lt.exercises` (organ → jurisdiction) are each declared once and specialize \
         down, rather than being re-declared five times.",
        vec![
            prop("geopolity.gov_organ.id", "id", text(), true, ""),
            prop("geopolity.gov_organ.name", "name", text(), true, ""),
            prop(
                "geopolity.gov_organ.branch",
                "branch",
                branch_of_state(),
                true,
                "legislative / executive / judicial / independent / advisory.",
            ),
            prop(
                "geopolity.gov_organ.established",
                "established",
                date(),
                false,
                "",
            ),
            prop(
                "geopolity.gov_organ.abolished",
                "abolished",
                date(),
                false,
                "",
            ),
            prop(
                "geopolity.gov_organ.constituting_instrument",
                "constituting_instrument",
                text(),
                false,
                "The act/constitution section that creates it.",
            ),
            prop(
                "geopolity.gov_organ.seat_locus_ref",
                "seat_locus_ref",
                text(),
                false,
                "",
            ),
            prop("geopolity.gov_organ.website", "website", url(), false, ""),
        ],
        &["geopolity.lt.organ_of", "geopolity.lt.exercises"],
    );

    let jurisdiction = ot(
        "geopolity.jurisdiction",
        "Jurisdiction",
        GOV,
        None,
        "A COMPETENCE — a body of law together with the authority to apply it. NOT a place, and \
         this is the distinction the whole catalogue is built around. A jurisdiction reaches \
         places through `geopolity.lt.jurisdiction_over` (ManyToMany, so overlapping federal / \
         state / municipal competence over one town is three rows, which is what it actually is), \
         and it can reach a locus no state owns — which is how an orbital regime or a maritime \
         zone gets governed at all. `geopolity.lt.jurisdiction_parent` gives the appellate/\
         supremacy hierarchy, which is a different tree from the containment spine and is \
         deliberately not the same link.",
        vec![
            prop("geopolity.jurisdiction.id", "id", text(), true, "geopolity:jurisdiction:<scheme>:<value>."),
            prop("geopolity.jurisdiction.name", "name", text(), true, "'Commonwealth of Australia', 'State of Delaware', 'Cayman Islands (corporate)'."),
            prop("geopolity.jurisdiction.kind", "kind", jurisdiction_kind(), true, "general / criminal / tax / corporate_registry / maritime / orbital / extraterritorial / …"),
            prop("geopolity.jurisdiction.legal_system", "legal_system", text(), false, "common_law / civil_law / mixed / customary / religious — free text, because every real system is a blend."),
            prop("geopolity.jurisdiction.lei_code", "lei_code", text(), false, "GLEIF jurisdiction code where one exists."),
            prop("geopolity.jurisdiction.is_extraterritorial", "is_extraterritorial", boolean(), false, "True where the competence reaches conduct outside any locus it is sovereign over (sanctions, FCPA-style reach, flag-state rules)."),
            prop("geopolity.jurisdiction.effective_from", "effective_from", date(), false, ""),
            prop("geopolity.jurisdiction.effective_to", "effective_to", date(), false, ""),
        ],
        &["geopolity.lt.jurisdiction_over", "geopolity.lt.jurisdiction_parent"],
    );

    let legislature = ot(
        "geopolity.legislature",
        "Legislature",
        GOV,
        Some("geopolity.gov_organ"),
        "A parliament, congress, council or assembly — including a municipal council, because the \
         organ shape does not change with scale.",
        vec![
            prop("geopolity.legislature.id", "id", text(), true, ""),
            prop(
                "geopolity.legislature.chamber",
                "chamber",
                chamber(),
                true,
                "unicameral / lower / upper / joint.",
            ),
            prop("geopolity.legislature.seats", "seats", number(), false, ""),
            prop(
                "geopolity.legislature.term_length_years",
                "term_length_years",
                number(),
                false,
                "",
            ),
            prop(
                "geopolity.legislature.electoral_system",
                "electoral_system",
                text(),
                false,
                "'single-member plurality', 'STV', 'MMP', 'closed list PR'.",
            ),
            prop(
                "geopolity.legislature.next_election",
                "next_election",
                date(),
                false,
                "",
            ),
        ],
        &["geopolity.lt.legislature_of"],
    );

    let executive = ot(
        "geopolity.executive",
        "Executive",
        GOV,
        Some("geopolity.gov_organ"),
        "The governing executive: a cabinet, a ministry, a mayoralty, a commission. The rows that \
         change with an election are `geopolity.term`, not this one — the executive persists, its \
         occupants do not.",
        vec![
            prop("geopolity.executive.id", "id", text(), true, ""),
            prop(
                "geopolity.executive.head_of_government_office_ref",
                "head_of_government_office_ref",
                text(),
                false,
                "Elected-office id of the head of government.",
            ),
            prop(
                "geopolity.executive.head_of_state_office_ref",
                "head_of_state_office_ref",
                text(),
                false,
                "Separate where the roles are separate; equal where they are not.",
            ),
            prop(
                "geopolity.executive.formation_rule",
                "formation_rule",
                text(),
                false,
                "'confidence of the lower house', 'directly elected', 'appointed by the governor'.",
            ),
            prop(
                "geopolity.executive.cabinet_size",
                "cabinet_size",
                number(),
                false,
                "",
            ),
        ],
        &["geopolity.lt.executive_of"],
    );

    let judiciary = ot(
        "geopolity.judiciary",
        "Judiciary",
        GOV,
        Some("geopolity.gov_organ"),
        "A court or court system. Its `geopolity.lt.exercises` rows are the ones that matter — a \
         court's reach is its jurisdiction, and a court sitting in one locus routinely has \
         competence over several.",
        vec![
            prop("geopolity.judiciary.id", "id", text(), true, ""),
            prop("geopolity.judiciary.court_tier", "court_tier", text(), false, "'apex', 'appellate', 'first_instance', 'tribunal', 'specialist'."),
            prop("geopolity.judiciary.bench_size", "bench_size", number(), false, ""),
            prop("geopolity.judiciary.appointment_rule", "appointment_rule", text(), false, ""),
            prop("geopolity.judiciary.appeals_to_ref", "appeals_to_ref", text(), false, "Judiciary id this court appeals to, where the hierarchy is not the jurisdiction hierarchy."),
        ],
        &["geopolity.lt.judiciary_of"],
    );

    let department = ot(
        "geopolity.department",
        "Department",
        GOV,
        Some("geopolity.gov_organ"),
        "A ministry/department of state — the portfolio unit an executive is divided into.",
        vec![
            prop("geopolity.department.id", "id", text(), true, ""),
            prop(
                "geopolity.department.portfolio",
                "portfolio",
                text(),
                false,
                "'Treasury', 'Home Affairs', 'Health'.",
            ),
            prop(
                "geopolity.department.budget_currency",
                "budget_currency",
                text(),
                false,
                "ISO 4217.",
            ),
            prop(
                "geopolity.department.budget_amount",
                "budget_amount",
                number(),
                false,
                "",
            ),
            prop(
                "geopolity.department.budget_year",
                "budget_year",
                text(),
                false,
                "Fiscal year label, e.g. '2026-27'.",
            ),
            prop(
                "geopolity.department.staff_count",
                "staff_count",
                number(),
                false,
                "",
            ),
        ],
        &["geopolity.lt.department_under_executive"],
    );

    let agency = ot(
        "geopolity.agency",
        "Agency",
        GOV,
        Some("geopolity.gov_organ"),
        "A statutory authority, regulator, bureau or commission. `is_independent` is the load-\
         bearing field: an agency that cannot be directed by its department is a different animal \
         from one that can, and the difference is invisible in an org chart.",
        vec![
            prop("geopolity.agency.id", "id", text(), true, ""),
            prop(
                "geopolity.agency.agency_kind",
                "agency_kind",
                text(),
                false,
                "'regulator', 'statistical', 'registry', 'security', 'space', 'revenue'.",
            ),
            prop(
                "geopolity.agency.is_independent",
                "is_independent",
                boolean(),
                false,
                "True where the parent department cannot lawfully direct its decisions.",
            ),
            prop(
                "geopolity.agency.enabling_act",
                "enabling_act",
                text(),
                false,
                "",
            ),
            prop(
                "geopolity.agency.head_office_locus_ref",
                "head_office_locus_ref",
                text(),
                false,
                "",
            ),
        ],
        &["geopolity.lt.agency_under_department"],
    );

    let elected_office = ot(
        "geopolity.elected_office",
        "Elected office",
        GOV,
        None,
        "A SEAT, not a person: 'Mayor of Hobart', 'Member for Denison', 'Chief Justice'. The seat \
         persists across occupants; each occupancy is a `geopolity.term`. Appointed offices live \
         here too (`selection_method` says how it is filled) because the seat/occupancy split is \
         the same either way.",
        vec![
            prop("geopolity.elected_office.id", "id", text(), true, ""),
            prop("geopolity.elected_office.title", "title", text(), true, ""),
            prop("geopolity.elected_office.selection_method", "selection_method", text(), false, "'direct_election', 'indirect_election', 'appointment', 'hereditary', 'ex_officio'."),
            prop("geopolity.elected_office.term_length_years", "term_length_years", number(), false, ""),
            prop("geopolity.elected_office.term_limit", "term_limit", number(), false, "Maximum consecutive terms; null = none."),
            prop("geopolity.elected_office.created", "created", date(), false, ""),
            prop("geopolity.elected_office.abolished", "abolished", date(), false, ""),
        ],
        &["geopolity.lt.office_in_organ", "geopolity.lt.office_for_division"],
    );

    let term = ot(
        "geopolity.term",
        "Term",
        GOV,
        None,
        "One occupancy of one office over one interval — the join row that makes 'who holds this' \
         a time-series rather than a mutable field. The occupant is a text reference to a \
         `civic.person` id, not a person row here: the PII rule lives in exactly one place and \
         this catalogue does not copy it.",
        vec![
            prop("geopolity.term.id", "id", text(), true, "geopolity:term:<office-id>:<start-date>."),
            prop("geopolity.term.holder_person_ref", "holder_person_ref", text(), false, "civic.person id of the occupant. See civic::PII_GOVERNED_OBJECT_TYPES — redaction is governed there."),
            prop("geopolity.term.started", "started", date(), true, ""),
            prop("geopolity.term.ended", "ended", date(), false, "Null = incumbent."),
            prop("geopolity.term.end_reason", "end_reason", text(), false, "'term_expiry', 'resignation', 'defeat', 'removal', 'death', 'abolition'."),
            prop("geopolity.term.party", "party", text(), false, "Party label as published at the time."),
            prop("geopolity.term.acting", "acting", boolean(), false, "True for acting/interim occupancy."),
        ],
        &["geopolity.lt.term_of_office"],
    );

    let treaty_instrument = ot(
        "geopolity.treaty_instrument",
        "Treaty instrument",
        GOV,
        None,
        "The signed text itself — a treaty, convention, protocol or founding charter. Separate \
         from `geopolity.treaty_org` because instruments outlive and outnumber organisations: a \
         treaty can create no organisation, and an organisation can rest on a stack of amending \
         protocols. `geopolity.space_regime` extends this type rather than restating it.",
        vec![
            prop("geopolity.treaty_instrument.id", "id", text(), true, ""),
            prop(
                "geopolity.treaty_instrument.title",
                "title",
                text(),
                true,
                "",
            ),
            prop(
                "geopolity.treaty_instrument.short_name",
                "short_name",
                text(),
                false,
                "'Outer Space Treaty', 'UNCLOS', 'Treaty of Rome'.",
            ),
            prop(
                "geopolity.treaty_instrument.status",
                "status",
                instrument_status(),
                true,
                "draft / opened_for_signature / in_force / superseded / denounced.",
            ),
            prop(
                "geopolity.treaty_instrument.opened_for_signature",
                "opened_for_signature",
                date(),
                false,
                "",
            ),
            prop(
                "geopolity.treaty_instrument.entered_into_force",
                "entered_into_force",
                date(),
                false,
                "",
            ),
            prop(
                "geopolity.treaty_instrument.depositary_ref",
                "depositary_ref",
                text(),
                false,
                "Organ or organisation holding the instrument and its accessions.",
            ),
            prop(
                "geopolity.treaty_instrument.party_count",
                "party_count",
                number(),
                false,
                "",
            ),
            prop(
                "geopolity.treaty_instrument.amends_ref",
                "amends_ref",
                text(),
                false,
                "Instrument id this one amends or supersedes.",
            ),
            prop(
                "geopolity.treaty_instrument.text_url",
                "text_url",
                url(),
                false,
                "",
            ),
        ],
        &["geopolity.lt.instrument_party"],
    );

    let treaty_org = ot(
        "geopolity.treaty_org",
        "Treaty organisation",
        GOV,
        None,
        "An organisation constituted by treaty: UN, NATO, WTO, ITU, IAEA, ICAO. Not on the \
         containment spine — it has members, not territory, and conflating the two is what makes \
         'is this country in NATO' unanswerable in the same query as 'is this town in that \
         county'. Members are nations; the constituting text is a treaty instrument.",
        vec![
            prop("geopolity.treaty_org.id", "id", text(), true, ""),
            prop("geopolity.treaty_org.name", "name", text(), true, ""),
            prop(
                "geopolity.treaty_org.abbreviation",
                "abbreviation",
                text(),
                false,
                "",
            ),
            prop("geopolity.treaty_org.founded", "founded", date(), false, ""),
            prop(
                "geopolity.treaty_org.headquarters_locus_ref",
                "headquarters_locus_ref",
                text(),
                false,
                "",
            ),
            prop(
                "geopolity.treaty_org.mandate",
                "mandate",
                long_text(),
                false,
                "",
            ),
            prop(
                "geopolity.treaty_org.member_count",
                "member_count",
                number(),
                false,
                "",
            ),
            prop(
                "geopolity.treaty_org.decision_rule",
                "decision_rule",
                text(),
                false,
                "'consensus', 'qualified majority', 'one state one vote', 'weighted'.",
            ),
        ],
        &[
            "geopolity.lt.treaty_org_member",
            "geopolity.lt.treaty_org_constituted_by",
        ],
    );

    // ── §3 corporate: one company, many jurisdictions ───────────────────────
    const CORP: &str = "geopolity.corporate";

    let legal_entity = ot(
        "geopolity.legal_entity",
        "Legal entity",
        CORP,
        None,
        "A company, partnership, trust or foundation — a legal person. Note what is NOT here: no \
         jurisdiction field, no registration number, no address. Every one of those is \
         jurisdiction-relative and gets its own dated row (`geopolity.incorporation`, \
         `geopolity.registered_office`, `geopolity.tax_residence`, `geopolity.branch`). The LEI \
         is here because it is the one identifier that is deliberately global.",
        vec![
            prop("geopolity.legal_entity.id", "id", text(), true, "geopolity:entity:lei:<lei> where an LEI exists, else geopolity:entity:<registry>:<number>."),
            prop("geopolity.legal_entity.alt_ids", "alt_ids", alt_ids(), false, "{lei, abn, acn, ein, crn, duns, …} — the crosswalk, since every jurisdiction mints its own."),
            prop("geopolity.legal_entity.legal_name", "legal_name", text(), true, ""),
            prop("geopolity.legal_entity.trading_names", "trading_names", string_array(), false, ""),
            prop("geopolity.legal_entity.entity_form", "entity_form", entity_form(), false, "public_company / private_company / partnership / trust / state_owned / …"),
            prop("geopolity.legal_entity.lei", "lei", text(), false, "ISO 17442 Legal Entity Identifier."),
            prop("geopolity.legal_entity.status", "status", text(), false, "'active', 'in_liquidation', 'deregistered', 'merged', 'dormant'."),
            prop("geopolity.legal_entity.industry_code", "industry_code", text(), false, "ANZSIC/NAICS/NACE code, scheme named in `industry_scheme`."),
            prop("geopolity.legal_entity.industry_scheme", "industry_scheme", text(), false, ""),
            prop("geopolity.legal_entity.website", "website", url(), false, ""),
            prop("geopolity.legal_entity.employee_count", "employee_count", number(), false, ""),
        ],
        &["geopolity.lt.parent_entity"],
    );

    let registry = ot(
        "geopolity.registry",
        "Registry",
        CORP,
        None,
        "The register itself — ASIC, Companies House, Delaware Division of Corporations, the \
         GLEIF LOU. A registry belongs to exactly one jurisdiction, which is what makes an \
         incorporation row's jurisdiction derivable and checkable rather than asserted twice.",
        vec![
            prop("geopolity.registry.id", "id", text(), true, ""),
            prop("geopolity.registry.name", "name", text(), true, ""),
            prop("geopolity.registry.operator_organ_ref", "operator_organ_ref", text(), false, "The agency or department that runs it."),
            prop("geopolity.registry.identifier_scheme", "identifier_scheme", text(), false, "Name of the number it mints: 'ACN', 'CRN', 'EIN', 'file_number'."),
            prop("geopolity.registry.identifier_pattern", "identifier_pattern", text(), false, "Format of that number, as a regex string (carried as text — see civic.rs on why patterns ride in fields, not in a new FieldConstraint wiring)."),
            prop("geopolity.registry.public_search_url", "public_search_url", url(), false, ""),
            prop("geopolity.registry.bulk_data_available", "bulk_data_available", boolean(), false, ""),
        ],
        &["geopolity.lt.registry_jurisdiction"],
    );

    let incorporation = ot(
        "geopolity.incorporation",
        "Incorporation",
        CORP,
        None,
        "THE multi-jurisdiction pivot: one entity's registration in one jurisdiction, with the \
         number that jurisdiction gave it and the dates it was valid. A company incorporated in \
         Delaware, redomiciled to Singapore and registered as a foreign company in Australia is \
         three rows of this type — not one row with three columns, and not three companies.",
        vec![
            prop("geopolity.incorporation.id", "id", text(), true, "geopolity:incorporation:<registry>:<number>."),
            prop("geopolity.incorporation.registry_number", "registry_number", text(), true, "The filing/registry id as issued — the ACN, CRN, file number."),
            prop("geopolity.incorporation.registered_name", "registered_name", text(), false, "The name on THIS register, which need not match the entity's legal_name elsewhere."),
            prop("geopolity.incorporation.incorporation_date", "incorporation_date", date(), false, ""),
            prop("geopolity.incorporation.deregistration_date", "deregistration_date", date(), false, ""),
            prop("geopolity.incorporation.is_primary", "is_primary", boolean(), false, "True for the jurisdiction of origin; false for foreign/branch registrations."),
            prop("geopolity.incorporation.redomiciled_from_ref", "redomiciled_from_ref", text(), false, "Prior incorporation id, where the entity moved rather than re-registered."),
            prop("geopolity.incorporation.status", "status", text(), false, "Register-specific status verbatim."),
        ],
        &[
            "geopolity.lt.incorporation_of",
            "geopolity.lt.incorporated_in",
            "geopolity.lt.incorporation_registry",
        ],
    );

    let branch = ot(
        "geopolity.branch",
        "Branch",
        CORP,
        None,
        "A branch or permanent establishment: presence in a jurisdiction without a separate legal \
         person there. The tax consequence is the reason it is its own type — a PE creates \
         taxable presence that an incorporation row does not, and a subsidiary creates a separate \
         entity that neither does.",
        vec![
            prop("geopolity.branch.id", "id", text(), true, ""),
            prop(
                "geopolity.branch.branch_number",
                "branch_number",
                text(),
                false,
                "Foreign-company registration number (ARBN and its analogues).",
            ),
            prop(
                "geopolity.branch.is_permanent_establishment",
                "is_permanent_establishment",
                boolean(),
                false,
                "Whether it meets the PE threshold under the applicable treaty.",
            ),
            prop("geopolity.branch.opened", "opened", date(), false, ""),
            prop("geopolity.branch.closed", "closed", date(), false, ""),
            prop(
                "geopolity.branch.local_agent_ref",
                "local_agent_ref",
                text(),
                false,
                "Local agent / responsible person, where the jurisdiction requires one.",
            ),
        ],
        &[
            "geopolity.lt.branch_of",
            "geopolity.lt.branch_jurisdiction",
            "geopolity.lt.branch_at",
        ],
    );

    let registered_office = ot(
        "geopolity.registered_office",
        "Registered office",
        CORP,
        None,
        "The address of record in one jurisdiction — the place service of process is valid. \
         Distinct from the head office and from any operating site, and often a service provider's \
         address, which is exactly why it is modelled and why `is_service_address` exists.",
        vec![
            prop("geopolity.registered_office.id", "id", text(), true, ""),
            prop("geopolity.registered_office.address_text", "address_text", long_text(), false, "As filed, unnormalised."),
            prop("geopolity.registered_office.is_service_address", "is_service_address", boolean(), false, "True where it is an agent's/provider's address rather than the entity's own premises."),
            prop("geopolity.registered_office.effective_from", "effective_from", date(), false, ""),
            prop("geopolity.registered_office.effective_to", "effective_to", date(), false, ""),
        ],
        &[
            "geopolity.lt.office_of_entity",
            "geopolity.lt.office_jurisdiction",
            "geopolity.lt.office_at",
        ],
    );

    let tax_residence = ot(
        "geopolity.tax_residence",
        "Tax residence",
        CORP,
        None,
        "A claim of tax residence in one jurisdiction for one period, WITH THE BASIS on which it \
         is claimed. Dual residence is normal and is two rows; a treaty tiebreak that resolves it \
         is a third row with basis `treaty_tiebreak`. Collapsing this to a single field on the \
         entity is the modelling error that makes cross-border tax structure unrepresentable.",
        vec![
            prop("geopolity.tax_residence.id", "id", text(), true, ""),
            prop("geopolity.tax_residence.basis", "basis", residence_basis(), true, "incorporation / central_management_and_control / place_of_effective_management / treaty_tiebreak / permanent_establishment / elected."),
            prop("geopolity.tax_residence.tax_id", "tax_id", text(), false, "TFN/EIN/VAT/UTR as issued by that jurisdiction."),
            prop("geopolity.tax_residence.effective_from", "effective_from", date(), false, ""),
            prop("geopolity.tax_residence.effective_to", "effective_to", date(), false, ""),
            prop("geopolity.tax_residence.contested", "contested", boolean(), false, "True where the jurisdiction and the entity disagree about residence."),
            prop("geopolity.tax_residence.treaty_instrument_ref", "treaty_instrument_ref", text(), false, "The DTA relied on, where basis = treaty_tiebreak."),
        ],
        &[
            "geopolity.lt.tax_residence_entity",
            "geopolity.lt.tax_residence_jurisdiction",
        ],
    );

    let shareholding = ot(
        "geopolity.shareholding",
        "Shareholding",
        CORP,
        None,
        "A direct, legal holding of one entity in another — the share register's view. Kept apart \
         from `geopolity.beneficial_owner` because the two answer different questions: this one is \
         who is on the register, that one is who ultimately controls. In a chain of nominees they \
         disagree, and that disagreement is the finding.",
        vec![
            prop("geopolity.shareholding.id", "id", text(), true, ""),
            prop(
                "geopolity.shareholding.percent",
                "percent",
                number(),
                false,
                "Percentage of the class held, 0–100.",
            ),
            prop(
                "geopolity.shareholding.share_class",
                "share_class",
                text(),
                false,
                "'ordinary', 'preference', 'A', 'golden'.",
            ),
            prop(
                "geopolity.shareholding.voting_percent",
                "voting_percent",
                number(),
                false,
                "Voting power, which differs from economic interest under dual-class structures.",
            ),
            prop(
                "geopolity.shareholding.is_nominee",
                "is_nominee",
                boolean(),
                false,
                "True where the registered holder holds for another.",
            ),
            prop("geopolity.shareholding.as_of", "as_of", date(), false, ""),
        ],
        &[
            "geopolity.lt.shareholding_holder",
            "geopolity.lt.shareholding_issuer",
        ],
    );

    let beneficial_owner = ot(
        "geopolity.beneficial_owner",
        "Beneficial owner",
        CORP,
        None,
        "A UBO disclosure: ultimate control of an entity, as declared under one jurisdiction's \
         beneficial-ownership regime. The owner is a text reference to a `civic.person` id, never \
         a person row here — the PII governance stays in one module. `control_means` is here \
         because control is not only shares: a golden share, a trust deed or a board appointment \
         right is control with no percentage attached.",
        vec![
            prop("geopolity.beneficial_owner.id", "id", text(), true, ""),
            prop("geopolity.beneficial_owner.owner_person_ref", "owner_person_ref", text(), false, "civic.person id. PII-governed there; not duplicated here."),
            prop("geopolity.beneficial_owner.owner_entity_ref", "owner_entity_ref", text(), false, "Where the declared owner is itself an entity (an incomplete disclosure — worth flagging, not hiding)."),
            prop("geopolity.beneficial_owner.percent", "percent", number(), false, "Declared ultimate interest, 0–100."),
            prop("geopolity.beneficial_owner.control_means", "control_means", text(), false, "'shares', 'voting_rights', 'board_appointment', 'trust_settlor', 'significant_influence', 'golden_share'."),
            prop("geopolity.beneficial_owner.declared_on", "declared_on", date(), false, ""),
            prop("geopolity.beneficial_owner.chain_depth", "chain_depth", number(), false, "Number of intermediate entities between the declared owner and the entity."),
        ],
        &["geopolity.lt.ubo_of", "geopolity.lt.ubo_regime"],
    );

    let registry_filing = ot(
        "geopolity.registry_filing",
        "Registry filing",
        CORP,
        None,
        "One document lodged with one registry — an annual return, a change of officers, a \
         charge, a merger. The audit trail behind every other corporate row: an incorporation or \
         an office change that no filing supports is an assertion, not a record.",
        vec![
            prop("geopolity.registry_filing.id", "id", text(), true, ""),
            prop(
                "geopolity.registry_filing.form_code",
                "form_code",
                text(),
                false,
                "Registry's own form identifier: '484', 'CS01', '10-K'.",
            ),
            prop(
                "geopolity.registry_filing.form_name",
                "form_name",
                text(),
                false,
                "",
            ),
            prop(
                "geopolity.registry_filing.lodged_on",
                "lodged_on",
                date(),
                true,
                "",
            ),
            prop(
                "geopolity.registry_filing.period_end",
                "period_end",
                date(),
                false,
                "Reporting period the filing covers, where it covers one.",
            ),
            prop(
                "geopolity.registry_filing.document_url",
                "document_url",
                url(),
                false,
                "",
            ),
            prop(
                "geopolity.registry_filing.is_late",
                "is_late",
                boolean(),
                false,
                "",
            ),
        ],
        &["geopolity.lt.filing_entity", "geopolity.lt.filing_registry"],
    );

    // ── §4 celestial: the same spine, one scale out ─────────────────────────
    const CELES: &str = "geopolity.celestial";

    let celestial_body = ot(
        "geopolity.celestial_body",
        "Celestial body",
        CELES,
        Some("geopolity.locus"),
        "A star, planet, moon, asteroid or comet — and on the containment spine, because a moon \
         nests under its primary the way a district nests under a province. \
         `geopolity.lt.body_orbits` specializes `contained_by` for exactly that reason: one \
         traversal, every scale.",
        vec![
            prop("geopolity.celestial_body.id", "id", text(), true, "geopolity:body:naif:<naif-id> where one exists, else geopolity:body:mpc:<designation>."),
            prop("geopolity.celestial_body.body_class", "body_class", body_class(), true, "star / planet / dwarf_planet / moon / asteroid / comet / artificial."),
            prop("geopolity.celestial_body.naif_id", "naif_id", text(), false, "NAIF/SPICE integer id."),
            prop("geopolity.celestial_body.mean_radius_km", "mean_radius_km", number(), false, ""),
            prop("geopolity.celestial_body.mass_kg", "mass_kg", number(), false, ""),
            prop("geopolity.celestial_body.surface_gravity_ms2", "surface_gravity_ms2", number(), false, ""),
            prop("geopolity.celestial_body.rotation_period_h", "rotation_period_h", number(), false, ""),
            prop("geopolity.celestial_body.semi_major_axis_km", "semi_major_axis_km", number(), false, "Of its own orbit about its primary."),
            prop("geopolity.celestial_body.body_fixed_frame", "body_fixed_frame", text(), false, "IAU_EARTH, IAU_MARS, … — the frame surface regions on it are expressed in."),
            prop("geopolity.celestial_body.has_atmosphere", "has_atmosphere", boolean(), false, ""),
        ],
        &["geopolity.lt.body_orbits"],
    );

    let orbital_region = ot(
        "geopolity.orbital_region",
        "Orbital region",
        CELES,
        Some("geopolity.locus"),
        "A named region of space around a body: LEO, GEO, a sun-synchronous shell, a halo orbit, \
         an Earth-Moon Lagrange point, the cislunar volume. A locus with no surface and no \
         sovereign — which is precisely why it needs a regime and a jurisdiction of its own, and \
         why `geopolity.jurisdiction` had to stop meaning 'a country'.",
        vec![
            prop("geopolity.orbital_region.id", "id", text(), true, ""),
            prop("geopolity.orbital_region.orbit_class", "orbit_class", orbit_class(), true, "leo / meo / geo / gso / heo / polar / sun_synchronous / halo / lagrange / cislunar / heliocentric / surface_proximity."),
            prop("geopolity.orbital_region.altitude_min_km", "altitude_min_km", number(), false, "Inner bound above the primary's mean radius."),
            prop("geopolity.orbital_region.altitude_max_km", "altitude_max_km", number(), false, ""),
            prop("geopolity.orbital_region.inclination_min_deg", "inclination_min_deg", number(), false, ""),
            prop("geopolity.orbital_region.inclination_max_deg", "inclination_max_deg", number(), false, ""),
            prop("geopolity.orbital_region.lagrange_point", "lagrange_point", text(), false, "'L1'…'L5', where orbit_class = lagrange."),
            prop("geopolity.orbital_region.slot_allocation_body", "slot_allocation_body", text(), false, "The organ that allocates positions here (ITU for GSO slots), where any does."),
            prop("geopolity.orbital_region.debris_index", "debris_index", number(), false, "Tracked-object density, source named in provenance."),
        ],
        &["geopolity.lt.orbital_region_around"],
    );

    let surface_region = ot(
        "geopolity.surface_region",
        "Surface region",
        CELES,
        Some("geopolity.locus"),
        "A named region on a body's surface: a mare, a crater, a landing ellipse, a resource \
         province, a designated protection zone. The direct analogue of a district, on the same \
         spine — `geopolity.lt.surface_region_on` specializes `contained_by`, so a habitat inside \
         it inherits the whole chain up to the Sun.",
        vec![
            prop("geopolity.surface_region.id", "id", text(), true, ""),
            prop("geopolity.surface_region.region_kind", "region_kind", text(), false, "'mare', 'crater', 'basin', 'landing_ellipse', 'resource_province', 'protected_zone', 'safety_zone'."),
            prop("geopolity.surface_region.iau_name", "iau_name", text(), false, "IAU-approved feature name, where one exists."),
            prop("geopolity.surface_region.center_lat_deg", "center_lat_deg", number(), false, "Planetocentric latitude in the body's fixed frame."),
            prop("geopolity.surface_region.center_lon_deg", "center_lon_deg", number(), false, ""),
            prop("geopolity.surface_region.elevation_m", "elevation_m", number(), false, "Relative to the body's reference datum."),
            prop("geopolity.surface_region.illumination_fraction", "illumination_fraction", number(), false, "Annual mean — the field that decides polar-site value."),
            prop("geopolity.surface_region.resource_note", "resource_note", long_text(), false, "Known/inferred volatiles or minerals, with the observation behind the claim."),
        ],
        &["geopolity.lt.surface_region_on"],
    );

    let habitat = ot(
        "geopolity.habitat",
        "Habitat",
        CELES,
        Some("geopolity.locus"),
        "A station, base, outpost or habitat — crewed or not. The far end of the spine: a habitat \
         in a surface region, in a body, orbiting a primary, is the same walk as a suburb in a \
         city, in a district, in a province. It has an operator (a legal entity) and it sits under \
         a jurisdiction that is usually NOT the jurisdiction of the ground beneath it, which is \
         the whole reason jurisdiction and place are two types.",
        vec![
            prop("geopolity.habitat.id", "id", text(), true, ""),
            prop("geopolity.habitat.habitat_kind", "habitat_kind", text(), false, "'orbital_station', 'surface_base', 'depot', 'relay', 'rover_outpost'."),
            prop("geopolity.habitat.crew_capacity", "crew_capacity", number(), false, "0 for uncrewed."),
            prop("geopolity.habitat.pressurised_volume_m3", "pressurised_volume_m3", number(), false, ""),
            prop("geopolity.habitat.commissioned", "commissioned", date(), false, ""),
            prop("geopolity.habitat.decommissioned", "decommissioned", date(), false, ""),
            prop("geopolity.habitat.registry_state_ref", "registry_state_ref", text(), false, "Nation id of the state of registry — the flag-state analogue, which is what actually carries jurisdiction over the module."),
            prop("geopolity.habitat.power_kw", "power_kw", number(), false, ""),
        ],
        &[
            "geopolity.lt.habitat_in_surface_region",
            "geopolity.lt.habitat_in_orbital_region",
            "geopolity.lt.habitat_operator",
        ],
    );

    let launch_site = ot(
        "geopolity.launch_site",
        "Launch site",
        CELES,
        Some("geopolity.locus"),
        "A spaceport or launch complex, on any body. On the spine through the surface region it \
         occupies, which is how a site inherits both the terrestrial chain (a range in a district \
         in a province) and the celestial one — the two are the same chain.",
        vec![
            prop("geopolity.launch_site.id", "id", text(), true, ""),
            prop("geopolity.launch_site.site_code", "site_code", text(), false, "COSPAR/ Launch site designator."),
            prop("geopolity.launch_site.latitude_deg", "latitude_deg", number(), false, "Determines the cheapest reachable inclinations."),
            prop("geopolity.launch_site.longitude_deg", "longitude_deg", number(), false, ""),
            prop("geopolity.launch_site.pad_count", "pad_count", number(), false, ""),
            prop("geopolity.launch_site.azimuth_min_deg", "azimuth_min_deg", number(), false, "Permitted launch azimuth window — a range-safety and overflight constraint, i.e. a jurisdictional one."),
            prop("geopolity.launch_site.azimuth_max_deg", "azimuth_max_deg", number(), false, ""),
            prop("geopolity.launch_site.operator_entity_ref", "operator_entity_ref", text(), false, ""),
            prop("geopolity.launch_site.first_launch", "first_launch", date(), false, ""),
        ],
        &["geopolity.lt.launch_site_in"],
    );

    let mission = ot(
        "geopolity.mission",
        "Mission",
        CELES,
        None,
        "A flight or campaign: operator, vehicle, destination, phase. Not a locus — a mission \
         moves, and the things it touches are its links (launch site, transit window, one or more \
         destination loci). Its operator can be an agency or a company, and that is two links \
         rather than one polymorphic field, because the governance consequences differ.",
        vec![
            prop("geopolity.mission.id", "id", text(), true, ""),
            prop("geopolity.mission.name", "name", text(), true, ""),
            prop("geopolity.mission.cospar_id", "cospar_id", text(), false, "International designator."),
            prop("geopolity.mission.phase", "phase", mission_phase(), true, "proposed / manifested / launched / cruise / operational / extended / complete / lost."),
            prop("geopolity.mission.vehicle", "vehicle", text(), false, "Launch vehicle."),
            prop("geopolity.mission.launch_date", "launch_date", date(), false, ""),
            prop("geopolity.mission.arrival_date", "arrival_date", date(), false, ""),
            prop("geopolity.mission.end_date", "end_date", date(), false, ""),
            prop("geopolity.mission.crewed", "crewed", boolean(), false, ""),
            prop("geopolity.mission.payload_mass_kg", "payload_mass_kg", number(), false, ""),
            prop("geopolity.mission.registry_state_ref", "registry_state_ref", text(), false, "Launching state under the Registration Convention — the row that decides who is liable."),
        ],
        &[
            "geopolity.lt.mission_operator_entity",
            "geopolity.lt.mission_operator_agency",
            "geopolity.lt.mission_from_site",
            "geopolity.lt.mission_destination",
            "geopolity.lt.mission_window",
        ],
    );

    let transit_window = ot(
        "geopolity.transit_window",
        "Transit window",
        CELES,
        None,
        "A departure window between two bodies — the synodic constraint that makes interplanetary \
         governance episodic rather than continuous. Modelled because a right that must be \
         exercised within a window is a different right from one that need not, and a concession \
         over a Mars region is worth what the next window makes reachable.",
        vec![
            prop("geopolity.transit_window.id", "id", text(), true, ""),
            prop("geopolity.transit_window.opens", "opens", date(), true, ""),
            prop(
                "geopolity.transit_window.closes",
                "closes",
                date(),
                true,
                "",
            ),
            prop(
                "geopolity.transit_window.transfer_type",
                "transfer_type",
                text(),
                false,
                "'hohmann', 'ballistic', 'low_thrust', 'gravity_assist', 'free_return'.",
            ),
            prop(
                "geopolity.transit_window.delta_v_km_s",
                "delta_v_km_s",
                number(),
                false,
                "Characteristic energy cost for the window.",
            ),
            prop(
                "geopolity.transit_window.transit_days",
                "transit_days",
                number(),
                false,
                "",
            ),
            prop(
                "geopolity.transit_window.synodic_period_days",
                "synodic_period_days",
                number(),
                false,
                "Interval to the next equivalent window.",
            ),
        ],
        &[
            "geopolity.lt.window_origin",
            "geopolity.lt.window_destination",
        ],
    );

    let space_regime = ot(
        "geopolity.space_regime",
        "Space regime",
        CELES,
        Some("geopolity.treaty_instrument"),
        "The governance analogue for loci no state owns — an Outer Space Treaty-shaped instrument, \
         a Moon Agreement, a Registration Convention, an Artemis-Accords-shaped arrangement, or an \
         ITU radio regulation. It `extends geopolity.treaty_instrument` because that is exactly \
         what it is: the parties, entry-into-force and depositary machinery are inherited, and only \
         the space-specific fields are added. `non_appropriation` is the field that makes a \
         `geopolity.claim` over a covered locus resolvable as `void_under_regime` rather than \
         merely disputed.",
        vec![
            prop("geopolity.space_regime.id", "id", text(), true, ""),
            prop("geopolity.space_regime.non_appropriation", "non_appropriation", boolean(), false, "True where the instrument forbids national appropriation of the loci it covers (OST Art. II shape)."),
            prop("geopolity.space_regime.permits_resource_use", "permits_resource_use", boolean(), false, "Whether extraction is permitted despite non-appropriation — the live disagreement between instruments."),
            prop("geopolity.space_regime.liability_rule", "liability_rule", text(), false, "'launching_state_absolute', 'fault_based', 'none'."),
            prop("geopolity.space_regime.registration_required", "registration_required", boolean(), false, ""),
            prop("geopolity.space_regime.dispute_forum", "dispute_forum", text(), false, "Where a dispute under it is heard, where the instrument names one."),
            prop("geopolity.space_regime.safety_zone_rule", "safety_zone_rule", long_text(), false, "How the instrument treats exclusion/safety zones around operations — the mechanism by which de facto tenure appears under a de jure non-appropriation rule."),
        ],
        &["geopolity.lt.regime_covers", "geopolity.lt.regime_party"],
    );

    let claim = ot(
        "geopolity.claim",
        "Claim",
        CELES,
        None,
        "An ASSERTED interest over a locus — sovereignty, priority of discovery, a safety zone, a \
         historic title. What someone says, not what someone granted (that is \
         `geopolity.concession`). Terrestrial claims belong here too: a disputed border and a \
         disputed crater are the same object under different regimes, and modelling them once is \
         the point of keeping the spine unified.",
        vec![
            prop("geopolity.claim.id", "id", text(), true, ""),
            prop("geopolity.claim.claim_kind", "claim_kind", text(), false, "'sovereignty', 'priority', 'safety_zone', 'historic_title', 'resource_priority', 'overflight'."),
            prop("geopolity.claim.status", "status", claim_status(), true, "asserted / recognised / disputed / dormant / withdrawn / void_under_regime."),
            prop("geopolity.claim.asserted_on", "asserted_on", date(), false, ""),
            prop("geopolity.claim.basis", "basis", long_text(), false, "The stated legal or factual basis."),
            prop("geopolity.claim.counter_claim_refs", "counter_claim_refs", string_array(), false, "Claim ids over the same locus that contradict this one."),
            prop("geopolity.claim.recognising_nation_refs", "recognising_nation_refs", string_array(), false, "Nations recognising it — recognition is a list, never a boolean."),
        ],
        &[
            "geopolity.lt.claim_over",
            "geopolity.lt.claim_by",
            "geopolity.lt.claim_under_regime",
        ],
    );

    let concession = ot(
        "geopolity.concession",
        "Concession",
        CELES,
        None,
        "A GRANTED right to use a locus: a mining lease, a spectrum/orbital-slot allocation, a \
         landing licence, a surface tenure. Granted BY a jurisdiction TO a legal entity, over a \
         locus — three links, which together make the awkward case expressible: a jurisdiction \
         granting a concession over a locus it has no recognised claim to.",
        vec![
            prop("geopolity.concession.id", "id", text(), true, ""),
            prop(
                "geopolity.concession.concession_kind",
                "concession_kind",
                text(),
                false,
                "'mining', 'spectrum', 'orbital_slot', 'landing', 'surface_tenure', 'transit'.",
            ),
            prop(
                "geopolity.concession.reference",
                "reference",
                text(),
                false,
                "Licence/lease number as issued.",
            ),
            prop(
                "geopolity.concession.granted_on",
                "granted_on",
                date(),
                false,
                "",
            ),
            prop(
                "geopolity.concession.expires_on",
                "expires_on",
                date(),
                false,
                "",
            ),
            prop(
                "geopolity.concession.exclusive",
                "exclusive",
                boolean(),
                false,
                "",
            ),
            prop(
                "geopolity.concession.royalty_note",
                "royalty_note",
                long_text(),
                false,
                "Consideration owed to the granting jurisdiction.",
            ),
            prop(
                "geopolity.concession.conditions",
                "conditions",
                long_text(),
                false,
                "Work programme, reversion and compliance conditions.",
            ),
        ],
        &[
            "geopolity.lt.concession_over",
            "geopolity.lt.concession_holder",
            "geopolity.lt.concession_granted_by",
        ],
    );

    // ── link types ──────────────────────────────────────────────────────────
    //
    // The spine first. `geopolity.lt.contained_by` is the root every rung specializes; walking it
    // transitively (see `super::reasoning`) is a single traversal from a suburb to a bloc or from
    // a habitat to the Sun.
    let link_types = vec![
        link(
            "geopolity.lt.contained_by",
            "contained_by",
            "geopolity.locus",
            "geopolity.locus",
            Cardinality::ManyToOne,
            "ROOT of the containment spine. Every concrete rung below specializes this one; nothing instantiates it directly.",
        ),
        sublink("geopolity.lt.settlement_in_city", "contained_by", "geopolity.settlement", "geopolity.city", Cardinality::ManyToOne, "geopolity.lt.contained_by", "A suburb/locality within an incorporated municipality."),
        sublink("geopolity.lt.settlement_in_district", "contained_by", "geopolity.settlement", "geopolity.district", Cardinality::ManyToOne, "geopolity.lt.contained_by", "An unincorporated town/village directly in the second-level unit."),
        sublink("geopolity.lt.city_in_district", "contained_by", "geopolity.city", "geopolity.district", Cardinality::ManyToOne, "geopolity.lt.contained_by", ""),
        sublink("geopolity.lt.district_in_province", "contained_by", "geopolity.district", "geopolity.province", Cardinality::ManyToOne, "geopolity.lt.contained_by", ""),
        sublink("geopolity.lt.province_in_nation", "contained_by", "geopolity.province", "geopolity.nation", Cardinality::ManyToOne, "geopolity.lt.contained_by", ""),
        sublink("geopolity.lt.nation_in_bloc", "contained_by", "geopolity.nation", "geopolity.bloc", Cardinality::ManyToMany, "geopolity.lt.contained_by", "ManyToMany — the one rung of the spine that is a lattice, not a tree. A nation in the EU, the UN and the WTO is three rows."),
        sublink("geopolity.lt.division_in_locus", "contained_by", "geopolity.electoral_division", "geopolity.locus", Cardinality::ManyToOne, "geopolity.lt.contained_by", "An electorate nests in the unit that returns it (usually nation or province), crossing every rung below it."),
        sublink("geopolity.lt.body_orbits", "contained_by", "geopolity.celestial_body", "geopolity.celestial_body", Cardinality::ManyToOne, "geopolity.lt.contained_by", "A moon under its primary, a planet under its star — the celestial rung of the same spine."),
        sublink("geopolity.lt.orbital_region_around", "contained_by", "geopolity.orbital_region", "geopolity.celestial_body", Cardinality::ManyToOne, "geopolity.lt.contained_by", ""),
        sublink("geopolity.lt.surface_region_on", "contained_by", "geopolity.surface_region", "geopolity.celestial_body", Cardinality::ManyToOne, "geopolity.lt.contained_by", "The direct analogue of district-in-province."),
        sublink("geopolity.lt.habitat_in_surface_region", "contained_by", "geopolity.habitat", "geopolity.surface_region", Cardinality::ManyToOne, "geopolity.lt.contained_by", "A Mars base nests exactly as a town nests in a county."),
        sublink("geopolity.lt.habitat_in_orbital_region", "contained_by", "geopolity.habitat", "geopolity.orbital_region", Cardinality::ManyToOne, "geopolity.lt.contained_by", "For stations, whose containing locus is a volume rather than a surface."),
        sublink("geopolity.lt.launch_site_in", "contained_by", "geopolity.launch_site", "geopolity.surface_region", Cardinality::ManyToOne, "geopolity.lt.contained_by", "Earth ranges included — Earth is a celestial body, so the terrestrial and celestial chains are one chain."),
        // government
        link(
            "geopolity.lt.organ_of",
            "organ_of",
            "geopolity.gov_organ",
            "geopolity.locus",
            Cardinality::ManyToOne,
            "ROOT: the place an organ governs. Specialized per branch below.",
        ),
        sublink("geopolity.lt.legislature_of", "organ_of", "geopolity.legislature", "geopolity.locus", Cardinality::ManyToOne, "geopolity.lt.organ_of", ""),
        sublink("geopolity.lt.executive_of", "organ_of", "geopolity.executive", "geopolity.locus", Cardinality::ManyToOne, "geopolity.lt.organ_of", ""),
        sublink("geopolity.lt.judiciary_of", "organ_of", "geopolity.judiciary", "geopolity.locus", Cardinality::ManyToOne, "geopolity.lt.organ_of", "Where the court SITS. What it has power over is `exercises` — the two differ constantly."),
        link(
            "geopolity.lt.exercises",
            "exercises",
            "geopolity.gov_organ",
            "geopolity.jurisdiction",
            Cardinality::ManyToMany,
            "The competence an organ actually wields. ManyToMany: one court, several jurisdictions; one jurisdiction, several organs.",
        ),
        link(
            "geopolity.lt.jurisdiction_over",
            "jurisdiction_over",
            "geopolity.jurisdiction",
            "geopolity.locus",
            Cardinality::ManyToMany,
            "Where a competence bites. ManyToMany on purpose — federal, state and municipal competence over one town is three rows, and an orbital jurisdiction over a region with no sovereign is a fourth shape entirely.",
        ),
        link(
            "geopolity.lt.jurisdiction_parent",
            "jurisdiction_parent",
            "geopolity.jurisdiction",
            "geopolity.jurisdiction",
            Cardinality::ManyToOne,
            "Appellate/supremacy hierarchy. NOT specializing `contained_by`: legal supremacy and territorial containment are different trees and routinely disagree.",
        ),
        link("geopolity.lt.department_under_executive", "under", "geopolity.department", "geopolity.executive", Cardinality::ManyToOne, ""),
        link("geopolity.lt.agency_under_department", "under", "geopolity.agency", "geopolity.department", Cardinality::ManyToOne, "Null for an agency reporting directly to the legislature — check `is_independent` before inferring control from this link."),
        link("geopolity.lt.office_in_organ", "office_in", "geopolity.elected_office", "geopolity.gov_organ", Cardinality::ManyToOne, ""),
        link("geopolity.lt.office_for_division", "office_for", "geopolity.elected_office", "geopolity.electoral_division", Cardinality::ManyToOne, "The constituency the seat represents, where it represents one."),
        link("geopolity.lt.term_of_office", "term_of", "geopolity.term", "geopolity.elected_office", Cardinality::ManyToOne, "Occupancy → seat. The seat is stable, the occupancy is the time series."),
        link("geopolity.lt.treaty_org_member", "member", "geopolity.treaty_org", "geopolity.nation", Cardinality::ManyToMany, "Membership, not territory — deliberately not on the containment spine."),
        link("geopolity.lt.treaty_org_constituted_by", "constituted_by", "geopolity.treaty_org", "geopolity.treaty_instrument", Cardinality::ManyToOne, ""),
        link(
            "geopolity.lt.instrument_party",
            "party",
            "geopolity.treaty_instrument",
            "geopolity.nation",
            Cardinality::ManyToMany,
            "ROOT: states party to an instrument. `geopolity.lt.regime_party` specializes it for space regimes.",
        ),
        link("geopolity.lt.bloc_founded_by", "founded_by", "geopolity.bloc", "geopolity.treaty_instrument", Cardinality::ManyToMany, "A bloc typically rests on a stack of amending instruments, not one."),
        // corporate
        link("geopolity.lt.parent_entity", "parent", "geopolity.legal_entity", "geopolity.legal_entity", Cardinality::ManyToOne, "Subsidiary → parent. The legal control edge; the percentages behind it are `geopolity.shareholding` rows."),
        link("geopolity.lt.incorporation_of", "incorporation_of", "geopolity.incorporation", "geopolity.legal_entity", Cardinality::ManyToOne, ""),
        link("geopolity.lt.incorporated_in", "incorporated_in", "geopolity.incorporation", "geopolity.jurisdiction", Cardinality::ManyToOne, "One row per jurisdiction the entity is registered in. This is where multi-jurisdiction lives."),
        link("geopolity.lt.incorporation_registry", "registered_with", "geopolity.incorporation", "geopolity.registry", Cardinality::ManyToOne, ""),
        link("geopolity.lt.registry_jurisdiction", "registry_of", "geopolity.registry", "geopolity.jurisdiction", Cardinality::ManyToOne, ""),
        link("geopolity.lt.branch_of", "branch_of", "geopolity.branch", "geopolity.legal_entity", Cardinality::ManyToOne, ""),
        link("geopolity.lt.branch_jurisdiction", "branch_in", "geopolity.branch", "geopolity.jurisdiction", Cardinality::ManyToOne, ""),
        link("geopolity.lt.branch_at", "branch_at", "geopolity.branch", "geopolity.locus", Cardinality::ManyToOne, "The physical place, as against the jurisdiction — the pair that makes a PE argument checkable."),
        link("geopolity.lt.office_of_entity", "office_of", "geopolity.registered_office", "geopolity.legal_entity", Cardinality::ManyToOne, ""),
        link("geopolity.lt.office_jurisdiction", "office_in", "geopolity.registered_office", "geopolity.jurisdiction", Cardinality::ManyToOne, ""),
        link("geopolity.lt.office_at", "office_at", "geopolity.registered_office", "geopolity.locus", Cardinality::ManyToOne, ""),
        link("geopolity.lt.tax_residence_entity", "resident_entity", "geopolity.tax_residence", "geopolity.legal_entity", Cardinality::ManyToOne, ""),
        link("geopolity.lt.tax_residence_jurisdiction", "resident_in", "geopolity.tax_residence", "geopolity.jurisdiction", Cardinality::ManyToOne, "Dual residence is two rows with different `basis`, not a conflict to resolve at write time."),
        link("geopolity.lt.shareholding_holder", "held_by", "geopolity.shareholding", "geopolity.legal_entity", Cardinality::ManyToOne, ""),
        link("geopolity.lt.shareholding_issuer", "held_in", "geopolity.shareholding", "geopolity.legal_entity", Cardinality::ManyToOne, ""),
        link("geopolity.lt.ubo_of", "ubo_of", "geopolity.beneficial_owner", "geopolity.legal_entity", Cardinality::ManyToOne, ""),
        link("geopolity.lt.ubo_regime", "declared_under", "geopolity.beneficial_owner", "geopolity.jurisdiction", Cardinality::ManyToOne, "The disclosure regime the declaration was made under — the same company discloses differently in different registers, and the differences are the signal."),
        link("geopolity.lt.filing_entity", "filed_by", "geopolity.registry_filing", "geopolity.legal_entity", Cardinality::ManyToOne, ""),
        link("geopolity.lt.filing_registry", "filed_with", "geopolity.registry_filing", "geopolity.registry", Cardinality::ManyToOne, ""),
        // celestial
        link("geopolity.lt.habitat_operator", "operated_by", "geopolity.habitat", "geopolity.legal_entity", Cardinality::ManyToOne, ""),
        link("geopolity.lt.mission_operator_entity", "operated_by", "geopolity.mission", "geopolity.legal_entity", Cardinality::ManyToOne, ""),
        link("geopolity.lt.mission_operator_agency", "operated_by_agency", "geopolity.mission", "geopolity.agency", Cardinality::ManyToOne, "State operator. Separate from the commercial link because liability and procurement rules differ by which one it is."),
        link("geopolity.lt.mission_from_site", "launched_from", "geopolity.mission", "geopolity.launch_site", Cardinality::ManyToOne, ""),
        link("geopolity.lt.mission_destination", "destination", "geopolity.mission", "geopolity.locus", Cardinality::ManyToMany, "Any locus: a surface region, an orbital region, a body, or a habitat."),
        link("geopolity.lt.mission_window", "window", "geopolity.mission", "geopolity.transit_window", Cardinality::ManyToOne, ""),
        link("geopolity.lt.window_origin", "from_body", "geopolity.transit_window", "geopolity.celestial_body", Cardinality::ManyToOne, ""),
        link("geopolity.lt.window_destination", "to_body", "geopolity.transit_window", "geopolity.celestial_body", Cardinality::ManyToOne, ""),
        link("geopolity.lt.regime_covers", "covers", "geopolity.space_regime", "geopolity.locus", Cardinality::ManyToMany, "The loci an instrument governs — usually regions no state has title to."),
        sublink("geopolity.lt.regime_party", "party", "geopolity.space_regime", "geopolity.nation", Cardinality::ManyToMany, "geopolity.lt.instrument_party", "Inherited machinery: a space regime's parties are treaty parties, specialized, not restated."),
        link("geopolity.lt.claim_over", "claim_over", "geopolity.claim", "geopolity.locus", Cardinality::ManyToOne, ""),
        link("geopolity.lt.claim_by", "claim_by", "geopolity.claim", "geopolity.nation", Cardinality::ManyToOne, ""),
        link("geopolity.lt.claim_under_regime", "under_regime", "geopolity.claim", "geopolity.space_regime", Cardinality::ManyToOne, "The regime against which the claim's status is judged — how `void_under_regime` becomes a derivable status rather than an opinion."),
        link("geopolity.lt.concession_over", "concession_over", "geopolity.concession", "geopolity.locus", Cardinality::ManyToOne, ""),
        link("geopolity.lt.concession_holder", "held_by", "geopolity.concession", "geopolity.legal_entity", Cardinality::ManyToOne, ""),
        link("geopolity.lt.concession_granted_by", "granted_by", "geopolity.concession", "geopolity.jurisdiction", Cardinality::ManyToOne, "A grant by a jurisdiction with no recognised claim over the locus is representable — and that is the point."),
    ];

    Ontology {
        ontology_id: "geopolity".into(),
        name: "Geopolity".into(),
        description: "Polity and place at every scale — administrative levels, government organs, \
                      multi-jurisdiction corporate structure and the planetary/interplanetary \
                      analogue of all three, joined by one containment spine \
                      (`geopolity.lt.contained_by`) that a suburb, a county and a Mars habitat all \
                      ride. Jurisdiction is modelled as competence, never as a synonym for place."
            .into(),
        spaces: vec![
            space(
                "geopolity.terrestrial",
                "Terrestrial",
                "Administrative levels and the containment spine on Earth: settlement, city, district, province, nation, bloc, electoral division.",
            ),
            space(
                "geopolity.government",
                "Government",
                "The organs and their competence: legislature, executive, judiciary, department, agency, elected office, term, jurisdiction, treaty instruments and treaty organisations.",
            ),
            space(
                "geopolity.corporate",
                "Corporate",
                "The legal entity and every jurisdiction-relative fact about it as its own dated row: incorporation, registry, filing, branch, registered office, tax residence, shareholding, beneficial ownership.",
            ),
            space(
                "geopolity.celestial",
                "Celestial",
                "The same spine one scale out: celestial bodies, orbital and surface regions, habitats, launch sites, missions, transit windows, and the governance analogue — space regimes, claims, concessions.",
            ),
        ],
        object_types: vec![
            // terrestrial
            locus,
            settlement,
            city,
            district,
            province,
            nation,
            bloc,
            electoral_division,
            // government
            gov_organ,
            jurisdiction,
            legislature,
            executive,
            judiciary,
            department,
            agency,
            elected_office,
            term,
            treaty_instrument,
            treaty_org,
            // corporate
            legal_entity,
            registry,
            incorporation,
            branch,
            registered_office,
            tax_residence,
            shareholding,
            beneficial_owner,
            registry_filing,
            // celestial
            celestial_body,
            orbital_region,
            surface_region,
            habitat,
            launch_site,
            mission,
            transit_window,
            space_regime,
            claim,
            concession,
        ],
        value_types: vec![
            text(),
            long_text(),
            number(),
            boolean(),
            date(),
            url(),
            string_array(),
            geometry(),
            alt_ids(),
            settlement_class(),
            branch_of_state(),
            chamber(),
            jurisdiction_kind(),
            entity_form(),
            residence_basis(),
            body_class(),
            orbit_class(),
            mission_phase(),
            instrument_status(),
            claim_status(),
        ],
        link_types,
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{geopolity_ontology, GEOPOLITY_SPACES};
    use hashtrinity::FoldExt;

    #[test]
    fn object_type_ids_are_unique_within_the_catalogue() {
        let ont = geopolity_ontology();
        let counts = ont
            .object_types
            .iter()
            .count_by(|o| o.object_type_id.clone());
        for o in &ont.object_types {
            assert_eq!(
                counts.count(&o.object_type_id),
                1,
                "duplicate object_type_id {}",
                o.object_type_id
            );
        }
        let lt = ont.link_types.iter().count_by(|l| l.link_type_id.clone());
        for l in &ont.link_types {
            assert_eq!(
                lt.count(&l.link_type_id),
                1,
                "duplicate link_type_id {}",
                l.link_type_id
            );
        }
    }

    #[test]
    fn every_link_an_object_names_actually_exists() {
        let ont = geopolity_ontology();
        let known = ont.link_types.iter().set_by(|l| l.link_type_id.clone());
        for ot in &ont.object_types {
            for l in &ot.link_type_ids {
                assert!(known.has(l), "{} names missing link {l}", ot.name);
            }
        }
    }

    #[test]
    fn every_link_endpoint_is_an_object_type_in_this_catalogue() {
        let ont = geopolity_ontology();
        let known = ont.object_types.iter().set_by(|o| o.object_type_id.clone());
        for l in &ont.link_types {
            assert!(
                known.has(&l.from_object_type_id),
                "{} from-type missing",
                l.link_type_id
            );
            assert!(
                known.has(&l.to_object_type_id),
                "{} to-type missing",
                l.link_type_id
            );
        }
    }

    #[test]
    fn every_specialized_link_names_a_real_parent() {
        let ont = geopolity_ontology();
        let known = ont.link_types.iter().set_by(|l| l.link_type_id.clone());
        for l in &ont.link_types {
            if let Some(p) = &l.specializes {
                assert!(known.has(p), "{} specializes missing {p}", l.link_type_id);
            }
        }
    }

    #[test]
    fn every_extends_names_a_real_object_type() {
        let ont = geopolity_ontology();
        let known = ont.object_types.iter().set_by(|o| o.object_type_id.clone());
        for o in &ont.object_types {
            if let Some(p) = &o.extends {
                assert!(known.has(p), "{} extends missing {p}", o.object_type_id);
            }
        }
    }

    /// The spine is the claim this catalogue makes; this is the test of it. Every place type
    /// reaches `geopolity.locus` through `extends`, and every containment rung specializes the
    /// one root link — including the celestial ones, which is what "a habitat nests like a town"
    /// means operationally.
    #[test]
    fn the_containment_spine_is_one_root_with_every_rung_under_it() {
        let ont = geopolity_ontology();
        let rungs: Vec<&str> = ont
            .link_types
            .iter()
            .filter(|l| l.specializes.as_deref() == Some("geopolity.lt.contained_by"))
            .map(|l| l.link_type_id.as_str())
            .collect();
        for expected in [
            "geopolity.lt.settlement_in_district",
            "geopolity.lt.district_in_province",
            "geopolity.lt.province_in_nation",
            "geopolity.lt.nation_in_bloc",
            "geopolity.lt.surface_region_on",
            "geopolity.lt.habitat_in_surface_region",
        ] {
            assert!(rungs.contains(&expected), "{expected} is off the spine");
        }
        // and every rung's endpoints are loci (directly or by `extends`)
        let by_id = ont
            .object_types
            .iter()
            .index_by(|o| (o.object_type_id.clone(), o));
        for l in ont
            .link_types
            .iter()
            .filter(|l| l.specializes.as_deref() == Some("geopolity.lt.contained_by"))
        {
            for end in [&l.from_object_type_id, &l.to_object_type_id] {
                let o = by_id.get(end).expect("endpoint exists");
                assert!(
                    o.object_type_id == "geopolity.locus"
                        || o.extends.as_deref() == Some("geopolity.locus"),
                    "{} endpoint {end} is not on the locus spine",
                    l.link_type_id
                );
            }
        }
    }

    /// A jurisdiction is not a place: it has no boundary, and it reaches places only through
    /// `jurisdiction_over`. If this ever fails, someone has merged the two concepts back.
    #[test]
    fn jurisdiction_is_a_competence_not_a_locus() {
        let ont = geopolity_ontology();
        let j = ont
            .object_types
            .iter()
            .find(|o| o.object_type_id == "geopolity.jurisdiction")
            .expect("jurisdiction exists");
        assert_eq!(
            j.extends, None,
            "jurisdiction must NOT be on the locus spine"
        );
        assert!(
            !j.property_types.iter().any(|p| p.name == "boundary"),
            "jurisdiction must not carry a geometry"
        );
        assert!(ont
            .link_types
            .iter()
            .any(|l| l.link_type_id == "geopolity.lt.jurisdiction_over"));
    }

    /// Multi-jurisdiction is the point: the entity carries no jurisdiction field, and the four
    /// jurisdiction-relative row types each link to `geopolity.jurisdiction` separately.
    #[test]
    fn one_company_many_jurisdictions() {
        let ont = geopolity_ontology();
        let e = ont
            .object_types
            .iter()
            .find(|o| o.object_type_id == "geopolity.legal_entity")
            .expect("legal_entity exists");
        for banned in [
            "jurisdiction",
            "jurisdiction_id",
            "country",
            "registry_number",
        ] {
            assert!(
                !e.property_types.iter().any(|p| p.name == banned),
                "legal_entity must not carry a jurisdiction-relative field ({banned}) — it is a row"
            );
        }
        for lt in [
            "geopolity.lt.incorporated_in",
            "geopolity.lt.branch_jurisdiction",
            "geopolity.lt.office_jurisdiction",
            "geopolity.lt.tax_residence_jurisdiction",
        ] {
            assert!(
                ont.link_types.iter().any(|l| l.link_type_id == lt),
                "{lt} missing — multi-jurisdiction is not expressible without it"
            );
        }
    }

    #[test]
    fn every_object_type_sits_in_one_of_the_four_declared_spaces() {
        let ont = geopolity_ontology();
        assert_eq!(ont.spaces.len(), GEOPOLITY_SPACES.len());
        let declared = ont.spaces.iter().set_by(|s| s.space_id.clone());
        for o in &ont.object_types {
            assert!(
                declared.has(&o.space_id),
                "{} in undeclared space {}",
                o.object_type_id,
                o.space_id
            );
        }
        for s in GEOPOLITY_SPACES {
            assert!(
                ont.object_types.iter().any(|o| o.space_id == *s),
                "space {s} is empty"
            );
        }
    }

    #[test]
    fn every_object_type_has_a_primary_key() {
        let ont = geopolity_ontology();
        for o in &ont.object_types {
            assert!(
                o.property_types.iter().any(|p| p.primary_key),
                "{} has no primary key",
                o.object_type_id
            );
        }
    }

    #[test]
    fn the_geopolity_ontology_loads_into_the_store_as_rows() {
        let mut store = bedrock::ontology::OntologyStore::with_ontology_defaults();
        store.load_ontology(&geopolity_ontology());
        for id in [
            "geopolity.locus",
            "geopolity.jurisdiction",
            "geopolity.legal_entity",
            "geopolity.space_regime",
        ] {
            assert!(
                store
                    .get_row::<bedrock::ontology::ObjectType>("object_type", id)
                    .is_some(),
                "{id} did not land"
            );
        }
    }
}
