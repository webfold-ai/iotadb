# iotaDB: every face persists through the one chunk store (Lorelake)

**Status: DESIGN FOR OWNER APPROVAL. No code in this PR** (slice 0 and slice 1 code are separate draft PRs, written and not built). Owner direction, 2026-11-30: "we already have object storage
not in memory; look at the storage; make all faces use the same storage chunks." This is step 3 of the owner's
checklist, Operately task `iotadb-production-fips-HWnkbJKZmf0kqaRgRby5G2` ("persist and recover the currently
RAM-only server faces"). It is not a new task tree.

Base: `origin/main` = `f6c4d338a7d222662482e415dbdb5455a5794cb9` (fetched 2026-11-30; `HEAD` of this branch is the same
commit). Every `file:line` below was read at that commit. A cell marked **UNKNOWN** was not verified and is not claimed.

## 0. Collision check (done before writing)

`gh pr list -R webfold-ai/iotadb --state open` returned **no open PRs**. Remote branches other than `main`:
`span78` (2 ahead: codeface column validation), `yokoszn/code-edges-codeindex` (2 ahead: opt-in code graph at commit),
`yokoszn/pg-wire-writes` (2 ahead: Postgres INSERT command tag), and four branches with 0 commits ahead of main
(`code-edges`, `codeface-followups`, `codeindex`, `codeindex-rebased`). None touches the vector face, the HTTP state in
`src/http.rs`, `rel_store.rs` or `iotadb-server/src/main.rs`. `pg-wire-writes` touches the SQL face's wire reply and will
conflict textually, not semantically, with the later SQL-tables slice; rebase then. The production-acceptance lane
(`yokoszn/iotadb-license-policy-72`) is merged; `docs/PRODUCTION-ACCEPTANCE.md` is its output and this PR changes only
the sentences that are wrong about durability (section 11).

## 1. Inventory: face, state owner, persistence today

Server wiring is `iotadb-server/src/main.rs`; "RAM" means no write reaches disk.

| face | state owner | persistence today | code path | restart test |
|---|---|---|---|---|
| row (RESP2) | `resp::RespState`, `main.rs:271-284` | **durable, private journal** `rows.log` on `iotadb-log`, fsync before reply (`resp_durable.rs:1-12`; `resp::open_durable`, `resp.rs:67`) | `resp_durable.rs` | `iotadb-server/tests/event_log_restart.rs` is the pattern, but it tests the event log; no `rows.log`-specific SIGKILL test found in `iotadb-server/tests/` (list: event_log_bench, event_log_restart, face_auth_e2e, face_auth_lake, fips_gate, lake_restart, no_bedrock, posting_restart, rel_restart). The README says kill -9 was checked by hand (`iotadb-server/README.md` "Durability"). Automated: **UNKNOWN** |
| posting (BM25) | `AppState.posting`, `PostingStore`, `main.rs:248-254` | **durable, private journal** `posting.log` on `iotadb-log` (`posting_durable.rs:1-12`); BM25 segment rebuilt lazily after a write (`posting_durable.rs` doc "What is rebuilt") | `posting_durable.rs`, `lex_bm25.rs` | `iotadb-server/tests/posting_restart.rs:90` (SIGKILL) and control `:104` (RAM-only) |
| event log | `AppState.events`, `EventStore`, `main.rs:255-260` | **durable, third private journal** `<dir>/events/<table>.log` (`event_log.rs:1-30`). **Not in the owner's brief; it is a fourth mechanism.** | `event_log.rs`, `events_http.rs` | `iotadb-server/tests/event_log_restart.rs:139` (SIGKILL), control `:196` |
| relation / edge (`/rel/*`) | `DurableRel`, `main.rs:288-303` | **durable, Lorelake**: a set is a chunk, `(kind,id)->hash` resident, `seal_to_dir` before reply, rollback on seal failure (`rel_store.rs:1-28`, `:115-125`, `:178-222`) | `rel_store.rs` | `iotadb-server/tests/rel_restart.rs:110` (SIGKILL), control `:120` |
| column / fold | `AppState.fold: Versioned<HashMap<String, Table<String,i64>>>`, `http.rs:71`, seeded by `demo_state()` `http.rs:801-` | **RAM**. `main.rs:247` takes `iotadb::http::demo_state()` and only replaces `posting` and `events`. | `http.rs` (`group_sum`, `fold_group`) | none found |
| vector | `AppState.vector: Versioned<HashMap<String, Vec<(u64, Vec<f32>)>>>`, `http.rs:78,123` | **RAM**. Ingest appends to a `Vec` (`http.rs:579-598`); every query builds a fresh `KdTree` (`http.rs:603-640`). Note: the HTTP face uses `KdTree`, not `LshIndex`. | `http.rs:575-652`, `lib.rs` `KdTree` | none found |
| stream (queue) | `AppState.stream: Arc<Mutex<HashMap<String, Log<String>>>>`, `http.rs:81`; groups `http.rs:85` | **RAM** (`demo_state()` seeds a `jobs` topic with two records, `http.rs:~820`) | `http.rs:654-745` | none found |
| Meilisearch-shaped | `AppState.meili: SharedMeili = Arc<Mutex<HashMap<String, MeiliIndex>>>`, `meili.rs:60` | **RAM** | `meili.rs` | none found |
| SQL (Postgres wire) | `pg_db: SharedSqlDb = Arc<Mutex<Table<String, SqlTable>>>`, `main.rs:286`, `lib.rs:1713`; `empty_sql_db()` `main.rs:164` | **RAM**; starts empty each boot | `resp.rs:1216-1362` (`pg_reply`, `pg_serve`), `sqlexec.rs` | none found |
| S3 (`/s3`) + `/lake/:c/search` | `Versioned<Lorelake>`, `main.rs:325-367` (only when `IOTADB_LAKE_DIR` or `IOTADB_ENABLE_S3=1`) | **Loaded from disk at start, never sealed back.** `iotadb::load_from_dir` reads `IOTADB_LAKE_DIR` (`main.rs:333`); the S3 PUT and multipart handlers call `lake.commit(..)` in memory only (`s3.rs:398`, `:607`); there is no `seal_to_dir` in `s3.rs`, `lake_api.rs` or `main.rs` (the only server caller is `plan_api.rs:328`). The startup banner prints `durable: Some(dir)` (`main.rs:366`), which is true of the read side only. | `s3.rs`, `lake_api.rs` | `iotadb-server/tests/lake_restart.rs:81` seals a corpus **from the test process** (`corpus.seal_to`) and then reads it after start: it proves load, not that a `/s3` write survives. |
| plan API (`/plan/v1/*`) | its own `Lorelake`, `main.rs:149-161` | **durable, Lorelake** (`plan_api.rs:324-330`, `seal_to_dir` after each mutation) | `plan_api.rs` | **UNKNOWN** |
| geo (`/geo/*`) | `geo::GeoState::default()`, `main.rs:319` | **UNKNOWN** (not read) | `geo.rs` | **UNKNOWN** |
| memory layer, codeface, ontology | library modules (`src/memory`, `src/codeface*.rs`, `src/ontology`) | not wired into `iotadb-server/src/main.rs` (grep of `main.rs`); library-level durability **UNKNOWN** | | |

Counting what actually runs: **four** persistence mechanisms exist in the server today (RESP journal, posting journal,
event-log journal, Lorelake via `seal_to_dir`), not three, and **five** faces are RAM (column/fold, vector, stream,
Meilisearch, SQL) plus the S3 write path.

## 2. What the brief and the docs get wrong, from code

1. **README.md:11 and :56-58 and `docs/PRODUCTION-ACCEPTANCE.md` section 2 say rel-graph is RAM-only.** It is durable
   (`main.rs:288-300`, `rel_store.rs`, `rel_restart.rs`). `iotadb-server/README.md` "Durability" already says so; the
   other three documents conflict with it. `PRODUCTION-ACCEPTANCE.md` section 1 row "Edge face (rel-graph), durable" also
   contradicts its own section 2 and open item 5.
2. **README.md:11 says "event-stream" is RAM.** The *event log* face is durable (`main.rs:255-260`); the *stream*
   (queue, `Log`/`ConsumerGroup`) face is RAM. The documents use one word for two faces.
3. **S3 is described as RAM-only; it is half-durable.** It reads a sealed lake at start and loses every `/s3` write
   (section 1). That is worse than RAM-only, because the banner says durable. Treated here as a defect to fix inside the
   S3 slice.
4. **The vector face is not an LSH face over HTTP.** It is a `Vec<(u64, Vec<f32>)>` plus a `KdTree` rebuilt per query
   (`http.rs:603-640`). `LshIndex` (`lsh.rs:87`) is used by `Db` (`lib.rs:8799`) and has **no serialised form** (no
   `to_bytes`/`from_bytes` in `lsh.rs`). The serialised `IndexKind::Vec` segment is `QuantIndex` (`vector.rs:729`,
   `QuantIndex::from_segment` `:1261`, `segment_input` `:1372`, `VectorCollection::quant_segment` `:1622`); there is also
   `VectorCollection::save_to`/`load_from` (`vector.rs:2350`, `:2372`), a whole-file snapshot that nothing in the server calls.
5. **`seal_to_dir` is a whole-lake index rewrite per call.** Chunks are incremental, but `manifests`, `refs`, `notes`
   and the five ontology tables are rewritten in full (`lib.rs:7239-7241` doc; `rel_store.rs:26-27` states the cost: 7 ms
   at 100 sets, 73 ms at 20 000). That is acceptable for the relation face and is the scaling limit for every face that
   copies it. Section 4 says how the journal removes it, later, not in slice 1.

## 3. The target: one store, faces differ only by how they index

The substrate already exists in `src/lib.rs` (`Lorelake`, `lib.rs:3600-3620`):

* `ChunkStore`: BLAKE3 content-addressed chunks, resident or `backed` by `<dir>/chunks/<2>/<rest>`, re-hashed on the disk
  read path (`lib.rs:3179-3289`, `read_chunk_into`).
* `manifests: Store<String, Version>`, `refs: Store<String,String>`, `notes`. A `Version` is the ordered chunk hashes, the
  parents, and a **TOC** of co-located index segments of kind `Lex | Vec | Time`, each with a `PartitionStats` zone map
  (`lib.rs:3325-3438`). `commit_indexed` / `append_indexed` (`lib.rs:3733`, `:3786`) add an index segment per delta and
  carry earlier segments forward by hash; `append_indexed` is O(delta).
* Ontology faces: `rows` (`(kind,id)->hash`, entities ARE chunks), `edges`, `posting`, `counts`, `log` (`lib.rs:3611-3619`).
* `seal_to_dir` / `load_from_dir` with the `durable_fs::FsOps` seam and `Defect` mutations (`lib.rs:7242-7300`,
  `durable_fs.rs`), already crash-swept by `tests/snapshot_durability.rs`.
* `Versioned<Lorelake>` for snapshot-isolated reads (`lib.rs:1211`).

Rule for the target: **a face owns no durable state of its own.** Its state is chunks in the one lake under
`$IOTADB_DATA_DIR/lake` (one directory, one `chunks/` tree), reached by one of these index shapes:

| face | what the chunks are | how it indexes |
|---|---|---|
| rows / SQL tables / Meilisearch documents | one chunk per row (or per row-group for a table; decided in the SQL slice) | `rows`: `(kind,id)->hash`, resident index only |
| lexical (posting, Meilisearch search) | the documents; a `Lex` segment per delta | TOC `IndexKind::Lex`, id-range zone map |
| vector | vector payload chunks (exact bits) | TOC `IndexKind::Vec` (`QuantIndex` segment) per delta; rerank from the exact chunks |
| time / column-fold | fold accumulators and time-bucketed data | `counts` face and/or TOC `IndexKind::Time`; zone map prunes by period |
| edges (rel) | unchanged (already this shape) | `rows` set chunks |
| stream / event log | records batched into chunks, append-only | `log` as a **chunked append stream**: each batch is a chunk, the stream's head ref moves; revs and idempotency keys live in the batch |
| S3 objects | object bytes (already) | `commit` + `seal`, i.e. add the missing seal |

This does not remove a face's *in-memory* acceleration (the resident BM25 segment, the LSH buckets). It removes the
second source of truth: an acceleration structure is either a TOC segment (persisted, content-addressed) or derived from
chunks at open, never a log or file of its own.

## 4. What the journal (`iotadb-log`) is for in that world

Chunks are content-addressed and idempotent: writing one twice is a no-op, a torn chunk is detected by re-hash and
replaced. Therefore chunk writes need no ordering and no log. The only thing that needs ordering and an ACK point is the
**move of a ref** (and, for the ontology tables, the commit of the new `(kind,id)->hash` entries):

1. write all new chunks, fsync them (and their directories);
2. append **one commit record** to the journal: `(ref name, old version hash, new version hash)` or the batch of row
   index entries. The journal's fsync is the **ACK point**;
3. reply to the client.

Recovery replays the journal's commit records over the chunk store, verifying each referenced chunk exists and re-hashes.
A commit record whose chunks are missing is a bug, never a guess: refuse to open (same rule as `event_log.rs` for a
hole in the revs). Chunks that no committed record references are garbage (section 6), not corruption.

This replaces `seal_to_dir`'s whole-index rewrite with an O(record) append, and it is the ordered, small record that section 5 replicates (the data itself replicates by hash,
without a log). It is **not in slice 0 or 1**: they use
`seal_to_dir` as `DurableRel` does, state their cost, and are replaced when the journal-of-ref-moves slice lands.
The journal's on-disk format does not change (section 7).

## 5. Replication: content addressing and sharding, with consensus only where a point needs it

*Rewritten after owner review. The first draft of this section built replication on the `cluster/` Raft log. That was the
wrong design: the stack has content addressing, a transport and sharding precisely so that most of what Raft solves does not
arise. This section states the design and then says, point by point, what is avoided and what is not.*

### 5.1 What is immutable replicates with no consensus

A chunk is `BLAKE3(bytes)` and a manifest (`Version`) is the `content_hash()` of its chunk hashes, parents and TOC
(`lib.rs:3415-3500`). Both are immutable. Putting one twice is a no-op (`ChunkStore::put_chunk`, `lib.rs:3201`), so copying is
**idempotent and order-free**, and the receiver can **re-hash on receipt**. No agreement between peers is needed to copy
immutable data; the union of every peer's chunks is the state (the federation comment above `Lorelake::put_chunk`, about
`lib.rs:4230`). The primitives already exist:

| need | where it is today (read at f6c4d33) |
|---|---|
| what do you have / what am I missing | `Lorelake::missing_chunks` (`lib.rs:4342`), `get_inventory` (`:4358`), `has_all_chunks` |
| fetch from a peer, falling back to external storage | `Lorelake::peer_fetch` (`lib.rs:4381`) |
| the raw batch protocol: length-prefixed TCP `LIST` / `GET` / batch `PUT`, the name IS the hash | `src/raw_sync.rs:1-12` |
| push/pull to a remote S3 store with re-hash | `s3_loop::replicate` (`s3_loop.rs:1462`), `s3_loop::verify_chunk` (`:1719`, refuses on mismatch) |
| accept a manifest only if its hash matches and its chunks are present | `Lorelake::receive` (`lib.rs:4273`) |

**A gap in `receive`, found while writing this:** it checks `has_all_chunks(&version.chunk_hashes)` only. It does not check
the **TOC segment hashes** (`Version.toc[i].hash`). A replicated version can therefore be accepted while one of its
`Lex`/`Vec`/`Time` index segments is absent. Every face that ships an index segment (slice 1 onward) needs this fixed:
`receive` must verify `toc` segments too. This is a change to existing code and is a prerequisite of replicating any
TOC-carrying face.

### 5.2 Sharding and placement decide where copies live

Chunks are named by hash, so a **shard is a hash-prefix range** (for example the first byte of the BLAKE3 hash; `chunk_path`
already buckets on the first two hex digits, `lib.rs:7168`). Which peers hold a shard, and how many copies, is placement:

* `src/placement.rs` is the model: `Blob`, `Location`, `LocationState`, `Backend`, `FailureDomain`, `Policy`
  (`required_copies`, `failure_domains`, `cache_rules`, `placement.rs:236-246`), `BoundPolicy`, `CopyVerdict`,
  `ProtectionStatus`, and a `LocationIndex`. **It is read-only and RAM-resident today** (`placement.rs:48-56`, `:595-619`,
  "P1"): there is no durable writer for the location index. Making it durable is part of this work, and the durable form is
  itself a face on chunks: a location record is a row (`(kind,id)->hash`), and the index is the resident `(kind,id)->hash` table.
* `src/partition.rs` is **column partitioning with min/max zone maps for pruning** (`partition.rs:1-25`); it reuses the lake's
  content-defined chunker. It is not a shard-placement scheme: it is the model for *pruning by zone*, not for *where a copy
  lives*. `src/query_plan/` is the order-free per-shard merge for queries (`query_plan/mod.rs:32-40`: per-shard partials merge
  commutatively), which is how a read fans out over shards. Hash-prefix placement is new code on top of `placement.rs`.
* Policy evaluation (ZEN bundle, Cedar) is **not** in the tree (`placement.rs:41-46`); this design does not assume it.

### 5.3 The only mutable thing is the ref, and it has one home

A **ref** (`Lorelake.refs`, `lib.rs:3604`) is a mutable pointer to a version hash. The **commit record** is the thing that
moves it (section 4). Everything else is immutable. So the whole mutable surface of the database is the set of refs plus the
`(kind,id)->hash` row index that each commit record updates. Rules:

1. **Single home.** Each ref (and each shard's ref table) has exactly one home node at a time; only the home accepts writes to
   it. Home assignment is placement (5.2), advertised over the transport (5.4).
2. **Move by compare-and-swap.** The commit record carries `(ref, expected_old, new)`. The home applies it only if the ref still
   equals `expected_old`. `s3_loop` already treats this as a capability: `StoreCapabilities.compare_and_swap` via `If-Match` on
   the ETag, and it says what happens without it (last-writer-wins, `s3_loop.rs:74-97`). A ref on a remote store without CAS is
   therefore **not** safe for concurrent writers, and the design must not place a contended ref there.
3. **Divergence is merged, not totally ordered.** `Lorelake::receive` reports `Received::Diverged { ours, theirs }` instead of
   rewinding (`lib.rs:3568-3578`, `:4273-4310`); `merge_base` finds the common ancestor (`:4008`); `merge` fast-forwards or
   records a two-parent version (`:4052`); `merge_from` folds a fork's tables in (`:3649`). **Limits, stated:** `merge` takes the
   reconciled `data` from the caller (`lib.rs:4040-4047`), so every face must supply its own merge function (vector: union by
   id; rows: last-write-wins by `(kind,id)`, which is what `merge_from` does, `:3677`). `merge_from` is last-write-wins on key
   collision, not a general three-way merge for rows; whether LWW is acceptable is a per-face decision for the owner.

### 5.4 Finding peers and carrying bytes: transport, servelet, relayfold

Read from the three repositories' READMEs on 2026-11-30; none was built or run.

* **`webfold-ai/transport`** (0.4.0, research preview): network building blocks. `dialkey` is an Ed25519 signature over the
  target's key and address, verified before connecting, so you know who the peer is. `gossip`, `discovery` and `pkarr` do
  publish and subscribe discovery; `meshd` runs a key-record relay and a DNS zone so services find each other by dial key. It
  also has TLS, DNS, edge proxying and a `sync` module. iotaDB already depends on it (`Cargo.toml:67`, feature `syncfold`), and
  `src/gossip.rs` is the stream face over `transport::gossip`, which states it gives no total order (`gossip.rs:8-9`).
  *Use here:* peer discovery, peer identity, chunk-transfer connections.
* **`webfold-ai/servelet`** (0.1.0, preview): small HTTP server crates (core types, router, HTTP/1.1, TLS, SSE, WebSocket,
  client with pool and retries). It is the HTTP stack `iotadb::http_stack` re-exports. *Use here:* the HTTP surface for chunk
  and ref endpoints (`s3.rs` already serves an S3-shaped one) and the client side of fetch.
* **`webfold-ai/relayfold`** (0.1.0, preview): reverse-proxy building blocks: upstream selection with consistent-hash and
  weighted choice and health information, a Zanzibar-style relationship store, a fleet control plane with heartbeats and signed
  calls. It forwards no traffic itself. *Use here:* routing a request to the shard or ref home (consistent-hash choice over the
  placement) and health information for placement. Its README says it depends on `iotadb` by git revision, so the dependency
  direction must be checked before iotaDB depends back on it (not verified).

### 5.5 What this avoids, and what it does not

Raft is **not** presented as wrong. It solves total ordering of one log across a replica set, and it is a candidate for the
points in 5.6. Below is each problem, whether this design avoids it, and why.

| Raft-side problem | in this design |
|---|---|
| leader election and term churn under partition | **Avoided for data.** Chunks need no leader. A ref has a fixed home; losing the home makes *that ref* unwritable (not the cluster) until the owner-defined failover moves the home, which is a CAS on the placement record |
| availability loss without a quorum | **Reads of replicated chunks and manifests need no quorum** (any holder serves). **Writes to a ref need its home**, not a majority. A partitioned minority still reads, and still writes the refs it homes |
| log compaction and snapshots | **Avoided for chunks** (no log; mark and sweep, section 6). The commit-record journal still needs compaction, which is `iotadb-log`'s existing compaction at open, and stays small because a record is a few hundred bytes |
| single-server membership change, joint consensus | **Avoided for the data plane**: adding a peer is gossip discovery, a placement update and an idempotent re-copy of a hash range. Membership of whoever homes the placement table is the one place it can reappear (5.6) |
| write amplification from pushing bytes through the log | **Avoided.** Only the commit record (ref, old, new, index entries) goes through any ordered path; bulk bytes move as chunks by hash, once per holder, and a chunk a peer already has is skipped (`missing_chunks`) |
| stale follower reads | **Not avoided, but bounded and checkable.** A replica serves a ref as of the last record it has applied. A client that needs the latest reads from the home, or presents the version hash it last saw. The staleness is explicit, not hidden |
| cross-site consensus latency | **Avoided for data**: a chunk copy is asynchronous and needs no round trip to a majority. A synchronous ACK that requires N verified copies (`required_copies`) costs N transfers, not an election |

### 5.6 Where a linearizable point is still needed

| candidate | does single-home + CAS suffice? | what consensus would add |
|---|---|---|
| one ref table per shard | **Yes.** One home serialises writes to its refs; CAS gives per-ref atomicity; no cross-ref order is promised | automatic failover of the home with no lost acknowledged write. Today failover needs a placement CAS, and a decision on whether the old home may have acknowledged a write the new home has not seen: **an open question** (criterion A2 below) |
| the event log's global `rev` (`event_log.rs`: one writer assigns rev 1, 2, 3 per table, gap-free, never reused) | **Yes, per table**: the table's writer is already a single home holding an exclusive lock (`event_log.rs`, "One writer"). The rev is a per-table counter, not an order across tables | a single total order **across** tables or across a failover. Needed only if a consumer reads two tables as one history. Owner decision |
| a cross-ref transaction (two refs move together) | **No.** Single-home CAS is per ref; refs on two homes cannot move atomically without a coordination step | an ordered commit or two-phase step for exactly these cases. Avoid by keeping data that must change together under one ref (a face keeps its table, rows and index under one ref) |
| the placement table itself (who is home for what) | **Mostly**: it is a ref like any other, moved by CAS, with one bootstrap home, which is a single point of failure | an ordered, replicated placement table with no single bootstrap node: the most natural place for an **optional** consensus component |
| unique-name allocation across nodes (keys, usernames) | **No** if two homes may both accept | a linearizable check-and-set; or route all writes for a name to one home by hash (single-home again) |

Decision for the owner, later: whether any of these is served by the `cluster/` Raft core as an *ordering component for that
point only* (most likely the placement table and, if wanted, cross-table event order), or by single-home + CAS. This document
does not decide it.

### 5.7 The `cluster/` crate stays

Nothing in `cluster/` or `sim/` is deleted or proposed for deletion. Its consensus core, durable log on `iotadb-log`
(`cluster/src/storage.rs`), history checker and deterministic simulator remain valid as the optional ordering component of 5.6.

`cluster/src/transport.rs` is **its own transport**: length-prefixed JSON over TCP, a shared secret on every message,
`MAX_MESSAGE` 8 MiB, optional TLS (`cluster/src/transport.rs:1-30`). If the crate is kept, its transport should be built on
`webfold-ai/transport` instead. That would change: peer identity (dial keys replace the shared secret, so a peer is known by
key and a leaked secret no longer admits anyone), discovery (gossip or `meshd` replace a static peer list), TLS and the crypto
provider (one provider selection shared with the faces, under the rules in `docs/FIPS.md`), and HTTP exposure (servelet). The
consensus messages and the log do not change. This is a proposal, not done.

### 5.8 Reconciling with `docs/PRODUCTION-ACCEPTANCE.md` section 5

That section says `src/gossip.rs`, `src/raw_sync.rs` and `src/placement.rs` are "none of these is distributed-database
clustering". That is **the acceptance author's judgement against a Raft-shaped definition of clustering, not the owner's
design.** Under this design those three are the data plane of the cluster, and what is missing is the durable placement index,
the ref home and CAS, the per-face merge function and the `receive` TOC check. The acceptance criteria this design needs in
place of a Raft history checker (all unmet today, none claimed):

* **A1 convergence after partition.** Two or more peers written independently across a cut link converge to identical chunk
  sets and identical ref values (after merge) once the link heals, in any delivery order, with duplicates.
* **A2 no acknowledged-write loss per ref.** For every ref, every write the home acknowledged is reachable from the ref's value
  after any single-node crash and any failover. Checked against an independent model of the acknowledgements, as `sim/` does
  for the journal. The failover case is where single-home + CAS may need the ordering component (5.6).
* **A3 chunk re-hash on receipt.** A chunk whose bytes do not hash to its name is refused and never stored; a manifest whose
  TOC segment is absent is refused (needs the `receive` fix).
* **A4 placement honours `required_copies` and `failure_domains`.** After placement and after a node loss, every blob has at
  least `required_copies` **verified** copies spread over the declared domains, or is reported under-protected
  (`ProtectionStatus`); a copy counts only after a re-hash.
* **A5 merge is idempotent, order-free on the data it merges, and never silently drops a write** (per-face merge function).

## 6. Garbage collection of unreferenced chunks

Today there is none (`rel_store.rs:22-24`): a rewritten or deleted set leaves its old chunk. Design, mark and sweep over
the journal's committed state:

* **Roots:** every ref's head version and the versions reachable through `parents` within a retention window; every hash in
  `rows`; every TOC segment hash; chunks named by a stream/event-log head.
* **Mark** from roots into a set of hashes; **sweep** deletes a chunk file only if it is unmarked **and** older than a grace
  period (default 1 h) so a writer that has fsynced a chunk but not yet appended its commit record is never swept.
* GC runs under the same writer exclusion as `seal`; it refuses to run if any root's chunk is missing (it must not "clean up"
  a corrupt store into a smaller corrupt store).
* Acceptance test (its own slice, after the vector slice): write, overwrite, delete; GC; reopen; every live answer identical
  and the unreferenced chunk files gone; control: the mutant that omits a root deletes a live chunk and the reopen test
  fails.

## 7. Migration of the existing journals (format unchanged until the owner approves)

* `rows.log` and `posting.log` and `events/<table>.log` **keep their on-disk format** and stay readable by the current
  code. No slice before the last two rewrites or deletes them.
* The move off the private journals is **dual-read, single-write per face, one face per slice**: on first start of the new
  version for a face, replay the old journal into the lake (chunks + commit record), write a marker `migrated-<face>` with
  the old journal's length and BLAKE3, and leave the old file untouched. If the marker is absent the old journal is
  authoritative; if present the lake is. A downgrade therefore still sees the old journal, which is stale by exactly the
  writes made after the marker: this is stated in the release notes of that slice, not hidden. Deleting an old journal is a
  separate, owner-approved step.
* Acceptance: a journal written by the **previous release's binary** (kept as a fixture) opens with the new binary and gives
  identical reads; the control opens a fixture with one flipped byte and must refuse.

## 8. Failure modes

| failure | behaviour required |
|---|---|
| crash after chunk write, before fsync | chunk may be torn: `seal` already replaces a wrong-length file (`lib.rs:7259-7266`); a right-length wrong-content chunk is caught by re-hash on read |
| crash after chunks, before commit record | chunks are unreferenced garbage; the write was never ACKed; reopen shows the old state |
| crash after commit record, before reply | the write is durable and visible after reopen; the client retries; idempotency keys (event log) or last-write-wins (rows) make the retry safe |
| corrupt chunk (bit rot, tamper) | read fails with a named error (hash mismatch); the face answers 500 for that key, never a wrong value; startup does not hide it |
| missing chunk referenced by a commit | refuse to open |
| seal fails (disk full, EIO) | roll back the in-memory index to the snapshot, return 500, nothing visible (`rel_store.rs:185`, `:217-220`) |
| two writers on one directory | exclusive lock as `event_log.rs` does (`<table>.lock`); lake-wide lock added in the journal slice; today `seal_to_dir` is last-writer-wins per index file (`lib.rs` comment at the ontology merge rule) |
| float in a decision | forbidden in new code: see section 11 for the vector face |

## 9. Slices and the acceptance test of each

Order fixed by the owner. **Slice 0 and slice 1 are written (each its own draft PR, stacked in that order) and have not been
built or run: the box job needs the owner's GO. The rest wait for the owner's go.**

Every slice carries the same five tests, in the style of `iotadb-server/tests/event_log_restart.rs` (real server process on
three free ports, `IOTADB_DATA_DIR` set, SIGKILL, restart on the same ports):

1. **restart-survives (SIGKILL)**: write through the HTTP/wire face, `kill -9`, restart, read back identical answers.
2. **RAM-only control that FAILS the same test** (`IOTADB_EPHEMERAL=1`): proves the test can fail.
3. **crash-between-write-and-fsync**: drive the write through the `durable_fs::FsOps` seam with a filesystem that fails or
   drops the sync; the write must not be ACKed and must not be visible afterwards (the `tests/snapshot_durability.rs`
   crash-image model is the exhaustive form). Control: `Defect::NoFileFsync` / `NoDirFsync` must make that checker report red.
4. **corrupt-chunk**: flip a byte in a stored chunk file; the read refuses (re-hash) and the face returns an error, not data.
5. **mutation control**: a cargo feature (`mutants`) plus a run-time env switch (`IOTADB_MUTANT=<name>`), so **one build
   serves every mutant**. With the feature enabled and `debug_assertions` off, the crate fails with `compile_error!`, so a
   mutant cannot ship in a release build (`src/mutant.rs`). Each mutant must turn the matching test red.

| # | slice | acceptance (beyond the five) |
|---|---|---|
| 0 | **S3 write-through** | `/s3` PUT, multipart complete and DELETE are sealed to `IOTADB_LAKE_DIR` with fsync before the ACK; a deleted object stays deleted after restart; a refused seal is a 5xx and nothing is visible; banner and docs say durable only for this |
| 1 | **vector** | exact `f32` bits of every vector as chunks (a TOC `Vec` segment is deferred, section 11); **ranking is today's ranking, unchanged**, so a differential test proves persistence alone: answers after reopen equal answers before the kill, and both equal today's in-memory `KdTree` answers on the same corpus; docs drop "vector is RAM-only" only for what the tests prove |
| 2 | column / fold | fold accumulators as chunks; `group_sum` totals identical after SIGKILL; order-free merge law (`streaming_law`) still holds on a reopened table |
| 3 | SQL tables | `CREATE TABLE` + `INSERT` over the Postgres wire survive SIGKILL (`psql`-compatible client in the test); schema and rows; DDL rollback on seal failure |
| 4 | stream | push/poll and consumer-group offsets survive; at-least-once preserved across a kill; chunked append stream with a head ref |
| 5 | Meilisearch | index settings and documents survive SIGKILL |
| 6 | journal of ref moves; GC; `receive` TOC check | sections 4, 5.1 and 6 |
| 7 | row and posting off private journals | section 7; dual-read fixtures |
| later, own measurement | integer-only vector ranking | not part of slice 1. Separate slice, baseline = slice 1's float ranking on the same held-out queries, recall@k and latency |

## 10. Slice 0 design: the S3 face writes through to the lake directory

Defect, from code (section 1): `put_object` (`s3.rs:371-406`), `complete_multipart_upload` (`s3.rs:607`), `create_bucket`
(`s3.rs:126`) and `delete_object` (`s3.rs:418`) mutate a `Versioned<Lorelake>` in memory and reply; nothing seals. The banner
prints `durable: Some(dir)` (`main.rs:366`).

A second defect found while designing the fix: **`seal_to_dir` cannot persist a DELETE.** Its refs file is the union of memory
and disk (`lib.rs:7466-7490`: "Refs ... get the fast-forward rule rather than a blind write"; a ref present on disk and absent
in memory is kept). So `delete_ref` followed by `seal_to_dir` leaves the ref on disk, and the object comes back on restart.
The union rule exists so that two writers sharing a directory do not erase each other (`lib.rs:7450-7456`). The S3 face is one
process holding the lake, so slice 0 adds a **single-writer seal mode with authoritative refs** (`seal_to_dir_authoritative_refs`,
the same function with the refs file written from memory), used only by the S3 face. Manifests and chunks stay a union (immutable).

* **Write path.** `Versioned::try_write` (new, `lib.rs`) runs the mutation on the private clone and **publishes only on `Ok`**.
  Each S3 mutation does: mutate the clone, seal the clone (chunks fsynced, directories fsynced, then the index files), return
  `Err` if the seal fails. The ACK is sent after `try_write` returns `Ok`; on `Err` the lake is not published, the client gets
  500, and a retry is safe (chunks are content-addressed, refs are CAS by `If-Match`).
* **Ordering and idempotence** are the lake's: chunks before the index that names them, the index before the ACK.
* **Stated costs and limits, not hidden.** (a) The seal rewrites `manifests`, `refs` and `notes` in full on every write, and
  walks every resident chunk (section 2.5): fine for the object counts this face serves today, wrong for millions of objects;
  the journal slice (6) removes it. (b) The seal runs inside the writer's critical section, so writes to the S3 face serialise
  behind an fsync, as `/rel/*` does. (c) A committed object's bytes stay resident in RAM after the seal (the lake does not evict
  to `backed`), and every `Versioned::write` clones the lake; large objects are therefore RAM-bound until eviction lands.
  (d) Multipart parts in flight are held in RAM until completion (`s3.rs:469-480`, stated there); an unfinished upload is lost on
  restart, which is correct (never ACKed as an object). (e) With `IOTADB_LAKE_DIR` unset the face is RAM-only and is named so
  (`router_ephemeral`); `IOTADB_ENABLE_S3=1` alone is the same.
* **Found on the box (2026-11-30):** `iotadb::http::router` already mounts `/s3` from `AppState.lake`, and the server's own `.nest("/s3", ..)` came after it and was shadowed, so the first slice-0 restart test saw the RAM-only demo lake. The server now loads the lake before building the router and passes it, with `s3_dir`, in `AppState`.
* **Banner and docs.** The banner prints `durable (writes sealed)` only when the directory is set; docs change only after the
  box tests are green.
* **Mutants (one build, `IOTADB_MUTANT`):** `s3-skip-seal` (ACK without sealing), `s3-union-refs` (use the union seal, so
  DELETE resurrects). The restart test must go red under each.

## 11. Slice 1 design (vector), for approval

* **State.** Replace `SharedVector = Versioned<HashMap<String, Vec<(u64, Vec<f32>)>>>` (`http.rs:78`) with a vector store that
  owns a `Lorelake` under `$IOTADB_DATA_DIR/lake/vector` and a ref `vec/<table>` per table. The RAM form is named
  `VectorStore::ephemeral()` at every call site, like `PostingStore::ephemeral()`.
* **Decision D1, decided by the coordinator (2026-11-30):** slice 1 stores the **exact `f32` bits** of every vector (lossless
  chunks, little-endian) and **keeps today's ranking** (`KdTree` over `f32`, rebuilt per query, `http.rs:603-640`). Answers are
  therefore identical, and a differential test (before and after reopen, and against today's in-memory `KdTree` on the same
  corpus) proves persistence independently of any ranking change. The "no float on decision paths" rule applies to **new**
  decision logic, not to storing the existing vectors; integer-only ranking is a separate later slice with its own measurement
  (section 9). This replaces the earlier draft's proposal to rank in Q16.16 integers.
* **Write path.** `ingest_vector` parses as today (`http.rs:579-590`) and appends the delta as one payload chunk
  (`[id u64 LE][dims u32 LE][dims x f32 bits LE]` repeated), then seals through `try_write` as in slice 0. The version is
  `append_indexed("vec/<table>", payload, [])` (first write `commit_indexed`). The reply is sent only after the seal returns.
* **TOC `Vec` segment: deferred.** The written slice files **no** TOC segment. While ranking is unchanged nothing would read
  one, and whether `QuantIndex`'s build path (`vector.rs:729`) is float-free is **UNKNOWN** (not read in full). The TOC-carrying
  shape of section 3 arrives with the slice that changes how vectors are searched.
* **Read path.** Queries rank over the in-memory table (`Vec<(u64, Vec<f32>)>` in ingest order, the same `KdTree` as today,
  `http.rs:603-640`). That table is a **cache rebuilt from the chunks at open**, every chunk re-hashed on the disk read path
  (`checkout` is all-or-nothing); the lake is the source of truth. This replaces the earlier draft's "read chunks per query".
  The dimension check (`http.rs:645-652`) stays.
* **Open.** `crate::open`, then for each `vec/<table>` ref: `checkout` the head version and decode. `load_from_dir` DROPS a
  version whose chunk is missing, and the ref with it (found while writing this), so the table would silently not be there;
  `VectorStore::open` therefore compares the loaded refs with the `refs` file as written and refuses to start on any `vec/` ref
  that was dropped, as on a corrupt chunk or an unparseable payload.
* **Mutants:** `vec-skip-seal` (ACK without sealing) and `vec-lossy-bits` (drop the low 16 bits when storing). Written as
  `src/vector_durable.rs` and `iotadb-server/tests/vector_restart.rs`; not run.

## 12. Verification: properties to check, per slice (tools not chosen here)

A separate worker plans the tooling (property tests, Lean models, UI and gate tooling). This section only lists the properties.

| slice | properties |
|---|---|
| all (chunk layer) | **put/get round trip:** `get(put(b)) == b`; `put` twice is a no-op; **re-hash on read refuses corruption:** any single-byte change to a stored chunk is detected and the read errors rather than returning bytes; a file named by hash `h` whose bytes do not hash to `h` is never served |
| 0 | after any acknowledged PUT/DELETE and a crash at any point of the seal, reopen shows exactly the acknowledged state (PUT visible, DELETE stays deleted); a seal that fails leaves the published lake unchanged; `If-Match` CAS never loses an acknowledged write under concurrent PUTs |
| 1 | reopen is the identity on `(id, f32 bits)` in ingest order; k-nearest after reopen equals k-nearest before and equals the in-memory `KdTree` oracle; ingest of the same payload twice yields the same chunk hash |
| replication (5) | **replicate converges:** for any set of peers and any delivery order with duplicates and drops that eventually heals, all peers hold the same chunk set and, after merge, the same ref values; a corrupted chunk in transit is refused and never stored; a manifest with a missing TOC segment is refused |
| merge (5.3) | **merge is idempotent** (`merge(x, x) = x`), **order-free on the data it merges** (`merge(a, b) = merge(b, a)` for the vector union), associative where the face claims it, and never drops an acknowledged write |
| refs (5.3) | **ref CAS never loses an acknowledged write:** for any interleaving of concurrent `(expected_old, new)` updates, every update the home acknowledged is an ancestor of, or equal to, the final value; a CAS with a stale `expected_old` is refused |
| placement (5.8) | after any placement and any single node loss, each blob has at least `required_copies` verified copies across the declared failure domains, or is reported under-protected |
| GC (6) | no live chunk is ever deleted (all roots reachable after sweep); an unreferenced chunk older than the grace period is removed; sweep refuses on a missing root |

## 13. Documentation fixes, from code (second commit of this PR)

Only sentences proved wrong in section 2 change; nothing is promoted: vector stays "RAM-only" everywhere until slice 1's tests
are green on the box, and `/s3` stays "half durable" until slice 0's are.

* `README.md`: rel-graph is durable; the event log face is durable; the stream (queue) face is RAM; S3 reads a sealed lake at
  start but its writes are not persisted yet.
* `iotadb-server/README.md` "Not durable yet": add the event log to the durable list, name the S3 write defect, split
  "event-stream".
* `docs/PRODUCTION-ACCEPTANCE.md` section 2 "The RAM-only faces": remove rel-graph; open item 5 likewise. Section 5 of that
  document is reconciled with this design in 5.8 above; that document is not edited for it in this PR.

## 14. Not done, not verified

* No cargo, docker or nix was run for anything in this PR or the slice PRs; no test result is claimed. Slice 0 and slice 1 are
  **written and not built**; they may not compile.
* Not read: `geo.rs`, `plan_api.rs` tests, `QuantIndex` internals, `cluster/src/node.rs`, `iotadb-log` internals, `meili.rs`
  beyond its type, `src/query_plan/` beyond its module doc, the three sibling repositories beyond their READMEs.
* GC retention window, the one hour grace period, the journal-record layout and hash-prefix sharding are proposals, not
  measurements.
* Owner decisions still open: the journal and migration marker design (section 7); whether the plan API's separate `ontology/`
  lake should join the one lake directory; last-write-wins versus a real three-way merge for rows (5.3); which, if any, of the
  5.6 points get the optional ordering component; the `cluster/` transport move to `webfold-ai/transport` (5.7).
