# Results — competitive peers

**Methodology**: same-box docker, pinned images (upstreams.json), deterministic fixtures
(seed 42, sha256 in every raw file + `.provenance.json` pairing). States per CONTRACTS.md:
UNMEASURED → MEASURED-NATIVE → MEASURED-WIRE → VERIFIED.

## C2 — metrics aggregation (column face ↔ VictoriaMetrics)

| Claim/state | iotadb column face | VictoriaMetrics v1.102.0 (same-box) | Vendor claim (reference-only) |
|---|---|---|---|
| Import 184,320 samples (24h, 32 series) | **0.2046s wall, ACK=query-visible (0.0s)** — `results/metrics-agg/iotadb-wire-20260929T161500Z.json` | 0.117s wall (raw: `results/metrics-agg/victoriametrics-20260929T153129Z.json`) | VM-2: "20x outperforms InfluxDB/TimescaleDB" (vendor methodology — reference-only) |
| `sum(rate(requests_total[5m])) by (service)` | UNMEASURED | 8/8 groups ✓ | — |
| `max_over_time(latency_ms[1h])` | UNMEASURED | 8/8 groups ✓ | — |
| **ACK→query-visible delay** | UNMEASURED (Log ACK is per-record, synchronous-visible — to be measured) | **series 1.91s; instant-query 54.51s** (variance 3s–54.5s across runs) | — |
| bytes/sample stored | UNMEASURED | UNMEASURED (on-disk sizing pass pending) | VM-3: "70x more data points than TimescaleDB" |

**First finding (C3/R1), now closed both sides**: VictoriaMetrics' import-ACK boundary is not
the query-visibility boundary (1.91s series / 54.51s instant), and Quickwit's is the 60s commit
(62.0s measured). iotadb's boundary is the **per-batch Lorelake seal, completed before the ACK
returns** — SIGKILL immediately after an ACK loses nothing (R1 PASS: 39,997 sealed lines
replayed, error-hit count exact post-restart). The durability difference is now a measurement on
the REAL store (Lorelake `append_indexed` + `seal_to_dir`/`load_from_dir`) — not the in-memory
first cut, whose "durable" rows were retracted 2026-09-30 (FL-010).

**Pillar 3**: the aggregation kernel's exactness is Lean-proven
(`sanguine/proof/Runtime/SangTelemetry.lean` — `bucket_fold_eq_naive`: no axioms;
`bucket_fold_order_free`/`_incremental`: standard propext/Quot.sound only).
`count_over_time`/`max_over_time` measured EXACT (0.00e+00) at the wire, matching the
proof's promise; `rate`'s 6.01e-03 residual is the documented extrapolation-rule
difference, bounded by the contract tolerance.

## C1 — log search (posting face ↔ Quickwit 0.8.2)

Raw: `results/log-search/quickwit-20260929T160711Z.json` (+ provenance). 100k-line fixture,
sha256 `0ac20f54…`.

| Workload (CONTRACTS.md C1) | iotadb posting face | Quickwit 0.8.2 (same-box) | Notes |
|---|---|---|---|
| Ingest 100k lines | **MEASURED-WIRE: 0.468s wall, 213k acks/s, ACK=searchable (0.0s)** | 0.274s+0.319s wall (3 chunks ≤8MB) | chunk limit = ingest API's ~10.5MB content_length_limit |
| `level:error` count (expected 4000 = 4%) | **MEASURED-WIRE: 4000 ✓ EXACT** (search 0.6ms) | **4000** ✓ exact | generator split 88/8/4 |
| `level:error AND service:billing` (expected 500) | **MEASURED-WIRE: 500 ✓ EXACT** (0.6ms) | **500** ✓ exact | |
| `service:webfold AND level:warn` (expected ~1000) | **MEASURED-WIRE: 983 ✓ EXACT** (0.7ms) | **983** ✓ | within one rand draw |
| **ingest-ACK → searchable delay** | **MEASURED-WIRE: 0.0s** (per-record Log ACK) | **62.0s** (commit_timeout_s=60 default) | C3/R1 headline |
| accept-then-fail behavior | never (poison-is-friction Law) | CONFIRMED: wrapper-form docs ACKed by ingest API, 100% rejected at doc mapper | C3/R2-adjacent peer finding, ledger FL-003 |

Peer findings ledgered: FL-003 (accept-then-fail), FL-004 (62s commit boundary).
Vendor claims QW-1/2/3 (fastest/sub-second **on cloud storage**) remain unchecked until the
Wasabi-backed variant runs — local-filesystem numbers must NOT be printed against them.

## C4 — authz check (edge face ↔ OpenFGA)

| Claim/state | iotadb edge face | OpenFGA v1.15.0 (same-box) |
|---|---|---|
| Write 2,003 tuples | UNMEASURED (native harness needs a compiled `iota` binary — not a missing face, see CONTRACTS.md C4) | 1.442s wall (raw: `results/authz-check/openfga-20260929T154702Z.json`) |
| Direct grant check (`needle_direct` → `needle_doc_direct`) | UNMEASURED | **allowed=true** ✓ (matches planted ground truth) |
| Group-transitive check (`needle_indirect` → `needle_doc_group` via `needle_group`) | UNMEASURED | **allowed=true** ✓ |
| Negative check (`needle_direct` → `needle_doc_group`) | UNMEASURED | **allowed=false** ✓ |
| avg Check latency (3 calls) | UNMEASURED | 0.0945s (same-box docker overhead included; not a tight microbenchmark) |
| ListObjects for `needle_indirect` | UNMEASURED | `["document:needle_doc_group"]` — correct set |

**First finding (C4)**: all 3 planted checks (direct, one-hop group-transitive, negative)
returned the expected boolean on the first real run — OpenFGA's userset-rewrite semantics
for a `group:X#member` subject on a direct relation work exactly as documented. The gap
to close for a real comparison is native, not wire: iotadb's own `Check`/`Write`/
`objects_of` API (`src/client.rs`, `src/ontology/relationships.rs`) already exists; a
`iota` binary just isn't built in this harness environment yet.

## C5 — catalog-ops (Lakekeeper) — peer-only, not a parity claim

| Claim/state | Lakekeeper v0.13.6 (same-box, postgres 17 + localstack S3) |
|---|---|
| Create 30 namespaces + 1 table each | 2.548s wall (raw: `results/catalog-ops/lakekeeper-20260929T155429Z.json`) |
| load-table round-trip | **ok** ✓ |
| R6 — stale optimistic-concurrency commit retry | **409 `CatalogCommitConflicts`** (exact match to the expected status; error body names the stale field: `expected: 2, found: 3`) |

No iotadb column exists here on purpose — see CONTRACTS.md C5. This table exists so the
gap is visible and dated, not silent.

## Peer measurement raw files

- `results/metrics-agg/victoriametrics-20260929T153129Z.json` (+ `.provenance.json`: git sha,
  image digest ref, method) — 24h fixture, sha256 `ac5016e4…`
- `results/authz-check/openfga-20260929T154702Z.json` (+ `.provenance.json`) — 2,003-tuple
  fixture, sha256 `35bfa439…`
- `results/catalog-ops/lakekeeper-20260929T155429Z.json` (+ `.provenance.json`) —
  30-namespace fixture, sha256 `7097cfbd…`

## C3 — robustness lanes R3/R4/R5 (2026-09-30, wire adapter, live)

| Lane | iotadb-wire | verdict |
|---|---|---|
| R3 duplicate re-ingest | content-hash dedup: re-ingesting 5,000 already-ingested lines adds **0** hits | PASS (idempotent) |
| R4 seal-failure surfacing | unwritable seal dir → `/healthz` reports `seal_errors:2, durability:"degraded", last_seal_error:"Permission denied (os error 13)"` — counted, never silent | PASS |
| R5 concurrency | 50 concurrent searches under 10 parallel ingests: **zero errors** | PASS |

Runner: `robustness/run_r3r4r5.sh` (self-contained; requires the wire adapter
serving the 20k-line fixture). R1 (SIGKILL) recorded above; R2 (malformed
input) = fail-loud 400 with prefix-ACK semantics, measured in the adapter's
R2 notes.
