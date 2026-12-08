# Corpus explorer and native ontology HTTP API

All routes are mounted before the final HTTP authentication and node-role gates. They require the existing `iotadb:access` scope; no additional unauthenticated listener or storage engine is introduced.

## Corpus

- `GET /lake/stats` and `/lake/:collection/stats`: document, host, registrable-domain, suffix, shard, reachable-manifest and lexical-index byte totals.
- `GET /lake/domains?tld=.gov.au&q=bom&prefix=&sort=pages_desc&limit=50&offset=0`: domain aggregates with capped host/title/URL samples; `domain_asc` is also supported.
- `GET /lake/pages?domain=csiro.au&host=&path_prefix=/en/&q=&limit=50&offset=0`: URL-ordered metadata, excerpts and up-to-three-level path-prefix counts. Page `q` is a case-insensitive metadata substring; use `/lake/search` for BM25.
- Existing GET/POST `/lake/search` accepts `domain` and `tld` (also `host` and `path_prefix`). Native BM25 applies metadata membership **before** top-k and preserves global shard corpus statistics; it does not filter an already truncated candidate list.
- `POST /lake/transform`: source slice (`query` uses native BM25), then ordered `filter`, `dedupe`, `extract_regex`, `project`, `group_by` operations. Grouping produces the selected field and `count`. Export formats are JSON, JSONL, CSV and Markdown, returned with structured rows, columns and `exported_text`.

Catalog warming is asynchronous: startup schedules a background blocking worker and proceeds to bind the listeners without awaiting a metadata scan. `/lake/search`, `/lake/pages`, `/lake/reload`, `/readyz`, `/metrics`, `/version` and `/ontology/v1/*` do not depend on catalog completion. Before the first completed snapshot, stats/domains return HTTP **503** with `{"status":"warming","message":"...","retry_after_seconds":2}` and `Retry-After: 2`, never fabricated zero totals.

Explicit reload, the lake watcher and ref-head changes schedule background refreshes while browsing retains the previous completed snapshot. Concurrent reloads are coalesced into the latest pinned lake snapshot, without requiring another request to trigger publication. No metadata scan holds the catalog-state mutex; only snapshot publication does. Only reachable shard metadata is scanned, one chunk and one TSV row at a time; corpus bodies are never loaded. Australian second-level namespaces and state namespaces, including state education/government suffixes and direct `.au`, are recognized.

Federation uses configured cluster peers and the existing peer-key file. Any `X-Iotadb-Internal-Hop` or legacy `X-Iotadb-Hop` suppresses further scatter. Counts sum across shards and compact host-fingerprint sets union per domain. A warming/capacity-limited peer propagates a structured 503 instead of pretending its counts are zero. Browse results expose peer failures; transforms and materialization refuse a partial source if a peer is unavailable. Peers are queried sequentially to bound simultaneous response storage.

### Explicit capacity limits

- 16 peers; `IOTADB_CATALOG_MAX_DOMAINS` defaults to **2,000,000**, and `IOTADB_CATALOG_MAX_HOSTS` defaults to **4,000,000**, per catalog including merged catalogs. Positive integer overrides permit tighter site-specific budgets; missing/invalid/nonpositive values use the defaults.
- Four collection caches, one concurrent background build and two concurrent catalog requests; additional requests return structured 503 `busy` with retry guidance.
- Each domain retains a deduplicated set of **64-bit BLAKE3 host fingerprints**, not full strings for every host. At most three sample hosts, titles and URLs are retained per domain. Sample titles are capped at 96 UTF-8 bytes and sample URLs at 256 UTF-8 bytes; host names are at most 253 bytes.
- Page/domain limit 2,000; local page window 10,000; federated `offset + limit` at most 2,000. Domain offset at most 10,000.
- At most 10,000 distinct path-prefix counters per page slice; narrow a slice if this is exceeded.
- Filtered BM25 retains at most two million matching document IDs per metadata batch (at most 16 MiB allocated ID storage).
- Transform body 128 KiB, 32 operations, 64 projected fields, 16 MiB exported text. Regex patterns 1,024 bytes, nesting 32, compiled/DFA budgets 1 MiB; Rust's regex engine avoids backtracking.

Catalog capacity exhaustion **never refuses or terminates server startup**. It logs an explicit warning and records a failed catalog state; stats/domains return HTTP **503** with `status: "capacity_exceeded"` (no truncated aggregate totals). Search, pages, metrics, ontology and other unrelated routes remain available. An explicit reload retries the catalog even if ref heads are unchanged. Non-capacity build failures similarly return structured 503 `failed`.

### Memory profile

Each unique host contributes an eight-byte fingerprint payload plus ordered-set node overhead, instead of a host string and its allocation. At the default four-million-host ceiling, raw fingerprint payload is **32,000,000 bytes**; this is not total process RSS. The compactness regression builds 10,000 long, distinct subdomains of one domain and checks 10,000 eight-byte host keys with just three retained host strings and byte-bounded sample text. Fingerprint unions assume no 64-bit collision; they are deterministic across peers, but not a mathematical collision-free identity representation.

Completed snapshots are shared by `Arc`, so local browsing does not clone whole catalogs. A federated merge uses copy-on-write, and a refresh temporarily retains the previous completed snapshot plus its replacement. Builds are serialized, pending reloads retain at most one latest lake pin per collection, and catalog requests are admission-limited. Domain strings, map/set nodes, samples, merged peer responses and multiple collection snapshots add memory beyond the fingerprint payload. Full-corpus RSS and latency still require deployment measurements; no claim of a measured live-cluster footprint is made.

## Ontology

`/ontology/v1/ontologies` supports listing and create/update; `/:id` gives details; `/:id/materialize`, `/entities`, `/relations` and `/export` provide extraction, browsing and export.

The adapter uses native `Ontology`, object/link/property definitions, `Entity`, `Relationships` and `OntologyStore` (the existing lake). API documents and typed native schema/entity/relationship rows are sealed under `<IOTADB_DATA_DIR>/ontology/` before acknowledging writes. A failed write leaves the in-process snapshot unchanged. Without a data directory, the server's existing explicit ephemeral opt-in provides RAM-only state.

Extraction is deterministic:

- `domain_site_pages` creates domain, host and page identities using the requested entity type.
- `regex_entity` creates identities from capture group one, or the full match when no capture exists; at most 32 matches per page/rule.
- `keyword_topic` matches the selected metadata field against `pattern` (or `label`) case-insensitively.
- Optional link types connect source-page-coincident entities only when their endpoint types match the declared schema. Repeating materialization does not duplicate entities, links or provenance.

Identities use the native canonical-key encoder. Provenance includes clickable source URLs, titles and capture timestamps. JSON export includes schema and instances; `owl` and `turtle` return native Turtle OWL schema plus instance/property/relationship/provenance triples in `exported_text`.

Ontology limits: 100 ontologies, 64 object types, 128 link types, 16 rules per request, 2,000 source pages, 20,000 entities and 50,000 links per ontology, 100,000 entity-provenance associations. Definitions and materialization requests are capped at 128 KiB. This version uses synchronous sealing on a blocking worker and a serialized writer; concurrent multi-process writers to the same ontology directory are not supported.

## Verification receipt (initial PR revision; async follow-up receipt below)

Operately task: `item-11-corpus-explorer-YfL4QpAdDynxYpZVxLHNG`.
Base fetched and matched to GitHub: `c3cfe643fa4927cc3fdd7fd2d126bce6139f1180`.
All Cargo commands ran through `box-run` on the build box, with debug symbols and incremental builds disabled, using `sh .box_ci.sh`:

- Engine corpus-ingest unit tests: **27 passed**, including membership-before-top-one regression.
- Native BM25 unit tests: **15 passed**.
- Server library tests: **34 passed**.
- Live-process integration tests: **4 passed**. These cover two live peers, domain/host unions, Australian suffixes, page pagination/path-prefix counts, reload refresh, BM25-backed transforms/all exports, non-loopback 401s on every new route, all ontology extraction kinds, typed links/provenance, idempotence, SIGKILL/restart persistence and schema/instance exports.
- The explicit RAM-only negative control loses its ontology on SIGKILL/restart, so the durable survival assertion cannot pass on an ephemeral implementation.
- Clippy on both touched crates and the server binary/integration test: exit 0, zero errors. Existing repository warnings remain.
- Tested server SHA-256: `83cd1ffc2899eaf996fe61639bfc5c69e9164ba0f2c7e18254149300371082cb`.
- Owned build target: **1,891 MiB**, below the 6 GB limit; removed after validation with `find <owned-target> -mindepth 1 -delete && rmdir <owned-target>`.
- Final build-box `df -m /`: 722,051 MiB total, 681,962 MiB used, **9,668 MiB available** (99% used). Other lanes share this filesystem.

### Repaired findings during acceptance

1. Native entity IDs initially rejected URL path delimiters. The failing materialization fixture reproduced this with `invalid entity identity`; routing labels through native `canonical_key` fixed it, and the complete restart lifecycle now passes.
2. A reload fixture incorrectly attempted to replace existing shard heads with unrelated histories; the durable seal correctly preserved disk heads under its fast-forward rule. The corrected fixture adds a new reachable shard and proves catalog refresh (six to seven federated documents).
3. The first export assertion expected a prefixed OWL class spelling, while the native exporter emits full IRIs. The corrected assertion checks the actual OWL class IRI; instance class/link IRIs now align with the native schema namespace and provenance retains real HTTP URLs.
4. Post-top-k metadata filtering could miss a matching low-ranked domain. The implementation was moved into native BM25 before truncation; the new top-one negative-selection regression passes without a private ranker.

No live Lorelake CT was accessed or changed. Full-corpus memory/latency, GUI/API consumer integration and deployment are not measured by these loopback fixtures.

### Async/live-scale follow-up

Owner review identified two deployment defects in the initial revision: the fixed 50,000-domain/100,000-host ceiling would refuse a larger live corpus, and synchronous warmup would postpone listener binding throughout the cold metadata scan. Both are repaired by the background snapshot state machine and non-fatal configurable capacities described above. Targeted regressions hold the build slot closed while a live HTTP search listener serves requests, check explicit first-build `warming` responses and uninterrupted old snapshots, verify queued reload publication without another client request, and start real server processes with separate domain/host limits of two while unrelated APIs continue operating.

The first verification attempt could not reach build-box SSH within the helper's eight-second timeout, which misleadingly surfaced as `free=0`; no local build or disk-threshold override was used. Following coordinator guidance, a 25-second/three-attempt SSH probe succeeded and measured 9,443 MiB available; the normal `box-run` path then succeeded. This was a connectivity/probe-reporting issue, not evidence of a full disk.

Final follow-up acceptance used the unchanged `sh .box_ci.sh` on the build box, with `CARGO_BUILD_JOBS=4`, `CARGO_INCREMENTAL=0` and `CARGO_PROFILE_DEV_DEBUG=0`: **83 tests passed** (27 corpus-ingest, 15 BM25, 36 server library, five live-process integration), including all original 80 tests. Both clippy invocations exited zero, with no errors; repository warnings remain. The new live-process capacity regression covers both environment variables separately and confirms search/pages/ontology/health/metrics/version/reload remain available at a configured cap of two.

Tested server SHA-256: `96f0657dae3efa577408f83e34174e658239fa828e0b4e9902ff51cff0950105`. The owned target reached **1,880 MiB** and was deleted after acceptance. Final `df -m /`: 722,051 MiB total, 679,270 MiB used, **12,360 MiB available** (99% used). No local Rust builds, live CT changes, deployment or PR merge occurred.
