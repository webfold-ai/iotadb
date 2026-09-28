# sangdb-bench

Empirical evaluation, micro-benchmarks, integration tests, and reproducible
results for the **sangdb + hashtrinity + ontology / cell-CRDT** stack
(sangdb::ontology::conflicts::resolve_by_max is the cell-level CRDT
primitive — `merge_max_converges` in `sanguine/proof/Closures/Applied/OntologyClosure.lean`
proves `max` over any `LinearOrder` is CRDT).

## Subdirs

| dir | purpose |
|---|---|
| `benches/` | Criterion-style Rust benches (sangdb::ontology, hashtrinity, biota-sheets integration) |
| `eval/`    | End-to-end eval scripts (CRDT-correctness, scalability, regression) |
| `tests/`   | Cross-crate integration tests |
| `results/` | Per-run JSON outputs, CSVs, plots. Subdir per bench/eval |
| `docker/`  | debian-slim + alpine + ubuntu container definitions for the bench runs |
| `scripts/` | The shell orchestration: build, run-all, collect |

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
