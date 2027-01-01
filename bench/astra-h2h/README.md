# Astra head-to-head baseline (slackhq/astra on mini1)

The **Astra side** of the iotaDB-vs-Astra head-to-head that
`webfold-ai/webfold-documentation-saas` PR #55
(`docs/architecture/connectivity-and-service-plane.md`, section *iotaDB supersedes Astra*)
records. Owner decision (1 Jan 2027): iotaDB supersedes slackhq/astra for log/trace/audit
analytics, proven by benchmarks and head-to-head tests.

This directory produces the **baseline Astra has to beat**, on real infrastructure (the mini1
cluster), reproducibly:

* a deterministic public-style log corpus with an exact-count oracle,
* the pinned Astra deployment (single namespace, Kafka + ZooKeeper + S3 + the six Astra roles),
* the pinned query set (time range, term, phrase, wildcard, top-N on service and on level, the
  tail of the last five minutes), repeated after warmup and again after a cold restart,
* the measurements: ingest throughput, query latency percentiles, bytes on disk, per-process
  memory/CPU, fresh-data visibility latency, and the exact hit counts.

The iotaDB side runs the same corpus, the same query set and the same hit-count oracle; every
number here is the number it has to beat.

---

## 1. What Astra is, and how it had to be built

Read from `slackhq/astra` at `master` (commit `ddab12264c074be03cbaaf61b45801df75a2c7b9`, MIT):

| fact | value |
|---|---|
| language / engine | Java 21, Lucene 9.7, shaded uber-jar `astra.jar` [real sha256:08d1324b477bcfd3bfaff05326e636aabb7c358f661e9079a7799bfdce8304c2] |
| roles | `PREPROCESSOR` (bulk ingest, 8086), `INDEX` (8080), `MANAGER` (8083), `QUERY` (8081), `CACHE` (8082), `RECOVERY` (8085) |
| coordination / metadata | ZooKeeper (`ASTRA_ZK_CONNECTION_STRING`) or etcd; **ZooKeeper by default** |
| transport | Kafka, one topic, the indexer consumes it, the preprocessor produces to it |
| blob store | **S3 only** (`blobfs/S3RemoteDirectory`) - the index chunks are written to S3 |
| ingest API | OpenSearch bulk NDJSON (`POST /_bulk`, `application/x-ndjson`). **No OTLP endpoint exists** - the repo has a Zipkin API for traces only |
| query API | OpenSearch-compatible `POST /_msearch` on the query node |
| Helm chart | **none** - `slackhq/astra` ships no chart and the `slackhq` org has no chart repo; the deployment surface is `docker-compose.yml` + `config/config.yaml` |
| container image | **none published** - the docker.io namespace `slackhq` contains exactly one repository (`slack`); `docker.io/kaldb/kaldb:latest` is a plain Alpine 3.25 base image (its OCI config says `org.opencontainers.image.base.name=scratch`, one 4.2 MB layer), not the application; `ghcr.io/slackhq/astra` denies anonymous pulls |

Because there is no image, the Astra under test is **built from source at a pinned commit on the
shared build host** exactly as upstream CI does
(`.github/workflows/maven.yml`: `mvn -B package -DskipTests --file pom.xml` inside
`maven:3-amazoncorretto-21`) and the resulting shaded jar is streamed into the benchmark
namespace and run there under `eclipse-temurin:21-jre` (digest pinned in
`manifests/50-astra.yaml`). The JDK major version must be 21: upstream compiles with
`--enable-preview` for Java 21 and a JVM refuses preview-compiled classes from another feature
version. See `manifests/build-astra-on-build-host.sh`.

## 2. The deployment on mini1

Cluster: Talos/Cozystack `mini1`, node `cp1-mini1`. The node's own capacity, the image digests and
the artefact hash are recorded per run in `results/<run>/environment.json`, read from the kubelet
and from the running pods at run time. Namespace `astra-h2h`, **Pod Security `restricted` for the
whole namespace** (no pod anywhere in this benchmark runs privileged, as root, with a hostPath,
with host ports or with a service-account token).

| component | image (digest pinned in `manifests/`) | notes |
|---|---|---|
| ZooKeeper | `docker.io/library/zookeeper:3.9.4` | single node (Astra's metadata store) |
| Kafka | `docker.io/apache/kafka:4.0.0` | single broker, **KRaft** (no ZooKeeper), one partition, RF 1 |
| S3 | `docker.io/adobe/s3mock:5.2.3` | the same mock the upstream compose uses; file-backed; the bucket is named `astra_bench` (see §5.10) |
| Astra (6 roles) | `docker.io/library/eclipse-temurin:21-jre-noble` | runs the streamed `astra.jar` |
| driver (corpus, ingest, queries) | `docker.io/library/python:3.12-alpine` | the benchmark harness |

Every Service in the namespace is **headless**: Cilium's socket-LB coverage on this cluster is
`Hostns-only`, so pod-to-ClusterIP traffic does not translate and times out; headless Services
resolve straight to the pod IP and work under the policy.

Storage: the cluster's only StorageClass (`bridge-local-retain`) is restricted by the
ValidatingAdmissionPolicy `bridge-mini1-storage-scope` to named claims in other namespaces, so no
PVC can be created here. The benchmark uses node-local `emptyDir` volumes (medium: disk) and
measures the bytes on disk of those mounts directly.

Network isolation: one `CiliumNetworkPolicy` (`allow-intra-namespace`) selects every pod of the
namespace and allows ingress/egress **only** between pods of this namespace, plus DNS to the
cluster resolver (UDP/TCP 53) - the single documented exception, without which the pods cannot
resolve the in-namespace Service names. Everything else (host, other namespaces, the internet) is
dropped; `results/<run>/isolation.txt` records the measured proof (every in-namespace port
reachable, an outbound HTTPS request times out, no service-account token).

> A k8s `NetworkPolicy` with empty rule lists must NOT be combined with this: Cilium translates it
> into an *explicit* deny-all that overrides the allow rules of a `CiliumNetworkPolicy`, and every
> in-namespace connection then times out (measured).

## 3. The dataset (`corpus/`)

`corpus/generate_corpus.py` is deterministic: the **seed** plus the **anchor** (the dataset
partition's start time) reproduce the dataset byte for byte [fixture]; the anchor and the SHA-256
of the dataset are recorded in `plan.json` / `corpus.receipt.json` for every run.

* ten million events [fixture], fields `@timestamp` (ISO-8601 UTC, ms), `level`, `service`,
  `message`, `trace_id` - the field names Astra reserves (`@timestamp`, `message`, `trace_id`).
* a six-hour window starting at the anchor [fixture], diurnal-ish intensity profile, strictly
  increasing timestamps, no event on an hour or tail-window boundary (see §5).
* `corpus/schema.yaml` pins the field types for Astra's preprocessor (`level`/`service`/`trace_id`
  KEYWORD, `message` TEXT) so the field contract is explicit and identical on the iotaDB side.
* `corpus/export_bulk.py` converts the canonical JSONL into Astra's ingest format (OpenSearch bulk
  NDJSON: one action line + one document line per event, `_index` = the dataset name).

Why the corpus is anchored and not dated "now": Astra routes a query to the snapshots whose data
time range overlaps the query's, and a dataset partition only covers the time from its assignment
onwards. A corpus dated before the partition start is **unreachable** through the query API
(measured: every query returns zero hits and `_shards.total` is zero). The anchor is therefore
the partition's start time, and it is recorded so the dataset stays reproducible.

## 4. The query set (`workloads/queries.json`)

Seven pinned queries, each run in two shapes: `count_body` (`size: 0` plus an aggregation, which
yields the **exact** match count) and `hits_body` (the natural query with a `size`, which yields
the hits Astra returns). Each query is repeated after a warmup and again after a cold restart of
the query path; the repetition count is a harness parameter (`--iterations`).

| query | kind | oracle (from `plan.json`) |
|---|---|---|
| `q1_time_range_first_hour` | time-range filter on `@timestamp` | `counts.by_hour.0` |
| `q2_term_level_error` | term full-text (`level:error`) | `counts.by_level.error` |
| `q3_phrase_connection_refused` | phrase (`"connection refused"`) | `counts.by_needle.connection refused` |
| `q4_wildcard_service_web` | wildcard (`service:web*`) | `counts.service_prefix_web` |
| `q5_topn_by_service` | top-N terms aggregation on `service` | `top_service` |
| `q6_topn_by_level` | top-N terms aggregation on `level` | `top_level` |
| `q7_tail_last_5m` | tail of the most recent five minutes | `counts.tail_5m` |

The oracle is the exact expected hit count for each query, computed while the corpus is written
[fixture]. The iotaDB side must reproduce these numbers exactly; they are the correctness
contract of the head-to-head.

## 5. Measured Astra behaviours the iotaDB side has to know

These were measured on this deployment and they shape the contract:

1. **`hits.total.value` is the number of hits RETURNED, not the number of matching documents**
   (`ElasticsearchApiService.java:226`). An exact match count has to come from an aggregation of
   the same query - that is why every `count_body` carries one.
2. **A range filter is applied to aggregations but not to the returned hits**, and a range on
   `_timesinceepoch` filters neither (it is used for routing only). A range on `@timestamp` with
   `format: epoch_millis` is the form that filters.
3. **Exactly one top-level aggregation per request** is supported
   (`OpenSearchRequest.getAggregationJson` -> `NotImplementedException`), which is why the top-N
   aggregation on `service` and on `level` are two queries.
4. **Every request body must carry a `query` key** - `OpenSearchRequest.getQuery()` dereferences
   `body["query"]` unconditionally, so an aggregation-only body is a `NullPointerException`.
5. **A corpus event must not land exactly on a query range boundary**: OpenSearch ranges are closed
   on both ends, the oracle's hour buckets are half-open, and an event exactly on the boundary is
   counted in two hours (measured: one extra event on the first hour's count). The generator pushes
   such events past the boundary.
6. **The searchable state does not survive a pod restart in this topology.** The snapshot/search
   metadata that points at the committed chunks is not in ZooKeeper (`/partitioned_snapshot` does
   not exist) and the indexer's data directory is a node-local `emptyDir`, so a restarted indexer
   publishes nothing, the manager logs `0 replicas found requiring assignment` and every query
   returns zero hits. The cold phase therefore restarts the **query path** (query + cache nodes),
   which is where the query latency is produced; the index tier keeps serving the committed chunks.
7. The **cache node must publish a capacity**: with the upstream default
   (`ASTRA_CACHE_CAPACITY_BYTES=0`) the manager sees "0 available slots" and never assigns a
   replica to the cache, so a restarted cache serves nothing. This benchmark sets a non-zero one.
8. The **dataset's `throughputBytes` is the ingest rate limit** of the preprocessor
   (`permitsPerSecond = throughputBytes / preprocessorCount`); the upstream example's small value
   would throttle the benchmark, so the dataset is given a large one.
9. The preprocessor's rate limiter is created once from the dataset metadata, so the dataset has to
   be registered *before* the ingest.
10. **The blob-store bucket name has to be unusable as a DNS label.** Astra's S3 client is the AWS
    CRT client, which addresses a bucket in the virtual-host style (`<bucket>.s3.<region>.
    amazonaws.com`) whenever the bucket name allows it - and then the request leaves the cluster
    and fails with `UnknownHostException` (measured). The bucket is therefore named `astra_bench`:
    an underscore is not legal in a DNS label, so the client falls back to path-style addressing
    (`http://s3mock:9090/astra_bench/<key>`) and the chunks land in the mock. The Astra *dataset*
    name (`astra-bench`) is a different thing and is unchanged.
11. **The bulk endpoint rejects bodies above ~16 MB** (the HTTP server's request-length limit), so
    the ingest is sent in batches of 5,000 documents (~1.2 MB) rather than in as few large
    requests as possible.
12. **The corpus must be fully committed before it is queried.** Astra commits its units of work
    one at a time (each commit also copies the chunk to the blob store) and the manager hands the
    snapshots to the cache node on its own cadence, so a query issued while the index is still
    catching up sees a partially indexed corpus - the *newest* documents are missing, which is
    exactly what the "tail of the last five minutes" query counts (measured: the tail query
    returned 0 hits and the total was short by exactly one unit of work). The harness waits until
    the whole corpus is queryable before the warm phase, and again after the cold restart.

## 6. Layout

| path | what |
|---|---|
| `manifests/` | namespace, network policy, ZooKeeper, Kafka, S3 mock, artefact seed, the six Astra roles, the driver |
| `manifests/build-astra-on-build-host.sh` | builds `astra.jar` from a pinned commit on the shared build host |
| `corpus/` | the deterministic generator, the Astra bulk exporter, the field schema |
| `workloads/` | the pinned query set, the ingest driver, the query runner |
| `tools/summarise.py` | builds the result tables from the raw JSON of every run (`--run <dir>` writes a single run's `summary.md`) |
| `measure.sh` | one full matrix run (deploy -> ingest -> warm queries -> cold restart -> cold queries -> collect -> teardown) |
| `results/<utc-timestamp>/` | raw JSON + text output of one run, plus `summary.md` and `environment.json` |
| `RESULTS.md` | the findings and the measured tables |
| `FAILURE-LEDGER.md` / `.json` | every failed or discarded run, with the reason and the evidence |

## 7. Running it

```bash
cd bench/astra-h2h
./measure.sh --events 10000000 --iterations 200 --warmup 10 --runs 3      # the matrix
python3 tools/summarise.py --results results --out RESULTS.md.generated
```

`measure.sh` resets the namespace before every run (a run must start from empty Astra state),
streams the artefact in, deploys, generates the corpus, ingests, runs both query phases, collects
everything into `results/<utc-timestamp>/` and deletes the namespace at the end. `--keep` leaves the
namespace up for inspection.

The build host must hold the built artefact:

```bash
bash manifests/build-astra-on-build-host.sh ddab12264c074be03cbaaf61b45801df75a2c7b9
```
