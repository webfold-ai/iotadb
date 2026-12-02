# iotaDB lake cluster operations (Item #11)

Scope: lake search federation, operating roles, live reload, manifest compaction,
and the ingest S3 transport. This is not replicated write consensus, a production
acceptance certificate, or Item #151 repository-wide consolidation.

Operately: `iotadb-production-fips-HWnkbJKZmf0kqaRgRby5G2`.

## Roles and authentication

`IOTADB_NODE_ROLE` accepts `all` (default), `ingest`, `query`, `coordinator`, or
`s3-gateway`; another value stops startup. The banner identifies the active role.

- `all`: existing routes and HTTP/RESP/PG behavior remain available.
- `ingest`: HTTP mutation methods outside `/lake/*`; no search/read routes.
- `query` / `coordinator`: GET/POST lake search and POST lake reload only.
- `s3-gateway`: `/s3` and `/s3/*` only.

Dedicated roles are HTTP-only: RESP and PG mix reads and writes and would otherwise
bypass the HTTP role policy. The final `FaceAuth` middleware still guards routes,
role refusals, and the fallback. Existing kleis tenant/scope checks and durable S3
sealing are unchanged. A role is an additional restriction, not authentication.

For fan-out set `IOTADB_CLUSTER_PEERS` to comma-separated HTTP(S) base URLs.
`IOTADB_PEER_TIMEOUT_MS` defaults to 2500 (must be positive).
`IOTADB_PEER_KEY_FILE` optionally names an owner-only regular credential file
(0600 or 0400; root-owned when the service runs as root). Tokens are never logged.
Without the file, no Bearer header is added; peer authentication is not bypassed.
Each peer needs its own kleis replica directory, not a shared exclusive store lock.

GET/POST `/lake/search` and `/lake/:collection/search` search locally and send
parallel peer POSTs carrying `X-Iotadb-Hop: 1`. Redirects are disabled. Any incoming
hop marker suppresses further fan-out. Results are score-descending, deduplicated
by canonical URL keeping the highest score, and truncated to the requested limit
(maximum 10000). Responses report `peers_queried`, `peers_responded`, and `warnings`.
Peer errors/timeouts do not discard healthy results. Local failure with no healthy
peer response returns 500 rather than disguising complete failure as an empty lake.
Scores are each peer's BM25 scores, not a cluster-wide recomputation of IDF.

## Live reload

Authenticated `POST /lake/reload` reloads `IOTADB_LAKE_DIR`, validates the candidate,
and atomically replaces the `Versioned<Lorelake>` snapshot. It returns
`refs_count` and `reload_ms`. Invalid/missing manifests, dangling/malformed refs,
or missing live chunks fail without replacing the healthy snapshot. Payload
hashes remain verified lazily on access; reload does not read the whole corpus.
Pinned readers retain their old Arc. Reload serializes with S3 snapshot writes.

`IOTADB_LAKE_WATCH_SECS` defaults to disabled; a positive integer enables a refs
content watcher using the same reload helper. It compares bytes, not just mtime,
and retries failed reloads on later ticks. Publish sealed batches before refs.

## Compaction (stop writers first)

```sh
iotadb-corpus-ingest --compact --out-dir /path/to/lake
```

This needs no `--input`. Stop ingest writers and discard/reload their old in-memory
lake snapshots before resuming. Compaction is not a concurrent-writer transaction.

Linear lexical shard ancestry is flattened into one parentless version per ref,
containing **every** live batch's data chunk and index TOC in original traversal
order. Dropping ancestors without collecting these segments loses documents.
Non-lexical histories, merge ancestry, and the ontology account version are kept.
No chunk is deleted, so existing pinned readers continue to work. Only orphan,
duplicate and consolidated intermediate manifest entries disappear.

Publication uses three independently fsynced phases through `durable_fs`:
1. Write the union of old and new manifests (temp, file fsync, rename, directory fsync).
2. Publish the new refs with the same durable sequence.
3. Prune manifests to the new reachable set with the same sequence.

Thus refs always have their manifests after a crash between publications; an
interrupted compaction can be retried. Fault-injection tests interrupt each rename.
The JSON report includes before/after line and byte counts.

## Bounded search and the CT 590 finding

Source inspection separates startup from query allocations: the existing disk
loader already backed chunks by filename without reading payload bytes. The old
search path nevertheless retained **all** historical LXS3 buffers, built all
segments' document-length caches, then decoded **every** metadata record into a
whole-corpus HashMap of strings. That explains a query working set much larger
than its requested three hits; startup's zero-copy backing did not bound search.

The new path makes two streaming LXS3 passes: accumulate global N/token/DF
statistics, then score one batch at a time using the existing BM25 implementation
and global statistics. This depends on the ingester's disjoint document-ID ranges.
Only top-k candidates survive between batches. Metadata is scanned chunk-by-chunk,
carrying incomplete TSV lines between chunks and decoding only selected IDs.
Metadata rows over 8 MiB are refused rather than allowing an unbounded carry buffer.

Query/coordinator nodes additionally use `load_search_from_dir`: a streamed
hash-to-line-offset index resolves only live heads/required ancestry, registers
only their chunk coordinates, and skips whole-lake ontology tables and orphan
blob directory walks. After compaction, lexical search opens only the flattened
heads. Before compaction, live batch ancestors remain required, not obsolete data.
`all` retains the general loader to preserve its mutable S3/ontology semantics,
but uses the same bounded query algorithm.

Working memory is proportional to the largest batch's index/postings/document
lengths, a metadata chunk plus one bounded row, top-k records, and manifest/chunk
coordinates—not the sum of all payloads or all document metadata. This is not an
absolute RSS/concurrency cap; query latency still includes two index passes and a
metadata scan. No new CT 590 RSS or production-corpus latency measurement is claimed.

## S3 endpoints

Endpoint prefixes (including `/s3` and nested prefixes) are included in both the
SigV4 canonical URI and the exact request path. Root-path R2 endpoints are unchanged.
Use `--s3-bearer-key-file` / `IOTADB_S3_BEARER_KEY_FILE` for an authenticated iotaDB
S3 endpoint, or `Config::bearer_key_file` / `Client::set_bearer_key_file` in code.
The HTTP Authorization field uses Bearer when configured; SigV4 date/hash fields
remain, but duplicate conflicting Authorization fields are never sent. Existing
SigV4-only credentials and `--s3-key-file` remain supported.

## Verification receipt (build box only)

Base: `3a1a12e54ac267a48b7e24d616729c669d88b3e8`, confirmed equal to GitHub main.
Commands ran one package at a time through `~/.claude/bin/box-run`, with
`CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_INCREMENTAL=0`.

| Command | Result |
| --- | --- |
| `cargo test -p iotadb --lib` | **1305 passed, 1 failed, 6 ignored**, exit 101 |
| `cargo test -p iotadb-server` | **66 passed, 0 failed, 1 ignored**, exit 0 (unit, integration and doc targets combined) |
| `cargo test -p iotadb --bin iotadb-corpus-ingest` | **2 passed, 0 failed**, exit 0 |
| `cargo build -p iotadb --bin iotadb-corpus-ingest` | exit 0 |
| `cargo clippy -p iotadb --lib --bin iotadb-corpus-ingest --message-format=json` | **0 errors, 166 library warnings, 0 CLI warnings**, exit 0 |
| `cargo clippy -p iotadb-server --all-targets --message-format=json` | **0 errors, 8 server-package warning diagnostics**, exit 0 |

Clippy counts are top-level `compiler-message` JSON diagnostics by package/target,
not a claim of warning-free code; `-D warnings` was not used. The server command
also repeats the 166 iotaDB library warnings, and both commands include 4 kleis
dependency warnings. No baseline-relative clippy delta is claimed.

The lone library failure is the untouched FIPS banner test
`fips::tests::the_banner_separates_module_identity_runtime_and_process_boundary`
(assertion expects `module-version-matches-cmvp=`). A separately archived copy of
**base main** rebuilt in the same controlled box target reproduces it: **0 passed,
1 failed, 1308 filtered**, exit 101. It is not silently fixed or counted as a pass.
No full-workspace, production load, flake/security, or FIPS acceptance claim is made.

Measured feature evidence:
- Multi-batch compaction: **15 → 3 lines**, **3364 → 1110 bytes**; all **5 documents**
  and exact BM25 results unchanged. Two shard heads plus the ontology account remain.
- Bounded fixture: **8 segment reads**, **407 peak index-buffer bytes** versus
  **1245 total index bytes**, **3 retained metadata records**; a **128 MiB sparse
  orphan**, its unreferenced version, and a whole-lake row table are not loaded.
  Scores match the existing combined BM25 searcher exactly, including mixed-case,
  repeated-term and absent-term checks in the scoring unit test.
- Actual CLI ingest/compact: **2 indexed documents**, **3 → 2 manifest lines**,
  **632 → 498 bytes**, both commands exit 0.
- Two real authenticated server processes: **2 disjoint .au hits**, **2 peers
  queried / 1 responded**, **1 offline warning**; hop requests query **0 peers**.
  Both search URL forms, reload refusal/healthy-snapshot retention, and watcher
  publication are tested. Dedicated coordinator rejects S3 writes.
- Authenticated `/s3` base-path publication: **12 requests** and successful refs
  listing; existing S3 restart/auth controls also pass. Unit coverage includes
  nested endpoint prefixes, root R2, owner-only credentials and header injection.
- Peer timeout and HTTP-error controls pass without failing a healthy local search.

The owned `/home/user-admin/factory/.target/bocaccio` target (2233 MiB) was
removed after tests using `find -mindepth 1 -delete` and `rmdir`. Clippy then
recreated a 368 MiB owned target, which was also removed; final `df -m /` reported
**28281 MiB available**. No foreign target/mirror was removed.
Temporary logs are retained only in the worker's own cache, not the commit.

Final debug-binary SHA256 receipts (recorded before deleting the target):
- `iotadb-server`: `fff270e475a343460aabcde09fe791a09ea04ca4706b17d69b2a6128b3d223b5`
- `iotadb-corpus-ingest`: `8dd289ee020ee237d2fd351640d0737d617f300968e66ce413eb9511ea6e41b6`

The immutable source head and PR URL are reported with completion. Only this
receipt/documentation changed after the final code tests and binary builds.
