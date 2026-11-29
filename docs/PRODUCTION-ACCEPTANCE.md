# iotaDB production acceptance — the feature matrix

*Every advertised feature, where it lives, what exercises it, and what that exercise actually
proved.*

Baseline: **`a5392c151af13e6dc3e8086d11ceab0440604987`** (2026-11-29) — the default branch this
work started from. The changes in flight are listed in §9.

## How to read the status column

| status | meaning |
|---|---|
| **run** | the named command was run in this session, against this baseline, and its exact result is in the cell |
| **written** | the test or gate exists in the tree but was **not** run in this session (no build-box slot; see §8) |
| **gap** | the feature is advertised and the source exists, but no test exercises the advertised claim |

**A gate that was not run is not a passed gate.** Every cell in this table that says *written*
is an open item, not a claim.

---

## 1. The faces

| feature | source | what exercises it | status |
|---|---|---|---|
| Row face (RESP2), durable | `src/resp.rs`, `src/resp_durable.rs` | `cargo test -p iotadb --lib` (91 `fn`s in `resp.rs`, 44 in `resp_durable.rs`); `iotadb-server/tests/event_log_restart.rs` (real process, SIGKILL) | written |
| Column / fold face | `src/http.rs` (`group_sum`), `src/sqlexec.rs` | `cargo test -p iotadb --lib` | written |
| Posting face (BM25), durable | `src/posting_durable.rs`, `bm25/` | `cargo test -p iotadb --lib`; `cargo test -p iotadb-bm25 --lib`; `iotadb-server/tests/posting_restart.rs` | written |
| Vector face (LSH) | `src/vector.rs`, `src/lsh.rs`, `src/matryoshka.rs` | `cargo test -p iotadb --lib` | written |
| Edge face (rel-graph), durable | `src/rel_store.rs` | `cargo test -p iotadb --lib`; `iotadb-server/tests/rel_restart.rs` | written |
| Event log face | `src/event_log.rs` | `cargo test -p iotadb --lib`; `iotadb-server/tests/event_log_restart.rs` | written |
| SQL face (Postgres wire) | `src/resp.rs` (`pg_serve`), `src/sqlexec.rs` | `cargo test -p iotadb --lib` | written |
| HTTP face | `src/http.rs`, `src/http_stack.rs` | `cargo test -p iotadb --lib` (the router's own tests over a real socket) | written |
| S3 face | `src/s3.rs`, `src/s3_loop.rs` | `cargo test -p iotadb --lib` | written — **and one known broken path**: `iotadb-corpus-ingest --s3-publish` cannot reach `/s3` end to end, because transport's `s3_loop` drops the URL path. Open. |
| Meilisearch-style face | `src/meili.rs` | `cargo test -p iotadb --lib` | written |
| Codeface (git tree, blobs, spans) | `src/codeface.rs`, `src/codeface_git.rs`, `src/codeface_spans.rs` | `cargo test -p iotadb --lib`; `tests/codeface.rs`, `tests/codeface_http.rs`, `tests/codeface_git_clone.rs`, `tests/codeface_spans.rs` | written |
| Ontology faces | `src/ontology/` | `cargo test -p iotadb --lib`; `tests/ontology_manifest.rs`, `tests/ontology_reflect_cli.rs` | written |
| Memory / episodic | `src/memory/` | `cargo test -p iotadb --lib` | written |
| Search fusion and planning | `src/query_plan/` | `cargo test -p iotadb --lib` | written |

## 2. Durability, transactions, recovery

| feature | source | what exercises it | status |
|---|---|---|---|
| The journal (CRC framing, fsync policies, torn-tail recovery) | `iotadb-log/` | `cargo test -p iotadb-log --lib` → **74 passed, 0 failed, 12 ignored** | **run** |
| The journal's property checkers (R1–R6, G14) with their mutants | `iotadb-log/src/properties.rs` | the same command | **run** (74 passed) |
| Restart-survives, with a control that fails on the in-memory version | `iotadb-server/tests/event_log_restart.rs` | `cargo test -p iotadb-server --test event_log_restart` | written |
| Durable row store | `src/resp_durable.rs` | `cargo test -p iotadb --lib` | written |
| Durable posting store | `src/posting_durable.rs` | `cargo test -p iotadb --lib`; `iotadb-server/tests/posting_restart.rs` | written |
| Durable relation store | `src/rel_store.rs` | `iotadb-server/tests/rel_restart.rs` | written |
| Durable lake | `src/lib.rs` (Lorelake), `src/s3_loop.rs` | `iotadb-server/tests/lake_restart.rs` | written |
| Snapshot durability (crash between write, fsync and rename) | `src/durable_fs.rs` | `tests/snapshot_durability.rs` | written |
| Cross-process store visibility | `tests/store_cross_proc.rs` | `cargo test -p iotadb --test store_cross_proc` | written |
| Backup and restore | — | — | **gap**: no backup/restore rehearsal exists. Open. |
| Rolling upgrade / version compatibility | — | — | **gap**: no compatibility gate exists. Open. |

### The RAM-only faces — a production blocker

The server build holds these in memory: **column/fold, vector, stream, S3, Meilisearch,
rel-graph and SQL** (`README.md`, "Durable faces now"). Their code is tested in process, but a
restart loses them. Making them durable is a production blocker for "all features done"; it is
**not** in this session's scope, and it is listed as open in §9.

## 3. Versions, merge, CRDT

| feature | source | what exercises it | status |
|---|---|---|---|
| Versioned store (`Versioned`), branch and merge | `src/lib.rs` | `cargo test -p iotadb --lib` | written |
| Content-addressed chunks (BLAKE3) | `src/lib.rs` (`chunk_hash`, `ChunkStore`) | `cargo test -p iotadb --lib` | written |
| CRDT / conflict resolution | `src/ontology/conflicts.rs`, `src/memory/` | `cargo test -p iotadb --lib` | written |

## 4. The faces' wire protocols and their authentication

| feature | source | what exercises it | status |
|---|---|---|---|
| Face authentication (kleis keys, scopes, tenants) | `iotadb-server/src/face_auth.rs` | `iotadb-server/tests/face_auth_e2e.rs`, `face_auth_lake.rs` | written |
| Credential plane | `auth/kleis/` | `cargo test -p kleis --lib` | written |
| Tenant isolation | `auth/kleis/src/tenant.rs`, `iotadb-server/src/face_auth.rs` | the same | written |
| **TLS on the remote faces** | `iotadb-server/src/tls.rs`, `src/resp.rs` (`serve_tls`, `pg_serve_tls`), `src/http_stack.rs` (`serve_tls`) | the server's integration tests | **written in this session** — see §9; the faces had **no TLS at all** before |
| **FIPS 140-3 mode** | `src/fips.rs`, `build.rs` | `cargo test -p iotadb --lib` (the `fips` module's tests); `cargo build --release -p iotadb-server --features iotadb/fips` | **written in this session** — 12 unit tests passed in an isolated crate before the module was extended; the extended module is **not yet run** |

## 5. Replication, sharding, clustering

| feature | source | what exercises it | status |
|---|---|---|---|
| **Database clustering** | — | — | **gap**: there was none. The server's README said so. `src/gossip.rs` is a gossip transport for the stream face (no total order, no durability); `src/raw_sync.rs` is a lake chunk-sync client; `src/placement.rs` is a read-only placement model. **None of these is distributed-database clustering.** |
| Cluster (new) | `cluster/` (this session) | `cargo test -p iotadb-cluster --test deterministic`; `--test multi_node` | **written in this session, not run** |
| The consensus core | `cluster/src/core.rs` | the deterministic tests | written |
| The independent history checker | `cluster/src/checker.rs` | the deterministic tests | written |
| The durable replicated log (on `iotadb-log`) | `cluster/src/storage.rs` | the deterministic tests | written |
| The multi-process transport with wire authentication and TLS | `cluster/src/transport.rs`, `cluster/src/node.rs` | `cluster/tests/multi_node.rs` | written |
| Vector clustering (LSH) — **not** database clustering | `src/lsh.rs`, `src/vector.rs` | `cargo test -p iotadb --lib` | written |
| Sharding | `src/query_plan/`, `src/ontology/plan.rs` | `cargo test -p iotadb --lib` | written |

### What the cluster does not yet do

It is a real consensus core with a durable log, a transport and a multi-process test, but it is
**not yet the server's write path**: the server's row face still writes to its own journal. The
coordinator's requirement — "the actual iotadb-server request/commit/apply/response path to use
replicated durable state" — is **open**. So are: a client-invocation-history checker (the
checker reads replica logs, not client histories), joint-consensus membership, and the
per-endpoint consistency statement.

## 6. The deterministic simulation

| feature | source | what exercises it | status |
|---|---|---|---|
| The journal's own property checkers with mutants | `iotadb-log/src/properties.rs` | `cargo test -p iotadb-log --lib` | **run** (74 passed) |
| Seeded, replayable simulation with a virtual clock, fault schedules, an independent state model, zero-acknowledged-loss checking and seed minimisation | `sim/` (this session) | `cargo test -p iotadb-sim` | **written in this session, not run** |
| Caretaker `.txtar` scenarios (the caretaker-harness parser is reused as a dev-dependency) | `sim/scenarios/*.txtar` | the same | written |

## 7. The proofs

| feature | source | what exercises it | status |
|---|---|---|---|
| The BM25 specification | `docs/proof/S1-BM25-SPEC.md` | — | a document |
| The Lean model, the Charon/Aeneas extraction, the axiom audit and the receipt gate | — | — | **gap**: iotaDB has no `proofs/` tree. The reusable pattern is wirefold's (`proofs/{PINS,RECEIPT,extract,lean,runner}`, 15 theorems, receipt gate in `cargo test`), at wirefold main `75d43ff`. Open. |
| The apeiron dependency's own extraction | `apeiron` at `85b404b8` | — | **stale, and not iotaDB's to fix**: the item-41 worker reports that `proof/ApeironWord.lean` at iotaDB's pin is byte-identical to `origin/main` but was generated from `848a4ea7`, i.e. it does not reflect the later Rust changes. Byte identity is not fresh execution-refinement evidence. iotaDB must **repin to the eventual proof-checked immutable revision after the owner merge**, and must not treat the current extraction as fresh. Open; no renamed apeiron API is used by iotaDB. |

## 8. The gate itself

`scripts/production-acceptance.sh` is the entry point: one command per gate, the exact command
and exit code recorded in a receipt, a non-zero exit if any gate failed and a distinct exit
code if any gate was skipped.

| what | when | result |
|---|---|---|
| `cargo metadata --locked --format-version 1` | this session, at the baseline | **exit 0** — the lockfile was current at `a5392c1` |
| `cargo metadata --format-version 1` (after this session's dependency additions) | this session | **exit 0**; the lock gained `rustls-pemfile 2.2.0` and `servelet-tls 0.1.0` |
| `cargo test -p iotadb-log --lib` | this session | **74 passed, 0 failed, 12 ignored** |
| The FIPS module's unit tests, in an isolated crate | this session | **12 passed, 0 failed** (the module's first revision; it has since been extended with the module-version check, the credential-plane provider and the transport decision — **not yet run**) |
| Every other gate | — | **not run**: no build-box slot (queued behind the dev-stack refresh, Home paths11, the Terra release checkpoint, the QA3 retry and the engine module-loader), and the local cargo lane gate was closed for the whole session |

## 9. What this session changed, and what is still open

### Changed (in the worktree, not merged)

1. **`src/fips.rs`** (new) + **`build.rs`** (new) + the `fips` cargo feature: the FIPS 140-3
   mode. The mode vocabulary is three words and an unknown value is an error; `required` checks
   the module's exact version against NIST CMVP certificate #5595, the module's approved-mode
   indicator, the module's self-tests, the provider's `fips()` marker, the approved-algorithm
   policy (enforced by filtering the provider's suites and groups), the credential plane's
   provider, and that no remote face is served in plaintext. `build.rs` fails the build when the
   module crate is not the version the certificate covers.
2. **`auth/kleis`**: the hand-written SHA-256 is gone — the credential plane hashes with
   RustCrypto's `sha2` through a new provider seam (`auth/kleis/src/crypto.rs`), and in FIPS
   mode with the module's own SHA-256 and DRBG.
3. **`iotadb-server`**: TLS for the HTTP, RESP2 and PG faces (`tls.rs`, `serve_tls`,
   `pg_serve_tls`), the fail-closed startup gate, and a banner that states the transport.
4. **`cluster/`** (new crate): the consensus core, the durable replicated log on `iotadb-log`,
   the independent history checker, the deterministic simulator with cuttable links, the
   transport with wire authentication and TLS, and the multi-process test.
5. **`sim/`** (new crate): the seeded, replayable simulation with fault injection over a real
   file, the independent state model, the zero-acknowledged-loss check, the delta-debugging
   minimiser and the caretaker `.txtar` scenarios.
6. **`docs/FIPS.md`** (new) and this document.

### Open

| # | item | why it is open |
|---|---|---|
| 1 | every gate except the two that ran | no build-box slot; the local lane gate was closed all session |
| 2 | the server's write path on replicated state | the cluster exists; the server does not use it yet |
| 3 | the client-invocation-history checker | the checker reads replica logs |
| 4 | joint-consensus membership | the membership change is single-server (Raft §6) |
| 5 | the RAM-only faces' persistence | column/fold, vector, stream, S3, Meili, rel-graph, SQL |
| 6 | backup/restore and recovery rehearsal | no such gate exists |
| 7 | rolling upgrade compatibility | no such gate exists |
| 8 | the `proofs/` tree (S1 BM25, S2 journal fold) | not written in this session; wirefold's pattern is the template |
| 9 | the apeiron repin | wait for the item-41 proof-checked revision and the owner merge |
| 10 | `iotadb-corpus-ingest --s3-publish` | transport's `s3_loop` drops the URL path |
| 11 | the `docs/NIX.md` gate table | it records the 2026-10-23 state (fmt, clippy, doc, deny, audit red); it must be re-measured, not quoted |
