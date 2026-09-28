# sangdb-bench

Empirical evaluation, micro-benchmarks, integration tests, and reproducible
results for the **sangdb + hashtrinity + ontology / cell-CRDT** stack
(sangdb::ontology::conflicts::resolve_by_max is the cell-level CRDT
primitive — `merge_max_converges` in `sanguine/proof/Closures/Applied/OntologyClosure.lean`
proves `max` over any `LinearOrder` is CRDT).

## Subdirs

| dir | purpose |
|---|---|
| `crates/sangdb-bench-h2h/benches/` | **Migrated incumbent-comparison benches** — vs_alternatives (BTreeMap, phf, IndexMap, micromap), vs_concurrent (DashMap, Flurry, Papaya, Flashmap), vs_entropymap (entropy-map), vs_dtoa (dtoa/itoa), comprehensive (std HashMap, hashbrown), encircle, loop_vs_trinity |
| `crates/sangdb-bench-h2h/examples/` | groupby_clickhouse.rs — hashtrinity vs hashbrown + ClickHouse via TSV (the `clickbench` GROUP BY primitive) |
| `benches/` | Criterion-style Rust benches (sangdb::ontology, hashtrinity, biota-sheets integration) |
| `eval/`    | End-to-end eval scripts (CRDT-correctness, scalability, regression) |
| `tests/`   | Cross-crate integration tests |
| `results/` | Per-run JSON outputs, CSVs, plots. Subdir per bench/eval |
| `docker/`  | debian-slim + alpine + ubuntu container definitions for the bench runs |
| `scripts/` | The shell orchestration: build, run-all, collect |

## Migrated incumbent benches

These were all previously living in `webfold/drafts/hashtrinity-vs-specialized-maps/bench/`
and `webfold/drafts/autofold-vs-auto/standalone/autofold-standalone/hashtrinity/benches/`.
Moved here 2026-09-28 so the sangdb-bench repo carries the empirical evidence directly:

| bench | vs | source |
|---|---|---|
| `vs_alternatives` | BTreeMap, phf, IndexMap, micromap | hashtrinity-vs-specialized-maps |
| `vs_concurrent` | DashMap, Flurry, Papaya, Flashmap | hashtrinity-vs-specialized-maps |
| `vs_entropymap` | entropy-map (Cloudflare MPHF) | hashtrinity-vs-specialized-maps |
| `vs_entropymap_categorical` | entropy-map on enum keys | hashtrinity-vs-specialized-maps |
| `vs_dtoa` | dtoa/itoa/std::fmt serialization | autofold/hashtrinity |
| `comprehensive` | std::HashMap, hashbrown | autofold/hashtrinity |
| `encircle` | (encircle face microbenches) | autofold/hashtrinity |
| `loop_vs_trinity` | raw HashMap loop vs fold-ext | autofold/hashtrinity |
| `groupby_clickhouse` example | hashbrown, ClickHouse (binary) | autofold/hashtrinity |
| `groupby-clickhouse.sh` | shell harness for ClickHouse binary | autofold/hashtrinity |

To run a ClickHouse comparison end-to-end (needs `clickhouse` binary on $PATH):

```bash
./scripts/groupby-clickhouse.sh /usr/bin/clickhouse 200000 200000
# emits /tmp/gb_200000_200000.tsv, runs clickhouse-local GROUP BY on it,
# then our Rust groupby on the same data, and prints both numbers.
```

## Database head-to-head (in progress)

The paper family in `webfold/drafts/by-project/sangdb.md` lists 210 incumbent comparisons;
the subset that's actually wired up as Rust benches is currently the eight migrated above
plus the 5 sangdb-specific microbenches (`crdt_correctness`, `store_throughput`,
`ontology_merge`, `replication_latency`).

The next push: wire `vs_duckdb`, `vs_clickhouse`, `vs_postgres`, `vs_redis`, `vs_kafka`,
`vs_s3`, `vs_huggingface` against the actual database binaries (Docker images in
`docker/`). Each is gated behind a feature so the workspace builds cold without spinning
up a Kafka cluster — `cargo bench --features "sangdb-bench-bin/h2h-all"` enables all of
them.

## Stack matrix

| crate | version | role |
|---|---|---|
| `sangdb` | 0.1.0 | ontology, conflicts, store, raw_sync, server |
| `hashtrinity` | latest | `Table`-backed store (the `K::Coord` generic + per-face fold) |
| `biota-sheets` | 0.1.0 | spreadsheet benchmark host (cell CRDT endpoint, xlsx I/O) |
| `ironcalc` | git | formula engine — embedded in biota-sheets |
| `modelfold` | 0.1.0 | regression / ridge / SSE-Fold (used in some regression evals) |

## Running

### Quick CPU local bench

```bash
./scripts/run-all.sh    # benches + small evals, single machine, release
```

### Container runs (reproducible)

```bash
docker build -f docker/alpine.Dockerfile -t sangdb-bench:alpine .
docker run --rm -v $(pwd)/results:/bench/results sangdb-bench:alpine
```

### Compare across base images

`docker/run-matrix.sh` builds debian-slim, alpine, ubuntu and benchmarks each.

## Reproducibility

- Each result JSON embeds the `git describe` of every dep at bench time
- `scripts/lock-deps.sh` writes a Cargo.lock snapshot + env hash
- `results/<bench>/<date>/manifest.json` is what you cite in a paper

## Migrated from

- `biota/sheets/benches/edit_roundtrip.sh` — biota-side end-to-end + delta timing
- `biota/plant/bench.rs` — fold-train dispatcher (moved out-of-tree so biota stays a small lib)
- `biota/cast/bench.rs` — architecture sweep (kept in cast for compatibility)

This repo is **read-only benchmark artefact**: results/ are write-once
files per run, benches/eval/tests are the only mutable surface.
