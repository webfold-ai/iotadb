# Recording status — what has actually RUN vs scaffolded

| Item | Status | Evidence |
|---|---|---|
| Governance standard adopted (STANDARD.md + checker) | ✅ in repo | `governance/` |
| C1 log-search contract written | ✅ | `CONTRACTS.md` C1 |
| C2 metrics contract written | ✅ | `CONTRACTS.md` C2 |
| C3 robustness contract written | ✅ | `CONTRACTS.md` C3 |
| Fixture generators | ✅ deterministic scripts | `scripts/gen_logs.py`, `scripts/gen_metrics.py` |
| Quickwit peer harness | ✅ script + skeleton | `quickwit/` (first run: pending) |
| VictoriaMetrics peer harness | ✅ script + skeleton | `victoriametrics/` (first run: pending) |
| Wire adapters on the sangdb side (Quickwit search API, VM import/query API) | ❌ BACKLOG — no claim may say "wire-level" until `contract_checks/` passes both sides | see README wire-level section |
| First measured run (any lane) | ❌ UNMEASURED | — |
| Lean theorem: time-bucket fold bound | ❌ statement pinned in VALIDATION-BACKLOG.md; proof owed in sanguine/proof | — |
