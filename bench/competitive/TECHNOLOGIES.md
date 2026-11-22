# Peer technology map

Two families of peer, sourced differently — say which, because the selection logic differs:

| Family | Peers | How the peer was chosen |
|---|---|---|
| Telemetry stores | Quickwit, VictoriaMetrics | Named by the platform-plane decision (2026-09-29) as iotadb's escalation paths — see README.md |
| Authz / catalog | OpenFGA, Lakekeeper | Not candidates among alternatives — OpenFGA and Lakekeeper are **already-adopted dependencies** elsewhere in this stack (`lakehouse-deploy/TENANCY.md`: Lakekeeper is the org's Iceberg REST catalog; its own authz backend is OpenFGA). These peer tracks pin what's already running, for when/if a native iotadb face might replace either. |

| Peer | What it is | Why it's the peer | Licence |
|---|---|---|---|
| **Quickwit** (quickwit-oss) | Rust, sub-second full-text search over object storage; append-only, decoupled index/search; ES-ingest + own search API | The exact shape of "logs on S3 with search" the platform plane's escalation path names; also the Rust-native peer (no Go-runtime excuses on either side) | Apache-2.0 |
| **VictoriaMetrics** (single-node) | Go TSDB: PromQL, high-cardinality compression, remote_write | The metrics-aggregation incumbent; the column face's direct competitor on GROUP-BY-over-time | Apache-2.0 |
| **OpenFGA** | Zanzibar-inspired ReBAC authorization server (Go), REST+gRPC Check/Write/Expand/ListObjects/ListUsers | iotadb's own edge face (`src/client.rs`, `src/ontology/relationships.rs`) is explicitly "SpiceDB/Zanzibar compatible" — OpenFGA is the other major OSS Zanzibar implementation, and the one `lakehouse-deploy` already runs in front of Lakekeeper | Apache-2.0 |
| **Lakekeeper** (Rust) | Apache Iceberg REST Catalog: warehouse → namespace → table, storage-profile-vended credentials, OpenFGA-backed authz | The catalog this stack already deploys (`lakehouse-deploy`); iotadb's own `lib.rs` module doc lists `iceberg` as one of the 9 systems its row face aspires to subsume — **not yet implemented** (confirmed: no `TableIdent`/namespace/table-CRUD code exists in iotadb/iotadb-fix/iotadb-core). This track is a capability-gap reference, not a parity check — see CONTRACTS.md C5. |

## Considered and rejected (with the reason, per claim discipline)

| Candidate | Reason rejected |
|---|---|
| Grafana Loki | AGPL-3.0 — disqualified for the platform we operate (same rule observability-deploy applied) |
| OpenObserve | AGPL-3.0 — same |
| Elasticsearch/OpenSearch | The posting face's *lifted* incumbents; meilisearch/es numbers already exist in iotadb's own measurements — Quickwit is the newer architecture this comparison needed |
| ClickHouse | Already measured (groupby_clickhouse, 5.1× DuckDB / ~13× ClickHouse on clickbench GROUP BY); the metrics peer adds PromQL/TSDB semantics, not another GROUP BY datapoint |
| Ory Keto | Also Zanzibar-shaped, but not what `lakehouse-deploy` actually runs — OpenFGA is the peer with a real dependency edge into this stack, not just an architectural cousin |
| Apache Polaris, Nessie, Unity Catalog | Same reasoning as Ory Keto: architecturally comparable Iceberg REST catalogs, but not the one `lakehouse-deploy` deploys. Pin the real dependency, not the most famous alternative. |
