# Astra baseline - what iotaDB has to beat

The **Astra side** of the head-to-head in `webfold-ai/webfold-documentation-saas` PR #55
(`docs/architecture/connectivity-and-service-plane.md`, section *iotaDB supersedes Astra*).

This is a real-infrastructure baseline of **slackhq/astra** on the mini1 cluster: ten million
events ingested into a six-role Astra deployment, seven pinned queries run 200 times each after a
warmup and again after a cold restart of the query path, three complete runs, every hit count
checked against an exact oracle computed while the corpus was written.

**The iotaDB side runs the same corpus, the same query set and the same oracle.** Every number
below is a number iotaDB has to beat; every number is read from a raw file in `results/`.

* the method, the deployment and every measured Astra behaviour: [`README.md`](README.md)
* every failed and discarded run, with the evidence: [`FAILURE-LEDGER.md`](FAILURE-LEDGER.md)
* the raw artefacts of the three runs: [`results/`](results/)

---

## 1. Headline numbers (median of the three runs)

| what | measured | where it was measured | note |
|---|---|---|---|
| corpus | 10,000,000 events / 1.93 GB / six-hour window / seed 42 | [fixture] `results/20270101T201106Z/plan.json` sha256 `f65833e59aee91d09aa378468904833473986a83a7ca2d6083df9c619fbeff21` | deterministic, `dataset_sha256` per run |
| ingest throughput | **24,996 events/s** (5.85 MB/s) | [real] `results/20270101T201106Z/ingest-20270101T201106Z.json` sha256 `6ed9d1b21f69f2117bc2387c29574e9ef3f559e1a3f24b3ebc849dc3f42abfd2` | OpenSearch bulk NDJSON, 2,000 batches of 5,000 documents, 0 failures; the rate is the harness's own pacing (`--rate`), the roll-over ceiling measured on this node is ~36,000 events/s (see the ledger) |
| fresh-data visibility | **9.06 s** (5.13 s / 9.06 s / 10.20 s) | [real] `results/20270101T201106Z/ingest-20270101T201106Z.json` sha256 `6ed9d1b21f69f2117bc2387c29574e9ef3f559e1a3f24b3ebc849dc3f42abfd2` | from the end of the ingest to the last event being visible in a query |
| durable index size | **1.03x** the ingested corpus bytes (1.91-2.02 GB of Lucene chunks) | [real] `results/20270101T201106Z/storage.json` sha256 `fa62f3932e03f9af74da29fb6443048f264e02de0aa5651f47b21a13a94209ce` | the chunks in the S3 blob store |
| query p50 | **6.0 - 22.4 ms** depending on the query | [real] `results/20270101T201106Z/queries-warm-20270101T201106Z.json` sha256 `6df37242f274db7d1dd5ae91cda1f5972c04acefad6b07d7e588edf9a3acb5f8` | see the per-query table in §3 |
| query p99 | **9.4 - 39.1 ms** | [real] `results/20270101T201106Z/queries-warm-20270101T201106Z.json` sha256 `6df37242f274db7d1dd5ae91cda1f5972c04acefad6b07d7e588edf9a3acb5f8` | 200 iterations per query per phase |
| cold restart | the query path (query + cache) is restarted; the index tier is kept | [real] `results/20270101T201106Z/queries-cold-20270101T201106Z.json` sha256 `c1cd0baa4449a28ab3fbbdd6973b80f3f21680355dd45bb5f9d23d6e658a7c55` | see README §5.6 - the searchable state does not survive a restart of the index tier in this topology |
| hit counts | **all seven queries match the oracle exactly, in both phases, in all three runs** | [fixture] `results/20270101T201106Z/plan.json` sha256 `f65833e59aee91d09aa378468904833473986a83a7ca2d6083df9c619fbeff21` | the correctness contract |

The digests are those of the first run; the second and third run carry the same fields in their own
raw files (`results/20270101T202646Z/`, `results/20270101T204235Z/`), and every table in the
appendix is generated from those files by `tools/summarise.py`.

## 2. The oracle - the exact hit counts iotaDB must reproduce

These are the numbers the iotaDB side has to return for the same corpus and the same queries.
They are identical in all three runs (the corpus is deterministic; only its anchor moves).

| query | kind | expected = measured (all runs, warm and cold) |
|---|---|---|
| `q1_time_range_first_hour` | time-range filter on `@timestamp` | **1,109,786** |
| `q2_term_level_error` | term full-text (`level:error`) | **799,625** |
| `q3_phrase_connection_refused` | phrase (`"connection refused"`) | **99,360** |
| `q4_wildcard_service_web` | wildcard (`service:web*`) | **4,199,897** |
| `q5_topn_by_service` | top-N terms aggregation on `service` | **10,000,000** total, buckets: web-gateway 2,398,675 / web-frontend 1,801,222 / checkout-api 1,501,065 / billing-worker 1,299,232 / search-indexer 1,097,976 / auth-service 900,371 / notification-worker 600,327 / platform-api 401,132 |
| `q6_topn_by_level` | top-N terms aggregation on `level` | **10,000,000** total, buckets: info 7,001,801 / warn 1,999,628 / error 799,625 / debug 198,946 |
| `q7_tail_last_5m` | tail of the most recent five minutes | **94,800** |

The oracle is a [fixture]: `corpus/generate_corpus.py` computes these counts while it writes the
corpus, and the plan carries them
([fixture] `results/20270101T201106Z/plan.json` sha256
`f65833e59aee91d09aa378468904833473986a83a7ca2d6083df9c619fbeff21`).

The corpus itself is pinned by digest, so the oracle can be re-derived instead of trusted:
`corpus/generate_corpus.py` with `--seed 42` and the anchor of the run reproduces the dataset
byte for byte (`corpus.receipt.json` carries the SHA-256), and the plan carries the counts.

## 3. The query latency

Median over the three runs; the full per-run tables (p50/p95/p99/max, 200 iterations per query)
are in the appendix. Measured in the raw query JSON of each run - warm
[real] `results/20270101T201106Z/queries-warm-20270101T201106Z.json` sha256
`6df37242f274db7d1dd5ae91cda1f5972c04acefad6b07d7e588edf9a3acb5f8`, cold
[real] `results/20270101T201106Z/queries-cold-20270101T201106Z.json` sha256
`c1cd0baa4449a28ab3fbbdd6973b80f3f21680355dd45bb5f9d23d6e658a7c55`.

| query | warm p50 | warm p95 | warm p99 | cold p50 | cold p95 | cold p99 |
|---|---|---|---|---|---|---|
| `q1_time_range_first_hour` | 21.18 ms | 29.03 ms | 39.11 ms | 22.12 ms | 29.84 ms | 33.44 ms |
| `q2_term_level_error` | 10.72 ms | 14.90 ms | 18.02 ms | 10.33 ms | 13.75 ms | 19.58 ms |
| `q3_phrase_connection_refused` | 7.68 ms | 10.07 ms | 11.64 ms | 7.36 ms | 9.64 ms | 11.70 ms |
| `q4_wildcard_service_web` | 22.37 ms | 29.43 ms | 32.30 ms | 22.31 ms | 28.89 ms | 31.82 ms |
| `q5_topn_by_service` | 18.09 ms | 24.39 ms | 25.75 ms | 17.05 ms | 24.28 ms | 28.12 ms |
| `q6_topn_by_level` | 17.51 ms | 24.63 ms | 29.77 ms | 16.98 ms | 22.10 ms | 26.86 ms |
| `q7_tail_last_5m` | 6.01 ms | 7.82 ms | 10.01 ms | 5.92 ms | 7.82 ms | 9.41 ms |

## 4. What the baseline says about Astra (the facts iotaDB is measured against)

1. **Astra has no published image and no Helm chart.** The deployment under test is built from the
   upstream source at commit `ddab12264c074be03cbaaf61b45801df75a2c7b9` (MIT) with the upstream CI
   command, and the shaded jar is streamed into the namespace and run under a digest-pinned JRE 21.
   Reproducing this baseline means building Astra yourself.
2. **The ingest is OpenSearch bulk NDJSON** (`POST /_bulk`, `application/x-ndjson`) against the
   preprocessor. There is no OTLP endpoint (only a Zipkin trace API), and the bulk endpoint
   rejects bodies above ~16 MB, so the batch size is bounded by the request size, not by the data.
3. **The query API is OpenSearch-compatible `POST /_msearch`**, with the Astra-specific limits
   measured here: `hits.total.value` is the number of hits *returned* (the exact count needs an
   aggregation), a range filter is applied to aggregations but not to the returned hits, only one
   top-level aggregation is supported, and every request body must carry a `query` key.
4. **The deployment needs six roles plus ZooKeeper, Kafka and an S3 blob store** - nine pods to
   index ten million events, on one node, with the index tier's searchable state living outside
   the pod's disk.
5. **The searchable state does not survive a restart of the index tier** in this topology: the
   snapshot metadata is not in ZooKeeper and the indexer's data directory is node-local, so a
   restarted indexer publishes nothing and the queries return zero hits. The cold phase therefore
   restarts the query path (query + cache) only.
6. **The sustainable ingest rate is bounded by Astra's own roll-over cost** (the chunk is
   pre-snapshotted locally and copied to the blob store while the indexer is serialised): on this
   node the ceiling is ~36,000 events/s and an unpaced ingest kills the indexer with
   `ChunkRollOverException` (see the ledger).

## 5. Reproducing it

```bash
cd bench/astra-h2h
bash manifests/build-astra-on-build-host.sh ddab12264c074be03cbaaf61b45801df75a2c7b9   # on the build host
./measure.sh --events 10000000 --iterations 200 --warmup 10 --runs 3                   # the matrix
python3 tools/summarise.py --results results --out RESULTS.md.generated
```

`measure.sh` resets the namespace before every run, streams the artefact in, deploys, generates
and exports the corpus, ingests it, runs both query phases, writes the raw JSON plus a per-run
`summary.md` into `results/<utc-timestamp>/`, and deletes the namespace at the end.

The three runs of the published matrix:

| run | started (UTC) | corpus anchor (partition start) | dataset sha256 |
|---|---|---|---|
| `results/20270101T201106Z` | 2027-01-01T20:11:06Z | 1798834467001 | `9422dd7becd88652d104ba0601d4545e34f86376bc448172ef322deaeb943a2d` |
| `results/20270101T202646Z` | 2027-01-01T20:26:46Z | 1798835415696 | `ada7d3dc25a178924dffc8e6550e9a5c10b214077254accf2b38a7fccbe0af74` |
| `results/20270101T204235Z` | 2027-01-01T20:42:35Z | 1798836356456 | `572048a25d40a2c8fb8db725e67f6b50577d106f7305c644f79fa50fbc295317` |

The namespace `astra-h2h` was deleted after the matrix and its absence was confirmed
(`kubectl get namespace astra-h2h` -> `NotFound`).

---

# Appendix: the measured tables (generated by `tools/summarise.py` from the raw JSON)

Runs: 20270101T201106Z, 20270101T202646Z, 20270101T204235Z

## Corpus

| run | events | seed | anchor (partition start) | dataset sha256 | dataset bytes | bulk sha256 |
|---|---|---|---|---|---|---|
| 20270101T201106Z | 10000000 | 42 | 1798834467001 | `9422dd7becd88652d104ba0601d4545e34f86376bc448172ef322deaeb943a2d` | 1933430507 | `be343776eb9efe8f083311bb2df47b1e9b0a86ecf016a740a2dbe88cb55a2409` |
| 20270101T202646Z | 10000000 | 42 | 1798835415696 | `ada7d3dc25a178924dffc8e6550e9a5c10b214077254accf2b38a7fccbe0af74` | 1933430507 | `28ee600e212163c39d54bf478edcef799444864be26edc37548c25199ceedb3d` |
| 20270101T204235Z | 10000000 | 42 | 1798836356456 | `572048a25d40a2c8fb8db725e67f6b50577d106f7305c644f79fa50fbc295317` | 1933430507 | `85c9834a162ee5c0f4f6025afc0e0e86281f5c2d271f6aacd7c0c50cec4f3556` |

## Ingest

| run | docs sent | wall s | events/s | MB/s | batches | batch p50 ms | batch p95 ms | batch p99 ms | failed | fresh-data visible after |
|---|---|---|---|---|---|---|---|---|---|---|
| 20270101T201106Z | 10000000 | 400.296 | 24981.53 | 5.8425 | 2000 | 61.377 | 89.19 | 99.463 | 0 | 5133.1 ms |
| 20270101T202646Z | 10000000 | 400.0 | 24999.99 | 5.8468 | 2000 | 62.261 | 91.185 | 101.318 | 0 | 9055.7 ms |
| 20270101T204235Z | 10000000 | 400.059 | 24996.32 | 5.8459 | 2000 | 61.681 | 89.2 | 100.342 | 0 | 10199.8 ms |

## Storage on disk

| run | S3 blob store (durable Lucene chunks) bytes | Astra local data dir bytes | corpus bytes ingested | durable index bytes per corpus byte |
|---|---|---|---|---|
| 20270101T201106Z | 2024546375 | 2024278843 | 1933430507 | 1.0471 |
| 20270101T202646Z | 1988864938 | 1988597975 | 1933430507 | 1.0287 |
| 20270101T204235Z | 1913661463 | 1913397990 | 1933430507 | 0.9898 |

## Query latency - warm phase (200 iterations per query, after warmup)

| run | query | kind | p50 ms | p95 ms | p99 ms | max ms | exact hit count | oracle |
|---|---|---|---|---|---|---|---|---|
| 20270101T201106Z | q1_time_range_first_hour | time-range filter | 21.766 | 29.074 | 39.108 | 65.115 | 1109786 | True |
| 20270101T201106Z | q2_term_level_error | term full-text | 10.72 | 14.904 | 18.015 | 20.028 | 799625 | True |
| 20270101T201106Z | q3_phrase_connection_refused | phrase | 8.14 | 11.373 | 12.939 | 15.394 | 99360 | True |
| 20270101T201106Z | q4_wildcard_service_web | wildcard | 23.45 | 30.162 | 32.301 | 34.42 | 4199897 | True |
| 20270101T201106Z | q5_topn_by_service | top-N aggregation on service | 18.086 | 24.385 | 25.753 | 27.115 | 10000000 | True |
| 20270101T201106Z | q6_topn_by_level | top-N aggregation on level | 17.506 | 24.626 | 29.298 | 41.045 | 10000000 | True |
| 20270101T201106Z | q7_tail_last_5m | tail of the most recent 5 minutes | 6.214 | 8.073 | 9.005 | 9.122 | 94800 | True |
| 20270101T202646Z | q1_time_range_first_hour | time-range filter | 20.329 | 26.223 | 30.466 | 30.94 | 1109786 | True |
| 20270101T202646Z | q2_term_level_error | term full-text | 11.35 | 16.007 | 25.464 | 30.422 | 799625 | True |
| 20270101T202646Z | q3_phrase_connection_refused | phrase | 7.685 | 10.068 | 11.287 | 26.628 | 99360 | True |
| 20270101T202646Z | q4_wildcard_service_web | wildcard | 22.374 | 29.425 | 33.156 | 35.688 | 4199897 | True |
| 20270101T202646Z | q5_topn_by_service | top-N aggregation on service | 17.483 | 23.567 | 25.736 | 32.883 | 10000000 | True |
| 20270101T202646Z | q6_topn_by_level | top-N aggregation on level | 16.989 | 23.238 | 29.766 | 43.179 | 10000000 | True |
| 20270101T202646Z | q7_tail_last_5m | tail of the most recent 5 minutes | 5.888 | 7.17 | 10.011 | 12.028 | 94800 | True |
| 20270101T204235Z | q1_time_range_first_hour | time-range filter | 21.175 | 29.027 | 40.889 | 52.596 | 1109786 | True |
| 20270101T204235Z | q2_term_level_error | term full-text | 10.679 | 14.712 | 16.765 | 17.868 | 799625 | True |
| 20270101T204235Z | q3_phrase_connection_refused | phrase | 7.236 | 9.938 | 11.642 | 14.463 | 99360 | True |
| 20270101T204235Z | q4_wildcard_service_web | wildcard | 21.504 | 28.114 | 30.704 | 37.221 | 4199897 | True |
| 20270101T204235Z | q5_topn_by_service | top-N aggregation on service | 26.477 | 36.458 | 41.672 | 58.525 | 10000000 | True |
| 20270101T204235Z | q6_topn_by_level | top-N aggregation on level | 25.935 | 33.035 | 37.562 | 42.921 | 10000000 | True |
| 20270101T204235Z | q7_tail_last_5m | tail of the most recent 5 minutes | 6.012 | 7.822 | 13.786 | 14.294 | 94800 | True |

## Query latency - cold phase (200 iterations per query, after warmup)

| run | query | kind | p50 ms | p95 ms | p99 ms | max ms | exact hit count | oracle |
|---|---|---|---|---|---|---|---|---|
| 20270101T201106Z | q1_time_range_first_hour | time-range filter | 22.928 | 31.618 | 37.564 | 49.006 | 1109786 | True |
| 20270101T201106Z | q2_term_level_error | term full-text | 10.681 | 13.751 | 19.577 | 24.587 | 799625 | True |
| 20270101T201106Z | q3_phrase_connection_refused | phrase | 7.464 | 9.642 | 13.537 | 85.705 | 99360 | True |
| 20270101T201106Z | q4_wildcard_service_web | wildcard | 22.314 | 29.253 | 32.582 | 34.411 | 4199897 | True |
| 20270101T201106Z | q5_topn_by_service | top-N aggregation on service | 17.753 | 25.376 | 31.026 | 51.44 | 10000000 | True |
| 20270101T201106Z | q6_topn_by_level | top-N aggregation on level | 17.223 | 23.944 | 26.857 | 26.982 | 10000000 | True |
| 20270101T201106Z | q7_tail_last_5m | tail of the most recent 5 minutes | 5.917 | 7.644 | 9.645 | 12.688 | 94800 | True |
| 20270101T202646Z | q1_time_range_first_hour | time-range filter | 20.374 | 26.451 | 30.768 | 40.928 | 1109786 | True |
| 20270101T202646Z | q2_term_level_error | term full-text | 10.33 | 17.708 | 24.152 | 32.866 | 799625 | True |
| 20270101T202646Z | q3_phrase_connection_refused | phrase | 7.361 | 9.817 | 11.696 | 18.023 | 99360 | True |
| 20270101T202646Z | q4_wildcard_service_web | wildcard | 22.493 | 28.887 | 31.823 | 34.79 | 4199897 | True |
| 20270101T202646Z | q5_topn_by_service | top-N aggregation on service | 17.053 | 23.817 | 28.119 | 35.031 | 10000000 | True |
| 20270101T202646Z | q6_topn_by_level | top-N aggregation on level | 16.985 | 21.671 | 25.187 | 27.49 | 10000000 | True |
| 20270101T202646Z | q7_tail_last_5m | tail of the most recent 5 minutes | 5.813 | 7.851 | 9.411 | 10.396 | 94800 | True |
| 20270101T204235Z | q1_time_range_first_hour | time-range filter | 22.124 | 29.843 | 33.442 | 47.804 | 1109786 | True |
| 20270101T204235Z | q2_term_level_error | term full-text | 10.14 | 13.714 | 16.794 | 33.059 | 799625 | True |
| 20270101T204235Z | q3_phrase_connection_refused | phrase | 7.282 | 9.16 | 11.461 | 15.196 | 99360 | True |
| 20270101T204235Z | q4_wildcard_service_web | wildcard | 20.965 | 27.451 | 29.523 | 30.945 | 4199897 | True |
| 20270101T204235Z | q5_topn_by_service | top-N aggregation on service | 17.042 | 24.282 | 27.481 | 28.314 | 10000000 | True |
| 20270101T204235Z | q6_topn_by_level | top-N aggregation on level | 16.485 | 22.102 | 27.742 | 37.912 | 10000000 | True |
| 20270101T204235Z | q7_tail_last_5m | tail of the most recent 5 minutes | 5.944 | 7.817 | 9.075 | 12.11 | 94800 | True |

## Hit-count oracle (exact counts the iotaDB side must reproduce)

| run | query | expected (corpus plan) | measured | match |
|---|---|---|---|---|
| 20270101T201106Z | q1_time_range_first_hour | 1109786 | 1109786 | True |
| 20270101T201106Z | q2_term_level_error | 799625 | 799625 | True |
| 20270101T201106Z | q3_phrase_connection_refused | 99360 | 99360 | True |
| 20270101T201106Z | q4_wildcard_service_web | 4199897 | 4199897 | True |
| 20270101T201106Z | q5_topn_by_service | web-gateway=2398675; web-frontend=1801222; checkout-api=1501065; billing-worker=1299232; search-indexer=1097976; auth-service=900371; notification-worker=600327; platform-api=401132 | 10000000 | True |
| 20270101T201106Z | q6_topn_by_level | info=7001801; warn=1999628; error=799625; debug=198946 | 10000000 | True |
| 20270101T201106Z | q7_tail_last_5m | 94800 | 94800 | True |
| 20270101T202646Z | q1_time_range_first_hour | 1109786 | 1109786 | True |
| 20270101T202646Z | q2_term_level_error | 799625 | 799625 | True |
| 20270101T202646Z | q3_phrase_connection_refused | 99360 | 99360 | True |
| 20270101T202646Z | q4_wildcard_service_web | 4199897 | 4199897 | True |
| 20270101T202646Z | q5_topn_by_service | web-gateway=2398675; web-frontend=1801222; checkout-api=1501065; billing-worker=1299232; search-indexer=1097976; auth-service=900371; notification-worker=600327; platform-api=401132 | 10000000 | True |
| 20270101T202646Z | q6_topn_by_level | info=7001801; warn=1999628; error=799625; debug=198946 | 10000000 | True |
| 20270101T202646Z | q7_tail_last_5m | 94800 | 94800 | True |
| 20270101T204235Z | q1_time_range_first_hour | 1109786 | 1109786 | True |
| 20270101T204235Z | q2_term_level_error | 799625 | 799625 | True |
| 20270101T204235Z | q3_phrase_connection_refused | 99360 | 99360 | True |
| 20270101T204235Z | q4_wildcard_service_web | 4199897 | 4199897 | True |
| 20270101T204235Z | q5_topn_by_service | web-gateway=2398675; web-frontend=1801222; checkout-api=1501065; billing-worker=1299232; search-indexer=1097976; auth-service=900371; notification-worker=600327; platform-api=401132 | 10000000 | True |
| 20270101T204235Z | q6_topn_by_level | info=7001801; warn=1999628; error=799625; debug=198946 | 10000000 | True |
| 20270101T204235Z | q7_tail_last_5m | 94800 | 94800 | True |

## Per-process memory and CPU (sampled every 5 s from /proc inside each Astra pod)

| run | pod | samples | max RSS MiB | median RSS MiB | mean CPU % |
|---|---|---|---|---|---|
| 20270101T201106Z | astra-cache-544699997d-dgl2r | 12 | 2094.8 | 1335.7 | 331.6 |
| 20270101T201106Z | astra-cache-544699997d-vmv9l | 59 | 1513.8 | 525.4 | 63.8 |
| 20270101T201106Z | astra-index-84b84654ff-4gtfs | 71 | 3295.0 | 1727.4 | 169.1 |
| 20270101T201106Z | astra-manager-6bd84d4b78-q7qsq | 71 | 365.9 | 364.1 | 1.1 |
| 20270101T201106Z | astra-preprocessor-87656c9bd-fvdbj | 70 | 787.7 | 784.9 | 29.3 |
| 20270101T201106Z | astra-query-79c6777c84-kd9wh | 11 | 1000.1 | 682.3 | 60.0 |
| 20270101T201106Z | astra-query-79c6777c84-sssds | 58 | 1057.9 | 366.0 | 12.6 |
| 20270101T201106Z | astra-recovery-58f4fd6686-xpwxf | 70 | 287.8 | 286.6 | 1.0 |
| 20270101T202646Z | astra-cache-544699997d-2799c | 12 | 1416.5 | 1081.5 | 318.0 |
| 20270101T202646Z | astra-cache-544699997d-rlt4n | 59 | 1863.6 | 506.0 | 62.1 |
| 20270101T202646Z | astra-index-84b84654ff-727x4 | 70 | 1881.6 | 1523.7 | 182.0 |
| 20270101T202646Z | astra-manager-6bd84d4b78-58m9x | 70 | 312.7 | 311.0 | 1.1 |
| 20270101T202646Z | astra-preprocessor-87656c9bd-5gjt4 | 70 | 809.3 | 803.8 | 30.1 |
| 20270101T202646Z | astra-query-79c6777c84-6w28s | 58 | 978.6 | 344.9 | 11.6 |
| 20270101T202646Z | astra-query-79c6777c84-8mnxb | 11 | 942.0 | 650.8 | 64.3 |
| 20270101T202646Z | astra-recovery-58f4fd6686-9xf6n | 70 | 284.0 | 283.1 | 1.0 |
| 20270101T204235Z | astra-cache-544699997d-rc479 | 11 | 2175.4 | 1233.2 | 304.7 |
| 20270101T204235Z | astra-cache-544699997d-w2fcq | 60 | 1810.5 | 518.5 | 66.0 |
| 20270101T204235Z | astra-index-84b84654ff-l987m | 72 | 3863.5 | 3580.1 | 172.1 |
| 20270101T204235Z | astra-manager-6bd84d4b78-87l7d | 72 | 310.0 | 308.4 | 1.0 |
| 20270101T204235Z | astra-preprocessor-87656c9bd-fnp7z | 72 | 799.4 | 795.2 | 28.8 |
| 20270101T204235Z | astra-query-79c6777c84-js8lk | 60 | 1066.7 | 346.8 | 12.4 |
| 20270101T204235Z | astra-query-79c6777c84-thq6z | 12 | 962.3 | 672.4 | 58.0 |
| 20270101T204235Z | astra-recovery-58f4fd6686-2zl4c | 72 | 276.2 | 273.4 | 0.9 |

