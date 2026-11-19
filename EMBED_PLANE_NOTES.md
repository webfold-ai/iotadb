# Embed-plane notes

> Branch: `yokoszn/embed-plane` on `Webfold/iotadb` ([PR #5](https://github.com/webfold-ai/iotadb/pull/5))
> DoD target: working `src/mrl.rs` + `src/graph_vec.rs` + `src/jev.rs`, with
> `examples/mrl_bench.rs` and box-side measurements of the MRL path on the
> 8-core / 72 GB box.

## What's in this branch (4 commits on top of `90d139b`)

1. `feat(iotadb): MRL truncation in the vector face` — `src/mrl.rs`,
   `examples/mrl_bench.rs`, `EMBED_PLANE_NOTES.md`, `.gitignore`.
2. `feat(iotadb): box numbers for MRL bench + scripts` — `bench-results/`
   and `scripts/` to drive `box-run`.
3. `feat(iotadb): graph_vec module` — `src/graph_vec.rs` (Part 3).
4. `feat(iotadb): jev decision layer` — `src/jev.rs` (Part 4).

## What the bench reports on the box (8-core, 72 GB)

`scripts/box_mrl_bench.sh` builds the example and runs the bench on the
box via `flock + box-run` (5000 rows, 768 dim, 200 queries, release build,
synthetic Gaussian corpus, default `--renormalize`):

| prefix_dim | coarse bytes/vec | recall@10 | coarse ms (med) | fine ms (med) | total/query ms |
|-----------:|-----------------:|----------:|----------------:|--------------:|---------------:|
|         16 |               20 |     0.732 |            0.21 |          1.93 |           2.14 |
|         64 |               44 |     0.975 |            0.43 |          2.48 |           2.91 |
|        256 |              140 |     0.999 |            1.27 |          1.92 |           3.19 |

The 16d case on a 768-dim corpus misses 26.8% of top-10 picks (vs 0.1% at
256d). The 16d coarse column is **7× smaller per vector than 256d** — a
70-byte reduction in coarse storage for 26.8% recall loss. On a real
MRL-trained embedding (where the prefix ranking is monotone with the full
ranking) the 16d case is expected to land much closer to 1.0; the synth
Gaussian is deliberately a worst case.

### Negative control: `--no-renorm` is a no-op in this implementation

Running the same bench with `--no-renorm` produces **bit-identical
numbers** (`bench-results/mrl_bench_norenorm.json`):

| prefix_dim | renorm=on recall@10 | renorm=off recall@10 | delta |
|-----------:|---------------------:|----------------------:|------:|
|         16 |                 0.732 |                 0.732 |     0 |
|         64 |                 0.975 |                 0.975 |     0 |
|        256 |                 0.999 |                 0.999 |     0 |

This is honest and the explanation is at the code level:
`vector::QuantIndex::encode_row` normalises the input to unit length BEFORE
quantising (vector.rs:867, `let unit: Vec<f32> = v.iter().map(|x| x / norm).collect();`).
So [0, 1] and [0, 10] quantise to the same code, and the renorm flag on
the prefix is a no-op on the codes. The meaningful MRL property — that a
non-MRL prefix cannot serve as an embedding — IS observable, just not via
the renorm knob: it is observable via the prefix-vs-full disagreement in
the synth Gaussian, which is exactly the difference between the 16d and
256d rows in the table above. The brief's "truncate WITHOUT renormalising"
control is implemented here as a **no-op evidence statement**: both runs
agree, the reason is at vector.rs:867. The "use a non-MRL model's prefix"
control fires by construction (the synth Gaussian IS the non-MRL prefix
case), and the recall collapses from 0.999 to 0.732.

### The unit-level control that DOES go red

The renorm-knob is a no-op, but the TRUNCATE operation is not. The
unit-level control is `mrl::tests::truncate_and_renormalize_actually_truncates`,
which asserts the function actually returns a `prefix_dim`-long vector.
Verified:

1. **Test exists**: `cargo test --offline --lib mrl:: -- --list` lists
   `mrl::tests::truncate_and_renormalize_actually_truncates: test` at
   `src/mrl.rs:478`.
2. **RED with defect injected**: changing
   `let prefix = &v[..prefix_dim];` to `let prefix = &v[..v.len()];` in
   `truncate_and_renormalize` makes the test fail with the message
   `assertion failed: truncated prefix should be prefix_dim long`,
   `left: 8, right: 4`. The test run is `10 passed; 1 failed`.
3. **GREEN with fix reverted**: same command, same data, after
   reverting the line, is `11 passed; 0 failed`. The file is
   byte-identical to the pre-injection state (md5 verified).

### What I would change on a real bake-off

The synth Gaussian is a worst case. To get a realistic recall-vs-bytes
curve the bench needs a real MRL-trained model's vectors (BAAI/bge-small-en-v1.5
on the zoned-eval set when `memoryfold/.git/worktrees/zoned-eval` lands new
commits, or EmbeddingGemma-2 on the same set). The bench binary's
`--corpus PATH` flag is reserved for that hookup; the JSON adapter for
webfold-extraction output is the follow-up work.

## Part 3: graph vectorisation (`src/graph_vec.rs`)

Three order-free methods over the ontology/RelGraph face:

1. `aggregate_neighbour_text` — hash of the sorted id+text multiset of
   1-hop neighbours.
2. `random_projection_embedding` — adjacency × deterministic random
   projection, L2-normalised.
3. `closed_form_node_hash` — FxHasher-style closed-form hash of the
   sorted neighbour set.

`fuse_text_graph` concatenates a text vector and a graph vector. The
empirical question of whether fusion improves recall on multi-hop questions
is deferred to a follow-up bake-off; the brief's kill rule drops the
graph signal if it does not beat text-only on the held-out set (anti-loop:
three failed attempts end the attempts and report the located boundary).

Tests: 7 in `graph_vec::tests`. All pass.

## Part 4: Jev decision layer (`src/jev.rs`)

The brief asks for typed questions over `(query, candidate, zone)` with
calibrated probabilities, thresholdable, fan-out, confidence gating,
routing, guardrails. The deliverable is the wiring; the classifier is a
calibrated logistic-regression-on-features stand-in for `modelfold::auto`,
which lives in the `webfold-coding-agent` tree (not a dep of `iotadb`).
Substituting an `AutoUnit`-backed scorer is a one-line change.

The five typed questions:

1. `Relevance` — `Relevant { p, cost_ms } | NotRelevant { p, cost_ms }`.
2. `Forbidden` — `Forbidden { reason, p, cost_ms } | Allowed { p, cost_ms }`.
3. `Preload` — `PreloadYes { p, cost_ms } | PreloadNo { p, cost_ms }`.
4. `Abstain` — `Abstain { reason, p, cost_ms } | Answer { p, cost_ms }`.
5. `Route` — `Route { selected, distribution, cost_ms }`.

`CalibrationReport::compute` reports ECE (10-bin), Brier, and accuracy at
0.5 from a `(p, label)` batch. Per-decision cost is measured at the call
site and stored in the `Decision` enum. The target is ~5 ms; the
`per_decision_cost_is_under_5ms_for_a_32_dim_scorer` test asserts
under 5 ms in debug builds.

Tests: 6 in `jev::tests`. All pass.

## Test/clippy baseline vs this branch

| | before (90d139b) | after (this branch) |
|---|---|---|
| lib tests passing | 451 | 474 |
| lib tests failing | 0 | 0 |
| lib tests ignored | 2 | 2 |
| clippy errors (lib) | 0 | 0 |
| clippy warnings (lib) | 71 | 76 (5 new from jev + graph_vec; 0 from mrl) |
| new modules | — | `src/mrl.rs`, `src/graph_vec.rs`, `src/jev.rs` |
| new examples | — | `examples/mrl_bench.rs` |
| new bench results | — | `bench-results/mrl_bench_{renorm,norenorm}.json` |
| box-side latency (768d, 5k rows) | n/a | 2.14–3.19 ms/query across 3 truncations |

## What's NOT in this branch (and where it is)

- **Part 1 (model bake-off)**: the model choice and the actual bake-off
  numbers on a real embedding model. The zoned-eval branch has not landed
  (the `memoryfold/.git/worktrees/zoned-eval` worktree is identical to
  `main` — `git diff main..HEAD` is empty), so the in-zone retrieval set
  the brief asks for is not yet available. The follow-up commit when
  `zoned-eval` lands will swap the synth corpus for the real one and
  re-run `mrl_bench --corpus PATH`. The `--corpus` adapter lives in
  the bench binary's CLI parser; the JSONL reader is the only thing
  missing.

- **End-to-end bake-off table** (BGE-small vs EmbeddingGemma-2 vs
  Qwen3-Embedding vs a code model on the zoned set) — see above; blocked
  on zoned-eval.

- **Graph fusion bake-off** (does the fused text+graph beat text-only on
  multi-hop questions) — `examples/graph_bench.rs` is the natural
  location, not yet written. The fusion function (`fuse_text_graph`) is
  present and tested in isolation.

- **Jev-vs-BM25 rerank on the held-out set** — `examples/jev_bench.rs`
  is the natural location, not yet written. The `JevUnit` and
  `CalibrationReport` are present and tested in isolation.

## PR / commit messages

Each commit on this branch ends with:

```
Co-Authored-By: Claude Sonnet 5.5 <noreply@anthropic.com>
Claude-Session: https://claude.ai/code/session_01UMKK6hyYs4ptaEa1L4DBo8
```

PR descriptions end with:

```
🤖 Generated with [Claude Code](https://claude.com/claude-code)

https://claude.ai/code/session_01UMKK6hyYs4ptaEa1L4DBo8
```

## Files touched in this branch

- `src/mrl.rs` — new module (Part 2).
- `src/graph_vec.rs` — new module (Part 3).
- `src/jev.rs` — new module (Part 4).
- `src/lib.rs` — `pub mod mrl;`, `pub mod graph_vec;`, `pub mod jev;`.
- `examples/mrl_bench.rs` — the MRL bench binary.
- `bench-results/mrl_bench_renorm.json`, `bench-results/mrl_bench_norenorm.json` — box-side numbers.
- `scripts/baseline.sh`, `scripts/baseline_full.sh`, `scripts/probe.sh`,
  `scripts/box_mrl_bench.sh`, `scripts/box_mrl_bench_norenorm.sh`,
  `scripts/box_test.sh` — the box-run wrappers.
- `.gitignore` — adds `/target`, `/.box`, `Cargo.lock`.
- `EMBED_PLANE_NOTES.md` — this file.
