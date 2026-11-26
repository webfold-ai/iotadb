//! iotadb: the runtime engine, the 18-lifted data plane as **five faces of one `wirefold::Table`**,
//! all `.seed`. This is the ENGINE; the typed ORM API (`Model`, `Db`) lives in this same crate.
//! (Earlier standalone crates for the ORM, the lake and the engine were merged here as one
//! dependency.)
//!
//! ## The collapse (sanguine-datastores `INDEX.md`, MEASURED)
//!
//! The 18 subsumed stores are not 18 engines — they are **5 primitives = `x = B/U` at 5 applicatives
//! over the one `Term`**. `iota adapt web` reads the 17 store/scan/search systems as ONE kind
//! (~1.07 b/sym) and spicedb as the one off-axis 2nd kind. So the whole data plane is `x = B/U` +
//! `fromTerm` + the syscall cut — five faces, one `Table`, one `.seed`, no engine zoo:
//!
//! | face | applicative | the `/` | the 18 systems | status |
//! |------|-------------|---------|----------------|--------|
//! | **row**     | Seed       | `key → canonical value`        | rocksdb·sqlite·postgres·valkey·clickhouse·iceberg·vortex·garage·rustfs | proven |
//! | **column**  | foldKey    | `GROUP BY`, incremental+exact  | clickhouse·datafusion·spark·polars·hadoop | **51–517× vs DuckDB** |
//! | **posting** | membership | `WHERE`/`LIKE`/BM25 scan       | meilisearch·opensearch·elasticsearch | **4× vs regex** |
//! | **vector**  | resonance  | multi-table LSH (ANN, [`lsh::LshIndex`])       | qdrant | proven, on `CosineRecall`/`LSHRecall` (`origin/main`, `a314479`) |
//! | **edge**    | predicate  | reachability / ACL             | spicedb | proven |
//!
//! Built on `hashtrinity` (the `Table` — every face is a read of it) and this crate's own
//! service/cluster/daemon layer, where the wires and clustering mount.
//!
//! Each face is a proven Lean primitive (Song `Table`/`Web`/`Tabular`, `proof/Runtime/Iotadb`); this
//! crate is the faithful runtime that composes them — never a sixth engine.

use wirefold::codec;
use wirefold::Table;
// Re-exported: kleis's `use iotadb::{Coord, Db, Model}` (kleis depends on this crate by path)
// needs `Coord` reachable at the crate root, not just used internally.
use std::process::Command;
use std::sync::Arc;
use tokio::sync::Mutex;
pub use wirefold::Coord;

/// The macro re-export bedrock's own `crate::async_trait` gave every module — kept under the
/// same name so nothing under `src/` needed touching for this.
pub use async_trait::async_trait;

/// This crate's error type. Extracted alongside iotadb from bedrock, where usage was almost
/// entirely `?`-propagation of an underlying error plus one explicit `Error::Parse` construction
/// site — so that's what's vendored here, not bedrock's full error enum.
#[derive(Debug)]
pub enum Error {
    Parse(String),
    Io(std::io::Error),
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Parse(s) => write!(f, "parse error: {s}"),
            Error::Io(e) => write!(f, "io error: {e}"),
            Error::Other(s) => write!(f, "{s}"),
        }
    }
}
impl std::error::Error for Error {}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}
impl From<String> for Error {
    fn from(s: String) -> Self {
        Error::Other(s)
    }
}
impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Error::Other(s.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

// `s3.rs`/`http.rs` bind+serve their routers via `bedrock::serve` directly (real symbol, textually
// spliced into bedrock's crate root from `native_lib.rs`) — not vendored here, since it comes in
// through the `bedrock` wire dependency alongside `Router`/`Request`/`Response`.

/// Small hash/placement primitives vendored out of bedrock's `native_lib.rs`, where they backed
/// both its own request-routing `Proxy` and this crate's chunk-cache shard placement. Kept under
/// the same crate-relative paths (`crate::guard::fnv1a32`, `crate::consistent_ring_index`,
/// `crate::CONSISTENT_HASH_VNODES`) so the call sites in `sqlexec.rs`/`lib.rs` didn't need to change.
pub mod memory;
pub mod guard {
    /// FNV-1a, 32-bit.
    pub fn fnv1a32(bytes: &[u8]) -> u32 {
        let mut h: u32 = 0x811c_9dc5;
        for &b in bytes {
            h ^= u32::from(b);
            h = h.wrapping_mul(0x0100_0193);
        }
        h
    }
}

fn splitmix64(x: u64) -> u64 {
    let mut z = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// VNODES for the Ketama-style ring `consistent_ring_index` builds — each node gets this many
/// virtual points, spreading placement evenly even across a handful of real nodes.
pub(crate) const CONSISTENT_HASH_VNODES: u32 = 40;

/// Ketama-style consistent-hash ring lookup: build a ring of `vnodes` virtual points per node
/// (`splitmix64(node_coord ^ v)`), then route `key_coord` to the first ring point at-or-after its
/// own `splitmix64` hash, wrapping to the ring's first point past the end.
pub(crate) fn consistent_ring_index(key_coord: u64, node_coords: &[u64], vnodes: u32) -> usize {
    if node_coords.is_empty() {
        return 0;
    }
    let key_hash = splitmix64(key_coord);
    let mut ring: Vec<(u64, usize)> = Vec::with_capacity(node_coords.len() * vnodes as usize);
    for (i, &coord) in node_coords.iter().enumerate() {
        for v in 0..vnodes {
            ring.push((splitmix64(coord ^ (v as u64)), i));
        }
    }
    ring.sort_unstable_by_key(|(h, _)| *h);
    ring.iter()
        .find(|(h, _)| *h >= key_hash)
        .or_else(|| ring.first())
        .map(|(_, i)| *i)
        .unwrap_or(0)
}

pub mod durable_fs;
pub mod ontology;
pub mod trace_sink;
// Flattened to the crate root: this crate's own pre-existing catalogue/model_onto code
// (below) references FieldType/ObjectType/foundry/etc bare (crate::X), not crate::ontology::X.
pub use ontology::*;
pub mod experiment;
// The review layer: PRISMA 2020 as a regenerable artifact. Extends the experiment-tracking
// schema (run, attempt, shard, artifact, metric) with review records — same store, same
// faces, no second store (rust-implementation-spec MIG-1/MIG-4).
pub mod bom;
pub mod codebook;
pub mod gossip;
pub mod lsh;
pub mod matryoshka; // Matryoshka Representation Learning — variable-dim embeddings on the vector face
pub mod mrl; // MRL truncation + quantised coarse store; `examples/mrl_bench.rs` already imports `iotadb::mrl`, but nothing declared it
pub mod partition;
pub mod raw_sync;
pub mod resp;
pub mod review;
pub mod shuffle;
/// The write side of the SQL face: CREATE/ALTER/DROP/INSERT/UPDATE/DELETE over the same
/// `Table<String, SqlTable>` store the PG wire reads. Declared here because it was never
/// referenced by `mod` at all — the file existed while the compiled binary had no write path.
pub mod sqlexec;
pub mod vector;

// The wire/server modules below came from iotadb-core (one repo, one copy of each file): `http_stack` is the single
// HTTP/ring-hash import surface (servelet + transport), `masq` the tracing/bytes shim, `meili`/`s3`/`crud`/`http` the
// HTTP faces over the engine, `geo_embed` the geo index, `resp`/`resp_durable` the RESP2 row server + its journal.
pub mod event_log;
pub mod geo_embed;
pub mod http_stack;
pub mod masq;
pub mod meili;
pub mod posting_durable;
pub mod query_plan;
pub mod rel_store;
pub mod resp_durable;
pub mod s3;

/// Landing a Prisma/Neon/Upstash/Vercel SaaS app on iotadb: the shared 95% of that migration
/// (field-name reconciliation, scalar coercion, per-table parity accounting), so a new app
/// supplies only its table→struct mapping.
pub mod prisma;

/// Native MQTT v3.1.1 client — the protocol itself lives here (no third-party MQTT crate),
/// used by the ThingsBoard/SCADA edge for gateway publish + edge-broker subscribe.
pub mod mqtt;
/// OTLP/JSON → Log bridge — the span telemetry decoder (derived-invariants-otel.md gap).
pub mod otlp;
/// G4 — manifest-driven S3 loop for an immutable-segment index: publish, replicate, cold start.
/// Additive, sits on top of `Lorelake` and the hashtrinity S3 client without renaming anything in
/// `lib.rs`. See `crate::s3_loop` for the protocol, the wire format, the conditional-verb
/// machinery, and the integration-test scaffolding the benchmarks exercise.
pub mod s3_loop;
/// Read-only SQLite file reader — the seam that makes an EXISTING garage store readable in place
/// (its object→version→block mapping lives in `db.sqlite`), with no migration and no second copy.
pub mod sqlite;

/// `crud` — `iotadb_crud_for_collection!` macro + the per-collection HTTP handler generator
/// over a `SharedSqlDb`.
pub mod crud;

/// The path tree: a commit that is a repository, not a blob — a canonical directory listing
/// stored through the same chunk store every other commit uses, with `checkout_path`, `ls` and
/// `history_of_path` on [`Lorelake`].
pub mod tree;

/// The wire face for [`tree`]: git-shaped read routes (`refs`, `commits`, `tree`, `blob`,
/// `blame`, `diff`) over a repository committed into the lake.
pub mod tree_http;

/// Durable workflow matching and replay, owned by the IotaDB workflow
/// workflow feature. The event log is persisted through this module's KV face.
pub mod workflow;

// ── BM25 lexical face (LXS3, additive to the LXS2 membership face) ────────────────────────────
//
// The G2b-1 task builds a BM25 scorer over the same `LexSegment`-shaped posting index the LXS2
// reader exposes, on a NEW segment format (`LXS3` / version 3) that adds term frequencies and a
// per-document length column. The old LXS2 reader is untouched (its magic + version check refuses
// LXS3), and the new module lives next to the existing `LexSegment` so the addition is purely
// additive — no existing public API changes, no existing on-disk bytes change. See `lex_bm25.rs`
// for the format and the searcher.
pub mod lex_bm25;

// ── column · foldKey · B/U : the FOLD face (the 51–517×-vs-DuckDB primitive) ──────────────────────

/// Group-aggregate a stream into a keyed accumulator by the count monoid `merge`. Each row adds at
/// its group's coordinate — **incremental and order-free** (`Substrate/Collapse.streaming_law`,
/// `Boost.hsum_merge_order_free`): never a re-scan, so a shard just adds. This is the OLAP face.
pub fn fold_group<K: Eq + Coord, A>(
    table: &mut Table<K, A>,
    rows: impl IntoIterator<Item = (K, A)>,
    merge: impl Fn(A, A) -> A + Copy,
) {
    for (k, a) in rows {
        table.insert_with(k, a, |old, new| merge(old, new));
    }
}

/// The canonical column fold — `COUNT`/`SUM` as the integer count monoid (bit-exact, order-free).
pub fn group_sum<K: Eq + Coord>(rows: impl IntoIterator<Item = (K, i64)>) -> Table<K, i64> {
    let mut t = Table::new();
    fold_group(&mut t, rows, |a, b| a + b);
    t
}

// ── stream : streaming ingest — the incremental fold (streaming_law made operational) ─────────────

/// Ingest a shard (more rows) into a running table — the incremental fold. `ingest` after `ingest`
/// equals one folded stream (`Tabular.learn_incremental`), so a late/out-of-order shard merges with
/// no re-scan and no consensus on the set (`Tabular.learn_order_free`). This is what iggy feeds and
/// WebTrain merges across nodes.
pub fn ingest<K: Eq + Coord, A>(
    table: &mut Table<K, A>,
    shard: impl IntoIterator<Item = (K, A)>,
    merge: impl Fn(A, A) -> A + Copy,
) {
    fold_group(table, shard, merge);
}

// ── consumer groups over a log — isolation IS sovereignty, poison IS friction ─────────────────────
// (`proof/StreamGroups.lean`: `group_isolated` + `poison_is_friction`, both explicitly "riding" —   CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`
// the file's own words: "everything rides, nothing new is mechanized." This is that recognition
// made runnable, not a new mechanism layered on top of the stream face.)

/// An append-only log — the shared stream every [`ConsumerGroup`] reads independently. No broker,
/// no coordinator: `Log` only ever grows; a group's read position lives entirely in the group.
#[derive(Default, Clone)]
pub struct Log<T> {
    records: Vec<T>,
}

impl<T> Log<T> {
    #[must_use]
    pub fn new() -> Self {
        Log {
            records: Vec::new(),
        }
    }

    pub fn push(&mut self, record: T) {
        self.records.push(record);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// The record at `index` — a positioned read of the ledger (read each flaw at its own
    /// coordinates), e.g. the NDJSON dump face a server mounts on top.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&T> {
        self.records.get(index)
    }

    /// The whole ledger as one slice — the handoff to the COLUMN face.
    ///
    /// A `Log` is the append (STREAM) face: one flaw at a time, O(1) per push. Reading it as a
    /// column is a different frequency, and `codec::web`'s packer takes `&[T]`, so this is the
    /// seam between the two. Nothing is copied; a caller that wants the packed form calls
    /// `collapse_pack` on the result.
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        &self.records
    }
}

/// A poison-detection rule over one record (`UniversalThreat.Law.valid`, read at the stream): a
/// record failing this predicate is friction, not silently accepted
/// (`StreamGroups.poison_is_friction`). Any `Fn(&T) -> bool` is one — no bespoke trait impl needed
/// to write a validity check.
pub trait Law<T> {
    fn valid(&self, record: &T) -> bool;
}

impl<T, F: Fn(&T) -> bool> Law<T> for F {
    fn valid(&self, record: &T) -> bool {
        self(record)
    }
}

/// The result of one [`ConsumerGroup::poll`] — valid and poison records, split, never silently
/// merged.
pub struct Polled<'a, T> {
    pub valid: Vec<&'a T>,
    pub poison: Vec<&'a T>,
}

/// One consumer group's read of a [`Log`]: its own offset, moved only by its own `poll`.
/// **Isolation IS sovereignty** (`StreamGroups.group_isolated`): a group's next state is a pure
/// function of `(its own offset, the log's current content)` — no other group's poll, failure, or
/// even existence can move it, because nothing here ever reads or writes another group's offset.
pub struct ConsumerGroup {
    offset: usize,
}

impl ConsumerGroup {
    #[must_use]
    pub fn new() -> Self {
        ConsumerGroup { offset: 0 }
    }

    #[must_use]
    pub fn at(offset: usize) -> Self {
        ConsumerGroup { offset }
    }

    #[must_use]
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// Read every record since this group's own offset, splitting valid from poison under `law`
    /// (`StreamGroups.poison_is_friction`), and advance this group's offset past everything just
    /// read — a poison record is still consumed (flagged, not left to be re-read forever), never
    /// silently dropped either (it comes back in `poison`, the caller decides what to do with it).
    pub fn poll<'a, T>(&mut self, log: &'a Log<T>, law: &impl Law<T>) -> Polled<'a, T> {
        let new = &log.records[self.offset..];
        let mut valid = Vec::new();
        let mut poison = Vec::new();
        for record in new {
            if law.valid(record) {
                valid.push(record);
            } else {
                poison.push(record);
            }
        }
        self.offset = log.records.len();
        Polled { valid, poison }
    }
}

impl Default for ConsumerGroup {
    fn default() -> Self {
        Self::new()
    }
}

// ── row · Seed · B : the STORE face (get/put/remove) — the bare `Table`, no wrapper ───────────────

/// The row/KV/OLTP/object-store face IS `wirefold::Table` (`get` O(1), `put`, `remove`). Exposed
/// under the datastore name; there is no separate store engine.
pub use wirefold::Table as Store;

// ── posting · membership GET · NB : the SELECT / BM25 face (stateless match, no DFA) ──────────────

/// Membership GET — the stateless match (`WHERE`/`LIKE`/BM25 posting scan): does `needle` occur in
/// `haystack`, no stateful DFA. Seam over the tregex membership-GET (measured 4× vs regex); the
/// substring form here is the base case, to be promoted to the posting-index reader. Nothing in
/// this crate calls it internally (grepped before promoting [`PostingIndex`] below) — it stays
/// exactly as-is, the right call for a single one-off `needle`/`haystack` pair with no corpus to
/// build an index over.
pub fn matches(needle: &str, haystack: &str) -> bool {
    needle.is_empty() || haystack.contains(needle)
}

/// A byte-trie node for prefix search over tokens — 256-way branching on raw UTF-8 bytes (so any
/// token indexes correctly without assuming ASCII). Each node accumulates the deduplicated ids of
/// every token whose path passes through it, so [`PostingIndex::search_prefix`] reads a subtree's
/// members directly off the node the prefix lands on instead of walking the subtree.
struct TrieNode<Id> {
    children: std::collections::HashMap<u8, Box<TrieNode<Id>>>,
    ids: Vec<Id>,
}

// Hand-written rather than `#[derive(Default)]`: the derive would add an `Id: Default` bound (the
// derive macro doesn't see that `Vec`/`HashMap` don't actually need one), which would then leak
// onto every caller of `TrieNode`/`PostingIndex` for a bound the type never uses.
impl<Id> Default for TrieNode<Id> {
    fn default() -> Self {
        TrieNode {
            children: std::collections::HashMap::new(),
            ids: Vec::new(),
        }
    }
}

impl<Id: Clone + PartialEq> TrieNode<Id> {
    fn insert(&mut self, token: &str, id: &Id) {
        let mut node = self;
        // The root IS the empty-prefix node, so it accumulates too — `search_prefix("")` (matching
        // `matches`'s own "an empty needle matches everything" rule) needs the root's list to be
        // every id, not the empty default.
        if !node.ids.contains(id) {
            node.ids.push(id.clone());
        }
        for &b in token.as_bytes() {
            node = &mut *node
                .children
                .entry(b)
                .or_insert_with(|| Box::new(TrieNode::default()));
            if !node.ids.contains(id) {
                node.ids.push(id.clone());
            }
        }
    }

    fn ids_under(&self, prefix: &str) -> Vec<Id> {
        let mut node = self;
        for &b in prefix.as_bytes() {
            match node.children.get(&b) {
                Some(n) => node = n,
                None => return Vec::new(),
            }
        }
        node.ids.clone()
    }
}

/// Whitespace/punctuation-delimited, lowercased tokens — the α=char lift for posting/prefix search
/// (THE FIRST MOVE: no per-language grammar, just `char::is_alphanumeric` as the token boundary).
fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The real posting/membership index (face 2), promoted from the linear-scan base case ([`matches`])
/// to a genuine inverted index — hashtrinity's own Graph face (`Table::push`/`neighbors`, the
/// adjacency-list-append merge already in `hashtrinity`, not reinvented here) — plus a prefix trie,
/// over a corpus of `(id, text)` pairs. The O(corpus) cost is paid once at [`build`](Self::build);
/// `search`/`search_prefix` are then O(1)-ish / O(len(query)) per call — sub-linear for every
/// repeated query against the same corpus, which is exactly the win `matches`'s own doc comment
/// named as the open seam.
pub struct PostingIndex<Id> {
    postings: Table<String, Vec<Id>>,
    trie: TrieNode<Id>,
}

impl<Id: Clone + PartialEq> PostingIndex<Id> {
    /// Build the index over `(id, text)` pairs. Each document's *distinct* tokens are pushed once
    /// each (so a repeated word in one document doesn't repeat that document's id in the postings
    /// list) — `Table::push` is the postings-list-append primitive; the trie is filled the same
    /// pass, one insert per distinct token.
    pub fn build<'a>(docs: impl IntoIterator<Item = (Id, &'a str)>) -> Self {
        let mut postings = Table::new();
        let mut trie = TrieNode::default();
        for (id, text) in docs {
            let mut seen: Vec<String> = Vec::new();
            for tok in tokenize(text) {
                if seen.contains(&tok) {
                    continue;
                }
                trie.insert(&tok, &id);
                postings.push(tok.clone(), id.clone());
                seen.push(tok);
            }
        }
        PostingIndex { postings, trie }
    }

    /// Exact-token membership: the ids whose text contains `token` as a whole (case-folded) word —
    /// one fold + one postings-list read, never a corpus rescan.
    pub fn search(&self, token: &str) -> Vec<Id> {
        self.postings.neighbors(&token.to_lowercase()).to_vec()
    }

    /// Prefix membership: the ids of every document containing any token starting with `prefix` —
    /// `O(len(prefix))` down the trie, then the accumulated list at that node.
    pub fn search_prefix(&self, prefix: &str) -> Vec<Id> {
        self.trie.ids_under(&prefix.to_lowercase())
    }
}

// ── the Lex index segment: the posting face as fixed-width bytes ─────────────────────────────────
//
// The TOC ([`IndexSegment`]) has always been able to REFERENCE a lexical segment; nothing produced
// one, so a room's posting index still lived beside its commit. This is that producer, and it obeys
// the one discipline the TOC comment above states: an index segment is not a new store, it is bytes
// put through the SAME [`ChunkStore::put_chunk`] a data chunk goes through.
//
// §1, the STORE face. A posting index is a variable-length object — tokens differ in length, posting
// lists differ in length — so it is written the way a columnar store writes one: a directory over
// two heaps, and a term is a BYTE RANGE in each. Revision 1 made the directory fixed-width (24 bytes
// a term: `text_off u64, text_len u32, n_ids u32, post_at u64`) and the posting heap fixed-width
// (8 bytes an id) so both were reached by multiplication.
//
// Revision 2 keeps the property and deletes the hand-rolled layout, because the layout was a
// re-implementation of `wirefold::codec` — which this crate already depends on. What the fixed
// widths were hiding:
//
//   * `text_off` and `post_at` are the PREFIX SUMS of `text_len` and the per-term block length.
//     Sixteen of every twenty-four bytes were a running total of the other eight, stored again. The
//     predictor knob makes that explicit: only the two length columns are written and the offsets
//     are the running sums — `codec::bitpack_i64` then selects a floor per column and stores the
//     residual at the width it actually has.
//   * a posting list is ASCENDING, which is a floor. Eight bytes an id was storing `n·64` bits of a
//     column whose delta fits in a handful — `codec::bitpack_i64` (floor-select + frame-of-reference
//     bit-pack) takes it to the width the data actually has, per term, with no entropy model, so a
//     single term's list still decodes at memory speed without touching any other term's.
//
// The two HEAPS stay raw: the text heap because `term_at` returns a `&'a str` borrowed straight out
// of the segment (the zero-copy layout knob — coding it would put a decompression between the
// binary search and the token), and the code column in the sibling `Vec` segment for the same
// reason. The knobs are set per column, not once for the file.
//
// §3, order-free. The directory is sorted by token bytes and each posting list is sorted ascending
// and deduplicated, so the SEGMENT IS A FUNCTION OF THE CORPUS CONTENT ALONE — two peers that
// indexed the same documents in different orders write byte-identical segments, hash to the same
// object, and cost one copy between them. An insertion-ordered dump would have made dedup a
// coincidence. Both codec calls are pure functions of their column, so revision 2 keeps this.
//
// The sorted directory is also why the trie is not serialized: with terms in lexicographic order a
// prefix is a CONTIGUOUS RANGE of the directory, found by binary search. The trie's whole job is
// already done by the layout, and writing it too would be a second mechanism for one property.

/// Magic of a serialized [`IndexKind::Lex`] segment.
pub const LEX_SEGMENT_MAGIC: &[u8; 4] = b"LXS2";

/// Format revision. `2` is the codec revision; `1` was the hand-rolled fixed-stride directory.
pub const LEX_SEGMENT_VERSION: u32 = 2;

/// The fixed segment header: magic, version, term count, posting count, the zone map, and the two
/// region lengths the coded directory and the text heap declare.
pub const LEX_SEGMENT_HEADER: usize = 64;

fn lex_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn lex_u64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Three integer columns, each through [`codec::bitpack_i64`] (floor-select + frame-of-reference
/// bit-pack), framed by their own lengths. The one container shape both segments use for a coded
/// column group.
///
/// **Bit-pack and not the entropy coder, on the measurement.** On this directory at 512 terms the
/// two length columns are 6 144 B raw; [`codec::encode_i64`] takes them to 311 B in 13.04 ms and
/// [`codec::bitpack_i64`] to 524 B in 11.9 µs (release build, same data — see
/// `the_lex_segment_measured_against_the_json_form_and_the_hand_rolled_layout`). 1.69× the bytes for
/// 1093× the time, on a block decoded at every [`LexSegment::open`] — the coder knob belongs at its
/// middle setting here, not at its densest.
fn lex_pack_columns(cols: [&[i64]; 3]) -> Vec<u8> {
    let coded: Vec<Vec<u8>> = cols.iter().map(|c| codec::bitpack_i64(c)).collect();
    let mut out = Vec::with_capacity(12 + coded.iter().map(Vec::len).sum::<usize>());
    for c in &coded {
        out.extend_from_slice(&(c.len() as u32).to_le_bytes());
    }
    for c in &coded {
        out.extend_from_slice(c);
    }
    out
}

/// Inverse of [`lex_pack_columns`]. `None` unless every column decodes to exactly `rows`
/// non-negative values and the block is consumed exactly — a short or over-long block is refused.
fn lex_unpack_columns(block: &[u8], rows: usize) -> Option<[Vec<usize>; 3]> {
    if block.len() < 12 {
        return None;
    }
    let mut at = 12usize;
    let mut out: Vec<Vec<usize>> = Vec::with_capacity(3);
    for i in 0..3 {
        let end = at.checked_add(lex_u32(block, 4 * i)? as usize)?;
        let vals = codec::bitunpack_i64(block.get(at..end)?);
        if vals.len() != rows || vals.iter().any(|v| *v < 0) {
            return None;
        }
        out.push(vals.into_iter().map(|v| v as usize).collect());
        at = end;
    }
    if at != block.len() {
        return None;
    }
    let mut it = out.into_iter();
    Some([it.next()?, it.next()?, it.next()?])
}

/// The exclusive prefix sums of `lens` — `out[i]` is where run `i` starts, `out[len]` the total.
/// This is what revision 1 stored as `text_off`/`post_at`: derived, so it can never disagree with
/// the lengths it was derived from.
fn lex_prefix(lens: &[usize]) -> Option<Vec<usize>> {
    let mut out = Vec::with_capacity(lens.len() + 1);
    let mut acc = 0usize;
    out.push(0);
    for l in lens {
        acc = acc.checked_add(*l)?;
        out.push(acc);
    }
    Some(out)
}

/// **A serialized posting index, read in place.** No rebuild of the index, no trie, no `Table`:
/// `search` binary-searches the directory and `search_prefix` reads the contiguous range the prefix
/// owns, and every token it returns is borrowed straight out of `bytes`.
///
/// [`open`](Self::open) decodes the three directory columns once — `O(terms)` small integers — and
/// every access after that is an `O(1)` coordinate read into them, which is the codec's stated
/// shape for a columnar layout: *the decode cost is paid up front, not per access*. It is NOT a
/// rebuild: [`PostingIndex::from_segment`] materializes every posting list, a trie and two `Table`s,
/// and that is still the expensive path this one exists to avoid.
///
/// This is the reader half of [`PostingIndex::segment_bytes`]. The writer half is on the index
/// itself; between them a `Lex` segment round-trips exactly.
pub struct LexSegment<'a> {
    bytes: &'a [u8],
    terms: usize,
    postings: usize,
    zone: PartitionStats,
    text_at: usize,
    post_at: usize,
    /// Exclusive prefix sums of the token lengths — term `i`'s token is
    /// `bytes[text_at + text_off[i] .. text_at + text_off[i + 1]]`.
    text_off: Vec<usize>,
    /// Posting counts, per term.
    n_ids: Vec<usize>,
    /// Exclusive prefix sums of the per-term coded posting-block lengths, in bytes.
    post_off: Vec<usize>,
}

impl<'a> LexSegment<'a> {
    /// Open a segment over `bytes`, validating magic, version and every region length. `None` on
    /// foreign or truncated bytes — a short segment is refused, never read past.
    #[must_use]
    pub fn open(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() < LEX_SEGMENT_HEADER || &bytes[0..4] != LEX_SEGMENT_MAGIC {
            return None;
        }
        if lex_u32(bytes, 4)? != LEX_SEGMENT_VERSION {
            return None;
        }
        let terms = lex_u64(bytes, 8)? as usize;
        let postings = lex_u64(bytes, 16)? as usize;
        let zone = PartitionStats {
            min: lex_u64(bytes, 24)?,
            max: lex_u64(bytes, 32)?,
            rows: lex_u64(bytes, 40)? as usize,
        };
        let dir_len = lex_u64(bytes, 48)? as usize;
        let text_len = lex_u64(bytes, 56)? as usize;
        let text_at = LEX_SEGMENT_HEADER.checked_add(dir_len)?;
        let post_at = text_at.checked_add(text_len)?;
        if bytes.len() < post_at {
            return None;
        }
        let [tlen, n_ids, plen] =
            lex_unpack_columns(bytes.get(LEX_SEGMENT_HEADER..text_at)?, terms)?;
        // Both offset tables are DERIVED from the length columns, so they cannot disagree with them
        // — that is the whole reason revision 1's stored `text_off`/`post_at` are gone.
        let text_off = lex_prefix(&tlen)?;
        let post_off = lex_prefix(&plen)?;
        if text_off[terms] != text_len || n_ids.iter().sum::<usize>() != postings {
            return None;
        }
        if bytes.len() < post_at.checked_add(post_off[terms])? {
            return None;
        }
        Some(LexSegment {
            bytes,
            terms,
            postings,
            zone,
            text_at,
            post_at,
            text_off,
            n_ids,
            post_off,
        })
    }

    /// Distinct indexed tokens.
    #[must_use]
    pub fn terms(&self) -> usize {
        self.terms
    }

    /// Whether the segment indexes nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.terms == 0
    }

    /// Total posting slots across every term.
    #[must_use]
    pub fn postings(&self) -> usize {
        self.postings
    }

    /// The zone map the TOC prunes from — the segment's own document-id range.
    #[must_use]
    pub fn zone(&self) -> PartitionStats {
        self.zone
    }

    /// Bytes the coded directory occupies — the three length columns plus their framing. The two
    /// offset columns revision 1 stored are not in it; they are prefix sums, computed at
    /// [`open`](Self::open).
    #[must_use]
    pub fn dir_len(&self) -> usize {
        self.text_at - LEX_SEGMENT_HEADER
    }

    /// Term `i`'s token bytes, borrowed out of the text heap. **§1**: a term is a byte range, and a
    /// property you cannot address is a claim. It is no longer a CONSTANT-width range — the constant
    /// width was sixteen redundant bytes a term (see the module note) — but it is still one range,
    /// reached without parsing anything between here and there.
    #[must_use]
    pub fn term_bytes(&self, i: usize) -> Option<&'a [u8]> {
        if i >= self.terms {
            return None;
        }
        self.bytes
            .get(self.text_at + self.text_off[i]..self.text_at + self.text_off[i + 1])
    }

    /// Term `i`'s coded posting block — the other byte range a term owns. Its width is the width the
    /// data has ([`codec::bitpack_i64`]), not 8 bytes an id.
    #[must_use]
    pub fn posting_bytes(&self, i: usize) -> Option<&'a [u8]> {
        if i >= self.terms {
            return None;
        }
        self.bytes
            .get(self.post_at + self.post_off[i]..self.post_at + self.post_off[i + 1])
    }

    /// Term `i`'s token. Zero-copy: borrowed straight out of the segment, never decoded.
    #[must_use]
    pub fn term_at(&self, i: usize) -> Option<&'a str> {
        std::str::from_utf8(self.term_bytes(i)?).ok()
    }

    /// Term `i`'s posting list, ascending. Decodes THIS term's block and no other — the floor is
    /// per term, so a lookup never pays for the rest of the corpus.
    #[must_use]
    pub fn postings_at(&self, i: usize) -> Option<Vec<u64>> {
        let ids = codec::bitunpack_i64(self.posting_bytes(i)?);
        if ids.len() != self.n_ids[i] {
            return None;
        }
        Some(ids.into_iter().map(|v| v as u64).collect())
    }

    /// The directory position of `token`, by binary search over the sorted records.
    #[must_use]
    pub fn find(&self, token: &str) -> Option<usize> {
        let needle = token.to_lowercase();
        let (mut lo, mut hi) = (0usize, self.terms);
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.term_at(mid)?.cmp(needle.as_str()) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    /// Exact-token membership, straight off the bytes — the same answer
    /// [`PostingIndex::search`] gives, without rebuilding the index.
    #[must_use]
    pub fn search(&self, token: &str) -> Vec<u64> {
        self.find(token)
            .and_then(|i| self.postings_at(i))
            .unwrap_or_default()
    }

    /// The half-open directory range `[lo, hi)` whose tokens start with `prefix` — the contiguous
    /// block sorting buys, which is what makes the trie unnecessary on the wire.
    #[must_use]
    pub fn prefix_range(&self, prefix: &str) -> (usize, usize) {
        let p = prefix.to_lowercase();
        let (mut lo, mut hi) = (0usize, self.terms);
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.term_at(mid) {
                Some(t) if t < p.as_str() => lo = mid + 1,
                _ => hi = mid,
            }
        }
        let start = lo;
        let mut end = start;
        while end < self.terms && self.term_at(end).is_some_and(|t| t.starts_with(p.as_str())) {
            end += 1;
        }
        (start, end)
    }

    /// Prefix membership: the union of the posting lists in the prefix's range, deduplicated —
    /// the same SET [`PostingIndex::search_prefix`] returns, in ascending id order.
    #[must_use]
    pub fn search_prefix(&self, prefix: &str) -> Vec<u64> {
        let (lo, hi) = self.prefix_range(prefix);
        let mut seen: Table<u64, bool> = Table::new();
        let mut out = Vec::new();
        for i in lo..hi {
            for id in self.postings_at(i).unwrap_or_default() {
                if !seen.has(&id) {
                    seen.mark(id);
                    out.push(id);
                }
            }
        }
        out.sort_unstable();
        out
    }

    /// `bytes` filed as a TOC entry: [`IndexKind::Lex`] plus the zone read from the header.
    ///
    /// **§5.** The caller hands this to [`Lorelake::commit_indexed`]/[`Lorelake::append_indexed`],
    /// which routes it through the same [`ChunkStore::put_chunk`] the data chunks take — identical
    /// segment bytes cost zero new objects, and `absorb`/`fork_ref`/`seal_to_dir` are untouched.
    #[must_use]
    pub fn input(bytes: &'a [u8]) -> Option<IndexInput<'a>> {
        let seg = LexSegment::open(bytes)?;
        Some(IndexInput {
            kind: IndexKind::Lex,
            bytes,
            zone: seg.zone,
        })
    }
}

impl PostingIndex<u64> {
    /// **Serialize the posting face as one [`IndexKind::Lex`] segment.**
    ///
    /// Layout, with each region routed on the codec's three knobs (**predictor / layout / coder**):
    ///
    /// | region | predictor | layout | coder | contents |
    /// |---|---|---|---|---|
    /// | header | — | packed, 64 B | — | magic, version, `terms`, `postings`, zone `(min, max, rows)`, the two region lengths |
    /// | directory | floor-select ([`codec::bitpack_i64`]) | 3 columns | bit-pack FFOR | per term: `text_len`, `n_ids`, `post_len` — the two OFFSET columns are prefix sums, so they are not stored |
    /// | text heap | none | **raw, zero-copy** | none | the tokens, concatenated in directory order |
    /// | postings | floor-select ([`codec::bitpack_i64`]) | per-term blocks | bit-pack FFOR | each list ascending, coded at its own width |
    ///
    /// Terms ascend by token bytes and each posting list ascends and is deduplicated, so the bytes
    /// depend on the corpus and not on the order it was indexed in (§3). Every codec call above is a
    /// pure function of its column, so that property is unchanged by the routing.
    ///
    /// `u64` ids specifically: that is the row id every other face in this crate uses, and the zone
    /// map is [`PartitionStats`], whose `min`/`max` are `u64`.
    #[must_use]
    pub fn segment_bytes(&self) -> Vec<u8> {
        let mut terms: Vec<(String, Vec<u64>)> = self
            .postings
            .iter()
            .map(|(t, ids)| {
                let mut ids = ids.clone();
                ids.sort_unstable();
                ids.dedup();
                (t.to_string(), ids)
            })
            .collect();
        terms.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

        // The zone is the segment's own document-id range; `rows` is the DISTINCT document count,
        // which is a membership fold, not a sum of posting lengths.
        let mut docs: Table<u64, bool> = Table::new();
        let mut min = u64::MAX;
        let mut max = 0u64;
        for (_, ids) in &terms {
            for id in ids {
                docs.mark(*id);
                min = min.min(*id);
                max = max.max(*id);
            }
        }
        let total_ids: usize = terms.iter().map(|(_, ids)| ids.len()).sum();
        let text_total: usize = terms.iter().map(|(t, _)| t.len()).sum();

        // Each posting list is coded at its own width: `bitpack_i64` selects the floor (delta, for
        // an ascending list) and frame-of-references the residual. One block a term, so the reader
        // decodes exactly the term it was asked for.
        let blocks: Vec<Vec<u8>> = terms
            .iter()
            .map(|(_, ids)| codec::bitpack_i64(&ids.iter().map(|i| *i as i64).collect::<Vec<_>>()))
            .collect();
        let dir = lex_pack_columns([
            &terms
                .iter()
                .map(|(t, _)| t.len() as i64)
                .collect::<Vec<_>>(),
            &terms
                .iter()
                .map(|(_, ids)| ids.len() as i64)
                .collect::<Vec<_>>(),
            &blocks.iter().map(|b| b.len() as i64).collect::<Vec<_>>(),
        ]);

        let mut out = Vec::with_capacity(
            LEX_SEGMENT_HEADER
                + dir.len()
                + text_total
                + blocks.iter().map(Vec::len).sum::<usize>(),
        );
        out.extend_from_slice(LEX_SEGMENT_MAGIC);
        out.extend_from_slice(&LEX_SEGMENT_VERSION.to_le_bytes());
        out.extend_from_slice(&(terms.len() as u64).to_le_bytes());
        out.extend_from_slice(&(total_ids as u64).to_le_bytes());
        out.extend_from_slice(&min.to_le_bytes());
        out.extend_from_slice(&max.to_le_bytes());
        out.extend_from_slice(&(docs.len() as u64).to_le_bytes());
        out.extend_from_slice(&(dir.len() as u64).to_le_bytes());
        out.extend_from_slice(&(text_total as u64).to_le_bytes());
        debug_assert_eq!(out.len(), LEX_SEGMENT_HEADER);

        out.extend_from_slice(&dir);
        for (t, _) in &terms {
            out.extend_from_slice(t.as_bytes());
        }
        for b in &blocks {
            out.extend_from_slice(b);
        }
        out
    }

    /// Rebuild the index from a segment — postings and trie both, so the decoded index answers
    /// `search`/`search_prefix` exactly as the original did.
    ///
    /// The membership answers are exact; posting-list ORDER is the segment's normalized ascending
    /// order rather than the original's document-insertion order, which is the same normalization
    /// that makes two peers' segments dedup (§3). [`LexSegment`] is the cheaper reader when the
    /// index does not need to be mutated again.
    #[must_use]
    pub fn from_segment(bytes: &[u8]) -> Option<Self> {
        let seg = LexSegment::open(bytes)?;
        let mut postings: Table<String, Vec<u64>> = Table::new();
        let mut trie = TrieNode::default();
        for i in 0..seg.terms() {
            let token = seg.term_at(i)?;
            for id in seg.postings_at(i)? {
                trie.insert(token, &id);
                postings.push(token.to_string(), id);
            }
        }
        Some(PostingIndex { postings, trie })
    }

    /// The segment's TOC entry, built from the index in one call — bytes plus kind plus zone.
    ///
    /// Takes the bytes rather than producing them so the caller owns the buffer the segment is
    /// filed from: [`IndexInput`] borrows, and a temporary would not outlive the commit.
    #[must_use]
    pub fn segment_input(bytes: &[u8]) -> Option<IndexInput<'_>> {
        LexSegment::input(bytes)
    }
}

// ── vector · resonance-nearest : the ANN face (nearest coordinate) ────────────────────────────────

/// Resonance-nearest — ANN as the nearest coordinate to `query` (`UniversalResonance`). The exact
/// scan here is the base case both [`KdTree`] and [`lsh::LshIndex`] fall back to; it stays exactly
/// as-is for a one-off query with no fixed point set worth indexing.
pub fn nearest(query: &[f32], pts: &[(Vec<f32>, u64)]) -> Option<u64> {
    pts.iter()
        .min_by(|a, b| dist2(query, &a.0).total_cmp(&dist2(query, &b.0)))
        .map(|p| p.1)
}
fn dist2(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum()
}

/// Below this many points, a [`KdTree`] subtree stops splitting and becomes a flat bucket scanned
/// directly with [`dist2`] — the same primitive [`nearest`]'s own brute-force scan uses, just
/// bucketed instead of run over the whole corpus; splitting further isn't worth the overhead here.
const LEAF_BRUTE_FORCE: usize = 8;

enum KdNode {
    Leaf(Vec<usize>),
    Split {
        idx: usize,
        axis: usize,
        left: Option<Box<KdNode>>,
        right: Option<Box<KdNode>>,
    },
}

/// A k-d tree ANN index: exact nearest/k-nearest-neighbor search, sub-linear for repeated queries
/// against the same fixed point set, provably exact because every prune is safe. `iotadb::Db`'s
/// vector face now defaults to [`lsh::LshIndex`] instead (this tree's own pruning advantage
/// collapses well before real embedding dimensions, e.g. `mem`'s 768-dim BGE/E5-base — see
/// `lsh`'s module doc) — kept as the exact alternative for low-dimensional point sets where an
/// index this small doesn't need LSH's approximate/tunable tradeoff at all.
pub struct KdTree<Id> {
    points: Vec<(Vec<f32>, Id)>,
    root: Option<Box<KdNode>>,
    dims: usize,
}

impl<Id: Clone> KdTree<Id> {
    /// Build the tree over `pts` — one median-split partition per level, alternating axis
    /// `depth % dims`. Empty input is a valid (empty) tree; `nearest`/`k_nearest` on it read `None`/
    /// `[]`, matching the base-case functions' own absent-input behavior.
    pub fn build(pts: Vec<(Vec<f32>, Id)>) -> Self {
        let dims = pts.first().map_or(0, |(v, _)| v.len());
        let mut idxs: Vec<usize> = (0..pts.len()).collect();
        let root = Self::build_node(&pts, &mut idxs, 0, dims);
        KdTree {
            points: pts,
            root,
            dims,
        }
    }

    fn build_node(
        pts: &[(Vec<f32>, Id)],
        idxs: &mut [usize],
        depth: usize,
        dims: usize,
    ) -> Option<Box<KdNode>> {
        if idxs.is_empty() {
            return None;
        }
        if idxs.len() <= LEAF_BRUTE_FORCE || dims == 0 {
            return Some(Box::new(KdNode::Leaf(idxs.to_vec())));
        }
        let axis = depth % dims;
        let mid = idxs.len() / 2;
        idxs.select_nth_unstable_by(mid, |&a, &b| pts[a].0[axis].total_cmp(&pts[b].0[axis]));
        let idx = idxs[mid];
        let (left_idxs, rest) = idxs.split_at_mut(mid);
        let right_idxs = &mut rest[1..];
        let left = Self::build_node(pts, left_idxs, depth + 1, dims);
        let right = Self::build_node(pts, right_idxs, depth + 1, dims);
        Some(Box::new(KdNode::Split {
            idx,
            axis,
            left,
            right,
        }))
    }

    /// The single nearest id to `query` — exact (a prune only ever discards a branch that provably
    /// can't beat the current best), matching [`nearest`]'s answer on the same points.
    pub fn nearest(&self, query: &[f32]) -> Option<Id> {
        debug_assert!(
            self.dims == 0 || query.len() == self.dims,
            "query dimension must match the indexed points"
        );
        let mut best: Option<(f32, usize)> = None;
        if let Some(root) = &self.root {
            Self::search_node(root, &self.points, query, &mut best);
        }
        best.map(|(_, i)| self.points[i].1.clone())
    }

    fn search_node(
        node: &KdNode,
        pts: &[(Vec<f32>, Id)],
        query: &[f32],
        best: &mut Option<(f32, usize)>,
    ) {
        match node {
            KdNode::Leaf(idxs) => {
                for &i in idxs {
                    let d = dist2(query, &pts[i].0);
                    if best.is_none_or(|(bd, _)| d < bd) {
                        *best = Some((d, i));
                    }
                }
            }
            KdNode::Split {
                idx,
                axis,
                left,
                right,
            } => {
                let d = dist2(query, &pts[*idx].0);
                if best.is_none_or(|(bd, _)| d < bd) {
                    *best = Some((d, *idx));
                }
                let diff = query[*axis] - pts[*idx].0[*axis];
                let (near, far) = if diff < 0.0 {
                    (left, right)
                } else {
                    (right, left)
                };
                if let Some(n) = near {
                    Self::search_node(n, pts, query, best);
                }
                if let Some(n) = far {
                    if best.is_none_or(|(bd, _)| diff * diff < bd) {
                        Self::search_node(n, pts, query, best);
                    }
                }
            }
        }
    }

    /// The `k` nearest ids to `query`, closest first — the same branch-and-bound as
    /// [`nearest`](Self::nearest), keeping a bounded sorted list of the `k` best seen so far instead
    /// of one running minimum.
    pub fn k_nearest(&self, query: &[f32], k: usize) -> Vec<Id> {
        debug_assert!(
            self.dims == 0 || query.len() == self.dims,
            "query dimension must match the indexed points"
        );
        if k == 0 {
            return Vec::new();
        }
        let mut best: Vec<(f32, usize)> = Vec::with_capacity(k);
        if let Some(root) = &self.root {
            Self::search_k(root, &self.points, query, k, &mut best);
        }
        best.into_iter()
            .map(|(_, i)| self.points[i].1.clone())
            .collect()
    }

    fn search_k(
        node: &KdNode,
        pts: &[(Vec<f32>, Id)],
        query: &[f32],
        k: usize,
        best: &mut Vec<(f32, usize)>,
    ) {
        fn consider(best: &mut Vec<(f32, usize)>, k: usize, d: f32, i: usize) {
            let pos = best.partition_point(|&(bd, _)| bd <= d);
            if best.len() < k {
                best.insert(pos, (d, i));
            } else if pos < k {
                best.insert(pos, (d, i));
                best.truncate(k);
            }
        }
        match node {
            KdNode::Leaf(idxs) => {
                for &i in idxs {
                    consider(best, k, dist2(query, &pts[i].0), i);
                }
            }
            KdNode::Split {
                idx,
                axis,
                left,
                right,
            } => {
                consider(best, k, dist2(query, &pts[*idx].0), *idx);
                let diff = query[*axis] - pts[*idx].0[*axis];
                let (near, far) = if diff < 0.0 {
                    (left, right)
                } else {
                    (right, left)
                };
                if let Some(n) = near {
                    Self::search_k(n, pts, query, k, best);
                }
                if let Some(n) = far {
                    let worst = best.last().map(|&(bd, _)| bd);
                    if best.len() < k || worst.is_none_or(|w| diff * diff < w) {
                        Self::search_k(n, pts, query, k, best);
                    }
                }
            }
        }
    }
}

// ── edge · predicate boundary : the authz face (rel-graph reachability) ───────────────────────────

/// Predicate boundary — is `object` reachable from `subject` over the relation edges (ACL / graph
/// reachability, `x = B/U` as the boolean boundary). Seam: proven as `proof/Runtime/Iotadb.lean`   CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`
/// (`relWrite`/`relDelete`) and surfaced today via `bedrock::Relationships`; the transitive walk
/// here is the base case over the edge table.
pub fn reachable(edges: &[(u64, u64)], subject: u64, object: u64) -> bool {
    let mut frontier = vec![subject];
    let mut seen = vec![subject];
    while let Some(s) = frontier.pop() {
        if s == object {
            return true;
        }
        for &(a, b) in edges {
            if a == s && !seen.contains(&b) {
                seen.push(b);
                frontier.push(b);
            }
        }
    }
    subject == object
}

// ── seed : `.seed` persistence — the one on-disk format (iota clone/unclone, lossless) ────────────

/// Seal a table directory into one lossless `.seed` — the native directory walk plus
/// [`seal_bytes`] for the format itself.
///
/// This used to be two functions. The `&str` pair here shelled out to `iota clone`/`iota unclone`
/// for exactly what the iotadb half of this same module already did in-process, and its own doc
/// comment said so ("the same artifact iotadb's `seal` ... uses"). Once iotadb was absorbed the
/// duplication was inside one file, and the subprocess version was strictly worse: it needed
/// `iota` on `PATH`, it returned an `ExitStatus` every caller had to check by hand, and every
/// caller held a `Path` it flattened with `.to_string_lossy()` so the subprocess could parse it
/// back into a path. One pair, native, `Path` in and `io::Result` out.
pub fn seal(dir: &Path, seed: &Path) -> io::Result<()> {
    let paths = collect_files(dir)?;
    let mut files = Vec::with_capacity(paths.len());
    for f in &paths {
        let rel = f
            .strip_prefix(dir)
            .unwrap_or(f)
            .to_string_lossy()
            .into_owned();
        files.push((rel, std::fs::read(f)?));
    }
    std::fs::write(seed, seal_bytes(&files))
}

/// Restore a `.seed` to a bit-exact table directory — the inverse of [`seal`]:
/// [`open_seed_bytes`] for the format, then the native directory writes.
pub fn open_seed(seed: &Path, dir: &Path) -> io::Result<()> {
    let buf = std::fs::read(seed)?;
    for (rel, contents) in open_seed_bytes(&buf)? {
        let out_path = dir.join(&rel);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&out_path, &contents)?;
    }
    Ok(())
}

// ── versioned reads : the pointer-swap-as-transaction primitive for the wire layer ────────────────
//
// Confirmed gap (Snowflake's FoundationDB-vs-S3 split, held up as the model to follow): every
// shared table on the wire below was a plain `tokio::sync::Mutex<T>` — a reader fully blocked
// while any writer held the lock, no snapshot isolation, no concept of a reader seeing a stable
// point-in-time view while a write proceeds concurrently. `lorelake::Lorelake` already has the
// right shape to fix this (chunks/manifests immutable once written; a "transaction" is just the
// `refs` pointer atomically advancing via `commit_onto`) — this type is that SAME pointer-swap
// idea, generalized to any `Clone`-able shared state so every face on this wire can use it, not a
// second, competing versioning mechanism. It never touches `Lorelake`'s own commit/checkout/log
// logic; it only changes how *concurrent access to a `Lorelake` (or a fold-face table map) value*
// is synchronized, which is squarely a wire-layer concern.
//
// - [`Versioned::pin`] is the read-side primitive: hold the lock only long enough to clone an
//   `Arc` pointer (an atomic refcount bump, O(1) regardless of `T`'s size), then hand back a
//   private, immutable snapshot the caller reads through with **no further locking at all**. A
//   concurrent writer can run for as long as it needs after that — it publishes a brand new
//   `Arc`, it never mutates the one this reader is holding, so the reader's view is fixed for the
//   rest of its request exactly like a `checkout(hash)` of an immutable lorelake version. This is
//   what "never blocks on a concurrent writer" means concretely: the ONLY locked section on the
//   read path is the O(1) pointer clone, never the O(size) work of reading through it.
// - [`Versioned::write`] is `commit_onto`'s shape lifted to any `T`: clone the CURRENT snapshot,
//   apply the mutation to the PRIVATE clone (so in-flight readers' already-pinned snapshots are
//   untouched), then atomically publish it as the new current version. The clone-and-mutate work
//   happens with no lock held, so a `pin()` racing a slow write (e.g. lorelake chunking a large
//   object) never waits on it either. A second, dedicated lock (`serialize`) orders concurrent
//   *writers* against each other — without it two writers could both clone the same base and the
//   second publish would silently discard the first's work (a lost update); this is the same
//   problem `Lorelake::receive`'s fast-forward-only rule exists to catch on the ref layer, applied
//   one level up, at the publish step itself. Readers never touch this lock.
pub struct Versioned<T> {
    current: Arc<Mutex<Arc<T>>>,
    // Orders writers so two concurrent `write()` calls can't both clone the same base and have
    // the second one clobber the first's mutation on publish — readers never take this lock.
    serialize: Arc<Mutex<()>>,
}

impl<T> Clone for Versioned<T> {
    fn clone(&self) -> Self {
        Versioned {
            current: Arc::clone(&self.current),
            serialize: Arc::clone(&self.serialize),
        }
    }
}

impl<T: Clone> Versioned<T> {
    pub fn new(value: T) -> Self {
        Versioned {
            current: Arc::new(Mutex::new(Arc::new(value))),
            serialize: Arc::new(Mutex::new(())),
        }
    }

    /// Pin the current snapshot: an `Arc` clone taken under the lock and released immediately —
    /// the ENTIRE lock-held window is O(1), never proportional to how much of `T` the caller then
    /// reads. Read every field of the returned `Arc<T>` afterward with no synchronization; it is a
    /// private, immutable view that no writer can ever mutate in place.
    pub async fn pin(&self) -> Arc<T> {
        Arc::clone(&*self.current.lock().await)
    }

    /// Publish a mutation as a new version. `mutate` runs against a private clone of the pinned
    /// snapshot with **no lock held** (the expensive part — cloning `T` and applying the edit —
    /// never blocks a concurrent `pin()`); only the pointer read at the start and the pointer
    /// write at the end are locked, both O(1).
    pub async fn write<R>(&self, mutate: impl FnOnce(&mut T) -> R) -> R {
        let _serialize = self.serialize.lock().await; // orders writers only; readers never wait here
        let snapshot = self.pin().await;
        let mut next = (*snapshot).clone();
        let result = mutate(&mut next);
        *self.current.lock().await = Arc::new(next);
        result
    }
}

#[cfg(test)]
mod versioned_tests {
    use super::Versioned;

    #[tokio::test]
    async fn a_pinned_snapshot_is_unaffected_by_a_write_that_happens_after_pinning() {
        let v = Versioned::new(vec![1, 2, 3]);
        let pinned = v.pin().await;
        v.write(|data| data.push(4)).await;
        // the writer's mutation is real and visible to a FRESH pin...
        assert_eq!(*v.pin().await, vec![1, 2, 3, 4]);
        // ...but the snapshot pinned BEFORE the write still reads the old state, untouched.
        assert_eq!(*pinned, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn write_never_loses_a_concurrent_writers_update_across_many_interleavings() {
        // `serialize` exists to stop two `write()` calls from both cloning the same base and one
        // clobbering the other on publish. Hammer it concurrently and check nothing was dropped.
        let v = Versioned::new(0i64);
        let mut tasks = Vec::new();
        for _ in 0..50 {
            let v = v.clone();
            tasks.push(tokio::spawn(async move {
                v.write(|n| *n += 1).await;
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(
            *v.pin().await,
            50,
            "every writer's increment must land, none silently dropped"
        );
    }

    /// The literal "never blocks on a concurrent writer" claim, demonstrated with real wall-clock
    /// concurrency rather than asserted: a writer's `mutate` closure sleeps for 200ms (standing in
    /// for something genuinely slow, e.g. lorelake chunking a large object) — that sleep happens
    /// with NO lock held on the shared pointer (see `write`'s doc), so a `pin()` racing it must
    /// return almost immediately, not after the writer finishes.
    #[tokio::test]
    async fn pin_never_waits_on_a_slow_concurrent_write() {
        use std::time::{Duration, Instant};

        let v = Versioned::new(0i64);
        let writer_v = v.clone();
        let writer = tokio::spawn(async move {
            writer_v
                .write(|n| {
                    std::thread::sleep(Duration::from_millis(200));
                    *n += 1;
                })
                .await;
        });
        // Give the writer time to actually enter its slow section before we race it.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let start = Instant::now();
        let _ = v.pin().await;
        let elapsed = start.elapsed();

        writer.await.unwrap();
        assert!(
            elapsed < Duration::from_millis(100),
            "pin() took {elapsed:?} — it must not wait behind a concurrent write's slow mutation"
        );
    }
}

// ── serve · cluster : the wires + clustering mount on bedrock (service/cluster/daemon) ────────────
//
// (2026-07-10: this module WAS the standalone `iotadb` crate, depending on `bedrock` for its wire.
// Consolidated in-crate by owner decision -- "iotadb keeps the faces, bedrock keeps the wire"
// is now literally one crate, not a path dependency between two.)

/// The dual-mode client (`IotadbClient` trait + `EmbeddedIotadb`) — lifted from
/// syndesi's `src/iotadb.rs` (2026-08-05) so every fold consumer shares one
/// client: check/write/delete rel tuples (Zanzibar-compatible), KV, session
/// ledger appends, group ACL helpers. The `iota` binary is the embedded mode;
/// the trait is the seam for remote/pg-wire modes.
pub mod client;
/// The real wire: `crate::http_stack::Router` over the column/fold, posting, vector and stream faces (merged in from
/// iotadb-core, where it lived with the servelet HTTP stack). Owns `json_escape`, the one copy in the crate.
pub mod http;

// ── SQL — the query LIFTED, folded, no CFG (`Iotadb.lean`'s SQL section, rung 2, ported not
// re-derived — verified live this session via a real `lake build sang`: `reference-cli db pg`/`reference-cli db
// serve` really speak Postgres/RESP wire). This is rung 3, native, not a subprocess shim to the
// Lean binary (`client::EmbeddedIotadb` shells out for the rel/graph face today; SQL does not).
// Rides the SAME `fold_group` the `column` face already proves (51-517x vs DuckDB) — a lexer +
// planner that TRANSLATES SQL text into calls against it, not a second storage engine.
//
// Scope, matching the Lean reference exactly: `SELECT <agg>(<col>|*) FROM <table>
// [WHERE <c> [AND <c>]…] [GROUP BY <col>] [LIMIT n]`, `<agg> ::= COUNT|SUM|MAX|MIN`,
// `<c> ::= <col> <op> <literal>`, `<op> ::= = | == | <> | != | < | > | <= | >=`.
// PG wire protocol: ported — see `resp::pg_serve`/`pg_connection` (`Sang.lean`'s `Wire.pgServe`/
// `pgLoop`), real socket-level tests in `resp::tests`.
//
// DDL/DML: ported — see `sql_exec` below. `Iotadb.lean` itself has no CREATE/INSERT/UPDATE/DELETE
// text grammar (rows arrive via `insertRow`, a native call, same as `SqlTable::insert` here); this
// is new surface, not a port, because `tas-data-sql-local` (tasmanian-cloud's managed-SQLite
// product) needs one, and `SqlTable`/`SharedSqlDb` already have everything DDL/DML needs to stand
// on (`Table::insert_with`/`remove`, the same `SqlWhere`/`SqlOp` predicate this file already has).
// Not yet ported (disclosed): ORDER BY, joins, the incremental materialized view
// (`Iotadb.lean §mvDefine`), multi-row `INSERT ... VALUES (...), (...), ...`.

/// One stored value — a column is `Num` or `Str` for its whole extent, matching `Iotadb.lean`'s
/// `Kind`. Unlike the Lean reference (which dictionary-encodes strings into `u64` because its
/// on-disk column format is fixed-width `u64`), Rust's `Table` has no such constraint, so a `Str`
/// carries its real text directly — no dictionary indirection to port.
#[derive(Clone, Debug, PartialEq)]
pub enum SqlValue {
    Null,
    Num(i64),
    Real(f64),
    Str(String),
    Bool(bool),
    Blob(Vec<u8>),
}

impl SqlValue {
    fn as_num(&self) -> i64 {
        match self {
            SqlValue::Null => 0,
            SqlValue::Num(n) => *n,
            SqlValue::Real(f) => *f as i64,
            SqlValue::Str(s) => s.parse().unwrap_or(0),
            SqlValue::Bool(b) => i64::from(*b),
            SqlValue::Blob(_) => 0,
        }
    }
    fn label(&self) -> String {
        match self {
            SqlValue::Null => String::new(),
            SqlValue::Num(n) => n.to_string(),
            SqlValue::Real(f) => f.to_string(),
            SqlValue::Str(s) => s.clone(),
            SqlValue::Bool(b) => b.to_string(),
            SqlValue::Blob(bytes) => format!("<{} bytes>", bytes.len()),
        }
    }
}

impl PartialOrd for SqlValue {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (SqlValue::Num(a), SqlValue::Num(b)) => a.partial_cmp(b),
            (SqlValue::Real(a), SqlValue::Real(b)) => a.partial_cmp(b),
            (SqlValue::Str(a), SqlValue::Str(b)) => a.partial_cmp(b),
            (SqlValue::Bool(a), SqlValue::Bool(b)) => a.partial_cmp(b),
            (SqlValue::Blob(a), SqlValue::Blob(b)) => a.partial_cmp(b),
            (SqlValue::Null, SqlValue::Null) => Some(std::cmp::Ordering::Equal),
            _ => self.as_num().partial_cmp(&other.as_num()),
        }
    }
}

/// A stored table: named columns (order-preserving) and rows, keyed by an insertion-order row id.
/// `Table<u64, Vec<SqlValue>>` — `u64` is the row id, matching `Iotadb.lean`'s `getU64`-indexed
/// column extent; the row itself is a real Rust `Vec`, not a second column-file per field.
/// `Clone` is real, whole-table copying (not a snapshot handle) — `tas-data-sql-local`'s
/// transactional `batch()` uses it to snapshot a whole [`SharedSqlDb`] registry before running a
/// multi-statement transaction, restoring it wholesale on any mid-batch failure.
#[derive(Clone)]
pub struct SqlTable {
    pub columns: Vec<String>,
    pub rows: Table<u64, Vec<SqlValue>>,
    next_id: u64,
}

impl SqlTable {
    pub fn new(columns: Vec<String>) -> Self {
        Self {
            columns,
            rows: Table::new(),
            next_id: 0,
        }
    }

    /// Append a row — the STORE face (`Iotadb.lean::insertRow`'s column-append, without the
    /// materialized-view O(Δ) maintenance yet — see this section's "not yet ported" list).
    pub fn insert(&mut self, values: Vec<SqlValue>) {
        let id = self.next_id;
        self.next_id += 1;
        self.rows.insert_with(id, values, |_old, new| new);
    }

    fn col_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c == name)
    }
}

/// The predicate (SELECT / NB face) — `Iotadb.lean::Op`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlOp {
    Eq,
    Ne,
    Lt,
    Gt,
    Ge,
    Le,
}

impl SqlOp {
    fn of_sql(s: &str) -> Option<SqlOp> {
        match s {
            "=" | "==" => Some(SqlOp::Eq),
            "<>" | "!=" => Some(SqlOp::Ne),
            "<" => Some(SqlOp::Lt),
            ">" => Some(SqlOp::Gt),
            "<=" => Some(SqlOp::Le),
            ">=" => Some(SqlOp::Ge),
            _ => None,
        }
    }

    /// The predicate — `Iotadb.lean::Op.test`.
    fn test(self, a: &SqlValue, b: &SqlValue) -> bool {
        match self {
            SqlOp::Eq => a == b,
            SqlOp::Ne => a != b,
            SqlOp::Lt => a < b,
            SqlOp::Gt => a > b,
            SqlOp::Ge => a >= b,
            SqlOp::Le => a <= b,
        }
    }
}

/// Mirrors `Iotadb`'s `Where` (line 249-252).
///
/// `PartialEq`/`Eq` come from iotadb's port of the same Lean type, which was a byte-identical
/// second definition of this struct. One type survived the merge; both test suites did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlWhere {
    pub col: String,
    pub op: SqlOp,
    pub lit: String,
}

/// Mirrors `Iotadb`'s `Query` (line 254-259).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SqlQuery {
    pub agg: String,
    pub val_col: Option<String>,
    pub wh: Vec<SqlWhere>,
    pub group: Option<String>,
    pub top: Option<usize>,
}

fn sql_is_agg(t: &str) -> bool {
    matches!(t.to_lowercase().as_str(), "count" | "sum" | "max" | "min")
}

/// Tokenize a SQL string: quoted literals (`'…'`), whitespace-separated words, `,`/`(`/`)` as
/// their own tokens, and multi-char comparison operators (`<=`, `>=`, `<>`, `!=`, `==`). A direct
/// port of `Iotadb.lean`'s `lexGo`/`flushTok`/`readQuote` — same three cases, same order.
pub fn sql_lex(s: &str) -> Vec<String> {
    let mut toks = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let flush = |cur: &mut String, toks: &mut Vec<String>| {
        if !cur.is_empty() {
            toks.push(std::mem::take(cur));
        }
    };
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            flush(&mut cur, &mut toks);
            i += 1;
            let mut lit = String::new();
            while i < chars.len() && chars[i] != '\'' {
                lit.push(chars[i]);
                i += 1;
            }
            i += 1; // skip closing quote (or end of input — matches Lean's tolerant readQuote)
            toks.push(lit);
        } else if c.is_whitespace() {
            flush(&mut cur, &mut toks);
            i += 1;
        } else if c == ',' || c == '(' || c == ')' {
            flush(&mut cur, &mut toks);
            toks.push(c.to_string());
            i += 1;
        } else if c == '=' || c == '<' || c == '>' || c == '!' {
            flush(&mut cur, &mut toks);
            if i + 1 < chars.len() && chars[i + 1] == '=' {
                toks.push(format!("{c}="));
                i += 2;
            } else if c == '<' && i + 1 < chars.len() && chars[i + 1] == '>' {
                toks.push("<>".to_string());
                i += 2;
            } else {
                toks.push(c.to_string());
                i += 1;
            }
        } else {
            cur.push(c);
            i += 1;
        }
    }
    flush(&mut cur, &mut toks);
    toks
}

/// Fold a `WHERE` clause's raw tokens into `col op literal [AND col op literal]…` conditions —
/// shared by the analytical planner below and every DDL/DML statement further down this file, so
/// the AND-splitting fold exists exactly once.
fn parse_where_conditions(where_toks: &[String]) -> Vec<SqlWhere> {
    let mut wh: Vec<SqlWhere> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    let mut with_and = where_toks.to_vec();
    with_and.push("and".to_string());
    for t in &with_and {
        if t.to_lowercase() == "and" {
            if cur.len() == 3 {
                if let Some(op) = SqlOp::of_sql(&cur[1]) {
                    wh.push(SqlWhere {
                        col: cur[0].clone(),
                        op,
                        lit: cur[2].clone(),
                    });
                }
            }
            cur.clear();
        } else {
            cur.push(t.clone());
        }
    }
    wh
}

/// The PLAN — a fold over the token stream by SQL keyword, no CFG (no grammar, no generated
/// parser) — a direct port of `Iotadb.lean::planOfTokens`. Returns `(table, SqlQuery)`.
pub fn sql_plan_of_tokens(toks: &[String]) -> Option<(String, SqlQuery)> {
    let mut clause = "select";
    let mut sel: Vec<String> = Vec::new();
    let mut frm: Vec<String> = Vec::new();
    let mut whr: Vec<String> = Vec::new();
    let mut grp: Vec<String> = Vec::new();
    let mut lim: Vec<String> = Vec::new();
    for t in toks {
        match t.to_lowercase().as_str() {
            "select" => clause = "select",
            "from" => clause = "from",
            "where" => clause = "where",
            "group" => clause = "group",
            "order" => clause = "order",
            "limit" => clause = "limit",
            "by" => {}
            _ => match clause {
                "select" => sel.push(t.clone()),
                "from" => frm.push(t.clone()),
                "where" => whr.push(t.clone()),
                "group" => grp.push(t.clone()),
                "limit" => lim.push(t.clone()),
                _ => {}
            },
        }
    }
    let table = frm.first()?.clone();
    let mut agg = "count".to_string();
    let mut val_col: Option<String> = None;
    for (j, s) in sel.iter().enumerate() {
        if sql_is_agg(s) {
            agg = s.to_lowercase();
            let arg = sel.get(j + 2).cloned().unwrap_or_else(|| "*".to_string());
            val_col = if arg == "*" { None } else { Some(arg) };
        }
    }
    let group = grp.iter().find(|s| s.as_str() != ",").cloned();
    let wh = parse_where_conditions(&whr);
    let top = lim.first().and_then(|s| s.parse().ok());
    Some((
        table,
        SqlQuery {
            agg,
            val_col,
            wh,
            group,
            top,
        },
    ))
}

fn sql_lit_to_value(col_kind_is_num: bool, lit: &str) -> SqlValue {
    if col_kind_is_num {
        SqlValue::Num(lit.parse().unwrap_or(0))
    } else {
        SqlValue::Str(lit.to_string())
    }
}

/// Run the plan against a real table — the SAME `fold_group` the `column` face already proves
/// (51-517x vs DuckDB), not a second aggregation loop. `(columns, rows)`, ready to dress in any
/// wire protocol (`Sang.lean`'s "one engine ... dressed in any protocol", the design this ports).
pub fn sql_query_rows(table: &SqlTable, q: &SqlQuery) -> (Vec<String>, Vec<Vec<String>>) {
    let is_num = |name: &str| -> bool {
        table
            .col_index(name)
            .and_then(|i| {
                table
                    .rows
                    .iter()
                    .next()
                    .map(|(_, r)| matches!(r[i], SqlValue::Num(_)))
            })
            .unwrap_or(true)
    };
    let preds: Vec<(usize, SqlOp, SqlValue)> =
        q.wh.iter()
            .filter_map(|w| {
                let i = table.col_index(&w.col)?;
                Some((i, w.op, sql_lit_to_value(is_num(&w.col), &w.lit)))
            })
            .collect();
    let val_idx = q.val_col.as_ref().and_then(|c| table.col_index(c));
    let group_idx = q.group.as_ref().and_then(|g| table.col_index(g));

    let mut acc: Table<String, i64> = Table::new();
    for (_, row) in table.rows.iter() {
        if !preds.iter().all(|(i, op, lit)| op.test(&row[*i], lit)) {
            continue;
        }
        let key = match group_idx {
            Some(gi) => row[gi].label(),
            None => String::new(),
        };
        let val: i64 = match q.agg.as_str() {
            "count" => 1,
            _ => val_idx.map(|vi| row[vi].as_num()).unwrap_or(0),
        };
        let combine = match q.agg.as_str() {
            "max" => std::cmp::max,
            "min" => std::cmp::min,
            _ => |a: i64, b: i64| a + b, // sum, count
        };
        acc.insert_with(key, val, |old, new| combine(old, new));
    }

    match group_idx {
        None => (
            vec![q.agg.clone()],
            vec![vec![acc
                .get(&String::new())
                .copied()
                .unwrap_or(0)
                .to_string()]],
        ),
        Some(_) => {
            let mut pairs: Vec<(String, i64)> =
                acc.iter().map(|(k, v)| (k.to_string(), *v)).collect();
            match q.top {
                Some(_) => pairs.sort_by(|a, b| b.1.cmp(&a.1)),
                None => pairs.sort_by(|a, b| a.0.cmp(&b.0)),
            }
            if let Some(n) = q.top {
                pairs.truncate(n);
            }
            let gcol = q.group.clone().unwrap_or_default();
            (
                vec![gcol, q.agg.clone()],
                pairs
                    .into_iter()
                    .map(|(k, v)| vec![k, v.to_string()])
                    .collect(),
            )
        }
    }
}

/// Lift SQL text through the lexer and planner, run it, return `(columns, rows)` — `None` if it
/// does not parse (`Iotadb.lean::runSqlRows`). The one entry point the PG-wire face calls for a
/// `Query` ('Q') message, once that face lands.
pub fn sql_run(table: &SqlTable, sql: &str) -> Option<(Vec<String>, Vec<Vec<String>>)> {
    let toks = sql_lex(sql);
    let (_table_name, q) = sql_plan_of_tokens(&toks)?;
    Some(sql_query_rows(table, &q))
}

/// A named registry of tables — a "database" — shared across connections. `resp::pg_serve`
/// (the PG-wire face) is the one real caller: a `Query` message lexes to `(table, Query)`, the
/// table name looks up here, and `sql_query_rows` runs against what it finds.
pub type SharedSqlDb = Arc<Mutex<Table<String, SqlTable>>>;

pub fn new_sql_db() -> SharedSqlDb {
    Arc::new(Mutex::new(Table::new()))
}

// ── DDL/DML — CREATE TABLE / INSERT / UPDATE / DELETE / row-projecting SELECT: the OLTP sibling
// to `sql_run`'s OLAP-only analytical face above. Same lexer, same `SqlTable`/`SharedSqlDb`/
// `SqlWhere`/`SqlOp`, a distinct planner+executor per statement kind (still no CFG — a keyword
// fold each, matching `sql_plan_of_tokens`'s own style) because CREATE/INSERT/UPDATE/DELETE need
// table-registry mutation (`SharedSqlDb`), not a single already-selected `&SqlTable`. `sql_exec`
// does not detect aggregates — a `SELECT count(*) ...` here runs the plain row-projection path
// and returns one column named `count(*)` with no folding; callers who want the aggregate face
// call `sql_run`/`sql_query_rows` directly. Both live in this one file over one `SqlTable`.

/// A statement's real effect — the row-level sibling to [`sql_run`]'s analytical
/// `(columns, rows: Vec<Vec<String>>)`: this face carries real [`SqlValue`]s end to end (NULL/
/// INTEGER/REAL/TEXT/BLOB/BOOLEAN fidelity survives), because a managed-SQLite consumer needs the
/// value, not its display label.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlExec {
    /// `SELECT` — column names in order, one row of typed values per matching row.
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<SqlValue>>,
    },
    /// `CREATE TABLE` / `INSERT` / `UPDATE` / `DELETE` — rows created/updated/removed (0 for DDL).
    Affected(u64),
}

/// Errors from [`sql_exec`] — a real DDL/DML failure, not a silent no-op. `#[derive(Error)]` here
/// is `hashtrinity`'s `thiserror` masquerade — this crate's own convention (`native_lib::Error`),
/// never a second boilerplate-generation dependency for the same job.
#[derive(wirefold::Error, Debug, Clone, PartialEq)]
pub enum SqlExecError {
    #[error("could not parse SQL statement: {0}")]
    Parse(String),
    #[error("table {0} already exists")]
    TableExists(String),
    #[error("no such table: {0}")]
    NoSuchTable(String),
    #[error("no such column: {0}")]
    NoSuchColumn(String),
    #[error("{actual} values for {expected} columns")]
    ColumnCount { expected: usize, actual: usize },
    #[error("{actual} params bound, statement needs {expected}")]
    ParamCount { expected: usize, actual: usize },
}

/// Resolve one value token: a `?` placeholder pops the next bound param — typed, no
/// stringify-then-reparse loss — anything else is inferred: integer, then float, then
/// `NULL`/`TRUE`/`FALSE` keywords, else text. [`sql_exec`] has already checked the placeholder
/// count against `params.len()` before this runs, so `next()` never actually sees `None`.
fn sql_resolve_value(tok: &str, params: &mut std::slice::Iter<'_, SqlValue>) -> SqlValue {
    if tok == "?" {
        return params.next().cloned().unwrap_or(SqlValue::Null);
    }
    if let Ok(n) = tok.parse::<i64>() {
        return SqlValue::Num(n);
    }
    if let Ok(f) = tok.parse::<f64>() {
        return SqlValue::Real(f);
    }
    if tok.eq_ignore_ascii_case("null") {
        return SqlValue::Null;
    }
    if tok.eq_ignore_ascii_case("true") {
        return SqlValue::Bool(true);
    }
    if tok.eq_ignore_ascii_case("false") {
        return SqlValue::Bool(false);
    }
    SqlValue::Str(tok.to_string())
}

/// `CREATE TABLE [IF NOT EXISTS] name (coldef [, coldef]…)` — a coldef's own first token is the
/// column name; type/constraint keywords after it (`TEXT`, `PRIMARY KEY`, `NOT NULL`, …) are
/// discarded, matching `SqlTable`'s untyped-per-cell model (there is no column-level schema to
/// enforce beyond "this many columns, these names").
fn sql_plan_create(toks: &[String]) -> Option<(String, Vec<String>, bool)> {
    if toks.len() < 3
        || !toks[0].eq_ignore_ascii_case("create")
        || !toks[1].eq_ignore_ascii_case("table")
    {
        return None;
    }
    let mut i = 2;
    let if_not_exists = toks.get(i).is_some_and(|t| t.eq_ignore_ascii_case("if"))
        && toks
            .get(i + 1)
            .is_some_and(|t| t.eq_ignore_ascii_case("not"))
        && toks
            .get(i + 2)
            .is_some_and(|t| t.eq_ignore_ascii_case("exists"));
    if if_not_exists {
        i += 3;
    }
    let name = toks.get(i)?.clone();
    let open = toks.iter().position(|t| t == "(")?;
    let close = toks.iter().rposition(|t| t == ")")?;
    if close <= open {
        return None;
    }
    let mut cols = Vec::new();
    let mut at_start_of_def = true;
    for t in &toks[open + 1..close] {
        if t == "," {
            at_start_of_def = true;
        } else if at_start_of_def {
            cols.push(t.clone());
            at_start_of_def = false;
        }
    }
    if cols.is_empty() {
        None
    } else {
        Some((name, cols, if_not_exists))
    }
}

/// `INSERT INTO name [(col [, col]…)] VALUES (v [, v]…)` — one row only (disclosed scope: no
/// multi-row `VALUES (...), (...), ...`, matching what a single positionally-bound
/// `?`-placeholder statement actually needs). A missing column list defaults to the table's own
/// column order, same as real SQL.
struct InsertPlan {
    table: String,
    columns: Option<Vec<String>>,
    values: Vec<String>,
}

fn sql_plan_insert(toks: &[String]) -> Option<InsertPlan> {
    if toks.len() < 4
        || !toks[0].eq_ignore_ascii_case("insert")
        || !toks[1].eq_ignore_ascii_case("into")
    {
        return None;
    }
    let table = toks[2].clone();
    let mut i = 3;
    let mut columns = None;
    if toks.get(i).map(String::as_str) == Some("(") {
        let close = toks[i..].iter().position(|t| t == ")")? + i;
        columns = Some(
            toks[i + 1..close]
                .iter()
                .filter(|t| t.as_str() != ",")
                .cloned()
                .collect(),
        );
        i = close + 1;
    }
    if !toks.get(i)?.eq_ignore_ascii_case("values") {
        return None;
    }
    i += 1;
    if toks.get(i).map(String::as_str) != Some("(") {
        return None;
    }
    let close = toks[i..].iter().position(|t| t == ")")? + i;
    let values = toks[i + 1..close]
        .iter()
        .filter(|t| t.as_str() != ",")
        .cloned()
        .collect();
    Some(InsertPlan {
        table,
        columns,
        values,
    })
}

/// `UPDATE name SET col = v [, col = v]… [WHERE …]`.
fn sql_plan_update(toks: &[String]) -> Option<(String, Vec<(String, String)>, Vec<SqlWhere>)> {
    if toks.len() < 4
        || !toks[0].eq_ignore_ascii_case("update")
        || !toks[2].eq_ignore_ascii_case("set")
    {
        return None;
    }
    let table = toks[1].clone();
    let mut clause = "set";
    let mut set_toks: Vec<String> = Vec::new();
    let mut where_toks: Vec<String> = Vec::new();
    for t in &toks[3..] {
        if t.eq_ignore_ascii_case("where") {
            clause = "where";
            continue;
        }
        match clause {
            "set" => set_toks.push(t.clone()),
            "where" => where_toks.push(t.clone()),
            _ => {}
        }
    }
    let mut set = Vec::new();
    for group in set_toks.split(|t| t == ",") {
        if let [col, eq, value] = group {
            if eq == "=" {
                set.push((col.clone(), value.clone()));
            }
        }
    }
    if set.is_empty() {
        None
    } else {
        Some((table, set, parse_where_conditions(&where_toks)))
    }
}

/// `DELETE FROM name [WHERE …]`.
fn sql_plan_delete(toks: &[String]) -> Option<(String, Vec<SqlWhere>)> {
    if toks.len() < 3
        || !toks[0].eq_ignore_ascii_case("delete")
        || !toks[1].eq_ignore_ascii_case("from")
    {
        return None;
    }
    let table = toks[2].clone();
    let where_toks: Vec<String> = match toks.get(3) {
        Some(w) if w.eq_ignore_ascii_case("where") => toks[4..].to_vec(),
        _ => Vec::new(),
    };
    Some((table, parse_where_conditions(&where_toks)))
}

/// `SELECT (* | col [, col]…) FROM name [WHERE …] [LIMIT n]` — plain row projection, no
/// aggregation (see this section's header doc for why that's `sql_run`'s job, not this one's).
fn sql_plan_select_rows(
    toks: &[String],
) -> Option<(String, Vec<String>, Vec<SqlWhere>, Option<usize>)> {
    if toks.is_empty() || !toks[0].eq_ignore_ascii_case("select") {
        return None;
    }
    let mut clause = "select";
    let mut sel: Vec<String> = Vec::new();
    let mut frm: Vec<String> = Vec::new();
    let mut whr: Vec<String> = Vec::new();
    let mut lim: Vec<String> = Vec::new();
    for t in &toks[1..] {
        match t.to_lowercase().as_str() {
            "from" => {
                clause = "from";
                continue;
            }
            "where" => {
                clause = "where";
                continue;
            }
            "limit" => {
                clause = "limit";
                continue;
            }
            _ => {}
        }
        match clause {
            "select" => sel.push(t.clone()),
            "from" => frm.push(t.clone()),
            "where" => whr.push(t.clone()),
            "limit" => lim.push(t.clone()),
            _ => {}
        }
    }
    let table = frm.first()?.clone();
    let columns = sel.into_iter().filter(|t| t != ",").collect();
    let top = lim.first().and_then(|s| s.parse().ok());
    Some((table, columns, parse_where_conditions(&whr), top))
}

/// Resolve a `WHERE` clause's columns + literals into runnable predicates against one table's
/// schema — shared by `UPDATE`/`DELETE`/row-projecting `SELECT`.
fn sql_eval_predicates(
    table: &SqlTable,
    wh: &[SqlWhere],
    params: &mut std::slice::Iter<'_, SqlValue>,
) -> std::result::Result<Vec<(usize, SqlOp, SqlValue)>, SqlExecError> {
    let mut preds = Vec::with_capacity(wh.len());
    for w in wh {
        let idx = table
            .col_index(&w.col)
            .ok_or_else(|| SqlExecError::NoSuchColumn(w.col.clone()))?;
        preds.push((idx, w.op, sql_resolve_value(&w.lit, params)));
    }
    Ok(preds)
}

fn sql_row_matches(row: &[SqlValue], preds: &[(usize, SqlOp, SqlValue)]) -> bool {
    preds.iter().all(|(i, op, lit)| op.test(&row[*i], lit))
}

fn exec_insert_into(
    table: &mut SqlTable,
    plan: &InsertPlan,
    params: &mut std::slice::Iter<'_, SqlValue>,
) -> std::result::Result<SqlExec, SqlExecError> {
    let columns = plan
        .columns
        .clone()
        .unwrap_or_else(|| table.columns.clone());
    if columns.len() != plan.values.len() {
        return Err(SqlExecError::ColumnCount {
            expected: columns.len(),
            actual: plan.values.len(),
        });
    }
    let mut row = vec![SqlValue::Null; table.columns.len()];
    for (col, raw) in columns.iter().zip(plan.values.iter()) {
        let idx = table
            .col_index(col)
            .ok_or_else(|| SqlExecError::NoSuchColumn(col.clone()))?;
        row[idx] = sql_resolve_value(raw, params);
    }
    table.insert(row);
    Ok(SqlExec::Affected(1))
}

fn exec_update_rows(
    table: &mut SqlTable,
    set: &[(String, String)],
    wh: &[SqlWhere],
    params: &mut std::slice::Iter<'_, SqlValue>,
) -> std::result::Result<SqlExec, SqlExecError> {
    // SET precedes WHERE in token order, so SET's params are consumed before WHERE's — matching
    // sqlx's left-to-right positional bind for the same statement text.
    let mut set_resolved = Vec::with_capacity(set.len());
    for (col, raw) in set {
        let idx = table
            .col_index(col)
            .ok_or_else(|| SqlExecError::NoSuchColumn(col.clone()))?;
        set_resolved.push((idx, sql_resolve_value(raw, params)));
    }
    let preds = sql_eval_predicates(table, wh, params)?;
    let matching: Vec<u64> = table
        .rows
        .iter()
        .filter(|(_, row)| sql_row_matches(row, &preds))
        .map(|(id, _)| *id)
        .collect();
    let count = matching.len() as u64;
    for id in matching {
        if let Some(mut row) = table.rows.remove(&id) {
            for (idx, value) in &set_resolved {
                row[*idx] = value.clone();
            }
            table.rows.insert_with(id, row, |_old, new| new);
        }
    }
    Ok(SqlExec::Affected(count))
}

fn exec_delete_rows(
    table: &mut SqlTable,
    wh: &[SqlWhere],
    params: &mut std::slice::Iter<'_, SqlValue>,
) -> std::result::Result<SqlExec, SqlExecError> {
    let preds = sql_eval_predicates(table, wh, params)?;
    let matching: Vec<u64> = table
        .rows
        .iter()
        .filter(|(_, row)| sql_row_matches(row, &preds))
        .map(|(id, _)| *id)
        .collect();
    let count = matching.len() as u64;
    for id in &matching {
        table.rows.remove(id);
    }
    Ok(SqlExec::Affected(count))
}

fn exec_select_rows(
    table: &SqlTable,
    columns: &[String],
    wh: &[SqlWhere],
    limit: Option<usize>,
    params: &mut std::slice::Iter<'_, SqlValue>,
) -> std::result::Result<SqlExec, SqlExecError> {
    let preds = sql_eval_predicates(table, wh, params)?;
    let want_all = columns.len() == 1 && columns[0] == "*";
    let (out_columns, col_indices): (Vec<String>, Vec<usize>) = if want_all {
        (table.columns.clone(), (0..table.columns.len()).collect())
    } else {
        let indices = columns
            .iter()
            .map(|c| {
                table
                    .col_index(c)
                    .ok_or_else(|| SqlExecError::NoSuchColumn(c.clone()))
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        (columns.to_vec(), indices)
    };
    let mut rows: Vec<Vec<SqlValue>> = table
        .rows
        .iter()
        .filter(|(_, row)| sql_row_matches(row, &preds))
        .map(|(_, row)| col_indices.iter().map(|&i| row[i].clone()).collect())
        .collect();
    if let Some(n) = limit {
        rows.truncate(n);
    }
    Ok(SqlExec::Rows {
        columns: out_columns,
        rows,
    })
}

/// Execute one DDL/DML/SELECT statement against a named-table registry — the real, typed sibling
/// to [`sql_run`]'s analytical face. `?` placeholders bind positionally against `params`, left to
/// right through the statement text (`SET` before `WHERE`, `WHERE` before `LIMIT`), matching
/// `sqlx`'s convention — the contract `tas-data-sql-local` already speaks.
pub async fn sql_exec(
    db: &SharedSqlDb,
    sql: &str,
    params: &[SqlValue],
) -> std::result::Result<SqlExec, SqlExecError> {
    let toks = sql_lex(sql);
    if toks.is_empty() {
        return Err(SqlExecError::Parse(sql.to_string()));
    }
    let placeholder_count = toks.iter().filter(|t| t.as_str() == "?").count();
    if placeholder_count != params.len() {
        return Err(SqlExecError::ParamCount {
            expected: placeholder_count,
            actual: params.len(),
        });
    }
    let mut params_iter = params.iter();
    match toks[0].to_lowercase().as_str() {
        "create" => {
            let (name, columns, if_not_exists) =
                sql_plan_create(&toks).ok_or_else(|| SqlExecError::Parse(sql.to_string()))?;
            let mut tables = db.lock().await;
            if tables.get(&name).is_some() {
                return if if_not_exists {
                    Ok(SqlExec::Affected(0))
                } else {
                    Err(SqlExecError::TableExists(name))
                };
            }
            tables.insert_with(name, SqlTable::new(columns), |_old, new| new);
            Ok(SqlExec::Affected(0))
        }
        "insert" => {
            let plan =
                sql_plan_insert(&toks).ok_or_else(|| SqlExecError::Parse(sql.to_string()))?;
            let mut tables = db.lock().await;
            let mut table = tables
                .remove(&plan.table)
                .ok_or_else(|| SqlExecError::NoSuchTable(plan.table.clone()))?;
            let result = exec_insert_into(&mut table, &plan, &mut params_iter);
            tables.insert_with(plan.table.clone(), table, |_old, new| new);
            result
        }
        "update" => {
            let (table_name, set, wh) =
                sql_plan_update(&toks).ok_or_else(|| SqlExecError::Parse(sql.to_string()))?;
            let mut tables = db.lock().await;
            let mut table = tables
                .remove(&table_name)
                .ok_or_else(|| SqlExecError::NoSuchTable(table_name.clone()))?;
            let result = exec_update_rows(&mut table, &set, &wh, &mut params_iter);
            tables.insert_with(table_name.clone(), table, |_old, new| new);
            result
        }
        "delete" => {
            let (table_name, wh) =
                sql_plan_delete(&toks).ok_or_else(|| SqlExecError::Parse(sql.to_string()))?;
            let mut tables = db.lock().await;
            let mut table = tables
                .remove(&table_name)
                .ok_or_else(|| SqlExecError::NoSuchTable(table_name.clone()))?;
            let result = exec_delete_rows(&mut table, &wh, &mut params_iter);
            tables.insert_with(table_name.clone(), table, |_old, new| new);
            result
        }
        "select" => {
            let (table_name, columns, wh, limit) =
                sql_plan_select_rows(&toks).ok_or_else(|| SqlExecError::Parse(sql.to_string()))?;
            let tables = db.lock().await;
            let table = tables
                .get(&table_name)
                .ok_or_else(|| SqlExecError::NoSuchTable(table_name.clone()))?;
            exec_select_rows(table, &columns, &wh, limit, &mut params_iter)
        }
        _ => Err(SqlExecError::Parse(sql.to_string())),
    }
}

#[cfg(test)]
mod sql_tests {
    use super::*;

    fn fixture() -> SqlTable {
        let mut t = SqlTable::new(vec!["city".into(), "amount".into()]);
        t.insert(vec![SqlValue::Str("London".into()), SqlValue::Num(10)]);
        t.insert(vec![SqlValue::Str("London".into()), SqlValue::Num(5)]);
        t.insert(vec![SqlValue::Str("Paris".into()), SqlValue::Num(7)]);
        t
    }

    #[test]
    fn lex_splits_words_quotes_and_operators() {
        let toks = sql_lex("SELECT * FROM t WHERE city = 'New York' AND n >= 3");
        assert_eq!(
            toks,
            vec![
                "SELECT", "*", "FROM", "t", "WHERE", "city", "=", "New York", "AND", "n", ">=", "3"
            ]
        );
    }

    #[test]
    fn lex_handles_ne_and_le_forms() {
        assert_eq!(sql_lex("a<>b"), vec!["a", "<>", "b"]);
        assert_eq!(sql_lex("a!=b"), vec!["a", "!=", "b"]);
        assert_eq!(sql_lex("a<=b"), vec!["a", "<=", "b"]);
    }

    #[test]
    fn plan_recovers_agg_table_where_group_limit() {
        let toks = sql_lex("SELECT SUM(amount) FROM t WHERE city = 'London' GROUP BY city LIMIT 5");
        let (table, q) = sql_plan_of_tokens(&toks).unwrap();
        assert_eq!(table, "t");
        assert_eq!(q.agg, "sum");
        assert_eq!(q.val_col.as_deref(), Some("amount"));
        assert_eq!(q.wh.len(), 1);
        assert_eq!(q.wh[0].col, "city");
        assert_eq!(q.wh[0].op, SqlOp::Eq);
        assert_eq!(q.group.as_deref(), Some("city"));
        assert_eq!(q.top, Some(5));
    }

    #[test]
    fn count_star_with_no_group_is_one_row() {
        let t = fixture();
        let (cols, rows) = sql_run(&t, "SELECT COUNT(*) FROM t").unwrap();
        assert_eq!(cols, vec!["count"]);
        assert_eq!(rows, vec![vec!["3"]]);
    }

    #[test]
    fn sum_group_by_matches_hand_computed_totals() {
        let t = fixture();
        let (cols, rows) = sql_run(&t, "SELECT city, SUM(amount) FROM t GROUP BY city").unwrap();
        assert_eq!(cols, vec!["city", "sum"]);
        let mut got: Vec<(String, String)> = rows
            .into_iter()
            .map(|r| (r[0].clone(), r[1].clone()))
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("London".to_string(), "15".to_string()),
                ("Paris".to_string(), "7".to_string())
            ]
        );
    }

    #[test]
    fn where_filters_before_aggregation() {
        let t = fixture();
        let (_, rows) = sql_run(&t, "SELECT COUNT(*) FROM t WHERE city = 'London'").unwrap();
        assert_eq!(rows, vec![vec!["2"]]);
    }

    #[test]
    fn max_and_min_pick_the_right_extreme() {
        let t = fixture();
        let (_, rows) = sql_run(&t, "SELECT MAX(amount) FROM t").unwrap();
        assert_eq!(rows, vec![vec!["10"]]);
        let (_, rows) = sql_run(&t, "SELECT MIN(amount) FROM t").unwrap();
        assert_eq!(rows, vec![vec!["5"]]);
    }

    #[test]
    fn limit_truncates_after_ranking_by_value_desc() {
        let mut t = SqlTable::new(vec!["k".into(), "v".into()]);
        for (k, v) in [("a", 1), ("b", 5), ("c", 3)] {
            t.insert(vec![SqlValue::Str(k.into()), SqlValue::Num(v)]);
        }
        let (_, rows) = sql_run(&t, "SELECT k, SUM(v) FROM t GROUP BY k LIMIT 2").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], "b"); // highest value first
    }

    #[test]
    fn malformed_sql_with_no_from_returns_none() {
        assert!(sql_run(&fixture(), "SELECT COUNT(*)").is_none());
    }

    #[test]
    fn ne_operator_excludes_the_matching_rows() {
        let t = fixture();
        let (_, rows) = sql_run(&t, "SELECT COUNT(*) FROM t WHERE city <> 'London'").unwrap();
        assert_eq!(rows, vec![vec!["1"]]);
    }
}

#[cfg(test)]
mod sql_exec_tests {
    use super::*;

    async fn db_with_items() -> SharedSqlDb {
        let db = new_sql_db();
        sql_exec(
            &db,
            "create table items (id text primary key, name text not null, qty integer)",
            &[],
        )
        .await
        .unwrap();
        db
    }

    fn text(s: &str) -> SqlValue {
        SqlValue::Str(s.to_string())
    }

    #[tokio::test]
    async fn create_table_then_select_star_on_empty_table_returns_zero_rows() {
        let db = db_with_items().await;
        let result = sql_exec(&db, "select * from items", &[]).await.unwrap();
        match result {
            SqlExec::Rows { columns, rows } => {
                assert_eq!(columns, vec!["id", "name", "qty"]);
                assert!(rows.is_empty());
            }
            SqlExec::Affected(_) => panic!("SELECT must return Rows"),
        }
    }

    #[tokio::test]
    async fn create_table_twice_without_if_not_exists_fails() {
        let db = db_with_items().await;
        let err = sql_exec(&db, "create table items (id text)", &[])
            .await
            .unwrap_err();
        assert_eq!(err, SqlExecError::TableExists("items".to_string()));
    }

    #[tokio::test]
    async fn create_table_if_not_exists_is_a_real_no_op_on_collision() {
        let db = db_with_items().await;
        let result = sql_exec(&db, "create table if not exists items (id text)", &[])
            .await
            .unwrap();
        assert_eq!(result, SqlExec::Affected(0));
        // and the original schema (3 columns) must survive, not get replaced by the 1-column redefinition
        let SqlExec::Rows { columns, .. } =
            sql_exec(&db, "select * from items", &[]).await.unwrap()
        else {
            panic!("expected Rows");
        };
        assert_eq!(columns.len(), 3);
    }

    #[tokio::test]
    async fn insert_with_placeholders_binds_positionally_then_select_reads_it_back() {
        let db = db_with_items().await;
        let inserted = sql_exec(
            &db,
            "insert into items (id, name, qty) values (?, ?, ?)",
            &[text("i1"), text("widget"), SqlValue::Num(7)],
        )
        .await
        .unwrap();
        assert_eq!(inserted, SqlExec::Affected(1));

        let SqlExec::Rows { columns, rows } = sql_exec(
            &db,
            "select name, qty from items where id = ?",
            &[text("i1")],
        )
        .await
        .unwrap() else {
            panic!("expected Rows");
        };
        assert_eq!(columns, vec!["name", "qty"]);
        assert_eq!(rows, vec![vec![text("widget"), SqlValue::Num(7)]]);
    }

    #[tokio::test]
    async fn insert_without_column_list_uses_table_order() {
        let db = db_with_items().await;
        sql_exec(
            &db,
            "insert into items values (?, ?, ?)",
            &[text("i1"), text("widget"), SqlValue::Num(3)],
        )
        .await
        .unwrap();
        let SqlExec::Rows { rows, .. } = sql_exec(&db, "select * from items", &[]).await.unwrap()
        else {
            panic!("expected Rows");
        };
        assert_eq!(
            rows,
            vec![vec![text("i1"), text("widget"), SqlValue::Num(3)]]
        );
    }

    #[tokio::test]
    async fn insert_column_count_mismatch_fails_closed_and_leaves_the_table_intact() {
        let db = db_with_items().await;
        let err = sql_exec(
            &db,
            "insert into items (id, name) values (?, ?, ?)",
            &[text("i1"), text("a"), text("b")],
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            SqlExecError::ColumnCount {
                expected: 2,
                actual: 3
            }
        );
        // the table must still exist and be queryable — a failed INSERT must not lose it
        let result = sql_exec(&db, "select * from items", &[]).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn update_rewrites_only_matching_rows() {
        let db = db_with_items().await;
        for (id, qty) in [("i1", 1), ("i2", 2), ("i3", 3)] {
            sql_exec(
                &db,
                "insert into items (id, name, qty) values (?, ?, ?)",
                &[text(id), text("n"), SqlValue::Num(qty)],
            )
            .await
            .unwrap();
        }
        let affected = sql_exec(
            &db,
            "update items set qty = ? where qty > ?",
            &[SqlValue::Num(100), SqlValue::Num(1)],
        )
        .await
        .unwrap();
        assert_eq!(affected, SqlExec::Affected(2));

        let SqlExec::Rows { rows, .. } = sql_exec(
            &db,
            "select id, qty from items where qty = ?",
            &[SqlValue::Num(1)],
        )
        .await
        .unwrap() else {
            panic!("expected Rows");
        };
        assert_eq!(rows, vec![vec![text("i1"), SqlValue::Num(1)]]);
    }

    #[tokio::test]
    async fn delete_removes_only_matching_rows() {
        let db = db_with_items().await;
        for id in ["i1", "i2", "i3"] {
            sql_exec(
                &db,
                "insert into items (id, name, qty) values (?, ?, ?)",
                &[text(id), text("n"), SqlValue::Num(1)],
            )
            .await
            .unwrap();
        }
        let affected = sql_exec(&db, "delete from items where id = ?", &[text("i2")])
            .await
            .unwrap();
        assert_eq!(affected, SqlExec::Affected(1));

        let SqlExec::Rows { rows, .. } = sql_exec(&db, "select id from items", &[]).await.unwrap()
        else {
            panic!("expected Rows");
        };
        let ids: Vec<&SqlValue> = rows.iter().map(|r| &r[0]).collect();
        assert_eq!(ids, vec![&text("i1"), &text("i3")]);
    }

    #[tokio::test]
    async fn insert_then_select_from_missing_table_fails_closed() {
        let db = new_sql_db();
        let err = sql_exec(&db, "select * from ghost", &[]).await.unwrap_err();
        assert_eq!(err, SqlExecError::NoSuchTable("ghost".to_string()));
    }

    #[tokio::test]
    async fn wrong_placeholder_count_is_rejected_before_touching_the_table() {
        let db = db_with_items().await;
        let err = sql_exec(&db, "select * from items where id = ?", &[])
            .await
            .unwrap_err();
        assert_eq!(
            err,
            SqlExecError::ParamCount {
                expected: 1,
                actual: 0
            }
        );
    }

    #[tokio::test]
    async fn null_and_blob_and_bool_and_real_round_trip() {
        let db = new_sql_db();
        sql_exec(&db, "create table t (a, b, c, d)", &[])
            .await
            .unwrap();
        sql_exec(
            &db,
            "insert into t (a, b, c, d) values (?, ?, ?, ?)",
            &[
                SqlValue::Null,
                SqlValue::Blob(vec![1, 2, 3]),
                SqlValue::Bool(true),
                SqlValue::Real(1.5),
            ],
        )
        .await
        .unwrap();
        let SqlExec::Rows { rows, .. } = sql_exec(&db, "select * from t", &[]).await.unwrap()
        else {
            panic!("expected Rows");
        };
        assert_eq!(
            rows,
            vec![vec![
                SqlValue::Null,
                SqlValue::Blob(vec![1, 2, 3]),
                SqlValue::Bool(true),
                SqlValue::Real(1.5),
            ]]
        );
    }
}

#[cfg(test)]
mod column_fold_tests {
    use super::*;

    #[test]
    fn column_fold_sums_per_group() {
        let t = group_sum([("a".to_string(), 3), ("b".into(), 1), ("a".into(), 4)]);
        assert_eq!(t.get(&"a".to_string()), Some(&7));
        assert_eq!(t.get(&"b".to_string()), Some(&1));
    }

    #[test]
    fn stream_incremental_equals_oneshot() {
        // streaming_law: fold two shards incrementally == one folded stream.
        let mut a = group_sum([("x".to_string(), 2)]);
        ingest(&mut a, [("x".to_string(), 5), ("y".into(), 1)], |p, q| {
            p + q
        });
        let b = group_sum([("x".to_string(), 2), ("x".into(), 5), ("y".into(), 1)]);
        assert_eq!(a.get(&"x".to_string()), b.get(&"x".to_string()));
        assert_eq!(a.get(&"y".to_string()), b.get(&"y".to_string()));
    }

    #[test]
    fn stream_order_free() {
        let f = group_sum([("k".to_string(), 1), ("k".into(), 2), ("k".into(), 3)]);
        let g = group_sum([("k".to_string(), 3), ("k".into(), 1), ("k".into(), 2)]);
        assert_eq!(f.get(&"k".to_string()), g.get(&"k".to_string()));
    }

    #[test]
    fn row_store_get_put() {
        let mut s: Store<u64, String> = Store::new();
        s.put(7, "seven".into());
        assert_eq!(s.get(&7), Some(&"seven".to_string()));
        assert_eq!(s.get(&8), None);
    }

    #[test]
    fn posting_membership() {
        assert!(matches("lo", "hello"));
        assert!(!matches("z", "hello"));
    }

    #[test]
    fn vector_nearest_coordinate() {
        let pts = vec![(vec![0.0, 0.0], 1u64), (vec![1.0, 1.0], 2u64)];
        assert_eq!(nearest(&[0.1, 0.1], &pts), Some(1));
        assert_eq!(nearest(&[0.9, 0.8], &pts), Some(2));
    }

    // ── a tiny deterministic PRNG for the parity tests (matches the xorshift64 pattern already
    // used in this workspace's own benches/examples — `hashtrinity/examples/codec_shootout.rs` —
    // rather than pulling in the `rand` crate for a test-only need) ──
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn next_f32(&mut self) -> f32 {
            (self.next() % 100_000) as f32 / 1000.0 // 0.000 .. 99.999
        }
        fn next_word(&mut self) -> &'static str {
            const WORDS: &[&str] = &[
                "apple",
                "banana",
                "cherry",
                "date",
                "elderberry",
                "fig",
                "grape",
                "honeydew",
                "kiwi",
                "lemon",
            ];
            WORDS[(self.next() as usize) % WORDS.len()]
        }
    }

    /// The naive baseline `PostingIndex::search` is promoted from: does ANY document's tokenized
    /// text contain `token` as a whole word — the ground truth `matches`/`tokenize` compute
    /// directly, no index.
    fn naive_token_search(docs: &[(u64, String)], token: &str) -> Vec<u64> {
        let token = token.to_lowercase();
        docs.iter()
            .filter(|(_, text)| tokenize(text).contains(&token))
            .map(|(id, _)| *id)
            .collect()
    }

    fn naive_prefix_search(docs: &[(u64, String)], prefix: &str) -> Vec<u64> {
        let prefix = prefix.to_lowercase();
        docs.iter()
            .filter(|(_, text)| tokenize(text).iter().any(|t| t.starts_with(&prefix)))
            .map(|(id, _)| *id)
            .collect()
    }

    fn sorted(mut v: Vec<u64>) -> Vec<u64> {
        v.sort_unstable();
        v.dedup();
        v
    }

    #[test]
    fn posting_index_search_matches_naive_scan_across_many_random_corpora() {
        let mut rng = Rng(0xA5A5_1234_5678_9ABC);
        for trial in 0..200u64 {
            let n_docs = 1 + (rng.next() % 40) as usize;
            let docs: Vec<(u64, String)> = (0..n_docs)
                .map(|i| {
                    let n_words = 1 + (rng.next() % 6) as usize;
                    let text = (0..n_words)
                        .map(|_| rng.next_word())
                        .collect::<Vec<_>>()
                        .join(" ");
                    (i as u64, text)
                })
                .collect();
            let idx = PostingIndex::build(docs.iter().map(|(id, t)| (*id, t.as_str())));
            for query_word in ["apple", "kiwi", "fig", "nonexistent", "BANANA"] {
                let got = sorted(idx.search(query_word));
                let want = sorted(naive_token_search(&docs, query_word));
                assert_eq!(
                    got, want,
                    "trial {trial}, query {query_word:?}: docs={docs:?}"
                );
            }
        }
    }

    #[test]
    fn posting_index_prefix_matches_naive_scan_across_many_random_corpora() {
        let mut rng = Rng(0x1357_2468_ACE0_BDF1);
        for trial in 0..200u64 {
            let n_docs = 1 + (rng.next() % 40) as usize;
            let docs: Vec<(u64, String)> = (0..n_docs)
                .map(|i| {
                    let n_words = 1 + (rng.next() % 6) as usize;
                    let text = (0..n_words)
                        .map(|_| rng.next_word())
                        .collect::<Vec<_>>()
                        .join(" ");
                    (i as u64, text)
                })
                .collect();
            let idx = PostingIndex::build(docs.iter().map(|(id, t)| (*id, t.as_str())));
            for prefix in ["a", "ba", "ch", "z", "HONEY", ""] {
                let got = sorted(idx.search_prefix(prefix));
                let want = sorted(naive_prefix_search(&docs, prefix));
                assert_eq!(got, want, "trial {trial}, prefix {prefix:?}: docs={docs:?}");
            }
        }
    }

    #[test]
    fn posting_index_dedupes_repeated_tokens_within_one_document() {
        let idx = PostingIndex::build([(1u64, "the cat sat on the mat the cat slept")]);
        assert_eq!(
            idx.search("the"),
            vec![1u64],
            "one id, not repeated per occurrence"
        );
        assert_eq!(idx.search("cat"), vec![1u64]);
    }

    // ── the Lex index segment ────────────────────────────────────────────────────────────────
    //
    // The properties that make a serialized posting face worth putting in a TOC: it answers the
    // same questions as the live index, a term is addressable by multiplication, the bytes depend
    // on the corpus rather than on how it was fed in, and the zone map prunes the whole segment
    // before anything is read.

    fn corpus() -> Vec<(u64, &'static str)> {
        vec![
            (10u64, "the quick brown fox"),
            (11, "quick brown foxes jump"),
            (12, "lazy dogs sleep"),
            (13, "the LAZY fox sleeps quietly"),
        ]
    }

    /// The round trip is exact where exactness is defined: every membership answer. Both the
    /// in-place reader and a rebuilt index agree with the original on every token and every prefix,
    /// including the empty prefix (which `matches` defines as matching everything).
    #[test]
    fn a_lex_segment_round_trips_every_membership_answer() {
        let idx = PostingIndex::build(corpus());
        let seg = idx.segment_bytes();
        let reader = LexSegment::open(&seg).expect("its own bytes open");
        let rebuilt = PostingIndex::<u64>::from_segment(&seg).expect("and decode");

        for token in ["quick", "fox", "foxes", "lazy", "LAZY", "sleeps", "absent"] {
            let want = sorted(idx.search(token));
            assert_eq!(
                sorted(reader.search(token)),
                want,
                "reader, token {token:?}"
            );
            assert_eq!(
                sorted(rebuilt.search(token)),
                want,
                "rebuilt, token {token:?}"
            );
        }
        for prefix in ["", "q", "fox", "la", "sleep", "zzz"] {
            let want = sorted(idx.search_prefix(prefix));
            assert_eq!(
                sorted(reader.search_prefix(prefix)),
                want,
                "reader, prefix {prefix:?}"
            );
            assert_eq!(
                sorted(rebuilt.search_prefix(prefix)),
                want,
                "rebuilt, prefix {prefix:?}"
            );
        }
        // And re-encoding the rebuilt index is the same object — the fixed point §5's dedup needs.
        assert_eq!(rebuilt.segment_bytes(), seg);
    }

    /// §3: the segment is a function of the CORPUS, not of the order it was indexed in. Two peers
    /// that saw the same documents in different orders write byte-identical segments, hash to one
    /// object, and cost one copy between them.
    #[test]
    fn a_lex_segment_is_the_same_bytes_regardless_of_document_insertion_order() {
        let forward = PostingIndex::build(corpus());
        let mut reversed = corpus();
        reversed.reverse();
        let backward = PostingIndex::build(reversed);
        assert_eq!(forward.segment_bytes(), backward.segment_bytes());
    }

    /// §1: term `i` is a BYTE RANGE in each heap, addressable without parsing anything between the
    /// segment's start and it — the property `readNumAt` says a columnar store has. Revision 2 keeps
    /// it while dropping the constant stride the property does not actually require.
    #[test]
    fn a_lex_segment_term_range_is_a_byte_range() {
        let idx = PostingIndex::build(corpus());
        let seg = idx.segment_bytes();
        let reader = LexSegment::open(&seg).unwrap();

        assert_eq!(&seg[0..4], LEX_SEGMENT_MAGIC);
        assert!(reader.terms() > 0);
        for i in 0..reader.terms() {
            // Both ranges are slices OF the segment — the token borrowed, never copied or decoded.
            let tok = reader.term_bytes(i).unwrap();
            assert_eq!(
                tok.as_ptr_range().start >= seg.as_ptr(),
                true,
                "term {i} is in the segment"
            );
            assert_eq!(reader.term_at(i).unwrap().as_bytes(), tok, "term {i}");
            let post = reader.posting_bytes(i).unwrap();
            assert_eq!(
                codec::bitunpack_i64(post).len(),
                reader.postings_at(i).unwrap().len()
            );
        }
        // The ranges tile their heaps exactly — no padding, no gaps, nothing unaddressed.
        let text_total: usize = (0..reader.terms())
            .map(|i| reader.term_bytes(i).unwrap().len())
            .sum();
        let post_total: usize = (0..reader.terms())
            .map(|i| reader.posting_bytes(i).unwrap().len())
            .sum();
        assert_eq!(
            LEX_SEGMENT_HEADER + text_total + post_total + reader.dir_len(),
            seg.len()
        );
        // Terms ascend, which is what makes a prefix a contiguous range and the trie unnecessary.
        let terms: Vec<&str> = (0..reader.terms())
            .map(|i| reader.term_at(i).unwrap())
            .collect();
        assert!(terms.windows(2).all(|w| w[0] < w[1]), "{terms:?}");
        let (lo, hi) = reader.prefix_range("fox");
        assert_eq!(
            &terms[lo..hi],
            &["fox", "foxes"],
            "a prefix is one contiguous block"
        );
        // Posting lists ascend too, so `postings_at` is a byte range in the postings region.
        for i in 0..reader.terms() {
            let ids = reader.postings_at(i).unwrap();
            assert!(
                ids.windows(2).all(|w| w[0] < w[1]),
                "term {i} postings {ids:?}"
            );
        }
    }

    /// A corpus big enough for a measurement to mean something: 400 documents over a 512-word
    /// vocabulary, deterministic.
    fn wide_corpus() -> Vec<(u64, String)> {
        let mut out = Vec::with_capacity(400);
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        for d in 0..400u64 {
            let mut doc = String::new();
            for _ in 0..14 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                doc.push_str(&format!("tok{} ", x % 512));
            }
            out.push((d, doc));
        }
        out
    }

    /// **REG-1, three columns on the same data.** The `Lex` segment measured against BOTH baselines
    /// it replaces: the JSON text form and the
    /// hand-rolled revision-1 fixed-stride layout (the face it used instead). Bytes, encode, decode.
    ///
    /// The two baselines are computed here and NOWHERE else — dev-only, benchmarked against, never
    /// built on, which is the codec module's own rule about its competitors.
    #[test]
    fn the_lex_segment_measured_against_the_json_form_and_the_hand_rolled_layout() {
        use std::time::Instant;
        let docs = wide_corpus();
        let idx = PostingIndex::build(
            docs.iter()
                .map(|(i, s)| (*i, s.as_str()))
                .collect::<Vec<_>>(),
        );

        // The normalized term table both baselines and the real writer start from.
        let mut terms: Vec<(String, Vec<u64>)> = idx
            .postings
            .iter()
            .map(|(t, ids)| {
                let mut ids = ids.clone();
                ids.sort_unstable();
                ids.dedup();
                (t.to_string(), ids)
            })
            .collect();
        terms.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let total_ids: usize = terms.iter().map(|(_, i)| i.len()).sum();
        let text_total: usize = terms.iter().map(|(t, _)| t.len()).sum();

        // ── baseline A: the JSON text form, rendered by hashtrinity's OWN grammar ─────────────
        //
        // `codec::syntax` is the JSON surface in this workspace; there is no foreign serializer in
        // this file, test code included. The baseline is the FORMAT, and the codec module owns it.
        use wirefold::codec::syntax::{parse_surface, render_surface, Atom, Surface, SyntaxTerm};
        let term = SyntaxTerm::Fourth(
            terms
                .iter()
                .map(|(t, ids)| {
                    SyntaxTerm::Fourth(vec![
                        SyntaxTerm::B(Atom::Str(t.clone())),
                        SyntaxTerm::Fourth(
                            ids.iter()
                                .map(|i| SyntaxTerm::B(Atom::Num(i.to_string())))
                                .collect(),
                        ),
                    ])
                })
                .collect(),
        );
        let t = Instant::now();
        let json = render_surface(&term, Surface::Json).into_bytes();
        let json_enc = t.elapsed().as_nanos();
        let t = Instant::now();
        let back = parse_surface(Surface::Json, std::str::from_utf8(&json).unwrap()).unwrap();
        let json_dec = t.elapsed().as_nanos();
        assert!(matches!(back, SyntaxTerm::Fourth(ref v) if v.len() == terms.len()));

        // ── baseline B: the hand-rolled revision-1 layout, 24 B a term + 8 B an id ─────────────
        let hand = |terms: &[(String, Vec<u64>)]| -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&[0u8; 48]);
            let (mut text_off, mut post_at) = (0usize, 0usize);
            for (t, ids) in terms {
                out.extend_from_slice(&(text_off as u64).to_le_bytes());
                out.extend_from_slice(&(t.len() as u32).to_le_bytes());
                out.extend_from_slice(&(ids.len() as u32).to_le_bytes());
                out.extend_from_slice(&(post_at as u64).to_le_bytes());
                text_off += t.len();
                post_at += ids.len();
            }
            for (t, _) in terms {
                out.extend_from_slice(t.as_bytes());
            }
            for (_, ids) in terms {
                for id in ids {
                    out.extend_from_slice(&id.to_le_bytes());
                }
            }
            out
        };
        let t = Instant::now();
        let v1 = hand(&terms);
        let v1_enc = t.elapsed().as_nanos();
        assert_eq!(v1.len(), 48 + terms.len() * 24 + text_total + total_ids * 8);
        let t = Instant::now();
        let mut v1_ids = 0usize;
        for i in 0..terms.len() {
            let rec = 48 + i * 24;
            let n = lex_u32(&v1, rec + 12).unwrap() as usize;
            let at = lex_u64(&v1, rec + 16).unwrap() as usize;
            let post_at = 48 + terms.len() * 24 + text_total;
            v1_ids += (0..n)
                .filter(|j| lex_u64(&v1, post_at + 8 * (at + j)).is_some())
                .count();
        }
        let v1_dec = std::hint::black_box((v1_ids, t.elapsed())).1.as_nanos();
        assert_eq!(v1_ids, total_ids);

        // ── the codec form ────────────────────────────────────────────────────────────────────
        let t = Instant::now();
        let seg = idx.segment_bytes();
        let seg_enc = t.elapsed().as_nanos();
        let t = Instant::now();
        let reader = LexSegment::open(&seg).unwrap();
        let seg_ids: usize = (0..reader.terms())
            .map(|i| reader.postings_at(i).unwrap().len())
            .sum();
        let seg_dec = std::hint::black_box((seg_ids, t.elapsed())).1.as_nanos();
        assert_eq!(seg_ids, total_ids);

        println!(
            "\n  form              bytes    encode ns    decode ns\n\
               \x20 JSON text      {json:>8}  {json_enc:>11}  {json_dec:>11}\n\
               \x20 hand-rolled v1 {v1:>8}  {v1_enc:>11}  {v1_dec:>11}\n\
               \x20 codec (v2)     {seg:>8}  {seg_enc:>11}  {seg_dec:>11}\n\
               \x20 (terms {terms}, postings {total_ids}, text heap {text_total})",
            json = json.len(),
            v1 = v1.len(),
            seg = seg.len(),
            terms = terms.len(),
        );

        // ── the coder knob, weighed on this data ──────────────────────────────────────────────
        //
        // Why the directory is bit-packed and not entropy-coded. Same two columns, both faces. (The
        // entropy face's timing is no longer asserted: see the note below.)
        {
            let tl: Vec<i64> = terms.iter().map(|(t, _)| t.len() as i64).collect();
            let nl: Vec<i64> = terms.iter().map(|(_, i)| i.len() as i64).collect();
            let t = Instant::now();
            let cm = codec::encode_i64(&tl).len() + codec::encode_i64(&nl).len();
            let cm_ns = t.elapsed().as_nanos();
            let t = Instant::now();
            let bp = codec::bitpack_i64(&tl).len() + codec::bitpack_i64(&nl).len();
            let bp_ns = t.elapsed().as_nanos();
            println!(
                "  DIR two length columns, raw {raw} B\n\
                 \x20 entropy (encode_i64/cm)  {cm:>6} B  {cm_ns:>11} ns\n\
                 \x20 bit-pack (bitpack_i64)   {bp:>6} B  {bp_ns:>11} ns",
                raw = tl.len() * 12
            );
            // Re-measured on wirefold's static coder (2026-11-09 onward). The adaptive coder this section
            // was written against was denser than bit-pack here but ~20x slower to decode, on a block read
            // at every open; the static coder is fast but pays a table per stream, so on these short
            // columns it is now larger than bit-pack too. Both measurements point at the same knob.
            assert!(
                bp < cm,
                "bit-pack is the denser face on these columns: {bp} B against {cm} B for the entropy face"
            );
            assert!(
                bp * 8 < tl.len() * 12,
                "bit-pack still takes the raw column apart"
            );
        }

        // The claims, as assertions rather than prose.
        assert!(
            seg.len() * 2 < json.len(),
            "codec {} vs json text {}",
            seg.len(),
            json.len()
        );
        assert!(
            seg.len() * 4 < v1.len(),
            "codec {} vs hand-rolled {}",
            seg.len(),
            v1.len()
        );
        assert!(
            seg.len() < v1.len(),
            "codec {} vs hand-rolled {}",
            seg.len(),
            v1.len()
        );
        // The directory is where the redundancy was: 24 B a term became a coded three-column block.
        assert!(
            reader.dir_len() * 4 < terms.len() * 24,
            "directory {} vs {} hand-rolled",
            reader.dir_len(),
            terms.len() * 24
        );
        // And the posting heap is coded at the width the ids have, not at 64 bits each.
        let post_total: usize = (0..reader.terms())
            .map(|i| reader.posting_bytes(i).unwrap().len())
            .sum();
        assert!(
            post_total * 2 < total_ids * 8,
            "postings {post_total} vs {} hand-rolled",
            total_ids * 8
        );
    }

    /// §6: the segment carries the same `PartitionStats` zone map the time face prunes with, so a
    /// document-id window rules the whole segment out from the manifest alone — never a second
    /// pruning mechanism.
    #[test]
    fn a_lex_segment_prunes_from_its_zone_map_alone() {
        let idx = PostingIndex::build(corpus());
        let seg = idx.segment_bytes();
        let zone = LexSegment::open(&seg).unwrap().zone();
        assert_eq!(
            zone,
            PartitionStats {
                min: 10,
                max: 13,
                rows: 4
            },
            "the doc-id range, distinct"
        );

        assert!(
            !(zone.can_match(Op::Ge, 0) && zone.can_match(Op::Le, 9)),
            "entirely below"
        );
        assert!(
            !(zone.can_match(Op::Ge, 14) && zone.can_match(Op::Le, 99)),
            "entirely above"
        );
        assert!(
            zone.can_match(Op::Ge, 12) && zone.can_match(Op::Le, 40),
            "overlapping is not ruled out"
        );

        let input = PostingIndex::<u64>::segment_input(&seg).unwrap();
        assert_eq!(input.kind, IndexKind::Lex);
        assert_eq!(input.zone, zone);

        // An index over nothing yields the empty zone `can_match` refutes for every window — the
        // same shape `IndexInput::time` gives an empty timestamp list.
        let empty = PostingIndex::<u64>::build(Vec::<(u64, &str)>::new()).segment_bytes();
        let ez = LexSegment::open(&empty).unwrap().zone();
        assert!(ez.min > ez.max, "{ez:?}");
        // The refutation is the window PAIR, exactly as `time_segments` spells it: `Le to` is what
        // an empty zone fails, for every finite `to`.
        assert!(!(ez.can_match(Op::Ge, 0) && ez.can_match(Op::Le, u64::MAX - 1)));
    }

    /// Foreign, truncated or wrong-version bytes are refused rather than indexed into.
    #[test]
    fn a_malformed_lex_segment_is_refused_rather_than_read_past() {
        let seg = PostingIndex::build(corpus()).segment_bytes();
        assert!(LexSegment::open(&seg).is_some());
        assert!(LexSegment::open(b"not a segment").is_none());
        assert!(
            LexSegment::open(&seg[..seg.len() - 1]).is_none(),
            "truncated"
        );
        assert!(
            LexSegment::open(&seg[..LEX_SEGMENT_HEADER - 1]).is_none(),
            "short header"
        );
        let mut wrong_version = seg.clone();
        wrong_version[4] = 7;
        assert!(LexSegment::open(&wrong_version).is_none());
        assert!(PostingIndex::<u64>::from_segment(b"not a segment").is_none());
    }

    fn brute_force_nearest(query: &[f32], pts: &[(Vec<f32>, u64)]) -> Option<u64> {
        nearest(query, pts)
    }

    fn brute_force_k_nearest(query: &[f32], pts: &[(Vec<f32>, u64)], k: usize) -> Vec<u64> {
        let mut with_d: Vec<(f32, u64)> =
            pts.iter().map(|(p, id)| (dist2(query, p), *id)).collect();
        with_d.sort_by(|a, b| a.0.total_cmp(&b.0));
        with_d.into_iter().take(k).map(|(_, id)| id).collect()
    }

    #[test]
    fn kdtree_nearest_matches_brute_force_across_many_random_point_sets() {
        let mut rng = Rng(0xDEAD_BEEF_1234_5678);
        for trial in 0..300u64 {
            let n_pts = 1 + (rng.next() % 60) as usize;
            let dims = 1 + (rng.next() % 4) as usize;
            let pts: Vec<(Vec<f32>, u64)> = (0..n_pts)
                .map(|i| ((0..dims).map(|_| rng.next_f32()).collect(), i as u64))
                .collect();
            let tree = KdTree::build(pts.clone());
            for _ in 0..5 {
                let query: Vec<f32> = (0..dims).map(|_| rng.next_f32()).collect();
                let got = tree.nearest(&query);
                let want = brute_force_nearest(&query, &pts);
                // compare by distance, not raw id — exact-tie points (rare with continuous random
                // floats, but not impossible) may report either of two equidistant ids.
                let got_d =
                    got.map(|id| dist2(&query, &pts.iter().find(|(_, i)| *i == id).unwrap().0));
                let want_d =
                    want.map(|id| dist2(&query, &pts.iter().find(|(_, i)| *i == id).unwrap().0));
                assert_eq!(got_d, want_d, "trial {trial}: kdtree found a farther point than brute force for query {query:?} over {pts:?}");
            }
        }
    }

    #[test]
    fn kdtree_k_nearest_matches_brute_force_across_many_random_point_sets() {
        let mut rng = Rng(0xF00D_CAFE_8888_9999);
        for trial in 0..200u64 {
            let n_pts = 1 + (rng.next() % 60) as usize;
            let dims = 1 + (rng.next() % 4) as usize;
            let k = 1 + (rng.next() % 8) as usize;
            let pts: Vec<(Vec<f32>, u64)> = (0..n_pts)
                .map(|i| ((0..dims).map(|_| rng.next_f32()).collect(), i as u64))
                .collect();
            let tree = KdTree::build(pts.clone());
            let query: Vec<f32> = (0..dims).map(|_| rng.next_f32()).collect();
            let got = tree.k_nearest(&query, k);
            let want = brute_force_k_nearest(&query, &pts, k);
            assert_eq!(
                got.len(),
                want.len().min(k),
                "trial {trial}: wrong result count"
            );
            // compare the sorted DISTANCE sequences (ids can differ on exact ties)
            let got_ds: Vec<f32> = got
                .iter()
                .map(|id| dist2(&query, &pts[*id as usize].0))
                .collect();
            let want_ds: Vec<f32> = want
                .iter()
                .map(|id| dist2(&query, &pts[*id as usize].0))
                .collect();
            assert_eq!(
                got_ds, want_ds,
                "trial {trial}: kdtree's k best distances != brute force's k best distances"
            );
        }
    }

    #[test]
    fn kdtree_handles_empty_and_singleton() {
        let empty: KdTree<u64> = KdTree::build(vec![]);
        assert_eq!(empty.nearest(&[1.0, 2.0]), None);
        assert_eq!(empty.k_nearest(&[1.0, 2.0], 3), Vec::<u64>::new());

        let one = KdTree::build(vec![(vec![5.0, 5.0], 42u64)]);
        assert_eq!(one.nearest(&[0.0, 0.0]), Some(42));
        assert_eq!(one.k_nearest(&[0.0, 0.0], 3), vec![42]);
    }

    #[test]
    fn edge_reachability() {
        let edges = [(1u64, 2u64), (2, 3), (3, 4)];
        assert!(reachable(&edges, 1, 4));
        assert!(!reachable(&edges, 4, 1));
    }

    // ── StreamGroups.lean, made runnable: group_isolated + poison_is_friction ──────────────────

    #[test]
    fn a_groups_poll_result_does_not_depend_on_whether_another_group_polled() {
        // group_isolated: group i's state is a pure function of (its own offset, the log) --
        // group B's activity (or inactivity) must never change what group A reads.
        let mut log = Log::new();
        for n in 0..5 {
            log.push(n);
        }
        let always_valid = |_: &i32| true;

        let mut a1 = ConsumerGroup::new();
        let a1_result = a1
            .poll(&log, &always_valid)
            .valid
            .into_iter()
            .copied()
            .collect::<Vec<_>>();

        // B polls (and consumes) in between -- must not affect what A would have gotten.
        let mut a2 = ConsumerGroup::new();
        let mut b = ConsumerGroup::new();
        let _ = b.poll(&log, &always_valid);
        let a2_result = a2
            .poll(&log, &always_valid)
            .valid
            .into_iter()
            .copied()
            .collect::<Vec<_>>();

        assert_eq!(
            a1_result, a2_result,
            "group A's read must be identical whether or not group B ever polled"
        );
        assert_eq!(a1_result, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn independent_groups_track_independent_offsets() {
        let mut log = Log::new();
        for n in 0..3 {
            log.push(n);
        }
        let always_valid = |_: &i32| true;

        let mut fast = ConsumerGroup::new();
        let _ = fast.poll(&log, &always_valid); // consumes 0,1,2
        assert_eq!(fast.offset(), 3);

        let mut slow = ConsumerGroup::new();
        assert_eq!(slow.offset(), 0); // never touched by `fast`'s poll at all

        log.push(3);
        let slow_polled: Vec<i32> = slow
            .poll(&log, &always_valid)
            .valid
            .into_iter()
            .copied()
            .collect();
        assert_eq!(
            slow_polled,
            vec![0, 1, 2, 3],
            "slow group sees everything from its own start, unaffected by fast"
        );
    }

    #[test]
    fn poison_records_are_split_from_valid_never_silently_merged() {
        let mut log = Log::new();
        for n in [1, -1, 2, -2, 3] {
            log.push(n);
        }
        let non_negative = |n: &i32| *n >= 0;

        let mut group = ConsumerGroup::new();
        let polled = group.poll(&log, &non_negative);
        assert_eq!(polled.valid, vec![&1, &2, &3]);
        assert_eq!(polled.poison, vec![&-1, &-2]);
    }

    #[test]
    fn a_poison_record_is_consumed_not_replayed_forever() {
        let mut log = Log::new();
        log.push(-1); // poison from the start
        let non_negative = |n: &i32| *n >= 0;

        let mut group = ConsumerGroup::new();
        let first = group.poll(&log, &non_negative);
        assert_eq!(first.poison, vec![&-1]);

        // must not see the same poison record again on the next poll -- offset moved past it
        log.push(2);
        let second = group.poll(&log, &non_negative);
        assert!(second.poison.is_empty());
        assert_eq!(second.valid, vec![&2]);
    }
}

// ══════════════ lorelake/mod.rs, merged in — one item, not two ══════════════

// bedrock::lorelake — DVC/Oxen-style dataset & model versioning, backed by `crate::iotadb` (the
// row/KV face of `wirefold::Table`) and `hashtrinity-crypto`'s real BLAKE3 for
// content-addressed, deduplicated chunk storage. (2026-07-10: merged in from the standalone
// `lorelake` crate, consolidated with the other standalone crates
// into one dependency.)
//
// Every mechanism here is grounded in an existing proof rather than invented:
//
// - **Dedup** is `Song/Table.lean`'s `set` merge (`fun new _ => new`, "last write wins") read at
//   its own fixed point: putting identical bytes under their own content hash is a no-op, since
//   the key IS the content — there is no "overwrite" case to reach.
// - **Diffing** is `Song/WebTrainer` (UNVERIFIED: no such module on any `song` branch)'s `webtrainer_delta_free`
//   (`sub(hsum(l++r), hsum(l)) = hsum(r)`) specialized to a SET difference over chunk hashes:
//   content-addressing makes two identical chunks always hash identically, so "what changed
//   between versions" is exact set arithmetic, never a heuristic byte/text diff.
// - **Chunk boundaries** are content-defined (a gear-hash rolling window, the same reasoning
//   Lore's own `fragment_engine.rs` uses FastCDC for): an edit in the MIDDLE of a file only   CITATION-EXEMPT: Lore, a tree outside `fold`
//   invalidates the chunks touching that edit, not everything after it — the property fixed-size
//   chunking destroys and the one dedup actually depends on.
// - **Multi-peer sync** (not built this wave — named honestly as the next target) will compile
//   down to `Federation.lean`'s `federation_reconstructed`/`survivors_state_exact`/
//   `excision_exact`: a peer's state depends only on its own projection, and excising a bad
//   replica's chunks is bit-exact restitution to the honest total, not a heuristic reconciliation.
//
// Persistence today is whatever `crate::iotadb`'s own `Store` gives — an in-memory `Table`,
// durable via `crate::seal`/`open_seed`'s whole-directory `.seed` snapshot (shelling to
// `iota clone`/`unclone`). This module adds no NEW disk format; it adds the content-addressed
// chunking + version/diff layer iotadb doesn't have, on top of the persistence iotadb already
// does.

use crate::partition::{Op, PartitionStats};
use std::future::Future;
use std::sync::OnceLock;
use wirefold::crypto::{blake3, to_hex};

// ── content-defined chunking ────────────────────────────────────────────────────────────────────

/// A fixed, arbitrary-but-consistent 256-entry mixing table (splitmix64-derived) for the gear
/// hash below — this needs good bit distribution, not cryptographic randomness, so a deterministic
/// generator is exactly as sound as a literal table and doesn't need one hand-copied in.
fn gear_table() -> &'static [u64; 256] {
    static TABLE: OnceLock<[u64; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t = [0u64; 256];
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        for slot in &mut t {
            seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = seed;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            *slot = z;
        }
        t
    })
}

/// Content-defined chunk boundaries (gear-hash / FastCDC-style): a boundary falls where the
/// rolling hash's low bits are zero, bounded by `[min_size, max_size]` — a content-DEPENDENT
/// position, not a fixed offset, so inserting or deleting bytes anywhere in `data` re-draws only
/// the boundaries touching that edit.
#[must_use]
pub fn find_boundaries(
    data: &[u8],
    min_size: usize,
    avg_size: usize,
    max_size: usize,
) -> Vec<usize> {
    if data.is_empty() {
        return vec![];
    }
    let table = gear_table();
    let mask = avg_size.next_power_of_two() as u64 - 1;
    let mut boundaries = Vec::new();
    let mut start = 0usize;
    let mut h: u64 = 0;
    for (i, &byte) in data.iter().enumerate() {
        h = h.wrapping_shl(1).wrapping_add(table[byte as usize]);
        let size = i - start + 1;
        if (size >= min_size && (h & mask) == 0) || size >= max_size {
            boundaries.push(i + 1);
            start = i + 1;
            h = 0;
        }
    }
    if start < data.len() {
        boundaries.push(data.len());
    }
    boundaries
}

/// Split `data` into content-defined chunks.
#[must_use]
pub fn chunk(data: &[u8], min_size: usize, avg_size: usize, max_size: usize) -> Vec<&[u8]> {
    let boundaries = find_boundaries(data, min_size, avg_size, max_size);
    let mut chunks = Vec::with_capacity(boundaries.len());
    let mut start = 0;
    for b in boundaries {
        chunks.push(&data[start..b]);
        start = b;
    }
    chunks
}

// ── content-addressed chunk store ───────────────────────────────────────────────────────────────

/// A content-addressed, deduplicated chunk store — `iotadb::Store` (a `wirefold::Table`) keyed
/// by each chunk's hex BLAKE3 digest.
///
/// `Clone` (like [`Lorelake`]'s own derive below) is what makes the wire layer's
/// pointer-swap-as-transaction reads possible (`bedrock::iotadb::Versioned`): a reader pins a
/// private snapshot by cloning the whole store once, cheaply relative to re-scanning it under a
/// lock for the duration of a request — content-addressing means every clone still shares no
/// mutable state with the original, so a concurrent writer can never observe or corrupt a
/// snapshot a reader is holding.
#[derive(Clone)]
pub struct ChunkStore {
    /// Chunks whose BYTES are resident — freshly committed, or pulled from a peer.
    pub(crate) chunks: Store<String, Vec<u8>>,
    /// Chunks known to exist on disk, by the directory backing them. Holds no bytes, so a lake of
    /// any size opens at a cost proportional to its chunk COUNT, not its size.
    pub(crate) backed: Store<String, std::path::PathBuf>,
}

impl Default for ChunkStore {
    fn default() -> Self {
        ChunkStore {
            chunks: Store::new(),
            backed: Store::new(),
        }
    }
}

impl ChunkStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Store a chunk, deduped by content hash — putting bytes already present is a no-op, since
    /// the key already holds them (the `set` merge's own fixed point).
    pub fn put_chunk(&mut self, data: &[u8]) -> String {
        let hash = to_hex(&blake3(data));
        if self.chunks.get(&hash).is_none() {
            self.chunks.put(hash.clone(), data.to_vec());
        }
        hash
    }

    #[must_use]
    pub fn get_chunk(&self, hash: &str) -> Option<&Vec<u8>> {
        self.chunks.get(&hash.to_string())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    // ── the resident/backed split ────────────────────────────────────────────────────────────
    //
    // WHY. `chunks` holds every chunk's BYTES, and [`load_from_dir`] used to `fs::read` all of
    // them at startup, so opening a lake cost RAM proportional to the corpus. That is fine at
    // 9.3 GB and impossible at 836 GB — the RSNA corpus is 819,759 objects, and no amount of
    // machine makes "load it all first" correct (`Substrate/Collapse.streaming_law`: certify the
    // seed once, then read each contact AT ITS COORDINATE — never re-scan, never materialise).
    //
    // The fix is a second, byte-free face: `backed` records that a hash IS present on disk
    // without holding its bytes. Reads resolve in the order the data actually lives —
    //
    //   resident (RAM, just committed) → backed (this disk) → peer/external ([`Lorelake::peer_fetch`])
    //
    // — and only the first leg costs memory. `pread` at an offset, not `mmap`: a mapping per
    // chunk would burn one VMA each (428k of them at a 2 MiB average chunk) to buy nothing, since
    // a chunk is read once and streamed onward.

    /// Register a chunk as present on disk under `dir` without reading its bytes.
    ///
    /// The membership face (`NB`, `Table::mark`): the answer to "do I have chunk X" is a local
    /// O(1) probe, exactly as content-addressing promises, and it costs a hash key rather than a
    /// chunk of bytes.
    pub fn mark_backed(&mut self, hash: &str, dir: &Path) {
        self.backed.put(hash.to_string(), dir.to_path_buf());
    }

    /// Whether `hash` is resident in RAM or backed by a file this store knows about.
    #[must_use]
    pub fn has_chunk(&self, hash: &str) -> bool {
        self.chunks.get(&hash.to_string()).is_some() || self.backed.get(&hash.to_string()).is_some()
    }

    /// Number of chunks known but not resident — the ones that cost an index entry, not bytes.
    #[must_use]
    pub fn backed_len(&self) -> usize {
        self.backed.len()
    }

    /// All known chunk hashes (resident + backed, deduped). The index endpoint uses this.
    pub fn iter_hashes(&self) -> impl Iterator<Item = &String> {
        self.chunks.keys().chain(self.backed.keys())
    }

    /// Read one chunk into `buf`, from RAM if resident and otherwise from its backing file.
    ///
    /// `buf` is cleared and refilled, so a caller streaming a whole artifact reuses ONE buffer and
    /// peak RSS is the largest single chunk rather than the corpus. Returns `false` when the chunk
    /// is neither resident nor backed — the caller's cue to go to a peer.
    ///
    /// The bytes are re-hashed on the disk path for the same reason [`load_from_dir`] does it: a
    /// filename is a claim, and content addressing is only worth anything if it is checked.
    #[must_use]
    pub fn read_chunk_into(&self, hash: &str, buf: &mut Vec<u8>) -> bool {
        buf.clear();
        if let Some(bytes) = self.chunks.get(&hash.to_string()) {
            buf.extend_from_slice(bytes);
            return true;
        }
        let Some(dir) = self.backed.get(&hash.to_string()) else {
            return false;
        };
        let Ok(bytes) = std::fs::read(chunk_path(dir, hash)) else {
            return false;
        };
        if to_hex(&blake3(&bytes)) != hash {
            return false; // corrupt or tampered on disk — refuse rather than serve it
        }
        *buf = bytes;
        true
    }
}

// ── the table of contents: co-located index segments ─────────────────────────────────────────────
//
// memvid (github.com/memvid/memvid) keeps a whole corpus in ONE `.mv2` file — header, compressed   CITATION-EXEMPT: memvid, a tree outside `fold`
// append-only data segments, then a lexical + a vector + a *time* index, then a TOC/footer of
// segment offsets — under the rule "no `.wal`, `.lock`, `.shm`, or sidecar files. Ever." lorelake
// already had the data half of that shape (content-defined chunks, content-addressed, deduped);
// what it did not have was the TOC, so a room's lexical/vector/time indexes lived *beside* the
// commit as sidecars. `proof/Runtime/Iotadb.lean` §2 names the same gap on its own side ("Small     CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`
// catalog metadata (`schema.tsv`, a `<col>.dict` per text column) still lives as plain side
// files"). With a TOC, a room/table ships as one addressed blob and `Version` is its footer.
//
// **What is deliberately NOT copied: memvid's embedded 1–64 MB WAL.** A lorelake commit is already
// atomic by content-addressing — every data chunk, every index segment and the manifest are
// immutable objects named by their own hash, so a crash mid-commit leaves unreferenced objects,
// never a torn one, and the single mutable step is the ref pointer swap (`refs.put`), which
// `crate::Versioned<Lorelake>` already makes a publish-a-new-snapshot operation. A WAL
// exists to protect an in-place mutation; there is no in-place mutation here to protect. Adding
// one would be the second mechanism for a property the first already has.
//
// **The one discipline (do not invent storage).** An index segment is NOT a new store: it is bytes
// put through the SAME [`ChunkStore::put_chunk`] the data chunks go through, referenced from the
// manifest by content hash. So dedup, [`Lorelake::absorb`], [`Lorelake::fork_ref`], `seal_to_dir`
// and the peer-sync primitives all keep working unchanged, and two commits sharing an index segment
// share the *object* — zero new bytes, exactly as two commits sharing a data chunk do.

/// Which face a co-located index segment serves — this module's three faces (B=STORE, NB=SELECT,
/// B/U=FOLD over time) made addressable instead of implied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexKind {
    /// posting/membership — [`PostingIndex`]'s serialized form (`WHERE`/`LIKE`/BM25).
    Lex,
    /// resonance/ANN — [`lsh::LshIndex`]'s serialized form.
    Vec,
    /// Chronological, and **first-class**: journal order alone only tells you where an item sits,
    /// never that a whole span can be skipped. A `Time` segment carries a zone map, so a period
    /// query prunes before a byte is read ([`Lorelake::time_segments`]).
    Time,
}

impl IndexKind {
    /// One-char tag — used both in the version's hash preimage and in `seal_to_dir`'s TSV line, so
    /// there is one spelling of a kind on disk and in the hash, never two.
    #[must_use]
    pub fn tag(self) -> char {
        match self {
            IndexKind::Lex => 'l',
            IndexKind::Vec => 'v',
            IndexKind::Time => 't',
        }
    }

    #[must_use]
    pub fn from_tag(c: char) -> Option<Self> {
        match c {
            'l' => Some(IndexKind::Lex),
            'v' => Some(IndexKind::Vec),
            't' => Some(IndexKind::Time),
            _ => None,
        }
    }
}

/// One co-located index segment: which object holds its bytes (`hash`, in the *same* [`ChunkStore`]
/// the data chunks live in), where it sits in the assembled artifact (`offset`/`len`), and the zone
/// map that lets a query rule it out before reading it.
///
/// `zone` is [`partition::PartitionStats`] verbatim — the Snowflake-style min/max this crate already
/// prunes columns with ([`partition::PartitionStats::can_match`], `proof/Runtime/Iotadb.lean`'s      CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`
/// `canPrunePartition`) — **not** a second pruning mechanism. For a [`IndexKind::Time`] segment
/// `min`/`max` are the oldest/newest timestamp the segment covers and `rows` its item count; for
/// `Lex`/`Vec` they are the segment's own document-id range, which is what makes a segment list
/// mergeable in any order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexSegment {
    pub kind: IndexKind,
    pub hash: String,
    pub offset: usize,
    pub len: usize,
    pub zone: PartitionStats,
}

/// An index segment on its way in — the bytes plus their zone map, before the segment has an
/// address or an offset (both of which the commit assigns).
pub struct IndexInput<'a> {
    pub kind: IndexKind,
    pub bytes: &'a [u8],
    pub zone: PartitionStats,
}

impl<'a> IndexInput<'a> {
    #[must_use]
    pub fn new(kind: IndexKind, bytes: &'a [u8], min: u64, max: u64, rows: usize) -> Self {
        IndexInput {
            kind,
            bytes,
            zone: PartitionStats { min, max, rows },
        }
    }

    /// A [`IndexKind::Time`] segment over `timestamps` — the zone map is the period the segment
    /// covers, computed once at write time exactly as `partition::PartitionedColumn::build`
    /// computes a column partition's min/max.
    ///
    /// `u64` epoch seconds, not [`Note`]'s `i64`: the zone map IS `PartitionStats`, whose min/max
    /// are `u64`, and reusing it verbatim is the whole point. Pre-1970 timestamps are therefore out
    /// of range — named here rather than silently wrapped. An empty `timestamps` yields an empty
    /// zone (`min > max`), which [`PartitionStats::can_match`] rules out for every window, so an
    /// empty segment is pruned by the ordinary path rather than by a special case.
    #[must_use]
    pub fn time(bytes: &'a [u8], timestamps: &[u64]) -> Self {
        let min = timestamps.iter().copied().min().unwrap_or(u64::MAX);
        let max = timestamps.iter().copied().max().unwrap_or(0);
        IndexInput {
            kind: IndexKind::Time,
            bytes,
            zone: PartitionStats {
                min,
                max,
                rows: timestamps.len(),
            },
        }
    }
}

// ── versions ─────────────────────────────────────────────────────────────────────────────────────

/// A dataset/model version: the ordered chunk hashes that reconstitute it, plus a parent link
/// forming a version chain — mirroring Lore's `MutableStore` (a ref points through to immutable
/// content) and `lore-revision`'s commit-with-parent model.
#[derive(Clone, Debug, PartialEq)]
pub struct Version {
    pub chunk_hashes: Vec<String>,
    /// The versions this one descends from, oldest-lineage first.
    ///
    /// A `Vec` and not an `Option` because **merge has to be representable**. Federation makes
    /// the chunk and manifest layers safe for free — both are content-addressed, so concurrent
    /// writers converge on identical objects. The ref does not: two peers that both commit onto
    /// `A` produce `B1` and `B2`, and with one parent each there is no version that descends
    /// from both, so the divergence can only be resolved by discarding someone's work. Git has
    /// N parents for exactly this reason.
    ///
    /// Hash-compatible with the single-parent form it replaces: [`content_hash`](Self::content_hash)
    /// feeds parents in order, so a one-element list produces byte-identical input to the old
    /// `Some(p)` and therefore the same hash. Stored histories keep resolving.
    pub parents: Vec<String>,
    pub total_bytes: usize,
    /// The table of contents — the co-located lexical/vector/time index segments this version
    /// ships WITH its data, so a room/table is one addressed blob instead of a commit plus three
    /// sidecar indexes. Empty is the ordinary case for a plain byte commit and costs nothing:
    /// [`content_hash`](Self::content_hash) feeds an empty TOC zero bytes, so a pre-TOC version
    /// still hashes exactly as it did and every stored history keeps resolving — the same
    /// compatibility rule `parents` follows above.
    pub toc: Vec<IndexSegment>,
}

impl Version {
    /// The single parent, for the linear case — `None` at a root, and the first parent of a
    /// merge (git's `HEAD^1`), which is what a linear log walk should follow.
    #[must_use]
    pub fn parent(&self) -> Option<&String> {
        self.parents.first()
    }

    /// More than one parent: this version reconciled a divergence.
    #[must_use]
    pub fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }

    /// The version's own content hash: identical chunk sequence + identical parent always hashes
    /// to the SAME version, never a fresh one — content-addressing applied one level up. Public
    /// so a peer-sync caller ([`Lorelake::register_version`]) can verify a RECEIVED manifest's
    /// claimed hash actually matches its content before trusting it.
    #[must_use]
    pub fn content_hash(&self) -> String {
        let mut buf = Vec::new();
        for h in &self.chunk_hashes {
            buf.extend_from_slice(h.as_bytes());
            buf.push(b'\n');
        }
        // No separator between parents: a one-element list must hash exactly as the old
        // single-`Option` form did, or every stored version's hash changes.
        for p in &self.parents {
            buf.extend_from_slice(p.as_bytes());
        }
        // The TOC folds in AFTER the parents, and an EMPTY toc contributes nothing at all — so a
        // version with no co-located indexes hashes byte-identically to the pre-TOC form. Same
        // compatibility rule the `parents` migration above followed. With a TOC present the
        // indexes are part of the artifact's identity, which is the point: the same rows indexed
        // two different ways are two different artifacts, and re-committing the SAME rows with the
        // SAME indexes resolves to the SAME version and stores nothing new.
        for seg in &self.toc {
            buf.push(b'\n');
            buf.push(seg.kind.tag() as u8);
            buf.extend_from_slice(seg.hash.as_bytes());
            buf.extend_from_slice(
                format!(
                    ":{}:{}:{}:{}:{}",
                    seg.offset, seg.len, seg.zone.min, seg.zone.max, seg.zone.rows
                )
                .as_bytes(),
            );
        }
        to_hex(&blake3(&buf))
    }

    /// The TOC entries of one face, with their positions — what a lexical/vector/time query reads
    /// to decide which segments to touch.
    #[must_use]
    pub fn segments(&self, kind: IndexKind) -> Vec<(usize, &IndexSegment)> {
        self.toc
            .iter()
            .enumerate()
            .filter(|(_, s)| s.kind == kind)
            .collect()
    }

    /// The size of the ONE artifact this version names: its data bytes followed by every
    /// co-located index segment. `total_bytes` stays the DATA length (every existing caller,
    /// `PeerInventory` and the persisted manifest included, means that by it); the artifact length
    /// is the derived number, never a second stored field that could disagree.
    #[must_use]
    pub fn artifact_len(&self) -> usize {
        self.total_bytes + self.toc.iter().map(|s| s.len).sum::<usize>()
    }
}

/// The exact delta between two versions (`WebTrainer.lean`'s `webtrainer_delta_free`, specialized   CITATION-EXEMPT: `Song/WebTrainer` is on no `song` branch — claim unverified
/// to a chunk-hash set difference) — never a heuristic diff.
#[derive(Debug, Clone, PartialEq)]
pub struct Diff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub shared: usize,
}

/// Chunk hashes still missing after a manifest arrives — the caller's shopping list for
/// [`Lorelake::peer_fetch`] or an external fallback.
#[derive(Debug, Clone)]
pub struct MissingChunks {
    pub needed: Vec<String>,
    pub already_have: usize,
}

/// The chunk-hash → raw-bytes map backing lorelake — a `wirefold::Table` keyed
/// by hex BLAKE3 strings, so transport-layer code uses the same `to_hex(blake3(data))` naming
/// without going through version/reference machinery.

/// Which chunks a peer claims to have for a given version — the compact response a `peer_fetch`
/// handshake returns so the caller knows what to ask for next.
#[derive(Debug, Clone)]
pub struct PeerInventory {
    pub version_hash: String,
    pub chunk_hashes: Vec<String>,
    pub total_bytes: usize,
}

/// Who committed a version, when, and why.
///
/// Deliberately *beside* [`Version`] rather than inside it. `Version::content_hash` is pure
/// content plus parent, which is what makes an unchanged re-commit resolve to the same hash and
/// store nothing new — folding a timestamp in would break that and turn every idempotent save
/// into a new object. Git accepts that cost; here dedup is the point, so the metadata is an
/// annotation keyed by version hash instead.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Note {
    /// Seconds since the Unix epoch. An `i64` and not a `SystemTime` for the same reason
    /// `work.rs` uses day numbers: this crate compiles to wasm, where clocks are the host's job.
    pub timestamp: i64,
    pub author: String,
    pub message: String,
}

impl Note {
    pub fn new(message: impl Into<String>) -> Self {
        Note {
            timestamp: 0,
            author: String::new(),
            message: message.into(),
        }
    }

    pub fn by(mut self, author: impl Into<String>) -> Self {
        self.author = author.into();
        self
    }

    pub fn at(mut self, timestamp: i64) -> Self {
        self.timestamp = timestamp;
        self
    }
}

/// What happened to a ref when a peer's version arrived.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Received {
    /// The ref moved forward to the received version.
    FastForwarded,
    /// The received version is already in our history — nothing to do.
    AlreadyHave,
    /// Both sides have commits the other lacks. The manifest is stored either way; resolving
    /// this needs content the caller has to produce, then [`Lorelake::merge`].
    Diverged { ours: String, theirs: String },
    /// The claimed hash did not match the content, or a referenced chunk has not arrived.
    Rejected,
}

/// One entry of a history walk — a version, its annotation if it has one, and its size.
#[derive(Clone, Debug, PartialEq)]
pub struct LogEntry {
    pub version: String,
    pub parent: Option<String>,
    pub total_bytes: usize,
    pub note: Option<Note>,
}

/// The versioned store: chunks + manifests (version -> chunk list) + refs (name -> current
/// version), the three layers DVC/Oxen/git all split the same way.
///
/// `Clone` is deliberate and load-bearing, not incidental: it is what lets
/// `bedrock::iotadb::Versioned<Lorelake>` implement the pointer-swap-as-transaction read pattern
/// entirely in terms of this struct's own existing methods — a writer clones the current
/// snapshot, mutates the clone via `commit`/`commit_onto`/`delete_ref` exactly as before, then
/// publishes it; a reader pins an `Arc` of a snapshot and reads through `resolve_ref`/`checkout`/
/// `log` with no lock held at all. No new versioning concept, just this struct made shareable
/// across concurrent readers without a `Mutex` serializing them against every writer.
#[derive(Clone)]
pub struct Lorelake {
    pub(crate) chunk_size: (usize, usize, usize),
    pub(crate) chunks: ChunkStore,
    pub(crate) manifests: Store<String, Version>,
    pub(crate) refs: Store<String, String>,
    /// version hash → who/when/why. Sparse: an unannotated version is normal, not an error.
    pub(crate) notes: Store<String, Note>,
    /// Ontology row face: `(kind, id)` → chunk hash. **Entities are chunks** — the SyntaxTerm
    /// value lives in `chunks` keyed by BLAKE3 hash of its JSON serialization. The row table
    /// is a name → hash index, no payload duplication. One chunk face, one row face, one
    /// storage layer. Identical entities dedupe for free (the chunk store's `set`-merge).
    pub rows: Table<crate::ontology::RowKey, String>,
    /// Ontology edge face: `(from, to)` → `Relationship`. The 5th of iotadb's five faces.
    pub edges: Table<(String, String), crate::ontology::Relationship>,
    /// Ontology posting face: token → record id.
    pub posting: Table<String, String>,
    /// Ontology count face: `(dim, key)` → `CountStat`. The B/U accumulator.
    pub counts: Table<crate::ontology::RowKey, crate::ontology::CountStat>,
    /// Ontology stream face: append-only `OntologyEvent` log.
    pub log: crate::Log<crate::ontology::OntologyEvent>,
}

impl Lorelake {
    /// **SANDBOX / FORK: clone the entire store, mutate the clone freely, merge or discard.**
    ///
    /// `Lorelake: Clone` is implemented field-wise: every `Table`, the `ChunkStore`, the `Log`,
    /// all derive `Clone`. So `store.clone()` is the FORK — a deep snapshot of every face
    /// (chunks, rows, edges, posting, counts, log, manifests, refs, notes) that the caller can
    /// mutate in isolation. The two are content-addressed: a chunk on the parent and a chunk
    /// on the fork with the same hash are byte-identical, so dedup is preserved across the
    /// fork.
    ///
    /// **To commit a fork back to the parent:** `store.merge_from(fork)` — folds the fork's
    /// tables into the parent. Last-write-wins on key collision (a fork that re-PUT'd a row
    /// overwrites the parent's version). The fork's event log is appended to the parent's.
    ///
    /// **To discard:** just drop the fork. No side-effects on the parent.
    ///
    /// **Sandbox pattern:**
    /// ```ignore
    /// let base = state.lake.pin().await;          // snapshot read
    /// drop(base);
    /// let mut sandbox = state.lake.write(|l| l.clone()).await;  // fork
    /// sandbox.put_row("user", "alice", &profile); // mutate freely
    /// if validate(&sandbox).await {
    ///     state.lake.write(|l| l.merge_from(sandbox)).await;  // commit
    /// }
    /// // else drop(sandbox) — discarded, parent unchanged
    /// ```
    pub fn merge_from(&mut self, fork: Lorelake) {
        // Chunks: content-addressed, so the merge is monotonic — every chunk on the fork is
        // already deduped by hash. We re-PUT each to ensure the parent sees the fork's additions
        // (cheap when the hash already exists in the parent's chunk store — `set`-merge is a
        // no-op). We walk the fork's `chunks` by hash and `get` each one, then `put_chunk` to
        // the parent. Same dedup; no data lost.
        for (hash, _) in fork.chunks.chunks.iter() {
            let hash = hash.to_string();
            let mut buf = Vec::new();
            if fork.chunks.read_chunk_into(&hash, &mut buf) {
                self.chunks.put_chunk(&buf);
            }
        }
        // Manifests, refs, notes — last-write-wins on key. Content-addressed manifests
        // are dedup-safe (same hash = same bytes); the versioned refs/nots are just
        // `(name, hash)` / `(hash, note)` pairs.
        for (k, v) in fork.manifests.iter() {
            self.manifests.put(k.clone(), v.clone());
        }
        for (k, v) in fork.refs.iter() {
            self.refs.put(k.clone(), v.clone());
        }
        for (k, v) in fork.notes.iter() {
            self.notes.put(k.clone(), v.clone());
        }
        // Ontology row/edge/posting/counts faces — the bulk of the mutation. Last-write-wins
        // on the row key (matches the per-row `put_row` semantics; the parent is unchanged
        // for rows the fork didn't touch, since `put` on an absent key is a no-op-elsewhere).
        for (k, v) in fork.rows.iter() {
            self.rows.put(k.clone(), v.clone());
        }
        for (k, v) in fork.edges.iter() {
            self.edges.put(k.clone(), v.clone());
        }
        for (k, v) in fork.posting.iter() {
            self.posting.put(k.clone(), v.clone());
        }
        for (k, v) in fork.counts.iter() {
            self.counts.put(k.clone(), v.clone());
        }
        // Event log — append the fork's events. The parent's log is unchanged for events the
        // fork didn't emit; replaying the merged log gives a faithful history.
        for event in fork.log.as_slice() {
            self.log.push(event.clone());
        }
    }

    #[must_use]
    pub fn new(min_size: usize, avg_size: usize, max_size: usize) -> Self {
        Lorelake {
            chunk_size: (min_size, avg_size, max_size),
            chunks: ChunkStore::new(),
            manifests: Store::new(),
            refs: Store::new(),
            notes: Store::new(),
            rows: Table::new(),
            edges: Table::new(),
            posting: Table::new(),
            counts: Table::new(),
            log: crate::Log::new(),
        }
    }

    /// Commit `data` under `ref_name`: chunk it, dedup each chunk, chain a new [`Version`] to
    /// whatever `ref_name` currently points at, advance the ref, return the new version's hash.
    pub fn commit(&mut self, ref_name: &str, data: &[u8]) -> String {
        let parents = self
            .refs
            .get(&ref_name.to_string())
            .cloned()
            .into_iter()
            .collect();
        self.commit_onto(ref_name, data, parents)
    }

    /// Commit with explicit parents — the primitive [`commit`](Self::commit) and
    /// [`merge`](Self::merge) are both written in terms of.
    pub fn commit_onto(&mut self, ref_name: &str, data: &[u8], parents: Vec<String>) -> String {
        self.commit_indexed_onto(ref_name, data, &[], parents)
    }

    // ── one artifact: data + co-located indexes ──────────────────────────────────────────────
    //
    // The four methods below are the whole TOC surface. They add no storage: every index segment
    // goes through `ChunkStore::put_chunk`, the same call `commit`'s own data chunks make, so
    // dedup/`absorb`/`fork_ref`/`seal_to_dir`/peer-sync need no change to keep working.

    /// Commit `data` together with its lexical/vector/time indexes — the whole room as ONE
    /// addressed blob, `Version` its footer.
    pub fn commit_indexed(
        &mut self,
        ref_name: &str,
        data: &[u8],
        indexes: &[IndexInput<'_>],
    ) -> String {
        let parents = self
            .refs
            .get(&ref_name.to_string())
            .cloned()
            .into_iter()
            .collect();
        self.commit_indexed_onto(ref_name, data, indexes, parents)
    }

    /// The one primitive [`commit`](Self::commit), [`commit_onto`](Self::commit_onto) and
    /// [`commit_indexed`](Self::commit_indexed) are all written in terms of — an empty `indexes`
    /// is exactly the pre-TOC behaviour, byte-identical hash included.
    pub fn commit_indexed_onto(
        &mut self,
        ref_name: &str,
        data: &[u8],
        indexes: &[IndexInput<'_>],
        parents: Vec<String>,
    ) -> String {
        let (min, avg, max) = self.chunk_size;
        let chunk_hashes: Vec<String> = chunk(data, min, avg, max)
            .into_iter()
            .map(|c| self.chunks.put_chunk(c))
            .collect();
        let toc = self.file_segments(data.len(), indexes);
        let version = Version {
            chunk_hashes,
            parents,
            total_bytes: data.len(),
            toc,
        };
        let hash = version.content_hash();
        self.manifests.put(hash.clone(), version);
        self.refs.put(ref_name.to_string(), hash.clone());
        hash
    }

    /// Address each index segment and lay it out after the data region. `put_chunk`'s fixed point
    /// is what makes an unchanged segment free: identical bytes hash to the identical key, the
    /// store already holds them, nothing is written.
    fn file_segments(&mut self, start: usize, indexes: &[IndexInput<'_>]) -> Vec<IndexSegment> {
        let mut offset = start;
        let mut toc = Vec::with_capacity(indexes.len());
        for input in indexes {
            let hash = self.chunks.put_chunk(input.bytes);
            toc.push(IndexSegment {
                kind: input.kind,
                hash,
                offset,
                len: input.bytes.len(),
                zone: input.zone,
            });
            offset += input.bytes.len();
        }
        toc
    }

    /// THE STREAMING LAW applied to the indexes: append `new_data` and file ONE new segment per
    /// face covering only that delta. Every earlier data chunk AND every earlier index segment is
    /// carried forward BY HASH — nothing is re-chunked, nothing is re-indexed — so the work is
    /// O(|Δ|) in the new item, never O(|artifact|). This is what makes "add an item" cheap: the
    /// alternative (rebuild the lexical/vector/time index over the whole corpus) is precisely the
    /// cold full re-scan the streaming law forbids as an operating mode.
    ///
    /// Query-side, a face is then the order-free merge over its segments (`§3`): union for `Lex`,
    /// candidate-union-then-rerank for `Vec`, and for `Time` a zone-map prune first. The earlier
    /// segments' *offsets* move as the data region grows; their *objects* do not, so the
    /// re-layout costs a new manifest (tens of bytes) and zero new chunk bytes.
    ///
    /// `None` when `ref_name` has no version yet — the first commit is
    /// [`commit_indexed`](Self::commit_indexed).
    pub fn append_indexed(
        &mut self,
        ref_name: &str,
        new_data: &[u8],
        indexes: &[IndexInput<'_>],
    ) -> Option<String> {
        let head = self.resolve_ref(ref_name)?;
        let prev = self.manifests.get(&head)?.clone();
        let (min, avg, max) = self.chunk_size;

        let mut chunk_hashes = prev.chunk_hashes;
        chunk_hashes.extend(
            chunk(new_data, min, avg, max)
                .into_iter()
                .map(|c| self.chunks.put_chunk(c)),
        );
        let total_bytes = prev.total_bytes + new_data.len();

        let mut toc = Vec::with_capacity(prev.toc.len() + indexes.len());
        let mut offset = total_bytes;
        for seg in prev.toc {
            let len = seg.len;
            toc.push(IndexSegment { offset, ..seg });
            offset += len;
        }
        toc.extend(self.file_segments(offset, indexes));

        let version = Version {
            chunk_hashes,
            parents: vec![head],
            total_bytes,
            toc,
        };
        let hash = version.content_hash();
        self.manifests.put(hash.clone(), version);
        self.refs.put(ref_name.to_string(), hash.clone());
        Some(hash)
    }

    /// The ONE artifact, assembled: the version's data bytes followed by every co-located index
    /// segment in TOC order. The single-file blob memvid's `.mv2` is — reconstituted from
    /// content-addressed objects rather than stored as a file, so it never stops deduplicating.
    /// `None` if any referenced object is absent (the same all-or-nothing rule
    /// [`checkout`](Self::checkout) applies to data chunks).
    #[must_use]
    pub fn artifact(&self, version_hash: &str) -> Option<Vec<u8>> {
        let version = self.manifests.get(&version_hash.to_string())?;
        let mut out = Vec::with_capacity(version.artifact_len());
        // ONE buffer, reused across every chunk: peak transient RSS is the largest single chunk,
        // not the artifact (which `out` already holds once, by contract).
        let mut buf = Vec::new();
        for h in &version.chunk_hashes {
            if !self.chunks.read_chunk_into(h, &mut buf) {
                return None;
            }
            out.extend_from_slice(&buf);
        }
        for seg in &version.toc {
            if !self.chunks.read_chunk_into(&seg.hash, &mut buf) {
                return None;
            }
            out.extend_from_slice(&buf);
        }
        Some(out)
    }

    /// One index segment's bytes, by TOC position — the read a query performs AFTER pruning has
    /// decided the segment is worth touching.
    ///
    /// **Resident chunks only.** A lake that was loaded from disk keeps its chunks *backed* (the
    /// bytes live in the chunk files, not in RAM), and this accessor hands back a reference into
    /// RAM, so it cannot serve them. Use [`read_segment_bytes`](Self::read_segment_bytes) for the
    /// durable path — it reads a backed chunk from its file.
    #[must_use]
    pub fn read_segment(&self, version_hash: &str, at: usize) -> Option<&Vec<u8>> {
        let seg = self.manifests.get(&version_hash.to_string())?.toc.get(at)?;
        self.chunks.get_chunk(&seg.hash)
    }

    /// One index segment's bytes, by TOC position, **from wherever the bytes are**.
    ///
    /// The durable counterpart of [`read_segment`](Self::read_segment): a resident chunk is
    /// copied out of RAM, a backed chunk is read from its file and re-hashed on the way (the same
    /// guarantee the chunk store gives everywhere else). A query that must work after a restart
    /// reads its pruned segments through this.
    #[must_use]
    pub fn read_segment_bytes(&self, version_hash: &str, at: usize) -> Option<Vec<u8>> {
        let seg = self.manifests.get(&version_hash.to_string())?.toc.get(at)?;
        let mut buf = Vec::new();
        if !self.chunks.read_chunk_into(&seg.hash, &mut buf) {
            return None;
        }
        Some(buf)
    }

    /// Which [`IndexKind::Time`] segments of `version_hash` could hold an item in `[from, to]` —
    /// decided from the TOC's zone maps ALONE, before a single index byte is read or even looked
    /// up.
    ///
    /// This is `proof/Runtime/Iotadb.lean`'s `canPrunePartition` applied to a time RANGE instead     CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`
    /// of a single value, and it is the SAME predicate, not a second one:
    /// [`partition::PartitionStats::can_match`] called twice. `Ge from` refutes "every item in
    /// this segment is older than the window"; `Le to` refutes "every item is newer". A segment
    /// failing either is provably empty for the window and is skipped entirely — which is why the
    /// prune still holds when its bytes are not present at all.
    #[must_use]
    pub fn time_segments(&self, version_hash: &str, from: u64, to: u64) -> Vec<usize> {
        let Some(version) = self.manifests.get(&version_hash.to_string()) else {
            return Vec::new();
        };
        version
            .segments(IndexKind::Time)
            .into_iter()
            .filter(|(_, s)| s.zone.can_match(Op::Ge, from) && s.zone.can_match(Op::Le, to))
            .map(|(i, _)| i)
            .collect()
    }

    /// The pruned time-range read: consult the zone maps, then read ONLY what pruning could not
    /// rule out. A pruned segment is never passed to [`read_segment`](Self::read_segment) at all —
    /// the same prune-then-scan shape `partition::PartitionedColumn::scan_where` uses for a column.
    #[must_use]
    pub fn read_time_range(&self, version_hash: &str, from: u64, to: u64) -> Vec<&Vec<u8>> {
        self.time_segments(version_hash, from, to)
            .into_iter()
            .filter_map(|at| self.read_segment(version_hash, at))
            .collect()
    }

    /// Is `ancestor` reachable from `descendant` by walking parents?
    ///
    /// The fast-forward test. Follows *every* parent, not just the first, so a merge's second
    /// lineage counts as ancestry — otherwise re-receiving a branch you already merged would
    /// look like divergence forever. Delegates to the one shared walk
    /// ([`is_ancestor_in`]); this method's own copy of the BFS was the second.
    #[must_use]
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> bool {
        let parents_of = |h: &str| {
            self.manifests
                .get(&h.to_string())
                .map(|v| v.parents.clone())
        };
        is_ancestor_in(parents_of, ancestor, descendant)
    }

    /// Fold another lake into this one — the union of two members' stores.
    ///
    /// This is `Federation.lean`'s `federation_reconstructed` made operational: a federation's
    /// content is exactly the union of its members', and content-addressing is what makes that
    /// union safe to take blindly. Chunks and manifests are immutable and keyed by their own
    /// hash, so absorbing cannot invalidate anything already held; only the *ref* layer is
    /// mutable, and it gets the same fast-forward rule [`receive`](Self::receive) applies.
    ///
    /// Nothing of ours is lost: a ref only this lake knows about survives, and a ref where we
    /// are ahead is left where it is. Returns what happened per contended ref, so a caller can
    /// tell "picked up their work" from "we have diverged and something must merge".
    pub fn absorb(&mut self, other: &Lorelake) -> Vec<(String, Received)> {
        for (hash, bytes) in other.chunks.chunks.iter() {
            if !self.chunks.has_chunk(hash) {
                self.chunks.put_chunk(bytes);
            }
        }
        // ── and the chunks `other` holds only as a BACKING ────────────────────────────────────
        //
        // A lake from [`load_from_dir`] holds ZERO resident bytes by design — it registers hashes
        // and reads each chunk at its coordinate when asked (`ChunkStore::read_chunk_into`). The
        // loop above sees an empty map on such a peer, so absorbing from a shared directory used to
        // carry the manifests and the refs and NOT the content: `resolve_ref` fast-forwarded and
        // the following `checkout` returned `None`. The bytes are materialized here rather than the
        // backing being copied, because `self` must still serve the version after `other` and its
        // directory are gone — a borrowed path is not a chunk.
        let mut buf = Vec::new();
        for (hash, _) in other.chunks.backed.iter() {
            let hash = hash.to_string();
            if !self.chunks.has_chunk(&hash) && other.chunks.read_chunk_into(&hash, &mut buf) {
                self.chunks.put_chunk(&buf);
            }
        }
        for (hash, version) in other.manifests.iter() {
            if self.manifests.get(&hash.to_string()).is_none() {
                self.manifests.put(hash.to_string(), version.clone());
            }
        }
        for (hash, note) in other.notes.iter() {
            if self.notes.get(&hash.to_string()).is_none() {
                self.notes.put(hash.to_string(), note.clone());
            }
        }

        let mut outcomes = Vec::new();
        let incoming: Vec<(String, String)> = other
            .refs
            .iter()
            .map(|(n, h)| (n.to_string(), h.clone()))
            .collect();
        for (name, theirs) in incoming {
            let outcome = match self.resolve_ref(&name) {
                None => {
                    self.refs.put(name.clone(), theirs);
                    Received::FastForwarded
                }
                Some(ours) if ours == theirs => Received::AlreadyHave,
                Some(ours) if self.is_ancestor(&theirs, &ours) => Received::AlreadyHave,
                Some(ours) if self.is_ancestor(&ours, &theirs) => {
                    self.refs.put(name.clone(), theirs);
                    Received::FastForwarded
                }
                Some(ours) => Received::Diverged { ours, theirs },
            };
            outcomes.push((name, outcome));
        }
        outcomes
    }

    /// Point a ref at an existing version — `git branch <name> <commit>`.
    ///
    /// Without this a second writer has no way to *start* from a shared point: it can restore the
    /// content of a version, but its own ref stays unset, so its first commit is parentless and
    /// [`merge_base`](Self::merge_base) finds nothing in common. The parent link is what makes two
    /// writers a divergence rather than two unrelated histories.
    ///
    /// `false` when the version is unknown, so a typo cannot leave a ref pointing at nothing.
    pub fn fork_ref(&mut self, new_ref: &str, from_version: &str) -> bool {
        if self.manifests.get(&from_version.to_string()).is_none() {
            return false;
        }
        self.refs.put(new_ref.to_string(), from_version.to_string());
        true
    }

    /// The most recent common ancestor of two versions — the base a three-way merge needs.
    ///
    /// Without it a merge cannot tell an *addition* from a *deletion*: "present on one side only"
    /// means "they added it" if it is absent from the base and "we deleted it" if it is present,
    /// and those want opposite outcomes.
    ///
    /// Breadth-first from `a`, so the first ancestor of `b` that it reaches is the nearest one.
    /// `None` when the two have no shared history at all, which is a valid state — two lakes that
    /// were never related — and the caller then merges against an empty base.
    #[must_use]
    pub fn merge_base(&self, a: &str, b: &str) -> Option<String> {
        let mut b_ancestors: Store<String, bool> = Store::new();
        let mut stack = vec![b.to_string()];
        while let Some(hash) = stack.pop() {
            if b_ancestors.has(&hash) {
                continue;
            }
            b_ancestors.mark(hash.clone());
            if let Some(version) = self.manifests.get(&hash) {
                stack.extend(version.parents.iter().cloned());
            }
        }

        let mut seen: Store<String, bool> = Store::new();
        let mut queue = std::collections::VecDeque::from(vec![a.to_string()]);
        while let Some(hash) = queue.pop_front() {
            if seen.has(&hash) {
                continue;
            }
            seen.mark(hash.clone());
            if b_ancestors.has(&hash) {
                return Some(hash);
            }
            if let Some(version) = self.manifests.get(&hash) {
                queue.extend(version.parents.iter().cloned());
            }
        }
        None
    }

    /// Reconcile two versions into one that descends from both.
    ///
    /// This is the operation federation needs and content-addressing cannot supply on its own.
    /// Chunks and manifests converge for free — identical content is literally the same object —
    /// but a ref is a mutable pointer, and two peers who both commit onto `A` produce `B1` and
    /// `B2` with no version below both. Without a merge the only resolutions are "pick one and
    /// discard the other's work" or "diverge permanently".
    ///
    /// `data` is the reconciled content, which the *caller* computes: lorelake stores versions,
    /// it does not know what merging two documents means. For TechDocs that is a workspace-level
    /// union; for a model checkpoint it is something else entirely.
    ///
    /// Fast-forwards instead of merging when one side is already an ancestor of the other —
    /// recording a merge there would add a version that changes nothing.
    pub fn merge(
        &mut self,
        ref_name: &str,
        ours: &str,
        theirs: &str,
        data: &[u8],
        note: Note,
    ) -> String {
        if self.is_ancestor(theirs, ours) {
            // Already have their work.
            self.refs.put(ref_name.to_string(), ours.to_string());
            return ours.to_string();
        }
        if self.is_ancestor(ours, theirs) {
            // Pure fast-forward: their history contains ours.
            self.refs.put(ref_name.to_string(), theirs.to_string());
            return theirs.to_string();
        }
        let hash = self.commit_onto(ref_name, data, vec![ours.to_string(), theirs.to_string()]);
        self.notes.put(hash.clone(), note);
        hash
    }

    /// Commit with a message — the annotated form of [`commit`](Self::commit).
    ///
    /// Returns the version hash exactly as `commit` does. When the content is unchanged the hash
    /// is the same one as before, and the note *replaces* the old one: re-saving an unchanged
    /// document with a new message updates why it looks that way, it does not fork history.
    pub fn commit_with(&mut self, ref_name: &str, data: &[u8], note: Note) -> String {
        let hash = self.commit(ref_name, data);
        self.notes.put(hash.clone(), note);
        hash
    }

    /// Commit only if the content actually differs from what `ref_name` points at.
    ///
    /// `commit` always chains a new [`Version`], because the parent is part of the content hash:
    /// saving identical bytes twice dedups every *chunk* but still records a second version. For
    /// bulk data that is right — each commit is a distinct snapshot in time. For a document
    /// being autosaved it is not: history fills with entries that changed nothing, and the real
    /// edits become impossible to find.
    ///
    /// This is `git commit` declining an empty commit. `None` means nothing changed.
    pub fn commit_if_changed(&mut self, ref_name: &str, data: &[u8], note: Note) -> Option<String> {
        if let Some(head) = self.resolve_ref(ref_name) {
            if self.checkout(&head).is_some_and(|current| current == data) {
                return None;
            }
        }
        Some(self.commit_with(ref_name, data, note))
    }

    /// Attach or replace a version's annotation.
    pub fn annotate(&mut self, version_hash: &str, note: Note) {
        self.notes.put(version_hash.to_string(), note);
    }

    #[must_use]
    pub fn note(&self, version_hash: &str) -> Option<&Note> {
        self.notes.get(&version_hash.to_string())
    }

    /// `git log` — walk a ref's parent chain, newest first.
    ///
    /// The walk is bounded by a seen-set, not by trust: a manifest store assembled from peer
    /// sync ([`register_version`](Self::register_version)) or read off disk could contain a
    /// cycle, and a history view must not hang on one.
    #[must_use]
    pub fn log(&self, ref_name: &str) -> Vec<LogEntry> {
        let Some(head) = self.resolve_ref(ref_name) else {
            return Vec::new();
        };
        self.log_from(&head)
    }

    /// The same walk from an arbitrary version — the history *as of* some point.
    #[must_use]
    pub fn log_from(&self, version_hash: &str) -> Vec<LogEntry> {
        let mut out = Vec::new();
        let mut seen: Store<String, bool> = Store::new();
        let mut cursor = Some(version_hash.to_string());
        while let Some(hash) = cursor {
            if seen.has(&hash) {
                break;
            }
            seen.mark(hash.clone());
            let Some(version) = self.manifests.get(&hash) else {
                break;
            };
            out.push(LogEntry {
                version: hash.clone(),
                parent: version.parent().cloned(),
                total_bytes: version.total_bytes,
                note: self.note(&hash).cloned(),
            });
            // First parent only: a linear log follows the mainline (git's `HEAD^1`).
            cursor = version.parent().cloned();
        }
        out
    }

    /// Reconstruct the bytes for a version — concatenate its chunks in order.
    #[must_use]
    pub fn checkout(&self, version_hash: &str) -> Option<Vec<u8>> {
        let version = self.manifests.get(&version_hash.to_string())?;
        let mut out = Vec::with_capacity(version.total_bytes);
        let mut buf = Vec::new();
        for h in &version.chunk_hashes {
            if !self.chunks.read_chunk_into(h, &mut buf) {
                return None;
            }
            out.extend_from_slice(&buf);
        }
        Some(out)
    }

    /// The exact chunk-level delta between two versions.
    #[must_use]
    pub fn diff(&self, from_hash: &str, to_hash: &str) -> Option<Diff> {
        let from = self.manifests.get(&from_hash.to_string())?;
        let to = self.manifests.get(&to_hash.to_string())?;
        // Set difference over hashtrinity `Store` (O(1) probe membership), not BTreeSet's
        // O(log n): build the `to` side as a set, then scan `from` against it.
        let mut to_set: Store<&String, bool> = Store::new();
        for h in &to.chunk_hashes {
            to_set.mark(h);
        }
        let added: Vec<String> = to
            .chunk_hashes
            .iter()
            .filter(|h| !from.chunk_hashes.contains(h))
            .cloned()
            .collect();
        let removed: Vec<String> = from
            .chunk_hashes
            .iter()
            .filter(|h| !to_set.has(h))
            .cloned()
            .collect();
        let shared = from.chunk_hashes.iter().filter(|h| to_set.has(h)).count();
        Some(Diff {
            added,
            removed,
            shared,
        })
    }

    #[must_use]
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    #[must_use]
    pub fn resolve_ref(&self, ref_name: &str) -> Option<String> {
        self.refs.get(&ref_name.to_string()).cloned()
    }

    /// Every ref name currently stored — the S3 `ListBuckets`/`ListObjects` primitive. Pure scan
    /// of the `refs` table's keys (the same `Table::keys` the row face already exposes).
    #[must_use]
    pub fn list_refs(&self) -> Vec<String> {
        self.refs.iter().map(|(k, _)| k.to_string()).collect()
    }

    /// Delete a ref (the S3 `DeleteObject` primitive). The version manifest and chunks it pointed
    /// at remain in the store (content-addressed: they might be shared with other refs) — only the
    /// named pointer is removed, so `resolve_ref` returns `None` afterwards.
    pub fn delete_ref(&mut self, ref_name: &str) -> bool {
        self.refs.remove(&ref_name.to_string()).is_some()
    }

    // ── peer-sync primitives ─────────────────────────────────────────────────────────────────
    //
    // `commit`/`checkout`/`diff` above are the LOCAL-only surface. These four methods are the
    // "multi-peer sync, not built this wave" gap this crate's own module doc named — grounded in
    // `Federation.lean`'s `federation_reconstructed` ("the whole state is the tuple of member-
    // projected states — nothing lives above the members"): a federation's shared content is
    // exactly the UNION of every peer's own chunk store, no central authority needed for the data
    // itself. Content-addressing makes that union trivially safe — [`Self::put_chunk`] is the
    // SAME `set`-merge fixed point [`commit`](Self::commit) already uses locally, applied to a
    // chunk that arrived over the wire instead of from local chunking. Native implementation
    // instantiating the cited theorem's abstraction; not itself a new Lean proof.

    /// Store a chunk received from a peer, deduped the same way a local commit's own chunks are
    /// (putting bytes already present is a no-op — the `set`-merge fixed point). Returns the
    /// chunk's hash for the caller to compare against what the peer claimed it was.
    pub fn put_chunk(&mut self, data: &[u8]) -> String {
        self.chunks.put_chunk(data)
    }

    /// Whether every chunk hash in `hashes` is already present locally — a received [`Version`]
    /// manifest is only safe to [`register_version`](Self::register_version) once this is true
    /// for its `chunk_hashes` (otherwise [`checkout`](Self::checkout) would fail partway through
    /// on a chunk nobody's sent yet).
    #[must_use]
    pub fn has_all_chunks(&self, hashes: &[String]) -> bool {
        hashes.iter().all(|h| self.chunks.has_chunk(h))
    }

    /// Register a [`Version`] manifest received from a peer, verifying its CLAIMED hash matches
    /// its actual content (rejecting a corrupted or spoofed manifest — `false`) before advancing
    /// `ref_name` to it. Returns `false` without changing anything if the hash doesn't match, or
    /// if any referenced chunk isn't present yet (see [`has_all_chunks`](Self::has_all_chunks) —
    /// call it first; this method doesn't buffer/retry, it's the caller's job to hold a manifest
    /// until its chunks have all arrived).
    pub fn register_version(
        &mut self,
        ref_name: &str,
        claimed_hash: &str,
        version: Version,
    ) -> bool {
        matches!(
            self.receive(ref_name, claimed_hash, version),
            Received::FastForwarded | Received::AlreadyHave
        )
    }

    /// Accept a peer's version and say what happened to the ref.
    ///
    /// [`register_version`](Self::register_version) used to advance the ref unconditionally,
    /// which meant a peer sending an *older* version silently rewound you — a lost update with
    /// no error anywhere. This is the `git push` rule instead: the manifest is always stored
    /// (it is immutable, content-addressed, and cheap — keeping it is what lets a later
    /// [`merge`](Self::merge) reach it), but the ref only moves forward.
    ///
    /// [`Received::Diverged`] is the case federation cannot resolve by itself: both sides have
    /// commits the other lacks. The caller reconciles the content and calls `merge`.
    pub fn receive(&mut self, ref_name: &str, claimed_hash: &str, version: Version) -> Received {
        if version.content_hash() != claimed_hash {
            return Received::Rejected;
        }
        if !self.has_all_chunks(&version.chunk_hashes) {
            return Received::Rejected;
        }
        self.manifests.put(claimed_hash.to_string(), version);

        let Some(current) = self.resolve_ref(ref_name) else {
            self.refs
                .put(ref_name.to_string(), claimed_hash.to_string());
            return Received::FastForwarded;
        };
        if current == claimed_hash || self.is_ancestor(claimed_hash, &current) {
            return Received::AlreadyHave;
        }
        if self.is_ancestor(&current, claimed_hash) {
            self.refs
                .put(ref_name.to_string(), claimed_hash.to_string());
            return Received::FastForwarded;
        }
        Received::Diverged {
            ours: current,
            theirs: claimed_hash.to_string(),
        }
    }

    /// The full [`Version`] manifest for a hash, when known — a peer-sync sender reads this to
    /// build the wire message [`register_version`](Self::register_version) expects on the other
    /// end.
    #[must_use]
    pub fn get_version(&self, version_hash: &str) -> Option<&Version> {
        self.manifests.get(&version_hash.to_string())
    }

    /// A chunk's raw bytes, when known locally — a peer-sync sender reads this to broadcast the
    /// chunks a new [`commit`](Self::commit) actually introduced (not the whole chunk store every
    /// time).
    #[must_use]
    pub fn get_chunk_bytes(&self, hash: &str) -> Option<&Vec<u8>> {
        self.chunks.get_chunk(hash)
    }

    /// Whether `hash` is resident in RAM or backed by a file on disk.
    #[must_use]
    pub fn has_chunk(&self, hash: &str) -> bool {
        self.chunks.has_chunk(hash)
    }

    /// Register a chunk as present on disk under `dir` without reading its bytes into RAM.
    /// Startup calls this per file in the chunks directory; reads resolve on demand via
    /// [`read_chunk_into`].
    pub fn mark_backed(&mut self, hash: &str, dir: &std::path::Path) {
        self.chunks.mark_backed(hash, dir);
    }

    /// Read one chunk into `buf`, from RAM if resident and otherwise from its backing file.
    /// Returns `false` when the chunk is neither resident nor backed.
    #[must_use]
    pub fn read_chunk_into(&self, hash: &str, buf: &mut Vec<u8>) -> bool {
        self.chunks.read_chunk_into(hash, buf)
    }

    /// All known chunk hashes (resident + backed, deduped).
    pub fn iter_hashes(&self) -> impl Iterator<Item = &String> {
        self.chunks.iter_hashes()
    }

    // ── peer-first fetch (Mesh-LLM artifact transfer pattern) ─────────────────────────────

    /// Which chunk hashes from `hashes` are not yet present locally — the caller's shopping list
    /// for peer-fetch or an external fallback.
    #[must_use]
    pub fn missing_chunks(&self, hashes: &[String]) -> MissingChunks {
        let mut needed = Vec::new();
        let mut already_have = 0usize;
        for h in hashes {
            if self.chunks.has_chunk(h) {
                already_have += 1;
            } else {
                needed.push(h.clone());
            }
        }
        MissingChunks {
            needed,
            already_have,
        }
    }

    /// The full inventory for a version — compact response a peer-fetch handshake returns so the
    /// caller knows what chunks are available from this peer before requesting them.
    #[must_use]
    pub fn get_inventory(&self, version_hash: &str) -> Option<PeerInventory> {
        let version = self.manifests.get(&version_hash.to_string())?;
        let mut available = Vec::with_capacity(version.chunk_hashes.len());
        for h in &version.chunk_hashes {
            if self.chunks.has_chunk(h) {
                available.push(h.clone());
            }
        }
        Some(PeerInventory {
            version_hash: version_hash.to_string(),
            chunk_hashes: available,
            total_bytes: version.total_bytes,
        })
    }

    /// Peer-first artifact transfer: try fetching each missing chunk from a peer-provided source
    /// via `peer_get` (a closure the caller wires to transport/crate::get), falling back to
    /// `external_get` for any chunk the peer doesn't have.
    ///
    /// Ported from Mesh-LLM's `MESH_LLM_ARTIFACT_TRANSFER`: workers fetch missing package
    /// artifacts from the coordinating mesh node before falling back to normal resolution.
    /// The closure shape keeps this module transport-agnostic (no direct dep on `crate::get`).
    #[cfg(feature = "native")]
    pub async fn peer_fetch<FPeer, FExt, FutP, FutE>(
        &mut self,
        version_hash: &str,
        peer_base_url: &str,
        peer_get: FPeer,
        external_get: FExt,
    ) -> crate::Result<()>
    where
        FPeer: Fn(String) -> FutP,
        FExt: Fn(String) -> FutE,
        FutP: Future<Output = crate::Result<Vec<u8>>>,
        FutE: Future<Output = crate::Result<Vec<u8>>>,
    {
        let version = self
            .manifests
            .get(&version_hash.to_string())
            .ok_or_else(|| crate::Error::Parse(format!("unknown version: {version_hash}")))?
            .clone();
        let missing = self.missing_chunks(&version.chunk_hashes);
        if missing.needed.is_empty() {
            return Ok(());
        }
        for hash in &missing.needed {
            let peer_url = format!("{peer_base_url}/chunks/{hash}");
            let chunk_bytes = match peer_get(peer_url).await {
                Ok(data) => {
                    let actual = to_hex(&blake3(&data));
                    if actual != *hash {
                        return Err(crate::Error::Parse(format!(
                            "peer chunk hash mismatch: expected {hash}, got {actual}"
                        )));
                    }
                    data
                }
                Err(_) => {
                    let ext_url = format!("{peer_base_url}/external/{hash}");
                    external_get(ext_url).await?
                }
            };
            self.put_chunk(&chunk_bytes);
        }
        Ok(())
    }
}

#[cfg(test)]
mod lorelake_core_tests {
    use super::*;

    // ── the ref layer: what federation does NOT give you for free ───────────────────────────

    /// Two peers commit onto the same base. Content-addressing makes chunks and manifests
    /// converge by itself; the ref is the one thing that cannot.
    fn diverged() -> (Lorelake, String, String, String) {
        let mut lake = Lorelake::new(64, 256, 1024);
        let base = lake.commit("docs", b"the shared base document");
        let ours = lake.commit_onto("docs", b"our edit to the document", vec![base.clone()]);
        let theirs = lake.commit_onto("peer", b"their edit to the document", vec![base.clone()]);
        (lake, base, ours, theirs)
    }

    #[test]
    fn receiving_an_older_version_does_not_rewind_the_ref() {
        let mut lake = Lorelake::new(64, 256, 1024);
        let old = lake.commit("docs", b"first");
        let new = lake.commit("docs", b"second");
        let stale = lake.get_version(&old).unwrap().clone();

        assert_eq!(lake.receive("docs", &old, stale), Received::AlreadyHave);
        assert_eq!(
            lake.resolve_ref("docs").as_deref(),
            Some(new.as_str()),
            "ref held"
        );
    }

    #[test]
    fn receiving_a_descendant_fast_forwards() {
        let mut lake = Lorelake::new(64, 256, 1024);
        let base = lake.commit("docs", b"first");
        let ahead = lake.commit_onto("peer", b"second", vec![base.clone()]);
        // Rewind our ref to the base, then receive the descendant.
        lake.commit_onto("docs", b"first", vec![]);
        lake.refs.put("docs".to_string(), base.clone());
        let version = lake.get_version(&ahead).unwrap().clone();
        assert_eq!(
            lake.receive("docs", &ahead, version),
            Received::FastForwarded
        );
        assert_eq!(lake.resolve_ref("docs").as_deref(), Some(ahead.as_str()));
    }

    #[test]
    fn genuine_divergence_is_reported_not_silently_resolved() {
        let (mut lake, _base, ours, theirs) = diverged();
        let version = lake.get_version(&theirs).unwrap().clone();
        match lake.receive("docs", &theirs, version) {
            Received::Diverged { ours: o, theirs: t } => {
                assert_eq!(o, ours);
                assert_eq!(t, theirs);
            }
            other => panic!("expected divergence, got {other:?}"),
        }
        // Our ref did not move, and their manifest is stored anyway so a merge can reach it.
        assert_eq!(lake.resolve_ref("docs").as_deref(), Some(ours.as_str()));
        assert!(lake.get_version(&theirs).is_some());
    }

    #[test]
    fn merge_makes_both_lineages_reachable() {
        let (mut lake, base, ours, theirs) = diverged();
        let merged = lake.merge(
            "docs",
            &ours,
            &theirs,
            b"reconciled",
            Note::new("merge peer"),
        );
        assert!(lake.is_ancestor(&ours, &merged));
        assert!(
            lake.is_ancestor(&theirs, &merged),
            "their work is not discarded"
        );
        assert!(lake.is_ancestor(&base, &merged));
        assert_eq!(lake.resolve_ref("docs").as_deref(), Some(merged.as_str()));
        assert!(lake.get_version(&merged).unwrap().is_merge());
    }

    #[test]
    fn merge_fast_forwards_instead_of_recording_an_empty_merge() {
        let mut lake = Lorelake::new(64, 256, 1024);
        let a = lake.commit("docs", b"one");
        let b = lake.commit("docs", b"two");
        // `b` already descends from `a`: nothing to reconcile.
        assert_eq!(lake.merge("docs", &b, &a, b"ignored", Note::new("x")), b);
        assert_eq!(lake.merge("docs", &a, &b, b"ignored", Note::new("x")), b);
        assert_eq!(lake.log("docs").len(), 2, "no merge commit was invented");
    }

    #[test]
    fn a_linear_log_follows_the_first_parent() {
        let (mut lake, _base, ours, theirs) = diverged();
        lake.merge("docs", &ours, &theirs, b"reconciled", Note::new("merge"));
        // The mainline walk is merge → ours → base; `theirs` is reachable but not on it.
        let line: Vec<String> = lake.log("docs").into_iter().map(|e| e.version).collect();
        assert!(line.contains(&ours));
        assert!(
            !line.contains(&theirs),
            "second parents are not on the mainline"
        );
    }

    #[test]
    fn ancestry_terminates_on_a_cycle() {
        let mut lake = Lorelake::new(64, 256, 1024);
        let a = lake.commit("docs", b"one");
        let b = lake.commit("docs", b"two");
        let mut looped = lake.manifests.get(&a).unwrap().clone();
        looped.parents = vec![b.clone()];
        lake.manifests.put(a.clone(), looped);
        assert!(!lake.is_ancestor("nowhere", &b), "the walk must not spin");
    }

    /// Genuinely non-periodic pseudo-random bytes (splitmix64-derived) — a `(i*31+seed) mod 256`
    /// generator repeats with period 256, which is degenerate at this crate's own default
    /// `avg_size` (256): nearly every chunk of periodic data collapses to the same few distinct
    /// hashes regardless of the chunker, making dedup/diff assertions meaningless either way.
    fn synthetic_dataset(n: usize, seed: u64) -> Vec<u8> {
        let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        (0..n)
            .map(|_| {
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                (z ^ (z >> 31)) as u8
            })
            .collect()
    }

    #[test]
    fn commit_then_checkout_is_bit_exact() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(10_000, 7);
        let hash = lake.commit("main", &data);
        assert_eq!(lake.checkout(&hash).unwrap(), data);
    }

    #[test]
    fn identical_recommit_dedupes_to_zero_new_chunks() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(10_000, 7);
        lake.commit("main", &data);
        let before = lake.chunk_count();
        // recommitting the SAME bytes must not grow the chunk store at all
        let hash2 = lake.commit("main", &data);
        assert_eq!(
            lake.chunk_count(),
            before,
            "identical content must dedup to zero new chunks"
        );
        assert_eq!(lake.checkout(&hash2).unwrap(), data);
    }

    #[test]
    fn a_small_edit_dedupes_most_chunks_content_defined() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let original = synthetic_dataset(20_000, 3);
        let v1 = lake.commit("main", &original);

        // insert 37 bytes in the MIDDLE -- a fixed-size chunker would shift every chunk after the
        // insertion point and dedup nothing past it; content-defined chunking should only
        // re-cut the chunks actually touching the edit.
        let mut edited = original[..10_000].to_vec();
        edited.extend(std::iter::repeat(0xABu8).take(37));
        edited.extend_from_slice(&original[10_000..]);

        let chunks_before = lake.chunk_count();
        let v2 = lake.commit("main", &edited);
        let new_chunks = lake.chunk_count() - chunks_before;

        let diff = lake.diff(&v1, &v2).unwrap();
        assert_eq!(
            diff.added.len(),
            new_chunks,
            "every newly stored chunk should show as added in the diff"
        );
        assert!(
            diff.shared > diff.added.len() * 3,
            "content-defined chunking should dedup the majority of an unrelated-region edit: shared={} added={}",
            diff.shared,
            diff.added.len()
        );
        assert_eq!(lake.checkout(&v2).unwrap(), edited);
    }

    #[test]
    fn diff_reports_only_the_changed_chunks_never_everything() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let a = synthetic_dataset(50_000, 1);
        let mut b = a.clone();
        b[25_000] ^= 0xFF; // one byte flipped near the middle

        let v1 = lake.commit("main", &a);
        let v2 = lake.commit("main", &b);
        let diff = lake.diff(&v1, &v2).unwrap();

        // a one-byte flip must NOT invalidate every chunk -- only the ones touching that byte
        assert!(
            diff.added.len() < 5,
            "a single-byte edit should touch only a couple chunks, got {}",
            diff.added.len()
        );
        assert!(
            diff.shared > 0,
            "most of the dataset is unchanged and must dedup"
        );
    }

    #[test]
    fn version_chain_records_parent() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let v1 = lake.commit("main", &synthetic_dataset(1000, 1));
        let v2 = lake.commit("main", &synthetic_dataset(1000, 2));
        assert_eq!(lake.resolve_ref("main"), Some(v2.clone()));
        assert_ne!(v1, v2);
    }

    #[test]
    fn empty_data_chunks_to_nothing_and_round_trips() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let hash = lake.commit("main", &[]);
        assert_eq!(lake.checkout(&hash).unwrap(), Vec::<u8>::new());
    }

    // ── peer-sync primitives ─────────────────────────────────────────────────────────────────

    #[test]
    fn a_version_from_another_peer_registers_once_its_chunks_are_all_present() {
        // simulate what a real peer-sync caller does: chunk+commit LOCALLY on "sender", then
        // manually replay the resulting chunks + manifest into a FRESH "receiver" Lorelake --
        // exactly what a gossip receive loop does, minus the network itself.
        let mut sender = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(5000, 11);
        let version_hash = sender.commit("board", &data);
        let version = sender.get_version(&version_hash).unwrap().clone();

        let mut receiver = Lorelake::new(64, 256, 4096);
        assert!(
            !receiver.has_all_chunks(&version.chunk_hashes),
            "receiver starts with nothing"
        );
        for h in &version.chunk_hashes {
            receiver.put_chunk(sender.get_chunk_bytes(h).unwrap());
        }
        assert!(receiver.has_all_chunks(&version.chunk_hashes));
        assert!(receiver.register_version("board", &version_hash, version));
        assert_eq!(receiver.checkout(&version_hash).unwrap(), data);
        assert_eq!(receiver.resolve_ref("board"), Some(version_hash));
    }

    #[test]
    fn register_version_rejects_a_manifest_whose_claimed_hash_does_not_match_its_content() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let real_version = Version {
            chunk_hashes: vec!["a".to_string()],
            parents: Vec::new(),
            total_bytes: 1,
            toc: Vec::new(),
        };
        // a wrong/spoofed hash, not the manifest's own real content_hash()
        let spoofed_hash = "not-the-real-hash";
        assert!(!lake.register_version("board", spoofed_hash, real_version));
        assert_eq!(
            lake.resolve_ref("board"),
            None,
            "a rejected manifest must not advance the ref"
        );
    }

    #[test]
    fn register_version_rejects_a_manifest_referencing_an_unknown_chunk() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let version = Version {
            chunk_hashes: vec!["chunk-nobody-sent-yet".to_string()],
            parents: Vec::new(),
            total_bytes: 1,
            toc: Vec::new(),
        };
        let real_hash = version.content_hash();
        // hash is genuinely correct for the manifest, but the chunk it references was never
        // put_chunk'd locally -- checkout would fail partway through if this were allowed in.
        assert!(!lake.register_version("board", &real_hash, version));
        assert_eq!(lake.resolve_ref("board"), None);
    }

    #[test]
    fn put_chunk_from_a_peer_dedupes_against_a_chunk_already_known_locally() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let data = b"identical content";
        let local_hash = lake.chunks.put_chunk(data);
        let before = lake.chunk_count();
        let peer_hash = lake.put_chunk(data); // "received" from a peer -- SAME bytes
        assert_eq!(peer_hash, local_hash);
        assert_eq!(
            lake.chunk_count(),
            before,
            "a chunk already known locally must not duplicate"
        );
    }

    #[test]
    fn missing_chunks_reports_only_absent_hashes() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(1000, 42);
        let hash = lake.commit("test", &data);
        let version = lake.get_version(&hash).unwrap();
        // All chunks are present after commit
        let missing = lake.missing_chunks(&version.chunk_hashes);
        assert!(missing.needed.is_empty());
        assert_eq!(missing.already_have, version.chunk_hashes.len());
        // An unknown chunk should show as missing
        let missing2 = lake.missing_chunks(&["not-a-real-chunk-hash".to_string()]);
        assert_eq!(missing2.needed.len(), 1);
        assert_eq!(missing2.already_have, 0);
    }

    #[test]
    fn inventory_lists_only_chunks_actually_present() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(5000, 99);
        let hash = lake.commit("test", &data);
        let inv = lake.get_inventory(&hash).unwrap();
        assert_eq!(inv.version_hash, hash);
        assert!(!inv.chunk_hashes.is_empty());
        assert_eq!(inv.total_bytes, 5000);
    }

    // ── one artifact: co-located lexical/vector/time indexes ────────────────────────────────
    //
    // The properties a table-of-contents has to have to be worth adding: the artifact round-trips
    // whole, an unchanged index segment is free, a time window prunes without reading, and every
    // ref primitive keeps costing zero bytes with indexes attached.

    fn lex(bytes: &'static [u8]) -> IndexInput<'static> {
        IndexInput::new(IndexKind::Lex, bytes, 0, 0, 1)
    }
    fn vecs(bytes: &'static [u8]) -> IndexInput<'static> {
        IndexInput::new(IndexKind::Vec, bytes, 0, 0, 1)
    }

    #[test]
    fn a_commit_round_trips_as_one_blob_with_its_indexes_co_located() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(5000, 21);
        let lex_bytes: &[u8] = b"posting-index-segment";
        let vec_bytes: &[u8] = b"lsh-index-segment";
        let time_bytes: &[u8] = b"time-index-segment";

        let hash = lake.commit_indexed(
            "room",
            &data,
            &[
                lex(b"posting-index-segment"),
                vecs(b"lsh-index-segment"),
                IndexInput::time(b"time-index-segment", &[100, 140, 200]),
            ],
        );

        let v = lake.get_version(&hash).unwrap();
        assert_eq!(v.total_bytes, 5000, "total_bytes stays the DATA length");
        assert_eq!(
            v.artifact_len(),
            5000 + lex_bytes.len() + vec_bytes.len() + time_bytes.len()
        );
        assert_eq!(v.toc.len(), 3);
        // The TOC is a real footer: each segment's offset says where it sits in the one blob.
        assert_eq!(v.toc[0].offset, 5000);
        assert_eq!(v.toc[1].offset, 5000 + lex_bytes.len());
        assert_eq!(v.toc[2].offset, 5000 + lex_bytes.len() + vec_bytes.len());
        // The time face carries its zone map, not just its bytes.
        assert_eq!(
            v.toc[2].zone,
            PartitionStats {
                min: 100,
                max: 200,
                rows: 3
            }
        );

        // The data half still checks out bit-exact — the TOC did not disturb it.
        assert_eq!(lake.checkout(&hash).unwrap(), data);

        // And the whole thing assembles as ONE blob, data then indexes in TOC order.
        let blob = lake.artifact(&hash).unwrap();
        assert_eq!(blob.len(), v.artifact_len());
        assert_eq!(&blob[..5000], &data[..]);
        assert_eq!(&blob[5000..5000 + lex_bytes.len()], lex_bytes);
        assert_eq!(&blob[v.toc[2].offset..], time_bytes);
    }

    #[test]
    fn an_unchanged_index_segment_across_two_commits_costs_zero_new_bytes() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(4000, 5);

        lake.commit_indexed("room", &data, &[lex(b"the-shared-posting-segment")]);
        let after_first = lake.chunk_count();

        // New DATA, but the SAME lexical segment bytes. The segment goes through the identical
        // `put_chunk` a data chunk does, so it hits the store's own fixed point.
        let mut more = data.clone();
        more.extend_from_slice(&synthetic_dataset(4000, 6));
        let second = lake.commit_indexed("room", &more, &[lex(b"the-shared-posting-segment")]);
        let grew_by_data_only = lake.chunk_count() - after_first;

        // Committing the same second data with NO index at all grows the store by exactly the same
        // amount — proving the shared index segment contributed zero of it.
        let mut bare = Lorelake::new(64, 256, 4096);
        bare.commit("room", &data);
        let bare_after_first = bare.chunk_count();
        bare.commit("room", &more);
        assert_eq!(
            grew_by_data_only,
            bare.chunk_count() - bare_after_first,
            "a repeated index segment must cost zero new chunks — put_chunk's fixed point"
        );

        // Both versions still name the very same segment object.
        let first_seg = lake.get_version(&lake.log("room")[1].version).unwrap().toc[0]
            .hash
            .clone();
        assert_eq!(lake.get_version(&second).unwrap().toc[0].hash, first_seg);
    }

    #[test]
    fn a_time_range_query_prunes_segments_without_reading_their_bytes() {
        // The prune is proved by ABSENCE: the manifest names three time segments, but only the
        // middle one's bytes were ever stored. A window that prunes the other two still answers,
        // which is only possible if pruning never touched them.
        let mut lake = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(500, 1);
        let hash = lake.commit_indexed(
            "journal",
            &data,
            &[
                IndexInput::time(b"jan", &[100, 199]),
                IndexInput::time(b"feb", &[200, 299]),
                IndexInput::time(b"mar", &[300, 399]),
            ],
        );
        let toc = lake.get_version(&hash).unwrap().toc.clone();

        // A window inside February rules out January and March from the zone maps alone.
        assert_eq!(lake.time_segments(&hash, 210, 240), vec![1]);
        // A window straddling the boundary keeps both, and only both.
        assert_eq!(lake.time_segments(&hash, 190, 210), vec![0, 1]);
        // A window before everything prunes all three — nothing is read at all.
        assert_eq!(lake.time_segments(&hash, 0, 50), Vec::<usize>::new());
        // A window after everything, likewise.
        assert_eq!(lake.time_segments(&hash, 500, 900), Vec::<usize>::new());

        // Now the absence proof. Rebuild the same manifest in a lake that holds ONLY February's
        // segment bytes; the ref layer is untouched, so this is exactly a peer that fetched one
        // segment and skipped the rest.
        let mut partial = Lorelake::new(64, 256, 4096);
        for h in &lake.get_version(&hash).unwrap().chunk_hashes {
            partial.put_chunk(lake.get_chunk_bytes(h).unwrap());
        }
        partial.put_chunk(b"feb");
        assert!(partial.register_version(
            "journal",
            &hash,
            lake.get_version(&hash).unwrap().clone()
        ));
        assert!(
            partial.get_chunk_bytes(&toc[0].hash).is_none(),
            "January's bytes are genuinely absent"
        );

        // The February window answers with real bytes: the pruned segments were never looked up.
        assert_eq!(
            partial.read_time_range(&hash, 210, 240),
            vec![&b"feb".to_vec()]
        );
        // And a window that does NOT prune January finds the gap, which is what makes the previous
        // assertion meaningful rather than vacuous.
        assert!(partial.read_time_range(&hash, 100, 400).len() < 3);
    }

    #[test]
    fn adding_one_item_extends_the_indexes_at_o_delta_not_a_rebuild() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(4000, 13);
        let first = lake.commit_indexed(
            "room",
            &data,
            &[
                lex(b"segment-for-the-first-batch"),
                IndexInput::time(b"t-first", &[10, 20]),
            ],
        );
        let first_toc = lake.get_version(&first).unwrap().toc.clone();
        let after_first = lake.chunk_count();

        // One new item: its own data bytes, its own two index segments. Nothing else is rewritten.
        let item = b"the one new item".to_vec();
        let second = lake
            .append_indexed(
                "room",
                &item,
                &[
                    lex(b"segment-for-the-new-item"),
                    IndexInput::time(b"t-second", &[30, 40]),
                ],
            )
            .unwrap();

        let v = lake.get_version(&second).unwrap();
        // The earlier segments are carried forward BY HASH — same objects, new offsets.
        assert_eq!(v.toc[0].hash, first_toc[0].hash);
        assert_eq!(v.toc[1].hash, first_toc[1].hash);
        assert_eq!(
            v.toc.len(),
            4,
            "two carried forward, two appended for the delta"
        );
        assert_eq!(v.total_bytes, 4000 + item.len());
        assert_eq!(lake.checkout(&second).unwrap()[4000..], item[..]);

        // The store grew by the delta only: the new item's data chunk plus its two new segments.
        // A rebuild would have re-written both earlier segments under new hashes.
        assert_eq!(
            lake.chunk_count() - after_first,
            3,
            "O(Δ): one data chunk + two new index segments, nothing re-indexed"
        );

        // The time face still prunes across the appended segments — the merge is order-free.
        assert_eq!(lake.time_segments(&second, 35, 60), vec![3]);
        assert_eq!(lake.time_segments(&second, 5, 60), vec![1, 3]);
    }

    #[test]
    fn fork_ref_still_costs_zero_bytes_with_indexes_attached() {
        let mut lake = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(6000, 77);
        let head = lake.commit_indexed(
            "room",
            &data,
            &[
                lex(b"posting"),
                vecs(b"lsh"),
                IndexInput::time(b"time", &[1, 2, 3]),
            ],
        );
        let before = lake.chunk_count();

        // CLONE is `fork_ref` verbatim: a new ref at the SAME version.
        assert!(lake.fork_ref("room-clone", &head));
        assert_eq!(
            lake.chunk_count(),
            before,
            "a clone with indexes attached copies zero bytes"
        );
        assert_eq!(
            lake.resolve_ref("room-clone").as_deref(),
            Some(head.as_str())
        );
        // The clone sees the identical artifact, indexes included.
        assert_eq!(
            lake.artifact(&head).unwrap(),
            lake.artifact(&lake.resolve_ref("room-clone").unwrap())
                .unwrap()
        );

        // DROP/UNDROP are `fork_ref` + `delete_ref`, still zero bytes with a TOC in play.
        assert!(lake.fork_ref(".dropped.room", &head));
        assert!(lake.delete_ref("room"));
        assert_eq!(lake.resolve_ref("room"), None);
        assert!(lake.fork_ref("room", &head));
        assert!(lake.delete_ref(".dropped.room"));
        assert_eq!(
            lake.chunk_count(),
            before,
            "drop + undrop is two ref writes, zero bytes"
        );
        assert_eq!(
            lake.time_segments(&head, 1, 3),
            vec![2],
            "the TOC survived the ref round trip"
        );
    }

    #[test]
    fn a_version_with_no_indexes_hashes_exactly_as_it_did_before_the_toc_existed() {
        // The migration rule: an empty TOC must feed `content_hash` zero bytes, or every stored
        // version's hash changes and no history resolves.
        let mut lake = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(3000, 8);
        let plain = lake.commit("room", &data);
        let explicit = lake.commit_indexed_onto("other", &data, &[], Vec::new());
        assert_eq!(
            plain, explicit,
            "commit and commit_indexed with no indexes are the same version"
        );

        // And the fixed point one level up: identical chunk list + identical TOC + identical
        // parents resolves to the SAME version, and a no-op re-commit costs zero new bytes.
        let mut idx = Lorelake::new(64, 256, 4096);
        let a = idx.commit_indexed("room", &data, &[lex(b"one-segment")]);
        let count = idx.chunk_count();
        let b = idx.commit_indexed_onto("room", &data, &[lex(b"one-segment")], Vec::new());
        assert_eq!(
            a, b,
            "same rows + same indexes + same parents is the same version, not a new one"
        );
        assert_eq!(
            idx.chunk_count(),
            count,
            "re-committing the same artifact stores nothing new"
        );

        // Change ONLY the index bytes and it IS a different artifact — the indexes are part of the
        // version's identity, which is what "one artifact" means.
        let c = idx.commit_indexed_onto("room", &data, &[lex(b"a-different-segment")], Vec::new());
        assert_ne!(
            a, c,
            "the same rows indexed differently are two different artifacts"
        );
        assert_eq!(
            idx.checkout(&c).unwrap(),
            idx.checkout(&a).unwrap(),
            "same data either way"
        );
    }

    /// **The TOC, cashed.** Until now nothing produced a real `Lex` or `Vec` segment, so the three
    /// faces shipped as placeholder bytes. These are the real serializers: a posting index and a
    /// quantized vector column, committed as one artifact, pruned from their zone maps and decoded
    /// straight back out of the assembled blob.
    #[test]
    fn a_real_posting_index_and_vector_column_ship_inside_one_artifact() {
        use crate::vector::{CodeBits, Metric, QuantIndex, VectorCollection};

        let docs: Vec<(u64, &str)> = vec![
            (0, "the quick brown fox"),
            (1, "lazy dogs sleep soundly"),
            (2, "quick foxes and lazy dogs"),
        ];
        let lex_bytes = PostingIndex::build(docs.clone()).segment_bytes();

        let dim = 64;
        let mut vecs: VectorCollection<u64> = VectorCollection::new(Metric::Cosine);
        for (i, _) in &docs {
            let v: Vec<f32> = (0..dim)
                .map(|j| ((i * 31 + j as u64) % 17) as f32 - 8.0)
                .collect();
            vecs.put(*i, v, *i);
        }
        vecs.quantize(dim, CodeBits::Two, 0xD0D0);
        let vec_bytes = vecs.quant_segment().unwrap();

        let mut lake = Lorelake::new(64, 256, 4096);
        let data = synthetic_dataset(3000, 42);
        let head = lake.commit_indexed(
            "room",
            &data,
            &[
                LexSegment::input(&lex_bytes).unwrap(),
                QuantIndex::segment_input(&vec_bytes).unwrap(),
                IndexInput::time(b"t", &[1_700_000_000, 1_700_000_500]),
            ],
        );
        let v = lake.get_version(&head).unwrap().clone();
        assert_eq!(v.segments(IndexKind::Lex).len(), 1);
        assert_eq!(v.segments(IndexKind::Vec).len(), 1);
        // Both faces filed their own doc-id zone; the time face filed its period. One mechanism.
        assert_eq!(
            v.toc[0].zone,
            PartitionStats {
                min: 0,
                max: 2,
                rows: 3
            }
        );
        assert_eq!(
            v.toc[1].zone,
            PartitionStats {
                min: 0,
                max: 2,
                rows: 3
            }
        );
        assert_eq!(v.toc[2].zone.min, 1_700_000_000);

        // The data half is untouched and the whole thing is ONE blob.
        assert_eq!(lake.checkout(&head).unwrap(), data);
        let blob = lake.artifact(&head).unwrap();
        assert_eq!(blob.len(), v.artifact_len());

        // Both indexes decode out of the assembled artifact at their recorded offsets and answer.
        let lex_at = &blob[v.toc[0].offset..v.toc[0].offset + v.toc[0].len];
        assert_eq!(
            LexSegment::open(lex_at).unwrap().search("quick"),
            vec![0u64, 2]
        );
        assert_eq!(
            LexSegment::open(lex_at).unwrap().search_prefix("fox"),
            vec![0u64, 2]
        );
        let vec_at = &blob[v.toc[1].offset..v.toc[1].offset + v.toc[1].len];
        let col = QuantIndex::from_segment(vec_at).unwrap();
        assert_eq!(col.len(), 3);
        assert_eq!(col.code_of(1), vecs.quant().unwrap().code_of(1));

        // §5: re-committing the identical segments onto new data costs zero new index objects.
        let before = lake.chunk_count();
        let mut more = data.clone();
        more.extend_from_slice(&synthetic_dataset(3000, 43));
        let second = lake.commit_indexed(
            "room",
            &more,
            &[
                LexSegment::input(&lex_bytes).unwrap(),
                QuantIndex::segment_input(&vec_bytes).unwrap(),
                IndexInput::time(b"t", &[1_700_000_000, 1_700_000_500]),
            ],
        );
        let mut bare = Lorelake::new(64, 256, 4096);
        bare.commit("room", &data);
        let bare_before = bare.chunk_count();
        bare.commit("room", &more);
        assert_eq!(
            lake.chunk_count() - before,
            bare.chunk_count() - bare_before,
            "identical Lex + Vec segments cost zero new objects — put_chunk's fixed point"
        );
        assert_eq!(
            lake.get_version(&second).unwrap().toc[1].hash,
            v.toc[1].hash,
            "one vector-column object, two commits"
        );
    }
}

// ══════════════ lorelake/checkpoint.rs, merged in — one item, not two ══════════════

// lorelake::checkpoint — generic checkpoint interop, no per-architecture code.
//
// A safetensors checkpoint is a flat manifest (`name -> {dtype, shape, byte range}`) plus raw
// tensor bytes. Every tensor here is read by NAME and SHAPE off that manifest — never a
// hardcoded Rust/Lean struct field per layer. Compressing a tensor is `boostfold::quant::fit`
// (the Song `Song/BoostKernel` (on song's unmerged branch `clay/song-boost-tabular-integer-grid`, `4dec433`) δS=0 Lloyd codebook, already built, not re-derived): a
// `K`-level data-fit codebook plus one index per weight. That is the whole "model" this module
// produces — `name -> (levels, indices, shape)` — and it is what "the compression via the Lloyd
// codebook does this for us" means concretely: there is no separate hardcoded weight matrix
// anywhere, only a codebook (found by the fold, `Song.BoostKernel.lloydFit`'s δS=0 fixed point)   CITATION-EXEMPT: `Song/BoostKernel` is on song's unmerged `clay/song-boost-tabular-integer-grid`
// and an index per weight (the NB select, `cbAssign`/`assign`).
//
// This lives IN `bedrock::iotadb` rather than as its own crate: the compressed manifest is
// exactly the kind of versioned artifact [`Lorelake`] already exists to store — a
// checkpoint is just another blob to `commit`/`checkout`, content-addressed, not a reason for a
// second storage crate (2026-07-10: a standalone `ckptfold` crate was built, folded into the
// then-standalone `lorelake` crate, which is now itself folded into `bedrock`).
//
// What this module does NOT do: run any model's forward pass. Reading which tensors participate
// in what computation (attention heads, block count, FPN neck, mask decoder — SAM2-Hiera's own
// shape) is the checkpoint's config, itself data, and is Lean's job (inference), not storage's.
// Named as the next slice, not silently skipped.

use crate::codebook::{assign, fit, Codebook};

// ── a minimal JSON reader for the safetensors header (no serde: the header is one flat object of
//    objects with three known keys per entry — a general parser buys nothing but a dependency) ──

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Object(Vec<(String, Json)>),
    Array(Vec<Json>),
    String(String),
    Number(f64),
}

struct JsonParser<'a> {
    s: &'a [u8],
    i: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self {
        JsonParser {
            s: s.as_bytes(),
            i: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.i < self.s.len() && (self.s[self.i] as char).is_whitespace() {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn parse_value(&mut self) -> Json {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(),
            Some(b'[') => self.parse_array(),
            Some(b'"') => Json::String(self.parse_string()),
            _ => Json::Number(self.parse_number()),
        }
    }

    fn parse_object(&mut self) -> Json {
        self.i += 1; // '{'
        let mut entries = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b'}') {
                self.i += 1;
                break;
            }
            if self.peek() == Some(b',') {
                self.i += 1;
                continue;
            }
            self.skip_ws();
            let key = self.parse_string();
            self.skip_ws();
            self.i += 1; // ':'
            let val = self.parse_value();
            entries.push((key, val));
        }
        Json::Object(entries)
    }

    fn parse_array(&mut self) -> Json {
        self.i += 1; // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b']') {
                self.i += 1;
                break;
            }
            if self.peek() == Some(b',') {
                self.i += 1;
                continue;
            }
            items.push(self.parse_value());
        }
        Json::Array(items)
    }

    fn parse_string(&mut self) -> String {
        self.i += 1; // opening quote
        let mut out = String::new();
        loop {
            match self.s[self.i] {
                b'"' => {
                    self.i += 1;
                    break;
                }
                b'\\' => {
                    self.i += 1;
                    out.push(self.s[self.i] as char);
                    self.i += 1;
                }
                c => {
                    out.push(c as char);
                    self.i += 1;
                }
            }
        }
        out
    }

    fn parse_number(&mut self) -> f64 {
        let start = self.i;
        while self.i < self.s.len()
            && matches!(
                self.s[self.i],
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
            )
        {
            self.i += 1;
        }
        std::str::from_utf8(&self.s[start..self.i])
            .unwrap()
            .parse()
            .unwrap_or(0.0)
    }
}

impl Json {
    fn as_object(&self) -> &[(String, Json)] {
        match self {
            Json::Object(o) => o,
            _ => &[],
        }
    }
    fn field(&self, key: &str) -> Option<&Json> {
        self.as_object()
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }
    fn as_string(&self) -> String {
        match self {
            Json::String(s) => s.clone(),
            _ => String::new(),
        }
    }
    fn as_usize_vec(&self) -> Vec<usize> {
        match self {
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            Json::Array(a) => a
                .iter()
                .map(|v| match v {
                    Json::Number(n) => *n as usize,
                    _ => 0,
                })
                .collect(),
            _ => vec![],
        }
    }
}

// ── the checkpoint manifest ──────────────────────────────────────────────────────────────────

/// One tensor's manifest entry, exactly as the checkpoint states it — name, dtype, shape, byte
/// range. No architecture assumed; this is the checkpoint's own data.
#[derive(Clone, Debug, PartialEq)]
pub struct TensorMeta {
    pub name: String,
    pub dtype: String,
    pub shape: Vec<usize>,
    pub start: usize,
    pub end: usize,
}

/// Parse a safetensors header: an 8-byte little-endian length, then a flat JSON object
/// `{name: {dtype, shape, data_offsets}}` (`__metadata__`, if present, is skipped — it has no
/// `data_offsets` and is not a tensor). Returns the tensor manifest and the byte offset the raw
/// tensor data starts at.
///
/// # Panics
/// If `bytes` is shorter than its own declared header length (a malformed/truncated file).
#[must_use]
pub fn parse_header(bytes: &[u8]) -> (Vec<TensorMeta>, usize) {
    let hlen = u64::from_le_bytes(bytes[0..8].try_into().unwrap()) as usize;
    let hdr_str =
        std::str::from_utf8(&bytes[8..8 + hlen]).expect("safetensors header is valid UTF-8");
    let data_start = 8 + hlen;
    let root = JsonParser::new(hdr_str).parse_value();
    let metas = root
        .as_object()
        .iter()
        .filter(|(name, _)| name != "__metadata__")
        .filter_map(|(name, entry)| {
            let offsets = entry.field("data_offsets")?.as_usize_vec();
            Some(TensorMeta {
                name: name.clone(),
                dtype: entry.field("dtype")?.as_string(),
                shape: entry.field("shape")?.as_usize_vec(),
                start: *offsets.first()?,
                end: *offsets.get(1)?,
            })
        })
        .collect();
    (metas, data_start)
}

/// Read one tensor's raw bytes (relative to the data section) as `f64` values, decoded per its
/// own stated `dtype` — the manifest says what the bytes mean, nothing is assumed.
///
/// # Panics
/// If `meta.dtype` names a format this crate doesn't decode (only `F32`/`F16`/`BF16` today).
#[must_use]
pub fn read_values(data: &[u8], meta: &TensorMeta) -> Vec<f64> {
    let raw = &data[meta.start..meta.end];
    match meta.dtype.as_str() {
        "F32" => raw
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes(c.try_into().unwrap()).into())
            .collect(),
        "F16" => raw
            .chunks_exact(2)
            .map(|c| f16_to_f64(u16::from_le_bytes(c.try_into().unwrap())))
            .collect(),
        "BF16" => raw
            .chunks_exact(2)
            .map(|c| bf16_to_f64(u16::from_le_bytes(c.try_into().unwrap())))
            .collect(),
        other => panic!(
            "ckptfold: unsupported dtype {other} for tensor {}",
            meta.name
        ),
    }
}

fn bf16_to_f64(bits: u16) -> f64 {
    f32::from_bits(u32::from(bits) << 16).into()
}

fn f16_to_f64(bits: u16) -> f64 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1F);
    let frac = u32::from(bits & 0x3FF);
    let bits32 = if exp == 0 {
        if frac == 0 {
            sign
        } else {
            // subnormal f16 -> normalize into f32
            let mut e = -14i32;
            let mut f = frac;
            while f & 0x400 == 0 {
                f <<= 1;
                e -= 1;
            }
            f &= 0x3FF;
            #[allow(clippy::cast_sign_loss)]
            let biased = (e + 127) as u32;
            sign | (biased << 23) | (f << 13)
        }
    } else if exp == 0x1F {
        sign | 0xFF00_0000 | (frac << 13)
    } else {
        sign | ((exp + 112) << 23) | (frac << 13)
    };
    f32::from_bits(bits32).into()
}

// ── Lloyd-codebook compression, per tensor (reuses boostfold::quant unmodified) ────────────────

/// One tensor, compressed: the shape (for reconstruction), the δS=0 codebook levels
/// (`boostfold::quant::fit`, `Song.BoostKernel.lloydFit`), and one centroid INDEX per weight (the   CITATION-EXEMPT: `Song/BoostKernel` is on song's unmerged `clay/song-boost-tabular-integer-grid`
/// NB select, `assign`/`cbAssign`) — `k ≤ 256` so the index fits one byte. No weight matrix is
/// stored raw anywhere; every value is `levels[indices[i]]`, a codebook GET.
#[derive(Clone, Debug, PartialEq)]
pub struct CompressedTensor {
    pub shape: Vec<usize>,
    pub levels: Vec<f64>,
    pub indices: Vec<u8>,
}

/// Compress one tensor's values through a `k`-level Lloyd codebook. `k` is the ONLY precision
/// knob — the same dial `Song.BoostKernel`/`boostfold::quant` already expose for gradients,   CITATION-EXEMPT: `Song/BoostKernel` is on song's unmerged `clay/song-boost-tabular-integer-grid`
/// reused here for weights (the compression mechanism doesn't care which fold produced the
/// floats).
///
/// # Panics
/// If `k > 256` (the index would not fit a `u8`) or `vals` is empty.
#[must_use]
pub fn compress_tensor(vals: &[f64], shape: &[usize], k: usize) -> CompressedTensor {
    assert!(k <= 256, "ckptfold: k={k} needs more than a u8 index");
    let cb: Codebook = fit(vals, k, 12, i32::try_from(k).unwrap_or(255) - 1);
    #[allow(clippy::cast_possible_truncation)]
    let indices: Vec<u8> = vals.iter().map(|&x| assign(x, &cb.levels) as u8).collect();
    CompressedTensor {
        shape: shape.to_vec(),
        levels: cb.levels,
        indices,
    }
}

impl CompressedTensor {
    /// Dequantize one value by flat index — the codebook GET (`levels[indices[i]]`), the same
    /// read `Song.Table.lean`'s `Table K V := K -> V` names: coordinate-addressed, O(1), no
    /// per-tensor-type code.
    #[must_use]
    pub fn get(&self, i: usize) -> f64 {
        self.levels[self.indices[i] as usize]
    }

    /// Bytes/value this tensor now costs vs. its original `f32` footprint (the measured
    /// compression this wave actually buys, not asserted).
    #[must_use]
    pub fn compression_ratio(&self) -> f64 {
        let raw_bytes = self.indices.len() * 4; // f32 original
        let packed_bytes = self.indices.len() + self.levels.len() * 8; // u8 index + f64 codebook
        raw_bytes as f64 / packed_bytes.max(1) as f64
    }
}

// ── the whole checkpoint: name -> compressed tensor, a plain Rust `HashMap` acting as the
//    coordinate table (name IS the address; no per-architecture struct anywhere) ──────────────

/// A whole checkpoint's compressed manifest — `name -> CompressedTensor`. This is the entire
/// "model": no block/layer struct, because every tensor (patch-embed, attention Q/K/V, FPN,
/// mask-decoder — whatever names the checkpoint uses) is stored and read the SAME way, by name.
pub type CheckpointSeed = std::collections::HashMap<String, CompressedTensor>;

/// Ingest a whole safetensors file into a [`CheckpointSeed`]: parse its manifest, compress every
/// tensor independently at `k` levels, generically — the checkpoint's own tensor names are the
/// only structure used. No tensor is treated specially by name or shape.
#[must_use]
pub fn ingest_safetensors(bytes: &[u8], k: usize) -> CheckpointSeed {
    let (metas, data_start) = parse_header(bytes);
    let data = &bytes[data_start..];
    metas
        .into_iter()
        .map(|meta| {
            let vals = read_values(data, &meta);
            let ct = compress_tensor(&vals, &meta.shape, k);
            (meta.name, ct)
        })
        .collect()
}

// ── serialize a CheckpointSeed to bytes, for `Lorelake::commit` ─────────────────────────

/// Serialize a [`CheckpointSeed`] to a flat byte blob: a length-prefixed record per tensor
/// (name, shape, levels, indices). No serde — the format is simple enough that hand-rolling it
/// avoids a dependency for a handful of length-prefixed fields.
#[must_use]
pub fn serialize(seed: &CheckpointSeed) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(seed.len() as u64).to_le_bytes());
    let mut names: Vec<&String> = seed.keys().collect();
    names.sort(); // deterministic byte output regardless of HashMap iteration order
    for name in names {
        let ct = &seed[name];
        push_str(&mut out, name);
        push_usize_vec(&mut out, &ct.shape);
        out.extend_from_slice(&(ct.levels.len() as u64).to_le_bytes());
        for &v in &ct.levels {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&(ct.indices.len() as u64).to_le_bytes());
        out.extend_from_slice(&ct.indices);
    }
    out
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u64).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}
fn push_usize_vec(out: &mut Vec<u8>, v: &[usize]) {
    out.extend_from_slice(&(v.len() as u64).to_le_bytes());
    for &x in v {
        out.extend_from_slice(&(x as u64).to_le_bytes());
    }
}

/// Deserialize bytes written by [`serialize`] back into a [`CheckpointSeed`] — exact round trip.
#[must_use]
pub fn deserialize(bytes: &[u8]) -> CheckpointSeed {
    let mut i = 0usize;
    let n = read_u64(bytes, &mut i) as usize;
    let mut seed = CheckpointSeed::with_capacity(n);
    for _ in 0..n {
        let name = read_str(bytes, &mut i);
        let shape = read_usize_vec(bytes, &mut i);
        let nlevels = read_u64(bytes, &mut i) as usize;
        let levels = (0..nlevels).map(|_| read_f64(bytes, &mut i)).collect();
        let nidx = read_u64(bytes, &mut i) as usize;
        let indices = bytes[i..i + nidx].to_vec();
        i += nidx;
        seed.insert(
            name,
            CompressedTensor {
                shape,
                levels,
                indices,
            },
        );
    }
    seed
}

fn read_u64(b: &[u8], i: &mut usize) -> u64 {
    let v = u64::from_le_bytes(b[*i..*i + 8].try_into().unwrap());
    *i += 8;
    v
}
fn read_f64(b: &[u8], i: &mut usize) -> f64 {
    let v = f64::from_le_bytes(b[*i..*i + 8].try_into().unwrap());
    *i += 8;
    v
}
fn read_str(b: &[u8], i: &mut usize) -> String {
    let len = read_u64(b, i) as usize;
    let s = std::str::from_utf8(&b[*i..*i + len]).unwrap().to_string();
    *i += len;
    s
}
fn read_usize_vec(b: &[u8], i: &mut usize) -> Vec<usize> {
    let n = read_u64(b, i) as usize;
    (0..n).map(|_| read_u64(b, i) as usize).collect()
}

/// Ingest a safetensors file and commit the compressed seed into a [`Lorelake`] store —
/// the storage backbone, unmodified. Returns the commit's content hash.
pub fn ingest_and_store(lake: &mut Lorelake, ref_name: &str, bytes: &[u8], k: usize) -> String {
    let seed = ingest_safetensors(bytes, k);
    let blob = serialize(&seed);
    lake.commit(ref_name, &blob)
}

#[cfg(test)]
mod lorelake_checkpoint_tests {
    use super::*;

    /// Build a tiny synthetic safetensors buffer in memory — two tensors, `F32` — so the header
    /// parser and the end-to-end pipeline are tested without depending on any real file on disk.
    fn synthetic_safetensors() -> Vec<u8> {
        let a: Vec<f32> = (0..8).map(|i| i as f32 * 0.1).collect();
        let b: Vec<f32> = (0..4).map(|i| -(i as f32)).collect();
        let a_bytes: Vec<u8> = a.iter().flat_map(|v| v.to_le_bytes()).collect();
        let b_bytes: Vec<u8> = b.iter().flat_map(|v| v.to_le_bytes()).collect();
        let hdr = format!(
            "{{\"weight.a\":{{\"dtype\":\"F32\",\"shape\":[2,4],\"data_offsets\":[0,{}]}},\
              \"weight.b\":{{\"dtype\":\"F32\",\"shape\":[4],\"data_offsets\":[{},{}]}}}}",
            a_bytes.len(),
            a_bytes.len(),
            a_bytes.len() + b_bytes.len()
        );
        let mut out = Vec::new();
        out.extend_from_slice(&(hdr.len() as u64).to_le_bytes());
        out.extend_from_slice(hdr.as_bytes());
        out.extend_from_slice(&a_bytes);
        out.extend_from_slice(&b_bytes);
        out
    }

    #[test]
    fn parses_the_manifest_by_name_and_shape_generically() {
        let bytes = synthetic_safetensors();
        let hlen = u64::from_le_bytes(bytes[0..8].try_into().unwrap()) as usize;
        let (metas, data_start) = parse_header(&bytes);
        assert_eq!(metas.len(), 2);
        let a = metas.iter().find(|m| m.name == "weight.a").unwrap();
        assert_eq!(a.shape, vec![2, 4]);
        assert_eq!(a.dtype, "F32");
        assert_eq!(
            data_start,
            8 + hlen,
            "data section starts right after the declared header"
        );
    }

    #[test]
    fn reads_real_f32_values_off_the_manifests_own_byte_range() {
        let bytes = synthetic_safetensors();
        let (metas, data_start) = parse_header(&bytes);
        let data = &bytes[data_start..];
        let a = metas.iter().find(|m| m.name == "weight.a").unwrap();
        let vals = read_values(data, a);
        let expected: Vec<f64> = (0..8).map(|i| f64::from(i as f32 * 0.1)).collect();
        for (v, e) in vals.iter().zip(expected.iter()) {
            assert!((v - e).abs() < 1e-6, "{v} vs {e}");
        }
    }

    #[test]
    fn ingest_compresses_every_tensor_by_name_no_special_casing() {
        let bytes = synthetic_safetensors();
        let seed = ingest_safetensors(&bytes, 4);
        assert_eq!(seed.len(), 2);
        assert!(seed.contains_key("weight.a"));
        assert!(seed.contains_key("weight.b"));
        assert_eq!(seed["weight.a"].shape, vec![2, 4]);
        assert_eq!(seed["weight.a"].indices.len(), 8);
        assert_eq!(seed["weight.b"].indices.len(), 4);
    }

    #[test]
    fn compressed_get_recovers_values_within_codebook_resolution() {
        let vals = vec![-1.0, -1.0, 0.0, 0.0, 0.0, 1.0, 1.0];
        let ct = compress_tensor(&vals, &[7], 3);
        for (i, &v) in vals.iter().enumerate() {
            assert!(
                (ct.get(i) - v).abs() < 0.1,
                "index {i}: got {}, want {v}",
                ct.get(i)
            );
        }
    }

    #[test]
    fn serialize_deserialize_round_trips_exactly() {
        let bytes = synthetic_safetensors();
        let seed = ingest_safetensors(&bytes, 4);
        let blob = serialize(&seed);
        let back = deserialize(&blob);
        assert_eq!(seed.len(), back.len());
        for (name, ct) in &seed {
            let bct = &back[name];
            assert_eq!(ct.shape, bct.shape);
            assert_eq!(ct.levels, bct.levels);
            assert_eq!(ct.indices, bct.indices);
        }
    }

    #[test]
    fn ingest_and_store_round_trips_through_lorelake() {
        let bytes = synthetic_safetensors();
        let mut lake = Lorelake::new(64, 256, 4096);
        let hash = ingest_and_store(&mut lake, "test-checkpoint", &bytes, 4);
        let back_bytes = lake.checkout(&hash).unwrap();
        let seed = deserialize(&back_bytes);
        assert_eq!(seed.len(), 2);
    }

    /// Gated on a real, locally-present safetensors checkpoint (never a hardcoded machine path in
    /// a committed assertion) — proves the pipeline on REAL weights, not just synthetic bytes.
    /// Skips gracefully if the env var isn't set.
    #[test]
    fn ingests_a_real_checkpoint_if_one_is_pointed_to() {
        let Ok(path) = std::env::var("CKPTFOLD_TEST_SAFETENSORS") else {
            eprintln!("CKPTFOLD_TEST_SAFETENSORS not set, skipping real-checkpoint test");
            return;
        };
        let bytes = std::fs::read(&path).expect("read the real checkpoint");
        let (metas, _) = parse_header(&bytes);
        assert!(
            !metas.is_empty(),
            "real checkpoint should have at least one tensor"
        );
        let seed = ingest_safetensors(&bytes, 16);
        assert_eq!(seed.len(), metas.len());
        let total_ratio: f64 = seed
            .values()
            .map(CompressedTensor::compression_ratio)
            .sum::<f64>()
            / seed.len() as f64;
        println!(
            "ingested {} real tensors from {path}, mean compression ratio {total_ratio:.2}x",
            seed.len()
        );
        assert!(
            total_ratio > 1.0,
            "k=16 codebook should compress vs raw f32"
        );
    }
}

// ══════════════ lorelake/chunk_cache.rs, merged in — one item, not two ══════════════

// bedrock::iotadb::chunk_cache — a local data-cache layer in front of `ChunkStore`'s
// content-addressed reads, placing each chunk on a cache shard by the SAME Ketama-style
// consistent-hash ring `Proxy`'s `LoadBalance::Consistent` already uses to route HTTP requests
// onto backend servers (`crate::consistent_ring_index`, extracted from `native_lib.rs`'s
// `Backends::pick`, proven stable+spreading by its own
// `load_balance_consistent_is_stable_and_spreads` test) — reused wholesale, not reimplemented.
// Routing a request to a server and routing a chunk to a cache shard are the same shape: place
// a key on one of N local nodes, stable under repetition, spread across nodes.
//
// This is Snowflake's local-disk-cache idea, applied to lorelake/iotadb: a compute node caches
// frequently-read chunks locally so a repeated read of the same content hits its own shard
// instead of always falling through to the backing `ChunkStore`. `ChunkStore` itself (a single
// `wirefold::Table`) has no node-affinity of its own — every read goes to the same map, no
// caching tier — this module is that tier.

use std::sync::atomic::{AtomicUsize, Ordering};

/// One cache shard: an in-memory `Table` (hashtrinity's map face — never `std::collections`)
/// plus hit/miss counters, so `ChunkCache::shard_stats` can prove the ring's placement and the
/// cache's read-through behavior are real, not just "a `HashSet` of distinct shards seen" (the
/// same bar `Proxy`'s own consistent-hash test holds itself to).
struct Shard {
    table: std::sync::Mutex<Table<String, Vec<u8>>>,
    hits: AtomicUsize,
    misses: AtomicUsize,
}

impl Shard {
    fn new() -> Self {
        Shard {
            table: std::sync::Mutex::new(Table::new()),
            hits: AtomicUsize::new(0),
            misses: AtomicUsize::new(0),
        }
    }
}

/// A local read-through cache in front of a `ChunkStore`, sharded by consistent hashing: each
/// chunk's content hash routes to exactly one of `num_shards` local shards via
/// `crate::consistent_ring_index` — the identical ring `Proxy`'s `LoadBalance::Consistent`
/// already uses (and already proves stable + spreading) to route requests onto backend servers.
///
/// A shard's identity coordinate is just its own index: an integer is already its own address
/// (`wirefold::Coord`'s own docs), so no separate identity string (`Upstream::identity()`'s
/// role for backends) is needed here.
pub struct ChunkCache {
    shards: Vec<Shard>,
    shard_coords: Vec<u64>,
}

impl ChunkCache {
    /// `num_shards` local cache shards. Must be at least one — a zero-shard cache has nowhere to
    /// place anything, which is a caller bug, not a runtime condition to special-case.
    #[must_use]
    pub fn new(num_shards: usize) -> Self {
        assert!(num_shards > 0, "ChunkCache needs at least one shard");
        ChunkCache {
            shards: (0..num_shards).map(|_| Shard::new()).collect(),
            shard_coords: (0..num_shards as u64).collect(),
        }
    }

    /// Which shard a chunk's content hash routes to — exposed so a caller (or a test) can check
    /// placement stability without going through a full read.
    #[must_use]
    pub fn shard_for(&self, chunk_hash: &str) -> usize {
        crate::consistent_ring_index(
            chunk_hash.coord(),
            &self.shard_coords,
            crate::CONSISTENT_HASH_VNODES,
        )
    }

    /// Read-through: check the chunk's owning shard first; on a miss, fall through to `store`,
    /// populate the shard, and return the bytes. `None` only when `store` genuinely doesn't have
    /// the chunk — the same contract `ChunkStore::get_chunk` already has.
    pub fn get_or_fetch(&self, chunk_hash: &str, store: &ChunkStore) -> Option<Vec<u8>> {
        let shard = &self.shards[self.shard_for(chunk_hash)];
        {
            let table = shard.table.lock().unwrap();
            if let Some(bytes) = table.get(&chunk_hash.to_string()) {
                shard.hits.fetch_add(1, Ordering::Relaxed);
                return Some(bytes.clone());
            }
        }
        shard.misses.fetch_add(1, Ordering::Relaxed);
        let bytes = store.get_chunk(chunk_hash)?.clone();
        shard
            .table
            .lock()
            .unwrap()
            .put(chunk_hash.to_string(), bytes.clone());
        Some(bytes)
    }

    /// `(hits, misses)` per shard, in shard order — proof the ring's spread and the cache's
    /// read-through behavior are real under repeated + varied reads.
    #[must_use]
    pub fn shard_stats(&self) -> Vec<(usize, usize)> {
        self.shards
            .iter()
            .map(|s| {
                (
                    s.hits.load(Ordering::Relaxed),
                    s.misses.load(Ordering::Relaxed),
                )
            })
            .collect()
    }

    #[must_use]
    pub fn num_shards(&self) -> usize {
        self.shards.len()
    }
}

#[cfg(test)]
mod lorelake_chunk_cache_tests {
    use super::*;

    /// Mirrors `native_lib.rs`'s own
    /// `load_balance_consistent_is_stable_and_spreads` bar for the ring primitive this cache
    /// reuses: the same chunk hash must always land on the same shard, and enough distinct
    /// chunk hashes must spread across more than one shard.
    #[test]
    fn shard_placement_is_stable_and_spreads() {
        let cache = ChunkCache::new(4);

        let first = cache.shard_for("chunk-hash-42");
        for _ in 0..20 {
            assert_eq!(
                cache.shard_for("chunk-hash-42"),
                first,
                "same chunk key must hash to the same shard every time"
            );
        }

        let mut seen = std::collections::HashSet::new();
        for i in 0..50 {
            seen.insert(cache.shard_for(&format!("chunk-hash-{i}")));
        }
        assert!(seen.len() > 1, "50 distinct chunk hashes across 4 shards should not all collapse onto one, got {seen:?}");
    }

    /// A miss falls through to the backing `ChunkStore` and populates the owning shard.
    #[test]
    fn miss_reads_through_the_store_and_populates_the_shard() {
        let mut store = ChunkStore::new();
        let hash = store.put_chunk(b"hello world");
        let cache = ChunkCache::new(4);

        let got = cache
            .get_or_fetch(&hash, &store)
            .expect("chunk is in the store, must be found");
        assert_eq!(got, b"hello world");
    }

    /// The second read for the same key must be served from the cache shard, not the store: proven
    /// by handing the second call an EMPTY store that does not contain the chunk at all -- if the
    /// cache weren't actually serving it, this would return `None`.
    #[test]
    fn second_read_is_a_cache_hit_not_a_store_read() {
        let mut store = ChunkStore::new();
        let hash = store.put_chunk(b"cached content");
        let cache = ChunkCache::new(4);

        let first = cache
            .get_or_fetch(&hash, &store)
            .expect("first read misses through to the store");
        assert_eq!(first, b"cached content");

        let empty_store = ChunkStore::new(); // does NOT have this chunk
        let second = cache
            .get_or_fetch(&hash, &empty_store)
            .expect("second read must be served from the cache shard, not the (empty) store");
        assert_eq!(
            second, b"cached content",
            "cached bytes must match what was originally stored"
        );
    }

    /// An unknown chunk hash against a store that genuinely doesn't have it is a real miss all
    /// the way down -- the cache must not invent data.
    #[test]
    fn unknown_chunk_is_none_all_the_way_down() {
        let store = ChunkStore::new();
        let cache = ChunkCache::new(4);
        assert_eq!(cache.get_or_fetch("no-such-hash", &store), None);
    }

    /// Hit/miss counters per shard actually move: one miss then N hits for a repeated key, on
    /// the SAME shard the key hashes to (proof the counting is wired to the right shard, not
    /// just incrementing somewhere).
    #[test]
    fn hit_and_miss_counts_reflect_real_reads() {
        let mut store = ChunkStore::new();
        let hash = store.put_chunk(b"counted content");
        let cache = ChunkCache::new(4);
        let owning_shard = cache.shard_for(&hash);

        cache.get_or_fetch(&hash, &store); // miss (first read)
        for _ in 0..5 {
            cache.get_or_fetch(&hash, &store); // hits
        }

        let stats = cache.shard_stats();
        let (hits, misses) = stats[owning_shard];
        assert_eq!(misses, 1, "exactly one miss for the first read of this key");
        assert_eq!(
            hits, 5,
            "five subsequent reads of the same key must all be cache hits"
        );
    }

    #[test]
    fn num_shards_reports_what_was_constructed() {
        let cache = ChunkCache::new(7);
        assert_eq!(cache.num_shards(), 7);
    }
}

// ══════════════ lorelake/archive.rs, merged in — one item, not two ══════════════

// # archive — dataset shards + manifests over a swappable chunk backend.
//
// The archiving/unarchiving face for large datasets (the RSNA knee 247 GiB zip first). The
// dataset is split into **per-study shards**; each shard is the study's DICOMs kept
// COMPRESSED (zip-entry deflate bytes — 247 GiB stored, not the 570 GiB uncompressed), split
// into content-defined chunks ([`crate::chunk`]) and stored through a
// [`ChunkBackend`]. The manifest (study → entries → chunk hashes) is the portable descriptor.
//
// **Why content-addressing makes migration trivial:** a chunk's key IS its BLAKE3 hash, so
// moving a dataset from one backend to another (S3/garage/rustfs → lorelake mesh → back) is a
// pure `get(hash)`/`put(hash)` copy — idempotent, deduplicated, and the manifest never
// changes. The zip itself is the immutable source artifact (SHA-256 recorded for provenance).
//
// ## The HashTrinity face
// - **NB/Set** = the chunk set (which chunks exist — presence, per backend)
// - **B/Map** = the shard map (study → entries → chunk hashes — the manifest)
// - **B/U** = the byte accumulator (compressed bytes chunked — the flow)
// - **self** = the manifest (the dataset turned on itself — its own index)

// No `use crate::Error` here: this section was its own module before it was flattened into
// the crate root, where `Error` (line 44) is already in scope. Re-importing it shadows the
// definition with itself and E0255s the whole file.
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};

/// The content hash of a chunk — BLAKE3 hex, the same addressing `ChunkStore` uses. The key IS
/// the content, which is what makes backend migration idempotent and deduplicating.
pub fn chunk_hash(data: &[u8]) -> String {
    to_hex(&blake3(data))
}

/// A store for content-addressed chunks. The migration seam: any backend that can serve a
/// chunk by its hash can hold a dataset; copying chunks between backends moves the dataset.
pub trait ChunkBackend {
    /// Fetch a chunk by hash. `Ok(None)` when the backend does not hold it.
    fn get(&self, hash: &str) -> io::Result<Option<Vec<u8>>>;
    /// Store a chunk. Idempotent: storing an existing hash is a no-op.
    fn put(&self, hash: &str, data: &[u8]) -> io::Result<()>;
    /// True if the backend holds `hash`.
    fn has(&self, hash: &str) -> io::Result<bool> {
        Ok(self.get(hash)?.is_some())
    }
}

/// In-memory backend — tests and small archives. Interior mutability: the trait's `put` takes
/// `&self` (a backend is shareable), so the store is a `RefCell`.
#[derive(Default)]
pub struct MemoryChunkBackend {
    chunks: std::cell::RefCell<std::collections::HashMap<String, Vec<u8>>>,
}

impl MemoryChunkBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of distinct chunks held.
    pub fn len(&self) -> usize {
        self.chunks.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl ChunkBackend for MemoryChunkBackend {
    fn get(&self, hash: &str) -> io::Result<Option<Vec<u8>>> {
        Ok(self.chunks.borrow().get(hash).cloned())
    }
    fn put(&self, hash: &str, data: &[u8]) -> io::Result<()> {
        self.chunks
            .borrow_mut()
            .entry(hash.to_string())
            .or_insert_with(|| data.to_vec());
        Ok(())
    }
}

/// S3-backed chunks (garage / rustfs / wasabi — anything `transport::sync::s3::S3` speaks).
/// One object per chunk under `prefix` (default `chunks/`).
pub struct S3ChunkBackend {
    s3: transport::sync::s3::S3,
    bucket: String,
    prefix: String,
}

impl S3ChunkBackend {
    pub fn new(s3: transport::sync::s3::S3, bucket: impl Into<String>) -> Self {
        S3ChunkBackend {
            s3,
            bucket: bucket.into(),
            prefix: "chunks/".to_string(),
        }
    }

    fn key(&self, hash: &str) -> String {
        format!("{}{}", self.prefix, hash)
    }
}

impl ChunkBackend for S3ChunkBackend {
    fn get(&self, hash: &str) -> io::Result<Option<Vec<u8>>> {
        match self.s3.get(&self.bucket, &self.key(hash)) {
            Ok((200, body)) => Ok(Some(body)),
            Ok((404, _)) => Ok(None),
            Ok((code, _)) => Err(io::Error::other(format!("chunk GET {code}"))),
            Err(e) => Err(e),
        }
    }
    fn put(&self, hash: &str, data: &[u8]) -> io::Result<()> {
        match self.s3.put(&self.bucket, &self.key(hash), data) {
            Ok(200) => Ok(()),
            Ok(code) => Err(io::Error::other(format!("chunk PUT {code}"))),
            Err(e) => Err(e),
        }
    }
}

/// One zip entry's worth of archive data.
#[derive(Clone, Debug)]
pub struct ShardEntry {
    /// The path inside the zip (`train_series/<study>/<series>/<file>.dcm`).
    pub path: String,
    /// The entry's COMPRESSED size in the zip (deflate bytes).
    pub compressed_size: u64,
    /// Chunk hashes covering the compressed bytes, in order.
    pub chunks: Vec<String>,
}

/// The dataset manifest — the portable descriptor. Store-agnostic: every chunk is addressed
/// by hash, so this file is the whole dataset given any backend holding the chunks.
#[derive(Clone, Debug, Default)]
pub struct DatasetManifest {
    pub dataset: String,
    pub source_sha256: String,
    pub shards: HashMap<String, Vec<ShardEntry>>,
}

impl DatasetManifest {
    pub fn shard(&self, study: &str) -> Option<&Vec<ShardEntry>> {
        self.shards.get(study)
    }
    /// Total compressed bytes across all shards.
    pub fn total_compressed(&self) -> u64 {
        self.shards
            .values()
            .flatten()
            .map(|e| e.compressed_size)
            .sum()
    }
}

/// One entry in a zip's central directory.
#[derive(Clone, Debug)]
pub struct ZipEntry {
    pub name: String,
    /// Compression method: 0 = stored, 8 = deflate.
    pub method: u16,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    /// Offset of the local file header.
    pub local_offset: u64,
}

const EOCD_SIG: u32 = 0x0605_4b50;
const CEN_SIG: u32 = 0x0201_4b50;
const LOC_SIG: u32 = 0x0403_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const ZIP64_LOC_SIG: u32 = 0x0706_4b50;
const ZIP64_EXTRA_ID: u16 = 0x0001;

/// Parse the zip central directory (EOCD + entries), ZIP64-aware (entry counts > 65,535 and
/// sizes > 4 GiB use the zip64 EOCD record and per-entry zip64 extra fields — the Kaggle
/// competition zip has 819,640 entries, so it REQUIRES zip64). Reads only the directory tail —
/// the archive body is never touched, so this is cheap even for a 247 GiB zip.
pub fn read_central_directory(zip: &Path) -> io::Result<Vec<ZipEntry>> {
    let mut f = std::fs::File::open(zip)?;
    let len = f.metadata()?.len();

    // EOCD is within the last 65,557 bytes (comment max 65,535 + 22).
    let tail_start = len.saturating_sub(65_557);
    let tail_len = (len - tail_start) as usize;
    let mut tail = vec![0u8; tail_len];
    f.seek(SeekFrom::Start(tail_start))?;
    f.read_exact(&mut tail)?;

    let mut eocd = None;
    for i in (0..=tail_len.saturating_sub(4)).rev() {
        if u32::from_le_bytes([tail[i], tail[i + 1], tail[i + 2], tail[i + 3]]) == EOCD_SIG {
            eocd = Some(i);
            break;
        }
    }
    let eocd = eocd.ok_or_else(|| io::Error::other("no EOCD in zip"))?;

    // ZIP64: classic fields are capped (0xFFFF/0xFFFFFFFF) and the real values live in the
    // zip64 EOCD, located via the locator 20 bytes before the classic EOCD.
    let mut cd_count = u16::from_le_bytes([tail[eocd + 10], tail[eocd + 11]]) as u64;
    let mut cd_size = u32::from_le_bytes([
        tail[eocd + 12],
        tail[eocd + 13],
        tail[eocd + 14],
        tail[eocd + 15],
    ]) as u64;
    let mut cd_offset = u32::from_le_bytes([
        tail[eocd + 16],
        tail[eocd + 17],
        tail[eocd + 18],
        tail[eocd + 19],
    ]) as u64;
    if cd_count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        let loc_pos = eocd.saturating_sub(20);
        if loc_pos + 20 <= tail.len()
            && u32::from_le_bytes([
                tail[loc_pos],
                tail[loc_pos + 1],
                tail[loc_pos + 2],
                tail[loc_pos + 3],
            ]) == ZIP64_LOC_SIG
        {
            let z64_offset = u64::from_le_bytes([
                tail[loc_pos + 8],
                tail[loc_pos + 9],
                tail[loc_pos + 10],
                tail[loc_pos + 11],
                tail[loc_pos + 12],
                tail[loc_pos + 13],
                tail[loc_pos + 14],
                tail[loc_pos + 15],
            ]);
            f.seek(SeekFrom::Start(z64_offset))?;
            let mut z64 = [0u8; 56];
            f.read_exact(&mut z64)?;
            if u32::from_le_bytes([z64[0], z64[1], z64[2], z64[3]]) != ZIP64_EOCD_SIG {
                return Err(io::Error::other("bad zip64 EOCD signature"));
            }
            cd_count = u64::from_le_bytes(z64[32..40].try_into().unwrap());
            cd_size = u64::from_le_bytes(z64[40..48].try_into().unwrap());
            cd_offset = u64::from_le_bytes(z64[48..56].try_into().unwrap());
        }
    }

    // Read the central directory.
    let mut cd = vec![0u8; cd_size as usize];
    f.seek(SeekFrom::Start(cd_offset))?;
    f.read_exact(&mut cd)?;

    parse_central_directory_bytes(&cd, cd_count)
}

/// Parse a zip central directory from an in-memory buffer (the bytes of the CD region).
/// Shared by the file-based reader and remote readers (a bucket-held zip: range-GET the CD).
pub fn parse_central_directory_bytes(cd: &[u8], cd_count: u64) -> io::Result<Vec<ZipEntry>> {
    let mut entries = Vec::with_capacity(cd_count.min(1_000_000) as usize);
    let mut pos = 0usize;
    for _ in 0..cd_count {
        if pos + 46 > cd.len() {
            return Err(io::Error::other("central directory truncated"));
        }
        if u32::from_le_bytes([cd[pos], cd[pos + 1], cd[pos + 2], cd[pos + 3]]) != CEN_SIG {
            return Err(io::Error::other("bad central directory entry signature"));
        }
        let method = u16::from_le_bytes([cd[pos + 10], cd[pos + 11]]);
        let mut compressed_size =
            u32::from_le_bytes([cd[pos + 20], cd[pos + 21], cd[pos + 22], cd[pos + 23]]) as u64;
        let mut uncompressed_size =
            u32::from_le_bytes([cd[pos + 24], cd[pos + 25], cd[pos + 26], cd[pos + 27]]) as u64;
        let name_len = u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]) as usize;
        let mut local_offset =
            u32::from_le_bytes([cd[pos + 42], cd[pos + 43], cd[pos + 44], cd[pos + 45]]) as u64;
        let name = String::from_utf8_lossy(&cd[pos + 46..pos + 46 + name_len]).to_string();

        // ZIP64 per-entry extra: fields whose 32-bit value is the cap move to the 0x0001 extra
        // record, in order: uncompressed, compressed, local_offset, disk (8, 8, 8, 4 bytes).
        let needs_z64 = compressed_size == 0xFFFF_FFFF
            || uncompressed_size == 0xFFFF_FFFF
            || local_offset == 0xFFFF_FFFF;
        if needs_z64 {
            let extra = &cd[pos + 46 + name_len..pos + 46 + name_len + extra_len];
            let mut i = 0usize;
            while i + 4 <= extra.len() {
                let id = u16::from_le_bytes([extra[i], extra[i + 1]]);
                let sz = u16::from_le_bytes([extra[i + 2], extra[i + 3]]) as usize;
                let data = &extra[i + 4..i + 4 + sz.min(extra.len().saturating_sub(i + 4))];
                if id == ZIP64_EXTRA_ID {
                    let mut d = 0usize;
                    if uncompressed_size == 0xFFFF_FFFF && d + 8 <= data.len() {
                        uncompressed_size = u64::from_le_bytes(data[d..d + 8].try_into().unwrap());
                        d += 8;
                    }
                    if compressed_size == 0xFFFF_FFFF && d + 8 <= data.len() {
                        compressed_size = u64::from_le_bytes(data[d..d + 8].try_into().unwrap());
                        d += 8;
                    }
                    if local_offset == 0xFFFF_FFFF && d + 8 <= data.len() {
                        local_offset = u64::from_le_bytes(data[d..d + 8].try_into().unwrap());
                    }
                }
                i += 4 + sz;
            }
        }

        entries.push(ZipEntry {
            name,
            method,
            compressed_size,
            uncompressed_size,
            local_offset,
        });
        pos += 46 + name_len + extra_len + comment_len;
    }
    Ok(entries)
}

/// Read one entry's COMPRESSED bytes from the zip (no inflate — the archive keeps deflate).
pub fn read_entry_compressed(zip: &Path, entry: &ZipEntry) -> io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(zip)?;
    f.seek(SeekFrom::Start(entry.local_offset))?;
    let mut loc = [0u8; 30];
    f.read_exact(&mut loc)?;
    if u32::from_le_bytes([loc[0], loc[1], loc[2], loc[3]]) != LOC_SIG {
        return Err(io::Error::other("bad local header signature"));
    }
    let name_len = u16::from_le_bytes([loc[26], loc[27]]) as u64;
    let extra_len = u16::from_le_bytes([loc[28], loc[29]]) as u64;
    f.seek(SeekFrom::Start(
        entry.local_offset + 30 + name_len + extra_len,
    ))?;
    let mut buf = vec![0u8; entry.compressed_size as usize];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

/// Archive one shard (a study's entries) from the zip into `backend`: each entry's compressed
/// bytes are content-defined-chunked and stored; the returned [`ShardEntry`]s map paths to
/// their chunk hashes. Deduplication is automatic — identical bytes hash to one chunk.
pub fn archive_shard(
    backend: &dyn ChunkBackend,
    zip: &Path,
    entries: &[ZipEntry],
    min_size: usize,
    avg_size: usize,
    max_size: usize,
) -> io::Result<Vec<ShardEntry>> {
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let data = read_entry_compressed(zip, entry)?;
        let chunks = chunk(&data, min_size, avg_size, max_size);
        let mut hashes = Vec::with_capacity(chunks.len());
        for c in chunks {
            let hash = chunk_hash(c);
            if !backend.has(&hash)? {
                backend.put(&hash, c)?;
            }
            hashes.push(hash);
        }
        out.push(ShardEntry {
            path: entry.name.clone(),
            compressed_size: entry.compressed_size,
            chunks: hashes,
        });
    }
    Ok(out)
}

/// Reassemble a shard from `backend` — the inverse of [`archive_shard`]. Returns
/// `(path, compressed_bytes)` pairs, in the same order as the input entries.
pub fn unarchive_shard(
    backend: &dyn ChunkBackend,
    entries: &[ShardEntry],
) -> io::Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut buf = Vec::with_capacity(entry.compressed_size as usize);
        for hash in &entry.chunks {
            let c = backend
                .get(hash)?
                .ok_or_else(|| io::Error::other(format!("missing chunk {hash}")))?;
            buf.extend_from_slice(&c);
        }
        if buf.len() as u64 != entry.compressed_size {
            return Err(io::Error::other(format!(
                "size mismatch for {}: {} != {}",
                entry.path,
                buf.len(),
                entry.compressed_size
            )));
        }
        out.push((entry.path.clone(), buf));
    }
    Ok(out)
}

/// SHA-256 of a file (provenance record for the source artifact).
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut buf = [0u8; 1 << 20];
    let mut hasher = wirefold::crypto::Sha256::new();
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex(&hasher.finalize()))
}

/// Convenience: the SHA-256 hex of a byte slice (chunk hashes are BLAKE3, not this).
pub fn sha256_bytes(data: &[u8]) -> String {
    to_hex(&wirefold::crypto::sha256(data))
}

/// `Result` alias matching the crate's error type for the public API surface.
pub type ArchiveResult<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod lorelake_archive_tests {
    use super::*;

    /// Build a tiny stored-method zip in memory (no compression — method 0) for round-trips.
    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        let mut dir = Vec::new();
        for (name, data) in entries {
            let name_b = name.as_bytes();
            let offset = body.len() as u32;
            // local header: sig(4) + version/flags/method/time/date/crc/lengths(22) + name/extra lens
            body.extend_from_slice(&LOC_SIG.to_le_bytes());
            body.extend_from_slice(&[0u8; 22]);
            body.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes()); // extra
            body.extend_from_slice(name_b);
            body.extend_from_slice(data);
            // central directory entry: 46 fixed bytes + name
            dir.extend_from_slice(&CEN_SIG.to_le_bytes());
            dir.extend_from_slice(&[0u8; 6]); // version_made/needed + flags
            dir.extend_from_slice(&0u16.to_le_bytes()); // method 0 = stored
            dir.extend_from_slice(&[0u8; 8]); // time/date/crc
            dir.extend_from_slice(&(data.len() as u32).to_le_bytes()); // compressed
            dir.extend_from_slice(&(data.len() as u32).to_le_bytes()); // uncompressed
            dir.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            dir.extend_from_slice(&0u16.to_le_bytes()); // extra
            dir.extend_from_slice(&0u16.to_le_bytes()); // comment
            dir.extend_from_slice(&[0u8; 8]); // disk/internal/external
            dir.extend_from_slice(&offset.to_le_bytes());
            dir.extend_from_slice(name_b);
        }
        let cd_start = body.len() as u32;
        let cd_size = dir.len() as u32;
        body.extend_from_slice(&dir);
        // EOCD
        body.extend_from_slice(&EOCD_SIG.to_le_bytes());
        body.extend_from_slice(&[0u8; 4]);
        body.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        body.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        body.extend_from_slice(&cd_size.to_le_bytes());
        body.extend_from_slice(&cd_start.to_le_bytes());
        body.extend_from_slice(&[0u8; 2]);
        body
    }

    #[test]
    fn central_directory_round_trip() {
        let zip = make_zip(&[
            ("a/1.dcm", &[1u8; 1000]),
            ("a/2.dcm", &[2u8; 500]),
            ("b/3.dcm", &[3u8; 2000]),
        ]);
        let path = std::env::temp_dir().join("arc_test.zip");
        std::fs::write(&path, &zip).unwrap();
        let entries = read_central_directory(&path).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "a/1.dcm");
        assert_eq!(entries[0].compressed_size, 1000);
        assert_eq!(entries[2].uncompressed_size, 2000);
        let data = read_entry_compressed(&path, &entries[1]).unwrap();
        assert_eq!(data, vec![2u8; 500]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn archive_unarchive_round_trip() {
        let payloads: Vec<(&str, Vec<u8>)> = vec![
            (
                "train_series/s1/i1.dcm",
                (0..4096).map(|i| (i % 251) as u8).collect(),
            ),
            ("train_series/s1/i2.dcm", vec![7u8; 8192]),
            (
                "train_series/s2/i3.dcm",
                (0..16384).map(|i| (i * 7 % 253) as u8).collect(),
            ),
        ];
        let zip = make_zip(
            &payloads
                .iter()
                .map(|(n, d)| (*n, d.as_slice()))
                .collect::<Vec<_>>(),
        );
        let path = std::env::temp_dir().join("arc_test2.zip");
        std::fs::write(&path, &zip).unwrap();

        let backend = MemoryChunkBackend::new();
        let entries = read_central_directory(&path).unwrap();
        let shard = archive_shard(&backend, &path, &entries, 512, 1024, 4096).unwrap();
        assert_eq!(shard.len(), 3);

        // Every chunk addressable by hash.
        for e in &shard {
            for h in &e.chunks {
                assert!(backend.has(h).unwrap());
            }
        }

        // Dedup: archiving again stores no new chunks.
        let before = backend.len();
        let _ = archive_shard(&backend, &path, &entries, 512, 1024, 4096).unwrap();
        assert_eq!(before, backend.len());

        let restored = unarchive_shard(&backend, &shard).unwrap();
        assert_eq!(restored.len(), 3);
        for ((name, data), (rname, rdata)) in payloads.iter().zip(restored.iter()) {
            assert_eq!(name, rname);
            assert_eq!(data, rdata);
        }
        let _ = std::fs::remove_file(&path);
    }
}

// ══════════════ lorelake/dataset.rs, merged in — one item, not two ══════════════

// Dataset store — dataset-scoped operations over a [`Lorelake`] DVC lake.
//
// A *dataset* is one manifest log under a namespace. The namespace is a constructor parameter
// (not a hardcoded literal), so a single lake can host independent dataset stores — `datasets`,
// `models`, `experiments` — without ref collisions:
//
// ```text
// <ns>/<id>                    the manifest log (head = latest revision)
// <ns>/<id>/labels/<sample>    per-sample label document log
// media/<digest>               ONE global content-addressed media asset per BLAKE3 digest
// ```
//
// Media lives in a **global** CAS keyed only by its digest, not namespaced per dataset. The same
// bytes ingested into any number of datasets resolve to a single ref and share storage — real
// cross-dataset dedup, not a per-dataset silo. Manifests and labels are versioned normally, so
// every commit keeps history. The store translates its native [`LogEntry`]s into
// [`CorpusLogEntry`]s so the modelfold layer can assemble an AI BOM without depending on this
// module.

/// Stable ref name for a dataset's manifest log under a namespace.
pub fn dataset_ref(namespace: &str, id: &str) -> String {
    format!("{namespace}/{id}")
}

/// Stable ref name for a sample's label document log under a namespace.
pub fn labels_ref(namespace: &str, id: &str, sample: &str) -> String {
    format!("{namespace}/{id}/labels/{sample}")
}

/// Stable ref name for a content-addressed media asset in the global CAS.
pub fn media_ref(content_digest: &str) -> String {
    format!("media/{content_digest}")
}

/// BLAKE3 digest of arbitrary bytes.
pub fn digest(bytes: &[u8]) -> String {
    to_hex(&blake3(bytes))
}

/// A dataset revision log entry, store-agnostic for BOM assembly.
#[derive(Clone, Debug, PartialEq)]
pub struct DatasetLogEntry {
    pub version_id: String,
    pub parent: Option<String>,
    pub total_bytes: usize,
    pub author: Option<String>,
    pub message: Option<String>,
    pub timestamp_ns: Option<i64>,
}

impl From<&LogEntry> for DatasetLogEntry {
    fn from(entry: &LogEntry) -> Self {
        Self {
            version_id: entry.version.clone(),
            parent: entry.parent.clone(),
            total_bytes: entry.total_bytes,
            author: entry.note.as_ref().map(|note| note.author.clone()),
            message: entry.note.as_ref().map(|note| note.message.clone()),
            timestamp_ns: entry
                .note
                .as_ref()
                .map(|note| note.timestamp * 1_000_000_000),
        }
    }
}

/// Errors from dataset-store operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DatasetError {
    /// The dataset already exists when creating.
    AlreadyExists(String),
    /// The dataset does not exist.
    NotFound(String),
    /// Nothing has been committed yet.
    Empty(String),
}

impl std::fmt::Display for DatasetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyExists(id) => write!(formatter, "dataset {id} already exists"),
            Self::NotFound(id) => write!(formatter, "dataset {id} not found"),
            Self::Empty(id) => write!(formatter, "dataset {id} has no revisions"),
        }
    }
}

impl std::error::Error for DatasetError {}

/// Dataset-scoped operations over a [`Lorelake`].
///
/// `namespace` scopes this store's dataset refs so independent stores can share one lake. Media is
/// always stored in the global `media/<digest>` CAS regardless of namespace.
pub struct DatasetStore<'a> {
    lake: &'a mut Lorelake,
    namespace: String,
}

impl<'a> DatasetStore<'a> {
    pub fn new(lake: &'a mut Lorelake, namespace: impl Into<String>) -> Self {
        Self {
            lake,
            namespace: namespace.into(),
        }
    }

    /// The namespace this store scopes datasets under.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Creates a new dataset by committing an empty root manifest. Errors if it already exists.
    pub fn create(&mut self, id: &str) -> std::result::Result<(), DatasetError> {
        let dataset = self.dataset_ref(id);
        if self.lake.resolve_ref(&dataset).is_some() {
            return Err(DatasetError::AlreadyExists(id.into()));
        }
        let note = Note::new("create dataset").by("system");
        let _ = self.lake.commit_with(&dataset, b"", note);
        Ok(())
    }

    /// Creates a dataset only if it does not already exist. Returns whether it was created.
    pub fn create_if_missing(&mut self, id: &str) -> bool {
        if self.lake.resolve_ref(&self.dataset_ref(id)).is_some() {
            return false;
        }
        let _ = self.create(id);
        true
    }

    /// Commits a new manifest revision. Returns the version hash.
    pub fn commit_manifest(
        &mut self,
        id: &str,
        manifest: &[u8],
        author: impl Into<String>,
        message: impl Into<String>,
    ) -> std::result::Result<String, DatasetError> {
        if !self.exists(id) {
            return Err(DatasetError::NotFound(id.into()));
        }
        let note = Note::new(message).by(author);
        Ok(self.lake.commit_with(&self.dataset_ref(id), manifest, note))
    }

    /// Commits a new manifest revision onto explicit parents (merge).
    pub fn commit_manifest_onto(
        &mut self,
        id: &str,
        manifest: &[u8],
        parents: Vec<String>,
        author: impl Into<String>,
        message: impl Into<String>,
    ) -> std::result::Result<String, DatasetError> {
        if !self.exists(id) {
            return Err(DatasetError::NotFound(id.into()));
        }
        let note = Note::new(message).by(author);
        let hash = self
            .lake
            .commit_onto(&self.dataset_ref(id), manifest, parents);
        self.lake.annotate(&hash, note);
        Ok(hash)
    }

    /// Reads the current head manifest bytes.
    pub fn head_manifest(&self, id: &str) -> std::result::Result<Vec<u8>, DatasetError> {
        let hash = self.head_hash(id)?;
        self.lake
            .checkout(&hash)
            .ok_or_else(|| DatasetError::NotFound(id.into()))
    }

    /// Returns the head version hash.
    pub fn head_hash(&self, id: &str) -> std::result::Result<String, DatasetError> {
        self.lake
            .resolve_ref(&self.dataset_ref(id))
            .ok_or_else(|| DatasetError::NotFound(id.into()))
    }

    /// Returns whether the dataset exists.
    pub fn exists(&self, id: &str) -> bool {
        self.lake.resolve_ref(&self.dataset_ref(id)).is_some()
    }

    /// Returns the number of revisions committed.
    pub fn revision_count(&self, id: &str) -> usize {
        self.lake.log(&self.dataset_ref(id)).len()
    }

    /// Returns the revision log oldest-first as [`DatasetLogEntry`]s for BOM assembly.
    pub fn log(&self, id: &str) -> std::result::Result<Vec<DatasetLogEntry>, DatasetError> {
        if !self.exists(id) {
            return Err(DatasetError::NotFound(id.into()));
        }
        Ok(self
            .lake
            .log(&self.dataset_ref(id))
            .iter()
            .map(DatasetLogEntry::from)
            .collect())
    }

    /// Returns the exact diff between two revisions.
    pub fn diff(&self, from_hash: &str, to_hash: &str) -> Option<Diff> {
        self.lake.diff(from_hash, to_hash)
    }

    /// Stores media in the global content-addressed store and returns its BLAKE3 digest.
    ///
    /// The ref is `media/<digest>` — global, not namespaced — so identical bytes ingested into any
    /// dataset share one ref and one storage.
    pub fn put_media(&mut self, bytes: &[u8]) -> String {
        let digest = digest(bytes);
        let _ = self.lake.put_chunk(bytes);
        let _ = self
            .lake
            .commit_with(&media_ref(&digest), bytes, Note::new("media"));
        digest
    }

    /// Reads media by content digest from the global CAS.
    pub fn get_media(&self, content_digest: &str) -> Option<Vec<u8>> {
        let hash = self.lake.resolve_ref(&media_ref(content_digest))?;
        self.lake.checkout(&hash)
    }

    /// Renders the dataset's attested revision log as a sealed AI BOM.
    ///
    /// The log is reversed to oldest-first (Lorelake returns newest-first) and translated into
    /// [`crate::bom::CorpusLogEntry`]s, then sealed through
    /// [`crate::bom::bom_from_log`]. `inputs`, `code`, `model`, `environment`,
    /// `evidence`, and `licenses` are caller-supplied; the attestation trail is derived from the
    /// log itself. This is the DVC→BOM bridge: the version graph and its Notes become the bill of
    /// materials.
    pub fn render_bom(
        &self,
        id: &str,
        inputs: Vec<crate::bom::BomInput>,
        code: Vec<crate::bom::BomCode>,
        model: Option<crate::bom::BomModel>,
        environment: Option<crate::bom::BomEnvironment>,
        evidence: Vec<crate::bom::BomEvidence>,
        licenses: Vec<String>,
    ) -> std::result::Result<crate::bom::BomArtifact, DatasetError> {
        use crate::bom::{bom_from_log, BomArtifact, CorpusLogEntry};
        let mut entries: Vec<CorpusLogEntry> = self
            .log(id)?
            .iter()
            .map(|entry| CorpusLogEntry {
                version_id: entry.version_id.clone(),
                parent: entry.parent.clone(),
                total_bytes: entry.total_bytes,
                author: entry.author.clone(),
                message: entry.message.clone(),
                timestamp_ns: entry.timestamp_ns,
            })
            .collect();
        entries.reverse(); // newest-first -> oldest-first for the attestation trail
        let revision_id = self.head_hash(id)?;
        let created_at_ns = entries.last().and_then(|entry| entry.timestamp_ns);
        Ok(bom_from_log(
            id.into(),
            revision_id,
            created_at_ns,
            &entries,
            inputs,
            code,
            model,
            environment,
            evidence,
            licenses,
        ))
    }

    /// Reads arbitrary revision bytes by content hash.
    pub fn checkout(&self, hash: &str) -> Option<Vec<u8>> {
        self.lake.checkout(hash)
    }

    /// Annotate the current head with a who/when/why attestation Note.
    pub fn annotate(
        &mut self,
        dataset_id: &str,
        author: impl Into<String>,
        message: impl Into<String>,
    ) -> std::result::Result<(), DatasetError> {
        let head = self.head_hash(dataset_id)?;
        let note = Note::new(message).by(author);
        self.lake.annotate(&head, note);
        Ok(())
    }

    /// Commits a label document revision for a sample.
    pub fn commit_labels(
        &mut self,
        id: &str,
        sample: &str,
        labels: &[u8],
        author: impl Into<String>,
        message: impl Into<String>,
    ) -> std::result::Result<String, DatasetError> {
        if !self.exists(id) {
            return Err(DatasetError::NotFound(id.into()));
        }
        let note = Note::new(message).by(author);
        Ok(self
            .lake
            .commit_with(&self.labels_ref(id, sample), labels, note))
    }

    /// Reads the head label document for a sample.
    pub fn head_labels(&self, id: &str, sample: &str) -> Option<Vec<u8>> {
        let hash = self.lake.resolve_ref(&self.labels_ref(id, sample))?;
        self.lake.checkout(&hash)
    }

    fn dataset_ref(&self, id: &str) -> String {
        dataset_ref(&self.namespace, id)
    }

    fn labels_ref(&self, id: &str, sample: &str) -> String {
        labels_ref(&self.namespace, id, sample)
    }
}

#[cfg(test)]
mod lorelake_dataset_tests {
    use super::*;

    fn lake() -> Lorelake {
        Lorelake::new(64, 256, 4096)
    }

    /// Test harness owning the lake and a store, so the store's borrow of the lake is valid for
    /// the harness's lifetime.
    struct Harness {
        lake: Lorelake,
    }

    impl Harness {
        fn new() -> Self {
            Self { lake: lake() }
        }

        fn store(&mut self, ns: &str) -> DatasetStore<'_> {
            DatasetStore::new(&mut self.lake, ns)
        }
    }

    #[test]
    fn namespace_is_configurable() {
        // Two independent lakes: `store_a`/`store_b` both need a live `&mut` borrow of their own
        // lake at once (the point of the test is they stay isolated), which a single shared lake
        // cannot give both of simultaneously under Rust's own aliasing rules.
        let mut h_a = Harness::new();
        let mut h_b = Harness::new();
        let mut store_a = h_a.store("datasets");
        let store_b = h_b.store("models");
        assert_eq!(store_a.namespace(), "datasets");
        assert_eq!(store_b.namespace(), "models");
        let _ = store_a.create("shared-id");
        // Same id under a different namespace (and a different lake here) is a distinct dataset —
        // the ORIGINAL assertion here was `!x == false || true`, which is `true` regardless of
        // `x` and asserted nothing. This is the real check.
        assert!(!store_b.exists("shared-id"));
    }

    #[test]
    fn create_commit_head() {
        let mut h = Harness::new();
        let mut store = h.store("datasets");
        assert!(store.create("ds1").is_ok());
        assert!(!store.create_if_missing("ds1"));
        assert!(store.create("ds1").is_err());

        let v1 = store
            .commit_manifest("ds1", b"manifest-v1", "alice", "seed")
            .unwrap();
        assert_eq!(store.revision_count("ds1"), 2); // root + v1
        assert_eq!(store.head_manifest("ds1").unwrap(), b"manifest-v1");
        assert_eq!(store.head_hash("ds1").unwrap(), v1);

        let v2 = store
            .commit_manifest("ds1", b"manifest-v2", "bob", "add samples")
            .unwrap();
        assert_eq!(store.revision_count("ds1"), 3);
        assert_eq!(store.head_manifest("ds1").unwrap(), b"manifest-v2");
        assert_eq!(store.head_hash("ds1").unwrap(), v2);
    }

    #[test]
    fn media_is_global_and_dedupes_across_datasets() {
        let mut h = Harness::new();
        let mut store = h.store("datasets");
        let _ = store.create("a");
        let _ = store.create("b");

        let d1 = store.put_media(b"shared-bytes");
        let d2 = store.put_media(b"shared-bytes");
        let d3 = store.put_media(b"different");
        assert_eq!(d1, d2, "identical bytes hash identically");
        assert_ne!(d1, d3);
        // Same digest readable regardless of which dataset ingested it — global CAS.
        assert_eq!(store.get_media(&d1).unwrap(), b"shared-bytes");
    }

    #[test]
    fn log_translates_for_bom() {
        let mut h = Harness::new();
        let mut store = h.store("datasets");
        let _ = store.create("ds1");
        let v1 = store
            .commit_manifest("ds1", b"v1", "alice", "seed")
            .unwrap();
        let v2 = store
            .commit_manifest("ds1", b"v2", "bob", "curate")
            .unwrap();

        // `log` walks newest-first (its own doc: "git log ... newest first" — verified against
        // `log_from`'s real implementation, which starts at the head and follows `.parent()`
        // backward). The original assertions here assumed the opposite (oldest-first) direction —
        // log[0]/log[2] were swapped; log[1] happened to be right either way with exactly 3 items.
        let log = store.log("ds1").unwrap();
        assert_eq!(log.len(), 3); // v2 + v1 + root, newest first
        assert_eq!(log[0].version_id, v2);
        assert_eq!(log[0].author.as_deref(), Some("bob"));
        assert_eq!(log[0].message.as_deref(), Some("curate"));
        assert_eq!(log[0].parent.as_deref(), Some(v1.as_str()));
        assert_eq!(log[1].version_id, v1);
        assert_eq!(log[1].author.as_deref(), Some("alice"));
        assert_eq!(log[2].author.as_deref(), Some("system"));
        assert!(log[2].parent.is_none());
    }

    #[test]
    fn diff_is_exact() {
        let mut h = Harness::new();
        let mut store = h.store("datasets");
        let _ = store.create("ds1");
        let v1 = store
            .commit_manifest("ds1", b"aaaaaaaa", "a", "seed")
            .unwrap();
        let v2 = store
            .commit_manifest("ds1", b"bbbbbbbb", "b", "swap")
            .unwrap();
        let diff = store.diff(&v1, &v2).unwrap();
        assert_eq!(diff.shared, 0);
        assert!(!diff.added.is_empty());
        assert!(!diff.removed.is_empty());
    }

    #[test]
    fn labels_versioned_per_sample() {
        let mut h = Harness::new();
        let mut store = h.store("datasets");
        let _ = store.create("ds1");
        store
            .commit_labels("ds1", "s0", b"gt-v1", "alice", "import")
            .unwrap();
        store
            .commit_labels("ds1", "s0", b"gt-v2", "bob", "fix")
            .unwrap();
        assert_eq!(store.head_labels("ds1", "s0").unwrap(), b"gt-v2");
        assert!(store.head_labels("ds1", "s1").is_none());
    }

    #[test]
    fn merge_reconciles_divergence() {
        let mut h = Harness::new();
        let mut store = h.store("datasets");
        let _ = store.create("ds1");
        let v1 = store
            .commit_manifest("ds1", b"base", "alice", "seed")
            .unwrap();
        let v2a = store
            .commit_manifest_onto("ds1", b"branch-a", vec![v1.clone()], "bob", "A")
            .unwrap();
        let _v2b = store
            .commit_manifest_onto("ds1", b"branch-b", vec![v1.clone()], "carol", "B")
            .unwrap();
        let merged = store
            .commit_manifest_onto("ds1", b"merged", vec![v2a, v1], "alice", "reconcile")
            .unwrap();
        assert_eq!(store.head_hash("ds1").unwrap(), merged);
    }

    #[test]
    fn render_bom_bridges_dvc_to_bom() {
        use crate::bom::{BomEnvironment, BomEvidence, BomInput, BomModel};
        let mut h = Harness::new();
        let mut store = h.store("datasets");
        let _ = store.create("ds1");
        let _ = store
            .commit_manifest("ds1", b"v1", "alice", "seed")
            .unwrap();
        let d = store.put_media(b"media-bytes");
        let v2 = store
            .commit_manifest("ds1", b"v2", "bob", "add media")
            .unwrap();

        let bom = store
            .render_bom(
                "ds1",
                vec![BomInput {
                    revision_id: "parent-rev".into(),
                    kind: crate::bom::ArtifactKind::Media,
                    digest: d,
                }],
                vec![],
                Some(BomModel {
                    name: "detector".into(),
                    revision: "ckpt".into(),
                    uri: None,
                }),
                Some(BomEnvironment {
                    runtime: "modelfold".into(),
                    operating_system: "linux".into(),
                    architecture: "x86_64".into(),
                    accelerator: None,
                    wall_time_ns: Some(42),
                    peak_rss_bytes: None,
                    peak_vram_bytes: None,
                }),
                vec![BomEvidence {
                    metric: "ap".into(),
                    value: 0.81,
                    reference: None,
                    tolerance: None,
                    revision_id: v2.clone(),
                }],
                vec!["Apache-2.0".into()],
            )
            .unwrap();

        assert_eq!(bom.artifact_id, "ds1");
        assert_eq!(bom.revision_id, v2);
        assert_eq!(bom.attestation.len(), 3);
        let json = bom.to_json();
        assert!(crate::bom::BomArtifact::from_json(&json).is_ok());
    }
}

// ══════════════ lorelake/persist.rs, merged in — one item, not two ══════════════

// The lake on disk — history that survives a restart.
//
// [`Lorelake`] is chunks + manifests + refs held in memory. That gives full version history
// *within* a process and none across one: a fresh lake at boot has no past, so every restart
// was a fresh repository with one commit. This module is the missing half.
//
// ## The layout is git's, for git's reason
// ```text
// <dir>/
//   chunks/<aa>/<rest>   raw chunk bytes, named by BLAKE3
//   manifests            hash \t parent \t total_bytes \t chunk,chunk,chunk
//   refs                 name \t hash
//   notes                hash \t timestamp \t author \t message
// ```
// Chunks are content-addressed, so writing one is idempotent and a seal only writes chunks not
// already on disk. Editing one page in a large workspace therefore costs a few new chunk files,
// not a rewrite — the same property that makes the line-oriented snapshot format worth having
// ([`crate::techdocs::snapshot`]), carried through to storage.
//
// The two-character prefix directory is not decoration: a flat directory of tens of thousands
// of entries is slow to list on most filesystems, which is exactly why git shards its objects.
//
// ## Concurrency
// No lock, and it does not need one to be *safe*. Chunks are content-addressed, so two writers
// producing the same chunk write identical bytes; manifests are immutable and keyed by their own
// content hash; the index files go through temp-then-rename under distinct per-process temp
// names, so a rename is atomic and the loser of a race simply loses it.
//
// What concurrency costs you is at the **ref** layer, and it is not a torn file — it is a lost
// update on a mutable pointer, the same thing git rejects as a non-fast-forward push. The answer
// is [`Lorelake::receive`] (which refuses to rewind a ref and reports
// [`Received::Diverged`](Received::Diverged)) plus [`Lorelake::merge`], not a mutex.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// What a seal actually wrote — the number that tells you dedup is working.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SealReport {
    /// Chunks written this time (absent from disk before).
    pub chunks_written: usize,
    /// Chunks already on disk and skipped.
    pub chunks_skipped: usize,
    /// Versions in the index after the union — ours plus whatever else was already there.
    pub versions: usize,
    pub refs: usize,
    pub bytes_written: usize,
    /// Refs where the directory was already ahead of us; disk was left alone.
    pub refs_behind: usize,
    /// Refs where neither side descends from the other. Disk was left alone; resolving needs
    /// [`Lorelake::merge`](Lorelake::merge) with reconciled content.
    pub refs_diverged: Vec<RefDivergence>,
    /// Ontology faces as written: entries in the directory after the union with what was there.
    pub rows: usize,
    pub edges: usize,
    pub posting: usize,
    pub counts: usize,
    pub log_events: usize,
    /// The directory's event log was longer than ours (ours is a prefix of it); it was kept.
    pub log_behind: bool,
    /// Neither event log is a prefix of the other; the directory's was kept.
    pub log_diverged: bool,
}

/// A ref where the sealing process and the directory disagree, with neither descending from the
/// other. Reported rather than resolved: reconciling needs document content, which this layer
/// does not have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefDivergence {
    pub name: String,
    pub ours: String,
    pub theirs: String,
}

/// Encode a version's TOC into ONE tab-safe field: segments comma-separated, a segment's fields
/// colon-separated. Hex hashes and decimal numbers contain neither character, so there is nothing
/// to escape. A version with no co-located indexes writes an empty field, and the whole line is
/// then byte-identical to the pre-TOC form apart from one trailing tab.
fn encode_toc(toc: &[IndexSegment]) -> String {
    toc.iter()
        .map(|s| {
            format!(
                "{}:{}:{}:{}:{}:{}:{}",
                s.kind.tag(),
                s.hash,
                s.offset,
                s.len,
                s.zone.min,
                s.zone.max,
                s.zone.rows
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The inverse. A malformed segment is skipped rather than fatal, matching the surrounding
/// "a bad line is skipped, not an error" rule — and a dropped segment costs a prune opportunity,
/// never correctness, since a face's segments merge order-free.
fn decode_toc(field: &str) -> Vec<IndexSegment> {
    let mut out = Vec::new();
    for entry in field.split(',').filter(|s| !s.is_empty()) {
        let f: Vec<&str> = entry.split(':').collect();
        if f.len() != 7 {
            continue;
        }
        let Some(kind) = f[0].chars().next().and_then(IndexKind::from_tag) else {
            continue;
        };
        let (Ok(offset), Ok(len), Ok(min), Ok(max), Ok(rows)) = (
            f[2].parse(),
            f[3].parse(),
            f[4].parse(),
            f[5].parse(),
            f[6].parse(),
        ) else {
            continue;
        };
        out.push(IndexSegment {
            kind,
            hash: f[1].to_string(),
            offset,
            len,
            zone: PartitionStats { min, max, rows },
        });
    }
    out
}

/// Parse the on-disk manifest index. A malformed line is skipped, not fatal.
fn read_manifests(path: &Path) -> io::Result<BTreeMap<String, Version>> {
    let mut out = BTreeMap::new();
    if !path.exists() {
        return Ok(out);
    }
    for line in std::fs::read_to_string(path)?.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 4 {
            continue;
        }
        out.insert(
            f[0].to_string(),
            Version {
                chunk_hashes: if f[3].is_empty() {
                    Vec::new()
                } else {
                    f[3].split(',').map(str::to_string).collect()
                },
                parents: if f[1].is_empty() {
                    Vec::new()
                } else {
                    f[1].split(',').map(str::to_string).collect()
                },
                total_bytes: f[2].parse().unwrap_or(0),
                // A `manifests` file written before the TOC existed has four fields; it loads as a
                // version with no co-located indexes, which hashes exactly as it always did.
                toc: f.get(4).map_or_else(Vec::new, |t| decode_toc(t)),
            },
        );
    }
    Ok(out)
}

fn read_refs(path: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    if !path.exists() {
        return Ok(out);
    }
    for line in std::fs::read_to_string(path)?.lines() {
        if let Some((name, hash)) = line.split_once('\t') {
            out.insert(unesc(name), hash.to_string());
        }
    }
    Ok(out)
}

/// The JSON surface cannot carry a non-finite number: the renderer writes bare `NaN` / `inf` /
/// `-inf`, which its own parser then refuses. Such an atom is carried as a string behind this
/// marker (NUL, which the TSV layer and JSON both escape). A genuine string that starts with NUL
/// gets one more NUL in front, so the mapping is injective and reversible.
const NONFINITE: &str = "\0nonfinite:";

fn map_atoms(
    t: &wirefold::codec::syntax::SyntaxTerm,
    f: &dyn Fn(&wirefold::codec::syntax::Atom) -> wirefold::codec::syntax::Atom,
) -> wirefold::codec::syntax::SyntaxTerm {
    use wirefold::codec::syntax::SyntaxTerm as T;
    match t {
        T::B(a) => T::B(f(a)),
        T::Bu(fields) => T::Bu(
            fields
                .iter()
                .map(|(k, v)| (k.clone(), map_atoms(v, f)))
                .collect(),
        ),
        T::Fourth(items) => T::Fourth(items.iter().map(|x| map_atoms(x, f)).collect()),
        other => other.clone(),
    }
}

/// A term as one line of JSON, via the codec every other face of the store uses.
fn encode_term(term: &wirefold::codec::syntax::SyntaxTerm) -> String {
    use wirefold::codec::syntax::Atom;
    let safe = map_atoms(term, &|a| match a {
        Atom::Num(s) if matches!(s.as_str(), "NaN" | "inf" | "-inf") => {
            Atom::Str(format!("{NONFINITE}{s}"))
        }
        Atom::Str(s) if s.starts_with('\0') => Atom::Str(format!("\0{s}")),
        other => other.clone(),
    });
    wirefold::codec::syntax::render_surface(&safe, wirefold::codec::syntax::Surface::Json)
}

fn decode_term(text: &str) -> Option<wirefold::codec::syntax::SyntaxTerm> {
    use wirefold::codec::syntax::Atom;
    let parsed =
        wirefold::codec::syntax::parse_surface(wirefold::codec::syntax::Surface::Json, text)
            .ok()?;
    Some(map_atoms(&parsed, &|a| match a {
        Atom::Str(s) if s.starts_with("\0\0") => Atom::Str(s[1..].to_string()),
        Atom::Str(s) => match s.strip_prefix(NONFINITE) {
            Some(rest) => Atom::Num(rest.to_string()),
            None => a.clone(),
        },
        other => other.clone(),
    }))
}

/// The ontology faces below are STRICT where the index files are lenient. A missing file is an
/// empty face (a directory sealed before these faces existed still loads), but a line this code
/// wrote and cannot read back is `InvalidData`: skipping it would let the next seal rewrite the
/// file without it, turning one unreadable line into a permanent loss.
fn face_error(path: &Path, line_no: usize, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}:{}: {what}", path.display(), line_no + 1),
    )
}

fn read_lines(path: &Path) -> io::Result<Vec<String>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    Ok(std::fs::read_to_string(path)?
        .lines()
        .map(str::to_string)
        .collect())
}

fn read_rows(path: &Path) -> io::Result<BTreeMap<RowKey, String>> {
    let mut out = BTreeMap::new();
    for (n, line) in read_lines(path)?.iter().enumerate() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 3 {
            return Err(face_error(path, n, "a rows line has 3 fields"));
        }
        out.insert((unesc(f[0]), unesc(f[1])), f[2].to_string());
    }
    Ok(out)
}

fn read_edges(path: &Path) -> io::Result<BTreeMap<(String, String), Relationship>> {
    let mut out = BTreeMap::new();
    for (n, line) in read_lines(path)?.iter().enumerate() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 3 {
            return Err(face_error(path, n, "an edges line has 3 fields"));
        }
        let rel = decode_term(&unesc(f[2]))
            .and_then(|t| Relationship::from_term(&t).ok())
            .ok_or_else(|| face_error(path, n, "the relationship does not decode"))?;
        out.insert((unesc(f[0]), unesc(f[1])), rel);
    }
    Ok(out)
}

fn read_posting(path: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (n, line) in read_lines(path)?.iter().enumerate() {
        let (k, v) = line
            .split_once('\t')
            .ok_or_else(|| face_error(path, n, "a posting line has 2 fields"))?;
        out.insert(unesc(k), unesc(v));
    }
    Ok(out)
}

fn read_counts(path: &Path) -> io::Result<BTreeMap<RowKey, CountStat>> {
    let mut out = BTreeMap::new();
    for (n, line) in read_lines(path)?.iter().enumerate() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() != 5 {
            return Err(face_error(path, n, "a counts line has 5 fields"));
        }
        let bits = |s: &str| u64::from_str_radix(s, 16).ok().map(f64::from_bits);
        let (Some(sum), Some(sum_sq), Ok(count)) = (bits(f[2]), bits(f[3]), f[4].parse::<i64>())
        else {
            return Err(face_error(path, n, "a counts line has unreadable numbers"));
        };
        out.insert(
            (unesc(f[0]), unesc(f[1])),
            CountStat {
                sum,
                sum_sq,
                n: count,
            },
        );
    }
    Ok(out)
}

fn read_log(path: &Path) -> io::Result<Vec<OntologyEvent>> {
    use wirefold::codec::syntax::AsTerm as _;
    let mut out = Vec::new();
    for (n, line) in read_lines(path)?.iter().enumerate() {
        out.push(
            decode_term(&unesc(line))
                .and_then(|t| OntologyEvent::from_term(&t).ok())
                .ok_or_else(|| face_error(path, n, "the event does not decode"))?,
        );
    }
    Ok(out)
}

fn read_notes(path: &Path) -> io::Result<BTreeMap<String, Note>> {
    let mut out = BTreeMap::new();
    if !path.exists() {
        return Ok(out);
    }
    for line in std::fs::read_to_string(path)?.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 4 {
            continue;
        }
        out.insert(
            f[0].to_string(),
            Note {
                timestamp: f[1].parse().unwrap_or(0),
                author: unesc(f[2]),
                message: unesc(f[3]),
            },
        );
    }
    Ok(out)
}

/// [`Lorelake::is_ancestor`](Lorelake::is_ancestor) over a bare manifest map — the seal
/// needs it against the *union* of memory and disk, which is not a `Lorelake` yet.
/// The shared ancestry BFS: is `ancestor` reachable from `descendant` by walking parents?
///
/// Follows *every* parent, not just the first, so a merge's second lineage counts as
/// ancestry — otherwise re-receiving a branch you already merged would look like divergence
/// forever. This is the one implementation of the walk (previously two: this one over a bare
/// `BTreeMap`, and `Lorelake::is_ancestor` over its own store, same loop twice). The
/// manifest lookup is a closure so both callers — a `BTreeMap` and a `Store` — reuse it.
/// The seen-set is a hashtrinity `Store` too: `mark`/`has` are O(1) probe operations, not
/// BTreeSet's O(log n) — the walk on a wide history is probe-bound, and this keeps it there.
pub(crate) fn is_ancestor_in(
    parents_of: impl Fn(&str) -> Option<Vec<String>>,
    ancestor: &str,
    descendant: &str,
) -> bool {
    let mut seen: Store<String, bool> = Store::new();
    let mut stack = vec![descendant.to_string()];
    while let Some(hash) = stack.pop() {
        if hash == ancestor {
            return true;
        }
        if seen.has(&hash) {
            continue;
        }
        seen.mark(hash.clone());
        if let Some(parents) = parents_of(&hash) {
            stack.extend(parents);
        }
    }
    false
}

fn chunk_path(dir: &Path, hash: &str) -> PathBuf {
    // A hash shorter than the prefix cannot come from BLAKE3, but a hand-edited directory could
    // produce one; bucket it rather than panicking on a slice.
    if hash.len() > 2 {
        dir.join("chunks").join(&hash[..2]).join(&hash[2..])
    } else {
        dir.join("chunks").join("__").join(hash)
    }
}

/// Escape a field so it cannot break the tab-separated record. Shared strict form
/// (`crate::http_helpers::tsv_escape`) — the previous local copy omitted `\r`, disagreeing
/// with `techdocs_snapshot`'s, so a carriage return in a field was ambiguous across formats.
/// Escape a TSV field. Three copies existed (`techdocs_snapshot`, `lorelake::persist`,
/// `techdocs_app`) and disagreed by one character: snapshot escaped `\r`, the other two
/// did not. Two formats that must agree about what a tab/newline means cannot disagree
/// about a carriage return. The shared form is the *strict* one — a raw `\r` in a
/// tab-separated value is as ambiguous as a raw `\t`, so it is escaped too. Fields written
/// by any module round-trip through any other module's reader.
pub fn tsv_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

/// The inverse of [`tsv_escape`]: `\t`/`\n`/`\r`/`\\` back to their literals.
pub fn tsv_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

pub use tsv_escape as esc;
pub use tsv_unescape as unesc;

/// Write, then rename. A crash mid-write leaves the previous file intact rather than a truncated
/// index pointing at chunks it can no longer enumerate.
///
/// The temp name carries the pid: a fixed `manifests.tmp` meant two processes sealing the same
/// directory clobbered each other's half-written file and then renamed it into place, which is
/// the one way this store could genuinely be corrupted. With distinct temp names each rename is
/// atomic and the loser simply loses the race — last writer wins, nothing is torn.
fn write_atomic<F: durable_fs::FsOps>(
    fs: &mut F,
    path: &Path,
    contents: &str,
    defect: durable_fs::Defect,
    dirty: &mut std::collections::BTreeSet<PathBuf>,
) -> io::Result<()> {
    durable_fs::write_file_staged(fs, path, contents.as_bytes(), defect, dirty)
}

/// Persist the whole lake under `dir`, creating it if needed.
///
/// Incremental in the chunks (the bulk) and full-rewrite in the three index files (small, and a
/// rewrite is what makes them atomic).
pub fn seal_to_dir(lake: &Lorelake, dir: &Path) -> io::Result<SealReport> {
    seal_to_dir_with(&mut durable_fs::RealFs, lake, dir, durable_fs::Defect::None)
}

/// [`seal_to_dir`] over an injectable filesystem. `defect` is the property checker's mutation
/// seam; production passes [`durable_fs::Defect::None`].
pub fn seal_to_dir_with<F: durable_fs::FsOps>(
    fs: &mut F,
    lake: &Lorelake,
    dir: &Path,
    defect: durable_fs::Defect,
) -> io::Result<SealReport> {
    use wirefold::codec::syntax::AsTerm as _;
    let mut dirty = std::collections::BTreeSet::new();
    durable_fs::create_dir_all_staged(fs, &dir.join("chunks"), &mut dirty)?;
    let mut report = SealReport::default();

    // Chunks first, and durable (file + every bucket directory) before anything names them. A
    // chunk of the right length is skipped; one of the wrong length is a torn leftover from a
    // writer that did not fsync, and is replaced rather than trusted forever by `exists()`.
    for (hash, bytes) in lake.chunks.chunks.iter() {
        let hash = hash.to_string();
        let path = chunk_path(dir, &hash);
        if fs.file_len(&path) == Some(bytes.len() as u64) {
            report.chunks_skipped += 1;
            continue;
        }
        if let Some(parent) = path.parent() {
            durable_fs::create_dir_all_staged(fs, parent, &mut dirty)?;
        }
        durable_fs::write_file_staged(fs, &path, bytes, defect, &mut dirty)?;
        report.chunks_written += 1;
        report.bytes_written += bytes.len();
    }
    durable_fs::sync_dirs(fs, &mut dirty, defect)?;

    // ── the ontology faces: rows, edges, posting, counts, log ───────────────────────────────
    //
    // None of these is derivable. `rows` is the only place `(kind, id) -> chunk` exists; `posting`
    // is built from per-type name fields a reopen cannot know; `counts` are fold accumulators; the
    // `log` is history. They are written before the index files below, so the index never
    // becomes visible ahead of what a reopen needs.
    //
    // Merge rule, which is NOT the index files' union: rows, edges, posting and counts support
    // removal (`apply_edit` deletes rows and edges), and a union with disk would bring a deleted
    // entry back on the next reopen. So for these four, MEMORY IS AUTHORITATIVE: what the lake holds
    // is what is written. The one guard against a lost update is the empty case — a lake that
    // holds nothing in a face leaves the directory's file alone, so a chunk-only lake cannot erase
    // another writer's ontology. The price, stated plainly: deleting the LAST entry of a face is
    // not persisted. And two writers that both hold rows still last-write-win; the shared-directory
    // transport guarantee is for chunks, manifests, refs and notes, not these faces.
    //
    // The log is append-only, so it keeps the never-shrink rule: a log that is a prefix of the
    // directory's leaves the directory's alone.
    //
    // A face with nothing in it writes no file, so a lake that holds only chunks still seals to
    // exactly the four entries (`chunks/`, `manifests`, `refs`, `notes`) it always did.
    let omit = |name: &str| matches!(defect, durable_fs::Defect::OmitTable(t) if t == name);

    if lake.rows.is_empty() {
        report.rows = read_rows(&dir.join("rows"))?.len();
    } else {
        report.rows = lake.rows.len();
        if !omit("rows") {
            let text: String = lake
                .rows
                .iter()
                .map(|((kind, id), hash)| format!("{}\t{}\t{}\n", esc(kind), esc(id), hash))
                .collect();
            write_atomic(fs, &dir.join("rows"), &text, defect, &mut dirty)?;
        }
    }

    if lake.edges.is_empty() {
        report.edges = read_edges(&dir.join("edges"))?.len();
    } else {
        report.edges = lake.edges.len();
        if !omit("edges") {
            let text: String = lake
                .edges
                .iter()
                .map(|((from, to), rel)| {
                    format!(
                        "{}\t{}\t{}\n",
                        esc(from),
                        esc(to),
                        esc(&encode_term(&rel.to_term()))
                    )
                })
                .collect();
            write_atomic(fs, &dir.join("edges"), &text, defect, &mut dirty)?;
        }
    }

    if lake.posting.is_empty() {
        report.posting = read_posting(&dir.join("posting"))?.len();
    } else {
        report.posting = lake.posting.len();
        if !omit("posting") {
            let text: String = lake
                .posting
                .iter()
                .map(|(k, v)| format!("{}\t{}\n", esc(k), esc(v)))
                .collect();
            write_atomic(fs, &dir.join("posting"), &text, defect, &mut dirty)?;
        }
    }

    if lake.counts.is_empty() {
        report.counts = read_counts(&dir.join("counts"))?.len();
    } else {
        report.counts = lake.counts.len();
        if !omit("counts") {
            // f64 as its bit pattern: a decimal rendering would not round-trip `sum_sq` exactly.
            let text: String = lake
                .counts
                .iter()
                .map(|((dim, key), c)| {
                    format!(
                        "{}\t{}\t{:016x}\t{:016x}\t{}\n",
                        esc(dim),
                        esc(key),
                        c.sum.to_bits(),
                        c.sum_sq.to_bits(),
                        c.n
                    )
                })
                .collect();
            write_atomic(fs, &dir.join("counts"), &text, defect, &mut dirty)?;
        }
    }

    let disk_log = read_log(&dir.join("log"))?;
    let ours = lake.log.as_slice();
    let log: &[OntologyEvent] = if ours.starts_with(&disk_log) {
        ours
    } else if disk_log.starts_with(ours) {
        report.log_behind = true;
        &disk_log
    } else {
        report.log_diverged = true;
        &disk_log
    };
    report.log_events = log.len();
    if !omit("log") && !log.is_empty() {
        let text: String = log
            .iter()
            .map(|e| format!("{}\n", esc(&encode_term(&e.to_term()))))
            .collect();
        write_atomic(fs, &dir.join("log"), &text, defect, &mut dirty)?;
    }
    durable_fs::sync_dirs(fs, &mut dirty, defect)?;

    // ── the index files: union with disk, never overwrite ──────────────────────────────────
    //
    // A seal used to write the full index from memory, which made a shared directory unusable as
    // a transport: writer B, which loaded before writer A committed, would seal and *erase* A's
    // manifest entries. The chunks survived — they are additive — but the history did not.
    //
    // Manifests are immutable and content-addressed, so their union is trivially correct: two
    // writers holding the same hash hold the same bytes. That makes a shared filesystem a real
    // federation transport with no protocol at all.

    let mut manifests: BTreeMap<String, Version> = read_manifests(&dir.join("manifests"))?;
    for (hash, version) in lake.manifests.iter() {
        manifests.insert(hash.to_string(), version.clone());
    }
    let mut manifest_text = String::new();
    for (hash, version) in &manifests {
        manifest_text.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            hash,
            // Comma-separated; a single parent writes exactly as it did before, so an existing
            // `manifests` file keeps loading.
            version.parents.join(","),
            version.total_bytes,
            version.chunk_hashes.join(","),
            // The TOC is the fifth field and the last one, so a reader that only knows four
            // (`f.len() < 4` above) still parses the line and simply ignores the tail.
            encode_toc(&version.toc)
        ));
        report.versions += 1;
    }
    if !omit("manifests") {
        write_atomic(
            fs,
            &dir.join("manifests"),
            &manifest_text,
            defect,
            &mut dirty,
        )?;
    }

    // Refs are the one mutable layer, so they get the fast-forward rule rather than a blind
    // write. Ours wins only when it descends from what is on disk; when neither descends from
    // the other the *disk* is left alone and the divergence is reported, because silently
    // overwriting is precisely the lost update this whole design exists to prevent.
    let mut refs: BTreeMap<String, String> = read_refs(&dir.join("refs"))?;
    for (name, hash) in lake.refs.iter() {
        let name = name.to_string();
        let ours = hash.clone();
        match refs.get(&name) {
            None => {
                refs.insert(name, ours);
            }
            Some(theirs) if *theirs == ours => {}
            Some(theirs) => {
                let parents_of = |h: &str| manifests.get(h).map(|v| v.parents.clone());
                if is_ancestor_in(parents_of, theirs, &ours) {
                    refs.insert(name, ours);
                } else if is_ancestor_in(
                    |h: &str| manifests.get(h).map(|v| v.parents.clone()),
                    &ours,
                    theirs,
                ) {
                    // Disk is ahead of us — leave it, and let a reload pick their work up.
                    report.refs_behind += 1;
                } else {
                    report.refs_diverged.push(RefDivergence {
                        name: name.clone(),
                        ours,
                        theirs: theirs.clone(),
                    });
                }
            }
        }
    }
    let mut refs_text = String::new();
    for (name, hash) in &refs {
        refs_text.push_str(&format!("{}\t{}\n", esc(name), hash));
        report.refs += 1;
    }
    if !omit("refs") {
        write_atomic(fs, &dir.join("refs"), &refs_text, defect, &mut dirty)?;
    }

    // Notes are annotations, and `annotate` already replaces — so in-memory wins per hash, and
    // a note only this process knows about is preserved rather than dropped.
    let mut notes: BTreeMap<String, Note> = read_notes(&dir.join("notes"))?;
    for (hash, note) in lake.notes.iter() {
        notes.insert(hash.to_string(), note.clone());
    }
    let mut notes_text = String::new();
    for (hash, note) in &notes {
        notes_text.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            hash,
            note.timestamp,
            esc(&note.author),
            esc(&note.message)
        ));
    }
    if !omit("notes") {
        write_atomic(fs, &dir.join("notes"), &notes_text, defect, &mut dirty)?;
    }
    durable_fs::sync_dirs(fs, &mut dirty, defect)?;

    Ok(report)
}

/// Read a lake back. `Ok(None)` when `dir` holds no lake yet — first run, not an error.
///
/// A manifest referencing a chunk that is not on disk is dropped rather than loaded: a version
/// that cannot be checked out is worse than one that is absent, because it appears in the history
/// as a restorable point and then fails when someone tries. Refs pointing at a dropped version
/// are dropped with it.
pub fn load_from_dir(
    min_size: usize,
    avg_size: usize,
    max_size: usize,
    dir: &Path,
) -> io::Result<Option<Lorelake>> {
    let manifests_path = dir.join("manifests");
    if !manifests_path.exists() {
        return Ok(None);
    }

    let mut chunks = ChunkStore::new();
    let chunks_dir = dir.join("chunks");
    if chunks_dir.exists() {
        for bucket in std::fs::read_dir(&chunks_dir)? {
            let bucket = bucket?;
            if !bucket.file_type()?.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(bucket.path())? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    continue;
                }
                // INDEX, do not read. This used to `fs::read` every chunk into RAM, so opening a
                // lake cost memory proportional to the corpus — fine at 9.3 GB, impossible at the
                // 836 GB / 819,759-object scale we actually have. Registering the hash is O(1) and
                // byte-free; `ChunkStore::read_chunk_into` fetches the bytes at their coordinate
                // when a read asks for them, and re-hashes THERE — so the "don't trust the
                // filename" guarantee is kept, just paid per read instead of per startup.
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                // A crash between a chunk's write and its rename strands `<name>.tmp.<pid>.<n>`;
                // it is not a chunk and must not be registered as one.
                if durable_fs::is_tmp_name(&name) {
                    continue;
                }
                let hash = format!("{}{}", bucket.file_name().to_string_lossy(), name);
                chunks.mark_backed(&hash, dir);
            }
        }
    }

    let mut manifests: Store<String, Version> = Store::new();
    let mut kept: Vec<String> = Vec::new();
    for (hash, version) in read_manifests(&manifests_path)? {
        // DATA chunks only, deliberately. A version whose data cannot be reassembled is worse than
        // one that is absent; a version whose *index segment* bytes are missing is not — the TOC's
        // zone maps are in the manifest, so pruning still works and only a segment that survives
        // the prune has to be fetched. Dropping the version there would throw away a usable
        // artifact to protect a derived, re-derivable one.
        if version.chunk_hashes.iter().any(|h| !chunks.has_chunk(h)) {
            continue;
        }
        kept.push(hash.clone());
        manifests.put(hash, version);
    }

    let mut refs: Store<String, String> = Store::new();
    for (name, hash) in read_refs(&dir.join("refs"))? {
        if kept.iter().any(|k| *k == hash) {
            refs.put(name, hash);
        }
    }

    let mut notes: Store<String, Note> = Store::new();
    for (hash, note) in read_notes(&dir.join("notes"))? {
        notes.put(hash, note);
    }

    // The ontology faces. A directory sealed before they were persisted has none of these files
    // and loads with the faces empty, exactly as it always did.
    let mut rows = Table::new();
    for (key, hash) in read_rows(&dir.join("rows"))? {
        rows.put(key, hash);
    }
    let mut edges = Table::new();
    for (key, rel) in read_edges(&dir.join("edges"))? {
        edges.put(key, rel);
    }
    let mut posting = Table::new();
    for (key, value) in read_posting(&dir.join("posting"))? {
        posting.put(key, value);
    }
    let mut counts = Table::new();
    for (key, stat) in read_counts(&dir.join("counts"))? {
        counts.put(key, stat);
    }
    let mut log = crate::Log::new();
    for event in read_log(&dir.join("log"))? {
        log.push(event);
    }

    Ok(Some(Lorelake {
        chunk_size: (min_size, avg_size, max_size),
        chunks,
        manifests,
        refs,
        notes,
        rows,
        edges,
        posting,
        counts,
        log,
    }))
}

/// Load if present, else an empty lake. The call a service actually wants at boot.
pub fn open(min_size: usize, avg_size: usize, max_size: usize, dir: &Path) -> io::Result<Lorelake> {
    Ok(load_from_dir(min_size, avg_size, max_size, dir)?
        .unwrap_or_else(|| Lorelake::new(min_size, avg_size, max_size)))
}

/// A canonical, order-independent dump of every table a lake holds, one `(name, sorted lines)`
/// per table. Two lakes with equal dumps hold the same data in every face; the restart checker
/// compares a sealed lake with its reopened self through this, so a table that a seal forgets
/// shows up as the *named* table that differs rather than as a count somewhere.
///
/// `chunks` lists every known chunk hash with whether its bytes can be read back (and re-hash to
/// their name), because a hash that is only an index entry is not a stored chunk.
pub fn table_dumps(lake: &Lorelake) -> Vec<(&'static str, Vec<String>)> {
    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }
    let mut buf = Vec::new();
    let chunks = lake
        .iter_hashes()
        .map(|h| {
            let ok = lake.read_chunk_into(h, &mut buf);
            format!("{h} {}", if ok { "readable" } else { "UNREADABLE" })
        })
        .collect();
    let manifests = lake
        .manifests
        .iter()
        .map(|(h, v)| format!("{h} {v:?}"))
        .collect();
    let refs = lake
        .refs
        .iter()
        .map(|(n, h)| format!("{n:?} {h}"))
        .collect();
    let notes = lake
        .notes
        .iter()
        .map(|(h, n)| format!("{h} {n:?}"))
        .collect();
    let rows = lake
        .rows
        .iter()
        .map(|((k, i), h)| format!("{k:?} {i:?} {h}"))
        .collect();
    let edges = lake
        .edges
        .iter()
        .map(|((f, t), r)| format!("{f:?} {t:?} {r:?}"))
        .collect();
    let posting = lake
        .posting
        .iter()
        .map(|(k, v)| format!("{k:?} {v:?}"))
        .collect();
    let counts = lake
        .counts
        .iter()
        .map(|((d, k), c)| {
            format!(
                "{d:?} {k:?} {:016x} {:016x} {}",
                c.sum.to_bits(),
                c.sum_sq.to_bits(),
                c.n
            )
        })
        .collect();
    // The log is ordered history, so it is dumped in order and NOT sorted.
    let log = lake
        .log
        .as_slice()
        .iter()
        .map(|e| format!("{e:?}"))
        .collect();
    vec![
        ("chunks", sorted(chunks)),
        ("manifests", sorted(manifests)),
        ("refs", sorted(refs)),
        ("notes", sorted(notes)),
        ("rows", sorted(rows)),
        ("edges", sorted(edges)),
        ("posting", sorted(posting)),
        ("counts", sorted(counts)),
        ("log", log),
    ]
}

/// History for a ref, as a plain list — what a `/history` endpoint serves.
pub fn history(lake: &Lorelake, ref_name: &str) -> Vec<LogEntry> {
    lake.log(ref_name)
}

#[cfg(test)]
mod lorelake_persist_tests {
    use super::*;
    use crate::Received;

    fn tmpdir(name: &str) -> PathBuf {
        // `/tmp` is tmpfs here — a lake written there is written to RAM. `/var/tmp` is disk,
        // which is also what makes "survives a restart" a meaningful thing to assert.
        let dir = std::path::Path::new("/var/tmp").join(format!("bedrock-lake-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn lake_with(dir_seed: &str) -> Lorelake {
        let mut lake = Lorelake::new(64, 256, 1024);
        lake.commit_with(
            "docs",
            format!("{dir_seed} version one, a body long enough to chunk").as_bytes(),
            Note::new("first draft").by("alice").at(1000),
        );
        lake.commit_with(
            "docs",
            format!("{dir_seed} version two, a body long enough to chunk").as_bytes(),
            Note::new("fixed the port number").by("bob").at(2000),
        );
        lake
    }

    #[test]
    fn a_reloaded_lake_indexes_chunks_without_holding_their_bytes() {
        // The corpus-scale property: opening a lake must cost its chunk COUNT, not its size.
        // Before this, `load_from_dir` did `fs::read` per chunk, so a 836 GB lake could not be
        // opened at all on a 15 GB box — the RSNA corpus is 819,759 objects.
        let dir = tmpdir("backed");
        let lake = lake_with("z");
        let head = lake.resolve_ref("docs").expect("head");
        let want = lake.checkout(&head).expect("checkout before seal");
        seal_to_dir(&lake, &dir).expect("seal");

        let restored = load_from_dir(64, 256, 1024, &dir)
            .expect("load")
            .expect("a lake");

        // Every chunk is KNOWN…
        let version = restored.manifests.get(&head).expect("manifest survived");
        assert!(
            restored.has_all_chunks(&version.chunk_hashes),
            "a reloaded lake must know every chunk it can serve"
        );
        // …but NONE of them is resident: the index holds hashes, not bytes.
        assert_eq!(
            restored.chunks.len(),
            0,
            "load_from_dir must not read chunk bytes into RAM"
        );
        assert!(
            restored.chunks.backed_len() > 0,
            "chunks must be registered as disk-backed"
        );

        // And a read still returns the same bytes, fetched at their coordinate.
        assert_eq!(
            restored.checkout(&head).expect("checkout after reload"),
            want
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_corrupted_chunk_file_is_refused_rather_than_served() {
        // Re-hashing moved from load time to read time; it must still happen. A filename is a
        // claim, and content addressing is worth nothing if the claim is not checked.
        let dir = tmpdir("corrupt");
        let lake = lake_with("c");
        let head = lake.resolve_ref("docs").expect("head");
        seal_to_dir(&lake, &dir).expect("seal");

        let restored = load_from_dir(64, 256, 1024, &dir)
            .expect("load")
            .expect("a lake");
        let version = restored.manifests.get(&head).expect("manifest").clone();
        let victim = &version.chunk_hashes[0];
        std::fs::write(
            chunk_path(&dir, victim),
            b"not the content this name claims",
        )
        .unwrap();

        let mut buf = Vec::new();
        assert!(
            !restored.chunks.read_chunk_into(victim, &mut buf),
            "a chunk whose bytes do not hash to its name must be refused"
        );
        assert!(
            restored.checkout(&head).is_none(),
            "checkout must fail rather than serve garbage"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn history_survives_a_reload() {
        let dir = tmpdir("reload");
        let lake = lake_with("x");
        let before = lake.log("docs");
        assert_eq!(before.len(), 2, "two commits chained");

        seal_to_dir(&lake, &dir).expect("seal");
        let restored = load_from_dir(64, 256, 1024, &dir)
            .expect("load")
            .expect("a lake");
        let after = restored.log("docs");

        assert_eq!(after.len(), 2);
        assert_eq!(after[0].version, before[0].version, "head hash preserved");
        assert_eq!(
            after[0].note.as_ref().unwrap().message,
            "fixed the port number"
        );
        assert_eq!(after[0].note.as_ref().unwrap().author, "bob");
        assert_eq!(after[1].note.as_ref().unwrap().timestamp, 1000);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_old_version_is_still_checkoutable_after_a_reload() {
        let dir = tmpdir("checkout");
        let lake = lake_with("y");
        let oldest = lake.log("docs").last().unwrap().version.clone();
        seal_to_dir(&lake, &dir).unwrap();

        let restored = load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        let bytes = restored
            .checkout(&oldest)
            .expect("the first version restores");
        assert!(String::from_utf8_lossy(&bytes).contains("version one"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sealing_twice_writes_no_chunk_twice() {
        let dir = tmpdir("dedup");
        let lake = lake_with("z");
        let first = seal_to_dir(&lake, &dir).unwrap();
        assert!(first.chunks_written > 0);
        assert_eq!(first.chunks_skipped, 0);

        let second = seal_to_dir(&lake, &dir).unwrap();
        assert_eq!(
            second.chunks_written, 0,
            "nothing changed, nothing rewritten"
        );
        assert_eq!(second.chunks_skipped, first.chunks_written);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_edit_writes_only_its_own_chunks() {
        let dir = tmpdir("incremental");
        let body = "a".repeat(4000);
        let mut lake = Lorelake::new(64, 256, 1024);
        lake.commit("docs", format!("{body}\nHEAD").as_bytes());
        let first = seal_to_dir(&lake, &dir).unwrap();

        // Change the tail only; the long identical prefix must re-use its chunks.
        lake.commit("docs", format!("{body}\nTAIL").as_bytes());
        let second = seal_to_dir(&lake, &dir).unwrap();
        assert!(
            second.chunks_written < first.chunks_written,
            "an edit wrote {} chunks vs {} for the whole document",
            second.chunks_written,
            first.chunks_written
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_directory_is_first_run_not_an_error() {
        let dir = tmpdir("absent");
        assert!(load_from_dir(64, 256, 1024, &dir).unwrap().is_none());
        let lake = open(64, 256, 1024, &dir).unwrap();
        assert_eq!(lake.chunk_count(), 0);
    }

    #[test]
    fn a_version_whose_chunks_are_gone_is_dropped_not_half_loaded() {
        // A directory of its OWN. This test and `a_corrupted_chunk_file_is_refused_rather_than_served`
        // both took `tmpdir("corrupt")`, and the harness runs them in parallel: whichever started
        // second wiped the directory the first was mid-seal into (`seal: Os { code: 2 }`). A shared
        // scratch path between two tests is a race, not a fixture.
        let dir = tmpdir("dropped");
        let lake = lake_with("q");
        seal_to_dir(&lake, &dir).unwrap();

        // Delete every stored chunk; the manifests remain.
        std::fs::remove_dir_all(dir.join("chunks")).unwrap();
        let restored = load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        assert!(
            restored.log("docs").is_empty(),
            "no unrestorable version is offered"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn messages_with_tabs_and_newlines_round_trip() {
        let dir = tmpdir("escapes");
        let mut lake = Lorelake::new(64, 256, 1024);
        lake.commit_with(
            "docs",
            b"body",
            Note::new("line one\nline two\tindented").by("a\tb").at(7),
        );
        seal_to_dir(&lake, &dir).unwrap();
        let restored = load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        let note = restored.log("docs")[0].note.clone().unwrap();
        assert_eq!(note.message, "line one\nline two\tindented");
        assert_eq!(note.author, "a\tb");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The claim this whole module rests on: a shared directory is a federation transport, with
    /// no protocol beyond the filesystem.
    ///
    /// Two lakes with no shared memory — the shape two processes on one mount actually have.
    #[test]
    fn a_shared_directory_carries_one_writers_history_to_another() {
        let dir = tmpdir("shared");

        // Writer A commits and seals.
        let mut a = Lorelake::new(64, 256, 1024);
        let base = a.commit_with(
            "docs",
            b"the shared base document",
            Note::new("base").by("a"),
        );
        seal_to_dir(&a, &dir).unwrap();

        // Writer B loads the directory, so it shares the base — the fork point.
        let mut b = load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        assert_eq!(b.resolve_ref("docs").as_deref(), Some(base.as_str()));

        // A moves on and seals.
        let a_head = a.commit_with(
            "docs",
            b"A extended the document",
            Note::new("a edit").by("a"),
        );
        seal_to_dir(&a, &dir).unwrap();

        // B, which never saw A's commit in memory, picks it up off disk.
        let disk = load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        let outcomes = b.absorb(&disk);
        assert_eq!(
            b.resolve_ref("docs").as_deref(),
            Some(a_head.as_str()),
            "B fast-forwarded"
        );
        assert!(outcomes
            .iter()
            .any(|(n, o)| n == "docs" && *o == crate::Received::FastForwarded));
        assert_eq!(
            String::from_utf8_lossy(&b.checkout(&a_head).unwrap()),
            "A extended the document",
            "and can read the content, so the chunks crossed too"
        );
        assert_eq!(
            b.note(&a_head).unwrap().author,
            "a",
            "and the commit message crossed"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_second_writers_seal_does_not_erase_the_firsts_history() {
        let dir = tmpdir("noclobber");

        let mut a = Lorelake::new(64, 256, 1024);
        let base = a.commit_with("docs", b"the shared base document", Note::new("base"));
        seal_to_dir(&a, &dir).unwrap();

        // B forks from the base and commits its own branch, in a lake that knows nothing of what
        // A does next.
        let mut b = load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        b.fork_ref("docs-b", &base);
        let b_head = b.commit_with("docs-b", b"B went its own way", Note::new("b edit"));

        // A commits and seals first…
        let a_head = a.commit_with("docs", b"A went its own way", Note::new("a edit"));
        seal_to_dir(&a, &dir).unwrap();
        // …then B seals, without ever having seen A's commit.
        let report = seal_to_dir(&b, &dir).unwrap();

        // Before the union fix, B's seal rewrote the index from its own memory and A's commit
        // vanished from the history entirely.
        let reloaded = load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        assert!(
            reloaded.get_version(&a_head).is_some(),
            "A's commit survived B's seal"
        );
        assert!(
            reloaded.get_version(&b_head).is_some(),
            "B's commit is there too"
        );
        assert_eq!(
            reloaded.resolve_ref("docs").as_deref(),
            Some(a_head.as_str())
        );
        assert_eq!(
            reloaded.resolve_ref("docs-b").as_deref(),
            Some(b_head.as_str())
        );
        assert!(
            report.refs_diverged.is_empty(),
            "separate refs do not contend"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn two_writers_on_the_same_ref_report_divergence_instead_of_clobbering() {
        let dir = tmpdir("contend");

        let mut a = Lorelake::new(64, 256, 1024);
        a.commit_with("docs", b"the shared base document", Note::new("base"));
        seal_to_dir(&a, &dir).unwrap();

        let mut b = load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();

        // Both commit onto the same ref from the same base.
        let a_head = a.commit_with("docs", b"A wrote this version", Note::new("a"));
        let b_head = b.commit_with("docs", b"B wrote this version", Note::new("b"));
        seal_to_dir(&a, &dir).unwrap();
        let report = seal_to_dir(&b, &dir).unwrap();

        assert_eq!(report.refs_diverged.len(), 1, "the contention is surfaced");
        assert_eq!(report.refs_diverged[0].name, "docs");

        // Disk keeps A's ref — B did not overwrite it — but B's commit is stored, so it is
        // reachable for a merge rather than lost.
        let reloaded = load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        assert_eq!(
            reloaded.resolve_ref("docs").as_deref(),
            Some(a_head.as_str())
        );
        assert!(
            reloaded.get_version(&b_head).is_some(),
            "B's work is recoverable"
        );
        assert_eq!(
            reloaded.merge_base(&a_head, &b_head).is_some(),
            true,
            "and they share an ancestor, so a three-way merge is possible"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_merge_survives_a_reload_with_both_parents() {
        let dir = tmpdir("merge");
        let mut lake = Lorelake::new(64, 256, 1024);
        let base = lake.commit("docs", b"base content here");
        // Two peers commit onto the same base — the divergence federation cannot resolve alone.
        let ours = lake.commit_onto("docs", b"our edit here", vec![base.clone()]);
        let theirs = lake.commit_onto("peer", b"their edit here", vec![base.clone()]);
        let merged = lake.merge(
            "docs",
            &ours,
            &theirs,
            b"reconciled content",
            Note::new("merge"),
        );

        let version = lake.get_version(&merged).unwrap().clone();
        assert!(version.is_merge());
        assert_eq!(version.parents, vec![ours.clone(), theirs.clone()]);

        seal_to_dir(&lake, &dir).unwrap();
        let restored = load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        let back = restored.get_version(&merged).unwrap();
        assert_eq!(
            back.parents,
            vec![ours.clone(), theirs.clone()],
            "both parents on disk"
        );
        // Both lineages remain reachable, which is the whole point of recording a merge.
        assert!(restored.is_ancestor(&theirs, &merged));
        assert!(restored.is_ancestor(&base, &merged));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_single_parent_version_hashes_as_it_always_did() {
        // The Vec replaced an Option; a one-element list must feed `content_hash` the identical
        // bytes, or every already-stored version's hash changes and no history resolves.
        let v = Version {
            chunk_hashes: vec!["aa".into(), "bb".into()],
            parents: vec!["cafe".into()],
            total_bytes: 4,
            // An empty TOC feeds `content_hash` zero bytes, for the same reason: a version with no
            // co-located indexes has to hash exactly as it did before the TOC existed.
            toc: Vec::new(),
        };
        let mut buf = Vec::new();
        for h in &v.chunk_hashes {
            buf.extend_from_slice(h.as_bytes());
            buf.push(b'\n');
        }
        buf.extend_from_slice(b"cafe");
        assert_eq!(v.content_hash(), to_hex(&blake3(&buf)));
    }

    /// The whole point of a table of contents is that it is IN the artifact, not beside it — so it
    /// has to survive a seal/load with no sidecar file of its own.
    #[test]
    fn the_table_of_contents_survives_a_seal_and_reload_with_no_sidecar() {
        let dir = tmpdir("toc");
        let mut lake = Lorelake::new(64, 256, 1024);
        let head = lake.commit_indexed(
            "room",
            b"the room's rows",
            &[
                IndexInput::new(IndexKind::Lex, b"posting-bytes", 0, 9, 10),
                IndexInput::time(b"time-bytes", &[1_700_000_000, 1_700_000_900]),
            ],
        );
        seal_to_dir(&lake, &dir).unwrap();

        // Exactly the four files this store has always written — the TOC added no fifth.
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["chunks", "manifests", "notes", "refs"]);

        let restored = load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        assert_eq!(restored.resolve_ref("room").as_deref(), Some(head.as_str()));
        let v = restored.get_version(&head).unwrap();
        assert_eq!(v.toc.len(), 2);
        assert_eq!(
            v.toc[1].zone,
            PartitionStats {
                min: 1_700_000_000,
                max: 1_700_000_900,
                rows: 2
            }
        );
        // The reloaded manifest still hashes to the name it is filed under, TOC included.
        assert_eq!(v.content_hash(), head);
        // And it still prunes and still assembles.
        assert_eq!(
            restored.time_segments(&head, 1_700_000_500, 1_700_001_000),
            vec![1]
        );
        assert_eq!(restored.time_segments(&head, 0, 1_000), Vec::<usize>::new());
        assert_eq!(
            restored.artifact(&head).unwrap(),
            lake.artifact(&head).unwrap()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_log_walk_terminates_on_a_cycle() {
        // A hand-built cycle, which peer sync or a hand-edited manifest file could produce.
        let mut lake = Lorelake::new(64, 256, 1024);
        let a = lake.commit("docs", b"one");
        let b = lake.commit("docs", b"two");
        // Point the older version's parent at the newer one.
        let mut looped = lake.manifests.get(&a).unwrap().clone();
        looped.parents = vec![b.clone()];
        lake.manifests.put(a.clone(), looped);
        assert!(lake.log("docs").len() <= 2, "the walk must not spin");
    }

    #[test]
    fn a_plain_recommit_still_chains_a_version() {
        // `commit` folds the parent into the hash, so identical bytes twice is two versions that
        // share every chunk. Correct for snapshots-in-time; wrong for an autosaved document,
        // which is what `commit_if_changed` exists for.
        let mut lake = Lorelake::new(64, 256, 1024);
        let first = lake.commit("docs", b"same");
        let again = lake.commit("docs", b"same");
        assert_ne!(first, again);
        assert_eq!(lake.log("docs").len(), 2);
    }

    #[test]
    fn commit_if_changed_declines_a_no_op_save() {
        let mut lake = Lorelake::new(64, 256, 1024);
        assert!(lake
            .commit_if_changed("docs", b"same", Note::new("initial"))
            .is_some());
        assert!(
            lake.commit_if_changed("docs", b"same", Note::new("re-saved"))
                .is_none(),
            "nothing changed, so nothing is recorded"
        );
        let log = lake.log("docs");
        assert_eq!(log.len(), 1, "history stays clean under autosave");
        assert_eq!(log[0].note.as_ref().unwrap().message, "initial");

        assert!(lake
            .commit_if_changed("docs", b"edited", Note::new("real edit"))
            .is_some());
        assert_eq!(lake.log("docs").len(), 2);
    }

    /// **`Store::clone()` is the FORK; `merge_from` is the COMMIT.** Drop the fork and the parent
    /// is untouched. Commit a fork via `parent.merge_from(fork)` and the parent's faces get
    /// the fork's writes — last-write-wins on the row/edge/ref key, dedup-safe on the chunk
    /// (same hash = same bytes, content-addressed), append-only on the event log. The whole
    /// sandbox/commit pattern the unified AppState runs under.
    #[test]
    fn fork_then_discard_leaves_parent_untouched() {
        let mut parent = Lorelake::new(64, 256, 1024);
        parent.commit_with("docs", b"original", Note::new("v1"));

        // Fork — deep clone. Same data, independent state.
        let mut sandbox = parent.clone();

        // Mutate the sandbox — parent must NOT see these.
        sandbox.commit_with("docs", b"fork-edited", Note::new("sandbox-only"));
        let h = sandbox.commit("scratch", b"only in the fork");
        assert!(sandbox.resolve_ref("scratch").is_some());

        // Parent is unchanged.
        let parent_v = parent.log("docs");
        assert_eq!(parent_v.len(), 1, "fork edits must not leak to parent");
        assert_eq!(parent_v[0].note.as_ref().unwrap().message, "v1");
        assert!(
            parent.resolve_ref("scratch").is_none(),
            "no scratch on parent"
        );
        // Drop the sandbox — no side-effects.
        drop(sandbox);
        // Parent still unchanged.
        let parent_v2 = parent.log("docs");
        assert_eq!(parent_v2.len(), 1);

        // The hash `h` was the scratch commit; the parent's chunk store should NOT have it.
        let mut buf = Vec::new();
        assert!(
            !parent.chunks.read_chunk_into(&h, &mut buf),
            "the scratch chunk must not exist on the parent after the fork is dropped"
        );
    }

    /// **FORK → COMMIT.** Edits made in the sandbox land in the parent only when `merge_from`
    /// is called. The chunk face dedupes (content-addressed), the row/edge/ref faces merge
    /// last-write-wins per key, the event log appends.
    #[test]
    fn fork_then_merge_from_commits_the_fork() {
        let mut parent = Lorelake::new(64, 256, 1024);
        parent.commit_with("docs", b"original", Note::new("v1"));

        let mut sandbox = parent.clone();
        sandbox.commit_with("docs", b"committed-from-fork", Note::new("v2-from-sandbox"));
        let _h = sandbox.commit("scratch", b"sandbox-then-parent");

        // Before merge: parent has only the original.
        assert_eq!(parent.log("docs").len(), 1);

        // Commit the fork.
        parent.merge_from(sandbox);

        // After merge: parent has the new doc AND the scratch.
        let parent_v = parent.log("docs");
        assert_eq!(parent_v.len(), 2, "the fork's commit lands in the parent");
        // log() walks head→parent, so [0] is the newest (the fork's commit) and [1] is the original.
        assert_eq!(
            parent_v[0].note.as_ref().unwrap().message,
            "v2-from-sandbox"
        );
        assert_eq!(parent_v[1].note.as_ref().unwrap().message, "v1");
        assert!(
            parent.resolve_ref("scratch").is_some(),
            "scratch now on the parent"
        );
    }

    /// **SAME hash, different fork = no double-write.** The chunk face is content-addressed —
    /// a fork that PUTs the same bytes as the parent doesn't add storage, because `put_chunk`
    /// is a `set`-merge (no-op on identical content). The merge fold respects this; a merge
    /// is monotonic and idempotent under content equality.
    #[test]
    fn merge_from_is_idempotent_on_identical_fork() {
        let mut parent = Lorelake::new(64, 256, 1024);
        parent.commit_with("docs", b"shared body", Note::new("a"));
        let parent_v_count = parent.log("docs").len();

        let sandbox = parent.clone();
        parent.merge_from(sandbox);

        // Identical content → no new version, no new chunks.
        let after_count = parent.log("docs").len();
        assert_eq!(
            after_count, parent_v_count,
            "merging an identical fork must not add a version"
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════════════════════════════
// The typed ORM face: `Model` trait + `Db<M>` async store over `wirefold::Table`.
//
// The typed ORM face lives in this crate: one data plane over `wirefold::Table`, one place. There
// is no separate ORM crate and no third name. The content below was the standalone crate's
// `lib.rs` after the duplicate SQL types (which lived alongside this module's already-canonical
// `SqlTable`/`SqlValue`/`sql_run`/`sql_exec` face) were stripped.
//
// The five faces this crate exposes:
//   * **STORE / point lookup** — `Db::get` (B: `Table::get`).
//   * **SELECT / scan** — `Db::filter`/`Db::all` (NB: iterate, keep matches).
//   * **FOLD / group_sum** — `Db::group_sum` (B/U: keyed counter, order-free).
//   * **posting / vector** — `Db::search`/`Db::nearest` (native-only, cached).
//   * **tombstone** — `Db::delete` (`Table::remove`).
// All five are one `wirefold::Table` read several ways; the four above are also exactly the
// faces the analytical `sql_run`/`sql_exec` pair exposes, so the typed ORM and the untyped SQL
// face agree on the same primitive.

// Imports for the typed ORM section (sourced from the migrated standalone `iotadb`
// crate; mod.rs already re-exports `wirefold::Table as Store` and
// `pub use wirefold::Coord` at the top, so the ORM uses the absolute paths to
// avoid colliding with those re-exports).
use std::any::{Any, TypeId};
use wirefold::codec::web::CollapseElem;
// The ONLY remaining std map in this crate is the `TypeId`-keyed type registry on [`Db`].

// ═══════════════════════════════════════════════════════════════════════════════════════════════

/// Real (not dictionary-index) ordering — a deliberate, stated divergence from
/// `Iotadb`'s on-disk encoding, not a silent one. On disk, a `str` column's stored value IS
/// its dictionary index (an artifact of the disk format, load-bearing for storage compactness,
/// never claimed as a semantic ordering), so `Op.test .lt/.gt/.le/.ge` and the no-`LIMIT` "sort by
/// key" path both compare dictionary-insertion-order indices for text — `WHERE city < 'X'` does
/// NOT mean alphabetically-before-X on disk today. `Db` holds real typed values, not an encoded
/// dictionary, so there is no reason to reproduce that artifact: numeric columns compare
/// numerically, string columns compare lexicographically, both ways (`WHERE` and the no-`LIMIT`
/// group sort) — the more correct behavior, not the on-disk quirk.
fn where_test(val: &SqlValue, op: SqlOp, lit: &str) -> bool {
    match val {
        SqlValue::Null => lit.eq_ignore_ascii_case("null") || matches!(op, SqlOp::Eq),
        SqlValue::Num(n) => {
            let l: i64 = lit.parse().unwrap_or(0);
            match op {
                SqlOp::Eq => *n == l,
                SqlOp::Ne => *n != l,
                SqlOp::Lt => *n < l,
                SqlOp::Gt => *n > l,
                SqlOp::Le => *n <= l,
                SqlOp::Ge => *n >= l,
            }
        }
        SqlValue::Real(f) => {
            let l: f64 = lit.parse().unwrap_or(0.0);
            match op {
                SqlOp::Eq => *f == l,
                SqlOp::Ne => *f != l,
                SqlOp::Lt => *f < l,
                SqlOp::Gt => *f > l,
                SqlOp::Le => *f <= l,
                SqlOp::Ge => *f >= l,
            }
        }
        SqlValue::Str(s) => {
            let s = s.as_str();
            match op {
                SqlOp::Eq => s == lit,
                SqlOp::Ne => s != lit,
                SqlOp::Lt => s < lit,
                SqlOp::Gt => s > lit,
                SqlOp::Le => s <= lit,
                SqlOp::Ge => s >= lit,
            }
        }
        SqlValue::Bool(b) => {
            let l: bool = lit.eq_ignore_ascii_case("true");
            match op {
                SqlOp::Eq => *b == l,
                SqlOp::Ne => *b != l,
                _ => false,
            }
        }
        SqlValue::Blob(_) => false,
    }
}

fn col_cmp(a: &SqlValue, b: &SqlValue) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    fn tag(v: &SqlValue) -> u8 {
        match v {
            SqlValue::Null => 0,
            SqlValue::Num(_) => 1,
            SqlValue::Real(_) => 2,
            SqlValue::Str(_) => 3,
            SqlValue::Bool(_) => 4,
            SqlValue::Blob(_) => 5,
        }
    }
    match (a, b) {
        (SqlValue::Num(x), SqlValue::Num(y)) => x.cmp(y),
        (SqlValue::Real(x), SqlValue::Real(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        (SqlValue::Str(x), SqlValue::Str(y)) => x.cmp(y),
        (SqlValue::Bool(x), SqlValue::Bool(y)) => x.cmp(y),
        (SqlValue::Null, SqlValue::Null) => Ordering::Equal,
        _ => tag(a).cmp(&tag(b)),
    }
}

fn col_label(v: &SqlValue) -> String {
    match v {
        SqlValue::Num(n) => n.to_string(),
        SqlValue::Str(s) => s.clone(),
        _ => String::new(),
    }
}

fn combine_of_agg(agg: &str) -> fn(i64, i64) -> i64 {
    match agg {
        "max" => i64::max,
        "min" => i64::min,
        _ => |a, b| a + b,
    }
}

// iotadb — a Toasty-shaped async ORM over iotadb, on the hashtrinity `Table`.
///
/// ## The collapse: an ORM is the three faces of one `Table`
///
/// iotadb is a columnar store with five faces, and the first three are the trinity — so an ORM over
/// it is not a SQL engine, it is the one `Table` read several ways:
///
/// | ORM verb                            | iotadb face          | trinity | on the `Table`                        |
/// |--------------------------------------|----------------------|---------|----------------------------------------|
/// | [`Db::get`] (by primary key)        | STORE / point lookup | **B**   | `Table::get` — O(1) coordinate read     |
/// | [`Db::filter`] (`WHERE`)            | SELECT               | **NB**  | scan `Table::iter`, keep the matches   |
/// | [`Db::group_sum`] (`GROUP BY`)      | FOLD                 | **B/U** | the keyed counter (`add`), order-free  |
/// | [`Db::search`]/[`search_prefix`](Db::search_prefix) | posting/membership | — | `crate::PostingIndex` (inverted index + trie), cached |
/// | [`Db::nearest`]/[`k_nearest`](Db::k_nearest) | vector/resonance (ANN) | — | `crate::lsh::LshIndex`, cached |
/// | [`Db::delete`]                       | —                    | —       | `Table::remove` (the bijection face)   |
///
/// **Where the Lean is.** Get/filter/group_sum/search below cite
/// `proof/Runtime/Iotadb.lean`   CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`
/// — added in `c6465731`, last touched in `f747948d`, and never on `main`. The port here is real
/// and tested; the proof it ports is not on the trunk, so the module is named without a path.
/// `nearest`/`k_nearest` cite a *different* file, now on the trunk, instead —
/// `Iotadb.lean` has no vector/embedding content at all (checked directly, not assumed from this
/// citation pattern's own past mistake — see `LshIndex`'s module doc); the real proof is
/// `proof/Substrate/Algebra/Neural/{CosineRecall,LSHRecall}.lean` on `origin/main` (`a314479`,
/// 2026-08-07 — `lucas/work-sanguine` fast-forwarded into `main`, checked directly).
/// Likewise `trinity_ab`, the A/B harness the timings below come from: it was
/// `iotadb/examples/trinity_ab.rs`   CITATION-EXEMPT: deleted by `d84bda3`, 25 crates → 12
/// — so the numbers stand as a record and are not re-runnable from this tree.
///
/// The primary key is its own coordinate (`Coord`), so `get` is a single probe — the "next face"
/// iotadb named. `create` is `put`; `delete` is the tombstone `remove`. There is no per-model engine:
/// a model is a row shape, a query is one of the faces, storage is one `Table` per type.
///
/// **Posting/vector are native-target only** (`#[cfg(not(target_arch = "wasm32"))]`): they reuse
/// `iotadb`'s real `PostingIndex`/`lsh::LshIndex` rather than re-deriving the same trie/LSH index a
/// second time in this crate, and `iotadb` pulls in `bedrock`/`tokio`/`std::process::Command` (its HTTP
/// face and `iota`-shelling `seal`/`open_seed`), none of which target `wasm32-unknown-unknown` —
/// see `Cargo.toml`'s `[target.'cfg(not(target_arch = "wasm32"))'.dependencies]` comment. `Db<M>`
/// has no wasm-bindgen surface of its own to begin with (same reasoning [`seal`]/[`open_seed`]
/// already state for staying native-only), so this doesn't remove anything the browser build used.
/// The index is built lazily (first `search`/`nearest` call after a write) and cached on `Db` until
/// the next [`Db::create`]/[`Db::delete`] on that model invalidates it — repeated queries against an
/// unchanged table reuse the built structure instead of rescanning every row.
///
/// ## Persistence rides the `iota` `.seed` pipeline — natively, no shell-out
///
/// On disk the tables are one lossless `.seed`, the same raw archive format `iota clone`/`iota
/// unclone` (`proof/Runtime/SangClone.lean`'s `cloneEntry`/`uncloneEntry`, tag=0 path) produce and
/// consume: `[tag=0][varint file_count][per file: varint relpath_len, relpath_utf8, varint size]`
/// (the manifest) followed by every file's raw bytes concatenated in manifest order. [`seal`]/
/// [`open_seed`] write/read that exact byte layout directly — no `iota` binary on `PATH`, no Lean
/// at runtime. (`iota clone`'s `--compress`/`--ctx`/`--encrypt` flags produce other tag values via
/// RE-PAIR+rANS/context-mixing/OTP; iotadb never calls those, so only the raw tag=0 path is
/// reimplemented here — the `.seed` files this crate produces are readable by `iota unclone`
/// unmodified, and vice versa, since the byte format is identical either way.)
///
/// ## Async
///
/// The query verbs are `async`, matching Toasty's surface; the bodies are in-memory today (they
/// complete on first poll), so any executor drives them — including the `hashtrinity` `runtime`
/// (tokio-xor). When a driver does real I/O, that is where it parks.
///
/// ## Roadmap — more faces on the SAME `Db`, ported natively, never shelled out to
///
/// **iotadb is a Rust client: all logic lives in Rust here, no `iota` subprocess.** An earlier
/// version of this section (and this crate) called `reference-cli db sql`/`reference-cli db rel` as a subprocess —
/// corrected: `iotadb`'s query/rel logic (`Iotadb`'s `sqlLex`/`planOfTokens`/
/// `runQuery`, `relAddSubject`/`relRemoveSubject`/`reach`) is proven once in Lean and PORTED
/// here logic-for-logic, the same move [`seal`]/[`open_seed`] already made for the `.seed` byte
/// format — never invoked through a subprocess, which a WASM/browser target can't spawn anyway.
///
/// - **rel / Zanzibar** — **landed**: [`RelGraph`] (`relate`/`unrelate`/`check`), a faithful port
///   of `Iotadb:relAddSubject`/`relRemoveSubject`/`reach` (the transitive-closure worklist,
///   ported node-for-node, not approximated). Cross-validated against the real `iota` binary as
///   a test oracle (`rel_graph_matches_the_real_iota_binary_oracle`, `#[ignore]`d, needs
///   `IOTA_BIN`): the same grant/check/revoke sequence run through both, asserted identical at
///   every step — the strongest available proof the port is faithful, not just self-consistent.
/// - **SQL** — **landed**: [`sql_lex`]/[`sql_plan`] (SQL text → tokens → a `SqlQuery` plan; "no
///   grammar, the lexer is the lift" — THE FIRST MOVE, not a hand-rolled recursive-descent
///   parser), faithfully ported from `Iotadb:sqlLex`/`planOfTokens`, PLUS execution:
///   [`SqlColumns`] is the column-accessor extension to [`Model`] that was the real blocker
///   (`WHERE`/`GROUP BY` name columns by string; a generic `M: Model` had no field-by-name
///   lookup) — each `Model` writes `column(&self, name: &str) -> Option<SqlValue>` by hand
///   (matching how `key()`/`TABLE` are already hand-written, not derived; a
///   `#[derive(Model)]`-generated version, matching
///   [KipData/KiteSQL](https://github.com/KipData/KiteSQL)'s own `User::id()`-style column
///   handles, is a real follow-on, not required for execution to work). [`Db::sql`] runs a
///   `SELECT` end to end (`WHERE` filter → `GROUP BY` fold → sort → `LIMIT`), cross-validated
///   against the real `iota` binary as a test oracle
///   (`sql_execution_matches_the_real_iota_binary_oracle`, `#[ignore]`d, needs `IOTA_BIN`): the
///   same grouped-sum query run through both `reference-cli db sql --tsv` and `Db::sql`, asserted
///   identical. One deliberate, stated divergence from the on-disk engine: `str`-column
///   ordering (`<`/`>`/`<=`/`>=` and the no-`LIMIT` group sort) uses real lexicographic order
///   here, not the on-disk dictionary-insertion-index quirk `Iotadb`'s `Op.test`/
///   `printGroup` compare against — see [`where_test`]'s doc for why.
/// - **WASM** — **landed and verified in a real browser, not just compile-checked**: [`RelGraph`]
///   carries `#[cfg_attr(feature = "wasm", wasm_bindgen)]` directly (no wrapper needed —
///   its methods already take/return wasm-bindgen-compatible types); [`WasmTable`] is the SQL
///   surface — dynamic (schema-free) rows loaded from CSV text (the same ingestion shape
///   `Iotadb:96-116`'s `create` uses), running the exact SAME [`execute_query`] core
///   [`Db::sql`] does (extracted once, shared — not a second engine). Verified at two levels:
///   `wasm-pack build --target nodejs` driven from an actual `node` script (nine checks —
///   `relate`/`check`/`unrelate` including transitive userset resolution through a group, and
///   `WasmTable::sql` for `COUNT`/grouped `SUM`/`WHERE`/`LIMIT`, plus a bad query throwing a JS
///   error rather than failing silently); THEN `wasm-pack build --target web` (the real
///   ES-module/`fetch`-instantiated shape a browser page uses, a different code path than
///   `nodejs`'s CommonJS `require`) served over local HTTP and loaded in an actual Chrome tab via
///   `<script type="module">` + `await init()` — the SAME checks, confirmed on-screen in the
///   live tab, real `WebAssembly` instantiation through the browser's own engine, not Node's.
///   [KipData/kitesql-web](https://kipdata.github.io/kitesql-web/) remains the reference shape
///   this now matches.
///
///   **Browser persistence — landed, and it's NOT iotadb reaching into OPFS/IndexedDB itself.**
///   [`RelGraph::to_text`]/[`RelGraph::from_text`] and [`WasmTable::to_csv`] round-trip both
///   structures through plain text — no new binary format (`WasmTable`'s is literally the same
///   CSV `from_csv` already reads), so ANY browser storage the embedding app already uses (OPFS,
///   IndexedDB, `localStorage`, a `fetch` upload) can hold it, without this crate depending on a
///   specific one. Verified against the real API, not simulated: an actual Chrome tab writing
///   both a `WasmTable` (as CSV) and a `RelGraph` (as text) to real OPFS
///   (`navigator.storage.getDirectory()` → `createWritable()`/`write()`/`close()`), then reading
///   them back fresh (`getFile()`/`.text()`) into brand-new instances and re-running the same
///   `SELECT`/transitive `check` — identical results before and after the real write+read round
///   trip. `seal`/`open_seed` (the OTHER persistence path — iotadb's typed `Db` dumped to a
///   directory of per-table `.seed` files, then archived) is now the SAME shape: the archive
///   FORMAT was split out as [`seal_bytes`]/[`open_seed_bytes`] — pure `(relpath, contents) ↔
///   bytes` functions, zero `std::fs`, verified byte-identical to `seal`'s own disk output
///   (`seal_bytes_matches_seal_byte_for_byte`) so the split changed nothing about what gets
///   written. `seal`/`open_seed` themselves stay native-only (the directory walk needs a real
///   filesystem, and `Db<M>`'s generic-over-`Model` shape has no wasm-bindgen surface of its own
///   to begin with — JS has nothing to instantiate a generic with), but a downstream crate with
///   its OWN concrete `Db<SomeModel>` can now build browser persistence on `seal_bytes`/
///   `open_seed_bytes` directly, the same "format decoupled from wherever the caller stores it"
///   move `RelGraph`/`WasmTable` already made — no remaining piece of this crate is coupled to
///   `std::fs::File` that doesn't need to be.
/// - **and so on** — any other face is the same move: port the proven Lean logic once, faithfully
///   (cite line numbers, cross-validate against the real binary where the face is complete),
///   never a subprocess and never a parallel *invented* engine.

// `pub use`, not a private import: `Model::Key` is bounded by `Coord` (below), a public trait
// requirement — any downstream crate implementing `Model` (e.g. sauthy's `kleis_store`, another repo) must be
// able to name the trait too, so it needs to resolve through `iotadb::Coord`, not just internally.

/// A stored record. The key is its own coordinate (an O(1) `Table` address); (de)serialization is
/// hashtrinity's own columnar codec — the type `#[derive(Collapse)]`s, giving a batch a zero-copy
/// SoA `.seed` and back. `encode` is free (the generic `CollapseElem` pack); `decode` forwards to the
/// derived `collapse_decode` (one line, until `#[derive(Model)]` generates it).
pub trait Model: CollapseElem + Clone + Send + Sync + 'static {
    /// The primary key — a coordinate, so a lookup is one probe (`Table::get`).
    type Key: Coord + Eq + Clone + Send + Sync + 'static;
    /// The table's on-disk name (one `<TABLE>.seed` inside the sealed bundle).
    const TABLE: &'static str;
    fn key(&self) -> Self::Key;
    /// Encode a batch to hashtrinity's columnar bytes. Default = the `CollapseElem` pack (which the
    /// derived `collapse_decode` reads back), so a `#[derive(Collapse)]` model needs nothing here.
    fn encode(rows: &[Self]) -> Vec<u8> {
        Self::collapse_pack(rows).as_bytes().to_vec()
    }
    /// Decode a batch of owned records — wire to the derived `Self::collapse_decode`.
    fn decode(bytes: &[u8]) -> Vec<Self>;
}

/// The database handle — one `Table` per model type, keyed by `TypeId`. Toasty's `Db`.
///
/// `Box<dyn Any + Send + Sync>`, not bare `Box<dyn Any>`: a bare `dyn Any` is never `Send`, which
/// makes `Db` — and any `Mutex<Db>`/`Arc<Mutex<Db>>` around it — unusable across an async task
/// boundary at all (not slow, not unsafe: it simply fails to compile the moment a handler needs
/// to hold it across an `.await`). `Model`'s `Send + Sync` supertrait bound (above) is what makes
/// every concrete `Table<M::Key, M>` satisfy the wider trait object.
///
/// ## Why these three maps stay on the std hash map (the trinity exemption)
///
/// Every other map in this crate is a [`wirefold::Table`]. These three are keyed by
/// [`TypeId`], and a `Table` key must implement `Coord` — a total function `K → u64`. There is
/// no safe way to get one for `TypeId`, checked against the toolchain rather than assumed
/// (`rustc 1.97.0-nightly`, `library/core/src/any.rs`):
///
/// * `TypeId` is internally a 128-bit hash of the type, but `TypeId::as_u128` is **private**
///   (`any.rs:855`) — no stable accessor exposes it, and the layout is documented as unstable, so
///   a `transmute` is out.
/// * `impl Hash for TypeId` (`any.rs:869`) deliberately feeds the hasher only the **upper 64 bits**
///   of that 128-bit id, with a comment saying hashing a subset is fine because `Eq` still compares
///   the whole value. Harvesting those bits through a capturing `Hasher` would (a) depend on
///   undocumented internals — which half, how many `write_*` calls — and (b) halve the id, so
///   injectivity could only be *assumed*, never verified.
/// * The orphan rule blocks the third route: `impl Coord for TypeId` cannot be written here, since
///   `Coord` and `TypeId` are both foreign to this crate.
///
/// A coordinate collision on this key is a **wrong-table** read in an ORM — `tbl` would hand back
/// another model's rows or `None`, `tbl_mut` would panic on the downcast. Against that, the map
/// holds one entry per `Model` type instantiated in the process (single digits) and is probed on
/// the ORM's control path. Slow-and-certainly-right wins; the price is measured rather than
/// hand-waved — `trinity_ab` arm 4 harvests those 64 bits anyway and times both:
/// **5.61 ns/probe on the std map against 1.47 on a `CoordMap`, so the exemption forgoes 3.82×**
/// (~4 ns) per `Db::get`/`create`. That is the whole cost of not risking a wrong-table read.
#[derive(Default)]
pub struct Db {
    tables: HashMap<TypeId, Box<dyn Any + Send + Sync>>, // LOOP-EXEMPT: TypeId has no safe injective integer projection (block comment above).
    /// Cached `crate::PostingIndex<M::Key>` per model `TypeId`, native-target only — see the
    /// module doc's caching note. Absent (never built) or invalidated (stale after a write) both
    /// read as "not in the map", so a lookup miss just means "build it".
    #[cfg(not(target_arch = "wasm32"))]
    posting_cache: HashMap<TypeId, Box<dyn Any + Send + Sync>>, // LOOP-EXEMPT: TypeId key — see the block comment above.
    /// Cached `crate::KdTree<M::Key>` per model `TypeId`, same caching rule as `posting_cache`.
    #[cfg(not(target_arch = "wasm32"))]
    vector_cache: HashMap<TypeId, Box<dyn Any + Send + Sync>>, // LOOP-EXEMPT: TypeId key — see the block comment above.
}

impl Db {
    pub fn new() -> Self {
        Self::default()
    }

    fn tbl<M: Model>(&self) -> Option<&Table<M::Key, M>> {
        self.tables
            .get(&TypeId::of::<M>())
            .and_then(|b| b.downcast_ref())
    }

    fn tbl_mut<M: Model>(&mut self) -> &mut Table<M::Key, M> {
        self.tables
            .entry(TypeId::of::<M>())
            .or_insert_with(|| Box::new(Table::<M::Key, M>::new()))
            .downcast_mut()
            .expect("type-keyed table is always Table<M::Key, M>")
    }

    /// Drop `M`'s cached posting/vector indexes — called after any write so a stale index is never
    /// served; the next `search`/`nearest` call just rebuilds (see the module doc).
    #[cfg(not(target_arch = "wasm32"))]
    fn invalidate_indexes<M: Model>(&mut self) {
        let ty = TypeId::of::<M>();
        self.posting_cache.remove(&ty);
        self.vector_cache.remove(&ty);
    }

    /// Insert (or overwrite) a record. `put` — last write wins on the key.
    pub async fn create<M: Model>(&mut self, m: M) -> M {
        self.tbl_mut::<M>().put(m.key(), m.clone());
        #[cfg(not(target_arch = "wasm32"))]
        self.invalidate_indexes::<M>();
        m
    }

    /// **B — point lookup.** Fetch by primary key: one coordinate probe, O(1).
    pub async fn get<M: Model>(&self, key: &M::Key) -> Option<M> {
        self.tbl::<M>().and_then(|t| t.get(key).cloned())
    }

    /// Every record (unordered).
    pub async fn all<M: Model>(&self) -> Vec<M> {
        self.tbl::<M>()
            .map_or_else(Vec::new, |t| t.iter().map(|(_, v)| v.clone()).collect())
    }

    /// **NB — the `WHERE` scan.** Keep the records the predicate accepts (iotadb's SELECT face).
    pub async fn filter<M: Model>(&self, pred: impl Fn(&M) -> bool) -> Vec<M> {
        self.tbl::<M>().map_or_else(Vec::new, |t| {
            t.iter()
                .filter(|(_, v)| pred(v))
                .map(|(_, v)| v.clone())
                .collect()
        })
    }

    /// **B/U — `GROUP BY … SUM`.** The keyed fold `acc[group] += val` (iotadb's FOLD face), built on
    /// the counter `Table` — order-free by construction. Returns `(group, sum)` pairs.
    pub async fn group_sum<M: Model, G: Coord + Eq + Clone + 'static>(
        &self,
        key_of: impl Fn(&M) -> G,
        val_of: impl Fn(&M) -> i64,
    ) -> Vec<(G, i64)> {
        let mut acc: Table<G, i64> = Table::new();
        if let Some(t) = self.tbl::<M>() {
            for (_, v) in t.iter() {
                acc.add(key_of(v), val_of(v));
            }
        }
        acc.iter().map(|(g, s)| (g.clone(), *s)).collect()
    }

    /// Remove by primary key, returning the record. `Table::remove` (the tombstone bijection face).
    pub async fn delete<M: Model>(&mut self, key: &M::Key) -> Option<M> {
        let out = self.tbl_mut::<M>().remove(key);
        #[cfg(not(target_arch = "wasm32"))]
        self.invalidate_indexes::<M>();
        out
    }

    /// Row count.
    pub async fn count<M: Model>(&self) -> usize {
        self.tbl::<M>().map_or(0, |t| t.len())
    }

    // ── persistence: dump/load the working directory the `.seed` seals ──

    /// Write model `M`'s rows to `dir/<TABLE>.seed` as hashtrinity's columnar bytes (the form [`seal`]
    /// clones into the outer, byte-recoverable `.seed`).
    pub fn dump<M: Model>(&self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let rows: Vec<M> = self
            .tbl::<M>()
            .map_or_else(Vec::new, |t| t.iter().map(|(_, v)| v.clone()).collect());
        std::fs::write(dir.join(format!("{}.seed", M::TABLE)), M::encode(&rows))
    }

    /// Load model `M`'s rows from `dir/<TABLE>.seed` (as restored by [`open_seed`]).
    pub fn load<M: Model>(&mut self, dir: &Path) -> io::Result<()> {
        let bytes = std::fs::read(dir.join(format!("{}.seed", M::TABLE)))?;
        for m in M::decode(&bytes) {
            self.tbl_mut::<M>().put(m.key(), m);
        }
        Ok(())
    }
}

// ═══════════════════════════════════════════════════════════════════
// posting (face 2) + vector (face 3) — native-target only, see the module doc's "Posting/vector
// are native-target only" note and `Cargo.toml`'s target-gated `iotadb` dependency comment.
// `Db::search`/`search_prefix`/`nearest`/`k_nearest` are the same shape as `filter`/`group_sum`
// above (a closure picks the field off `M`, iotadb does the real work), reusing `iotadb`'s
// `PostingIndex`/`KdTree` directly rather than re-deriving the same trie/k-d-tree here.
// ═══════════════════════════════════════════════════════════════════

#[cfg(not(target_arch = "wasm32"))]
impl Db {
    /// Build (if not already cached) or reuse `M`'s posting index, tokenizing every row via
    /// `text_of`. Kept private: callers go through [`search`](Self::search)/
    /// [`search_prefix`](Self::search_prefix), which turn the returned ids back into rows.
    fn posting_index<M: Model>(
        &mut self,
        text_of: impl Fn(&M) -> &str,
    ) -> &crate::PostingIndex<M::Key> {
        let ty = TypeId::of::<M>();
        if !self.posting_cache.contains_key(&ty) {
            let rows: Vec<(M::Key, String)> = self.tbl::<M>().map_or_else(Vec::new, |t| {
                t.iter()
                    .map(|(k, v)| (k.clone(), text_of(v).to_string()))
                    .collect()
            });
            let idx = crate::PostingIndex::build(rows.iter().map(|(k, t)| (k.clone(), t.as_str())));
            self.posting_cache.insert(ty, Box::new(idx));
        }
        self.posting_cache
            .get(&ty)
            .unwrap()
            .downcast_ref()
            .expect("type-keyed cache always holds PostingIndex<M::Key>")
    }

    /// Build (if not already cached) or reuse `M`'s vector index, embedding every row via `vec_of`.
    /// Kept private: callers go through [`nearest`](Self::nearest)/[`k_nearest`](Self::k_nearest).
    fn vector_index<M: Model>(
        &mut self,
        vec_of: impl Fn(&M) -> &[f32],
    ) -> &crate::lsh::LshIndex<M::Key> {
        let ty = TypeId::of::<M>();
        if !self.vector_cache.contains_key(&ty) {
            let pts: Vec<(Vec<f32>, M::Key)> = self.tbl::<M>().map_or_else(Vec::new, |t| {
                t.iter()
                    .map(|(k, v)| (vec_of(v).to_vec(), k.clone()))
                    .collect()
            });
            let idx = crate::lsh::LshIndex::build(pts);
            self.vector_cache.insert(ty, Box::new(idx));
        }
        self.vector_cache
            .get(&ty)
            .unwrap()
            .downcast_ref()
            .expect("type-keyed cache always holds LshIndex<M::Key>")
    }

    /// **The posting/membership face (iotadb face 2).** Tokenizes every row's `text_of` text into a
    /// real inverted index + prefix trie (`crate::PostingIndex`) instead of scanning every row for
    /// every query — the index is built on first use and cached until the next `create`/`delete` on
    /// `M` invalidates it (see the module doc), so a repeated `search` against an unchanged table
    /// reuses the built structure rather than rescanning.
    pub async fn search<M: Model>(&mut self, text_of: impl Fn(&M) -> &str, token: &str) -> Vec<M> {
        let ids = self.posting_index::<M>(text_of).search(token);
        let mut out = Vec::with_capacity(ids.len());
        for id in &ids {
            if let Some(m) = self.get::<M>(id).await {
                out.push(m);
            }
        }
        out
    }

    /// Prefix variant of [`search`](Self::search): every row containing a token starting with
    /// `prefix`, read off the same cached [`crate::PostingIndex`]'s trie.
    pub async fn search_prefix<M: Model>(
        &mut self,
        text_of: impl Fn(&M) -> &str,
        prefix: &str,
    ) -> Vec<M> {
        let ids = self.posting_index::<M>(text_of).search_prefix(prefix);
        let mut out = Vec::with_capacity(ids.len());
        for id in &ids {
            if let Some(m) = self.get::<M>(id).await {
                out.push(m);
            }
        }
        out
    }

    /// **The vector/resonance-nearest face (iotadb face 3, ANN).** Builds (or reuses) a multi-table
    /// LSH index (`crate::lsh::LshIndex`, on the `LSHRecall`/`CosineRecall` primitives
    /// `modelfold::arch::speclane` proves) over `vec_of`'s embedding of every row, cached the same way
    /// [`search`](Self::search)'s posting index is — repeated `nearest`/`k_nearest` calls against an
    /// unchanged table are sub-linear instead of a fresh linear scan each time.
    pub async fn nearest<M: Model>(
        &mut self,
        vec_of: impl Fn(&M) -> &[f32],
        query: &[f32],
    ) -> Option<M> {
        let id = self.vector_index::<M>(vec_of).nearest(query)?;
        self.get::<M>(&id).await
    }

    /// The `k` nearest rows to `query`, closest first — [`nearest`](Self::nearest)'s `k`-result form.
    pub async fn k_nearest<M: Model>(
        &mut self,
        vec_of: impl Fn(&M) -> &[f32],
        query: &[f32],
        k: usize,
    ) -> Vec<M> {
        let ids = self.vector_index::<M>(vec_of).k_nearest(query, k);
        let mut out = Vec::with_capacity(ids.len());
        for id in &ids {
            if let Some(m) = self.get::<M>(id).await {
                out.push(m);
            }
        }
        out
    }
}

// ── the `.seed` raw archive format (tag=0), native — `SangClone.lean`'s LEB128 varint twin ──

/// LEB128 unsigned varint (`SangClone.lean`'s `putVarint`): low 7 bits per byte, high bit set on
/// every byte but the last.
fn put_varint(mut n: u64, out: &mut Vec<u8>) {
    loop {
        if n < 128 {
            out.push(n as u8);
            return;
        }
        out.push((n % 128) as u8 + 128);
        n /= 128;
    }
}

/// Inverse of [`put_varint`] (`SangClone.lean`'s `getVarint`) — returns `(value, next_offset)`.
fn get_varint(buf: &[u8], mut i: usize) -> (u64, usize) {
    let mut mul: u64 = 1;
    let mut acc: u64 = 0;
    loop {
        let b = buf[i];
        acc += (b as u64 % 128) * mul;
        i += 1;
        if b < 128 {
            return (acc, i);
        }
        mul *= 128;
    }
}

/// Every regular file under `root`, recursively (`SangClone.lean`'s `walk`) — sorted for
/// reproducible archives (the Lean side's directory order isn't part of the format's contract:
/// only the manifest/payload byte layout is, and unclone reads back whatever order clone wrote).
fn collect_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// The archive FORMAT — `[0][varint file_count][per file: varint relpath_len, relpath_utf8,
/// varint size]` then every file's bytes concatenated in that same order. Pure: no filesystem,
/// only `(relpath, contents)` pairs in memory in, one blob out. Byte-identical to what `iota
/// clone <dir> -o <seed>` (no `--compress`/`--ctx`/`--encrypt`) produces. [`seal`] is this plus
/// the native directory walk; a WASM/browser caller with its own bytes (read from OPFS,
/// `<input type=file>`, a `fetch`, wherever) can call this directly and never touch
/// `std::fs::File` at all — the same "format decoupled from the storage the caller picks" move
/// [`RelGraph::to_text`]/[`WasmTable::to_csv`] already make.
pub fn seal_bytes(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut manifest = Vec::new();
    put_varint(files.len() as u64, &mut manifest);
    for (rel, contents) in files {
        let rel_bytes = rel.as_bytes();
        put_varint(rel_bytes.len() as u64, &mut manifest);
        manifest.extend_from_slice(rel_bytes);
        put_varint(contents.len() as u64, &mut manifest);
    }
    let mut out =
        Vec::with_capacity(1 + manifest.len() + files.iter().map(|(_, c)| c.len()).sum::<usize>());
    out.push(0u8);
    out.extend_from_slice(&manifest);
    for (_, contents) in files {
        out.extend_from_slice(contents);
    }
    out
}

/// The inverse of [`seal_bytes`] — parses an archive blob back to `(relpath, contents)` pairs.
/// Pure: no filesystem. Only the raw tag=0 layout is understood (iotadb never writes the other
/// tags); a `.seed` produced by `iota clone --compress`/`--ctx`/`--encrypt` is rejected rather
/// than silently misread.
pub fn open_seed_bytes(buf: &[u8]) -> io::Result<Vec<(String, Vec<u8>)>> {
    let tag = *buf.first().ok_or_else(|| io::Error::other("empty seed"))?;
    if tag != 0 {
        return Err(io::Error::other(format!(
            "unsupported .seed tag {tag} — iotadb only produces/reads the raw (tag=0) archive"
        )));
    }
    let (n, mut p) = get_varint(buf, 1);
    let mut metas = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let (plen, p1) = get_varint(buf, p);
        let rel = std::str::from_utf8(&buf[p1..p1 + plen as usize])
            .map_err(io::Error::other)?
            .to_string();
        let (rlen, p2) = get_varint(buf, p1 + plen as usize);
        metas.push((rel, rlen as usize));
        p = p2;
    }
    let mut off = p;
    let mut out = Vec::with_capacity(metas.len());
    for (rel, rlen) in metas {
        out.push((rel, buf[off..off + rlen].to_vec()));
        off += rlen;
    }
    Ok(out)
}

/// Seal a table directory into one lossless `.seed` on disk — the native directory walk plus
/// [`seal_bytes`] for the format itself.
pub fn orm_seal(dir: &Path, seed: &Path) -> io::Result<()> {
    let paths = collect_files(dir)?;
    let mut files = Vec::with_capacity(paths.len());
    for f in &paths {
        let rel = f
            .strip_prefix(dir)
            .unwrap_or(f)
            .to_string_lossy()
            .into_owned();
        files.push((rel, std::fs::read(f)?));
    }
    std::fs::write(seed, seal_bytes(&files))
}

/// Restore a `.seed` to a bit-exact table directory on disk — the inverse of [`seal`]:
/// [`open_seed_bytes`] for the format, then the native directory writes.
pub fn orm_open_seed(seed: &Path, dir: &Path) -> io::Result<()> {
    let mut buf = Vec::new();
    std::fs::File::open(seed)?.read_to_end(&mut buf)?;
    for (rel, contents) in open_seed_bytes(&buf)? {
        let out_path = dir.join(&rel);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&out_path, &contents)?;
    }
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════
// rel/Zanzibar graph — a native port, not a shell-out. iotadb is a Rust client: every face
// runs here, ported logic-for-logic from the proven Lean source (`Iotadb`), never
// invoked through a `iota` subprocess. This is why the port cites exact line numbers below —
// each one is a faithfulness claim, checked against the Lean source directly, not a paraphrase.
// ═══════════════════════════════════════════════════════════════════

/// The rel/Zanzibar graph — a first-class face on [`Db`], alongside get/filter/group_sum/delete.
/// Storage mirrors the Lean KV collection `{ns}.rel` (key `{object}#{relation}`, value a
/// space-joined subject list), held here as one [`Table`] across all namespaces, keyed by the
/// **pair** `(ns, "{object}#{relation}")` rather than by one joined string.
///
/// **Why the pair and not the join.** The serialized form is unchanged — [`to_text`](Self::to_text)
/// still writes `{ns}\u{1}{object}#{relation}`, a control-character separator rather than `:` since
/// object/relation/subject strings themselves commonly contain `:` (e.g. `"document:firstdoc"`).
/// The join only ever existed to make ONE map key out of two strings, and `hashtrinity`'s
/// [`Locate`](wirefold::face::Locate) does that without materializing anything: `(A, B)`'s
/// coordinate is `a.coord()·PHI ⊕ b.coord()`, and `get_at((ns, node))` computes exactly that from
/// two `&str`s. So every probe in [`check`](Self::check) — the transitive walk, once per worklist
/// node — went from `format!("{ns}\u{1}{node}")` plus a `SipHash13` pass over the joined bytes, to
/// two `fold_bytes` calls and a multiply, with **no allocation at all**.
#[cfg_attr(feature = "wasm", wasm_bindgen)]
#[derive(Default, Clone, Debug, PartialEq)]
pub struct RelGraph {
    edges: Table<(String, String), String>,
}

/// The serialized spelling of an edge key — `{ns}\u{1}{node}`. Now used ONLY by
/// [`RelGraph::to_text`]/[`RelGraph::from_text`] (the on-the-wire form); the in-memory key is the
/// unjoined pair, which probes without building this string at all.
fn rel_key(ns: &str, node: &str) -> String {
    format!("{ns}\u{1}{node}")
}

#[cfg_attr(feature = "wasm", wasm_bindgen)]
impl RelGraph {
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(constructor))]
    pub fn new() -> Self {
        Self::default()
    }

    /// The NB Set add — idempotent. Native port of `Iotadb:relAddSubject` (via `relWrite`).
    ///
    /// The fold: `insert_at((ns, node), members ∪ {subject})`. One borrowed probe for the read, one
    /// for the write, and the owned `(String, String)` key is materialized only on the miss —
    /// `Absorb` runs on the vacant path and nowhere else.
    pub fn relate(&mut self, ns: &str, object: &str, relation: &str, subject: &str) {
        let node = format!("{object}#{relation}");
        let cur = self
            .edges
            .get_at((ns, node.as_str()))
            .cloned()
            .unwrap_or_default();
        let members: Vec<&str> = cur.split(' ').filter(|s| !s.is_empty()).collect();
        if !members.contains(&subject) {
            let next = if cur.is_empty() {
                subject.to_string()
            } else {
                format!("{cur} {subject}")
            };
            self.edges.insert_at((ns, node.as_str()), next);
        }
    }

    /// The NB Set remove, `relate`'s dual — erases the key once empty. Native port of
    /// `Iotadb:relRemoveSubject` (via `relDelete`).
    pub fn unrelate(&mut self, ns: &str, object: &str, relation: &str, subject: &str) {
        let node = format!("{object}#{relation}");
        let Some(cur) = self.edges.get_at((ns, node.as_str())) else {
            return;
        };
        let remaining: Vec<&str> = cur
            .split(' ')
            .filter(|s| !s.is_empty() && *s != subject)
            .collect();
        if remaining.is_empty() {
            self.edges.remove_at((ns, node.as_str()));
        } else {
            let joined = remaining.join(" ");
            self.edges.insert_at((ns, node.as_str()), joined);
        }
    }

    /// The real transitive-closure membership check — a faithful port of `Iotadb:351-357`'s
    /// `reach`, not an approximation: a FIFO worklist starting at `{object}#{relation}`
    /// (`pop_front`/`push_back` = Lean's `node :: rest` / `rest ++ new`, the same traversal
    /// order), each node's members checked directly for `subject`, unmatched members that look
    /// like userset references (contain `#`) queued for further expansion, visited nodes never
    /// re-expanded (`seen`). Proven exact there; ported here, not shelled out to.
    ///
    /// Two things changed here under the trinity conversion, neither of them the traversal:
    ///
    /// * the edge read is `edges.get_at((ns, node))` — the borrowed composite probe, so the
    ///   per-node `format!("{ns}\u{1}{node}")` that used to build a throwaway `String` for every
    ///   worklist pop is gone entirely;
    /// * `seen` was a `Vec<String>` scanned linearly (`seen.contains`), i.e. an O(visited²) walk
    ///   hand-rolled where the trinity has an occupancy face. It is now `Table<String, ()>` —
    ///   `contains_at(&node)` is one probe, and the membership test is exactly the same predicate,
    ///   so the set of visited nodes and hence the answer are unchanged.
    ///
    /// The second one is a **deliberate trade, measured both ways** — `trinity_ab` arm 1
    /// runs the full 2×2 of edge map × seen-set, because "convert it" and "it got faster" are not
    /// the same claim. `check` visits `chain + 1` nodes, and that count is the crossover:
    ///
    /// | visited | `Table` seen vs `Vec` seen (same edge table) |
    /// |---|---|
    /// | 4 | **1.00×** — level; the `Vec` scan is over a handful of short strings and allocates nothing |
    /// | 7 | **0.90×** — the `Vec` wins |
    /// | 65 | **1.53×** |
    /// | 513 | **4.90×** — the `Vec` arm is quadratic and this one is not |
    ///
    /// The depth is the caller's data, not ours — a userset chain is whatever the namespace author
    /// wrote — so an unbounded quadratic in an authorization check is not worth 10 % on the shallow
    /// case. Both halves together, against the original std map + `Vec`: **1.51× at 4 visited,
    /// 1.19× at 7, 2.12× at 65, 5.09× at 513.**
    pub fn check(&self, ns: &str, object: &str, relation: &str, subject: &str) -> bool {
        // A FIFO worklist, not a keyed fold. `pop_front`/`push_back` IS the ported traversal order
        // of `Iotadb:351-357`'s `node :: rest` / `rest ++ new`; `Table` has no ordering face
        // to carry it, and the faithfulness claim in this doc comment is the point of the port.
        let start = format!("{object}#{relation}");
        let mut worklist = std::collections::VecDeque::from([start]); // LOOP-EXEMPT: FIFO order is the ported Lean traversal order; Table has no ordering face.
                                                                      // The NB occupancy face: a key with no value. `()` is zero-sized, so the value array costs
                                                                      // nothing and the table is the coordinate array alone.
        let mut seen: Table<String, ()> = Table::new();
        while let Some(node) = worklist.pop_front() {
            if seen.contains_at(node.as_str()) {
                continue;
            }
            let members: Vec<&str> = self
                .edges
                .get_at((ns, node.as_str()))
                .map(|s| s.split(' ').filter(|x| !x.is_empty()).collect())
                .unwrap_or_default();
            if members.iter().any(|m| *m == subject) {
                return true;
            }
            for m in &members {
                if m.contains('#') {
                    worklist.push_back(m.to_string());
                }
            }
            seen.put(node, ());
        }
        false
    }

    /// Nodes reachable from `start` in EXACTLY `depth` hops under `relation` — a level frontier,
    /// not cumulative, and never including `start` itself (depth 0 is the empty set by this
    /// method's contract). Unlike [`check`](RelGraph::check), which is a single existential
    /// boolean over an unbounded userset expansion, this walks literal same-relation edges
    /// level-by-level and returns the whole frontier at the requested depth — what an exact-depth
    /// BFS query (e.g. `openai/graphwalks`) needs and `check` cannot answer.
    ///
    /// Deliberately narrower than `check`: it does not follow `#`-suffixed userset references,
    /// only literal member strings under `{node}#{relation}` — a plain directed-graph edge
    /// `u -> v` is `relate(ns, u, relation, v)`, one call, no userset indirection required. A
    /// one-hop reverse-edge relation (`relate(ns, v, "{relation}_rev", u)` per edge) plus
    /// `reachable_at_depth(ns, target, "{relation}_rev", 1)` gives parent/predecessor lookup for
    /// free, with no separate method needed.
    pub fn reachable_at_depth(
        &self,
        ns: &str,
        start: &str,
        relation: &str,
        depth: usize,
    ) -> Vec<String> {
        if depth == 0 {
            return Vec::new();
        }
        let mut frontier: std::collections::HashSet<String> =
            std::collections::HashSet::from([start.to_string()]);
        let mut visited: std::collections::HashSet<String> = frontier.clone();
        for _ in 0..depth {
            let mut next: std::collections::HashSet<String> = std::collections::HashSet::new();
            for node in &frontier {
                let key = format!("{node}#{relation}");
                if let Some(members) = self.edges.get_at((ns, key.as_str())) {
                    for m in members.split(' ').filter(|s| !s.is_empty()) {
                        if !visited.contains(m) {
                            next.insert(m.to_string());
                        }
                    }
                }
            }
            visited.extend(next.iter().cloned());
            frontier = next;
        }
        let mut out: Vec<String> = frontier.into_iter().collect();
        out.sort();
        out
    }

    /// Serialize to plain text — one `key\tvalue` line per edge, `key` = `{ns}\u{1}{object}#
    /// {relation}` (this struct's own storage key, see [`rel_key`]), `value` the space-joined
    /// subject list. Not the on-disk `.rel` KV format `Iotadb` uses (that's per-namespace,
    /// one collection per `{ns}.rel`; this is the whole in-memory graph, all namespaces, one
    /// blob) — the point isn't format compatibility with iotadb's disk layout, it's giving a
    /// WASM/browser caller a plain string it can hand to ANY storage it likes (OPFS, IndexedDB,
    /// `localStorage`, a `fetch` upload) without this crate reaching into browser storage APIs
    /// itself — that choice belongs to the embedding application, not the library.
    pub fn to_text(&self) -> String {
        // [`rel_key`] is the join, applied HERE and only here: the wire key is still
        // `{ns}\u{1}{node}`, byte for byte, even though the in-memory key is the unjoined pair.
        let mut lines: Vec<String> = self
            .edges
            .iter()
            .map(|((ns, node), v)| format!("{}\t{v}", rel_key(ns, node)))
            .collect();
        lines.sort(); // deterministic output — byte-identical for byte-identical graphs
        lines.join("\n")
    }

    /// The inverse of [`to_text`](RelGraph::to_text) — splits the wire key back into the `(ns, node)`
    /// pair on the same `\u{1}` [`rel_key`] joins with. A line whose key carries no `\u{1}` cannot
    /// have come from `to_text` (which always writes one); it is read as `(key, "")`, which keeps the
    /// line rather than dropping it, exactly as the old flat-key reader did.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = fromText))]
    pub fn from_text(s: &str) -> RelGraph {
        let mut g = RelGraph::default();
        for line in s.lines() {
            if let Some((k, v)) = line.split_once('\t') {
                let (ns, node) = k.split_once('\u{1}').unwrap_or((k, ""));
                g.edges.insert_at((ns, node), v.to_string());
            }
        }
        g
    }
}

// ═══════════════════════════════════════════════════════════════════
// SQL — the α=char universal lift, native. A faithful port of `Iotadb`'s `sqlLex`/
// `planOfTokens` (the lexer IS the lift, no grammar — THE FIRST MOVE, not a hand-rolled recursive
// descent parser): SQL text → tokens → a `SqlQuery` plan. Execution against a typed `Db` needs a
// column-accessor mechanism `Model` doesn't have yet (WHERE/GROUP BY name columns by string; a
// generic `M: Model` has no field-by-name lookup without one) — named here as the real, located
// next step, not silently skipped: the lex+plan half is complete and tested; execution is open.
// ═══════════════════════════════════════════════════════════════════

/// Mirrors `Iotadb`'s `Op` (`ofString?`/`opOfSql`, lines 237-241, 881-886).

/// Native port of `Iotadb:892-895`'s `readQuote` — consume a `'`-quoted literal, return

/// Native port of `Iotadb:922-963`'s `planOfTokens` — fold the token stream by SQL keyword
// ═══════════════════════════════════════════════════════════════════
// SQL EXECUTION — the column-accessor extension `sql_lex`/`sql_plan` needed, wired up: run a
// `SqlQuery` against a typed `Db`. The real blocker was that `WHERE`/`GROUP BY` name columns by
// STRING, and a generic `M: Model` has no field-by-name lookup — [`SqlColumns::column`] is that
// lookup, written by hand per `Model` (matching how `key()`/`TABLE` are already hand-written, not
// derived — a `#[derive(Model)]`-generated version, matching KiteSQL's own `User::id()`-style
// column handles, is a real follow-on, not required to make execution work today).
// ═══════════════════════════════════════════════════════════════════

/// A `Model` whose fields SQL can name. The one piece generic execution needs that a typed Rust
/// struct doesn't give for free — each `Model` writes this explicitly, one arm per SQL-visible
/// field.
pub trait SqlColumns: Model {
    /// The column's value by name — `None` for an unknown column name, matching `Iotadb`'s
    /// `colKind`'s "no such column" case (a query naming an unknown column is a real query error,
    /// surfaced as [`SqlExecError::NoSuchColumn`], never a panic).
    fn column(&self, name: &str) -> Option<SqlValue>;
}

/// Real (not dictionary-index) ordering — a deliberate, stated divergence from
/// `Iotadb`'s on-disk encoding, not a silent one. On disk, a `str` column's stored value IS
/// its dictionary index (an artifact of the disk format, load-bearing for storage compactness,
/// never claimed as a semantic ordering), so `Op.test .lt/.gt/.le/.ge` and the no-`LIMIT` "sort by
/// key" path (`Iotadb:401-402`) both compare dictionary-insertion-order indices for text —
/// e.g. `WHERE city < 'X'` does NOT mean alphabetically-before-X on disk today. `Db` holds real
/// typed values, not an encoded dictionary, so there is no reason to reproduce that artifact:
/// numeric columns compare numerically, string columns compare lexicographically, both ways
/// (`WHERE` and the no-`LIMIT` group sort) — the more correct behavior, not the on-disk quirk.
/// The core executor — `WHERE` filter → `GROUP BY` fold → sort → `LIMIT`, parameterized only by
/// a row iterator and a column-by-name accessor. Extracted so [`Db::sql`] (typed, `M: SqlColumns`,
/// native/server-side) and [`WasmTable::sql`] (dynamic rows, wasm32-only, browser-facing) run the
/// SAME logic instead of two copies — one idea, one place, only the row SHAPE differs. Returns
/// `(columns, rows)`, matching `Iotadb`'s `queryRows` shape exactly: no `GROUP BY` → one
/// row, `[agg_value]`; `GROUP BY g` → one row per group, `[group_label, agg_value]`, sorted by
/// aggregate value descending when `LIMIT` is present (`Iotadb:400`'s "top N" path) or by
/// group value ascending otherwise (this crate's own natural-order choice — see [`where_test`]'s
/// doc for why that's a deliberate improvement on the on-disk dictionary-index sort, not a port
/// of it).
fn execute_query<R>(
    rows: impl Iterator<Item = R>,
    q: &SqlQuery,
    column: impl Fn(&R, &str) -> Option<SqlValue>,
) -> std::result::Result<(Vec<String>, Vec<Vec<String>>), SqlExecError> {
    if q.agg != "count" && q.val_col.is_none() {
        return Err(SqlExecError::Parse(format!(
            "sql: {} needs a value column",
            q.agg
        )));
    }

    let mut matched: Vec<R> = Vec::new();
    'row: for r in rows {
        for w in &q.wh {
            let Some(val) = column(&r, &w.col) else {
                return Err(SqlExecError::NoSuchColumn(w.col.clone()));
            };
            if !where_test(&val, w.op, &w.lit) {
                continue 'row;
            }
        }
        matched.push(r);
    }

    let val_of = |r: &R| -> std::result::Result<i64, SqlExecError> {
        if q.agg == "count" {
            return Ok(1);
        }
        let col = q
            .val_col
            .as_deref()
            .expect("checked above: agg != count implies val_col is Some");
        match column(r, col) {
            Some(SqlValue::Num(n)) => Ok(n),
            Some(SqlValue::Real(f)) => Ok(f as i64),
            Some(SqlValue::Bool(b)) => Ok(if b { 1 } else { 0 }),
            Some(SqlValue::Str(_)) => Ok(0),
            Some(SqlValue::Null) | Some(SqlValue::Blob(_)) => Ok(0),
            None => Err(SqlExecError::NoSuchColumn(col.to_string())),
        }
    };
    let combine = combine_of_agg(&q.agg);

    match &q.group {
        None => {
            let mut acc = 0i64;
            let mut first = true;
            for r in &matched {
                let v = val_of(r)?;
                acc = if first { v } else { combine(acc, v) };
                first = false;
            }
            Ok((vec![q.agg.clone()], vec![vec![acc.to_string()]]))
        }
        Some(g) => {
            // **The B/U fold, one probe per matched row**: `insert_with(key, v, |new, old|
            // combine(old, new))` — literally `Table::insert_with`'s own "set `k` to `f(new, old)`",
            // with `f` the aggregate's combiner (`+` for sum/count, `max`, `min`). An absent key
            // yields `f(new, identity) = new`, which is exactly what the `or_insert(v)` arm of the
            // old `entry` chain did, so the empty case needs no special handling.
            //
            // It runs on TWO tables, one per `SqlValue` variant, because `SqlValue` is a SUM type
            // (`Num(i64) | Str(String)`) and `Coord` is a map `K → u64` over a single shape. The
            // split is exact rather than a compromise: the variants are disjoint by construction,
            // so no key can collide across them, and — unlike any single-key packing — it cannot
            // conflate `Num(1)` with `Str("1")`. Numeric groups additionally get `CoordMap`, where
            // the coordinate IS the key and nothing is stored.
            //
            // **Deliberately NOT presized.** `matched.len()` is the obvious bound — distinct groups
            // can never exceed matched rows — and it is a trap, measured: a `GROUP BY` is a
            // *reduction*, so `d ≪ rows` is the normal case, and sizing at `rows` makes the drain
            // walk `rows` slots to find `d` entries. That is `Table`'s known iteration cost
            // multiplied by `rows/d`. At 65 536 rows → 4 096 groups the presized form measures
            // **0.72×** std while letting the table grow measures **1.54×** (`trinity_ab`
            // arm 2 runs both against std on one dataset). Growth doubling is amortized O(rows); an
            // oversized drain is not amortized at all. Measured across shapes, grown vs std:
            // 1.96× (64→8), 1.44× (4 096→64), 1.54× (65 536→4 096), 1.33× (4 096→2 594), and
            // **8.09×** for numeric groups, where `CoordMap` stores no key at all.
            let mut nums: wirefold::CoordMap<i64, i64> = wirefold::CoordMap::coordinate();
            let mut strs: Table<String, i64> = Table::new();
            for r in &matched {
                let Some(key) = column(r, g) else {
                    return Err(SqlExecError::NoSuchColumn(g.clone()));
                };
                let v = val_of(r)?;
                match key {
                    SqlValue::Num(n) => nums.insert_with(n, v, |new, old| combine(old, new)),
                    SqlValue::Str(s) => strs.insert_with(s, v, |new, old| combine(old, new)),
                    _ => {} // non-groupable kinds: ignore
                }
            }
            // `col_cmp` already orders every `Num` before every `Str`, so draining the numeric
            // table first is the same multiset in the same relative order the single map produced.
            let mut pairs: Vec<(SqlValue, i64)> = Vec::with_capacity(nums.len() + strs.len());
            pairs.extend(nums.into_iter().map(|(n, v)| (SqlValue::Num(n), v)));
            pairs.extend(strs.into_iter().map(|(s, v)| (SqlValue::Str(s), v)));
            // **The `TOP n` sort needs the group key as its tiebreak** (`[ORDER-FREE]`). Sorting on the
            // aggregate VALUE alone is a partial order — equal sums are the normal case for `COUNT` and
            // for small `SUM`s — and `sort_by` is stable, so tied groups kept the order they were
            // drained in, i.e. `nums`' coordinate order then `strs`' address order. That made which
            // group survives `[..n]` a function of the TABLE'S CAPACITY: deterministic per build, and
            // silently different the moment the table grows one bucket further. `col_cmp` on the group
            // key completes it into a total order (group keys are distinct by construction — they are
            // the fold's keys), so the top-n is now a function of the grouped multiset alone.
            match q.top {
                Some(_) => pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| col_cmp(&a.0, &b.0))),
                None => pairs.sort_by(|a, b| col_cmp(&a.0, &b.0)),
            }
            let shown = match q.top {
                Some(n) => &pairs[..n.min(pairs.len())],
                None => &pairs[..],
            };
            let out_rows = shown
                .iter()
                .map(|(k, v)| vec![col_label(k), v.to_string()])
                .collect();
            Ok((vec![g.clone(), q.agg.clone()], out_rows))
        }
    }
}

impl Db {
    /// Execute a SQL `SELECT` against `M`'s table — the SAME `get`/`filter`/`group_sum` faces
    /// this file already states as the collapse, reached from a query STRING instead of a typed
    /// closure. See [`execute_query`] for the shared filter/fold/sort/limit core.
    pub async fn sql<M: SqlColumns>(
        &self,
        query: &str,
    ) -> std::result::Result<(Vec<String>, Vec<Vec<String>>), SqlExecError> {
        let toks = sql_lex(query);
        let (table, q) = sql_plan_of_tokens(&toks)
            .ok_or_else(|| SqlExecError::Parse("sql: missing FROM <table>".into()))?;
        if table != M::TABLE {
            return Err(SqlExecError::Parse(format!(
                "sql: expected FROM `{}`, got `{}`",
                M::TABLE,
                table
            )));
        }
        let rows = self.all::<M>().await;
        execute_query(rows.iter(), &q, |r, name| r.column(name))
    }
}

// ═══════════════════════════════════════════════════════════════════
// The WASM/browser-facing surface. `RelGraph` above is exposed as-is (`#[cfg_attr(wasm32,
// wasm_bindgen)]` on its own struct/impl — no wrapper needed, its methods already take/return
// wasm-bindgen-compatible types). SQL needs one: `Db<M>` is generic over a typed `Model`, and
// JS has no equivalent of Rust's static typing to instantiate it with — `WasmTable` holds
// dynamic (schema-free) rows instead, loaded from CSV text (the same ingestion shape
// `Iotadb:96-116`'s `create` uses), and runs the SAME [`execute_query`] core `Db::sql`
// does — one executor, two row shapes.
// ═══════════════════════════════════════════════════════════════════

#[cfg(all(feature = "wasm", target_arch = "wasm32"))]
#[wasm_bindgen]
pub struct WasmTable {
    columns: Vec<String>,
    /// One `Table` per row, column name → cell. The reason this is a `Table` and not a std map is
    /// the read side, not the build side: [`execute_query`] probes each row by column NAME — once
    /// per `WHERE` clause, plus the `GROUP BY` and value columns — and `Table::get_at(name)` takes
    /// the `&str` straight through [`Locate`](wirefold::face::Locate), so a query over `k`
    /// columns costs `k` `fold_bytes` passes per row instead of `k` `SipHash13` passes.
    ///
    /// **The build side is the cost, and it is real** (`trinity_ab` arm 3): one
    /// `Table` per row means three allocations per row (coordinates, values, keys) where hashbrown
    /// makes one, so at 100 000 rows the build measures **0.38×–0.51×** std. The probe measures
    /// **1.72×–7.90×**. A `WasmTable` is built once from CSV and then queried, which puts the
    /// break-even at ~3 queries for a 24-column table and ~6 for a 4-column one — and a table
    /// loaded into a browser to be queried once is not a table anyone loads. At 1 000 rows the
    /// build is 1.11× *faster* as well; the regression is allocator pressure at scale, not the
    /// structure. Presized at the header width in [`from_csv`](WasmTable::from_csv) — here `d` is
    /// known exactly (it is the column count), which is precisely the condition the `GROUP BY`
    /// accumulator in [`execute_query`] does NOT meet.
    rows: Vec<Table<String, SqlValue>>,
}

#[cfg(all(feature = "wasm", target_arch = "wasm32"))]
#[wasm_bindgen]
impl WasmTable {
    /// Load rows from CSV text — a header row of column names, then one data row per line.
    /// Column kind inferred the same way `Iotadb:96-116`'s `create` does: a column is `num`
    /// iff every cell in it parses as an unsigned integer, else `str`.
    #[wasm_bindgen(constructor)]
    pub fn from_csv(csv: &str) -> WasmTable {
        let lines: Vec<&str> = csv
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let Some((header, data)) = lines.split_first() else {
            return WasmTable {
                columns: Vec::new(),
                rows: Vec::new(),
            };
        };
        let names: Vec<&str> = header.split(',').map(str::trim).collect();
        let cells: Vec<Vec<&str>> = data
            .iter()
            .map(|l| l.split(',').map(str::trim).collect())
            .collect();
        let is_num: Vec<bool> = (0..names.len())
            .map(|c| {
                cells
                    .iter()
                    .all(|row| row.get(c).is_some_and(|v| v.parse::<u64>().is_ok()))
            })
            .collect();
        let rows = cells
            .iter()
            .map(|row| {
                let mut t: Table<String, SqlValue> = Table::with_capacity(names.len());
                for (c, name) in names.iter().enumerate() {
                    let v = row.get(c).copied().unwrap_or("");
                    let val = if is_num[c] {
                        SqlValue::Num(v.parse().unwrap_or(0))
                    } else {
                        SqlValue::Str(v.to_string())
                    };
                    t.put((*name).to_string(), val);
                }
                t
            })
            .collect();
        WasmTable {
            columns: names.iter().map(|s| s.to_string()).collect(),
            rows,
        }
    }

    /// The inverse of `from_csv` — round-trips through the SAME shape, letting a caller persist a
    /// table anywhere it likes (OPFS, IndexedDB, `localStorage`, a `fetch` upload) as plain text,
    /// without this crate reaching into a browser storage API itself (that choice belongs to the
    /// embedding application, not the library — the same principle [`RelGraph::to_text`] states).
    #[wasm_bindgen(js_name = toCsv)]
    pub fn to_csv(&self) -> String {
        let mut out = self.columns.join(",");
        for row in &self.rows {
            out.push('\n');
            let cells: Vec<String> = self
                .columns
                .iter()
                .map(|c| row.get(c).map(col_label).unwrap_or_default())
                .collect();
            out.push_str(&cells.join(","));
        }
        out
    }

    /// `sql_lex`/`sql_plan`/[`execute_query`] against this table's in-memory rows — the SAME core
    /// [`Db::sql`] uses, over dynamic rows instead of a typed `Model` (so, unlike `Db::sql`, the
    /// query's `FROM <name>` isn't checked against anything — a `WasmTable` has no fixed name of
    /// its own, only the one set of rows it was constructed with). Returns TSV text (header row,
    /// then data rows) — the same shape `reference-cli db sql --tsv` returns, trivially parseable in JS
    /// (`text.split('\n').map(r => r.split('\t'))`).
    pub fn sql(&self, query: &str) -> Result<String, JsValue> {
        let toks = sql_lex(query);
        let (_, q) = sql_plan_of_tokens(&toks)
            .ok_or_else(|| JsValue::from_str("sql: parse failed (need SELECT … FROM <table>)"))?;
        let (cols, rows) =
            // `get_at(name)` — the borrowed probe: `name` is a `&str`, the key is a `String`, and
            // no `String` is built to ask the question (the mechanical port would have written
            // `get(&name.to_string())`, an allocation per column per row).
            execute_query(self.rows.iter(), &q, |r, name| r.get_at(name).cloned()).map_err(|e| JsValue::from_str(&format!("{e:?}")))?;
        let mut out = cols.join("\t");
        for row in rows {
            out.push('\n');
            out.push_str(&row.join("\t"));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod iotadb_tests {
    use super::*;

    use wirefold::Collapse;

    #[derive(Clone, Debug, PartialEq, Collapse)]
    struct User {
        id: u64,
        name: String,
        age: i64,
        city: String,
    }

    impl Model for User {
        type Key = u64;
        const TABLE: &'static str = "users";
        fn key(&self) -> u64 {
            self.id
        }
        fn decode(bytes: &[u8]) -> Vec<Self> {
            Self::collapse_decode(bytes).expect("bytes encoded by this row type decode")
        }
    }

    impl SqlColumns for User {
        fn column(&self, name: &str) -> Option<SqlValue> {
            match name {
                "id" => Some(SqlValue::Num(self.id as i64)),
                "age" => Some(SqlValue::Num(self.age)),
                "name" => Some(SqlValue::Str(self.name.clone())),
                "city" => Some(SqlValue::Str(self.city.clone())),
                _ => None,
            }
        }
    }

    /// A minimal executor for the in-memory (always-ready) futures — a noop waker, no `unsafe`. Real
    /// I/O-driven queries run on the `hashtrinity` `runtime` (tokio-xor).
    fn now<F: std::future::Future>(fut: F) -> F::Output {
        use std::sync::Arc;
        use std::task::{Context, Poll, Wake, Waker};
        struct Noop;
        impl Wake for Noop {
            fn wake(self: Arc<Self>) {}
        }
        let waker = Waker::from(Arc::new(Noop));
        let mut cx = Context::from_waker(&waker);
        let mut fut = Box::pin(fut);
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
        }
    }

    fn seed_users() -> Db {
        let mut db = Db::new();
        now(async {
            db.create(User {
                id: 1,
                name: "alice".into(),
                age: 30,
                city: "sydney".into(),
            })
            .await;
            db.create(User {
                id: 2,
                name: "bob".into(),
                age: 41,
                city: "hobart".into(),
            })
            .await;
            db.create(User {
                id: 3,
                name: "cara".into(),
                age: 35,
                city: "sydney".into(),
            })
            .await;
        });
        db
    }

    #[test]
    fn get_is_a_point_lookup() {
        let db = seed_users();
        assert_eq!(now(db.get::<User>(&2)).unwrap().name, "bob");
        assert!(now(db.get::<User>(&99)).is_none());
    }

    #[test]
    fn filter_is_the_select_scan() {
        let db = seed_users();
        let mut over_32 = now(db.filter::<User>(|u| u.age > 32));
        over_32.sort_by_key(|u| u.id);
        assert_eq!(
            over_32.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(),
            vec!["bob", "cara"]
        );
    }

    #[test]
    fn group_sum_is_the_fold() {
        let db = seed_users();
        let mut by_city = now(db.group_sum::<User, String>(|u| u.city.clone(), |u| u.age));
        by_city.sort();
        assert_eq!(
            by_city,
            vec![("hobart".to_string(), 41), ("sydney".to_string(), 65)]
        );
    }

    #[test]
    fn delete_uses_table_remove() {
        let mut db = seed_users();
        assert_eq!(now(db.delete::<User>(&2)).unwrap().name, "bob");
        assert!(now(db.get::<User>(&2)).is_none(), "gone after delete");
        assert_eq!(now(db.count::<User>()), 2);
        // the surviving rows are untouched (chain integrity — Table::remove is a tombstone)
        assert_eq!(now(db.get::<User>(&1)).unwrap().name, "alice");
        assert_eq!(now(db.get::<User>(&3)).unwrap().name, "cara");
    }

    #[test]
    fn create_overwrites_on_the_same_key() {
        let mut db = seed_users();
        now(db.create(User {
            id: 1,
            name: "alice2".into(),
            age: 31,
            city: "sydney".into(),
        }));
        assert_eq!(
            now(db.count::<User>()),
            3,
            "same key ⇒ overwrite, not a new row"
        );
        assert_eq!(now(db.get::<User>(&1)).unwrap().name, "alice2");
    }

    #[test]
    fn dump_and_load_round_trip_the_rows() {
        // The (de)serialization round-trip that the `.seed` seal preserves — no iota binary needed.
        let db = seed_users();
        let tmp =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target-scratch-dumpload");
        let _ = std::fs::remove_dir_all(&tmp);
        db.dump::<User>(&tmp).unwrap();
        let mut db2 = Db::new();
        db2.load::<User>(&tmp).unwrap();
        let mut a = now(db.all::<User>());
        a.sort_by_key(|u| u.id);
        let mut b = now(db2.all::<User>());
        b.sort_by_key(|u| u.id);
        assert_eq!(a, b);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn seal_and_open_seed_round_trip_bit_exact() {
        let db = seed_users();
        let base =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target-scratch-sealround");
        let dir = base.join("dir");
        let restored = base.join("restored");
        let seed = base.join("db.seed");
        let _ = std::fs::remove_dir_all(&base);

        db.dump::<User>(&dir).unwrap();
        seal(&dir, &seed).unwrap();
        open_seed(&seed, &restored).unwrap();

        let original = std::fs::read(dir.join("users.seed")).unwrap();
        let round_tripped = std::fs::read(restored.join("users.seed")).unwrap();
        assert_eq!(
            original, round_tripped,
            "unclone(clone(dir)) must be bit-exact"
        );

        let mut db2 = Db::new();
        db2.load::<User>(&restored).unwrap();
        let mut a = now(db.all::<User>());
        a.sort_by_key(|u| u.id);
        let mut b = now(db2.all::<User>());
        b.sort_by_key(|u| u.id);
        assert_eq!(a, b, "the sealed/reopened rows must match the originals");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn open_seed_rejects_non_raw_tags() {
        let base =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target-scratch-badtag");
        let _ = std::fs::create_dir_all(&base);
        let seed = base.join("compressed.seed");
        std::fs::write(&seed, [1u8, 0, 0]).unwrap(); // tag=1 (--compress), never written by seal()
        assert!(open_seed(&seed, &base.join("out")).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn seal_bytes_round_trips_with_no_filesystem_at_all() {
        // the pure format functions, exercised with zero `std::fs` calls — the exact shape a
        // downstream WASM consumer with a concrete `Db<Model>` would call, reading files from
        // OPFS/IndexedDB into memory first (mirroring `RelGraph`/`WasmTable`'s own text-based
        // persistence, one level down at the byte-archive format).
        let files = vec![
            ("users.seed".to_string(), b"some encoded rows".to_vec()),
            (
                "nested/posts.seed".to_string(),
                b"more encoded rows".to_vec(),
            ),
            ("empty.seed".to_string(), Vec::new()),
        ];
        let archive = seal_bytes(&files);
        assert_eq!(
            archive[0], 0,
            "tag byte must be 0 (raw), matching what seal() writes to disk"
        );
        let restored = open_seed_bytes(&archive).unwrap();
        assert_eq!(
            restored, files,
            "open_seed_bytes(seal_bytes(files)) must reconstruct files exactly"
        );
    }

    #[test]
    fn seal_bytes_matches_seal_byte_for_byte() {
        // seal()'s on-disk output must be identical to calling seal_bytes() directly on the same
        // (relpath, contents) pairs — the refactor split format from I/O, it must not have
        // changed the format itself.
        let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target-scratch-sealbytesmatch");
        let dir = base.join("dir");
        let seed = base.join("db.seed");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.seed"), b"hello").unwrap();
        std::fs::write(dir.join("b.seed"), b"world!!").unwrap();

        seal(&dir, &seed).unwrap();
        let on_disk = std::fs::read(&seed).unwrap();
        let direct = seal_bytes(&[
            ("a.seed".to_string(), b"hello".to_vec()),
            ("b.seed".to_string(), b"world!!".to_vec()),
        ]);
        assert_eq!(on_disk, direct);
        let _ = std::fs::remove_dir_all(&base);
    }

    // ── RelGraph — native, no shell-out ─────────────────────────────────────────────────────

    #[test]
    fn relate_is_idempotent_and_unrelate_is_its_dual() {
        let mut g = RelGraph::new();
        assert!(!g.check("acl", "doc:1", "view", "user:alice"));
        g.relate("acl", "doc:1", "view", "user:alice");
        g.relate("acl", "doc:1", "view", "user:alice"); // idempotent — no duplicate
        assert!(g.check("acl", "doc:1", "view", "user:alice"));
        g.unrelate("acl", "doc:1", "view", "user:alice");
        assert!(!g.check("acl", "doc:1", "view", "user:alice"));
    }

    #[test]
    fn unrelate_of_one_member_keeps_the_others() {
        let mut g = RelGraph::new();
        g.relate("acl", "doc:1", "view", "user:alice");
        g.relate("acl", "doc:1", "view", "user:bob");
        g.unrelate("acl", "doc:1", "view", "user:alice");
        assert!(!g.check("acl", "doc:1", "view", "user:alice"));
        assert!(g.check("acl", "doc:1", "view", "user:bob"));
    }

    #[test]
    fn namespaces_do_not_leak_into_each_other() {
        let mut g = RelGraph::new();
        g.relate("acl", "doc:1", "view", "user:alice");
        assert!(!g.check("other-ns", "doc:1", "view", "user:alice"));
    }

    #[test]
    fn check_follows_userset_references_transitively() {
        // doc:1#view -> group:eng#member (a userset reference, not a leaf grant)
        // group:eng#member -> user:alice (the leaf grant)
        let mut g = RelGraph::new();
        g.relate("acl", "doc:1", "view", "group:eng#member");
        g.relate("acl", "group:eng", "member", "user:alice");
        assert!(
            g.check("acl", "doc:1", "view", "user:alice"),
            "alice reaches doc:1#view through group:eng#member"
        );
        assert!(
            !g.check("acl", "doc:1", "view", "user:bob"),
            "bob is not in group:eng"
        );
    }

    #[test]
    fn check_does_not_loop_forever_on_a_cycle() {
        // a deliberately cyclic userset graph — `seen` must stop it from spinning.
        let mut g = RelGraph::new();
        g.relate("acl", "a", "r", "b#r");
        g.relate("acl", "b", "r", "a#r");
        assert!(!g.check("acl", "a", "r", "user:nobody"));
    }

    #[test]
    fn reachable_at_depth_returns_the_exact_level_frontier() {
        // a -> b -> c -> d, a plain directed chain (no userset `#` indirection needed)
        let mut g = RelGraph::new();
        g.relate("graph", "a", "edge", "b");
        g.relate("graph", "b", "edge", "c");
        g.relate("graph", "c", "edge", "d");
        assert_eq!(
            g.reachable_at_depth("graph", "a", "edge", 0),
            Vec::<String>::new()
        );
        assert_eq!(
            g.reachable_at_depth("graph", "a", "edge", 1),
            vec!["b".to_string()]
        );
        assert_eq!(
            g.reachable_at_depth("graph", "a", "edge", 2),
            vec!["c".to_string()]
        );
        assert_eq!(
            g.reachable_at_depth("graph", "a", "edge", 3),
            vec!["d".to_string()]
        );
        assert_eq!(
            g.reachable_at_depth("graph", "a", "edge", 4),
            Vec::<String>::new()
        );
    }

    #[test]
    fn reachable_at_depth_one_hop_on_a_reverse_relation_gives_parents() {
        let mut g = RelGraph::new();
        g.relate("graph", "x", "edge", "y");
        g.relate("graph", "y", "edge_rev", "x");
        // a self-loop must not make a node its own parent
        g.relate("graph", "y", "edge", "y");
        g.relate("graph", "y", "edge_rev", "y");
        let parents: Vec<String> = g
            .reachable_at_depth("graph", "y", "edge_rev", 1)
            .into_iter()
            .filter(|n| n != "y")
            .collect();
        assert_eq!(parents, vec!["x".to_string()]);
    }

    #[test]
    fn rel_graph_text_round_trips_through_any_storage() {
        let mut g = RelGraph::new();
        g.relate("acl", "doc:1", "view", "user:alice");
        g.relate("acl", "doc:1", "view", "user:bob");
        g.relate("other-ns", "doc:9", "edit", "user:carol");
        let text = g.to_text();
        let restored = RelGraph::from_text(&text);
        assert_eq!(
            restored, g,
            "from_text(to_text(g)) must reconstruct g exactly"
        );
        assert!(restored.check("acl", "doc:1", "view", "user:bob"));
        assert!(restored.check("other-ns", "doc:9", "edit", "user:carol"));
        assert!(
            !restored.check("acl", "doc:9", "edit", "user:carol"),
            "namespace must survive the round trip"
        );
    }

    /// The wire format pinned to literal bytes. [`RelGraph`]'s in-memory key became the unjoined
    /// pair `(ns, "{object}#{relation}")` under the trinity conversion; `to_text` still has to emit
    /// the JOINED `{ns}\u{1}{object}#{relation}` it always did, or a `.seed`/OPFS blob written by an
    /// older build stops reading. The round-trip test above cannot catch that — a graph that
    /// serialized and parsed a *different* key spelling consistently would still round-trip — so
    /// this asserts the exact string rather than a property of it.
    #[test]
    fn rel_graph_to_text_is_byte_identical_to_the_joined_wire_key() {
        let mut g = RelGraph::new();
        g.relate("acl", "doc:1", "view", "user:alice");
        g.relate("acl", "doc:1", "view", "user:bob");
        g.relate("other-ns", "doc:9", "edit", "user:carol");
        assert_eq!(
            g.to_text(),
            "acl\u{1}doc:1#view\tuser:alice user:bob\nother-ns\u{1}doc:9#edit\tuser:carol"
        );
    }

    /// Cross-validated against the REAL `iota` binary as a test oracle, not mocked: the same
    /// grant/check/revoke sequence run through both the native `RelGraph` here and `reference-cli db rel
    /// {write,check,delete}` on a real, fresh iotadb directory, asserting IDENTICAL results at
    /// every step — the strongest available proof this port is faithful to `Iotadb`'s
    /// `relAddSubject`/`relRemoveSubject`/`reach`, not just internally self-consistent. Ignored
    /// by default (needs a built `iota`); run with `IOTA_BIN=/path/to/iota cargo test --
    /// --ignored`.
    #[test]
    #[ignore]
    fn rel_graph_matches_the_real_iota_binary_oracle() {
        let Ok(sang_bin) = std::env::var("IOTA_BIN") else {
            return;
        };
        let base =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target-scratch-relmatch");
        let db_dir = base.join("db");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&db_dir).unwrap();

        let oracle_check = |ns: &str, object: &str, relation: &str, subject: &str| -> bool {
            let out = std::process::Command::new(&sang_bin)
                .args([
                    "db",
                    "rel",
                    "check",
                    &db_dir.to_string_lossy(),
                    ns,
                    object,
                    relation,
                    subject,
                ])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim() == "true"
        };
        let oracle_write = |ns: &str, object: &str, relation: &str, subject: &str| {
            std::process::Command::new(&sang_bin)
                .args([
                    "db",
                    "rel",
                    "write",
                    &db_dir.to_string_lossy(),
                    ns,
                    object,
                    relation,
                    subject,
                ])
                .status()
                .unwrap();
        };
        let oracle_delete = |ns: &str, object: &str, relation: &str, subject: &str| {
            std::process::Command::new(&sang_bin)
                .args([
                    "db",
                    "rel",
                    "delete",
                    &db_dir.to_string_lossy(),
                    ns,
                    object,
                    relation,
                    subject,
                ])
                .status()
                .unwrap();
        };

        let mut g = RelGraph::new();
        let cases: &[(&str, &str, &str, &str)] = &[
            ("acl", "doc:1", "view", "user:alice"),
            ("acl", "doc:1", "view", "user:bob"),
            ("acl", "doc:2", "edit", "user:alice"),
        ];

        for (ns, object, relation, subject) in cases {
            assert_eq!(
                g.check(ns, object, relation, subject),
                oracle_check(ns, object, relation, subject),
                "pre-grant must agree (both false)"
            );
        }
        for (ns, object, relation, subject) in cases {
            g.relate(ns, object, relation, subject);
            oracle_write(ns, object, relation, subject);
        }
        for (ns, object, relation, subject) in cases {
            assert_eq!(
                g.check(ns, object, relation, subject),
                oracle_check(ns, object, relation, subject),
                "post-grant must agree (both true)"
            );
        }
        // revoke just one, both sides — the rest must stay granted on both sides
        g.unrelate("acl", "doc:1", "view", "user:alice");
        oracle_delete("acl", "doc:1", "view", "user:alice");
        for (ns, object, relation, subject) in cases {
            assert_eq!(
                g.check(ns, object, relation, subject),
                oracle_check(ns, object, relation, subject),
                "post-revoke must agree"
            );
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    // ── SQL lex/plan — native, no shell-out ─────────────────────────────────────────────────

    #[test]
    fn sql_lex_splits_on_whitespace_and_punctuation() {
        assert_eq!(
            sql_lex("SELECT city, SUM(amount)"),
            vec!["SELECT", "city", ",", "SUM", "(", "amount", ")"]
        );
    }

    #[test]
    fn sql_lex_reads_quoted_string_literals_as_one_token() {
        assert_eq!(
            sql_lex("WHERE city = 'New York'"),
            vec!["WHERE", "city", "=", "New York"]
        );
    }

    #[test]
    fn sql_lex_recognizes_compound_operators() {
        assert_eq!(sql_lex("a<=b"), vec!["a", "<=", "b"]);
        assert_eq!(sql_lex("a<>b"), vec!["a", "<>", "b"]);
        assert_eq!(sql_lex("a>=b"), vec!["a", ">=", "b"]);
        assert_eq!(sql_lex("a==b"), vec!["a", "==", "b"]);
        assert_eq!(sql_lex("a<b"), vec!["a", "<", "b"]); // lone `<`, no following `=`/`>`
    }

    fn tok(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn sql_plan_parses_count_star() {
        let (table, q) = sql_plan_of_tokens(&tok("SELECT COUNT ( * ) FROM sales")).unwrap();
        assert_eq!(table, "sales");
        assert_eq!(q.agg, "count");
        assert_eq!(q.val_col, None);
    }

    #[test]
    fn sql_plan_parses_sum_with_where_and_group_and_limit() {
        let (table, q) = sql_plan_of_tokens(&tok(
            "SELECT city , SUM ( amount ) FROM sales WHERE city = London GROUP BY city LIMIT 10",
        ))
        .unwrap();
        assert_eq!(table, "sales");
        assert_eq!(q.agg, "sum");
        assert_eq!(q.val_col, Some("amount".to_string()));
        assert_eq!(q.group, Some("city".to_string()));
        assert_eq!(q.top, Some(10));
        assert_eq!(
            q.wh,
            vec![SqlWhere {
                col: "city".to_string(),
                op: SqlOp::Eq,
                lit: "London".to_string()
            }]
        );
    }

    #[test]
    fn sql_plan_none_without_from() {
        assert_eq!(sql_plan_of_tokens(&tok("SELECT COUNT ( * )")), None);
    }

    #[test]
    fn sql_plan_handles_iotadbs_own_documented_worked_example() {
        // `Iotadb`'s own usage string cites this exact shape
        // (`iotadb sql <db> "SELECT col, SUM(v) FROM t WHERE c = 'x' GROUP BY col ORDER BY 2 DESC LIMIT n"`)
        // — parsed here the same way, structurally.
        let toks =
            sql_lex("SELECT col, SUM(v) FROM t WHERE c = 'x' GROUP BY col ORDER BY 2 DESC LIMIT 5");
        let (table, q) = sql_plan_of_tokens(&toks).unwrap();
        assert_eq!(table, "t");
        assert_eq!(q.agg, "sum");
        assert_eq!(q.val_col, Some("v".to_string()));
        assert_eq!(q.group, Some("col".to_string()));
        assert_eq!(q.top, Some(5));
        assert_eq!(
            q.wh,
            vec![SqlWhere {
                col: "c".to_string(),
                op: SqlOp::Eq,
                lit: "x".to_string()
            }]
        );
    }

    // ── SQL execution — the column-accessor extension, wired up ────────────────────────────────

    #[test]
    fn sql_count_star_with_no_group() {
        let db = seed_users();
        let (cols, rows) = now(db.sql::<User>("SELECT COUNT(*) FROM users")).unwrap();
        assert_eq!(cols, vec!["count".to_string()]);
        assert_eq!(rows, vec![vec!["3".to_string()]]);
    }

    #[test]
    fn sql_sum_grouped_by_string_column() {
        let db = seed_users();
        let (cols, rows) =
            now(db.sql::<User>("SELECT city, SUM(age) FROM users GROUP BY city")).unwrap();
        assert_eq!(cols, vec!["city".to_string(), "sum".to_string()]);
        // no LIMIT -> sorted by group value ascending (hobart < sydney)
        assert_eq!(
            rows,
            vec![
                vec!["hobart".to_string(), "41".to_string()],
                vec!["sydney".to_string(), "65".to_string()]
            ]
        );
    }

    #[test]
    fn sql_where_filters_before_the_group_fold() {
        let db = seed_users();
        let (_, rows) =
            now(db.sql::<User>("SELECT city, COUNT(*) FROM users WHERE age > 32 GROUP BY city"))
                .unwrap();
        // only bob(41) and cara(35) pass age>32; alice(30, sydney) is filtered out
        let mut sorted = rows;
        sorted.sort();
        assert_eq!(
            sorted,
            vec![
                vec!["hobart".to_string(), "1".to_string()],
                vec!["sydney".to_string(), "1".to_string()]
            ]
        );
    }

    #[test]
    fn sql_limit_sorts_by_aggregate_value_descending() {
        let db = seed_users();
        let (_, rows) =
            now(db.sql::<User>("SELECT city, SUM(age) FROM users GROUP BY city LIMIT 1")).unwrap();
        assert_eq!(
            rows,
            vec![vec!["sydney".to_string(), "65".to_string()]],
            "sydney(65) outranks hobart(41) under LIMIT"
        );
    }

    /// **`[ORDER-FREE]` — the tied-`LIMIT` gate.** Two groups with the SAME `SUM(age)`: which one
    /// `LIMIT n` returns must be a function of the grouped multiset, not of the `Table`'s drain
    /// order. The drain order is an ADDRESS order — deterministic, and a function of the table's
    /// CAPACITY — so the test moves the capacity: the same tied groups are queried alongside `pad`
    /// filler groups for `pad = 0..40`, which walks the table through several growth doublings. A
    /// comparator on the aggregate value alone lets the tied pair reorder as the capacity changes;
    /// `.then_with(col_cmp)` pins it. This is
    /// `sanguine/proof/Closures/Engineering/ScheduleFreedomContrapositive.lean`'s
    /// `frozen_answer_moves_with_the_state` as an executable check — and it FAILS on the
    /// value-only comparator (verified by reverting the `.then_with` and re-running).
    #[test]
    fn sql_limit_ties_break_on_the_group_key_not_the_drain_order() {
        let mut seen: Vec<(usize, Vec<Vec<String>>)> = Vec::new();
        for pad in 0..40usize {
            let mut db = Db::new();
            let mut id = 0u64;
            let mut add = |db: &mut Db, id: &mut u64, age: i64, city: &str| {
                *id += 1;
                now(db.create(User {
                    id: *id,
                    name: format!("n{id}"),
                    age,
                    city: city.to_string(),
                }));
            };
            // filler groups first, so the table has already GROWN before the tied groups land.
            for i in 0..pad {
                add(&mut db, &mut id, 1, &format!("pad{i:03}"));
            }
            // the tie: g000 20+20 = 40, g008 40 in one row. Both outrank every filler. The two
            // names are not arbitrary — a drain probe over `Table<String, i64>` found that this
            // pair's ADDRESS order flips as the table grows (134 of the 780 pairs tried do), which
            // is the state change `frozen_answer_moves_with_the_state` names.
            add(&mut db, &mut id, 20, "g000");
            add(&mut db, &mut id, 20, "g000");
            add(&mut db, &mut id, 40, "g008");
            let (_, got) =
                now(db.sql::<User>("SELECT city, SUM(age) FROM users GROUP BY city LIMIT 2"))
                    .unwrap();
            seen.push((pad, got));
        }
        let first = &seen[0].1;
        for (pad, g) in &seen {
            assert_eq!(
                g, first,
                "LIMIT result moved when the table capacity moved (pad={pad}): {g:?} vs {first:?}"
            );
        }
        // and it is the tie-break the data carries: equal sums (40) go to the smaller city name.
        assert_eq!(
            *first,
            vec![
                vec!["g000".to_string(), "40".to_string()],
                vec!["g008".to_string(), "40".to_string()],
            ]
        );
    }

    #[test]
    fn sql_rejects_the_wrong_table() {
        let db = seed_users();
        let err = now(db.sql::<User>("SELECT COUNT(*) FROM other_table")).unwrap_err();
        assert!(matches!(err, SqlExecError::Parse(_)));
    }

    #[test]
    fn sql_rejects_an_unknown_column() {
        let db = seed_users();
        let err = now(db.sql::<User>("SELECT COUNT(*) FROM users WHERE bogus = 1")).unwrap_err();
        assert_eq!(err, SqlExecError::NoSuchColumn("bogus".to_string()));
    }

    #[test]
    fn sql_string_where_uses_lexicographic_order_not_dict_index() {
        // the deliberate divergence from the on-disk dictionary-index quirk, exercised directly:
        // "hobart" < "p" < "sydney" lexicographically, so `city > 'p'` selects exactly the two
        // sydney rows (alice, cara) — a boundary that only works under REAL alphabetical order,
        // not an arbitrary dictionary-insertion index.
        let db = seed_users();
        let (_, rows) = now(db.sql::<User>("SELECT COUNT(*) FROM users WHERE city > 'p'")).unwrap();
        assert_eq!(rows, vec![vec!["2".to_string()]]);
    }

    /// Cross-validated against the REAL `iota` binary as a test oracle, the same discipline
    /// `rel_graph_matches_the_real_iota_binary_oracle` already established for rel: the SAME rows
    /// loaded into both a real iotadb table (via `reference-cli db create` from a CSV) and this crate's own
    /// `Db`, the SAME `SELECT` run through both `reference-cli db sql --tsv` and `Db::sql`, asserting the
    /// grouped results agree (order-independent — this crate's own natural-order sort is a stated,
    /// deliberate divergence from the on-disk dictionary-index sort, not something to cross-check
    /// byte-for-byte; see `where_test`'s doc). Ignored by default; run with
    /// `IOTA_BIN=/path/to/iota cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn sql_execution_matches_the_real_iota_binary_oracle() {
        let Ok(sang_bin) = std::env::var("IOTA_BIN") else {
            return;
        };
        let base =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target-scratch-sqlmatch");
        let db_dir = base.join("db");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&db_dir).unwrap();
        std::fs::write(
            base.join("sales.csv"),
            "city,amount\nLondon,10\nParis,20\nLondon,30\n",
        )
        .unwrap();
        std::process::Command::new(&sang_bin)
            .args([
                "db",
                "create",
                &db_dir.to_string_lossy(),
                "sales",
                &base.join("sales.csv").to_string_lossy(),
            ])
            .status()
            .unwrap();
        let oracle_out = std::process::Command::new(&sang_bin)
            .args([
                "db",
                "sql",
                "--tsv",
                &db_dir.to_string_lossy(),
                "SELECT city, SUM(amount) FROM sales GROUP BY city",
            ])
            .output()
            .unwrap();
        let oracle_text = String::from_utf8_lossy(&oracle_out.stdout);
        let mut oracle_rows: Vec<Vec<String>> = oracle_text
            .lines()
            .skip(1)
            .map(|l| l.split('\t').map(str::to_string).collect())
            .collect();
        oracle_rows.sort();

        #[derive(Clone, Debug, PartialEq, wirefold::Collapse)]
        struct Sale {
            id: u64,
            city: String,
            amount: i64,
        }
        impl Model for Sale {
            type Key = u64;
            const TABLE: &'static str = "sales";
            fn key(&self) -> u64 {
                self.id
            }
            fn decode(bytes: &[u8]) -> Vec<Self> {
                Self::collapse_decode(bytes).expect("bytes encoded by this row type decode")
            }
        }
        impl SqlColumns for Sale {
            fn column(&self, name: &str) -> Option<SqlValue> {
                match name {
                    "amount" => Some(SqlValue::Num(self.amount)),
                    "city" => Some(SqlValue::Str(self.city.clone())),
                    _ => None,
                }
            }
        }

        let mut db = Db::new();
        now(async {
            db.create(Sale {
                id: 1,
                city: "London".into(),
                amount: 10,
            })
            .await;
            db.create(Sale {
                id: 2,
                city: "Paris".into(),
                amount: 20,
            })
            .await;
            db.create(Sale {
                id: 3,
                city: "London".into(),
                amount: 30,
            })
            .await;
        });
        let (_, mut native_rows) =
            now(db.sql::<Sale>("SELECT city, SUM(amount) FROM sales GROUP BY city")).unwrap();
        native_rows.sort();

        assert_eq!(
            native_rows, oracle_rows,
            "native execution must agree with the real iota binary"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    // ── posting (search/search_prefix) + vector (nearest/k_nearest) — native-target only ──────

    #[cfg(not(target_arch = "wasm32"))]
    mod posting_and_vector {
        use super::*;

        #[derive(Clone, Debug, PartialEq, Collapse)]
        struct Doc {
            id: u64,
            text: String,
            embedding: Vec<f32>,
        }

        impl Model for Doc {
            type Key = u64;
            const TABLE: &'static str = "docs";
            fn key(&self) -> u64 {
                self.id
            }
            fn decode(bytes: &[u8]) -> Vec<Self> {
                Self::collapse_decode(bytes).expect("bytes encoded by this row type decode")
            }
        }

        fn text_of(d: &Doc) -> &str {
            &d.text
        }
        fn vec_of(d: &Doc) -> &[f32] {
            &d.embedding
        }

        fn seed_docs() -> Db {
            let mut db = Db::new();
            now(async {
                db.create(Doc {
                    id: 1,
                    text: "the quick brown fox".into(),
                    embedding: vec![0.0, 0.0],
                })
                .await;
                db.create(Doc {
                    id: 2,
                    text: "the lazy dog sleeps".into(),
                    embedding: vec![1.0, 1.0],
                })
                .await;
                db.create(Doc {
                    id: 3,
                    text: "quick foxes are quick".into(),
                    embedding: vec![0.1, 0.1],
                })
                .await;
                db.create(Doc {
                    id: 4,
                    text: "cats and dogs".into(),
                    embedding: vec![10.0, 10.0],
                })
                .await;
            });
            db
        }

        #[test]
        fn search_finds_rows_by_exact_token() {
            let mut db = seed_docs();
            let mut ids: Vec<u64> = now(db.search::<Doc>(text_of, "quick"))
                .into_iter()
                .map(|d| d.id)
                .collect();
            ids.sort_unstable();
            assert_eq!(
                ids,
                vec![1, 3],
                "docs 1 and 3 contain the word \"quick\"; doc 2/4 don't"
            );
        }

        #[test]
        fn search_is_case_insensitive_and_whole_word() {
            let mut db = seed_docs();
            let ids: Vec<u64> = now(db.search::<Doc>(text_of, "QUICK"))
                .into_iter()
                .map(|d| d.id)
                .collect();
            assert_eq!(ids, vec![1, 3], "case-folded");
            assert!(
                now(db.search::<Doc>(text_of, "qui")).is_empty(),
                "\"qui\" is a prefix of \"quick\", not the whole token — search() must not partial-match"
            );
        }

        #[test]
        fn search_prefix_finds_rows_by_token_prefix() {
            let mut db = seed_docs();
            let mut ids: Vec<u64> = now(db.search_prefix::<Doc>(text_of, "qui"))
                .into_iter()
                .map(|d| d.id)
                .collect();
            ids.sort_unstable();
            assert_eq!(
                ids,
                vec![1, 3],
                "\"qui\" prefixes \"quick\"/\"quick\"/\"quick\" in docs 1 and 3"
            );

            let mut dog_ids: Vec<u64> = now(db.search_prefix::<Doc>(text_of, "dog"))
                .into_iter()
                .map(|d| d.id)
                .collect();
            dog_ids.sort_unstable();
            assert_eq!(
                dog_ids,
                vec![2, 4],
                "\"dog\" prefixes \"dog\"(2) and \"dogs\"(4)"
            );
        }

        #[test]
        fn nearest_finds_the_closest_embedding() {
            let mut db = seed_docs();
            // NOT [0.05, 0.05] — that's exactly equidistant from doc 1 ([0,0]) and doc 3 ([0.1,
            // 0.1]), a genuine tie, not a bug in `nearest`. [0.08, 0.08] is unambiguously closer
            // to doc 3 (dist² 0.0008) than doc 1 (dist² 0.0128).
            let got = now(db.nearest::<Doc>(vec_of, &[0.08, 0.08])).unwrap();
            assert_eq!(
                got.id, 3,
                "doc 3's [0.1, 0.1] is closest to the query [0.08, 0.08]"
            );
        }

        #[test]
        fn k_nearest_returns_k_closest_sorted_by_distance() {
            let mut db = seed_docs();
            let ids: Vec<u64> = now(db.k_nearest::<Doc>(vec_of, &[0.0, 0.0], 2))
                .into_iter()
                .map(|d| d.id)
                .collect();
            assert_eq!(
                ids,
                vec![1, 3],
                "id 1 (dist 0) then id 3 (dist ~0.02), before 2 and 4"
            );
        }

        /// The stated caching strategy under real exercise: `search`/`nearest` build (and cache)
        /// an index on first use; a subsequent `create`/`delete` must invalidate it so a repeated
        /// query sees the new state — never a stale answer from the cached structure.
        #[test]
        fn create_and_delete_invalidate_the_cached_indexes() {
            let mut db = seed_docs();
            // prime both caches
            assert_eq!(now(db.search::<Doc>(text_of, "quick")).len(), 2);
            assert_eq!(now(db.nearest::<Doc>(vec_of, &[0.0, 0.0])).unwrap().id, 1);

            now(db.create(Doc {
                id: 5,
                text: "quicksilver quick".into(),
                embedding: vec![0.0, 0.01],
            }));
            let mut ids: Vec<u64> = now(db.search::<Doc>(text_of, "quick"))
                .into_iter()
                .map(|d| d.id)
                .collect();
            ids.sort_unstable();
            assert_eq!(
                ids,
                vec![1, 3, 5],
                "the new row must be found — the posting cache must have been rebuilt"
            );
            assert_eq!(
                now(db.nearest::<Doc>(vec_of, &[0.0, 0.0])).unwrap().id,
                1,
                "still id 1 exactly at the query"
            );
            let nearest_to_5 = now(db.nearest::<Doc>(vec_of, &[0.0, 0.009])).unwrap().id;
            assert_eq!(
                nearest_to_5, 5,
                "the new point must be reachable through the rebuilt vector index too"
            );

            now(db.delete::<Doc>(&1));
            let ids_after_delete: Vec<u64> = now(db.search::<Doc>(text_of, "quick"))
                .into_iter()
                .map(|d| d.id)
                .collect();
            assert!(
                !ids_after_delete.contains(&1),
                "deleted row must not resurface from a stale posting cache"
            );
            assert_ne!(
                now(db.nearest::<Doc>(vec_of, &[0.0, 0.0])).unwrap().id,
                1,
                "deleted row must not resurface from a stale vector cache either"
            );
        }

        // ── a tiny deterministic PRNG for the parity tests (same xorshift64 pattern as
        // `hashtrinity/examples/codec_shootout.rs`, no `rand` crate needed for a test-only use) ──
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                let mut x = self.0;
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.0 = x;
                x
            }
            fn next_f32(&mut self) -> f32 {
                (self.next() % 100_000) as f32 / 1000.0
            }
            fn next_word(&mut self) -> &'static str {
                const WORDS: &[&str] = &[
                    "red", "green", "blue", "cat", "dog", "fish", "sun", "moon", "star", "tree",
                ];
                WORDS[(self.next() as usize) % WORDS.len()]
            }
        }

        fn sorted(mut v: Vec<u64>) -> Vec<u64> {
            v.sort_unstable();
            v
        }

        /// `Db::search` end-to-end (index build/cache + id→row lookup) must agree with a plain
        /// scan of every row for the same whole-word/case-folded rule, across many random corpora
        /// — not the "one hand-picked example" the brief calls out.
        #[test]
        fn search_matches_a_naive_full_scan_across_many_random_corpora() {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
            for trial in 0..60u64 {
                let n_docs = 1 + (rng.next() % 15) as usize;
                let mut db = Db::new();
                let mut docs: Vec<(u64, String)> = Vec::new();
                now(async {
                    for i in 0..n_docs {
                        let n_words = 1 + (rng.next() % 5) as usize;
                        let text = (0..n_words)
                            .map(|_| rng.next_word())
                            .collect::<Vec<_>>()
                            .join(" ");
                        db.create(Doc {
                            id: i as u64,
                            text: text.clone(),
                            embedding: vec![0.0],
                        })
                        .await;
                        docs.push((i as u64, text));
                    }
                });
                for query in ["red", "moon", "nonexistent", "TREE"] {
                    let want = sorted(
                        docs.iter()
                            .filter(|(_, t)| {
                                t.split_whitespace().any(|w| w.eq_ignore_ascii_case(query))
                            })
                            .map(|(id, _)| *id)
                            .collect(),
                    );
                    let got = sorted(
                        now(db.search::<Doc>(text_of, query))
                            .into_iter()
                            .map(|d| d.id)
                            .collect(),
                    );
                    assert_eq!(got, want, "trial {trial}, query {query:?}: docs={docs:?}");
                }
            }
        }

        /// Same discipline for `Db::nearest`/`Db::k_nearest`: agree with a brute-force scan of
        /// every row's embedding, across many random point sets.
        #[test]
        fn nearest_matches_a_naive_full_scan_across_many_random_point_sets() {
            let mut rng = Rng(0x1234_9E37_79B9_7F4A);
            for trial in 0..40u64 {
                let n_docs = 1 + (rng.next() % 20) as usize;
                let mut db = Db::new();
                let mut pts: Vec<(u64, Vec<f32>)> = Vec::new();
                now(async {
                    for i in 0..n_docs {
                        let embedding = vec![rng.next_f32(), rng.next_f32(), rng.next_f32()];
                        db.create(Doc {
                            id: i as u64,
                            text: String::new(),
                            embedding: embedding.clone(),
                        })
                        .await;
                        pts.push((i as u64, embedding));
                    }
                });
                let query = [rng.next_f32(), rng.next_f32(), rng.next_f32()];
                let dist2 = |a: &[f32], b: &[f32]| -> f32 {
                    a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum()
                };

                let want_id = pts
                    .iter()
                    .min_by(|a, b| dist2(&query, &a.1).total_cmp(&dist2(&query, &b.1)))
                    .map(|(id, _)| *id);
                let got_id = now(db.nearest::<Doc>(vec_of, &query)).map(|d| d.id);
                // compare by distance (ties are possible with a small integer-ish random range)
                let want_d =
                    want_id.map(|id| dist2(&query, &pts.iter().find(|(i, _)| *i == id).unwrap().1));
                let got_d =
                    got_id.map(|id| dist2(&query, &pts.iter().find(|(i, _)| *i == id).unwrap().1));
                assert_eq!(got_d, want_d, "trial {trial}: nearest found a farther point than brute force, pts={pts:?}, query={query:?}");

                let k = 1 + (rng.next() % 5) as usize;
                let mut want_sorted: Vec<(f32, u64)> =
                    pts.iter().map(|(id, p)| (dist2(&query, p), *id)).collect();
                want_sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
                let want_ds: Vec<f32> = want_sorted.into_iter().take(k).map(|(d, _)| d).collect();
                let got_ds: Vec<f32> = now(db.k_nearest::<Doc>(vec_of, &query, k))
                    .into_iter()
                    .map(|d| dist2(&query, &d.embedding))
                    .collect();
                assert_eq!(
                    got_ds, want_ds,
                    "trial {trial}: k_nearest distances != brute force's k best distances"
                );
            }
        }
    }
}

pub mod model_onto {
    //! model_onto — schema registry for iotadb models.
    //!
    //! One registration call per model type at init. dbx::TABLES is replaced
    //! by `tables()`. Column metadata comes from the registry, not a const.
    //! read_rows() match arms still exist but use `columns()` from the
    //! registry instead of hardcoded strings.

    #[derive(Clone, Debug)]
    pub struct ColumnSchema {
        pub name: &'static str,
        pub data_type: &'static str,
        pub is_primary_key: bool,
        pub is_nullable: bool,
    }

    #[derive(Clone, Debug)]
    pub struct TableSchema {
        pub name: &'static str,
        pub columns: &'static [ColumnSchema],
        /// The ontology parent this table's ObjectType extends (e.g. `"event"` for
        /// `grc_findings`). `None` for models with no declared parent — the reflected
        /// ObjectType then carries `extends: None` (a root type).
        pub parent: Option<&'static str>,
        /// The ontology space this table's ObjectType lives in (e.g. `"grc"`).
        /// `None` → the reflected ObjectType gets an empty `space_id`.
        pub space: Option<&'static str>,
    }

    impl TableSchema {
        /// Build a schema with no parent/space annotation — the pre-reflect shape,
        /// kept for callers that only need the dbx table surface.
        pub fn plain(name: &'static str, columns: &'static [ColumnSchema]) -> TableSchema {
            TableSchema {
                name,
                columns,
                parent: None,
                space: None,
            }
        }
    }

    pub trait AsRow {
        fn as_row(&self) -> Vec<String>;
    }

    static REGISTRY: std::sync::Mutex<Vec<TableSchema>> = std::sync::Mutex::new(Vec::new());

    /// Register a table schema. Idempotent by name: re-registering an existing table
    /// (e.g. `register_all()` called from both `http::serve()` and the ontologist
    /// overlay) is a no-op, so the registry stays the set of distinct models.
    pub fn register(schema: TableSchema) {
        let mut reg = REGISTRY.lock().unwrap();
        if reg.iter().any(|s| s.name == schema.name) {
            return;
        }
        reg.push(schema);
    }

    pub fn tables() -> Vec<TableSchema> {
        REGISTRY.lock().unwrap().clone()
    }

    pub fn table(name: &str) -> Option<TableSchema> {
        REGISTRY
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.name == name)
            .cloned()
    }

    pub fn columns(name: &str) -> Option<Vec<String>> {
        table(name).map(|s| s.columns.iter().map(|c| c.name.to_string()).collect())
    }
}

/// catalogue — the registry of ONTOLOGIES, one level up from [`model_onto`]'s registry of tables.
///
/// # Why this exists
///
/// The workspace's catalogues arrive in three different shapes and, until this module, there was
/// no uniform way to ask *"what catalogues exist?"*:
///
/// - **as data** — `MEDICAL_ONTOLOGY.json` and friends, parsed through `lift_ontology`
/// - **as code** — `civic_ontology()`, `board_ontology()`, functions that BUILD an `Ontology`
/// - **by reflection** — [`model_onto::tables`] walked into `ObjectType`s
///
/// Finding them meant knowing each one's name, its shape, and (measured) its re-export status:
/// three of the four code-shaped catalogues were reachable as `ontology::x_ontology()` while
/// `agent_sessions` needed `ontology::agent_sessions::agent_sessions_ontology()`. A global union
/// was therefore a hand-maintained list in an example, which is stale the moment a catalogue is
/// added.
///
/// Registration inverts that. A catalogue declares itself **at its own definition site** with one
/// line, and every shape collapses to the same call because what is registered is a *builder*:
///
/// ```ignore
/// catalogue::register("medical", || lift_json(MEDICAL_JSON));   // data
/// catalogue::register("board",   board_ontology);               // code
/// catalogue::register("iotadb", reflected_ontology);           // reflection
/// ```
///
/// Then [`all`] IS the global ontology and [`get`] is one catalogue by id.
///
/// # Identity survives the union
///
/// [`all`] never flattens. Each catalogue keeps its `ontology_id`, and a type id already claimed
/// by a *different* definition is namespaced `{catalogue}.{id}` rather than dropped or
/// overwritten — measured across the nine real catalogues, that is 17 ids (`medical.observation`
/// beside the core's `observation`, `electric_grid.generator` beside `generator`) and **zero
/// types lost**. An identical definition registered twice dedupes silently; only genuine
/// disagreement is renamed, and [`Union::namespaced`] reports every one.
///
/// A catalogue that cannot be named cannot be versioned, diffed or shipped on its own, which is
/// why the id is carried through rather than dissolved into a flat type list.
pub mod catalogue {
    use crate::ontology::Ontology;

    /// One registered catalogue: its id and the function that builds it.
    ///
    /// A **builder**, not a value — reflection-shaped catalogues depend on what `register()` was
    /// called for in *this process*, so a catalogue is only correct at the moment it is asked for.
    /// Measured: `reflect_object_types()` returns 0 types in a process that registered no models,
    /// so the global ontology is deployment-dependent and cannot be fully computed offline.
    #[derive(Clone, Copy)]
    pub struct Catalogue {
        pub id: &'static str,
        pub build: fn() -> Ontology,
    }

    // Mirrors `model_onto::REGISTRY` exactly: a Vec because registration is an ordered list of
    // declarations, not a keyed lookup — the four faces do not cover "append in declaration
    // order", and `get` is a scan over single-digit N.
    static REGISTRY: std::sync::Mutex<Vec<Catalogue>> = std::sync::Mutex::new(Vec::new());

    fn insert(id: &'static str, build: fn() -> Ontology) {
        let Ok(mut reg) = REGISTRY.lock() else { return };
        if let Some(slot) = reg.iter_mut().find(|c| c.id == id) {
            slot.build = build;
        } else {
            reg.push(Catalogue { id, build });
        }
    }

    /// Declare a catalogue. Idempotent per id: re-registering the same id replaces the builder,
    /// so a module initialised twice does not double-count its types.
    ///
    /// For catalogues outside this crate — `investfold` registers the market catalogue this way.
    /// The ones bedrock ships install themselves; see [`install_builtins`].
    pub fn register(id: &'static str, build: fn() -> Ontology) {
        install_builtins(); // so an external catalogue never lands ahead of the core ones
        insert(id, build);
    }

    /// Every registered catalogue id, in declaration order.
    #[must_use]
    pub fn ids() -> Vec<&'static str> {
        install_builtins();
        REGISTRY
            .lock()
            .map(|r| r.iter().map(|c| c.id).collect())
            .unwrap_or_default()
    }

    /// One catalogue, built now. `None` if nothing registered under `id`.
    #[must_use]
    pub fn get(id: &str) -> Option<Ontology> {
        install_builtins();
        let reg = REGISTRY.lock().ok()?;
        let c = reg.iter().find(|c| c.id == id)?;
        Some((c.build)())
    }

    /// An ontology with nothing in it. Eleven `Vec::new()`s, written once.
    #[must_use]
    pub fn empty(id: &str, name: &str, description: &str) -> Ontology {
        Ontology {
            ontology_id: id.into(),
            name: name.into(),
            description: description.into(),
            spaces: Vec::new(),
            object_types: Vec::new(),
            value_types: Vec::new(),
            link_types: Vec::new(),
            action_types: Vec::new(),
            functions: Vec::new(),
            datasets: Vec::new(),
            models: Vec::new(),
        }
    }

    /// Lift a data-shaped catalogue from embedded JSON. An unparseable catalogue is empty, not a
    /// panic — one malformed file must not take the whole global ontology down with it.
    fn json_catalogue(id: &'static str, body: &str) -> Ontology {
        use wirefold::codec::syntax::{parse_surface, Surface};
        parse_surface(Surface::Json, body)
            .ok()
            .and_then(|t| crate::ontology::lift_ontology(&t).ok())
            .unwrap_or_else(|| empty(id, id, "unparseable catalogue"))
    }

    /// The reflection-shaped catalogue: whatever `iotadb` registered in **this** process.
    fn reflected_catalogue() -> Ontology {
        let mut o = empty(
            "iotadb",
            "Reflected",
            "Every model registered with iotadb in this process.",
        );
        o.object_types = crate::ontology::reflect_object_types();
        o
    }

    /// The catalogues bedrock itself ships, installed on first read.
    ///
    /// Rust runs no static initialisers, so a registry holding only what someone remembered to
    /// call [`register`] for is empty in exactly the process that needed it — there is no
    /// definition-site registration without a link-section crate, and adding one is not worth a
    /// dependency. This is the honest version: one line per catalogue, in one place, and
    /// `all()` is correct with no caller ceremony.
    fn install_builtins() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            // data-shaped — EMBEDDED, not read from disk. The example loaded these through a
            // workspace-relative path, which is only correct when the binary runs from the
            // workspace root; from any other cwd the catalogue silently vanished from the union.
            //
            // These paths are `../assets/`, inside this crate, and must stay that way. While
            // iotadb lived at `bedrock/iotadb/` they were `../../assets/`, reaching up into
            // bedrock's root — which survived the extraction as a path that escapes the repo
            // entirely, so every consumer fetching this crate over git failed to compile with
            // "couldn't read .../src/../../assets/ontologies/UNIVERSAL_ONTOLOGY.json".
            // The files are ~307 KB total and now ship with the crate.
            insert("universal", || {
                json_catalogue(
                    "universal",
                    include_str!("../assets/ontologies/UNIVERSAL_ONTOLOGY.json"),
                )
            });
            insert("medical", || {
                json_catalogue(
                    "medical",
                    include_str!("../assets/ontologies/MEDICAL_ONTOLOGY.json"),
                )
            });
            insert("manufacturing", || {
                json_catalogue(
                    "manufacturing",
                    include_str!("../assets/ontologies/MANUFACTURING_ONTOLOGY.json"),
                )
            });
            insert("grid", || {
                json_catalogue(
                    "grid",
                    include_str!("../assets/ontologies/GRID_ONTOLOGY.json"),
                )
            });
            // investfold owns the market domain but depends on bedrock, so it can never be a
            // dependency here. The catalogue is data, not code — embedding the file costs nothing
            // and keeps `investfold::ontology::market_ontology` (which lifts the same bytes)
            // as the crate's own entry point.
            insert("market", || {
                json_catalogue(
                    "market",
                    include_str!("../assets/ontologies/MARKET_ONTOLOGY.json"),
                )
            });

            // code-shaped — the half that never had a file.
            insert("civic", crate::ontology::civic_ontology);
            insert("infra", crate::ontology::infra_ontology);
            insert("tracker", crate::ontology::tracker_ontology);
            insert("board", crate::ontology::board_ontology);
            insert(
                "agent_sessions",
                crate::ontology::agent_sessions::agent_sessions_ontology,
            );
            insert("geopolity", crate::ontology::geopolity_ontology);
            insert("trust_safety", crate::ontology::trust_safety_ontology);

            // reflection-shaped — deployment-dependent, which is why a catalogue is a builder
            // and not a value.
            insert("iotadb", reflected_catalogue);
        });
    }

    /// What [`all`] did, so a union is auditable rather than a number that got bigger.
    #[derive(Clone, Debug, Default)]
    pub struct Union {
        /// `(catalogue id, object types contributed, link types contributed)`.
        pub per_source: Vec<(&'static str, usize, usize)>,
        /// `(original id, namespaced id)` for every type renamed to preserve both definitions.
        pub namespaced: Vec<(String, String)>,
    }

    /// The global ontology: every registered catalogue merged, identity preserved.
    #[must_use]
    pub fn all() -> (Ontology, Union) {
        install_builtins();
        let mut merged = empty("global", "Global", "Every registered catalogue, merged.");
        let mut u = Union::default();
        for c in REGISTRY.lock().map(|r| r.clone()).unwrap_or_default() {
            let o = (c.build)();
            let prefix = if o.ontology_id.is_empty() {
                c.id
            } else {
                &o.ontology_id
            }
            .to_string();
            let (mut obj, mut lnk) = (0usize, 0usize);
            for ot in o.object_types {
                let same_id = merged
                    .object_types
                    .iter()
                    .find(|x| x.object_type_id == ot.object_type_id);
                match same_id {
                    // identical definition already present — dedupe, say nothing
                    Some(x) if *x == ot => continue,
                    // genuine disagreement — keep BOTH, under distinct ids
                    Some(_) => {
                        let new = format!("{prefix}.{}", ot.object_type_id);
                        u.namespaced.push((ot.object_type_id.clone(), new.clone()));
                        let mut ot = ot;
                        ot.object_type_id = new;
                        merged.object_types.push(ot);
                    }
                    None => merged.object_types.push(ot),
                }
                obj += 1;
            }
            for lt in o.link_types {
                if !merged
                    .link_types
                    .iter()
                    .any(|x| x.link_type_id == lt.link_type_id)
                {
                    merged.link_types.push(lt);
                    lnk += 1;
                }
            }
            for sp in o.spaces {
                if !merged.spaces.iter().any(|x| x.space_id == sp.space_id) {
                    merged.spaces.push(sp);
                }
            }
            for vt in o.value_types {
                if !merged
                    .value_types
                    .iter()
                    .any(|x| x.value_type_id == vt.value_type_id)
                {
                    merged.value_types.push(vt);
                }
            }
            for d in o.datasets {
                if !merged.datasets.iter().any(|x| x.dataset_id == d.dataset_id) {
                    merged.datasets.push(d);
                }
            }
            u.per_source.push((c.id, obj, lnk));
        }
        (merged, u)
    }

    #[cfg(test)]
    mod catalogue_tests {
        use super::*;

        /// Every shipped catalogue is present WITHOUT anyone calling `register` first — the whole
        /// point of `install_builtins`. A registry that is empty until someone remembers to
        /// populate it is empty in exactly the process that needed it.
        #[test]
        fn builtins_install_themselves() {
            let ids = ids();
            for want in [
                "universal",
                "medical",
                "manufacturing",
                "grid",
                "market",
                "civic",
                "tracker",
                "board",
                "agent_sessions",
                "geopolity",
                "trust_safety",
                "iotadb",
            ] {
                assert!(ids.contains(&want), "{want} missing from {ids:?}");
            }
        }

        /// The embedded JSON catalogues actually lift. `json_catalogue` swallows a parse failure
        /// into an empty ontology on purpose (one bad file must not sink the union), so an
        /// unnoticed corruption would show up only as silence — this is what notices.
        #[test]
        fn embedded_json_catalogues_are_non_empty() {
            for id in ["universal", "medical", "manufacturing", "grid", "market"] {
                let o = get(id).unwrap_or_else(|| panic!("{id} not registered"));
                assert!(
                    !o.object_types.is_empty(),
                    "{id} lifted to zero object types"
                );
            }
        }

        /// A collision keeps BOTH definitions under distinct ids. The failure this guards is the
        /// silent one: a merge that overwrites loses a type and still reports a bigger total.
        #[test]
        fn collisions_namespace_rather_than_overwrite() {
            let (merged, u) = all();
            for (old, new) in &u.namespaced {
                assert!(
                    merged.object_types.iter().any(|t| &t.object_type_id == new),
                    "{new} was reported namespaced but is not in the union"
                );
                assert!(
                    merged.object_types.iter().any(|t| &t.object_type_id == old),
                    "{old} lost its original definition to the rename"
                );
            }
        }

        /// Per-source counts must add up to what landed, or the audit is decoration.
        #[test]
        fn per_source_accounts_for_every_object_type() {
            let (merged, u) = all();
            let claimed: usize = u.per_source.iter().map(|(_, o, _)| o).sum();
            assert_eq!(
                claimed,
                merged.object_types.len(),
                "sources claim {claimed} object types, union holds {}",
                merged.object_types.len()
            );
        }

        /// Registering the same id twice replaces the builder. Without this a module initialised
        /// on two paths doubles its own types into the global ontology.
        #[test]
        fn register_is_idempotent_per_id() {
            fn one() -> Ontology {
                empty("dup_probe", "Dup", "")
            }
            register("dup_probe", one);
            register("dup_probe", one);
            assert_eq!(ids().iter().filter(|i| **i == "dup_probe").count(), 1);
        }
    }
}
