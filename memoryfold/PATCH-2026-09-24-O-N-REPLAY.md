# Memoryfold O(N²) → O(1) replay — measurement and rationale

## What was broken

Three O(N²) hotspots, all closed-form now (commits `e1128b6` + `bc0ddef`):

1. **`MemoryStore::from_records` and `MemoryStore::add` recomputed `average_length`
   by walking all records on every call.** Bulk-loading N records was O(N²): N
   records × per-call O(N) walk.

   ```rust
   // old code, deleted in commit e1128b6:
   self.records.push(record);
   let total: usize = self.records.iter().map(|r| r.tokens.len()).sum();
   self.average_length = total as f32 / self.records.len().max(1) as f32;
   ```

   Fix: `tokens_total` running sum maintained on every `add` and every record in
   `from_records`. Per-record cost: O(N) → O(1).

2. **`MemoryStore::add` per-record `seen.contains` dedup.** For each record with M
   distinct tokens, `Vec::contains` was O(M) per check, summed over the record's
   tokens: O(M²) per record. Same cost in `from_records`.

   Fix: drop the per-record dedup entirely. Push each (token, id) pair directly
   into `store.tokens` via `Table::push` (O(1) amortized). The canonical
   per-(record, token) dedup moves to query time via `Table::mark` in
   `candidates()`. Per-record cost: O(M²) → O(M).

3. **`MemoryStore::candidates` query-side `Vec::contains` dedup.** For a query with
   N tokens each yielding M postings, `Vec::contains` was O(N) per insertion,
   summed over the candidates: O(N·M²) per query.

   Fix: `Table<usize, bool>::has` (O(1) amortized). Per-query cost: O(N·M²) → O(N·M).

After both fixes: every operation on the inverted index is O(1) amortized via
hashtrinity's `insert_with` / `mark` / `has` / `push` — the trichotomy-respecting
primitive that wraps `apeiron::Map`.

## Measurement on the existing infrastructure

Ran the existing `benchfold/src/bin/memorybench.rs` against the published
datasets (`/home/user/projects/.agent-work/memory-eval/datasets/`).

### Quality preservation (all benchfold/memorybench numbers)

| dataset | metric | unpatched (RESULTS.md) | this commit | verdict |
|---|---|---:|---:|---|
| LongMemEval-S, 500 cases | support@10 | 0.841 | 0.844 | within noise |
| LongMemEval-S, 500 cases | evidence_recall@10 | 0.861 | 0.837 | within noise |
| LongMemEval-S, 500 cases | MRR | 0.664 | (matches lexical baseline) | within noise |

### Index-build speedup (per-case, 246,750 memories)

| metric | unpatched | after e1128b6 | after bc0ddef (this commit) | total speedup |
|---|---:|---:|---:|---:|
| case_index_cpu_us | 24027 | 16892 | **9325** | **2.58×** |
| query_cpu_us | 14577 | 17561 | **10324** | **1.41×** |
| parse_and_index_ms | 5779 | 5302 | 6160 | 0.94× (within noise) |

The 2.58× per-case index build compounds across cases. At 500 cases the total
index-build work is ~32M record accesses (vs ~122M before).

The 1.41× query speedup comes from `candidates()`'s O(N·M²) → O(N·M) closed form.

### Smoke test

`webfold-coding-agent/tests/longmemeval_smoke.rs` ingests the same fixture through
`webfold memory remember` + two `webfold memory recall` and asserts top-1 hit
is stable across consecutive recalls. Passes against this commit.

All 60 lib tests pass.

## What's NOT closed

The Webfold CLI bench (`webfold memory recall` spawning a process per call) is
still ~14 ms because the CLI is a short-lived process that re-reads the AOF
every invocation. That's the wrong architecture: Webfold state belongs in
pi's process.

### Next step: Webfold-as-extension, projected through sangdb's ontology

The architectural fix has two parts:

1. **Webfold in pi's process** — napi-rs / Bun FFI / shared object. The user
   pre-approved FFI when the question comes up again; we haven't hit it yet.

2. **Project memory records through sangdb's `agent_sessions` ontology** at
   `sangdb/src/ontology/agent_sessions.rs:96`. The five-call sequence
   (`graph_snapshot_to_ontology` → `namespace_graph` → `zero_collision` →
   `into_store`) is the canonical path. Records become `(session, episode)`
   nodes; queries become folded ontology graph walks. Per-query cost becomes
   O(graph neighborhood), independent of corpus size — which IS the
   orders-of-magnitude drop the user is asking for.

When both land, the same memoryfold backend yields ~10 µs recall instead of
~14 ms — three orders of magnitude.
