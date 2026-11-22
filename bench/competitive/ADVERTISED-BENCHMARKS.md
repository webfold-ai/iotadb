# Advertised benchmarks — vendor claims register

The peers' own published performance claims, verbatim, with sources. These are
**VENDOR-CLAIM** numbers: the scale reference our harness workloads must be read
against — never our own results, never quoted as ours (web-agents-marketing rule:
a number without a result file is removed; a vendor number without this citation
is a misquote). Every entry names which harness workload tests the analogous thing,
so a measured column in RESULTS.md always sits next to the claim it checks.

All sources accessed **2026-09-29** from the pinned upstreams in `upstreams.json`
(README paths). Re-verify on re-pin — vendors move numbers.

---

## Quickwit (`quickwit/` — C1 log-search peer)

| # | Claim (verbatim/abridged) | Source | Workload that checks the analogue |
|---|---|---|---|
| QW-1 | "**Quickwit is the fastest search engine on cloud storage.** It's the perfect fit for observability use cases" | README.md L32 (github.com/quickwit-oss/quickwit) | C1 full harness — note the qualifier: **on cloud storage**. Same-box local-filesystem runs are a DIFFERENT claim; the S3-backed variant (Wasabi) is the honest like-for-like for QW-1 |
| QW-2 | "**Sub-second search on cloud storage** (Amazon S3, Azure Blob Storage, Google Cloud Storage, …)" | README.md L59 | C1 search latency, S3-backed variant (Wasabi) — p50/p95/p99 vs sub-second |
| QW-3 | "We optimized IO paths, revamped the index data structures and made search **stateless and sub-second on cloud storage**." | README.md L114 | same as QW-2; also drives R1's expected finding: statelessness + append-only ⇒ durability boundary is the index commit, not the ingest ACK (CONTRACTS.md C3-R1 predicts ACKed-but-unindexed docs are lost on SIGKILL — the single most important measured difference in this programme) |

No concrete docs/s / GB/h ingest number was found on the main README (their ingest
claims live in blog posts + docs we should cite on re-pin — `VALIDATION-BACKLOG.md`).

## VictoriaMetrics (`victoriametrics/` — C2 metrics peer)

Source: README.md §"Benchmarks" (github.com/VictoriaMetrics/VictoriaMetrics, master).

| # | Claim (verbatim/abridged) | Source link in README | Workload that checks the analogue |
|---|---|---|---|
| VM-1 | "**10x less RAM** than InfluxDB, up to **7x less RAM** than Prometheus, Thanos or Cortex" (millions of unique time series) | medium.com insert-benchmarks (INCH series) | C2 memory-under-ingest: RSS at fixed series/sample rate vs iotadb column-face store |
| VM-2 | "**20x outperforms InfluxDB and TimescaleDB**" for data ingestion and querying | medium.com high-cardinality TSDB benchmarks | C2 ingest docs-rows/s + query p95 — the headline our column-face number sits against |
| VM-3 | "**70x more data points** may be stored into limited storage than TimescaleDB, **7x less storage** than Prometheus, Thanos or Cortex" | medium.com when-size-matters | C2 bytes/sample stored (fixture replayed, on-disk size compared) |
| VM-4 | "Optimized for storage: works well with **high-latency IO** and low IOPS" | README | C3-R4 storage-pressure lane (Wasabi/object-backed variant) |

Methodology caveat to record with any VM comparison: the vendor links are self-published
medium.com benchmarks by VM's author (valyala) with VM chosen methodology; our numbers are
same-box, same-fixture, pinned-image — that's the only comparison RESULTS.md may print.

## OpenFGA (`openfga/` — C4 authz-check peer)

No concrete throughput/latency number was found on the main README (checked
2026-09-29) — it describes itself as "high-performance and flexible" without a
quantitative claim. Recorded as an honest absence, not a placeholder: OpenFGA's own
docs point to independent bring-your-own-benchmark guidance rather than a headline
number, unlike Quickwit/VictoriaMetrics.

| # | Claim (verbatim/abridged) | Source | Workload that checks the analogue |
|---|---|---|---|
| OF-1 | "A high performance and flexible authorization/permission engine ... inspired by Google Zanzibar" | github.com/openfga/openfga README, top-of-file description | C4 full harness — "high performance" has no vendor number to check against; our same-box Check latency (`avg_check_wall_s`) is the only number on file for this claim |

## Lakekeeper (`lakekeeper/` — C5 catalog-ops peer-only reference)

No concrete throughput/latency number was found on the main README (checked
2026-09-29) — it describes itself as "secure, fast and easy-to-use" without a
quantitative claim.

| # | Claim (verbatim/abridged) | Source | Workload that checks the analogue |
|---|---|---|---|
| LK-1 | "A secure, fast and easy-to-use Apache Iceberg REST Catalog" written in Rust | github.com/lakekeeper/lakekeeper README, top-of-file description | C5 — no vendor number to check; `namespace_and_table_create_wall_s` is the only same-box number on file, and per CONTRACTS.md C5 there is no iotadb comparison to place next to it |

## OpenObserve (`capabilities/` — measure-don't-operate peer)

**AGPL-3.0 — excluded from the operate set** (observability-deploy's licence rule), included
as a measured peer because its claims target exactly our workload and its architecture
(Parquet + S3-native) is the closest cousin to iotadb's Log+object design.

| # | Claim (verbatim/abridged) | Source | Workload analogue |
|---|---|---|---|
| OO-1 | "10x easier, **140x lower storage cost**, high performance, **petabyte scale**" | README.md L5 | C2/C1 bytes/doc stored (the 140x is vs Elasticsearch — our comparison base is Quickwit/iotadb, so this records the vendor's own baseline, not ours) |
| OO-2 | "Better **query performance than Elasticsearch on a quarter of the hardware**" | README.md L65 | C1 search p95 (hardware-normalized note required in RESULTS) |
| OO-3 | "**Parquet columnar storage** + S3-native" | README.md L61, L179 | capability probe: does their columnar claim match the column-face workload shape (this is the architecture our column face competes with directly) |

## SigNoz (`capabilities/` — measure peer; ClickHouse-based APM)

| # | Claim (verbatim/abridged) | Source | Workload analogue |
|---|---|---|---|
| SZ-1 | "**50% lower resource requirement compared to Elastic during ingestion**" (columnar DB, high-cardinality log workloads) | README.md L175 → signoz.io/blog/logs-performance-benchmark | C2 ingest resource-per-row |
| SZ-2 | "indexed all keys in the test setup, while **Loki hit max stream errors** when more labels were added" | README.md L178 (same study) | capability probe — cardinality behavior under label growth (C2 high-cardinality variant) |

Architecture note: SigNoz is OpenTelemetry-native over **ClickHouse** — so C2 is implicitly
also a re-check of the already-measured ClickHouse GROUP BY result (5.1× DuckDB / ~13×
ClickHouse on clickbench-shaped GROUP BY, `crates/iotadb-bench-analytical`), on
observability-shaped data.

## Wazuh (`capabilities/` — security/SIEM lane)

| # | Claim (verbatim/abridged) | Source | Workload analogue |
|---|---|---|---|
| WZ-1 | Scale/multi-platform claims are **qualitative** on the README ("scalability and multi-platform support"); no first-party public perf benchmark number found on it | README.md L58 | honest finding recorded as such: Wazuh's published material leads with compliance/integration, not throughput numbers; the C3 robustness lane (R1/R2/R4) still applies since Wazuh's indexer is OpenSearch-shaped |
| WZ-2 | "fully integrated with the **Elastic Stack**" for search/visualization | README.md L14 | the indexer-under-test is therefore comparable to the ES numbers already referenced via OpenObserve/SigNoz claims |

Wazuh relevance to iotadb is the **sangsec** plane (rule-engine alerting over event
streams), not the metrics lane — it belongs in C3's robustness/ingestion lanes and the
capability probe, not C2.

---

## How these get used (the discipline)

1. RESULTS.md prints our measured number, the same-box peer number, AND the vendor claim —
   three columns, sources for each. A vendor claim may never stand in for a measurement of
   the peer on our hardware, and our number may never be compared against a vendor claim
   as if same-condition (that comparison is labelled `reference-only`).
2. Claims marked *on cloud storage* (QW-1/2/3) are only honestly checked by the
   Wasabi-backed variant — the local-filesystem run is printed separately or not at all.
3. AGPL peers (OpenObserve) are measured in ephemeral containers; nothing AGPL enters the
   operate set or a shipped image.
