# iotadb-bench competitive peers — Quickwit, VictoriaMetrics, OpenFGA, Lakekeeper

Peer comparisons + parity contracts for four of iotadb's **five faces** (`src/lib.rs`'s
"row/column/posting/vector/edge" table): the posting face (BM25/`WHERE` scan — the lifted
meilisearch/es) vs **Quickwit**, the column face (incremental+exact GROUP BY) vs
**VictoriaMetrics**, the edge face (Zanzibar-compatible ReBAC) vs **OpenFGA**, and — as a
capability-gap reference, not a parity check — the lakehouse-catalog operation Lakekeeper
provides and iotadb does not yet implement.

Pattern, contract, and governance are copied from `webfold-bench/bench/competitive/`
(same authors, same rules). The DoD standard lives at `governance/STANDARD.md`;
`governance/bin/webfold-governance-check` enforces it.

## Why these four peers

Two different sourcing rules, stated per-peer in `TECHNOLOGIES.md`:

- **Quickwit + VictoriaMetrics**: the platform-plane decision (2026-09-29) made iotadb
  the v1 telemetry store and named these as the **escalation paths with triggers**. These
  peers produce the numbers the escalation triggers need, and pin the wire contracts
  iotadb must speak so the swap, if it ever happens, is a config act.
- **OpenFGA + Lakekeeper**: not chosen from alternatives — both are **already-adopted
  dependencies** in this stack. `lakehouse-deploy/TENANCY.md` runs Lakekeeper as the
  Iceberg REST catalog, and Lakekeeper's own authz backend is OpenFGA. Pinning their wire
  behavior here is prep for the day a native iotadb face might replace either; for
  Lakekeeper specifically, that face doesn't exist yet (CONTRACTS.md C5), so this is a
  documented gap, not a measured parity claim.

## Layout

| path | what it covers |
|---|---|
| `CONTRACTS.md` | five contracts (log-search, metrics, authz-check, catalog-ops-reference) + the shared robustness contract |
| `TECHNOLOGIES.md` | peer technology map (Quickwit, VictoriaMetrics, OpenFGA, Lakekeeper; rejected peers, per-peer) |
| `upstreams.json` | pinned upstream revisions + container digests |
| `quickwit/` | Quickwit peer adapter: ingest + search workloads, REPORT skeleton |
| `victoriametrics/` | VictoriaMetrics peer adapter: remote-write + query workloads |
| `openfga/` | OpenFGA peer adapter: tuple-write + Check/ListObjects workloads (`model.json` is the authorization model) |
| `lakekeeper/` | Lakekeeper peer adapter: `docker-compose.yml` (postgres + S3 + catalog + migrate — heavier than a single `docker run`, see its own comment) + namespace/table/commit workload |
| `contract_checks/` | wire-conformance scripts (runnable against iotadb endpoints once the wire adapters land) |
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
   mid-ingest recovery (iotadb Log replay vs Quickwit's indexed-until-last-commit),
   malformed-input handling (iotadb's poison-is-friction Law vs peer behavior),
   storage-pressure behavior, restart determinism. Docker compose with faultbox/
   toxiproxy follows the webfold-bench chaos pattern.

## Wire-level parity — the honest status

The contracts below PIN the wire shapes iotadb must speak for the parity to be
wire-level, not native-API-only. The wire adapters on the iotadb side are **backlog,
not built** (tracked in `RECORDING-STATUS.md`); until they land, `contract_checks/`
scripts run in `--peer-only` mode to capture the reference wire behavior, and iotadb
numbers are native-face numbers. No claim in RESULTS.md may call parity "wire-level"
until `contract_checks/` passes both sides.

C4 (OpenFGA) has a **different-shaped** gap from C1/C2: iotadb's own edge-face API
(`Check`/`Write`/`LookupResources`) already exists in `src/client.rs` — what's missing is
a compiled `sang` binary in the harness environment, not a missing native face. C5
(Lakekeeper) has no gap to close at all in the C1/C2/C4 sense: there is no native catalog
face, so C5 records peer-only measured behavior and says so explicitly — it will never
say "wire-level" or "native-vs-peer" until a native face exists to compare against.

## Formal verification (DoD Pillar 3)

The algebraic kernels these benches exercise carry their proofs in `sanguine/proof/`
(`Closures/Applied/OntologyClosure.lean` — `merge_max_converges` — proves the cell-CRDT
this stack's merge semantics rest on; `proof/Runtime/iotadb` covers the faces). The
**new** kernel these peers introduce — the time-bucket fold used for metrics
aggregation parity — must state its bound (O(N) scan, O(distinct buckets) memory,
byte-exactness vs the incumbent's answer) as a Lean theorem in the sanguine proofs
tree before any "exact parity" claim may be upgraded from `MEASURED-NATIVE` to
`VERIFIED`. Tracked in `VALIDATION-BACKLOG.md`.
