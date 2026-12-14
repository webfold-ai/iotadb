//! The OWL/RDF walk — §H, split out of `src/ontology_store/mod.rs` unchanged.
//!
//! `use super::*` reaches `ImportError` and the parent's `OntologyModel` alias; everything
//! else this walk needs it defines itself.

use super::*;
use wirefold::codec::syntax::{Atom, SyntaxTerm};

// ═══════════════════════════════════════════════════════════════════════════════
// §H. OWL / RDF WALK — SEPA, SAREF, OEO, Brick, OWL ontologies ingest directly
// ═══════════════════════════════════════════════════════════════════════════════
//
// The lifted shape from Turtle/RDF-XML (via `parse_surface(Surface::Turtle/.RdfXml, ...)`)
// is `Bu { subject_iri → Bu { predicate_iri → Fourth([object_term, ...]) } }`.
// This walker turns that into our `Ontology`:
//   * a subject whose `rdf:type` is `owl:Class` / `rdfs:Class` → an `ObjectType`
//   * a subject whose `rdf:type` is `owl:ObjectProperty` / `owl:DatatypeProperty` /
//     `owl:AnnotationProperty` / `rdf:Property` → a `PropertyType` placed on its
//     `rdfs:domain`'s `ObjectType` (with the property's `rdfs:range` recorded as the
//     `FieldType` of the `ValueType`)
//   * `rdfs:subClassOf` carries the subclass hierarchy into `link_type_ids`
//   * `rdfs:label` → `name`, `rdfs:comment` → `description`
//   * a property's `rdfs:domain` + `rdfs:range` jointly declare a `LinkType`
//
// The walker is intentionally permissive — every published smart-grid / IoT / CIM
// ontology follows the same shape (the `rdf:type` + `rdfs:domain` + `rdfs:range` triad
// is the OWL lingua franca), so a single walker covers SEPA, SAREF, OEO, Brick,
// SAREF4ENER/GRID, SARGON, DECENT, OEMA, ELMO, EMO, and the IEC CIM 61968/61970 RDF
// export, without per-ontology code. The fallback is the same: anything that doesn't
// fit the triad still lands in `extra_property_iris` / `extra_predicates` for callers
// who want to walk further.

const OWL: &str = "http://www.w3.org/2002/07/owl#";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

const OWL_CLASS: &str = "http://www.w3.org/2002/07/owl#Class";
const OWL_OBJECT_PROPERTY: &str = "http://www.w3.org/2002/07/owl#ObjectProperty";
const OWL_DATATYPE_PROPERTY: &str = "http://www.w3.org/2002/07/owl#DatatypeProperty";
const OWL_ANNOTATION_PROPERTY: &str = "http://www.w3.org/2002/07/owl#AnnotationProperty";
const OWL_NAMED_INDIVIDUAL: &str = "http://www.w3.org/2002/07/owl#NamedIndividual";
const OWL_ONTOLOGY: &str = "http://www.w3.org/2002/07/owl#Ontology";
const OWL_FUNCTIONAL_PROPERTY: &str = "http://www.w3.org/2002/07/owl#FunctionalProperty";
const OWL_INVERSE_FUNCTIONAL_PROPERTY: &str =
    "http://www.w3.org/2002/07/owl#InverseFunctionalProperty";
const OWL_TRANSITIVE_PROPERTY: &str = "http://www.w3.org/2002/07/owl#TransitiveProperty";
const OWL_SYMMETRIC_PROPERTY: &str = "http://www.w3.org/2002/07/owl#SymmetricProperty";

const RDFS_CLASS: &str = "http://www.w3.org/2000/01/rdf-schema#Class";
const RDFS_PROPERTY: &str = "http://www.w3.org/2000/01/rdf-schema#Property";
const RDFS_SUB_CLASS_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subClassOf";
const RDFS_SUB_PROPERTY_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";
const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
const RDFS_COMMENT: &str = "http://www.w3.org/2000/01/rdf-schema#comment";
const RDFS_DOMAIN: &str = "http://www.w3.org/2000/01/rdf-schema#domain";
const RDFS_RANGE: &str = "http://www.w3.org/2000/01/rdf-schema#range";
const RDFS_DATATYPE: &str = "http://www.w3.org/2000/01/rdf-schema#Datatype";

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_FIRST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#first";
const RDF_REST: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#rest";
const RDF_NIL: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil";

/// One entry in a Turtle/RDF-document's lifted shape — a single subject with its
/// predicate → objects map. `Bu { predicate_iri → Fourth([object_str, ...]) }`.
#[derive(Clone, Debug, Default)]
struct OwlSubject {
    /// Predicate IRIs → their object values as `Atom::Str` strings (an IRI or a
    /// literal — the OWL walker disambiguates by predicate context).
    predicates: Vec<(String, Vec<String>)>,
}

impl OwlSubject {
    fn from_term(t: &SyntaxTerm) -> Self {
        let mut s = OwlSubject::default();
        if let SyntaxTerm::Bu(fields) = t {
            for (pred, val) in fields {
                let mut objs = Vec::new();
                if let SyntaxTerm::Fourth(items) = val {
                    for item in items {
                        if let SyntaxTerm::B(Atom::Str(s2)) = item {
                            objs.push(s2.clone());
                        }
                    }
                }
                s.predicates.push((pred.clone(), objs));
            }
        }
        s
    }

    /// Get all object strings for a given predicate IRI.
    fn get(&self, predicate_iri: &str) -> Vec<String> {
        self.predicates
            .iter()
            .filter(|(p, _)| p == predicate_iri)
            .flat_map(|(_, objs)| objs.iter().cloned())
            .collect()
    }

    /// Get the first object string for a predicate IRI, if any.
    fn first(&self, predicate_iri: &str) -> Option<String> {
        self.get(predicate_iri).into_iter().next()
    }

    /// Get all object strings for all predicates (used to discover per-instance
    /// property values that the walker maps to `PropertyType`s on the class — see the
    /// `class_to_prop_preds` pass below, its one caller).
    fn all_object_strings(&self) -> impl Iterator<Item = &(String, Vec<String>)> {
        self.predicates.iter()
    }
}

/// Strip a Turtle-style literal string of its surrounding quotes and type/lang
/// annotations — returns `(lexical_value, optional_datatype_iri, optional_lang_tag)`.
fn parse_literal(raw: &str) -> (String, Option<String>, Option<String>) {
    let s = raw;
    if !s.starts_with('"') {
        return (s.to_string(), None, None);
    }
    // find closing `"` (skip escaped ones)
    let bytes = s.as_bytes();
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => break,
            _ => i += 1,
        }
    }
    if i >= bytes.len() {
        return (s.to_string(), None, None);
    }
    let value = &s[1..i];
    let rest = &s[i + 1..];
    // check for `^^datatype` or `@lang`
    if let Some(after) = rest.strip_prefix("^^") {
        // typed literal — datatype may be `<iri>` or `prefix:local`
        let dtype = after.trim();
        let dtype = dtype
            .trim_start_matches('<')
            .trim_end_matches('>')
            .to_string();
        return (value.to_string(), Some(dtype), None);
    }
    if let Some(lang) = rest.strip_prefix('@') {
        return (value.to_string(), None, Some(lang.to_string()));
    }
    (value.to_string(), None, None)
}

/// Map an XSD datatype IRI (or its local name) to the bedrock `FieldType`.
fn xsd_to_field_type(iri: &str) -> crate::FieldType {
    // accept either `<http://www.w3.org/2001/XMLSchema#int>` or `xsd:int`
    let local = iri.rsplit(['#', '/']).next().unwrap_or(iri);
    match local {
        "int" | "integer" | "long" | "short" | "byte" | "nonNegativeInteger"
        | "nonPositiveInteger" | "unsignedInt" | "unsignedLong" | "decimal" | "float"
        | "double" => crate::FieldType::Number,
        "boolean" => crate::FieldType::Boolean,
        "date" | "dateTime" | "dateTimeStamp" | "time" | "gYear" | "gMonth" | "gDay" => {
            crate::FieldType::Date
        }
        "anyURI" => crate::FieldType::Url,
        "string" | "normalizedString" | "token" | "language" => crate::FieldType::String,
        _ => crate::FieldType::String, // safe default
    }
}

/// The base IRI of a subject — the part before the local name (the `#` or `/`
/// separator). Used to set the ontology `ontology_id`.
fn iri_base(iri: &str) -> String {
    if let Some(i) = iri.rfind(['#', '/']) {
        iri[..=i].to_string()
    } else {
        iri.to_string()
    }
}

/// The local name of a subject — the part after the last `#` or `/`.
fn iri_local(iri: &str) -> String {
    if let Some(i) = iri.rfind(['#', '/']) {
        iri[i + 1..].to_string()
    } else {
        iri.to_string()
    }
}

/// Build a `FieldType` for an object that came from an OWL property. Defaults
/// to `String` — most OWL ontologies use `rdfs:range xsd:string` for textual
/// properties; numeric/date ranges are mapped from the XSD datatype IRI.
fn field_type_from_range(range: Option<&str>) -> crate::FieldType {
    match range {
        Some(r) => xsd_to_field_type(r),
        None => crate::FieldType::String,
    }
}

/// Walk a Turtle/RDF `SyntaxTerm` (the shape produced by
/// `parse_surface(Surface::Turtle/_RdfXml, ...)`) and produce an `Ontology`.
pub fn lift_owl(term: &SyntaxTerm) -> Result<OntologyModel, ImportError> {
    let SyntaxTerm::Bu(top) = term else {
        return Err(ImportError::WrongType(
            "expected OWL/RDF document as a top-level `Bu` of subjects".into(),
        ));
    };

    // First pass: parse each subject into an `OwlSubject`.
    let mut subjects: Vec<(String, OwlSubject)> = Vec::new();
    for (subj_iri, preds) in top {
        subjects.push((subj_iri.clone(), OwlSubject::from_term(preds)));
    }

    // Pick the ontology's base IRI from the owl:Ontology subject if one is
    // declared, else from the most common subject base.
    let ontology_iri = subjects
        .iter()
        .find(|(s, _)| s.ends_with("#") || s.ends_with("/"))
        .map(|(s, _)| s.clone())
        .or_else(|| {
            // use the most common base
            let mut counts: std::collections::HashMap<String, usize> = Default::default();
            for (s, _) in &subjects {
                *counts.entry(iri_base(s)).or_insert(0) += 1;
            }
            counts.into_iter().max_by_key(|(_, n)| *n).map(|(b, _)| b)
        })
        .unwrap_or_else(|| "owl".to_string());

    let ontology_name = iri_local(
        ontology_iri
            .trim_end_matches(['#', '/'])
            .to_string()
            .as_str(),
    );
    let mut ontology_description = String::new();

    // Find an explicit `owl:Ontology` subject for its `rdfs:comment` etc.
    for (s, sub) in &subjects {
        if sub.get(OWL_ONTOLOGY).is_empty() && sub.get(RDF_TYPE).iter().any(|t| t == OWL_ONTOLOGY) {
            if let Some(c) = sub.first(RDFS_COMMENT) {
                let (v, _, _) = parse_literal(&c);
                if !v.is_empty() {
                    ontology_description = v;
                }
            }
            let _ = s;
        }
        // rdfs:label of any owl:Ontology subject
        if sub.get(RDF_TYPE).iter().any(|t| t == OWL_ONTOLOGY) {
            if let Some(l) = sub.first(RDFS_LABEL) {
                let (v, _, _) = parse_literal(&l);
                if !v.is_empty() && ontology_description.is_empty() {
                    ontology_description = v.to_string();
                }
            }
        }
    }

    // Second pass: discover ObjectTypes from subjects. A subject is a CLASS if its
    // `rdf:type` is `owl:Class`, `rdfs:Class`, or it has an `rdfs:subClassOf` (the
    // latter signals it's at least a sub-thing of something). A subject is an
    // INSTANCE if its `rdf:type` is a class IRI — that class IRI becomes an
    // ObjectType, and the subject's other predicates become its `PropertyType`s.
    //
    // The set of class IRIs is the union of:
    //   (a) every subject explicitly typed `owl:Class` / `rdfs:Class` / with `rdfs:subClassOf`
    //   (b) every `rdf:type` value seen on any other subject (an instance's type)
    //
    // What we EXCLUDE: the OWL/RDFS infra types themselves (`owl:Class`,
    // `rdfs:Class`, `owl:ObjectProperty`, `owl:DatatypeProperty`, etc.) — they
    // describe the ontology's structure, not the domain.
    let infra_types: std::collections::HashSet<&str> = [
        OWL_CLASS,
        RDFS_CLASS,
        OWL_OBJECT_PROPERTY,
        OWL_DATATYPE_PROPERTY,
        OWL_ANNOTATION_PROPERTY,
        RDFS_PROPERTY,
        OWL_NAMED_INDIVIDUAL,
        OWL_ONTOLOGY,
        OWL_FUNCTIONAL_PROPERTY,
        OWL_INVERSE_FUNCTIONAL_PROPERTY,
        OWL_TRANSITIVE_PROPERTY,
        OWL_SYMMETRIC_PROPERTY,
    ]
    .iter()
    .copied()
    .collect();

    let mut object_type_iris: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();

    // (a) explicit class declarations — a subject typed owl:Class or rdfs:Class IS a class
    for (s, sub) in &subjects {
        if sub
            .get(RDF_TYPE)
            .iter()
            .any(|t| t == OWL_CLASS || t == RDFS_CLASS)
            || !sub.get(RDFS_SUB_CLASS_OF).is_empty()
        {
            object_type_iris.insert(s.clone());
        }
    }
    // (b) instance types — `ex:alice a ex:Person` makes `ex:Person` a class
    for (_, sub) in &subjects {
        for t in sub.get(RDF_TYPE) {
            if infra_types.contains(t.as_str()) {
                continue;
            }
            object_type_iris.insert(t.clone());
        }
    }

    // Build the `Space` (ontology-level) — single space for OWL documents.
    let space = crate::Space {
        space_id: ontology_iri.trim_end_matches(['#', '/']).to_string(),
        name: ontology_name.clone(),
        description: ontology_description.clone(),
        created_at: String::new(),
    };

    // Third pass: build `ObjectType`s — for each class IRI, gather every subject
    // typed as that class and extract property predicates as `PropertyType`s.
    let mut object_types: Vec<crate::ObjectType> = Vec::new();
    let mut all_property_iris: std::collections::BTreeMap<String, PropertyMeta> =
        std::collections::BTreeMap::new();
    // name → (range_iri, is_object_property, is_functional, etc.)
    let mut class_link_type_ids: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut class_subclass_ids: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    // all_object_property_subjects: Vec<(property_iri, OwlSubject)>
    let mut property_subjects: Vec<(String, OwlSubject)> = Vec::new();
    // collect subClassOf/subPropertyOf for link_type_ids
    for (s, sub) in &subjects {
        if sub.get(RDF_TYPE).iter().any(|t| {
            t == OWL_OBJECT_PROPERTY
                || t == OWL_DATATYPE_PROPERTY
                || t == OWL_ANNOTATION_PROPERTY
                || t == RDFS_PROPERTY
        }) {
            property_subjects.push((s.clone(), sub.clone()));
        }
        for sup in sub.get(RDFS_SUB_CLASS_OF) {
            class_subclass_ids
                .entry(s.clone())
                .or_default()
                .push(sup.clone());
        }
        for sup in sub.get(RDFS_SUB_PROPERTY_OF) {
            class_link_type_ids
                .entry(s.clone())
                .or_default()
                .push(sup.clone());
        }
    }

    // Build PropertyMeta per property IRI — its label, comment, range, domain,
    // functional flag. Then walk every subject and accumulate which properties
    // appear on instances of each class.
    for (p_iri, sub) in &property_subjects {
        let label = sub
            .first(RDFS_LABEL)
            .map(|s| {
                let (v, _, _) = parse_literal(&s);
                v
            })
            .unwrap_or_else(|| iri_local(p_iri));
        let comment = sub
            .first(RDFS_COMMENT)
            .map(|s| {
                let (v, _, _) = parse_literal(&s);
                v
            })
            .unwrap_or_default();
        let range_iri = sub.first(RDFS_RANGE);
        let domains: Vec<String> = sub.get(RDFS_DOMAIN);
        let is_object = sub.get(RDF_TYPE).iter().any(|t| t == OWL_OBJECT_PROPERTY);
        let is_functional = sub
            .get(RDF_TYPE)
            .iter()
            .any(|t| t == OWL_FUNCTIONAL_PROPERTY);
        let sub_of: Vec<String> = sub.get(RDFS_SUB_PROPERTY_OF);
        all_property_iris.insert(
            p_iri.clone(),
            PropertyMeta {
                label,
                comment,
                range_iri,
                domains,
                is_object,
                is_functional,
                sub_of,
            },
        );
    }

    // For each class IRI → ObjectType, gather properties by:
    //   (a) collecting predicates on every subject typed as this class
    //   (b) including any property that declares this class via `rdfs:domain`
    let mut class_to_prop_preds: std::collections::HashMap<
        String,
        std::collections::BTreeSet<String>,
    > = std::collections::HashMap::new();
    // 1. From instances
    for (s, sub) in &subjects {
        for t in sub.get(RDF_TYPE) {
            if object_type_iris.contains(&t) {
                let entry = class_to_prop_preds.entry(t.clone()).or_default();
                for (pred, _objs) in sub.all_object_strings() {
                    if pred == RDF_TYPE
                        || pred == RDFS_LABEL
                        || pred == RDFS_COMMENT
                        || pred == RDFS_SUB_CLASS_OF
                    {
                        continue;
                    }
                    entry.insert(pred.clone());
                }
            }
            let _ = s;
        }
    }
    // 2. From `rdfs:domain` on properties
    for (p_iri, meta) in &all_property_iris {
        for d in &meta.domains {
            let entry = class_to_prop_preds.entry(d.clone()).or_default();
            entry.insert(p_iri.clone());
        }
    }

    // Now build the `ObjectType`s
    let mut class_link_types_for_ot: std::collections::HashMap<String, Vec<crate::LinkType>> =
        std::collections::HashMap::new();

    // First pass: build `LinkType`s for each property (both object and datatype)
    let mut all_link_types: Vec<crate::LinkType> = Vec::new();
    for (p_iri, meta) in &all_property_iris {
        // build one LinkType per (domain, range) pair, or one per domain if no range
        if meta.domains.is_empty() {
            continue;
        }
        for d in &meta.domains {
            let range = meta
                .range_iri
                .clone()
                .unwrap_or_else(|| "string".to_string());
            let lt = crate::LinkType {
                link_type_id: p_iri.clone(),
                name: meta.label.clone(),
                description: meta.comment.clone(),
                from_object_type_id: d.clone(),
                to_object_type_id: range,
                cardinality: if meta.is_functional {
                    crate::Cardinality::OneToOne
                } else if meta.is_object {
                    crate::Cardinality::ManyToOne
                } else {
                    crate::Cardinality::OneToOne
                },
                specializes: None,
            };
            class_link_types_for_ot
                .entry(d.clone())
                .or_default()
                .push(lt.clone());
            all_link_types.push(lt);
        }
    }

    // Now build `ObjectType`s
    for class_iri in &object_type_iris {
        // find a class-declaration subject for the label/comment
        let class_decl = subjects
            .iter()
            .find(|(s, sub)| {
                s == class_iri
                    && (sub
                        .get(RDF_TYPE)
                        .iter()
                        .any(|t| t == OWL_CLASS || t == RDFS_CLASS)
                        || sub.get(RDFS_SUB_CLASS_OF).iter().any(|_| true))
            })
            .map(|(_, sub)| sub.clone());
        let label = class_decl
            .as_ref()
            .and_then(|s| s.first(RDFS_LABEL))
            .map(|s| {
                let (v, _, _) = parse_literal(&s);
                v
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| iri_local(class_iri));
        let description = class_decl
            .as_ref()
            .and_then(|s| s.first(RDFS_COMMENT))
            .map(|s| {
                let (v, _, _) = parse_literal(&s);
                v
            })
            .unwrap_or_default();
        let prop_pred_iris = class_to_prop_preds
            .get(class_iri)
            .cloned()
            .unwrap_or_default();
        let mut property_types: Vec<crate::PropertyType> = Vec::new();
        for p_iri in &prop_pred_iris {
            let meta = all_property_iris.get(p_iri);
            let label = meta
                .map(|m| m.label.clone())
                .unwrap_or_else(|| iri_local(p_iri));
            let range_field = field_type_from_range(meta.and_then(|m| m.range_iri.as_deref()));
            let value_type = crate::ValueType {
                value_type_id: p_iri.clone(),
                name: label.clone(),
                description: meta.map(|m| m.comment.clone()).unwrap_or_default(),
                base_type: range_field,
                constraints: Vec::new(),
            };
            property_types.push(crate::PropertyType {
                property_type_id: p_iri.clone(),
                name: label,
                description: meta.map(|m| m.comment.clone()).unwrap_or_default(),
                value_type,
                required: false,
                primary_key: false,
                shared: false,
            });
        }
        let link_type_ids: Vec<String> = class_link_types_for_ot
            .get(class_iri)
            .map(|lts| lts.iter().map(|lt| lt.link_type_id.clone()).collect())
            .unwrap_or_default();
        // subClassOf → link_type_ids (treat each parent class as a link)
        let sub_of: Vec<String> = class_subclass_ids
            .get(class_iri)
            .cloned()
            .unwrap_or_default();
        let mut all_link_ids = link_type_ids;
        all_link_ids.extend(sub_of);
        object_types.push(crate::ObjectType {
            object_type_id: class_iri.clone(),
            name: label,
            description,
            space_id: ontology_iri.trim_end_matches(['#', '/']).to_string(),
            extends: None,
            property_types,
            link_type_ids: all_link_ids,
            action_type_ids: Vec::new(),
            dataset_ids: Vec::new(),
            model_ids: Vec::new(),
        });
    }

    let ontology = OntologyModel {
        ontology_id: ontology_iri.trim_end_matches(['#', '/']).to_string(),
        name: ontology_name,
        description: ontology_description,
        spaces: vec![space],
        object_types,
        value_types: Vec::new(),
        link_types: all_link_types,
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    };

    let _ = class_link_type_ids; // currently unused (deferred for property-level link harvest)
    Ok(ontology)
}

#[derive(Clone, Debug, Default)]
struct PropertyMeta {
    label: String,
    comment: String,
    range_iri: Option<String>,
    domains: Vec<String>,
    is_object: bool,
    is_functional: bool,
    /// `rdfs:subPropertyOf` targets, collected but — like `class_link_type_ids` above —
    /// not yet propagated into the built `Ontology`: `PropertyType` has nowhere to carry a
    /// property-hierarchy edge today (`LinkType` models object-to-object relations, not
    /// property-to-property ones). Deferred, same as its sibling, not dropped silently.
    #[allow(dead_code)] // collected for the deferred property hierarchy; nothing reads it yet
    sub_of: Vec<String>,
}

// ═══════════════════════════════════════════════════════════════════════════════
// §I. OWL / RDF WRITE — the inverse of §H: a bedrock `Ontology` OUT as Turtle
// ═══════════════════════════════════════════════════════════════════════════════
//
// `lift_owl` above reads OWL/RDF Turtle *in*. This is the write side: given an
// in-process `Ontology` (e.g. `crate::civic_ontology()`, `tracker_ontology()`,
// or one `lift_owl` itself produced), emit it back out as Turtle, so it can be published
// to a real OWL consumer or round-tripped through `lift_owl` again.
//
// The mapping, one line per `Ontology` field:
//   * `ObjectType`   -> `owl:Class`, `rdfs:label`/`rdfs:comment` from `name`/`description`,
//     `rdfs:subClassOf` from `extends` when present.
//   * `PropertyType` -> `owl:DatatypeProperty`, always. `crate::FieldType`
//     (`ontology/mod.rs` §1) has ELEVEN variants — String, Number, Boolean, Date, Url,
//     Email, Phone, Text, Enum, Object, Array — and not one of them names another
//     `ObjectType` by id. Object-to-object relationships in this schema are `LinkType`,
//     never `PropertyType`; there is nothing on the property side that should become
//     `owl:ObjectProperty`. `rdfs:domain` is every `ObjectType` the property appears on
//     (mirrors `lift_owl`'s own `PropertyMeta.domains: Vec<String>` above — multiple
//     `rdfs:domain` triples, not "pick one"). `rdfs:range` is the XSD datatype
//     `field_type_range` derives from the `FieldType` (`FieldType::Enum` gets a real
//     `owl:oneOf` enumerated datatype instead of degrading to `xsd:string` — see below).
//   * `LinkType`     -> `owl:ObjectProperty`, `rdfs:domain`/`rdfs:range` from
//     `from_object_type_id`/`to_object_type_id` directly (both are already `ObjectType`
//     ids, so they mint the same IRIs the classes above do).
//
// Deliberately does NOT build a `SyntaxTerm` and call `wirefold::codec::syntax::
// render_turtle`: that renderer's `turtle_format_object` decides IRI-vs-literal by
// string-sniffing (`s.contains(':')`), which misclassifies an ordinary literal that
// happens to contain a colon — and real data does: `civic_ontology()`'s own
// `civic.place.id` description reads "Preferred scheme order: gnaf > list > ...". Run
// through that heuristic, the colon flips it to `<...>` and the un-escaped `>` inside
// then closes the IRI token early, corrupting the statement. This module always knows
// which side of the fence a string is on at the point it emits it (a class/property IRI
// vs. a label/comment literal), so `iri()`/`lit()`/`bnode()` below encode that directly
// instead of guessing.
//
// Checked against `parse_turtle`'s actual grammar (`hashtrinity/src/codec/syntax/rdf.rs`,
// its own header comment): full `<...>` IRIs, `_:label` blank nodes, and `"..."` literals
// with `\" \\ \n \t \r` escapes are all in its supported subset; `[ ... ]` blank-node
// property lists and `( ... )` RDF collections are explicitly NOT ("fails", the comment
// says). So the one place this module needs a list — `owl:oneOf` for `FieldType::Enum` —
// is written as an explicit `rdf:first`/`rdf:rest` chain over labelled blank nodes, never
// the `(...)` sugar. `#[cfg(test)]` below round-trips the output through `parse_turtle`
// to hold this to account, not just assert non-emptiness.
//
// Scoped out, honestly rather than silently: `PropertyType::required`/`primary_key`/
// `shared` don't become OWL cardinality restrictions (`owl:Restriction` on
// `owl:minCardinality`/`owl:maxCardinality`) — that's a real OWL feature but a distinct
// one from class/property declarations, the same distinction the task brief draws around
// SHACL shapes. `Space`, `ActionType`, `Function`, `Dataset`, `Model` have no OWL
// analogue and aren't mapped. Checked against the reference this was built against
// (`semantica/ontology/owl_generator.py`, `_generate_with_rdflib`/`_generate_basic`): it
// covers exactly the same ground — classes, subClassOf, object/datatype properties,
// domain/range — and nothing past it either; no individuals, no axioms, no SHACL. Its
// only feature this module doesn't have is `owl:versionInfo`, and that's because
// `crate::Ontology` carries no version field to read one from.

/// Serialize a bedrock `Ontology` to Turtle OWL. See the module section above for the
/// full mapping and what's deliberately out of scope.
pub fn ontology_to_owl(ontology: &crate::Ontology) -> String {
    use wirefold::{FoldExt, Table};

    let base = owl_base_ns(ontology);

    // Pre-rendered predicate/type terms, reusing the read side's own named constants
    // wherever one already exists (so a class this function writes and a class `lift_owl`
    // parses back agree on the exact predicate IRI) rather than re-deriving them from the
    // bare `OWL`/`RDF`/`RDFS` namespaces, which is what those bases are for instead: the
    // handful of IRIs — `owl:oneOf`, `rdfs:Literal`, the xsd: datatypes below — that don't
    // already have a specific const on the read side.
    let p_type = owl_iri(RDF_TYPE);
    let p_label = owl_iri(RDFS_LABEL);
    let p_comment = owl_iri(RDFS_COMMENT);
    let p_domain = owl_iri(RDFS_DOMAIN);
    let p_range = owl_iri(RDFS_RANGE);
    let p_sub_class_of = owl_iri(RDFS_SUB_CLASS_OF);
    let p_one_of = owl_iri(&format!("{OWL}oneOf"));
    let p_first = owl_iri(RDF_FIRST);
    let p_rest = owl_iri(RDF_REST);
    let o_class = owl_iri(OWL_CLASS);
    let o_datatype_property = owl_iri(OWL_DATATYPE_PROPERTY);
    let o_object_property = owl_iri(OWL_OBJECT_PROPERTY);
    let o_ontology = owl_iri(OWL_ONTOLOGY);
    let o_datatype = owl_iri(RDFS_DATATYPE);
    let o_nil = owl_iri(RDF_NIL);

    let mut out = String::new();
    out.push_str(&format!("@prefix rdf: <{RDF}> .\n"));
    out.push_str(&format!("@prefix rdfs: <{RDFS}> .\n"));
    out.push_str(&format!("@prefix owl: <{OWL}> .\n"));
    out.push_str(&format!("@prefix xsd: <{XSD}> .\n\n"));

    // The ontology header itself: `<base> a owl:Ontology`.
    {
        let mut preds = vec![(p_type.clone(), o_ontology)];
        if !ontology.name.is_empty() {
            preds.push((p_label.clone(), owl_lit(&ontology.name)));
        }
        if !ontology.description.is_empty() {
            preds.push((p_comment.clone(), owl_lit(&ontology.description)));
        }
        owl_emit_subject(&mut out, &owl_iri(base.trim_end_matches('#')), &preds);
    }

    // Classes — one `owl:Class` per `ObjectType`.
    for ot in &ontology.object_types {
        let subject = owl_iri(&owl_local_iri(&base, &ot.object_type_id));
        let mut preds = vec![(p_type.clone(), o_class.clone())];
        if !ot.name.is_empty() {
            preds.push((p_label.clone(), owl_lit(&ot.name)));
        }
        if !ot.description.is_empty() {
            preds.push((p_comment.clone(), owl_lit(&ot.description)));
        }
        if let Some(parent) = &ot.extends {
            preds.push((
                p_sub_class_of.clone(),
                owl_iri(&owl_local_iri(&base, parent)),
            ));
        }
        owl_emit_subject(&mut out, &subject, &preds);
    }

    // Datatype properties — one `owl:DatatypeProperty` per unique `property_type_id`,
    // grouped across every `ObjectType` it appears on (the `Table::push` graph face
    // is exactly "adjacency / grouping" per `fold/AGENTS.md`'s rule — never a hand-rolled
    // `entry().or_default().push()` loop).
    let by_property: Table<String, Vec<(String, crate::PropertyType)>> = ontology
        .object_types
        .iter()
        .flat_map(|ot| {
            ot.property_types
                .iter()
                .map(move |pt| (ot.object_type_id.clone(), pt.clone()))
        })
        .group_by(|(ot_id, pt)| {
            let key = pt.property_type_id.clone();
            (key, (ot_id, pt))
        });
    let mut properties: Vec<(String, Vec<(String, crate::PropertyType)>)> =
        by_property.into_iter().collect();
    properties.sort_by(|a, b| a.0.cmp(&b.0));

    for (prop_id, occurrences) in &properties {
        let Some((_, first)) = occurrences.first() else {
            continue; // `group_by` never makes an empty group; guard anyway, not a panic site
        };
        let subject = owl_iri(&owl_local_iri(&base, prop_id));
        let mut preds = vec![(p_type.clone(), o_datatype_property.clone())];
        if !first.name.is_empty() {
            preds.push((p_label.clone(), owl_lit(&first.name)));
        }
        if !first.description.is_empty() {
            preds.push((p_comment.clone(), owl_lit(&first.description)));
        }
        for (ot_id, _) in occurrences {
            preds.push((p_domain.clone(), owl_iri(&owl_local_iri(&base, ot_id))));
        }
        let (range_term, enum_values) = owl_field_type_range(&first.value_type.base_type, prop_id);
        preds.push((p_range.clone(), range_term.clone()));
        owl_emit_subject(&mut out, &subject, &preds);

        // `FieldType::Enum` gets a real enumerated datatype: `a rdfs:Datatype ; owl:oneOf
        // (...)`, written as a flat `rdf:first`/`rdf:rest` chain (see the module header for
        // why not the `(...)` collection sugar).
        if let Some(values) = enum_values {
            owl_emit_one_of(
                &mut out,
                &range_term,
                &o_datatype,
                &p_type,
                &p_one_of,
                &p_first,
                &p_rest,
                &o_nil,
                &values,
            );
        }
    }

    // Links — one `owl:ObjectProperty` per `LinkType`, domain/range straight from the
    // `from_object_type_id`/`to_object_type_id` pair (both already name `ObjectType`s
    // declared above, so they resolve to the same class IRIs).
    for lt in &ontology.link_types {
        let subject = owl_iri(&owl_local_iri(&base, &lt.link_type_id));
        let mut preds = vec![(p_type.clone(), o_object_property.clone())];
        if !lt.name.is_empty() {
            preds.push((p_label.clone(), owl_lit(&lt.name)));
        }
        if !lt.description.is_empty() {
            preds.push((p_comment.clone(), owl_lit(&lt.description)));
        }
        preds.push((
            p_domain.clone(),
            owl_iri(&owl_local_iri(&base, &lt.from_object_type_id)),
        ));
        preds.push((
            p_range.clone(),
            owl_iri(&owl_local_iri(&base, &lt.to_object_type_id)),
        ));
        owl_emit_subject(&mut out, &subject, &preds);
    }

    out
}

/// The ontology's write-side base namespace. `ontology_id` is often a bare slug
/// (`civic_ontology()`'s is `"civic"`), not a URL — minting IRIs under it directly
/// (`civic#civic.place`) would parse fine in this crate's own `parse_turtle` (which
/// accepts any `<...>`-delimited byte sequence) but isn't a real absolute IRI by the
/// spec real OWL tooling expects. Any `ontology_id` that already looks like a URI
/// (`://` or an explicit `urn:` scheme — the shape `lift_owl` sets `ontology_id` to
/// when it reads a real published ontology, e.g. SEPA/SAREF/OEO) is trusted as-is;
/// a bare slug gets a `urn:` wrapper instead of silently emitting a non-absolute IRI.
fn owl_base_ns(ontology: &crate::Ontology) -> String {
    let id = ontology.ontology_id.trim_end_matches(['#', '/']);
    if id.contains("://") || id.starts_with("urn:") {
        format!("{id}#")
    } else {
        format!("urn:bedrock:ontology:{id}#")
    }
}

/// `<base><local_id>` — the write side's IRI-minting convention, kept to one place so
/// every class/property/link reference (definitions and the domain/range that point at
/// them) resolves to the identical string.
fn owl_local_iri(base: &str, local_id: &str) -> String {
    format!("{base}{local_id}")
}

/// Percent-encode the handful of bytes that would break a Turtle `<...>` token
/// (`read_iri` in `hashtrinity`'s parser treats a raw `<` as an error and a raw `>` as
/// the terminator — see `parse_turtle`'s grammar notes above). Ordinary
/// `object_type_id`/`property_type_id`/`link_type_id` strings in this crate never hit
/// this path; it exists so a stray one degrades to a valid IRI instead of broken Turtle.
fn owl_esc_iri(s: &str) -> String {
    s.replace('<', "%3C")
        .replace('>', "%3E")
        .replace(' ', "%20")
        .replace('"', "%22")
}

/// Wrap an already-resolved IRI string as a rendered Turtle term: `<iri>`.
fn owl_iri(s: &str) -> String {
    format!("<{}>", owl_esc_iri(s))
}

/// Escape a literal's `\`, `"`, and control chars the way `parse_turtle`'s `read_string`
/// unescapes them (`\" \\ \n \t \r`), then wrap as a rendered Turtle term: `"text"`.
fn owl_esc_literal(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn owl_lit(s: &str) -> String {
    format!("\"{}\"", owl_esc_literal(s))
}

/// A blank-node term: `_:label`. Every char `predicate_type_id`/`property_type_id`
/// strings in this crate use (letters, digits, `.`, `_`) is already inside
/// `parse_turtle`'s blank-node-label charset, so no escaping is needed here — unlike
/// `owl_iri`, this deliberately does not attempt to sanitize an arbitrary string.
fn owl_bnode(label: &str) -> String {
    format!("_:{label}")
}

/// The XSD datatype (or, for `Enum`, an enumerated-datatype blank node) for a
/// `FieldType`. Returns `(rendered_range_term, Some(enum_values))` for `Enum` so the
/// caller can also emit the `owl:oneOf` block; `None` for every other variant.
///
/// The XSD choices mirror `xsd_to_field_type` above (the read side) so a property this
/// function writes and `lift_owl` reads back lands on the same `FieldType`: `Number` ->
/// `xsd:double` (`xsd_to_field_type` maps `double` back to `Number`), `Date` ->
/// `xsd:dateTime` (maps back to `Date`), `Boolean`/`Url` -> their one exact XSD atom.
/// `Object` (an inline nested schema, not a reference to another `ObjectType` — see the
/// module header) has no scalar to round-trip to, so it gets `rdfs:Literal`, RDF's own
/// "opaque literal" datatype, rather than a false `xsd:string`. `Array` takes its
/// element type's range — multi-valued properties just repeat the `rdfs:range` triple;
/// nothing here declares `owl:FunctionalProperty`, which is the cardinality constraint
/// that would actually need for a single value.
fn owl_field_type_range(ft: &crate::FieldType, prop_id: &str) -> (String, Option<Vec<String>>) {
    use crate::FieldType;
    match ft {
        FieldType::String | FieldType::Text | FieldType::Phone | FieldType::Email => {
            (owl_iri(&format!("{XSD}string")), None)
        }
        FieldType::Number => (owl_iri(&format!("{XSD}double")), None),
        FieldType::Boolean => (owl_iri(&format!("{XSD}boolean")), None),
        FieldType::Date => (owl_iri(&format!("{XSD}dateTime")), None),
        FieldType::Url => (owl_iri(&format!("{XSD}anyURI")), None),
        FieldType::Object(_) => (owl_iri(&format!("{RDFS}Literal")), None),
        FieldType::Array(inner) => {
            owl_field_type_range(inner.first().unwrap_or(&FieldType::String), prop_id)
        }
        FieldType::Enum(values) => (
            owl_bnode(&format!("enumtype_{}", owl_bnode_local(prop_id))),
            Some(values.clone()),
        ),
    }
}

/// `property_type_id` strings in this crate (`"civic.place.place_type"`, …) are already
/// blank-node-label-safe (letters/digits/`.`/`_`), so this only guards against a future
/// id that isn't — replacing anything outside that charset rather than emitting Turtle
/// `parse_turtle` would reject.
fn owl_bnode_local(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Append one Turtle subject block: `<term>\n    pred obj ;\n    ... ;\n    pred obj .\n\n`.
/// `preds` entries are already-rendered terms (`owl_iri(...)`/`owl_lit(...)`/a blank-node
/// label) — this only joins them with the right separators. It does not itself decide
/// IRI-vs-literal; see the module header for why that decision is made once, by the
/// caller, instead of sniffed from the string the way `render_turtle`'s
/// `turtle_format_object` does.
fn owl_emit_subject(out: &mut String, subject_term: &str, preds: &[(String, String)]) {
    out.push_str(subject_term);
    if preds.is_empty() {
        out.push_str(" .\n\n");
        return;
    }
    out.push('\n');
    for (i, (p, o)) in preds.iter().enumerate() {
        out.push_str("    ");
        out.push_str(p);
        out.push(' ');
        out.push_str(o);
        out.push_str(if i + 1 < preds.len() {
            " ;\n"
        } else {
            " .\n\n"
        });
    }
}

/// Emit an `owl:oneOf` enumerated datatype as flat triples: the datatype subject
/// (`a rdfs:Datatype ; owl:oneOf <list-head>`), then one `rdf:first`/`rdf:rest` pair per
/// list node, terminated `rdf:rest rdf:nil`. Never the `( ... )` collection shorthand —
/// see the module header for why (`parse_turtle` doesn't parse it).
#[allow(clippy::too_many_arguments)]
fn owl_emit_one_of(
    out: &mut String,
    datatype_term: &str,
    o_datatype: &str,
    p_type: &str,
    p_one_of: &str,
    p_first: &str,
    p_rest: &str,
    o_nil: &str,
    values: &[String],
) {
    if values.is_empty() {
        return;
    }
    let label = datatype_term.trim_start_matches("_:");
    let list_head = owl_bnode(&format!("{label}_list0"));
    owl_emit_subject(
        out,
        datatype_term,
        &[
            (p_type.to_string(), o_datatype.to_string()),
            (p_one_of.to_string(), list_head),
        ],
    );
    for (i, v) in values.iter().enumerate() {
        let node = owl_bnode(&format!("{label}_list{i}"));
        let rest = if i + 1 < values.len() {
            owl_bnode(&format!("{label}_list{}", i + 1))
        } else {
            o_nil.to_string()
        };
        owl_emit_subject(
            out,
            &node,
            &[
                (p_first.to_string(), owl_lit(v)),
                (p_rest.to_string(), rest),
            ],
        );
    }
}

#[cfg(test)]
mod owl_write_tests {
    use super::*;
    use civic_fixture::civic_ontology;
    use wirefold::codec::syntax::{parse_turtle, Atom, SyntaxTerm};

    /// A private, test-only copy of the civic ontology this test module used to reach as
    /// `crate::civic_ontology` before civic.rs moved to the `domain-ontologies` crate
    /// (github.com/webfold-ai/domain-ontologies). Vendored rather than depended on: bedrock is the
    /// foundation these domain crates build on, so it shouldn't point back up at one of them even
    /// as a dev-dependency — this file's own OWL-export tests assert civic-specific ids
    /// throughout (`civic.place`, `civic.person.place_type`, …), so a different bedrock-local
    /// fixture (e.g. `tracker_ontology`) would mean rewriting every assertion, not swapping one
    /// function call. Not kept in sync with the real civic.rs — it doesn't need to be; this only
    /// has to keep exercising the OWL exporter's real-shaped-ontology path.
    mod civic_fixture {
        use crate::*;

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

        fn prop(
            id: &str,
            name: &str,
            vt: ValueType,
            required: bool,
            description: &str,
        ) -> PropertyType {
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
                 keyed on a named individual are an explicit non-goal.",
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
                "One point in a time series — a price tick, a grid-intensity reading, a weather observation, a water-quality sample.",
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
                "A catalogue entry — a dataset and its distributions/resources. Maps near-1:1 to DCAT.",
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
                    prop("civic.dataset.distributions", "distributions", text(), false, "dcat:Distribution list, serialised as JSON."),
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
                description: "The Tasmanian/Australian open-data ontology — canonical entity model keyed on public identifiers (ABN, GNAF PID, DOI, postcode/LGA/SA2).".into(),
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
    }

    /// Pull the object strings for `(subject_iri, predicate_iri)` out of a parsed
    /// `SyntaxTerm::Bu(subjects)` document — the same lifted shape `lift_owl` walks.
    fn objects_of<'a>(term: &'a SyntaxTerm, subject: &str, predicate: &str) -> Vec<&'a str> {
        let SyntaxTerm::Bu(subjects) = term else {
            return Vec::new();
        };
        for (s, preds) in subjects {
            if s != subject {
                continue;
            }
            let SyntaxTerm::Bu(preds) = preds else {
                continue;
            };
            for (p, objs) in preds {
                if p != predicate {
                    continue;
                }
                let SyntaxTerm::Fourth(items) = objs else {
                    continue;
                };
                return items
                    .iter()
                    .filter_map(|t| match t {
                        SyntaxTerm::B(Atom::Str(s)) => Some(s.as_str()),
                        _ => None,
                    })
                    .collect();
            }
        }
        Vec::new()
    }

    /// Same as `objects_of`, for a predicate whose objects are string literals rather
    /// than IRIs/blank nodes: the parser's own `Atom::Str` keeps a literal's surrounding
    /// `"..."` (and any `^^`/`@lang` suffix) as part of the string — `lift_owl` always
    /// runs that through `parse_literal` before comparing it to anything, so the test
    /// does the same instead of asserting against the raw quoted form.
    fn literal_objects_of(term: &SyntaxTerm, subject: &str, predicate: &str) -> Vec<String> {
        objects_of(term, subject, predicate)
            .into_iter()
            .map(|raw| parse_literal(raw).0)
            .collect()
    }

    /// The base test fixture: a real ontology already in this crate (`civic_ontology`),
    /// not a hand-rolled toy — per the task brief, and because it's the same fixture
    /// `bedrock/src/ontology/civic.rs`'s own tests already trust.
    fn owl() -> String {
        ontology_to_owl(&civic_ontology())
    }

    #[test]
    fn output_is_syntactically_valid_turtle() {
        let ttl = owl();
        let parsed = parse_turtle(&ttl);
        assert!(
            parsed.is_ok(),
            "generated Turtle failed to parse: {:?}\n---\n{ttl}",
            parsed.err()
        );
    }

    #[test]
    fn a_class_round_trips_as_owl_class_with_label_and_comment() {
        let ttl = owl();
        let term = parse_turtle(&ttl).expect("valid Turtle");
        let place = "urn:bedrock:ontology:civic#civic.place";
        assert_eq!(objects_of(&term, place, RDF_TYPE), vec![OWL_CLASS]);
        assert_eq!(literal_objects_of(&term, place, RDFS_LABEL), vec!["Place"]);
        let comments = literal_objects_of(&term, place, RDFS_COMMENT);
        assert_eq!(comments.len(), 1);
        // Substring, not exact equality: `civic.place`'s real description contains an
        // em-dash, and `parse_turtle`'s `read_string` decodes non-ASCII UTF-8 byte-wise
        // (`other => out.push(other as char)` in `hashtrinity/src/codec/syntax/rdf.rs`),
        // which corrupts any multi-byte character on the way back in. That's a real
        // pre-existing bug in `hashtrinity`'s reader, out of scope for this file — the
        // ASCII portion round-tripping correctly is what this test is actually checking:
        // that this module escaped and emitted the literal right in the first place.
        assert!(
            comments[0].starts_with("An address / parcel / locality / LGA / SA2 / region"),
            "got: {:?}",
            comments[0]
        );
    }

    #[test]
    fn a_datatype_property_has_domain_and_an_xsd_range() {
        let ttl = owl();
        let term = parse_turtle(&ttl).expect("valid Turtle");
        let centroid_lat = "urn:bedrock:ontology:civic#civic.place.centroid_lat";
        assert_eq!(
            objects_of(&term, centroid_lat, RDF_TYPE),
            vec![OWL_DATATYPE_PROPERTY]
        );
        assert_eq!(
            objects_of(&term, centroid_lat, RDFS_DOMAIN),
            vec!["urn:bedrock:ontology:civic#civic.place"]
        );
        assert_eq!(
            objects_of(&term, centroid_lat, RDFS_RANGE),
            vec!["http://www.w3.org/2001/XMLSchema#double"],
            "FieldType::Number -> xsd:double, matching xsd_to_field_type's own reverse map"
        );
    }

    #[test]
    fn an_object_property_has_domain_and_range_from_the_link_type() {
        let ttl = owl();
        let term = parse_turtle(&ttl).expect("valid Turtle");
        let authored_by = "urn:bedrock:ontology:civic#civic.lt.document_author";
        assert_eq!(
            objects_of(&term, authored_by, RDF_TYPE),
            vec![OWL_OBJECT_PROPERTY]
        );
        assert_eq!(
            objects_of(&term, authored_by, RDFS_DOMAIN),
            vec!["urn:bedrock:ontology:civic#civic.document"]
        );
        assert_eq!(
            objects_of(&term, authored_by, RDFS_RANGE),
            vec!["urn:bedrock:ontology:civic#civic.person"]
        );
    }

    #[test]
    fn a_shared_domain_class_never_becomes_an_object_property() {
        // `civic.document.publisher_org_id` is a plain `text()` field, not a link — the
        // exact case the module header calls out: `FieldType` never names another
        // `ObjectType`, so this MUST land as `owl:DatatypeProperty`, never
        // `owl:ObjectProperty`, even though `civic.org` really is a real class in the
        // same ontology it could have pointed at.
        let ttl = owl();
        let term = parse_turtle(&ttl).expect("valid Turtle");
        let publisher = "urn:bedrock:ontology:civic#civic.document.publisher_org_id";
        assert_eq!(
            objects_of(&term, publisher, RDF_TYPE),
            vec![OWL_DATATYPE_PROPERTY]
        );
    }

    #[test]
    fn an_enum_field_becomes_a_real_owl_one_of_datatype_not_a_bare_xsd_string() {
        let ttl = owl();
        let term = parse_turtle(&ttl).expect("valid Turtle");
        let place_type = "urn:bedrock:ontology:civic#civic.place.place_type";
        let ranges = objects_of(&term, place_type, RDFS_RANGE);
        assert_eq!(ranges.len(), 1);
        let datatype = ranges[0];
        assert!(
            datatype.starts_with("_:"),
            "range is a blank-node datatype, not xsd:string"
        );
        assert_eq!(objects_of(&term, datatype, RDF_TYPE), vec![RDFS_DATATYPE]);
        let list_head = objects_of(&term, datatype, &format!("{OWL}oneOf"))
            .first()
            .copied()
            .expect("owl:oneOf present")
            .to_string();
        // Walk the rdf:first/rdf:rest chain and collect every enumerated value —
        // exercises RDF_FIRST/RDF_REST/RDF_NIL end to end, not just their presence.
        let mut collected = Vec::new();
        let mut node = list_head;
        loop {
            let first = literal_objects_of(&term, &node, RDF_FIRST);
            assert_eq!(first.len(), 1, "each list node has exactly one rdf:first");
            collected.push(first[0].clone());
            let rest = objects_of(&term, &node, RDF_REST);
            assert_eq!(rest.len(), 1, "each list node has exactly one rdf:rest");
            if rest[0] == RDF_NIL {
                break;
            }
            node = rest[0].to_string();
        }
        assert_eq!(
            collected,
            vec![
                "address",
                "parcel",
                "locality",
                "lga",
                "sa1",
                "sa2",
                "sa3",
                "sa4",
                "state",
                "meshblock",
                "region",
                "point"
            ]
        );
    }

    #[test]
    fn round_trips_through_lift_owl_back_into_an_ontology_store() {
        // The strongest available check: not just "parses", but "the crate's own OWL
        // ingest bridge (`OntologyStore::load_from_owl_turtle`, `import.rs`) accepts it
        // and lands the classes as rows" — the write path and the read path agreeing.
        use crate::OntologyStore;
        let ttl = owl();
        let mut store = OntologyStore::with_ontology_defaults();
        store
            .load_from_owl_turtle(&ttl)
            .expect("bedrock's own OWL reader accepts bedrock's own OWL writer's output");
        for id in [
            "urn:bedrock:ontology:civic#civic.place",
            "urn:bedrock:ontology:civic#civic.org",
            "urn:bedrock:ontology:civic#civic.person",
            "urn:bedrock:ontology:civic#civic.document",
            "urn:bedrock:ontology:civic#civic.observation",
            "urn:bedrock:ontology:civic#civic.dataset",
        ] {
            assert!(
                store
                    .get_row::<crate::ObjectType>("object_type", id)
                    .is_some(),
                "{id} did not round-trip"
            );
        }
    }
}
