//! `MemoryService`: the memory tools (record, recall, forget, document tree, claims) as one library object, so the
//! server can expose them as `POST /memory/v1/<tool>` adapters and no session process holds a copy.
//!
//! This is the logic that used to live in the `memoryfold-mcp` binary, moved here unchanged where it was sound.
//! What changed, and why (Orca item 187: that binary replayed a 465 MB journal into RAM in every Claude session):
//!
//! * **One writer, one durable log.** State is the `iotadb-log` journal ([`LogJournal`]) inside the server's data
//!   directory; no session opens it. There is no cross-process refresh, so no per-call re-read of the history.
//! * **Documents are not resident.** A document event is read once at open to take its vocabulary (the set of terms
//!   its tree can score, hashed) and its log offset; the text and the tree are not kept. A query builds the trees of
//!   the documents that can match and keeps them in a byte-capped LRU (`MEMORY_DOC_CACHE_MB`, default 256). The
//!   result is the same as searching every tree: a document whose tree holds no query term cannot score a hit, and a
//!   document with no sections (scored whole) is always a candidate.
//! * `session_search` and `import_orphans` are not here: transcripts belong to folder-search, and the legacy import
//!   is a client-side migration that posts events to the server.

use super::claim_book::{ClaimBook, ClaimState};
use super::claims::{
    is_claim_key, keys as ckeys, parse_log, status_after, triple_from_metadata, Evidence, LinkIndex, Status, Triple,
};
use super::claims_published::{keys as pkeys, published_from_metadata};
use super::doctree::{render_tree, DocTree, WalkParams};
use super::journal::{Journal, JournalEvent, LogJournal, RecordDecision};
use super::transcript::transcript_tree;
use super::{FusionModel, MemOpsPolicy, MemoryOp, MemoryRecord, MemoryStore};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn today() -> usize {
    (SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) / 86_400) as usize
}

/// FNV-1a over a term's bytes: the key of a document's vocabulary.
fn term_hash(term: &str) -> u64 {
    term.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// Rough resident bytes of a built tree per byte of document text, used only to size the LRU.
const TREE_BYTES_PER_TEXT_BYTE: usize = 8;

/// One indexed document. The text lives in the log (or inline when there is no log); the tree is not kept.
struct DocEntry {
    path: Option<String>,
    format: String,
    /// Log offset of the `doc` event, when the service has a log.
    at: Option<u64>,
    /// The text, only when there is no log (ephemeral service).
    inline: Option<String>,
    text_len: usize,
    /// Sorted hashes of every term the tree can score.
    vocab: Vec<u64>,
    /// A document with no sections is scored whole for any query, so it is always a candidate.
    flat: bool,
}

/// Byte-capped LRU of built trees.
struct TreeCache {
    map: HashMap<String, (Arc<DocTree>, usize)>,
    order: VecDeque<String>,
    bytes: usize,
    cap: usize,
}

impl TreeCache {
    fn new(cap: usize) -> Self {
        Self { map: HashMap::new(), order: VecDeque::new(), bytes: 0, cap }
    }
    fn get(&mut self, id: &str) -> Option<Arc<DocTree>> {
        let tree = self.map.get(id)?.0.clone();
        self.order.retain(|k| k != id);
        self.order.push_back(id.to_string());
        Some(tree)
    }
    fn put(&mut self, id: &str, tree: Arc<DocTree>, size: usize) {
        if let Some((_, old)) = self.map.remove(id) {
            self.bytes -= old;
            self.order.retain(|k| k != id);
        }
        self.map.insert(id.to_string(), (tree, size));
        self.order.push_back(id.to_string());
        self.bytes += size;
        while self.bytes > self.cap && self.order.len() > 1 {
            if let Some(victim) = self.order.pop_front() {
                if let Some((_, s)) = self.map.remove(&victim) {
                    self.bytes -= s;
                }
            }
        }
    }
    fn forget(&mut self, id: &str) {
        if let Some((_, s)) = self.map.remove(id) {
            self.bytes -= s;
            self.order.retain(|k| k != id);
        }
    }
}

/// The memory tools over one store.
pub struct MemoryService {
    store: MemoryStore,
    fusion: FusionModel,
    policy: MemOpsPolicy,
    /// record id -> (scope, source, retracted)
    meta: HashMap<usize, (String, Option<String>, bool)>,
    /// `None` only in explicit ephemeral mode (tests).
    journal: Option<LogJournal>,
    next_id: usize,
    docs: HashMap<String, DocEntry>,
    trees: TreeCache,
    warnings: Vec<String>,
    book: ClaimBook,
}

impl MemoryService {
    /// A service with no log: every write reply says `"durable": false`. Tests only.
    #[must_use]
    pub fn ephemeral() -> Self {
        let cap_mb = std::env::var("MEMORY_DOC_CACHE_MB").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(256);
        MemoryService {
            store: MemoryStore::from_records(Vec::new()),
            fusion: FusionModel::default(),
            policy: MemOpsPolicy::default(),
            meta: HashMap::new(),
            journal: None,
            next_id: 0,
            docs: HashMap::new(),
            trees: TreeCache::new(cap_mb.saturating_mul(1 << 20)),
            warnings: Vec::new(),
            book: ClaimBook::new(),
        }
    }

    /// Open the log in `dir` and apply it one event at a time (no event outlives its own application).
    pub fn open(dir: &Path) -> Result<Self, String> {
        let journal = LogJournal::open(dir)?;
        let mut svc = Self::ephemeral();
        journal.for_each(|offset, ev| svc.apply_one(ev, Some(offset)))?;
        svc.journal = Some(journal);
        for w in &svc.warnings {
            eprintln!("iotadb memory: warning: {w}");
        }
        Ok(svc)
    }

    /// Single writer: nothing else appends to the log, so there is nothing to refresh from.
    fn refresh_and_apply(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn apply_one(&mut self, ev: JournalEvent, at: Option<u64>) {
        match ev {
            JournalEvent::Record { id, decision, text, scope, source, session, metadata } => {
                while self.store.len() < id {
                    self.store.add(MemoryRecord::from_text(self.store.len(), 0, 0, None, false, ""));
                }
                let op = match &decision {
                    RecordDecision::Add => MemoryOp::Add,
                    RecordDecision::Supersede { supersedes } => MemoryOp::Supersede { supersedes: *supersedes },
                    RecordDecision::Noop { .. } => MemoryOp::Noop { duplicate_of: id.saturating_sub(1) },
                };
                let record = MemoryRecord::from_text(id, session, 0, source.clone(), false, &text)
                    .with_metadata_pairs(metadata.clone());
                self.store.apply_recorded(record, &op);
                if !matches!(decision, RecordDecision::Noop { .. }) {
                    self.book.apply_record(id, &metadata, &source);
                }
                self.meta.insert(id, (scope, source, false));
                if id >= self.next_id {
                    self.next_id = id + 1;
                }
            }
            JournalEvent::Forget { id } => {
                self.book.retract(id);
                if let Some(m) = self.meta.get_mut(&id) {
                    m.2 = true;
                }
                self.store.retract(id);
            }
            JournalEvent::Doc { doc_id, text, path, format } => {
                if let Some(text) = text {
                    self.index_doc_text(doc_id, text, path, format, at);
                } else {
                    self.warnings.push(format!(
                        "doc `{doc_id}` was indexed by path only and the text is missing; the document is NOT searchable until re-indexed with text"
                    ));
                }
            }
        }
    }

    /// Build the tree once to take its vocabulary and shape, keep the entry, and (only when nothing else holds the text)
    /// keep the text inline. Returns the built tree so the caller may cache or outline it.
    fn index_doc_text(&mut self, doc_id: String, text: String, path: Option<String>, format: String, at: Option<u64>) -> Arc<DocTree> {
        let tree = Arc::new(build_tree(&text, &format));
        let mut vocab = tree.vocabulary_hashes();
        vocab.sort_unstable();
        vocab.dedup();
        let entry = DocEntry {
            path,
            format,
            at,
            text_len: text.len(),
            inline: if at.is_none() { Some(text) } else { None },
            vocab,
            flat: !tree.has_sections(),
        };
        self.trees.forget(&doc_id);
        self.docs.insert(doc_id, entry);
        tree
    }

    /// The tree of `doc_id`: cached, or rebuilt from the text in the log.
    fn tree_of(&mut self, doc_id: &str) -> Option<Arc<DocTree>> {
        if let Some(t) = self.trees.get(doc_id) {
            return Some(t);
        }
        let entry = self.docs.get(doc_id)?;
        let text = match (&entry.inline, entry.at, &self.journal) {
            (Some(t), _, _) => t.clone(),
            (None, Some(at), Some(j)) => match j.event_at(at)? {
                JournalEvent::Doc { text: Some(t), .. } => t,
                _ => return None,
            },
            _ => return None,
        };
        let size = entry.text_len.saturating_mul(TREE_BYTES_PER_TEXT_BYTE);
        let tree = Arc::new(build_tree(&text, &entry.format));
        self.trees.put(doc_id, tree.clone(), size);
        Some(tree)
    }

    /// Documents indexed, trees currently resident, and the bytes the cache accounts for (the bound is observable).
    #[must_use]
    pub fn doc_stats(&self) -> (usize, usize, usize) {
        (self.docs.len(), self.trees.map.len(), self.trees.bytes)
    }

    fn durable(&self) -> bool {
        self.journal.is_some()
    }

    fn record(&mut self, args: &Value) -> Result<Value, String> {
        Self::refuse_claim_keys(args)?;
        let mut metadata: Vec<(String, String)> = Vec::new();
        match args.get("metadata") {
            None | Some(Value::Null) => {}
            Some(Value::Object(md)) => {
                for (k, v) in md {
                    if is_claim_key(k) {
                        return Err(format!("metadata key `{k}` is in the claim namespace and cannot be set through memory_record; use claim_add and claim_evidence"));
                    }
                    let v = v.as_str().ok_or_else(|| format!("metadata value for `{k}` must be a string"))?;
                    metadata.push((k.clone(), v.to_string()));
                }
            }
            Some(_) => return Err("`metadata` must be an object of strings".into()),
        }
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .filter(|t| !t.trim().is_empty())
            .ok_or("`text` is required")?
            .to_string();
        let scope = args
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("global")
            .to_string();
        let source = args.get("source").and_then(Value::as_str).map(str::to_string);
        let session = today();

        // Pull any new events from other processes first so the policy's candidate tail
        // is current (this is the read step in the read-modify-write below).
        self.refresh_and_apply()?;
        let id = self.next_id;
        let record = MemoryRecord::from_text(id, session, 0, source.clone(), false, &text)
            .with_metadata_pairs(metadata.clone());
        let op = self.store.decide(&record, &self.policy);
        let outcome = match &op {
            MemoryOp::Add => json!({"op": "add", "id": id}),
            MemoryOp::Noop { duplicate_of } => json!({"op": "noop", "duplicate_of": duplicate_of}),
            MemoryOp::Supersede { supersedes } => json!({"op": "supersede", "id": id, "supersedes": supersedes}),
        };

        // Durable first; only then change memory. A failed write leaves nothing applied.
        if !matches!(op, MemoryOp::Noop { .. }) {
            let decision = match &op {
                MemoryOp::Add => RecordDecision::Add,
                MemoryOp::Supersede { supersedes } => RecordDecision::Supersede { supersedes: *supersedes },
                MemoryOp::Noop { .. } => unreachable!(),
            };
            let event = JournalEvent::Record {
                id,
                decision,
                text: text.clone(),
                scope: scope.clone(),
                source: source.clone(),
                session,
                metadata: metadata.clone(),
            };
            let (seq, new_id) = match self.journal.as_mut() {
                Some(j) => j.append(event)?,
                None => (0, id),
            };
            // Apply to in-memory state. The journal allocator assigned `new_id`, which
            // MUST equal the `id` we predicted (id is the next free one because we
            // refreshed first).
            debug_assert_eq!(new_id, id);
            self.store.apply_recorded(
                MemoryRecord::from_text(id, session, 0, source.clone(), false, &text)
                    .with_metadata_pairs(metadata.clone()),
                &op,
            );
            self.meta.insert(id, (scope, source, false));
            self.next_id = id + 1;
            let _ = seq; // surfaced in the reply below for callers that want the journal seq
            let mut out = outcome;
            out["durable"] = json!(self.durable());
            out["seq"] = json!(seq);
            if !self.durable() {
                out["warning"] = json!("EPHEMERAL store: this memory is NOT saved and is lost when the server exits");
            }
            return Ok(out);
        }
        // Noop: do not journal, do not advance the id, but still return a useful reply.
        let mut out = outcome;
        out["durable"] = json!(self.durable());
        if !self.durable() {
            out["warning"] = json!("EPHEMERAL store: this memory is NOT saved and is lost when the server exits");
        }
        Ok(out)
    }

    fn recall(&mut self, args: &Value) -> Result<Value, String> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .filter(|q| !q.trim().is_empty())
            .ok_or("`query` is required")?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(8)
            .clamp(1, 50) as usize;
        let scope = args.get("scope").and_then(Value::as_str);
        // Pull any new events so the search sees what other processes just wrote.
        self.refresh_and_apply()?;
        let hits = self.store.search(query, today(), limit * 4, &self.fusion);
        let mut out = Vec::new();
        for hit in hits {
            let Some((rec_scope, source, retracted)) = self.meta.get(&hit.id) else { continue };
            if *retracted || scope.is_some_and(|s| s != rec_scope) {
                continue;
            }
            let Some(record) = self.store.record(hit.id) else { continue };
            out.push(json!({
                "id": hit.id, "score": hit.score, "scope": rec_scope, "source": source,
                "day": record.session, "text": record.text,
            }));
            if out.len() >= limit {
                break;
            }
        }
        let mut reply = json!({
            "memories": out,
            "store_size": self.store.len(),
            "durable": self.durable(),
            "store_path": self.store_path_for_reply(),
            "store_kind": "iotadb-log",
        });
        if !self.warnings.is_empty() {
            reply["warnings"] = json!(self.warnings);
        }
        Ok(reply)
    }


    /// `doc_index`: journal the text, outline the tree, and make the document searchable.
    pub fn doc_index(&mut self, args: &Value) -> Result<Value, String> {
        let doc_id = args
            .get("doc_id")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
            .ok_or("`doc_id` is required")?
            .to_string();
        let format = args.get("format").and_then(Value::as_str).unwrap_or("markdown").to_string();
        let path = args.get("path").and_then(Value::as_str).map(str::to_string);
        let text = match (&path, args.get("text").and_then(Value::as_str)) {
            (Some(path), _) => std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?,
            (None, Some(text)) => text.to_string(),
            (None, None) => return Err("give `path` or `text`".into()),
        };
        let (seq, at) = match self.journal.as_mut() {
            Some(j) => {
                let (seq, _id, off) = j.append_event(JournalEvent::Doc {
                    doc_id: doc_id.clone(),
                    text: Some(text.clone()),
                    path: path.clone(),
                    format: format.clone(),
                })?;
                (seq, Some(off))
            }
            None => (0, None),
        };
        let tree = self.index_doc_text(doc_id.clone(), text.clone(), path, format.clone(), at);
        let nodes = tree.len();
        let outline: String = render_tree(&tree).chars().take(4000).collect();
        let size = text.len().saturating_mul(TREE_BYTES_PER_TEXT_BYTE);
        self.trees.put(&doc_id, tree, size);
        let mut reply = json!({
            "doc_id": doc_id,
            "nodes": nodes,
            "outline": outline,
            "durable": self.durable(),
            "seq": seq,
            "store_path": self.store_path_for_reply(),
            "store_kind": "iotadb-log",
        });
        if !self.durable() {
            reply["warning"] = json!("EPHEMERAL store: this document is NOT saved and is lost when the server exits");
        }
        Ok(reply)
    }

    /// `doc_search`: the tree walk over every document that can match.
    pub fn doc_search(&mut self, args: &Value) -> Result<Value, String> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .filter(|q| !q.trim().is_empty())
            .ok_or("`query` is required")?;
        let only = args.get("doc_id").and_then(Value::as_str);
        let mut params = WalkParams::default();
        if let Some(beam) = args.get("beam").and_then(Value::as_u64) {
            params.beam = beam.clamp(1, 32) as usize;
        }
        if let Some(max) = args.get("max_hits").and_then(Value::as_u64) {
            params.max_hits = max.clamp(1, 50) as usize;
        }
        let wanted: Vec<u64> = crate::lex_bm25::lex_bm25_tokenize(query).iter().map(|t| term_hash(t)).collect();
        let mut candidates: Vec<String> = self
            .docs
            .iter()
            .filter(|(id, e)| only.is_none_or(|o| o == id.as_str()) && (e.flat || wanted.iter().any(|h| e.vocab.binary_search(h).is_ok())))
            .map(|(id, _)| id.clone())
            .collect();
        candidates.sort();
        let mut hits = Vec::new();
        for doc_id in candidates {
            let Some(tree) = self.tree_of(&doc_id) else { continue };
            for hit in tree.search(query, params) {
                let text: String = tree.section_text(hit.node_id).chars().take(1500).collect();
                hits.push(json!({
                    "doc_id": doc_id, "node_id": hit.node_id, "score": hit.score,
                    "title": hit.title, "heading_path": hit.heading_path,
                    "pages": [hit.page_range.start, hit.page_range.end],
                    "bytes": [hit.byte_range.0, hit.byte_range.1], "text": text,
                }));
            }
        }
        hits.sort_by(|a, b| b["score"].as_f64().partial_cmp(&a["score"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
        hits.truncate(params.max_hits);
        let mut reply = json!({
            "hits": hits,
            "documents": self.docs.len(),
            "store_path": self.store_path_for_reply(),
            "store_kind": "iotadb-log",
        });
        if !self.warnings.is_empty() {
            reply["warnings"] = json!(self.warnings);
        }
        Ok(reply)
    }

    fn forget(&mut self, args: &Value) -> Result<Value, String> {
        let id = args
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("`id` is required")? as usize;
        // Refresh so we know whether the id is still live.
        self.refresh_and_apply()?;
        match self.meta.get(&id) {
            Some((_, _, false)) => {}
            Some((_, _, true)) => return Err(format!("memory {id} is already retracted")),
            None => return Err(format!("unknown memory id {id} (store has {} records)", self.store.len())),
        }
        let (seq, _id) = match self.journal.as_mut() {
            Some(j) => j.append(JournalEvent::Forget { id })?,
            None => (0, id),
        };
        self.store.retract(id);
        if let Some(m) = self.meta.get_mut(&id) {
            m.2 = true;
        }
        Ok(json!({
            "retracted": true,
            "id": id,
            "seq": seq,
            "durable": self.durable(),
            "store_path": self.store_path_for_reply(),
            "store_kind": "iotadb-log",
        }))
    }

    // ── claim ledger ────────────────────────────────────────────────────────────────
    //
    // A claim is an ordinary record whose metadata carries the `claim.*` keys; the chains live in `ClaimBook`
    // (`iotadb::memory::claim_book`). Status is never read from a stored key. The only writers of `claim.*` keys are
    // the claim tools below; the generic `memory_record` refuses them.


    /// Write one event durably, then apply it, so memory only ever holds what the log holds.
    fn commit(&mut self, event: JournalEvent) -> Result<u64, String> {
        match self.journal.as_mut() {
            Some(j) => {
                let (seq, new_id, off) = j.append_event(event.clone())?;
                let stored = match event {
                    JournalEvent::Record { decision, text, scope, source, session, metadata, .. } => {
                        JournalEvent::Record { id: new_id, decision, text, scope, source, session, metadata }
                    }
                    other => other,
                };
                self.apply_one(stored, Some(off));
                Ok(seq)
            }
            None => {
                self.apply_one(event, None);
                Ok(0)
            }
        }
    }

    fn claim_metadata(
        root: usize,
        prev: Option<usize>,
        t: &Triple,
        status: Status,
        log: &[Evidence],
        last: Option<Evidence>,
        note: Option<&str>,
    ) -> Vec<(String, String)> {
        let mut m = vec![
            (ckeys::ROOT.to_string(), root.to_string()),
            (ckeys::SUBJECT.to_string(), t.subject.clone()),
            (ckeys::RELATION.to_string(), t.relation.clone()),
            (ckeys::OBJECT.to_string(), t.object.clone()),
            (ckeys::VALID_TIME.to_string(), t.time.to_string()),
            (ckeys::STATUS.to_string(), status.name().to_string()),
            (
                ckeys::LOG.to_string(),
                log.iter().map(|e| e.encode()).collect::<Vec<_>>().join(";"),
            ),
        ];
        if let Some(p) = prev {
            m.push((ckeys::PREV.to_string(), p.to_string()));
        }
        if let Some(e) = last {
            m.push((ckeys::EVIDENCE.to_string(), e.encode()));
        }
        if let Some(n) = note {
            m.push(("claim.note".to_string(), n.to_string()));
        }
        m
    }

    fn refuse_claim_keys(args: &Value) -> Result<(), String> {
        if let Some(o) = args.as_object() {
            for k in o.keys() {
                if is_claim_key(k) {
                    return Err(format!("`{k}` is in the claim namespace and cannot be set by a caller; claim status is computed from evidence by the claim tools"));
                }
            }
        }
        Ok(())
    }

    fn claim_add(&mut self, args: &Value) -> Result<Value, String> {
        Self::refuse_claim_keys(args)?;
        if let Some(Value::Object(md)) = args.get("metadata") {
            Self::refuse_claim_keys(&Value::Object(md.clone()))?;
        }
        let text_arg = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| format!("`{k}` is required"))
        };
        let subject = text_arg("subject")?;
        let relation = text_arg("relation")?;
        let object = text_arg("object")?;
        let time = match args.get("valid_time") {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
            _ => None,
        }
        .ok_or("`valid_time` is required: a non-negative integer such as a year or an epoch day")?;
        let source_id = args.get("source_id").and_then(Value::as_str).map(str::to_string);
        let triple = Triple { subject, relation, object, time };
        let ignored_status = args.get("status").is_some();

        self.refresh_and_apply()?;
        if let Some((root, c)) = self.book.by_triple(&triple) {
            {
                if !c.retracted {
                    return Ok(json!({
                        "claim_id": root, "existing": true, "status": c.status().name(),
                        "durable": self.durable(),
                    }));
                }
            }
        }
        let id = self.next_id;
        let text = format!("{} {} {}", triple.subject, triple.relation, triple.object);
        let metadata = Self::claim_metadata(id, None, &triple, Status::Suggested, &[], None, None);
        let seq = self.commit(JournalEvent::Record {
            id,
            decision: RecordDecision::Add,
            text,
            scope: "claims".into(),
            source: source_id,
            session: today(),
            metadata,
        })?;
        let mut out = json!({
            "claim_id": id, "status": Status::Suggested.name(), "existing": false,
            "durable": self.durable(), "seq": seq,
            "store_path": self.store_path_for_reply(), "store_kind": "iotadb-log",
        });
        if ignored_status {
            out["status_ignored"] = json!("a caller-supplied `status` is ignored; claims are created `suggested`");
        }
        Ok(out)
    }

    fn claim_evidence(&mut self, args: &Value) -> Result<Value, String> {
        Self::refuse_claim_keys(args)?;
        let rid = args
            .get("claim_id")
            .and_then(Value::as_u64)
            .ok_or("`claim_id` is required")? as usize;
        let flag = |k: &str| args.get(k).and_then(Value::as_bool).unwrap_or(false);
        let kind = args.get("kind").and_then(Value::as_str).ok_or("`kind` is required")?;
        let ev = match kind {
            "source" => Evidence::Source { in_context: flag("in_context") },
            "run" => Evidence::Run { baseline: flag("baseline"), controls: flag("controls") },
            "replication" => Evidence::Replication,
            "contradiction" => Evidence::Contradiction,
            "agent" => Evidence::AgentConclusion,
            other => return Err(format!("unknown evidence kind `{other}` (source, run, replication, contradiction, agent)")),
        };
        let note = args.get("note").and_then(Value::as_str);
        self.refresh_and_apply()?;
        let root = self.book.root_of(rid).ok_or_else(|| format!("unknown claim id {rid}"))?;
        let c = self.book.get(root).cloned().ok_or_else(|| format!("unknown claim id {rid}"))?;
        if c.retracted {
            return Err(format!("claim {root} is retracted"));
        }
        let old = c.status();
        let mut log = c.log.clone();
        log.push(ev);
        let new = status_after(&log);
        debug_assert_eq!(new, iotadb::memory::claims::promote(old, ev));
        let id = self.next_id;
        let mut metadata = Self::claim_metadata(root, Some(c.current), &c.triple, new, &log, Some(ev), note);
        metadata.extend(c.publication_metadata());
        let seq = self.commit(JournalEvent::Record {
            id,
            decision: RecordDecision::Supersede { supersedes: c.current },
            text: format!("{} {} {}", c.triple.subject, c.triple.relation, c.triple.object),
            scope: "claims".into(),
            source: c.source_id.clone(),
            session: today(),
            metadata,
        })?;
        Ok(json!({
            "claim_id": root, "record_id": id, "supersedes": c.current,
            "evidence": ev.encode(), "old_status": old.name(), "new_status": new.name(),
            "changed": old != new, "durable": self.durable(), "seq": seq,
        }))
    }

    /// Approve the wording of a claim for publication: confidence, an optional ICD 203 likelihood, the recheck triggers and
    /// both approved wordings. The status does not move: this record repeats the evidence log of the one it supersedes.
    /// Every rule of `claims_published` is checked here, so an invalid approval is refused at write time.
    fn claim_publish(&mut self, args: &Value) -> Result<Value, String> {
        Self::refuse_claim_keys(args)?;
        let rid = args.get("claim_id").and_then(Value::as_u64).ok_or("`claim_id` is required")? as usize;
        let text = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
        let wording = |k: &str| args.get("approved_wording").and_then(|w| w.get(k)).and_then(Value::as_str).map(str::to_string);
        let triggers = match args.get("recheck_triggers") {
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>().join(";"),
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        if triggers.contains(';') && matches!(args.get("recheck_triggers"), Some(Value::Array(a)) if a.iter().filter_map(Value::as_str).any(|t| t.contains(';'))) {
            return Err("a recheck trigger cannot contain `;`".into());
        }
        self.refresh_and_apply()?;
        let root = self.book.root_of(rid).ok_or_else(|| format!("unknown claim id {rid}"))?;
        let c = self.book.get(root).cloned().ok_or_else(|| format!("unknown claim id {rid}"))?;
        if c.retracted {
            return Err(format!("claim {root} is retracted"));
        }
        let mut metadata = Self::claim_metadata(root, Some(c.current), &c.triple, c.status(), &c.log, None, None);
        for (key, val) in [
            (pkeys::CONFIDENCE, text("confidence")),
            (pkeys::LIKELIHOOD, text("likelihood")),
            (pkeys::RECHECK_TRIGGERS, Some(triggers)),
            (pkeys::WORDING_TECHNICAL, wording("technical")),
            (pkeys::WORDING_PUBLIC, wording("public")),
            (pkeys::CONDITIONS, text("conditions")),
        ] {
            if let Some(v) = val.filter(|v| !v.trim().is_empty()) {
                metadata.push((key.to_string(), v));
            }
        }
        match published_from_metadata(&metadata) {
            Ok(Some(_)) => {}
            Ok(None) => return Err("nothing to publish: give confidence, recheck_triggers and approved_wording".into()),
            Err(e) => return Err(format!("not publishable: {e:?}")),
        }
        let id = self.next_id;
        let seq = self.commit(JournalEvent::Record {
            id,
            decision: RecordDecision::Supersede { supersedes: c.current },
            text: format!("{} {} {}", c.triple.subject, c.triple.relation, c.triple.object),
            scope: "claims".into(),
            source: c.source_id.clone(),
            session: today(),
            metadata,
        })?;
        Ok(json!({
            "claim_id": root, "record_id": id, "supersedes": c.current, "status": c.status().name(),
            "published": true, "durable": self.durable(), "seq": seq,
        }))
    }

    /// Withdraw a claim from publication with a reason. The compiler refuses a withdrawn claim; evidence recorded
    /// afterwards keeps the withdrawal until the claim is published again.
    fn claim_withdraw(&mut self, args: &Value) -> Result<Value, String> {
        Self::refuse_claim_keys(args)?;
        let rid = args.get("claim_id").and_then(Value::as_u64).ok_or("`claim_id` is required")? as usize;
        let reason = args.get("reason").and_then(Value::as_str).map(str::trim).filter(|r| !r.is_empty())
            .ok_or("`reason` is required and cannot be blank")?;
        self.refresh_and_apply()?;
        let root = self.book.root_of(rid).ok_or_else(|| format!("unknown claim id {rid}"))?;
        let c = self.book.get(root).cloned().ok_or_else(|| format!("unknown claim id {rid}"))?;
        if c.retracted {
            return Err(format!("claim {root} is retracted"));
        }
        let mut metadata = Self::claim_metadata(root, Some(c.current), &c.triple, c.status(), &c.log, None, None);
        metadata.extend(c.publication_metadata().into_iter().filter(|(k, _)| k != pkeys::WITHDRAWN));
        metadata.push((pkeys::WITHDRAWN.to_string(), reason.to_string()));
        let id = self.next_id;
        let seq = self.commit(JournalEvent::Record {
            id,
            decision: RecordDecision::Supersede { supersedes: c.current },
            text: format!("{} {} {}", c.triple.subject, c.triple.relation, c.triple.object),
            scope: "claims".into(),
            source: c.source_id.clone(),
            session: today(),
            metadata,
        })?;
        Ok(json!({
            "claim_id": root, "record_id": id, "supersedes": c.current, "withdrawn": reason,
            "durable": self.durable(), "seq": seq,
        }))
    }

    fn claim_status(&mut self, args: &Value) -> Result<Value, String> {
        let rid = args
            .get("claim_id")
            .and_then(Value::as_u64)
            .ok_or("`claim_id` is required")? as usize;
        self.refresh_and_apply()?;
        let root = self.book.root_of(rid).ok_or_else(|| format!("unknown claim id {rid}"))?;
        let c = self.book.get(root).cloned().ok_or_else(|| format!("unknown claim id {rid}"))?;
        let mut s = Status::Suggested;
        let mut history = Vec::new();
        for (i, e) in c.log.iter().enumerate() {
            let before = s;
            s = iotadb::memory::claims::promote(s, *e);
            history.push(json!({
                "step": i + 1, "evidence": e.encode(), "before": before.name(), "after": s.name(),
                "record_id": c.chain.get(i + 1),
            }));
        }
        Ok(json!({
            "claim_id": root, "current_record_id": c.current, "records": c.chain,
            "subject": c.triple.subject, "relation": c.triple.relation, "object": c.triple.object,
            "valid_time": c.triple.time, "source_id": c.source_id,
            "status": c.status().name(), "retracted": c.retracted, "history": history,
        }))
    }

    fn claim_predict(&mut self, args: &Value) -> Result<Value, String> {
        let text_arg = |k: &str| {
            args.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| format!("`{k}` is required"))
        };
        let subject = text_arg("subject")?;
        let relation = text_arg("relation")?;
        let k = args.get("k").and_then(Value::as_u64).unwrap_or(5).clamp(1, 50) as usize;
        let min = match args.get("min_status").and_then(Value::as_str) {
            Some(s) => Status::parse(s).ok_or_else(|| format!("unknown status `{s}`"))?,
            None => Status::Suggested,
        };
        self.refresh_and_apply()?;
        let rows: Vec<(usize, ClaimState)> = self.book.iter().map(|(root, c)| (root, c.clone())).collect();
        let mut idx = LinkIndex::new();
        let mut n = 0usize;
        for (_, c) in &rows {
            if !c.retracted && c.status() >= min {
                idx.fold(&c.triple);
                n += 1;
            }
        }
        let describe = |objs: Vec<String>| -> Vec<Value> {
            objs.into_iter()
                .map(|o| {
                    let existing = self.book.by_triple(&Triple { subject: subject.to_string(), relation: relation.to_string(), object: o.clone(), time: 0 }).map(|(r, c)| (r, c.status()));
                    json!({
                        "object": o,
                        "existing_claim": existing.map(|(r, _)| r),
                        "existing_status": existing.map(|(_, s)| s.name()),
                    })
                })
                .collect()
        };
        Ok(json!({
            "subject": subject, "relation": relation, "k": k, "min_status": min.name(),
            "n_triples": n,
            "predictions": describe(idx.predict(subject, relation, k)),
            "relation_only_baseline": describe(idx.predict_relation_only(relation, k)),
            "note": "frequency counts over the stored claims, not evidence: a predicted object is not a claim until it is added and evidenced",
        }))
    }

    fn store_path_for_reply(&self) -> String {
        match &self.journal {
            Some(j) => j.log_path().to_string_lossy().into_owned(),
            None => "<ephemeral>".into(),
        }
    }

    /// Dispatch one tool by name; the adapter every wire calls.
    pub fn call(&mut self, tool: &str, args: &Value) -> Result<Value, String> {
        match tool {
            "memory_record" => self.record(args),
            "memory_recall" => self.recall(args),
            "memory_forget" => self.forget(args),
            "claim_add" => self.claim_add(args),
            "claim_evidence" => self.claim_evidence(args),
            "claim_publish" => self.claim_publish(args),
            "claim_withdraw" => self.claim_withdraw(args),
            "claim_status" => self.claim_status(args),
            "claim_predict" => self.claim_predict(args),
            "doc_index" => self.doc_index(args),
            "doc_search" => self.doc_search(args),
            other => Err(format!("unknown tool `{other}`")),
        }
    }

    /// Append a batch of legacy events (the migration path). Returns how many were applied.
    pub fn import_events(&mut self, events: Vec<JournalEvent>) -> Result<Vec<(u64, usize)>, String> {
        let mut allocated = Vec::with_capacity(events.len());
        for ev in events {
            match self.journal.as_mut() {
                Some(j) => {
                    let (seq, id, off) = j.append_event(ev.clone())?;
                    let stored = match ev {
                        JournalEvent::Record { decision, text, scope, source, session, metadata, .. } => {
                            JournalEvent::Record { id, decision, text, scope, source, session, metadata }
                        }
                        other => other,
                    };
                    self.apply_one(stored, Some(off));
                    allocated.push((seq, id));
                }
                None => {
                    let id = ev.id().unwrap_or(0);
                    self.apply_one(ev, None);
                    allocated.push((0, id));
                }
            }
        }
        Ok(allocated)
    }

    /// Counts and a content digest of what the service holds, for the migration receipt: records, retractions,
    /// documents, one SHA-256 over every record's (id, scope, source, retracted, text) in id order and one over every
    /// document's (id, text sha) in id order. [`digest_of_events`] gives the same figures from a source's events.
    pub fn digest(&mut self) -> Value {
        let mut records: std::collections::BTreeMap<usize, (String, Option<String>, bool, String)> = Default::default();
        for (id, (scope, source, gone)) in &self.meta {
            if let Some(r) = self.store.record(*id) {
                records.insert(*id, (scope.clone(), source.clone(), *gone, r.text.clone()));
            }
        }
        let mut docs: std::collections::BTreeMap<String, String> = Default::default();
        for (d, entry) in &self.docs {
            let text = match (&entry.inline, entry.at, &self.journal) {
                (Some(t), _, _) => Some(t.clone()),
                (None, Some(at), Some(j)) => match j.event_at(at) {
                    Some(JournalEvent::Doc { text: Some(t), .. }) => Some(t),
                    _ => None,
                },
                _ => None,
            };
            if let Some(t) = text {
                docs.insert(d.clone(), t);
            }
        }
        digest_from(&records, &docs)
    }
}

fn digest_from(
    records: &std::collections::BTreeMap<usize, (String, Option<String>, bool, String)>,
    docs: &std::collections::BTreeMap<String, String>,
) -> Value {
    let mut rec_input: Vec<u8> = Vec::new();
    let (mut live, mut retracted) = (0usize, 0usize);
    for (id, (scope, source, gone, text)) in records {
        if *gone { retracted += 1 } else { live += 1 }
        rec_input.extend_from_slice(format!("{id}\t{scope}\t{}\t{gone}\t", source.as_deref().unwrap_or("")).as_bytes());
        rec_input.extend_from_slice(text.as_bytes());
        rec_input.push(b'\n');
    }
    let mut doc_input: Vec<u8> = Vec::new();
    for (d, t) in docs {
        doc_input.extend_from_slice(format!("{d}\t{}\n", crate::sha256_bytes(t.as_bytes())).as_bytes());
    }
    json!({
        "records_live": live, "records_retracted": retracted, "records_sha256": crate::sha256_bytes(&rec_input),
        "documents": docs.len(), "documents_sha256": crate::sha256_bytes(&doc_input),
    })
}

/// The digest a source's events imply (records by id, forgets as retractions, the last text of each document), so a
/// migration can be checked by comparing it with the server's [`MemoryService::digest`] read back after the import.
#[must_use]
pub fn digest_of_events(events: &[JournalEvent]) -> Value {
    let mut records = std::collections::BTreeMap::new();
    let mut docs = std::collections::BTreeMap::new();
    for ev in events {
        match ev {
            JournalEvent::Record { id, text, scope, source, .. } => {
                records.insert(*id, (scope.clone(), source.clone(), false, text.clone()));
            }
            JournalEvent::Forget { id } => {
                if let Some(r) = records.get_mut(id) {
                    r.2 = true;
                }
            }
            JournalEvent::Doc { doc_id, text: Some(t), .. } => {
                docs.insert(doc_id.clone(), t.clone());
            }
            JournalEvent::Doc { .. } => {}
        }
    }
    digest_from(&records, &docs)
}

fn build_tree(text: &str, format: &str) -> DocTree {
    if format == "pdf_text" {
        DocTree::from_pdf_text(text)
    } else if format == "transcript" {
        transcript_tree(text)
    } else {
        DocTree::from_markdown(text)
    }
}
#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use super::*;

    fn call(server: &mut MemoryService, name: &str, args: Value) -> Value {
        server.call(name, &args).unwrap_or_else(|e| json!({"error": e}))
    }

    fn is_error(server: &mut MemoryService, name: &str, args: Value) -> bool {
        server.call(name, &args).is_err()
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("mcp-test-stores");
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let p = dir.join(format!("{name}-{pid}"));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    // C1 control: a recorded memory survives a restart and forget(id) retracts exactly it.
    #[test]
    fn a_recorded_memory_survives_a_restart_and_forget_persists() {
        let dir = scratch_dir("survive");
        {
            let mut s = MemoryService::open(&dir).unwrap();
            let a = call(&mut s, "memory_record", json!({"text": "intent fleet supervise refills capacity without a lead turn"}));
            assert_eq!(a["durable"], true);
            let _b = call(&mut s, "memory_record", json!({"text": "the Pi gate Override modal hung unattended agents"}));
            let f = call(&mut s, "memory_forget", json!({"id": 1}));
            assert_eq!(f["retracted"], true);
        }
        let mut s = MemoryService::open(&dir).unwrap();
        let hits = s.recall(&json!({"query": "fleet supervise refills"})).unwrap();
        assert!(hits["memories"][0]["text"].as_str().unwrap().contains("supervise"));
        let gone = s.recall(&json!({"query": "Pi gate Override modal"})).unwrap();
        assert!(gone["memories"].as_array().unwrap().iter().all(|m| m["id"] != 1));
        let _ = fs::remove_dir_all(&dir);
    }

    // Doc tree still works and replies carry the new fields.
    #[test]
    fn doc_index_then_search_returns_the_right_section_with_its_heading_path() {
        let dir = scratch_dir("doc");
        let mut s = MemoryService::open(&dir).unwrap();
        let doc = "# Billing\n\n## OpenMeter\n\nUsage events are CloudEvents with an idempotency key.\n\n## Meteroid\n\nThe old backend, now offline.\n\n# Provisioning\n\n## API keys\n\nKeys are shown once and stored hashed.\n";
        let r = call(&mut s, "doc_index", json!({"doc_id": "ops", "text": doc}));
        assert!(r["nodes"].as_u64().unwrap() >= 5);
        assert_eq!(r["durable"], true);
        assert!(r["store_path"].as_str().unwrap().contains("memoryfold.kvlog"));
        let hits = call(&mut s, "doc_search", json!({"query": "how are api keys stored", "max_hits": 3}));
        let top = &hits["hits"][0];
        let title = top["title"].as_str().unwrap();
        assert!(title == "API keys" || title == "Provisioning", "top hit was {title}");
        assert!(top["text"].as_str().unwrap().contains("hashed"));
        let billing = call(&mut s, "doc_search", json!({"query": "idempotency key for usage events", "max_hits": 1}));
        let billing_title = billing["hits"][0]["title"].as_str().unwrap();
        assert!(billing_title == "OpenMeter" || billing_title == "Billing", "top hit was {billing_title}");
        let _ = fs::remove_dir_all(&dir);
    }

    // Error paths.
    #[test]
    fn empty_text_and_unknown_tool_are_errors() {
        let dir = scratch_dir("err");
        let mut s = MemoryService::open(&dir).unwrap();
        assert!(s.call("memory_record", &json!({"text": "  "})).is_err());
        assert!(s.call("nope", &json!({})).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    // C4 control: a doc that was indexed with text survives its source file being deleted,
    // because the content is journaled. The OLD build re-read the path on every start.
    #[test]
    fn an_indexed_document_survives_its_source_file_being_deleted() {
        let dir = scratch_dir("docs");
        let src = dir.join("plan.md");
        fs::write(&src, "# Plan\n\n## Rollback\n\nRestore the previous generation by manifest.\n").unwrap();
        {
            let mut s = MemoryService::open(&dir).unwrap();
            let r = call(&mut s, "doc_index", json!({"doc_id": "plan", "path": src.to_str().unwrap()}));
            assert_eq!(r["durable"], true);
        }
        fs::remove_file(&src).unwrap();
        let mut s = MemoryService::open(&dir).unwrap();
        let hits = call(&mut s, "doc_search", json!({"query": "restore previous generation"}));
        assert!(!hits["hits"].as_array().unwrap().is_empty(), "document must still be searchable");
        assert!(hits["warnings"].is_null(), "no warning for a v3 document with text: {hits}");
        let _ = fs::remove_dir_all(&dir);
    }

    // ---- claim ledger: the promotion rule cannot be bypassed through the server ----

    fn add_claim(s: &mut MemoryService, subj: &str, rel: &str, obj: &str, t: u64) -> u64 {
        let r = call(s, "claim_add", json!({"subject": subj, "relation": rel, "object": obj, "valid_time": t}));
        r["claim_id"].as_u64().unwrap_or_else(|| panic!("claim_add failed: {r}"))
    }

    fn evidence(s: &mut MemoryService, id: u64, args: Value) -> Value {
        let mut a = args;
        a["claim_id"] = json!(id);
        call(s, "claim_evidence", a)
    }

    fn tested_claim(s: &mut MemoryService) -> u64 {
        let r = call(s, "claim_add", json!({"subject": "A", "relation": "beats", "object": "B", "valid_time": 2026}));
        let id = r["claim_id"].as_u64().unwrap();
        evidence(s, id, json!({"kind": "source", "in_context": true}));
        evidence(s, id, json!({"kind": "run", "baseline": true, "controls": true, "note": "results/run-7.json"}));
        id
    }

    fn publish_args(id: u64) -> Value {
        json!({
            "claim_id": id, "confidence": "MODERATE",
            "recheck_triggers": ["harness revision changes", "new hardware"],
            "approved_wording": {"technical": "A beat B on the held-out set by 3.1 points.", "public": "A did better than B in our test."}
        })
    }

    #[test]
    fn publishing_writes_the_approval_without_moving_the_status_and_invalid_approvals_are_refused() {
        let dir = scratch_dir("claim-publish");
        let mut s = MemoryService::open(&dir).unwrap();
        let id = tested_claim(&mut s);
        // refused: no triggers, no wording, bad confidence, a status smuggled in
        for bad in [
            json!({"claim_id": id, "confidence": "MODERATE", "approved_wording": {"technical": "x.", "public": "y."}}),
            json!({"claim_id": id, "confidence": "MODERATE", "recheck_triggers": ["t"]}),
            json!({"claim_id": id, "confidence": "CERTAIN", "recheck_triggers": ["t"], "approved_wording": {"technical": "x.", "public": "y."}}),
            json!({"claim_id": id, "confidence": "HIGH", "recheck_triggers": ["t"], "approved_wording": {"technical": "x.", "public": "y."}, "claim.status": "established"}),
            json!({"claim_id": 999, "confidence": "HIGH", "recheck_triggers": ["t"], "approved_wording": {"technical": "x.", "public": "y."}}),
            // a confidence level and a likelihood in one sentence
            json!({"claim_id": id, "confidence": "HIGH", "recheck_triggers": ["t"], "approved_wording": {"technical": "We have high confidence this is very likely.", "public": "y."}}),
        ] {
            assert!(is_error(&mut s, "claim_publish", bad.clone()), "{bad}");
        }
        assert_eq!(call(&mut s, "claim_status", json!({"claim_id": id}))["status"], "tested", "refusals wrote nothing");
        let r = call(&mut s, "claim_publish", publish_args(id));
        assert_eq!((r["published"].clone(), r["status"].clone()), (json!(true), json!("tested")), "{r}");
        let c = s.book.get(id as usize).unwrap();
        assert_eq!(c.status(), Status::Tested);
        assert_eq!(c.notes, vec!["results/run-7.json"]);
        let p = published_from_metadata(&c.metadata).unwrap().unwrap();
        assert_eq!(p.recheck_triggers, vec!["harness revision changes", "new hardware"]);
    }

    #[test]
    fn evidence_after_publishing_keeps_the_wording_and_a_withdrawal_persists_until_republished() {
        let dir = scratch_dir("claim-withdraw");
        let mut s = MemoryService::open(&dir).unwrap();
        let id = tested_claim(&mut s);
        call(&mut s, "claim_publish", publish_args(id));
        // replication promotes to established and the approval rides along
        let e = evidence(&mut s, id, json!({"kind": "replication"}));
        assert_eq!(e["new_status"], "established");
        assert!(published_from_metadata(&s.book.get(id as usize).unwrap().metadata).unwrap().is_some());
        // a withdrawal needs a reason
        assert!(is_error(&mut s, "claim_withdraw", json!({"claim_id": id})));
        assert!(is_error(&mut s, "claim_withdraw", json!({"claim_id": id, "reason": "   "})));
        call(&mut s, "claim_withdraw", json!({"claim_id": id, "reason": "the baseline was mislabelled"}));
        let md = s.book.get(id as usize).unwrap().metadata.clone();
        assert_eq!(iotadb::memory::claims_published::withdrawal_reason(&md), Some("the baseline was mislabelled"));
        assert!(published_from_metadata(&md).unwrap().is_some(), "the wording stays on record");
        // more evidence does not lift it
        evidence(&mut s, id, json!({"kind": "contradiction"}));
        let md = s.book.get(id as usize).unwrap().metadata.clone();
        assert!(iotadb::memory::claims_published::is_withdrawal(&md));
        // publishing again does
        call(&mut s, "claim_publish", publish_args(id));
        assert!(!iotadb::memory::claims_published::is_withdrawal(&s.book.get(id as usize).unwrap().metadata));
        // and all of it survives a restart: the state is the journal's
        drop(s);
        let s2 = MemoryService::open(&dir).unwrap();
        let c = s2.book.get(id as usize).unwrap();
        assert!(published_from_metadata(&c.metadata).unwrap().is_some());
    }

    #[test]
    fn claims_start_suggested_whatever_the_caller_passes_and_climb_one_step_at_a_time() {
        let dir = scratch_dir("claim-ladder");
        let mut s = MemoryService::open(&dir).unwrap();
        let r = call(&mut s, "claim_add", json!({
            "subject": "geneA", "relation": "regulates", "object": "geneB", "valid_time": 2019, "status": "established"
        }));
        assert_eq!(r["status"], "suggested");
        assert!(r["status_ignored"].is_string(), "{r}");
        let id = r["claim_id"].as_u64().unwrap();
        // adding the same triple again returns the same claim and writes nothing
        let again = call(&mut s, "claim_add", json!({"subject": "geneA", "relation": "regulates", "object": "geneB", "valid_time": 2019}));
        assert_eq!(again["claim_id"].as_u64(), Some(id));
        assert_eq!(again["existing"], true);
        // evidence out of order or too weak does nothing
        for weak in [
            json!({"kind": "replication"}),
            json!({"kind": "run", "baseline": true, "controls": true}),
            json!({"kind": "source", "in_context": false}),
            json!({"kind": "agent"}),
        ] {
            let e = evidence(&mut s, id, weak.clone());
            assert_eq!((e["old_status"].as_str(), e["new_status"].as_str()), (Some("suggested"), Some("suggested")), "{weak} {e}");
        }
        let e = evidence(&mut s, id, json!({"kind": "source", "in_context": true}));
        assert_eq!((e["old_status"].as_str(), e["new_status"].as_str()), (Some("suggested"), Some("supported")));
        let e = evidence(&mut s, id, json!({"kind": "run", "baseline": true, "controls": false}));
        assert_eq!(e["new_status"], "supported");
        let e = evidence(&mut s, id, json!({"kind": "run", "baseline": true, "controls": true}));
        assert_eq!(e["new_status"], "tested");
        let e = evidence(&mut s, id, json!({"kind": "replication"}));
        assert_eq!(e["new_status"], "established");
        let e = evidence(&mut s, id, json!({"kind": "contradiction"}));
        assert_eq!((e["old_status"].as_str(), e["new_status"].as_str()), (Some("established"), Some("tested")));
        let st = call(&mut s, "claim_status", json!({"claim_id": id}));
        assert_eq!(st["status"], "tested");
        assert_eq!(st["history"].as_array().unwrap().len(), 9);
        assert_eq!(st["records"].as_array().unwrap().len(), 10, "one creation record plus one superseding record per evidence call");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agents_conclusion_never_changes_status_through_the_server() {
        let dir = scratch_dir("claim-agent");
        let mut s = MemoryService::open(&dir).unwrap();
        let id = add_claim(&mut s, "x", "causes", "y", 1);
        for _ in 0..3 {
            let e = evidence(&mut s, id, json!({"kind": "agent", "note": "I am sure"}));
            assert_eq!(e["old_status"], "suggested");
            assert_eq!(e["new_status"], "suggested");
            assert_eq!(e["changed"], false);
        }
        evidence(&mut s, id, json!({"kind": "source", "in_context": true}));
        for _ in 0..3 {
            let e = evidence(&mut s, id, json!({"kind": "agent"}));
            assert_eq!((e["old_status"].as_str(), e["new_status"].as_str()), (Some("supported"), Some("supported")));
        }
        assert_eq!(call(&mut s, "claim_status", json!({"claim_id": id}))["status"], "supported");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_status_cannot_be_set_directly_on_any_path() {
        let dir = scratch_dir("claim-refuse");
        let mut s = MemoryService::open(&dir).unwrap();
        let before = s.store.len();
        // the generic add, as a top-level key and as metadata
        assert!(is_error(&mut s, "memory_record", json!({"text": "geneA regulates geneB", "claim.status": "established"})));
        assert!(is_error(&mut s, "memory_record", json!({"text": "geneA regulates geneB", "metadata": {"claim.status": "established"}})));
        assert!(is_error(&mut s, "memory_record", json!({"text": "t", "metadata": {"claim.subject": "a", "claim.relation": "r", "claim.object": "o", "claim.valid_time": "1", "claim.root": "0"}})));
        // the claim tools
        assert!(is_error(&mut s, "claim_add", json!({"subject": "a", "relation": "r", "object": "o", "valid_time": 1, "claim.status": "established"})));
        assert!(is_error(&mut s, "claim_add", json!({"subject": "a", "relation": "r", "object": "o", "valid_time": 1, "metadata": {"claim.status": "tested"}})));
        let id = add_claim(&mut s, "a", "r", "o", 1);
        assert!(is_error(&mut s, "claim_evidence", json!({"claim_id": id, "kind": "agent", "claim.status": "established"})));
        assert!(is_error(&mut s, "claim_evidence", json!({"claim_id": id, "kind": "established"})));
        assert!(is_error(&mut s, "claim_evidence", json!({"claim_id": 999, "kind": "agent"})));
        assert_eq!(s.store.len(), before + 1, "only the one legitimate claim_add wrote a record");
        assert_eq!(call(&mut s, "claim_status", json!({"claim_id": id}))["status"], "suggested");
        // a harmless generic add with ordinary metadata still works
        let ok = call(&mut s, "memory_record", json!({"text": "plain note about something else", "metadata": {"origin": "test"}}));
        assert_eq!(ok["op"], "add");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_and_history_survive_a_restart_by_journal_replay() {
        let dir = scratch_dir("claim-restart");
        let (id, other);
        {
            let mut s = MemoryService::open(&dir).unwrap();
            id = add_claim(&mut s, "geneA", "regulates", "geneB", 2019);
            other = add_claim(&mut s, "geneA", "regulates", "geneC", 2020);
            add_claim(&mut s, "geneD", "regulates", "geneB", 2021);
            evidence(&mut s, id, json!({"kind": "source", "in_context": true}));
            evidence(&mut s, id, json!({"kind": "agent"}));
            evidence(&mut s, id, json!({"kind": "run", "baseline": true, "controls": true}));
        }
        let mut s = MemoryService::open(&dir).unwrap();
        let st = call(&mut s, "claim_status", json!({"claim_id": id}));
        assert_eq!(st["status"], "tested", "{st}");
        assert_eq!(st["history"].as_array().unwrap().len(), 3);
        assert_eq!(st["history"][1]["evidence"], "agent");
        assert_eq!(st["history"][1]["after"], "supported");
        assert_eq!(call(&mut s, "claim_status", json!({"claim_id": other}))["status"], "suggested");
        // evidence continues from the replayed state
        let e = evidence(&mut s, id, json!({"kind": "replication"}));
        assert_eq!((e["old_status"].as_str(), e["new_status"].as_str()), (Some("tested"), Some("established")));
        drop(s);
        let mut s = MemoryService::open(&dir).unwrap();
        assert_eq!(call(&mut s, "claim_status", json!({"claim_id": id}))["status"], "established");
        // a record id inside the chain addresses the same claim
        let st = call(&mut s, "claim_status", json!({"claim_id": id}));
        let mid = st["records"][2].as_u64().unwrap();
        assert_eq!(call(&mut s, "claim_status", json!({"claim_id": mid}))["claim_id"].as_u64(), Some(id));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A journal line that claims `established` with no evidence behind it (written by hand, or by a bad writer) does
    /// not create an established claim: the status is recomputed from the evidence log on replay.
    #[test]
    fn a_forged_status_in_the_journal_is_not_believed_on_replay() {
        let dir = scratch_dir("claim-forged");
        {
            let mut j = LogJournal::open(&dir).unwrap();
            let md = |k: &str, v: &str| (k.to_string(), v.to_string());
            j.append(JournalEvent::Record {
                id: 0,
                decision: RecordDecision::Add,
                text: "a r o".into(),
                scope: "claims".into(),
                source: None,
                session: 1,
                metadata: vec![
                    md("claim.root", "0"), md("claim.subject", "a"), md("claim.relation", "r"), md("claim.object", "o"),
                    md("claim.valid_time", "1"), md("claim.status", "established"),
                ],
            })
            .unwrap();
            // a second forged record that supersedes it and claims three evidence entries at once
            j.append(JournalEvent::Record {
                id: 1,
                decision: RecordDecision::Supersede { supersedes: 0 },
                text: "a r o".into(),
                scope: "claims".into(),
                source: None,
                session: 1,
                metadata: vec![
                    md("claim.root", "0"), md("claim.prev", "0"), md("claim.subject", "a"), md("claim.relation", "r"),
                    md("claim.object", "o"), md("claim.valid_time", "1"), md("claim.status", "established"),
                    md("claim.log", "source:1;run:11;replication"),
                ],
            })
            .unwrap();
        }
        let mut s = MemoryService::open(&dir).unwrap();
        let st = call(&mut s, "claim_status", json!({"claim_id": 0}));
        assert_eq!(st["status"], "suggested", "{st}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claim_predict_counts_stored_claims_and_reports_the_relation_only_baseline() {
        let dir = scratch_dir("claim-predict");
        let mut s = MemoryService::open(&dir).unwrap();
        for (i, (sub, obj)) in [("a", "x"), ("a", "x"), ("b", "y"), ("c", "y"), ("d", "y")].iter().enumerate() {
            // distinct triples: vary the valid time is not enough (same triple dedups), so vary the relation target
            let o = format!("{obj}");
            let sub = format!("{sub}{}", if i == 1 { "2" } else { "" });
            let _ = add_claim(&mut s, &sub, "links", &o, i as u64);
        }
        add_claim(&mut s, "a", "links", "z", 9);
        let p = call(&mut s, "claim_predict", json!({"subject": "a", "relation": "links", "k": 2}));
        let objs: Vec<&str> = p["predictions"].as_array().unwrap().iter().map(|v| v["object"].as_str().unwrap()).collect();
        assert!(objs.contains(&"x") && objs.contains(&"z"), "{p}");
        assert_eq!(p["relation_only_baseline"][0]["object"], "y", "{p}");
        assert_eq!(p["n_triples"], 6);
        // restricting to claims with evidence leaves nothing to count
        let p = call(&mut s, "claim_predict", json!({"subject": "a", "relation": "links", "min_status": "supported"}));
        assert_eq!(p["n_triples"], 0);
        assert!(p["predictions"].as_array().unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    // ── item 187: documents are not resident ────────────────────────────────────────

    fn put_docs(s: &mut MemoryService) {
        for (id, body) in [
            ("a", "# Alpha\n\n## Billing\n\nUsage events are CloudEvents with an idempotency key.\n\n## Gateway\n\nTraffic routing for the gateway."),
            ("b", "# Beta\n\n## Billing\n\nInvoices close monthly and carry the idempotency key.\n\n## Storage\n\nChunks are content addressed."),
            ("c", "# Gamma\n\n## Orchard\n\nApples and pears ripen in autumn."),
            ("d", "no headings at all, only a flat paragraph about idempotency"),
        ] {
            call(s, "doc_index", json!({"doc_id": id, "text": body}));
        }
    }

    #[test]
    fn a_reopened_service_holds_no_trees_and_only_candidate_documents_are_built() {
        let dir = scratch_dir("doc-lazy");
        {
            let mut s = MemoryService::open(&dir).unwrap();
            put_docs(&mut s);
        }
        let mut s = MemoryService::open(&dir).unwrap();
        assert_eq!(s.doc_stats().0, 4);
        assert_eq!(s.doc_stats().1, 0, "no tree is resident after open");
        // A term in no document builds nothing, except the flat document, which is scored whole for any query.
        let r = call(&mut s, "doc_search", json!({"query": "zebra"}));
        assert!(r["hits"].as_array().unwrap().iter().all(|h| h["doc_id"] == "d"), "{r}");
        assert_eq!(s.doc_stats().1, 1, "only the flat document was built");
        // A term in two documents builds those two (and the flat one), not the other.
        let r = call(&mut s, "doc_search", json!({"query": "idempotency key"}));
        let ids: std::collections::BTreeSet<&str> = r["hits"].as_array().unwrap().iter().map(|h| h["doc_id"].as_str().unwrap()).collect();
        assert!(ids.contains("a") && ids.contains("b"), "{r}");
        assert!(!s.trees.map.contains_key("c"), "the orchard document cannot match and was not built");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_tree_cache_is_capped_and_the_answers_do_not_change() {
        let dir = scratch_dir("doc-cap");
        let mut open = MemoryService::open(&dir).unwrap();
        put_docs(&mut open);
        drop(open);
        let queries = ["idempotency key", "billing", "chunks content addressed", "apples"];
        let mut wide = MemoryService::open(&dir).unwrap();
        let wide_hits: Vec<Value> = queries.iter().map(|q| call(&mut wide, "doc_search", json!({"query": q}))["hits"].clone()).collect();
        drop(wide);
        let mut tight = MemoryService::open(&dir).unwrap();
        tight.trees.cap = 1; // evict down to a single tree after every build
        for (q, a) in queries.iter().zip(wide_hits) {
            let b = call(&mut tight, "doc_search", json!({"query": q}));
            assert_eq!(a, b["hits"], "same hits under a one-tree cache for `{q}`");
            assert!(tight.doc_stats().1 <= 1, "cache held {} trees", tight.doc_stats().1);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn imported_events_keep_their_ids_into_an_empty_service_and_the_digest_counts_them() {
        let dir = scratch_dir("import");
        let mut s = MemoryService::open(&dir).unwrap();
        let rec = |text: &str| JournalEvent::Record {
            id: 0, decision: RecordDecision::Add, text: text.into(), scope: "global".into(), source: None, session: 1, metadata: vec![],
        };
        let allocated = s.import_events(vec![rec("first fact about billing"), rec("second fact about storage"), JournalEvent::Forget { id: 0 }]).unwrap();
        assert_eq!(allocated.iter().map(|a| a.1).collect::<Vec<_>>(), vec![0, 1, 0]);
        let d = s.digest();
        assert_eq!((d["records_live"].as_u64(), d["records_retracted"].as_u64()), (Some(1), Some(1)));
        let again = MemoryService::open(&dir).unwrap().digest();
        assert_eq!(again, d, "the digest is the same after a restart");
        let _ = fs::remove_dir_all(&dir);
    }
}
