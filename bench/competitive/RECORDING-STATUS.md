# Recording status — what has actually RUN vs scaffolded

| Item | Status | Evidence |
|---|---|---|
| Governance standard adopted (STANDARD.md + checker) | ✅ in repo | `governance/` |
| C1 log-search contract written | ✅ | `CONTRACTS.md` C1 |
| C2 metrics contract written | ✅ | `CONTRACTS.md` C2 |
| C4 authz-check contract written | ✅ | `CONTRACTS.md` C4 |
| C5 catalog-ops (capability-gap reference) contract written | ✅ | `CONTRACTS.md` C5 |
| C3 robustness contract written (extended with R6/R7) | ✅ | `CONTRACTS.md` C3 |
| Fixture generators | ✅ deterministic scripts | `scripts/gen_logs.py`, `scripts/gen_metrics.py`, `scripts/gen_authz_tuples.py`, `scripts/gen_catalog_ops.py` |
| Quickwit peer harness | ✅ script + skeleton | `quickwit/` (first run: pending) |
| VictoriaMetrics peer harness | ✅ script + skeleton, **first run recorded** | `victoriametrics/` (`results/metrics-agg/victoriametrics-20260929T153129Z.json`) |
| OpenFGA peer harness | ✅ script + model, **first run recorded** | `openfga/` (`results/authz-check/openfga-20260929T154702Z.json`) — 3/3 planted checks correct |
| Lakekeeper peer harness | ✅ compose stack + script, **first run recorded** | `lakekeeper/` (`results/catalog-ops/lakekeeper-20260929T155429Z.json`) — namespace/table create, load-table, R6 conflict (409) all confirmed live |
| Wire adapters on the iotadb side (Quickwit search API, VM import/query API) | ❌ BACKLOG — no claim may say "wire-level" until `contract_checks/` passes both sides | see README wire-level section |
| Native harness on the iotadb side for C4 (a compiled `sang` binary) | ❌ BACKLOG — `sang` is not built in this environment; distinct from a wire-adapter gap, see CONTRACTS.md C4 | — |
| Native catalog face for C5 | ❌ DOES NOT EXIST — C5 is a capability-gap reference, not something pending a harness | `CONTRACTS.md` C5 |
| Lean theorem: time-bucket fold bound | ❌ statement pinned in VALIDATION-BACKLOG.md; proof owed in sanguine/proof | — |

## Environment notes from standing up the new peers (2026-09-29)

- `minio/minio` and `quay.io/minio/minio` are both pull-denied in this dev environment
  (registry policy). `localstack/localstack` substitutes for S3-compatible storage in
  `lakekeeper/docker-compose.yml` — see FAILURE-LEDGER.json FL-003.
- `localstack/localstack:latest` (2026.8.4) now hard-exits without a paid
  `LOCALSTACK_AUTH_TOKEN`, even for S3-only use — pinned to `:3.0` instead. FL-003.
- Both new peer first-runs are genuine same-box measurements (not synthetic), following
  the same methodology as the existing VictoriaMetrics run: pinned images, deterministic
  fixtures, dated raw JSON + `.provenance.json` pairing.
