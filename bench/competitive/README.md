# sangdb-bench competitive peers — Quickwit & VictoriaMetrics

Peer comparisons + parity contracts for sangdb's **log/metrics store faces**: the
posting face (BM25/`WHERE` scan — the lifted meilisearch/es) vs **Quickwit**, and the
column face (incremental+exact GROUP BY) vs **VictoriaMetrics**, over the
log-search and metrics-aggregation workloads that the observability plane
(`webfold-api/docs/PLATFORM-PLANE.md` §2) assigns to sangdb.

Pattern, contract, and governance are copied from `webfold-bench/bench/competitive/`
(same authors, same rules). The DoD standard lives at `governance/STANDARD.md`;
`governance/bin/webfold-governance-check` enforces it.

## Why these two peers

The platform-plane decision (2026-09-29) made sangdb the v1 telemetry store and named
Quickwit (logs) + VictoriaMetrics (metrics) as the **escalation paths with triggers**.
That decision is only as good as the measurements behind it — these peers exist to
produce the numbers the escalation triggers need, and to pin the wire contracts
sangdb must speak so the swap, if it ever happens, is a config act.

## Layout

| path | what it covers |
|---|---|
| `CONTRACTS.md` | the two parity contracts (log-search wire, metrics wire) + the robustness contract |
| `TECHNOLOGIES.md` | peer technology map (Quickwit, VictoriaMetrics; rejected peers: Loki/OpenObserve — AGPL) |
| `upstreams.json` | pinned upstream revisions + container digests |
| `quickwit/` | Quickwit peer adapter: ingest + search workloads, REPORT skeleton |
| `victoriametrics/` | VictoriaMetrics peer adapter: remote-write + query workloads |
| `contract_checks/` | wire-conformance scripts (runnable against sangdb endpoints once the wire adapters land) |
| `robustness/` | failure-tolerance tests: SIGKILL recovery, malformed-input poison handling, storage pressure |
| `capabilities/` | capability probe matrix (what each system can/cannot do — qualitative lane) |
| `RESULTS.md` / `RESULTS.json` | aggregate results (every number links a dated raw file + provenance) |
| `FAILURE-LEDGER.json` | every failed/blocked run, with the reason (a missing entry + a missing result is how the audit catches silently-skipped work) |
| `RECORDING-STATUS.md` | what has actually been run vs scaffolded |

## The three lanes (per the direction that created this)

1. **Quantitative** — ingest docs/s, search p50/p95/p99 at cold+hot, aggregation
   p50/p95/p99 over fixed buckets, bytes/doc stored. Every number: dated raw JSON +
   `.provenance.json` (git sha, rustc/tool version, fixture SHA-256, peer version) —
   the pairing rule HARNESS-MAP.md §0.3 found missing elsewhere is mandatory here.
2. **Qualitative / capability** — capability probe matrix (retention lifecycle, TTLs,
   query DSL surface, multi-tenancy model). Claims marked `UNMEASURED` until the probe
   runs.
3. **Performance, stability, failure tolerance, robustness, durability** — SIGKILL
   mid-ingest recovery (sangdb Log replay vs Quickwit's indexed-until-last-commit),
   malformed-input handling (sangdb's poison-is-friction Law vs peer behavior),
   storage-pressure behavior, restart determinism. Docker compose with faultbox/
   toxiproxy follows the webfold-bench chaos pattern.

## Wire-level parity — the honest status

The contracts below PIN the wire shapes sangdb must speak for the parity to be
wire-level, not native-API-only. The wire adapters on the sangdb side are **backlog,
not built** (tracked in `RECORDING-STATUS.md`); until they land, `contract_checks/`
scripts run in `--peer-only` mode to capture the reference wire behavior, and sangdb
numbers are native-face numbers. No claim in RESULTS.md may call parity "wire-level"
until `contract_checks/` passes both sides.

## Formal verification (DoD Pillar 3)

The algebraic kernels these benches exercise carry their proofs in `sanguine/proof/`
(`Closures/Applied/OntologyClosure.lean` — `merge_max_converges` — proves the cell-CRDT
this stack's merge semantics rest on; `proof/Runtime/SangDb` covers the faces). The
**new** kernel these peers introduce — the time-bucket fold used for metrics
aggregation parity — must state its bound (O(N) scan, O(distinct buckets) memory,
byte-exactness vs the incumbent's answer) as a Lean theorem in the sanguine proofs
tree before any "exact parity" claim may be upgraded from `MEASURED-NATIVE` to
`VERIFIED`. Tracked in `VALIDATION-BACKLOG.md`.
