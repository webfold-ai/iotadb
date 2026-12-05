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
    /// documents, and one SHA-256 over every record's and document's text, in id order.
    pub fn digest(&mut self) -> Value {
        let mut ids: Vec<usize> = self.meta.keys().copied().collect();
        ids.sort_unstable();
        let mut hasher_input: Vec<u8> = Vec::new();
        let (mut live, mut retracted) = (0usize, 0usize);
        for id in ids {
            let (scope, source, gone) = &self.meta[&id];
            if *gone { retracted += 1 } else { live += 1 }
            if let Some(r) = self.store.record(id) {
                hasher_input.extend_from_slice(format!("{id}\t{scope}\t{}\t{gone}\t", source.as_deref().unwrap_or("")).as_bytes());
                hasher_input.extend_from_slice(r.text.as_bytes());
                hasher_input.push(b'\n');
            }
        }
        let record_sha = crate::sha256_bytes(&hasher_input);
        let mut doc_ids: Vec<String> = self.docs.keys().cloned().collect();
        doc_ids.sort();
        let mut doc_hash = Vec::new();
        for d in &doc_ids {
            if let Some(entry) = self.docs.get(d) {
                let text = match (&entry.inline, entry.at, &self.journal) {
                    (Some(t), _, _) => Some(t.clone()),
                    (None, Some(at), Some(j)) => match j.event_at(at) {
                        Some(JournalEvent::Doc { text: Some(t), .. }) => Some(t),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(t) = text {
                    doc_hash.extend_from_slice(format!("{d}\t{}\t", crate::sha256_bytes(t.as_bytes())).as_bytes());
                    doc_hash.push(b'\n');
                }
            }
        }
        json!({
            "records_live": live, "records_retracted": retracted, "records_sha256": record_sha,
            "documents": doc_ids.len(), "documents_sha256": crate::sha256_bytes(&doc_hash),
        })
    }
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
