# Done report — w47-memoryfold-landscape-HqcKWGlITuDNJ8ibF8XKXI

**This is a CLAIM. Every number below is reproducible with
`python3 scripts/landscape_acceptance.py` from this worktree.**

| | |
|---|---|
| Branch | `w47-landscape` |
| Last CODE change | `c0d6e3464186cb26892c96a8b3a95b5037a31fd5` |
| Report commit | `git rev-parse HEAD` on this branch (this file is the only thing after it) |
| `git status --porcelain` | 0 lines — clean |
| Pushed | No |
| Binary | `/home/user/.cache/cargo-target-consolidation/w47-landscape/release/landscape_mcp` |

## Tests, per crate

| scope | passed | failed | ignored |
|---|---|---|---|
| `memoryfold` lib, whole crate | **205** | 4 | 2 |
| `memoryfold::landscape` (new) | **13** | 0 | 0 |
| `memoryfold::codegraph_index` (fixed) | **5** | 0 | 0 |

**Baseline.** The branch head did not compile at all, so there is no prior green
test run to diff against. First runnable state: 196 passed / 5 failed / 2 ignored.
The 4 remaining failures are pre-existing on this base, untouched here:

- `auto::rrsi::driver::tests::round_critic_rejects_hard_coded_task_id`
- `auto::rrsi::integration::critic_rejects_task_id_even_when_evaluation_would_pass`
- `auto::rrsi::integration::full_pipeline_incumbent_advances_only_on_real_measured_gain`
- `tree_optimize::tests::trigger_threshold_blocks_expand_below_k`

## Clippy, per changed crate

`cargo clippy --lib --bin landscape_mcp`: **zero warnings** in `src/landscape.rs`
and `src/bin/landscape_mcp.rs` (3 fixed: `iter().any()` → `contains()`, one
elidable lifetime). `memoryfold` still emits 66 pre-existing warnings elsewhere in
the crate; `modelfold` 1075, `sangdb` 28 — all untouched.

## Negative controls (proven red, not asserted)

| control | behaviour removed | result |
|---|---|---|
| `the_capability_bearing_repo_ranks_first_not_just_first_in` | scoring replaced with `search_over` over an empty query | **FAILED** (aaa-notes ranked first) |
| `hit_carries_the_full_wire_shape` | same | **FAILED** (score 0.0) |
| `derived_and_scratch_directories_are_never_indexed` | `is_skipped` dot/underscore rule | fails on `.agent-work`, `_subsume`, … |
| `the_walk_prunes_the_things_that_made_it_slow` | depth/crate prune, ext + dir skips | fails on `target`, `.fastembed_cache`, `.ndjson` |
| `cache_round_trip_reproduces_the_ranking` | cache fidelity | fails if warm ranking drifts from cold |
| `a_corrupt_cache_is_a_miss_not_a_panic` | cache error handling | fails if a bad cache panics |
| `retrieve_reports_the_real_file_and_line_range` (codegraph_index) | the `retrieve` expansion | fails on the pre-fix empty snippet |

Each red run was done by patching the source, running, and reverting.

## Measurement table

Baseline: `grep -rIl <word>` ranked by match count, over the **same 10 061-file set**
the index reads, so the comparison is information-fair.

| column | quality (top-3 hit rate) | median latency | p95 latency | index build |
|---|---|---|---|---|
| `landscape_search` | **2/10 = 20 %** | **273 ms** | **398 ms** | 3.4–8.2 s cold |
| `grep -rIl` baseline | **0/10 = 0 %** | **1586 ms** | **13 262 ms** | n/a |

Corpus: 287 repos, 2 242 files, 5 821 records, **6.7 MB**. Cache file 7 560 KB.
Round 1 (before the structural fixes) is preserved verbatim in
`docs/landscape-measurement-round1.json`: build **171 753 ms**, 1/10, median
537 ms, p95 1 994 ms.

### Startup acceptance

| gate | required | measured | verdict |
|---|---|---|---|
| `initialize` answers | < 1 s | **10 ms** (previously *no reply in 60 s*) | PASS |
| first query, cold | < 30 s | **9.4 s** | PASS |
| warm query | < 1 s | **273 ms** median, 398 ms p95 | PASS |
| warm restart spawn → first answer | (self-imposed) < 1 s | 880 ms unloaded / 2 197 ms under build load | **MARGINAL — reported, not dressed up** |

The warm-restart cost is a 797 ms cache load (read 7.5 MB, rebuild the store from
5 821 records) plus a 66 ms first query. It is dominated by
`MemoryStore::from_records`, not I/O; going robustly sub-second needs a
postings-level cache format, not a bigger hammer on the walk.

### Miss classification

**1 table error, 8 index failures, 0 unexplained.**

- **Q3 `sandboxed CI pipeline` → `lore-pipeline`: TABLE ERROR.** There is no
  `lore-pipeline` on this machine. The real home is `lore/` (`lore/lore-pr`,
  `lore/lore-integration-tests`); the phrase appears only in the memory note
  `feedback_check-lore-pipeline-before-new-ci-systems.md`. `intent-telos` likewise
  does not exist; `telos` does and was accepted as the alternative.
- **Q4 `telos` and Q5 `meteroid`: HIT** (Q5 at rank 1).
- **Q7 `json parser codec`: index failure AND a regression** introduced by the
  depth-3 prune, which cut `hashtrinity`'s deeper crate READMEs. Re-examine before
  treating 20 % as the ceiling.
- **Q9 `fetch and crawl web pages natively`: likely a scoring bug, not a corpus
  gap.** `webfold`'s manifest description is near-verbatim the query and it still
  did not rank first. First thing to fix next.
- **Q1, Q2, Q6, Q8, Q10: index failures** — the expected repo is indexed and
  ranks below three that merely share vocabulary.

## Blockers

1. `src/audit/` does not compile — inherited from
   `yokoszn/agent-observability-stack` commit `6f91547`, not on `origin/main`.
   Fixed: the missing `//` on `quadrant.rs` line 4 (one character). Not
   rewritten: `LorelakeAuditSink` targets `sangdb::Lorelake::open` and
   `::put_note`, neither of which exists. Coordinator approved gating
   `pub mod audit` behind a new non-default `observability` feature instead.
   **Owner: yokoszn/agent-observability-stack.**
2. **Disk floor.** Free space fell to 7.9 GB against a hard 8 GB build floor.
   Builds were kept to one at a time and none was started below the floor. This
   is the binding constraint on further measurement rounds.
3. **`fold-memory/src/lexigraph_adapter.rs` and `codebase-memory-mcp` are not on
   disk**, despite being named in the task brief and in `codegraph_index.rs`'s own
   doc comment.
4. **Operately comment could not be created.** `create_comment` rejects every
   documented parameter shape through the `projects-tas` MCP wrapper
   (`content`/`body` × `resource_id`/`commentable_id` × `parent_type`
   `task`/`Task` — six shapes, all `-32602 Invalid params`), while `get_task` and
   `get_me` on the same connection succeed. This file is the report instead.

## Not done

The task description also asks for "a mechanical gate [that] refuses new scripts
or crates unless a landscape query was made". That gate is **not** in this
dispatch and is **not built**. It needs `landscape_search` to be good enough to
gate on: 2/10 against a 0/10 baseline is better than grep, and not yet good
enough to refuse work over.
