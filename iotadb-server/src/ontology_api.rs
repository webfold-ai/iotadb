//! Native iotaDB ontology HTTP adapter. Writes seal a fork before publishing it.
use crate::corpus_explorer::{now, Explorer, Slice};
use iotadb::http_stack::{Method, PathParams, Request, Response, Router, StatusCode};
use iotadb::ontology::{
    derive_fingerprint, load_finding_instances, parse_findings_entries, Cardinality, Entity,
    Episode, FieldType, FindingProvenance, LinkType, ObjectType, Ontology, OntologyStore, Property,
    PropertyType, PropertyValue, Relationship, Relationships, ValueType, FINDING_TYPE_ID,
    SOURCE_OF,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Clone, Serialize, Deserialize, wirefold::Term)]
struct ObjectDef {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    properties: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize, wirefold::Term)]
struct LinkDef {
    name: String,
    from_type: String,
    to_type: String,
}
#[derive(Clone, Serialize, Deserialize, wirefold::Term)]
struct Definition {
    id: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    object_types: Vec<ObjectDef>,
    #[serde(default)]
    link_types: Vec<LinkDef>,
}
#[derive(Clone, Serialize, Deserialize, wirefold::Term, PartialEq)]
struct Provenance {
    url: String,
    title: String,
    captured_at: String,
}
#[derive(Clone, Serialize, Deserialize, wirefold::Term)]
struct Instance {
    entity: Entity,
    label: String,
    provenance: Vec<Provenance>,
}
#[derive(Clone, Serialize, Deserialize, wirefold::Term)]
struct Relation {
    from_id: String,
    link_type: String,
    to_id: String,
    provenance_url: String,
}
#[derive(Clone, Serialize, Deserialize, wirefold::Term)]
struct Document {
    definition: Definition,
    entities: Vec<Instance>,
    relations: Vec<Relation>,
    updated_at: u64,
}
#[derive(Deserialize)]
struct Materialize {
    source: Slice,
    rules: Vec<Rule>,
}
#[derive(Deserialize)]
struct Rule {
    kind: String,
    entity_type: String,
    link_type: Option<String>,
    field: Option<String>,
    pattern: Option<String>,
    label: Option<String>,
}
/// One findings ingest (Orca item 949 slice 2, matrix row S02): a scope, the S02 producer
/// labels, whether the caller vouches for the source, and the payload in any accepted shape
/// (SARIF log, scan JSONL, report document, or record objects).
#[derive(Deserialize)]
struct FindingsIngest {
    scope: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    repository: String,
    #[serde(default)]
    verified: bool,
    payload: Value,
}

fn valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
}
impl Definition {
    fn validate(&self) -> Result<(), String> {
        if !valid(&self.id)
            || self.name.len() > 512
            || self.description.len() > 4096
            || self.object_types.len() > 64
            || self.link_types.len() > 128
        {
            return Err("ontology definition exceeds bounds or invalid id".into());
        }
        let mut types = BTreeSet::new();
        for t in &self.object_types {
            if !valid(&t.name)
                || !types.insert(&t.name)
                || t.description.len() > 4096
                || t.properties.len() > 64
                || t.properties.iter().any(|p| !valid(p))
            {
                return Err("invalid or duplicate object type/property".into());
            }
        }
        let mut links = BTreeSet::new();
        for l in &self.link_types {
            if !valid(&l.name)
                || !links.insert(&l.name)
                || !types.contains(&l.from_type)
                || !types.contains(&l.to_type)
            {
                return Err("invalid link type or endpoint".into());
            }
        }
        Ok(())
    }
    fn native(&self) -> Ontology {
        Ontology {
            ontology_id: format!("urn:iotadb:ontology:{}", self.id),
            name: self.name.clone(),
            description: self.description.clone(),
            spaces: vec![],
            object_types: self
                .object_types
                .iter()
                .map(|o| ObjectType {
                    object_type_id: o.name.clone(),
                    name: o.name.clone(),
                    description: o.description.clone(),
                    space_id: self.id.clone(),
                    extends: None,
                    property_types: o
                        .properties
                        .iter()
                        .map(|p| PropertyType {
                            property_type_id: p.clone(),
                            name: p.clone(),
                            description: String::new(),
                            value_type: ValueType {
                                value_type_id: "string".into(),
                                name: "String".into(),
                                description: String::new(),
                                base_type: FieldType::String,
                                constraints: vec![],
                            },
                            required: false,
                            primary_key: false,
                            shared: false,
                        })
                        .collect(),
                    link_type_ids: vec![],
                    action_type_ids: vec![],
                    dataset_ids: vec![],
                    model_ids: vec![],
                })
                .collect(),
            value_types: vec![],
            link_types: self
                .link_types
                .iter()
                .map(|l| LinkType {
                    link_type_id: l.name.clone(),
                    name: l.name.clone(),
                    description: String::new(),
                    from_object_type_id: l.from_type.clone(),
                    to_object_type_id: l.to_type.clone(),
                    cardinality: Cardinality::ManyToMany,
                    specializes: None,
                })
                .collect(),
            action_types: vec![],
            functions: vec![],
            datasets: vec![],
            models: vec![],
        }
    }
}
/// One property value as plain JSON: every [`PropertyValue`] variant unwrapped, so a page
/// reads `"medium"` and `9.8` instead of the serde-tagged forms.
fn property_json(v: &PropertyValue) -> Value {
    match v {
        PropertyValue::Null => Value::Null,
        PropertyValue::Boolean(b) => json!(b),
        PropertyValue::Number(n) => json!(n),
        PropertyValue::String(s)
        | PropertyValue::Text(s)
        | PropertyValue::Enum(s)
        | PropertyValue::Date(s)
        | PropertyValue::Url(s)
        | PropertyValue::Email(s)
        | PropertyValue::Phone(s) => json!(s),
        PropertyValue::Array(items) => Value::Array(items.iter().map(property_json).collect()),
        PropertyValue::Object(props) => props
            .iter()
            .map(|p| (p.name.clone(), property_json(&p.value)))
            .collect::<serde_json::Map<String, Value>>()
            .into(),
    }
}

/// The episodes supporting one finding entity, walked from the edge face (episode → source_of
/// → finding). Sorted by episode id so a page is deterministic; a finding re-ingested under a
/// new upload carries every episode it ever had. `with_content` includes each episode's
/// content — the complete source record as received — under an explicit `episodes=full` query
/// flag, so a page can prove source retention without paying for it by default.
fn finding_episodes(store: &OntologyStore, entity_id: &str, with_content: bool) -> Vec<Value> {
    let mut eps: Vec<(String, Value)> = Vec::new();
    for ((from, to), rel) in store.edges.iter() {
        if to == entity_id && rel.relationship_type == SOURCE_OF {
            if let Some(ep) = store.get_row::<Episode>("episode", from) {
                let mut item = json!({
                    "episode_id": from,
                    "source_id": ep.source_id,
                    "verified": ep.verified,
                    "ingested_at": ep.ingested_at,
                    "tags": ep.tags,
                });
                if with_content {
                    item["content"] = json!(ep.content);
                }
                eps.push((from.clone(), item));
            }
        }
    }
    eps.sort_by(|a, b| a.0.cmp(&b.0));
    eps.into_iter().map(|(_, v)| v).collect()
}
fn counts(d: &Document) -> (BTreeMap<String, usize>, BTreeMap<String, usize>, usize) {
    let mut entities = BTreeMap::new();
    let mut links = BTreeMap::new();
    let mut provenance = 0;
    for e in &d.entities {
        *entities.entry(e.entity.schema_id.clone()).or_default() += 1;
        provenance += e.provenance.len();
    }
    for r in &d.relations {
        *links.entry(r.link_type.clone()).or_default() += 1;
    }
    (entities, links, provenance)
}
/// A bounded, deterministic subgraph for the Explorer canvas. With `around`, the entity and its
/// neighbours; otherwise a sample spread round-robin across entity types (optionally one type).
/// Edges are the relations whose endpoints are both in the node set. Totals describe the whole
/// document so the client never derives "N of M" itself.
fn graph(
    d: &Document,
    limit: usize,
    around: Option<&str>,
    only_type: Option<&str>,
) -> Result<Value, String> {
    let by_id: BTreeMap<&str, &Instance> = d
        .entities
        .iter()
        .map(|e| (e.entity.entity_id.as_str(), e))
        .collect();
    let mut ids: Vec<&str> = Vec::new();
    let mut neighbour_total = None;
    if let Some(center) = around {
        if !by_id.contains_key(center) {
            return Err("unknown entity".into());
        }
        ids.push(center);
        let mut seen: BTreeSet<&str> = BTreeSet::from([center]);
        for r in &d.relations {
            let other = if r.from_id == center {
                &r.to_id
            } else if r.to_id == center {
                &r.from_id
            } else {
                continue;
            };
            if by_id.contains_key(other.as_str())
                && seen.insert(other.as_str())
                && ids.len() < limit
            {
                ids.push(other.as_str());
            }
        }
        neighbour_total = Some(seen.len() - 1);
    } else {
        let mut lanes: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for e in d
            .entities
            .iter()
            .filter(|e| only_type.is_none_or(|t| t == e.entity.schema_id))
        {
            lanes
                .entry(e.entity.schema_id.as_str())
                .or_default()
                .push(e.entity.entity_id.as_str());
        }
        let mut round = 0;
        while ids.len() < limit && lanes.values().any(|l| round < l.len()) {
            for l in lanes.values() {
                if round < l.len() && ids.len() < limit {
                    ids.push(l[round]);
                }
            }
            round += 1;
        }
    }
    let keep: BTreeSet<&str> = ids.iter().copied().collect();
    let nodes: Vec<_> = ids
        .iter()
        .map(|i| {
            let e = by_id[i];
            json!({"id":i,"entity_type":e.entity.schema_id,"label":e.label})
        })
        .collect();
    let edges: Vec<_> = d
        .relations
        .iter()
        .filter(|r| keep.contains(r.from_id.as_str()) && keep.contains(r.to_id.as_str()))
        .collect();
    Ok(
        json!({"nodes":nodes,"edges":edges,"total_nodes":d.entities.len(),"total_edges":d.relations.len(),"neighbour_total":neighbour_total}),
    )
}
fn detail(d: &Document) -> Value {
    let (ec, lc, pc) = counts(d);
    json!({"id":d.definition.id,"name":d.definition.name,"description":d.definition.description,"object_types":d.definition.object_types,"link_types":d.definition.link_types,"entity_counts_by_type":ec,"link_counts_by_type":lc,"provenance_count":pc,"updated_at":d.updated_at})
}
fn literal(s: &str) -> String {
    serde_json::to_string(s).unwrap()
}
fn iri(s: &str) -> String {
    format!(
        "<urn:iotadb:{}>",
        s.bytes()
            .map(|b| if b.is_ascii_alphanumeric() || b"-_.:".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            })
            .collect::<String>()
    )
}

#[derive(Clone)]
pub struct OntologyApi {
    store: Arc<Mutex<OntologyStore>>,
    dir: Option<PathBuf>,
    explorer: Explorer,
}
impl OntologyApi {
    pub fn open(explorer: Explorer, dir: Option<PathBuf>) -> std::io::Result<Self> {
        let store = if let Some(dir) = &dir {
            if dir.exists() {
                iotadb::load_from_dir(64 * 1024, 256 * 1024, 1024 * 1024, dir)?
                    .ok_or_else(|| std::io::Error::other("missing ontology store"))?
            } else {
                OntologyStore::with_ontology_defaults()
            }
        } else {
            OntologyStore::with_ontology_defaults()
        };
        Ok(Self {
            store: Arc::new(Mutex::new(store)),
            dir,
            explorer,
        })
    }
    fn document(store: &OntologyStore, id: &str) -> Result<Document, String> {
        store
            .get_row("corpus_ontology", id)
            .ok_or_else(|| "ontology not found".into())
    }
    fn write(
        &self,
        f: impl FnOnce(&mut OntologyStore) -> Result<Value, String>,
    ) -> Result<Value, String> {
        let mut guard = self.store.lock().map_err(|_| "ontology lock poisoned")?;
        let mut fork = guard.clone();
        let response = f(&mut fork)?;
        if let Some(dir) = &self.dir {
            iotadb::seal_to_dir(&fork, dir).map_err(|e| e.to_string())?;
        }
        *guard = fork;
        Ok(response)
    }
    fn create(&self, d: Definition) -> Result<Value, String> {
        d.validate()?;
        self.write(|store| {
            let mut doc = store
                .get_row::<Document>("corpus_ontology", &d.id)
                .unwrap_or_else(|| Document {
                    definition: d.clone(),
                    entities: vec![],
                    relations: vec![],
                    updated_at: now(),
                });
            if store
                .rows
                .iter()
                .filter(|((k, _), _)| k == "corpus_ontology")
                .count()
                >= 100
                && store
                    .get_row::<Document>("corpus_ontology", &d.id)
                    .is_none()
            {
                return Err("ontology capacity exceeded".into());
            }
            if doc
                .entities
                .iter()
                .any(|e| !d.object_types.iter().any(|t| t.name == e.entity.schema_id))
                || doc
                    .relations
                    .iter()
                    .any(|r| !d.link_types.iter().any(|l| l.name == r.link_type))
            {
                return Err("schema update would orphan instances".into());
            }
            doc.definition = d;
            doc.updated_at = now();
            // Native catalogue is namespaced per ontology, preventing type-name collisions.
            let native = doc.definition.native();
            store.put_row("corpus_schema", &doc.definition.id, &native);
            store.put_row("corpus_ontology", &doc.definition.id, &doc);
            Ok(detail(&doc))
        })
    }
    async fn materialize(&self, id: String, m: Materialize) -> Result<Value, String> {
        if m.source.limit.unwrap_or(200) > 2000 || m.rules.len() > 16 || m.rules.is_empty() {
            return Err("materialization bounds exceeded".into());
        }
        // Validate every rule before scanning or mutating anything.
        let definition = {
            let store = self.store.lock().map_err(|_| "ontology lock poisoned")?;
            Self::document(&store, &id)?.definition
        };
        for r in &m.rules {
            if r.label.as_ref().is_some_and(|s| s.len() > 512)
                || r.pattern.as_ref().is_some_and(|s| s.len() > 1024)
            {
                return Err("rule text exceeds bounds".into());
            }
            if !definition
                .object_types
                .iter()
                .any(|t| t.name == r.entity_type)
            {
                return Err("unknown rule entity type".into());
            }
            if let Some(l) = &r.link_type {
                if !definition.link_types.iter().any(|t| &t.name == l) {
                    return Err("unknown rule link type".into());
                }
            }
            if !["domain_site_pages", "regex_entity", "keyword_topic"].contains(&r.kind.as_str()) {
                return Err("unsupported rule kind".into());
            }
            if r.kind == "regex_entity" {
                crate::corpus_transform::safe_regex(
                    r.pattern.as_deref().ok_or("regex rule needs pattern")?,
                )?;
            }
            if r.kind == "keyword_topic"
                && r.pattern
                    .as_deref()
                    .or(r.label.as_deref())
                    .is_none_or(str::is_empty)
            {
                return Err("keyword rule needs pattern or label".into());
            }
        }
        let pages = self
            .explorer
            .source(m.source.clone(), m.source.limit.unwrap_or(200))
            .await?;
        let api = self.clone();
        tokio::task::spawn_blocking(move ||api.write(|store| {
            let mut doc=Self::document(store,&id)?;if doc.definition.native()!=definition.native(){return Err("schema changed during scan; retry materialization".into());}let mut created=0;let mut updated=0;let mut links=0;let mut provenance=0;
            let mut index:BTreeMap<String,usize>=doc.entities.iter().enumerate().map(|(i,e)|(e.entity.entity_id.clone(),i)).collect();
            let mut rels=Relationships::new();for r in &doc.relations {rels.relate(&r.from_id,&r.link_type,&r.to_id);}
            for page in &pages {for rule in &m.rules {
                let input=match rule.field.as_deref().unwrap_or("title") {"url"=>page.url.as_str(),"domain"=>page.domain.as_str(),"host"=>page.host.as_str(),"path"=>page.path.as_str(),"title"=>page.title.as_str(),"excerpt"=>page.excerpt.as_str(),_=>return Err("unsupported extraction field".into())};
                let labels:Vec<String>=match rule.kind.as_str() {
                    "domain_site_pages"=>vec![page.domain.clone(),page.host.clone(),page.url.clone()],
                    "regex_entity"=>crate::corpus_transform::safe_regex(rule.pattern.as_deref().unwrap())?.captures_iter(input).take(32).filter_map(|c|c.get(1).or_else(||c.get(0)).map(|m|m.as_str().chars().take(512).collect())).collect(),
                    "keyword_topic"=>{let keyword=rule.pattern.as_deref().or(rule.label.as_deref()).unwrap();if input.to_lowercase().contains(&keyword.to_lowercase()){vec![rule.label.clone().unwrap_or_else(||keyword.into())]}else{vec![]}},_=>unreachable!(),
                };
                let mut ids=Vec::new();
                for label in labels {
                    let entity=Entity::canonical(&id,&rule.entity_type,&iotadb::ontology::canonical_key(&label).ok_or("invalid extraction label")?,&rule.entity_type,&page.url,vec![Property::new("label",PropertyValue::String(label.clone())),Property::new("url",PropertyValue::String(page.url.clone())),Property::new("domain",PropertyValue::String(page.domain.clone()))],1.0,now().to_string()).ok_or("invalid entity identity")?;
                    let eid=entity.entity_id.clone();ids.push(eid.clone());
                    let proof=Provenance{url:page.url.clone(),title:page.title.clone(),captured_at:page.captured_at.clone()};
                    if let Some(i)=index.get(&eid) {let existing=&mut doc.entities[*i];if !existing.provenance.contains(&proof){existing.provenance.push(proof);provenance+=1;}updated+=1;}else{index.insert(eid.clone(),doc.entities.len());doc.entities.push(Instance{entity:entity.clone(),label,provenance:vec![proof]});created+=1;provenance+=1;}
                    store.put_row(&format!("corpus_entity:{id}"),&eid,&entity);
                }
                if let Some(link)=&rule.link_type {
                    let schema=doc.definition.link_types.iter().find(|l|&l.name==link).ok_or("link disappeared")?;
                    // Rules never emit an ill-typed edge; cross-type links attach to matching source pages.
                    let from:Vec<_>=doc.entities.iter().filter(|e|e.entity.schema_id==schema.from_type && e.provenance.iter().any(|p|p.url==page.url)).map(|e|e.entity.entity_id.clone()).collect();
                    let to:Vec<_>=doc.entities.iter().filter(|e|e.entity.schema_id==schema.to_type && e.provenance.iter().any(|p|p.url==page.url)).map(|e|e.entity.entity_id.clone()).collect();
                    for a in &from {for b in &to {if a!=b && (ids.contains(a)||ids.contains(b)) && rels.tuple(a,link,b).is_none(){rels.relate(a,link,b);if doc.relations.len()>=50_000{return Err("ontology relationship capacity exceeded".into());}doc.relations.push(Relation{from_id:a.clone(),link_type:link.clone(),to_id:b.clone(),provenance_url:page.url.clone()});store.put_relationship(Relationship::new(format!("{id}:{a}:{link}:{b}"),a,b,link,vec![]));links+=1;}}}
                }
                if doc.entities.len()>20_000 || doc.relations.len()>50_000 || doc.entities.iter().map(|e|e.provenance.len()).sum::<usize>()>100_000{return Err("ontology instance capacity exceeded".into());}
            }}
            doc.updated_at=now();store.put_row("corpus_ontology",&id,&doc);Ok(json!({"entities_created":created,"entities_updated":updated,"links_created":links,"pages_scanned":pages.len(),"provenance_records":provenance}))
        })).await.map_err(|_|"ontology worker failed")?
    }
    /// POST /ontology/v1/findings/ingest — the findings ingest route (matrix row S02). A
    /// finding arrives from talon SARIF or JSONL, a caretaker-review report, or a manual
    /// object; every record lands as a `finding` entity with its provenance triple and the
    /// fingerprint is the dedup identity, so the same payload re-sent updates instead of
    /// duplicating. Authenticated like every route on this router (the final-router kleis
    /// gate); scoped by the body's `scope` validated like an ontology id.
    fn ingest_findings(&self, body: FindingsIngest) -> Result<Value, String> {
        if !valid(&body.scope) {
            return Err("invalid findings scope".into());
        }
        if body.source.len() > 128 || body.repository.len() > 256 {
            return Err("findings labels exceed bounds".into());
        }
        let entries = parse_findings_entries(&body.payload).map_err(|e| e.to_string())?;
        if entries.len() > 512 {
            return Err("findings upload exceeds 512 records".into());
        }
        // The envelope's S02 labels fill any record that does not carry its own, so a SARIF
        // or JSONL upload (whose per-result records have no repository field) is labelled
        // with the repository and source the request declares. The envelope scope is the
        // record's NAMESPACE, written nowhere on the entity — the record's own `scope`
        // column stays the upstream in-scope/out-of-scope annotation.
        let mut entries = entries;
        for entry in &mut entries {
            if entry.record.source.is_empty() && !body.source.is_empty() {
                entry.record.source = body.source.clone();
            }
            if entry.record.repository.is_empty() && !body.repository.is_empty() {
                entry.record.repository = body.repository.clone();
            }
        }
        // The upload id is content-derived: the same payload re-sent lands on the same
        // data-source row, so a retry is a replay, not a second scan.
        let payload_text = body.payload.to_string();
        let upload_id =
            derive_fingerprint(&[&body.scope, &body.source, &body.repository, &payload_text]);
        let source_label = if body.source.is_empty() {
            "manual".to_string()
        } else {
            body.source.clone()
        };
        let received_at = now().to_string();
        let mut created = 0usize;
        let mut updated = 0usize;
        let mut entity_ids = Vec::new();
        self.write(|store| {
            for entry in &entries {
                // The episode retains the COMPLETE record as received — the source object
                // before normalisation, with every upstream column and its absent/null
                // state — while the store's read face carries the normalised record.
                let raw = entry.source.to_string();
                let provenance = FindingProvenance {
                    upload_id: &upload_id,
                    source_label: &source_label,
                    repository: &body.repository,
                    raw: &raw,
                    verified: body.verified,
                    received_at: &received_at,
                };
                let landed = load_finding_instances(store, &body.scope, &entry.record, &provenance)
                    .map_err(|e| format!("finding {}: {e}", entry.record.fingerprint))?;
                if landed.created {
                    created += 1;
                } else {
                    updated += 1;
                }
                entity_ids.push(landed.entity_id);
            }
            Ok(json!({
                "scope": body.scope,
                "upload_id": upload_id,
                "received": entries.len(),
                "created": created,
                "updated": updated,
                "entities": entity_ids,
            }))
        })
    }
    async fn handle(&self, req: Request, action: &'static str) -> Response {
        let id = req
            .extensions()
            .get::<PathParams>()
            .and_then(|p| p.get("id"))
            .unwrap_or("")
            .to_string();
        if !id.is_empty() && !valid(&id) {
            return crate::corpus_explorer::error("invalid ontology id");
        }
        if req.body().len() > 128 * 1024 {
            return crate::corpus_explorer::error("ontology request exceeds 128 KiB");
        }
        let result = if action == "create" {
            match serde_json::from_slice(req.body()) {
                Ok(d) => {
                    let api = self.clone();
                    tokio::task::spawn_blocking(move || api.create(d))
                        .await
                        .unwrap_or_else(|_| Err("ontology worker failed".into()))
                }
                Err(e) => Err(e.to_string()),
            }
        } else if action == "ingest_findings" {
            match serde_json::from_slice(req.body()) {
                Ok(m) => {
                    let api = self.clone();
                    tokio::task::spawn_blocking(move || api.ingest_findings(m))
                        .await
                        .unwrap_or_else(|_| Err("ontology worker failed".into()))
                }
                Err(e) => Err(e.to_string()),
            }
        } else if action == "materialize" {
            match serde_json::from_slice(req.body()) {
                Ok(m) => self.materialize(id, m).await,
                Err(e) => Err(e.to_string()),
            }
        } else {
            let api = self.clone();
            tokio::task::spawn_blocking(move || api.read(&req, &id, action))
                .await
                .unwrap_or_else(|_| Err("ontology worker failed".into()))
        };
        match result {
            Ok(v) => crate::corpus_explorer::json(StatusCode::OK, &v),
            Err(e) => crate::corpus_explorer::error(e),
        }
    }
    fn read(&self, req: &Request, id: &str, action: &str) -> Result<Value, String> {
        let store = self.store.lock().map_err(|_| "ontology lock poisoned")?;
        if action == "list" {
            let mut items = Vec::new();
            for ((kind, id), _) in store.rows.iter() {
                if kind == "corpus_ontology" {
                    let d = Self::document(&store, id)?;
                    items.push(json!({"id":id,"name":d.definition.name,"description":d.definition.description,"object_type_count":d.definition.object_types.len(),"link_type_count":d.definition.link_types.len(),"entity_count":d.entities.len(),"link_count":d.relations.len(),"updated_at":d.updated_at}));
                }
            }
            return Ok(json!({"items":items}));
        }
        // GET /ontology/v1/findings — the read face of the finding record. The id-less
        // action returns before the corpus-document lookup; scoping is the required
        // `scope` parameter, filters are the enum properties, and each item carries the
        // episodes that support it (the provenance walk the ingest wrote).
        if action == "findings" {
            let p = crate::corpus_explorer::params(req);
            let scope = p.get("scope").map(String::as_str).unwrap_or("");
            if scope.is_empty() || !valid(scope) {
                return Err("findings list needs a valid scope".into());
            }
            let limit = p
                .get("limit")
                .map(|v| v.parse::<usize>().unwrap_or(usize::MAX))
                .unwrap_or(200);
            let offset = p
                .get("offset")
                .map(|v| v.parse::<usize>().unwrap_or(usize::MAX))
                .unwrap_or(0);
            if limit > 2000 || offset > 100_000 {
                return Err("findings pagination exceeds bounds".into());
            }
            let prefix = format!("{scope}/{FINDING_TYPE_ID}/");
            let mut matched: Vec<(String, Entity)> = Vec::new();
            for ((kind, id), _) in store.rows.iter() {
                if kind != "entity" || !id.starts_with(&prefix) {
                    continue;
                }
                let Some(entity) = store.get_row::<Entity>("entity", id) else {
                    continue;
                };
                let prop_is = |name: &str, want: Option<&String>| -> bool {
                    want.is_none_or(|s| {
                        entity
                            .property(name)
                            .and_then(|v| match v {
                                PropertyValue::Enum(e) => Some(e.clone()),
                                PropertyValue::String(e) => Some(e.clone()),
                                _ => None,
                            })
                            .as_deref()
                            == Some(s.as_str())
                    })
                };
                if !prop_is("severity", p.get("severity"))
                    || !prop_is("status", p.get("status"))
                    || !prop_is("triage_status", p.get("triage_status"))
                    || !prop_is("workflow_status", p.get("workflow_status"))
                {
                    continue;
                }
                matched.push((id.clone(), entity));
            }
            matched.sort_by(|a, b| a.0.cmp(&b.0));
            let total = matched.len();
            let items: Vec<_> = matched
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|(id, entity)| {
                    json!({
                        "entity_id": id,
                        "properties": entity
                            .properties
                            .iter()
                            .map(|p| (p.name.clone(), property_json(&p.value)))
                            .collect::<BTreeMap<_, _>>(),
                        "provenance": finding_episodes(
                            &store,
                            &id,
                            p.get("episodes").map(String::as_str) == Some("full"),
                        ),
                    })
                })
                .collect();
            return Ok(json!({"scope": scope, "total": total, "items": items}));
        }
        let d = Self::document(&store, id)?;
        let p = crate::corpus_explorer::params(req);
        if action == "detail" {
            return Ok(detail(&d));
        }
        let limit = p
            .get("limit")
            .map(|v| v.parse::<usize>().unwrap_or(usize::MAX))
            .unwrap_or(50);
        let offset = p
            .get("offset")
            .map(|v| v.parse::<usize>().unwrap_or(usize::MAX))
            .unwrap_or(0);
        if limit > 2000 || offset > 100_000 {
            return Err("ontology pagination exceeds bounds".into());
        }
        if action == "entities" {
            let matches: Vec<_> = d
                .entities
                .iter()
                .filter(|e| {
                    p.get("type").is_none_or(|t| t == &e.entity.schema_id)
                        && p.get("q")
                            .is_none_or(|q| e.label.to_lowercase().contains(&q.to_lowercase()))
                })
                .collect();
            let items:Vec<_>=matches.iter().skip(offset).take(limit).map(|e|json!({"id":e.entity.entity_id,"entity_type":e.entity.schema_id,"label":e.label,"properties":e.entity.properties.iter().map(|p|(p.name.clone(),match &p.value {PropertyValue::String(s)=>json!(s),v=>json!(v)})).collect::<BTreeMap<_,_>>(),"provenance":e.provenance})).collect();
            return Ok(json!({"total":matches.len(),"items":items}));
        }
        if action == "graph" {
            let limit = if p.contains_key("limit") { limit } else { 40 };
            if limit == 0 || limit > 500 {
                return Err("graph limit must be 1 to 500".into());
            }
            return graph(
                &d,
                limit,
                p.get("around").map(String::as_str),
                p.get("type").map(String::as_str),
            );
        }
        if action == "relations" {
            let matches: Vec<_> = d
                .relations
                .iter()
                .filter(|r| {
                    p.get("type").is_none_or(|t| t == &r.link_type)
                        && p.get("entity_id")
                            .is_none_or(|id| id == &r.from_id || id == &r.to_id)
                })
                .collect();
            return Ok(
                json!({"total":matches.len(),"items":matches.into_iter().skip(offset).take(limit).collect::<Vec<_>>()}),
            );
        }
        let format = p.get("format").map(String::as_str).unwrap_or("json");
        if format == "json" {
            return Ok(
                json!({"ontology":d.definition,"entities":d.entities,"relations":d.relations,"updated_at":d.updated_at}),
            );
        }
        if !["owl", "turtle"].contains(&format) {
            return Err("unsupported ontology export".into());
        }
        let mut text = iotadb::ontology::ontology_to_owl(&d.definition.native());
        for e in &d.entities {
            let class = format!(
                "<urn:iotadb:ontology:{}#{}>",
                d.definition.id, e.entity.schema_id
            );
            text += &format!(
                "{} a {class} ; <http://www.w3.org/2000/01/rdf-schema#label> {} .\n",
                iri(&e.entity.entity_id),
                literal(&e.label)
            );
            for prop in &e.entity.properties {
                if let PropertyValue::String(value) = &prop.value {
                    text += &format!(
                        "{} <urn:iotadb:ontology:{}#{}> {} .\n",
                        iri(&e.entity.entity_id),
                        d.definition.id,
                        prop.name,
                        literal(value)
                    );
                }
            }
            for p in &e.provenance {
                let source = format!(
                    "<{}>",
                    p.url
                        .replace('<', "%3C")
                        .replace('>', "%3E")
                        .replace(' ', "%20")
                );
                text += &format!(
                    "{} <http://www.w3.org/ns/prov#wasDerivedFrom> {source} .\n",
                    iri(&e.entity.entity_id)
                );
            }
        }
        for r in &d.relations {
            text += &format!(
                "{} <urn:iotadb:ontology:{}#{}> {} .\n",
                iri(&r.from_id),
                d.definition.id,
                r.link_type,
                iri(&r.to_id)
            );
        }
        Ok(json!({"format":format,"exported_text":text}))
    }
    pub fn router(&self) -> Router {
        let mut r = Router::new();
        for (method, path, action) in [
            (Method::GET, "/ontology/v1/ontologies", "list"),
            (Method::POST, "/ontology/v1/ontologies", "create"),
            (
                Method::POST,
                "/ontology/v1/findings/ingest",
                "ingest_findings",
            ),
            (Method::GET, "/ontology/v1/findings", "findings"),
            (Method::GET, "/ontology/v1/ontologies/:id", "detail"),
            (
                Method::POST,
                "/ontology/v1/ontologies/:id/materialize",
                "materialize",
            ),
            (
                Method::GET,
                "/ontology/v1/ontologies/:id/entities",
                "entities",
            ),
            (
                Method::GET,
                "/ontology/v1/ontologies/:id/relations",
                "relations",
            ),
            (Method::GET, "/ontology/v1/ontologies/:id/graph", "graph"),
            (Method::GET, "/ontology/v1/ontologies/:id/export", "export"),
        ] {
            let api = self.clone();
            r = r.route(method, path, move |req| {
                let api = api.clone();
                async move { api.handle(req, action).await }
            });
        }
        r
    }
}
