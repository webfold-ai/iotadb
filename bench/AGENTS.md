# iotadb-bench — agent rules

This repo benchmarks **iotadb, the real store**. Read this before writing a line.

## THE rule (violated 2026-09-29 — do not repeat it)

**You do not hand-wire storage.** Not a `HashMap<String, Vec<T>>`, not a `Vec<Value>` behind a
Mutex, not "a small in-memory store for now". iotadb IS the store:

| need | iotadb face / API | entry point (`iotadb` lib.rs) |
|---|---|---|
| KV / row | row face, `Table<K,V>` (`K: Eq + Coord`) | top of lib.rs, faces map |
| GROUP BY / metrics aggregation | **column** face — `fold_group`, `group_sum` (51–517× vs DuckDB, measured) | lib.rs `// ── column · foldKey` |
| full-text / log search | **posting** face — LXS3 `Bm25Index::build` + `LexBm25Segment::member_ids/prefix_ids` (membership 4× vs regex was measured on the removed `PostingIndex`; not re-measured on LXS3) | lib.rs `// ── posting · membership` |
| ANN | **vector** face — `lsh::LshIndex` | `src/lsh.rs` |
| ACL / authz | **edge** face — `rel_store::DurableRel` | `src/rel_store.rs` |
| durable versioned storage | **Lorelake** — `commit_indexed` / `append_indexed` / `artifact` / `seal_to_dir` / `load_from_dir` | lib.rs `pub struct Lorelake` |
| streaming / append-only | `Log<T>` (+ `iotadb::otlp` decode arm, poison-is-friction Law) | lib.rs `pub struct Log` |

This is `rust-implementation-spec.md` **MIG-4** ("new storage MUST live in iotadb/lorelake —
a new shell is a new prison") and **MIG-1** ("zero std maps", the Clippy denylist). A
`HashMap`-as-database in a server is a violation, not a prototype.

## Wire adapters (`crates/iotadb-telemetry-wire`)

The Quickwit/VM wire adapters MUST embed the real store: serving structures may be in-RAM
(caches over the substrate), but durability goes through `Lorelake`
(`commit_indexed` + `seal_to_dir` on a tick, `load_from_dir` at boot). Durability claims
require a **SIGKILL test through the real store** — a claim measured against an in-memory
HashMap is false and will be corrected publicly (it was, 2026-09-29, RESULTS.md).

## Definition of Done (DoD)

`governance/STANDARD.md` (five pillars, aeneas/lean for algebraic kernels,
`governance/bin/webfold-governance-check` enforces). Claims: `MEASURED-*` needs a dated raw
file + paired `.provenance.json`; `VERIFIED` needs the Lean theorem. No claim upgrades by
editing prose.

### Pillar categories (the checker's greppable names)

- **primary-artifact-grounding**: code is wired into the build, not stubbed — primary artifact grounding. Pillar 1.
- **non-vacuous-complexity-bounds**: every kernel has a stated admissible domain and a
  partiality / complexity contract. Pillar 2.
- **formal-verification-via-aeneas-lean**: core algebraic kernels resolve to Lean 4
  theorems (Charon + Aeneas translate; `proof/` + `lakefile.lean` builds clean with 0
  sorries, 0 axioms). Pillar 3.
- **falsifiable-mutation-controls**: every critical invariant has a BASELINE→MUTANT→RESTORE
  proof in `tools/<name>/controls.sh`. Pillar 4.
- **clean-pass-perimeter-performance** (the clean system pass + trusted perimeter +
  measured efficiency pillars): `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets --locked -- -D warnings`,
  `cargo test --workspace --locked`; owned source ≤ 1500 LOC (perimeter bound);
  per-dir ≤ 12 files; and performance claims carry a sibling evidence pointer.
  Pillars 5 + 5b.

The check is `webfold-governance-check` (run from any repo root or `--repo PATH`).
Wave 1 of the spbench/caretaker/faultbox meta-lift lands all of [a]–[e] green for
`iotadb-bench` (proof/S3Chaos.lean is the aeneas artifact; S3ChaosProofs.lean the
hand-written theorems; crates/iotadb-bench-s3chaos/ the lifted Antithesis workload).

## Peer benchmarks

`bench/competitive/` — CONTRACTS.md is the comparison boundary; `ADVERTISED-BENCHMARKS.md`
holds vendor claims (reference-only, never our numbers); FAILURE-LEDGER.json records every
failed run.
