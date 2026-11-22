# iotadb competitive parity contracts

The comparison boundary. A peer adapter may change transport; it may not remove a
required field, silently drop a malformed record, or lose acknowledged data across a
crash. Five contracts: **log-search** (iotadb posting face ↔ Quickwit), **metrics**
(iotadb column face ↔ VictoriaMetrics), **authz-check** (iotadb edge face ↔ OpenFGA),
**catalog-ops** (Lakekeeper — capability-gap reference, not a parity check; iotadb has
no native catalog face yet), **robustness/durability** (all four).

## C1 — Log-search parity (posting face ↔ Quickwit)

Fixture: `fixtures/logs.ndjson` — 1,000,000 synthesized structured log lines
(`{"ts": <unix_ms>, "level": "info|warn|error", "service": <8 services>, "request_id":
"req_<hex16>", "msg": <template with injected needles>}`), SHA-256 pinned in
`fixtures/MANIFEST.json`. Deterministic generator: `scripts/gen_logs.py --seed 42`.

Quickwit wire (the reference contract):

```http
POST /api/v1/{index}/search
{"query": "level:error AND service:billing", "max_hits": 50, "sort_by": "ts"}
```

```json
{"num_hits": <n>, "hits": [{"ts": 1727600000000, "level": "error", ...}]}
```

iotadb side (posting face over the Log arm) must answer the same predicate —
`level:error AND service:billing` — as: identical hit COUNT (exact, not
approximate), identical ORDER by `ts` desc, identical field projection for the
pinned fields. Full-text needle queries (`msg:"<injected needle>"`) must return the
same doc-id sets (order may differ; compared as sets).

Contract checks (`contract_checks/check_log_search.py`):
1. count parity: iotadb == quickwit `num_hits` for each of the 12 pinned queries
2. order parity: ts-descending, tie-broken by request_id
3. projection parity: pinned fields present and equal per hit
4. needle-set parity: `msg` full-text hits match as sets

## C2 — Metrics parity (column face ↔ VictoriaMetrics)

Fixture: `fixtures/metrics.prom` — 24h of 15s-interval series for 8 services ×
4 metrics (`requests_total` counter, `latency_ms` gauge/histogram-ish,
`errors_total` counter, `queue_depth` gauge), ~552 samples/series, deterministic
(`scripts/gen_metrics.py --seed 42`), SHA-256 pinned.

VictoriaMetrics wire (reference):

```http
POST /api/v1/import/prometheus   # or remote_write (snappy+protobuf — see status)
GET  /api/v1/query?query=sum(rate(requests_total[5m])) by (service)
GET  /api/v1/query?query=max_over_time(latency_ms[1h])
```

iotadb side (column face — time-bucket fold) must produce, for the pinned query
set: byte-equal **numeric values** after JSON normalization (float formatting
normalized to 6 significant decimals), matching **label groupings**, over the same
time windows. This is the kernel the DoD Pillar-3 Lean bound (O(N) scan, O(distinct
buckets) memory) attaches to — "exact parity" claims require the theorem.

Wire-level honesty: VictoriaMetrics' `remote_write` is snappy+protobuf; the parity
adapter speaks `/api/v1/import/prometheus` (line protocol) unless/until the
protobuf encoder is built. Pinning that limitation here, not discovering it in RESULTS.

## C4 — Authz-check parity (edge face ↔ OpenFGA)

Fixture: `fixtures/authz_tuples.ndjson` — 200 users, 20 groups, 2000 documents, a
deterministic mix of direct `viewer` grants (70%), group `member` tuples (10%), and
group-as-subject `viewer` grants (20%) exercising Zanzibar userset rewrite — plus 3
PLANTED tuples giving the pinned query set generator-independent ground truth (mirrors
C1's needle pattern). Deterministic generator: `scripts/gen_authz_tuples.py --seed 42`.

iotadb native API (the reference contract — `src/client.rs`, `src/ontology/relationships.rs`):

```rust
client.write(ns, object, relation, subject) -> Result<(), IotaDbError>       // Zanzibar Write
client.check(ns, object, relation, subject) -> Result<CheckResult, ..>       // Zanzibar Check
relationships.objects_of(subject, relation) -> Vec<&str>                     // LookupResources
relationships.expand(relation, object) -> Vec<&str>                          // LookupSubjects
```

OpenFGA wire (the peer):

```http
POST /stores/{id}/write   {"writes":{"tuple_keys":[{"user":"user:bob","relation":"viewer","object":"document:d1"}]}}
POST /stores/{id}/check   {"tuple_key":{"user":"user:bob","relation":"viewer","object":"document:d1"}}
POST /stores/{id}/list-objects   {"user":"user:bob","relation":"viewer","type":"document"}
```

iotadb side must answer the same 3 planted checks (direct grant, one-hop group-transitive
grant, and a known negative) with the same boolean, and `objects_of` must match OpenFGA's
`list-objects` result as a **set** (order-independent, mirroring C1's needle-set parity).

Contract checks (`contract_checks/check_authz.py`, not yet written — see
VALIDATION-BACKLOG.md): (1) boolean parity on all 3 planted checks; (2) LookupResources
set parity; (3) write-then-immediately-check consistency (no read-your-writes lag).

Native-harness gap (distinct from C1/C2's wire-adapter gap): iotadb's own Check/Write/
LookupResources API already exists — the missing piece is a compiled `iota` binary in the
harness environment to drive it, not a missing native face. See RECORDING-STATUS.md.

## C5 — Catalog-ops (Lakekeeper) — capability-gap reference, NOT a parity check

**This is not a parity contract.** Grep of iotadb/iotadb-fix/iotadb-core found zero
`TableIdent`/namespace/table-CRUD/commit code — no native catalog face exists to compare
against Lakekeeper. `lib.rs`'s own module doc lists `iceberg` as one of 9 systems the row
face aspires to subsume, unimplemented. This section exists to (a) pin Lakekeeper's real
wire behavior for whenever a native face is built, and (b) record the honest gap rather
than staying silent about it or inventing a comparison that doesn't exist.

Fixture: `fixtures/catalog_ops.ndjson` — N deterministic `{namespace, table}` name pairs
(`scripts/gen_catalog_ops.py --seed 42`; no bulk data payload — the workload is metadata
operations, not data volume).

Lakekeeper wire (Apache Iceberg REST catalog spec):

```http
POST /management/v1/bootstrap                                    {"accept-terms-of-use": true}
POST /management/v1/warehouse                                    storage-profile + storage-credential
POST /catalog/v1/{warehouse_id}/namespaces                        {"namespace": ["ns"]}
POST /catalog/v1/{warehouse_id}/namespaces/{ns}/tables             {"name": "t", "schema": {...}}
GET  /catalog/v1/{warehouse_id}/namespaces/{ns}/tables/{t}          load-table
POST /catalog/v1/{warehouse_id}/namespaces/{ns}/tables/{t}          commit (requirements + updates)
```

Confirmed live (2026-09-29, `results/catalog-ops/lakekeeper-20260929T155429Z.json`):
namespace+table creation, load-table round-trip, and R6 (below) all work exactly per
the Iceberg REST spec's documented shapes — verified against a real Lakekeeper v0.13.6
instance, not assumed from docs.

Contract checks: N/A — there is nothing on the iotadb side to check parity against.
`RESULTS.md`'s C5 section records Lakekeeper's own measured behavior only, explicitly
labeled peer-only.

## C3 — Robustness / durability contract (all four peers, same shape of torture)

| # | torture | required iotadb behavior | peer comparison |
|---|---|---|---|
| R1 | SIGKILL mid-ingest, restart | every ACKed record present after Log replay; zero phantom records | Quickwit: records up to last indexed commit survive; unindexed ingested docs are LOST (its ACK boundary is the commit) — measured, not assumed |
| R2 | 1% malformed lines mixed into ingest | malformed → poison surface (counted, never silently dropped, never merged into valid data) per the Log Law | Quickwit rejects the batch/parses leniently — measured |
| R3 | duplicate-id re-ingest | idempotent: same final store state, byte-exact | peer-dependent, measured |
| R4 | storage-full mid-write | fail loud, no partial record surfaced to queries | measured |
| R5 | 10k concurrent small queries | no error rate increase vs sequential beyond p99 budget | measured |
| R6 | stale optimistic-concurrency commit retry (Lakekeeper) | N/A — no native catalog face (see C5) | **confirmed 409 `CatalogCommitConflicts`** on a commit reusing a requirement (`assert-last-assigned-field-id`) that a prior commit already invalidated — real measured behavior, `results/catalog-ops/lakekeeper-20260929T155429Z.json` |
| R7 | authz check under write-then-check race (OpenFGA) | N/A this wave — iotadb's own edge-face consistency model is documented as synchronous (no cache) in `check-query-cache-enabled=false` default; OpenFGA defaults the same way, but ships an opt-in eventually-consistent cache (`--check-query-cache-enabled`) — the R7 torture is: does the peer's cache, if ever enabled downstream, silently return stale `allowed` | scoped, not yet run — see VALIDATION-BACKLOG.md |

Acceptance: iotadb must (a) never lose ACKed data (R1), (b) never silently drop
malformed input (R2), (c) be idempotent under re-ingest (R3). Where a peer does NOT
meet (a) — Quickwit's commit-boundary semantics is the expected finding — that is a
recorded **difference**, to be stated with its operational consequence (iotadb can
ack per-record; Quickwit's throughput comes from deferring durability), never buried.

## Claim discipline

Every number in RESULTS.md carries: dated raw JSON path + `.provenance.json` (git
sha of this repo, iotadb commit, peer image digest, host CPU, fixture sha). A claim
without its raw file is removed, not softened. States: `UNMEASURED` → `MEASURED-NATIVE`
(iotadb face numbers, native API) → `MEASURED-WIRE` (wire adapters pass
contract_checks both sides) → `VERIFIED` (Lean theorem attached where Pillar 3
requires it).
