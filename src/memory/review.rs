//! Attributed GitHub review comments on the iotaDB posting journal.
//! A page owns references only. All projections join them to live evidence at read time.

use crate::posting_durable::{PostingDoc, PostingStore};
use kleis::sha256::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const PREFIX: &str = "__iotadb_review_v1_";
const MAX_LINKS: usize = 1000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub workspace: String,
    pub page: String,
    pub action: Action,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase", deny_unknown_fields)]
pub enum Action {
    Record {
        review: Review,
    },
    Link {
        block: String,
        id: String,
    },
    Unlink {
        block: String,
        id: String,
        generation: u64,
    },
    Resolve {
        block: String,
    },
    Recall {
        repo: String,
        file: Option<String>,
        pr: Option<u64>,
    },
    Expertise {
        repo: String,
        file: Option<String>,
        pr: Option<u64>,
    },
    Retract {
        block: String,
        id: String,
        generation: u64,
        operation_id: String,
        reason: Reason,
    },
    #[serde(rename = "retract_status")]
    RetractStatus {
        operation_id: String,
    },
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    Superseded,
    Incorrect,
    Sensitive,
}

// Stored beside the tenant's evidence in the same journal write as the tombstone.
// A receipt is private to the initiating account and the original authorization scope.
#[derive(Deserialize, Serialize)]
struct Receipt {
    retracted: bool,
    scope: String,
    operation_id: String,
    actor: String,
    tenant: String,
    workspace: String,
    page: String,
    block: String,
    generation: u64,
    id: String,
    repo: String,
    reason: Reason,
    at: String,
}

// Missing fields take invalid sentinels so validate() can name them without echoing input.
#[derive(Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Review {
    repo: String,
    pr: u64,
    file: String,
    reviewer: String,
    date: String,
    revision: String,
    comment: u64,
    source_url: String,
}

#[derive(Deserialize, Serialize)]
struct Evidence {
    id: String,
    tenant: String,
    source_auth: String,
    // None is a permanent tombstone. Re-import cannot revive the source.
    review: Option<Review>,
}

// The tenant table also holds receipts. Preserve the existing evidence format
// and treat a slot occupied by the other record type as unavailable.
#[derive(Deserialize)]
#[serde(untagged)]
enum Row {
    Evidence(Evidence),
    Receipt(Receipt),
}

#[derive(Deserialize, Serialize)]
struct Link {
    block: String,
    id: String,
    // Bindings written before scoped unlink are the first generation.
    #[serde(default = "first_generation")]
    generation: u64,
    #[serde(default)]
    unlinked: bool,
}

fn first_generation() -> u64 {
    1
}

#[derive(Debug)]
pub enum Error {
    Invalid(&'static str),
    Unavailable,
    Conflict,
    Storage,
}

fn identifier(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// One workspace or page component, safe in a review permission object.
pub fn component(s: &str) -> bool {
    identifier(s) && !matches!(s, "." | "..")
}

/// A canonical repository coordinate accepted by the review face.
pub fn valid_repo(repo: &str) -> bool {
    matches!(repo.split('/').collect::<Vec<_>>().as_slice(),
        ["github.com", owner, name] if component(owner) && component(name))
        && repo == repo.to_ascii_lowercase()
        && !repo.ends_with(".git")
}

fn valid_file(path: &str) -> bool {
    path.len() <= 1024
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|s| !s.trim().is_empty() && !matches!(s, "." | ".."))
}

impl Review {
    fn id(&self, tenant: &str) -> String {
        // A metadata correction must not change the identity of a retracted comment.
        sha256_hex(format!("{tenant}\0{}\0{}", self.repo, self.comment).as_bytes())
    }

    fn validate(&self) -> Result<(), Error> {
        for (field, valid) in [
            ("repo", valid_repo(&self.repo)),
            ("pr", self.pr > 0),
            ("file", valid_file(&self.file)),
            (
                "reviewer",
                component(&self.reviewer) && self.reviewer == self.reviewer.to_ascii_lowercase(),
            ),
            (
                "date",
                self.date.len() == 20
                    && self.date.ends_with('Z')
                    && chrono::DateTime::parse_from_rfc3339(&self.date).is_ok(),
            ),
            (
                "revision",
                self.revision.len() == 40 && self.revision.bytes().all(|b| b.is_ascii_hexdigit()),
            ),
            ("comment", self.comment > 0),
            (
                "source_url",
                self.source_url
                    == format!(
                        "https://{}/pull/{}#discussion_r{}",
                        self.repo, self.pr, self.comment
                    ),
            ),
        ] {
            if !valid {
                return Err(Error::Invalid(field));
            }
        }
        Ok(())
    }
}

// Keep the full identity in the payload. A collision on the u64 posting slot fails closed.
fn slot(id: &str) -> Result<u64, Error> {
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Invalid("id"));
    }
    u64::from_str_radix(&id[..16], 16).map_err(|_| Error::Invalid("id"))
}

fn block_slot(block: &str) -> Result<u64, Error> {
    if !component(block) {
        return Err(Error::Invalid("block"));
    }
    slot(&sha256_hex(block.as_bytes()))
}

fn document(id: u64, value: &impl Serialize) -> Result<PostingDoc, Error> {
    Ok(PostingDoc {
        id,
        text: String::new(),
        payload: serde_json::to_string(value).map_err(|_| Error::Storage)?,
    })
}

fn put(
    store: &mut PostingStore,
    table: &str,
    key: u64,
    value: &impl Serialize,
) -> Result<(), Error> {
    store
        .upsert(table, vec![document(key, value)?])
        .map(|_| ())
        .map_err(|_| Error::Storage)
}

fn decode<T: serde::de::DeserializeOwned>(payload: &str) -> Result<T, Error> {
    serde_json::from_str(payload).map_err(|_| Error::Storage)
}

#[derive(Serialize)]
struct Citation {
    id: String,
    pr: u64,
    file: String,
    date: String,
    source_url: String,
}

#[derive(Serialize)]
struct Expert {
    reviewer: String,
    prs: usize,
    files: usize,
    latest: String,
    records: Vec<Citation>,
}

fn expertise(records: Vec<Evidence>) -> Value {
    let mut groups = BTreeMap::<String, Vec<Citation>>::new();
    for record in records {
        let Some(r) = record.review else { continue };
        groups.entry(r.reviewer).or_default().push(Citation {
            id: record.id,
            pr: r.pr,
            file: r.file,
            date: r.date,
            source_url: r.source_url,
        });
    }
    let mut experts = Vec::new();
    for (reviewer, records) in groups {
        let prs = records.iter().map(|r| r.pr).collect::<BTreeSet<_>>().len();
        let files = records
            .iter()
            .map(|r| &r.file)
            .collect::<BTreeSet<_>>()
            .len();
        let latest = records
            .iter()
            .map(|r| r.date.as_str())
            .max()
            .unwrap_or_default()
            .to_owned();
        experts.push(Expert {
            prs,
            files,
            latest,
            reviewer,
            records,
        });
    }
    experts.sort_by(|a, b| {
        b.prs
            .cmp(&a.prs)
            .then_with(|| b.files.cmp(&a.files))
            .then_with(|| b.latest.cmp(&a.latest))
            .then_with(|| a.reviewer.cmp(&b.reviewer))
    });
    json!({"experts": experts})
}

impl Request {
    /// The server supplies tenant, actor and permission checks from the authenticated principal.
    /// Hold the posting lock across each read/modify/write, including tombstone checks.
    pub fn apply(
        self,
        store: &mut PostingStore,
        tenant: &str,
        actor: &str,
        permits: impl Fn(&str, &str) -> bool,
    ) -> Result<Value, Error> {
        use Error::{Conflict, Invalid, Unavailable};
        let Self {
            workspace,
            page,
            action,
        } = self;
        let doc = format!("oxynote:{workspace}:{page}");
        if !component(&workspace)
            || !component(&page)
            || !permits(&format!("workspace:{workspace}"), "read")
            || !permits(&doc, "read")
        {
            return Err(Unavailable);
        }
        let table = format!("{PREFIX}{}", sha256_hex(tenant.as_bytes()));
        let links = format!("{table}_{workspace}:{page}");
        let evidence = |store: &PostingStore, id: &str| -> Result<Option<Evidence>, Error> {
            let Some(raw) = store.payload(&table, slot(id)?) else {
                return Ok(None);
            };
            let Row::Evidence(e) = decode(raw)? else {
                return Err(Unavailable);
            };
            if e.tenant != tenant || e.id != id {
                return Err(Unavailable);
            }
            if let Some(review) = &e.review {
                if review.validate().is_err()
                    || review.id(tenant) != e.id
                    || e.source_auth != format!("repo:{}", review.repo)
                {
                    return Err(Error::Storage);
                }
            }
            Ok(Some(e))
        };
        let link = |store: &PostingStore, block: &str| -> Result<Option<Link>, Error> {
            let Some(raw) = store.payload(&links, block_slot(block)?) else {
                return Ok(None);
            };
            let target: Link = decode(raw)?;
            if target.block != block {
                return Err(Unavailable);
            }
            Ok(Some(target))
        };
        // A completed operation outlives its page binding. Reauthorize against its
        // recorded source, even if that block is now absent or points elsewhere.
        let receipt = |store: &PostingStore, operation_id: &str| -> Result<_, Error> {
            if !identifier(operation_id) {
                return Err(Invalid("operation_id"));
            }
            if !permits(&doc, "edit") {
                return Err(Unavailable);
            }
            let key = slot(&sha256_hex(format!("retract\0{operation_id}").as_bytes()))?;
            let Some(raw) = store.payload(&table, key) else {
                return Ok((key, None));
            };
            let Row::Receipt(saved) = decode(raw)? else {
                return Err(Unavailable);
            };
            let source = format!("repo:{}", saved.repo);
            if !saved.retracted
                || saved.scope != "tenant"
                || saved.operation_id != operation_id
                || saved.tenant != tenant
                || saved.actor != actor
                || saved.workspace != workspace
                || saved.page != page
                || !permits(&source, "read")
                || !permits(&source, "retract")
            {
                return Err(Unavailable);
            }
            Ok((key, Some(saved)))
        };
        let rank = matches!(action, Action::Expertise { .. });
        match action {
            Action::Record { review } => {
                review.validate()?;
                let source_auth = format!("repo:{}", review.repo);
                if !permits(&source_auth, "read") || !permits(&source_auth, "record") {
                    return Err(Unavailable);
                }
                let id = review.id(tenant);
                if let Some(old) = evidence(store, &id)? {
                    if old.review.as_ref() != Some(&review) {
                        return Err(Conflict);
                    }
                } else {
                    put(
                        store,
                        &table,
                        slot(&id)?,
                        &Evidence {
                            tenant: tenant.into(),
                            id: id.clone(),
                            review: Some(review),
                            source_auth,
                        },
                    )?;
                }
                Ok(json!({"id":id,"durable":store.is_durable()}))
            }
            Action::Link { block, id } => {
                let e = evidence(store, &id)?.ok_or(Unavailable)?;
                if e.review.is_none()
                    || !permits(&doc, "edit")
                    || !permits(&e.source_auth, "read")
                    || !permits(&e.source_auth, "link")
                {
                    return Err(Unavailable);
                }
                let old = link(store, &block)?;
                let generation = match &old {
                    Some(l) if l.unlinked => l.generation.checked_add(1).ok_or(Conflict)?,
                    Some(l) if l.id == id => l.generation,
                    Some(_) => return Err(Conflict),
                    None if store.payloads(&links).count() >= MAX_LINKS => return Err(Conflict),
                    None => first_generation(),
                };
                if old.is_none_or(|l| l.unlinked) {
                    let binding = Link {
                        block: block.clone(),
                        id,
                        generation,
                        unlinked: false,
                    };
                    put(store, &links, block_slot(&block)?, &binding)?;
                }
                Ok(
                    json!({"href":format!("/oxynote/v1/{workspace}/{page}/{block}"),"generation":generation}),
                )
            }
            Action::Unlink {
                block,
                id,
                generation,
            } => {
                if generation == 0 {
                    return Err(Invalid("generation"));
                }
                let mut target = link(store, &block)?.ok_or(Unavailable)?;
                if !permits(&doc, "edit") || target.id != id || target.generation != generation {
                    return Err(Unavailable);
                }
                let e = evidence(store, &id)?.ok_or(Unavailable)?;
                if !permits(&e.source_auth, "read") || !permits(&e.source_auth, "link") {
                    return Err(Unavailable);
                }
                // Retain the generation so a retry cannot detach a later re-link.
                if !target.unlinked {
                    target.unlinked = true;
                    put(store, &links, block_slot(&block)?, &target)?;
                }
                Ok(json!({"unlinked":true,"generation":generation}))
            }
            Action::Resolve { block } => {
                let target = link(store, &block)?
                    .filter(|l| !l.unlinked)
                    .ok_or(Unavailable)?;
                let e = evidence(store, &target.id)?.ok_or(Unavailable)?;
                if e.review.is_none() || !permits(&e.source_auth, "read") {
                    return Err(Unavailable);
                }
                let mut result = json!(e);
                result["generation"] = json!(target.generation);
                Ok(result)
            }
            Action::Recall { repo, file, pr } | Action::Expertise { repo, file, pr } => {
                if !valid_repo(&repo) {
                    return Err(Invalid("repo"));
                }
                if !permits(&format!("repo:{repo}"), "read") {
                    return Err(Unavailable);
                }
                let mut seen = BTreeSet::new();
                let mut records = Vec::new();
                for raw in store.payloads(&links) {
                    let target: Link = decode(raw)?;
                    if target.unlinked || !seen.insert(target.id.clone()) {
                        continue;
                    }
                    let Some(e) = evidence(store, &target.id)? else {
                        continue;
                    };
                    let Some(r) = &e.review else { continue };
                    if r.repo == repo
                        && file.as_ref().is_none_or(|f| f == &r.file)
                        && pr.is_none_or(|p| p == r.pr)
                    {
                        records.push(e);
                    }
                }
                Ok(if rank {
                    expertise(records)
                } else {
                    json!({"records":records})
                })
            }
            Action::RetractStatus { operation_id } => {
                let (_, saved) = receipt(store, &operation_id)?;
                Ok(json!(saved.ok_or(Unavailable)?))
            }
            Action::Retract {
                block,
                id,
                generation,
                operation_id,
                reason,
            } => {
                if generation == 0 {
                    return Err(Invalid("generation"));
                }
                let (key, saved) = receipt(store, &operation_id)?;
                if let Some(saved) = saved {
                    if saved.block != block
                        || saved.id != id
                        || saved.generation != generation
                        || saved.reason != reason
                    {
                        return Err(Conflict);
                    }
                    return Ok(json!(saved));
                }
                let target = link(store, &block)?.ok_or(Unavailable)?;
                if target.unlinked || target.id != id || target.generation != generation {
                    return Err(Unavailable);
                }
                let mut e = evidence(store, &id)?.ok_or(Unavailable)?;
                if !permits(&e.source_auth, "read") || !permits(&e.source_auth, "retract") {
                    return Err(Unavailable);
                }
                // A prior tombstone with no matching receipt never proves this request succeeded.
                let review = e.review.take().ok_or(Unavailable)?;
                let evidence_key = slot(&id)?;
                if !store.is_durable() || key == evidence_key {
                    return Err(Error::Storage);
                }
                let saved = Receipt {
                    retracted: true,
                    scope: "tenant".to_owned(),
                    operation_id,
                    actor: actor.to_owned(),
                    tenant: tenant.to_owned(),
                    workspace,
                    page,
                    block,
                    generation,
                    id,
                    repo: review.repo,
                    reason,
                    at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                };
                // One PUT_DOCS record, fsynced before publication. Neither part can
                // become visible alone, including after restart or a torn append.
                store
                    .upsert(
                        &table,
                        vec![document(evidence_key, &e)?, document(key, &saved)?],
                    )
                    .map_err(|_| Error::Storage)?;
                Ok(json!(saved))
            }
        }
    }
}
