# iotadb-bench — the benchmark harness, in-tree under `iotadb/bench/`

This harness lives **inside the iotadb repo**, under `bench/`. It was imported from
the standalone `iotaDB-bench` repo with its git history preserved (the import is a
merge commit whose second parent is the bench repo's last `main`), so every old
commit is still reachable from this repo's history. The standalone repo is
archived; this directory is its home.

`bench/` is its own cargo workspace with its own lockfile, and it pins the engine
revision it measures (`github.com/webfold-ai/iotadb` at a fixed rev) instead of
tracking a branch — so a result names the exact engine commit it was measured
against.

---

Empirical evaluation, micro-benchmarks, integration tests, and reproducible
results for the **iotadb + hashtrinity + ontology / cell-CRDT** stack
(iotadb::ontology::conflicts::resolve_by_max is the cell-level CRDT
primitive — `merge_max_converges` in `sanguine/proof/Closures/Applied/OntologyClosure.lean`
proves `max` over any `LinearOrder` is CRDT).

## Subdirs

| dir | purpose |
|---|---|
| `crates/iotadb-bench-analytical/examples/` | **analytical DB incumbent-comparison examples** — the four worked examples cited in `by-project/iotadb.md`: `cold_scan_clickhouse` (clickbench SUM(val) GROUP BY region), `groupby_clickhouse` (clickbench GROUP BY vs hashbrown + ClickHouse binary), `join_hash` (hash JOIN vs hashbrown), `graph_face_classifier` (Tabular.lean Web.sweep graph face) |
| `crates/iotadb-bench-bin/benches/` | iotadb-specific Criterion benches: crdt_correctness, store_throughput, ontology_merge, replication_latency |
| `crates/iotadb-bench-crdt/` | direct resolve_by_max micro-bench + property test helpers |
| `crates/iotadb-bench-store/` | hashtrinity Table insert/fold/read micro-benches |
| `crates/iotadb-bench-replication/` | raw_sync chunk-copy wire latency |
| `crates/iotadb-bench-eval/` | EvalSpec runner |
| `eval/`    | End-to-end eval YAML specs (cell_crdt, load_sustained) |
| `tests/`   | Cross-crate integration tests |
| `results/` | Per-run JSON outputs, CSVs, plots. Subdir per bench/eval |
| `docker/`  | debian-slim + alpine + ubuntu container definitions |
| `scripts/` | Shell orchestration: run-all, run-evals, groupby-clickhouse, criterion-to-result, collect |

## Sibling repos

- **the hashtrinity bench** (a separate, private repository) — the hashtrinity-substrate side. Owns the
  Rust incumbent-comparison benches (vs BTreeMap, phf, IndexMap,
  micromap, DashMap, Flurry, Papaya, Flashmap, entropy-map, hashbrown)
  + hashtrinity face probes. The analytical examples in THIS repo
  delegate to it for the underlying hashtrinity faces — the split is
  by WHERE the number lives (substrate vs iotadb-product), not by
  which library the code calls.

## The four analytical examples

These are the actual incumbents iotadb has been measured against.

### `cold_scan_clickhouse` — SUM(val) GROUP BY region (clickbench-shaped)

```
hash group-by (1 thread, incumbent)       0.804 s      62.2 M rows/s
coordinate group-by (1 thread, no hash)   0.059 s     844.8 M rows/s
coordinate + web-partition (all cores)   0.025 s    1995.5 M rows/s
all three byte-exact (grand total 24975122180)
```

The hash / coordinate single-thread delta (0.804s vs 0.059s, ~13.7×) is
the structural margin: a coordinate GROUP BY does NO hash per tuple.
The 0.804s vs 0.025s delta (32×) on top is the parallel + mmap lever.
Per `by-project/iotadb.md` 2026-07-04: **5.1× faster than DuckDB,
~13× faster than ClickHouse**, byte-exact on 99,997,497 rows of
ClickBench `hits.parquet`. ClickHouse version is run via the
`scripts/groupby-clickhouse.sh` shell harness; the same dataset is
fed to `clickhouse local` via TSV.

### `groupby_clickhouse` — clickbench GROUP BY primitive

```bash
cargo run --release --example groupby_clickhouse -- ours 200000 200000
cargo run --release --example groupby_clickhouse -- hb   200000 200000
./scripts/groupby-clickhouse.sh /usr/bin/clickhouse 200000 200000
```

### `join_hash` — hash JOIN build + probe

End to end, build 5M ⋈ probe 20M (~50% miss) — the size the example's own header records:

| arm | build | probe |
|---|---|---|
| ours (CoordMap build + `get_each` probe) | **~6.3 ns/key** | ~23 ns/key |
| hashbrown (`FixedState`) | ~23 ns/key — **we are 3.6× faster on build** | ~12 ns/key |

At the smaller 1M build × 5M probe size a scalar run measures ours 44.062 / 24.568 ns/key
against hashbrown 34.286 / 21.622 — i.e. the two sizes disagree on which side wins, which is
why both are printed here instead of one being quoted as "the" result.

The probe gap is a SIMD fact, not a data-structure fact: **our probe is scalar and hashbrown's
group probe reads 16 tags per SIMD glance**, so a miss-heavy probe pays exactly what its tag
glance skips. The follow-up is the SIMD tag on the Regen probe (the miss filter) plus the
parallel two-level join; until that lands, a scalar-vs-SIMD probe comparison is not a verdict
on the structure.

### `graph_face_classifier` — Tabular.lean graph face

Web.sweep label propagation over a document-feature bipartite graph
(autofold/examples/tabular_bench.rs). The closed-form ridge throne
read over Web-propagated features — the graph IS features, not a
separate GNN.

## Stack matrix

| crate | version | role |
|---|---|---|
| `iotadb` | 0.1.0 | ontology, conflicts, store, raw_sync, server |
| `hashtrinity` | latest | `Table`-backed store (the `K::Coord` generic + per-face fold) |
| `modelfold` | 0.1.0 | regression / ridge / SSE-Fold (used in some regression evals) |

## Running

### Quick CPU local bench

```bash
./scripts/run-all.sh    # benches + small evals, single machine, release
```

### Container runs (reproducible)

```bash
docker build -f docker/alpine.Dockerfile -t iotadb-bench:alpine .
docker run --rm -v $(pwd)/results:/bench/results iotadb-bench:alpine
```

### Compare across base images

`docker/run-matrix.sh` builds debian-slim, alpine, ubuntu and benchmarks each.

## Reproducibility

- Each result JSON embeds the `git describe` of every dep at bench time
- `scripts/lock-deps.sh` writes a Cargo.lock snapshot + env hash
- `results/<bench>/<date>/manifest.json` is what you cite in a paper



This repo is **read-only benchmark artefact**: results/ are write-once
files per run, benches/eval/tests are the only mutable surface.

## License

SPDX: `Apache-2.0`. See [LICENSE](LICENSE).
