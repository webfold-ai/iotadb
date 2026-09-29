# Peer technology map — telemetry stores

| Peer | What it is | Why it's the peer | Licence |
|---|---|---|---|
| **Quickwit** (quickwit-oss) | Rust, sub-second full-text search over object storage; append-only, decoupled index/search; ES-ingest + own search API | The exact shape of "logs on S3 with search" the platform plane's escalation path names; also the Rust-native peer (no Go-runtime excuses on either side) | Apache-2.0 |
| **VictoriaMetrics** (single-node) | Go TSDB: PromQL, high-cardinality compression, remote_write | The metrics-aggregation incumbent; the column face's direct competitor on GROUP-BY-over-time | Apache-2.0 |

## Considered and rejected (with the reason, per claim discipline)

| Candidate | Reason rejected |
|---|---|
| Grafana Loki | AGPL-3.0 — disqualified for the platform we operate (same rule observability-deploy applied) |
| OpenObserve | AGPL-3.0 — same |
| Elasticsearch/OpenSearch | The posting face's *lifted* incumbents; meilisearch/es numbers already exist in sangdb's own measurements — Quickwit is the newer architecture this comparison needed |
| ClickHouse | Already measured (groupby_clickhouse, 5.1× DuckDB / ~13× ClickHouse on clickbench GROUP BY); the metrics peer adds PromQL/TSDB semantics, not another GROUP BY datapoint |
