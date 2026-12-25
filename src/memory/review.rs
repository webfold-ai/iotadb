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
    },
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

#[derive(Deserialize, Serialize)]
struct Link {
    block: String,
    id: String,
}

#[derive(Debug)]
pub enum Error {
    Invalid(&'static str),
    Unavailable,
    Conflict,
    Storage,
}

fn component(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !matches!(s, "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn valid_repo(repo: &str) -> bool {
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

fn put(
    store: &mut PostingStore,
    table: &str,
    key: u64,
    value: &impl Serialize,
) -> Result<(), Error> {
    let payload = serde_json::to_string(value).map_err(|_| Error::Storage)?;
    store
        .upsert(
            table,
            vec![PostingDoc {
                id: key,
                text: String::new(),
                payload,
            }],
        )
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
    /// The server supplies tenant and permission checks from the authenticated principal.
    /// Hold the posting lock across each read/modify/write, including tombstone checks.
    pub fn apply(
        self,
        store: &mut PostingStore,
        tenant: &str,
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
            let e: Evidence = decode(raw)?;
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
                if let Some(old) = link(store, &block)? {
                    if old.id != id {
                        return Err(Conflict);
                    }
                } else {
                    if store.payloads(&links).count() >= MAX_LINKS {
                        return Err(Conflict);
                    }
                    put(
                        store,
                        &links,
                        block_slot(&block)?,
                        &Link {
                            block: block.clone(),
                            id,
                        },
                    )?;
                }
                Ok(json!({"href":format!("/oxynote/v1/{workspace}/{page}/{block}")}))
            }
            Action::Resolve { block } => {
                let target = link(store, &block)?.ok_or(Unavailable)?;
                let e = evidence(store, &target.id)?.ok_or(Unavailable)?;
                if e.review.is_none() || !permits(&e.source_auth, "read") {
                    return Err(Unavailable);
                }
                Ok(json!(e))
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
                    if !seen.insert(target.id.clone()) {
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
            Action::Retract { block, id } => {
                if !permits(&doc, "edit") || link(store, &block)?.is_none_or(|l| l.id != id) {
                    return Err(Unavailable);
                }
                let mut e = evidence(store, &id)?.ok_or(Unavailable)?;
                if !permits(&e.source_auth, "read") || !permits(&e.source_auth, "retract") {
                    return Err(Unavailable);
                }
                if e.review.take().is_some() {
                    put(store, &table, slot(&id)?, &e)?;
                }
                Ok(json!({"retracted":true}))
            }
        }
    }
}
