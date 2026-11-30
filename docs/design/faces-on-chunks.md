# iotaDB: every face persists through the one chunk store (Lorelake)

**Status: DESIGN FOR OWNER APPROVAL. No code in this PR.** Owner direction, 2026-11-30: "we already have object storage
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

This replaces `seal_to_dir`'s whole-index rewrite with an O(record) append, and it is the missing piece that lets the
cluster crate treat "the log" and "the data" as separate things (section 5). It is **not in slice 1**: slice 1 uses
`seal_to_dir` exactly as `DurableRel` does, states its cost, and is replaced when the journal-of-ref-moves slice lands.
The journal's on-disk format does not change (section 7).

## 5. Replication for the cluster crate (`cluster/`)

`cluster/src/storage.rs` is a durable replicated log on `iotadb-log` (`DiskStorage`, `:55`); `docs/PRODUCTION-ACCEPTANCE.md`
section 5 records that the server's write path does not use it yet. With faces on chunks the replicated payload becomes
small and uniform:

* **Replicate the commit records** through the consensus log (a record is a few hundred bytes: ref moves, index entries).
  Total order and the ACK (majority durable) are then the existing cluster properties.
* **Fetch chunks by hash.** A follower applying a commit record asks any peer (or the S3 store) for each chunk hash it
  lacks, and **re-hashes on receipt** (`s3_loop::verify_chunk`, `s3_loop.rs:1719-1731`: refuses on mismatch), exactly as
  `s3_loop::replicate` (`s3_loop.rs:1462`) already does. Idempotent: refetching is harmless. A follower may apply the
  record only after every referenced chunk is local and verified.
* Nothing face-specific crosses the wire. A new face needs no new replication code.

Not claimed: this design does not change the consensus core, and it does not make the cluster crate the server's write
path (that is open item 2 in `docs/PRODUCTION-ACCEPTANCE.md` section 9). `s3_loop`'s ref update is last-writer-wins when the
store lacks compare-and-swap (`s3_loop.rs:93-97`); a replicated ref must come from the consensus log, not from that path.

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
| float in a decision | forbidden in new code: see decision D1 for the vector face |

## 9. Slices and the acceptance test of each

Order fixed by the owner. **Only slice 1 is in progress; the rest wait for the owner's go.**

Every slice carries the same five tests, in the style of `iotadb-server/tests/event_log_restart.rs` (real server process on
three free ports, `IOTADB_DATA_DIR` set, SIGKILL, restart on the same ports):

1. **restart-survives (SIGKILL)**: write through the HTTP/wire face, `kill -9`, restart, read back identical answers.
2. **RAM-only control that FAILS the same test** (`IOTADB_EPHEMERAL=1`): proves the test can fail.
3. **crash-between-write-and-fsync**: replay the write's syscall trace into crash images with the `durable_fs::FsOps` seam
   (the `tests/snapshot_durability.rs` model); an un-fsynced write must not be ACKed as durable. Control: `Defect` that omits
   the fsync must make the checker report red.
4. **corrupt-chunk**: flip a byte in a stored chunk file; the read refuses (re-hash) and the face returns an error, not data.
5. **mutation control**: a cargo feature (`mutants`) plus a run-time env switch (`IOTADB_MUTANT=<name>`), so **one build
   serves every mutant**. With the feature enabled and `debug_assertions` off, the crate fails with
   `compile_error!` so a mutant cannot ship in a release build. Mutants for slice 1: skip-fsync-before-ACK; skip chunk
   re-hash on read; ACK-before-seal; drop the Vec segment from the TOC. Each must turn the matching test red.

| # | slice | acceptance (beyond the five) |
|---|---|---|
| 1 | **vector** | vectors as exact-bit chunks + TOC `Vec` segments per ingest delta (`append_indexed`); reopen gives the **same nearest-neighbour answers** on a fixed corpus (same ids, same order, k=1,5,10) as before the kill; ingest is not ACKed until its chunks and the seal are fsynced; docs drop "vector is RAM-only" only for what these tests prove |
| 2 | column / fold | fold accumulators as chunks; `group_sum` totals identical after SIGKILL; order-free merge law (`streaming_law`) still holds on a reopened table |
| 3 | SQL tables | `CREATE TABLE` + `INSERT` over the Postgres wire survive SIGKILL (`psql`-compatible client in the test); schema and rows; DDL rollback on seal failure |
| 4 | stream | push/poll, consumer-group offsets survive; at-least-once preserved across a kill; chunked append stream with head ref |
| 5 | Meilisearch + S3 write path | index settings and documents; `/s3` PUT survives SIGKILL (fixes section 2.3) |
| 6 | journal of ref moves; GC | sections 4 and 6 |
| 7 | row and posting off private journals | section 7; dual-read fixtures |

## 10. Slice 1 design (vector), for approval

* **State.** Replace `SharedVector = Versioned<HashMap<String, Vec<(u64, Vec<f32>)>>>` (`http.rs:78`) with a vector store
  that owns a `Lorelake` under `$IOTADB_DATA_DIR/lake/vector` and a ref per table `vec/<table>`. Name the RAM form
  `VectorStore::ephemeral()` at every call site, like `PostingStore::ephemeral()`.
* **Write path.** `ingest_vector` parses (as today, `http.rs:579-590`), builds the delta's payload bytes (little-endian
  `id: u64`, `dims: u32`, raw `f32` bits) and its `Vec` segment, calls `append_indexed("vec/<table>", payload, [segment])`
  (first write: `commit_indexed`), then `seal`; on seal error roll the lake back to the pre-write clone and answer 500
  (`rel_store.rs:185-220` is the pattern). The reply is sent only after the seal returns.
* **Read path.** `nearest` / `k_nearest` pin a `Versioned` snapshot, take candidates from the TOC segments (union), and
  rerank from the exact payload chunks, each re-hashed on the disk read path. The existing per-table dimension check
  (`http.rs:645-652`) stays.
* **Open.** `load_from_dir`, then for each `vec/<table>` ref verify every chunk and segment named by the head version
  exists; refuse to start otherwise.
* **Cost, stated.** One seal per ingest request rewrites `manifests`/`refs`/`notes` (section 2.5). Batch the NDJSON body
  into one commit (it already is one request).

### Decision D1 (needs the owner): no float on decision paths

The current decision paths are float: `KdTree` over `f32` (`http.rs:603-640`) and `LshIndex` band codes in `f64`
(`lsh.rs:46-71`). New code must not add a float decision. Proposal, in order of preference:

1. **Store exact `f32` bit patterns (lossless storage is not a decision), and decide in integers**: convert each `f32` to
   `i32` Q16.16 by integer bit manipulation (sign/exponent/mantissa, saturating), rank by squared distance in `i64`, tie-break
   by id. The RAM-only control uses the same integer path so "same answers after reopen" compares like with like. Cost: answers
   may differ from today's float `KdTree` in near-ties; that is a documented behaviour change, measured on a fixed corpus
   with the float result as the stated baseline (recall@k and latency, same held-out queries).
2. Keep float ranking and say so in the PR: not recommended, it contradicts the rule.

Whether `QuantIndex`'s build path is float-free is **UNKNOWN** (`vector.rs:729-1372` was not read in full); slice 1 reads it
first, and if it is not float-free the `Vec` segment holds a deterministic integer sign-projection code (new, small, in this
crate) instead of a `QuantIndex` code.

## 11. Documentation fixes, from code (second commit of this PR)

Only sentences proved wrong in section 2 change; nothing is promoted: vector stays "RAM-only" everywhere until slice 1's
tests are green on the box.

* `README.md`: rel-graph is durable; the event log face is durable; the stream (queue) face is RAM; S3 reads a sealed
  lake at start but its writes are not persisted yet.
* `iotadb-server/README.md` "Not durable yet": add the event log to the durable list, name the S3 write defect, split
  "event-stream".
* `docs/PRODUCTION-ACCEPTANCE.md` section 2 "The RAM-only faces": remove rel-graph; open item 5 likewise.

## 12. Not done, not verified

* No code and no build, test or benchmark was run for this document. No number here is a measurement except the two cost
  figures quoted from `rel_store.rs:26-27`, which are the author's, unreproduced.
* Not read: `geo.rs`, `plan_api.rs` tests, `QuantIndex` internals, `cluster/src/node.rs`, `iotadb-log` internals,
  `meili.rs` beyond its type. Cells above say **UNKNOWN** where that matters.
* GC retention window, the 1 h grace period and the journal-record layout are proposals, not measurements.
* The owner's decisions needed: D1 (section 10); the migration marker design (section 7); whether the plan API's separate
  `ontology/` lake should join the one lake directory (it is already Lorelake; the question is one directory vs two).
