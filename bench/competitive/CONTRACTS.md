# sangdb telemetry parity contracts

The comparison boundary. A peer adapter may change transport; it may not remove a
required field, silently drop a malformed record, or lose acknowledged data across a
crash. Three contracts: **log-search** (sangdb posting face ↔ Quickwit), **metrics**
(sangdb column face ↔ VictoriaMetrics), **robustness/durability** (both).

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

sangdb side (posting face over the Log arm) must answer the same predicate —
`level:error AND service:billing` — as: identical hit COUNT (exact, not
approximate), identical ORDER by `ts` desc, identical field projection for the
pinned fields. Full-text needle queries (`msg:"<injected needle>"`) must return the
same doc-id sets (order may differ; compared as sets).

Contract checks (`contract_checks/check_log_search.py`):
1. count parity: sangdb == quickwit `num_hits` for each of the 12 pinned queries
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

sangdb side (column face — time-bucket fold) must produce, for the pinned query
set: byte-equal **numeric values** after JSON normalization (float formatting
normalized to 6 significant decimals), matching **label groupings**, over the same
time windows. This is the kernel the DoD Pillar-3 Lean bound (O(N) scan, O(distinct
buckets) memory) attaches to — "exact parity" claims require the theorem.

Wire-level honesty: VictoriaMetrics' `remote_write` is snappy+protobuf; the parity
adapter speaks `/api/v1/import/prometheus` (line protocol) unless/until the
protobuf encoder is built. Pinning that limitation here, not discovering it in RESULTS.

## C3 — Robustness / durability contract (both peers, same tortures)

| # | torture | required sangdb behavior | peer comparison |
|---|---|---|---|
| R1 | SIGKILL mid-ingest, restart | every ACKed record present after Log replay; zero phantom records | Quickwit: records up to last indexed commit survive; unindexed ingested docs are LOST (its ACK boundary is the commit) — measured, not assumed |
| R2 | 1% malformed lines mixed into ingest | malformed → poison surface (counted, never silently dropped, never merged into valid data) per the Log Law | Quickwit rejects the batch/parses leniently — measured |
| R3 | duplicate-id re-ingest | idempotent: same final store state, byte-exact | peer-dependent, measured |
| R4 | storage-full mid-write | fail loud, no partial record surfaced to queries | measured |
| R5 | 10k concurrent small queries | no error rate increase vs sequential beyond p99 budget | measured |

Acceptance: sangdb must (a) never lose ACKed data (R1), (b) never silently drop
malformed input (R2), (c) be idempotent under re-ingest (R3). Where a peer does NOT
meet (a) — Quickwit's commit-boundary semantics is the expected finding — that is a
recorded **difference**, to be stated with its operational consequence (sangdb can
ack per-record; Quickwit's throughput comes from deferring durability), never buried.

## Claim discipline

Every number in RESULTS.md carries: dated raw JSON path + `.provenance.json` (git
sha of this repo, sangdb commit, peer image digest, host CPU, fixture sha). A claim
without its raw file is removed, not softened. States: `UNMEASURED` → `MEASURED-NATIVE`
(sangdb face numbers, native API) → `MEASURED-WIRE` (wire adapters pass
contract_checks both sides) → `VERIFIED` (Lean theorem attached where Pillar 3
requires it).
