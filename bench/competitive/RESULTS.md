# Results — telemetry peers

**Methodology**: same-box docker, pinned images (upstreams.json), deterministic fixtures
(seed 42, sha256 in every raw file + `.provenance.json` pairing). States per CONTRACTS.md:
UNMEASURED → MEASURED-NATIVE → MEASURED-WIRE → VERIFIED.

## C2 — metrics aggregation (column face ↔ VictoriaMetrics)

| Claim/state | sangdb column face | VictoriaMetrics v1.102.0 (same-box) | Vendor claim (reference-only) |
|---|---|---|---|
| Import 184,320 samples (24h, 32 series) | **UNMEASURED** (column-face harness pending) | 0.117s wall (raw: `results/metrics-agg/victoriametrics-20260929T153129Z.json`) | VM-2: "20x outperforms InfluxDB/TimescaleDB" (vendor methodology — reference-only) |
| `sum(rate(requests_total[5m])) by (service)` | UNMEASURED | 8/8 groups ✓ | — |
| `max_over_time(latency_ms[1h])` | UNMEASURED | 8/8 groups ✓ | — |
| **ACK→query-visible delay** | UNMEASURED (Log ACK is per-record, synchronous-visible — to be measured) | **series 1.91s; instant-query 54.51s** (variance 3s–54.5s across runs) | — |
| bytes/sample stored | UNMEASURED | UNMEASURED (on-disk sizing pass pending) | VM-3: "70x more data points than TimescaleDB" |

**First finding (C3/R1)**: VictoriaMetrics' import-ACK boundary is not the query-visibility
boundary (measured above), and instant-query visibility is high-variance. This is exactly the
durability/visibility difference CONTRACTS.md C3 predicted between throughput-designed
ingestion and sangdb's per-record Log. The sangdb-side measurement of the same fixture
(ACK→visible, expected ~0) is the comparison that matters — pending.

## C1 — log search (posting face ↔ Quickwit)

UNMEASURED — Quickwit adapter script ready (`quickwit/run.sh`), first run pending.
Vendor claims on file: QW-1/2/3 (`ADVERTISED-BENCHMARKS.md`) — all qualified *on cloud storage*;
the honest check is the Wasabi-backed variant, not local filesystem.

## Peer measurement raw files

- `results/metrics-agg/victoriametrics-20260929T153129Z.json` (+ `.provenance.json`: git sha,
  image digest ref, method) — 24h fixture, sha256 `ac5016e4…`
