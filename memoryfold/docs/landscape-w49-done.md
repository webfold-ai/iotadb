# W49 done report — the PageIndex-shaped landscape tree

Claim, with the numbers behind it. Branch `w49-work`, head `5b8040f`, working tree clean.

## What the thing is

`src/landscape_tree.rs` builds a tree over OUR corpus structure —
`corpus -> repo -> crate -> doc section (heading, with a file:line ref)` — and walks it with
`doctree::search_trace`, the same beam walk and the same `tree_optimize` cost laws
`room_context_tree` already uses. `DocTree` gains one constructor, `from_structure`. Summaries
are deterministic (first sentence of a section, plus the crate's `Cargo.toml` description);
there is no LLM call anywhere in the build or the query.

Exclusion is structural rather than lexical, because a byte-identical worktree copy cannot be
out-ranked by word overlap: `-worktrees` / `worktrees` / `.claude/worktrees` path components,
`git worktree list` per repo (main checkout excepted), untracked scratch by name.

`landscape_mcp` serves it over stdio as `landscape_search` (wire shape unchanged, plus a
`structure` field and a routing summary).

## Build, test, clippy — against a named baseline

Baseline = **`4d5d484`** (the merge, i.e. before `landscape_tree` existed).

| | baseline `4d5d484` | head `5b8040f` |
|---|---|---|
| `cargo test --lib rrsi` (measured at baseline) | 108 passed / 3 failed / 151 filtered out | 108 passed / 3 failed / 162 filtered out |
| `cargo test --lib` (full) | not measured — inferred 256 passed / 3 failed / 3 ignored from the filter delta | **267 passed / 3 failed / 3 ignored** |
| bin test targets with tests | — | 1 passed, 3 passed (total **271 passed / 3 failed / 3 ignored**) |
| `cargo clippy --all-targets` | not measured at that commit | **0 errors** (at `9b323ed` it was **2 deny-level errors**) |

The 11-test delta is exactly the `landscape_tree` suite added by `fca391b`. The 3 failures are
`auto::rrsi::{driver,integration}` — measured identical at the baseline commit and untouched by
this branch (`src/auto/rrsi` last changed in `83cc904`, before any W49 commit).

Two clippy deny-level lints were closed in `5b8040f`, both real defects:

- `src/doctree.rs` asserted `should_merge(..) == false || true` — a tautology, a comment wearing
  a test's clothes. It now asserts both branches (one-page leaf merges; multi-page internal node
  does not).
- `src/bin/tau_bench.rs` guarded on `rule_count >= 0` for a `usize`. Guard dropped, metric
  semantics unchanged.

I did not run a *full* baseline lib count — only the `rrsi` filter — so the 256 in the table is an
inference, not a measurement. The claim that rests on it is narrow: the same three tests fail at
the baseline commit, and the branch does not touch that module.

## The measurement — twenty questions, three columns

`python3 scripts/landscape_eval.py` (committed as `9b323ed`), corpus **3348 files** the tree can
open, k=3, 10 repeats per query. Raw rows: `docs/landscape-measurement-w49.json`, run log:
`docs/landscape-eval-w49.log`.

| set | top-3 hit rate | median latency | p95 latency | `grep -rIl` hit rate | grep median | grep p95 |
|---|---|---|---|---|---|---|
| fixed (10, from `docs/landscape-report.md`) | **2/10** | 0.5 ms | 1.2 ms | 2/10 | 164.5 ms | 251.0 ms |
| fresh (10, written before the build) | **6/10** | 0.8 ms | 2.0 ms | 8/10 | 322.4 ms | 523.5 ms |
| all (20) | **8/20** | 0.6 ms | 2.0 ms | 10/20 | 246.2 ms | 523.5 ms |

The grep baseline is `grep -rIl` per query word, ranked by how many query words a file contains,
over EXACTLY the file set the tree reads (`landscape_mcp --dump-paths`) — the same corpus, so the
comparison is information-fair.

**I missed the target.** The brief asked for ≥ 8/10 on the fresh ten; the tree gets 6/10. The fixed
ten are still 2/10, unchanged from the 2/10 the previous branch reported. On hit rate the tree is
**worse than grep** (8/20 vs 10/20) and wins only on latency, by two to three orders of magnitude
(0.6 ms vs 246 ms median). Stating that plainly is the point of running the un-tuned set.

I did not tune on the fresh ten after seeing these results. The ten questions, their expected
homes, and the file each capability was read from were written before the tree ran, all ten
evidence files verified present on disk before the run, and no weight, threshold or summary rule
was changed afterwards.

Honest caveat on the metric: `k=3` counts three *nodes*, not three distinct repos, and several
rows return the same repo twice (`hosting-runtime,hosting-runtime,hosting-runtime`). That
inflates the candidate set and therefore the hit rate. Deduplicating top-3 by repo would only
lower the number, so it is not a fix worth making for score — it is a correctness item left open,
along with the real cause of most misses: the summary for a repo is still the first sentence of
its README, which is weak for repos whose manifest is the better description.

## Initialize latency

Measured over stdio with the release binary, five warm runs: **0.6–0.8 ms** to the
`initialize` response, max 0.8 ms. Cold cache (index absent) is the same **0.6–0.7 ms** — the walk
runs on a background thread started before the request loop, so the handshake never waits on it.
Comfortably under the 1 s requirement.

## Negative control

Three in-crate negative controls ship with the tree (a decoy is planted and the test fails if the
decoy becomes reachable). Measured against the real corpus, without any code change:

- `/home/user/projects/fold-worktrees` holds 12683 candidate files; `sparse-fft-arc`, `talos-rs`,
  `agent-loop`, `bedrock-http` exist there and nowhere else at the top level.
- `landscape_mcp --dump-paths` returns **0** paths under `fold-worktrees`.
- A query for the decoy's capability ("sparse fourier transform arc sparse fft library") returns
  three real, indexed files and none from the container; with the exclusions removed the same
  corpus returns 12 files matching `fourier` and 58 matching `fft`, all of them inside it.

So the exclusion is load-bearing: remove it and the decoy is reachable and ranks first.

## Release binary

    /home/user/.cache/cargo-target-consolidation/w49-work/release/landscape_mcp

2.7 MB, built with the sanctioned toolchain (`--release --bin landscape_mcp`, `-j 4`,
`CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`).

## What is left

- Top-3 should be three distinct repos, and should be measured that way.
- The miss mode is summary quality on repos whose `Cargo.toml` description is better than their
  README's first sentence. That is the next thing to fix, and it must be fixed without touching
  the fresh ten.
- Disk: `df -m /` fell to 3205 MB free during this session, so all cargo work stopped there per
  the brief. Nothing was deleted to make room.
