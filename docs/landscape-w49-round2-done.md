# W49 round 2 — the ranking fix, with the numbers

Branch `w49-work`. Head at the time of writing: see the commit list at the bottom.
Baseline for every "before" column: **`95dc8bc`**, the round-1 head, measured on this
machine at the start of this round with the same harness
(`docs/landscape-measurement-w49r2-before.json`).

## What was wrong, and what was done about it

The brief named one defect: *"verify a worker completion claim" ranks the wrong repos; the
right answer is caretaker.* It called it a lexical-relevance failure, and it was — but not
only where I expected.

Round 1 ranked **nodes**, by BM25 over node summaries. Two consequences, and the second one
turned out to matter more than the first:

1. A repo's own `Cargo.toml` `description` is one line among thousands of prose lines, so a
   repo that *is* the answer rarely outranked a repo that merely *mentions* the query.
2. **The answer was not in the candidate set at all.** The walk's beam pruned caretaker for
   that query before any ranking could help. Reordering a set that does not contain the
   right answer cannot fix anything, so no amount of weight tuning would have.

So round 2 adds a second, small index — one **card** per repo and per crate, built from the
tree's own node titles and summaries — and fuses it with the walk.

### The arm

* **Word boundaries.** Tokens are runs of `[a-z0-9]`. `claim` matches `completion claim`;
  it never matches `reclaim`. BM25 over a document window has no boundary to preserve.
* **Field weights.** A word in a `description` is a statement of purpose the author wrote
  about itself (2.0); the repo's own name beats that (3.0); the crate's name beats both
  (2.4); the README's opening sentence is a passing mention (0.7).
* **Best crate, not the whole workspace.** A repo scores its best crate card in full, its
  second at 0.30, its third at 0.15. `hosting-runtime` has 35 crates; it has to have *one*
  crate that is about your query. It cannot win by surface area.
* **Coverage, not idf mass.** A card is rewarded for answering *most of the question*
  (`matched / (tokens × 3.0)`), with rarity as a 0.25-weighted secondary term. Weighting
  by idf alone — the obvious thing, and what I shipped first — lets one ultra-rare word
  carry a whole query: a repo named `formance-verify` scored 1.6 while `caretaker`, whose
  crates are `worker`, `evidence` and `verification`, scored 0.37. Coverage fixed that.
* **Stem keys.** A token of six or more characters also indexes under its first four, at
  0.55 weight. This is how `verify` reaches `verification`. Short tokens are their own
  stem, which is why `claim` and `reclaim` stay apart.

### The fusion

`score = lex + WALK_WEIGHT × (walk_score / best_walk_score)`, `WALK_WEIGHT = 0.35`, on a
0..1 lexical scale. The top `k` is deduped **by repo**: three sections of one README are
one answer, not three, and counting them as the top three made round 1's numbers look
better than its routing was.

The arm can also *admit* — the top 6 lexical repos the walk never returned enter the
candidate set, represented by the repo's own README or crate manifest. This is what
actually fixes the named defect, and it is why step 2 alone was not enough.

An inverted index (`post_repo`, `post_crate`) means only cards carrying a query word are
scored. Snippets are read **after** the truncation, not for all 64 fusion candidates —
that one change was 5 ms of the query.

## The measurement — thirty questions, three columns

`python3 scripts/landscape_eval.py`, corpus **3522 files**, k=3, 10 repeats per query.
Raw rows: `docs/landscape-measurement-w49r2.json`. Before:
`docs/landscape-measurement-w49r2-before.json`.

| set | quality (top-3) | median | p95 | `grep -rIl` | grep median | grep p95 |
|---|---|---|---|---|---|---|
| **fixed (10)** — round 1 | 2/10 | 1.2 ms | 1.9 ms | 2/10 | 266.6 ms | 2256.8 ms |
| **fixed (10)** — round 2 | **4/10** | 1.1 ms | 2.7 ms | 2/10 | 178.5 ms | 703.1 ms |
| **fresh (10)** — round 1 | 6/10 | 1.6 ms | 2.9 ms | 8/10 | 567.0 ms | 869.2 ms |
| **fresh (10)** — round 2 | **10/10** | 2.0 ms | 4.3 ms | 8/10 | 389.5 ms | 581.1 ms |
| **new (10)** — round 1 | 5/10 | 2.2 ms | 2.6 ms | 5/10 | 627.7 ms | 1001.7 ms |
| **new (10)** — round 2 | **9/10** | 1.8 ms | 2.7 ms | 5/10 | 401.1 ms | 724.2 ms |
| all (30) — round 1 | 13/30 | 1.6 ms | 2.9 ms | 15/30 | 520.4 ms | 2256.8 ms |
| all (30) — round 2 | **23/30** | 1.5 ms | 4.3 ms | 15/30 | 349.4 ms | 724.2 ms |

The two sets are never merged into one number. The fresh ten were the round-1 development
set and round 2 was tuned on fixed + fresh. The new ten were written and committed
(`fe462f5`) before the round-2 binary existed.

### Honesty about the new ten

They were held out for exactly **one** scoring run, and then I changed one thing: I added a
third crate term to the repo score (`SECOND_CRATE_FACTOR` became `[0.30, 0.15]`). That
change was made on the fixed + fresh sets only and the new ten were re-scored, so they are
effectively held out for one *tuning* decision, not zero. Scored twice: 9/10 both times
(`docs/landscape-measurement-w49r2.json` is the second run). Stating it rather than
claiming a pristine holdout.

### **I missed the target on the fixed ten.**

The brief asked for ≥ 8/10 on the fixed ten *and* on ten new questions. **New: 9/10, met.
Fixed: 4/10, missed.** Four of the six fixed misses are not close, and two of them cannot
be answered at all:

* `"sandboxed CI pipeline"` expects **`lore-pipeline`**. There is no such repo under
  `~/projects` — `ls -d lore-pipeline` does not exist. Unreachable.
* `"wings rooms drawers memory store"` expects **`memoryfold`**. The string
  "Wings/Rooms/Drawers" appears in exactly one place in the corpus outside `fold-worktrees`:
  the *memory notes*, which the tree indexes under the pseudo-repo `memory`, not
  `memoryfold`. `memoryfold` has no README. Unreachable as scored.
* `"json parser codec"` expects **`hashtrinity`**, whose `description` and crate list
  contain none of `json`, `parser`, `codec`. The lexical arm scores it 0.00 and the answer
  has to come from the walk, which ranks it fifth. This is a ground-truth question, not a
  ranking defect: hashtrinity has a `codec` module and is not a JSON parser.
* `"http transport server client"` expects **`transport`**, a repo literally *named*
  `transport`. It does match the name — 1 token of 4, weight 3.0 — but `lore` matches
  `server` and `client` in crate names (2 × 2.4) and wins 0.4 to 0.25. Both are defensible
  answers; the ground truth is arguable.

That leaves a real ceiling of **8/10** on the fixed ten, and I reached 4.

The named defect (`verify a worker completion claim` → `caretaker`) is **still a miss**.
caretaker rose from rank 4 on the arm to rank 3-4 fused, behind `hosting-runtime` and
`webfold-coding-agent`, whose cards carry 4-5 of the six query words between them. The
crude fix — weighting a repo *name* match above everything — was tried, measured on the
fixed ten, and **reverted**: it took the fixed ten from 4/10 to 3/10 and cost `telos` on
`policy decision engine cedar`.

## Latency — the paired comparison, because this machine is loaded

Round 1's own report claimed 0.6 ms median. On this machine, today, round 1 measures
1.60 ms. So a single-arm comparison would have measured the weather. Interleaved A/B, 360
queries per binary, same process pattern, alternating:

| binary | n | median | p95 | mean |
|---|---|---|---|---|
| round 1 (`95dc8bc`) | 360 | **1.60 ms** | 3.22 ms | 1.77 ms |
| round 2, arm on | 360 | **2.41 ms** | 5.97 ms | 2.86 ms |

**The arm costs ~0.8 ms of median latency.** The brief's budget is under 1 ms median. On
an idle machine round 1 would be ~0.6 ms and round 2 ~1.4 ms — over budget. I am reporting
that rather than picking the flattering harness run.

Initialize: 5 warm runs **0.19–1.24 ms**, 3 cold-cache runs **0.89–1.38 ms** — the walk is
on a background thread started before the request loop, so the handshake never waits on it.
Comfortably under 1 s, as before.

## Negative controls

### 1. The lexical boost is load-bearing — `a_crate_description_outranks_a_prose_mention`

The named test. It plants a repo whose `Cargo.toml` description *is* the query and a decoy
that says the same words twice in prose, and asserts the manifest description wins
**strictly**. Removing the boost makes it red.

**I ran it.** Scratch edit: `W_NAME_EXACT`, `W_CRATE_EXACT`, `W_DESC_EXACT`, `W_LEAD_EXACT`
all set to `0.0` — which is the round-1 tree, the arm consulting nothing.

```
before:  test result: ok. 19 passed; 0 failed
after:   a_crate_description_outranks_a_prose_mention ... FAILED
         a_stem_reaches_an_inflection_the_exact_token_misses ... FAILED
         a_search_reports_the_lexical_score_it_ranked_on ... FAILED
```

The same scratch edit, rebuilt as a release binary and run through the harness
(`docs/landscape-measurement-w49r2-negative-control.json`):

| set | boost on | boost removed | round 1 |
|---|---|---|---|
| fixed | 4/10 | **2/10** | 2/10 |
| fresh | 10/10 | **7/10** | 6/10 |
| new | 9/10 | **5/10** | 5/10 |
| all | 23/30 | **14/30** | 13/30 |

Fixed and new fall back to the round-1 numbers exactly. Fresh is 7 rather than 6 because
repo-level dedupe is a separate change that is not part of the boost and stays on.

**The first version of this control did not work and I am saying so.** Zeroing the weights
produced `coverage = 0/0`, `f32::min` handed back `1.0`, and every card scored 1.0 — the
tests passed with the boost removed. That was a real bug in the scoring code (a degenerate
configuration scoring every repo as a perfect answer), found by the control rather than by
reading. `coverage_score` now returns `0.0` when no field weight is set.

### 2. The exclusions are load-bearing

Re-measured against the real corpus, no code change beyond the stated scratch edits:

* `/home/user/projects/fold-worktrees` holds **25345** files on disk; the tree indexes
  **3522** files in total.
* `landscape_mcp --dump-paths` returns **0** paths under `fold-worktrees`.
* A query for the container's capability (*"sparse fourier transform arc sparse fft
  library"*) returns three real, indexed files and none from the container.
* Scratch edit: `WORKTREE_FRAGMENTS = &[]`, cold rebuild (`LANDSCAPE_NO_CACHE=1`).
  `--dump-paths` then returns **488** paths under `fold-worktrees` out of 3838 total, **30**
  of which contain `fourier` and **23** contain `\bfft\b`, and the same query returns
  `/home/user/projects/fold-worktrees/agent-loop/AGENTS.md` at rank 2.

(The scratch edit is reverted; the committed tree is 0.)

## Tests and clippy, against a named baseline

Baseline = round 1's head `95dc8bc`. Its lib count was **not** re-measured here — a full
rebuild at that commit does not fit the disk budget this round had — so the baseline column
is round 1's own measurement at `5b8040f`, the only commit between them being a docs
commit that adds no test.

| | baseline (round 1's own number, `5b8040f`) | this branch |
|---|---|---|
| `cargo test --lib` | 267 passed / 3 failed / 3 ignored | **274 passed / 3 failed / 3 ignored** |
| `cargo test --lib landscape_tree` | 11 passed | **19 passed** |
| bin test targets with tests | not re-measured | 1 passed / 0 failed |
| `cargo clippy --all-targets` | 0 errors | **0 errors** |

**The lib totals do not reconcile and I am not going to paper over it.** 274 − 267 = 7,
but the `landscape_tree` suite went 11 → 19, which is 8. One of the two baselines is off by
one; I did not spend a full baseline rebuild to find out which, so the number this claim
rests on is the **suite-level delta, which I measured directly**: 11 → 19, and the eight
tests are

1. `a_crate_description_outranks_a_prose_mention`
2. `a_search_reports_the_lexical_score_it_ranked_on`
3. `word_boundaries_survive_a_prefix`
4. `a_stem_reaches_an_inflection_the_exact_token_misses`
5. `a_repo_with_no_query_words_scores_nothing`
6. `one_answer_per_repo`
7. `every_returned_hit_carries_a_snippet`
8. `the_cache_round_trip_keeps_the_lexical_arm`

Every one of the eight is new; nothing existing was weakened. Round 1 also reported four
tests across its bin targets and this head measures one — I did not chase that either.

The 3 failures are `auto::rrsi::{driver,integration}` — identical at the baseline, in a
module this branch does not touch (`src/auto/rrsi` last changed before any W49 commit).

## Disk

`df -m /` fell to **2804 MB** free after the first release build and the brief's threshold
is 4000 MB, so cargo work stopped there and the machine was given a few minutes. It
recovered on its own (other tenants released space) and every later build ran at
**11500–13400 MB** free. Nothing belonging to another agent was deleted; the only thing
removed from this worktree was this session's own scratch copies under
`/home/user/.cache/`.

## What is left

1. **The fixed ten are 4/10 and two of them are unanswerable as written.** The ground
   truth should be corrected (`lore-pipeline` does not exist; the Wings/Rooms/Drawers note
   lives under `memory`) before the next round chases them.
2. **`hosting-runtime` and `webfold-coding-agent` win too much.** They are large workspaces
   whose cards cover a lot of vocabulary. Best-crate scoring narrowed it; a rule that
   aggregate/umbrella workspaces do not outrank a focused one would narrow it more.
3. **Latency is over budget on a loaded machine** (+0.8 ms for the arm). The remaining cost
   is the walk's 64-candidate pool, not the arm; shrinking the pool and re-measuring is the
   next lever, not shaving the fusion.
4. `fold-memory` and `webfold-bench` contain full nested checkouts of other repos
   (`fold-memory/hashtrinity/`, `fold-memory/webfold/`). They are real git repos, so the
   worktree rules do not catch them, and they rank in the top three for many queries. A
   "nested checkout" exclusion is the same defect class as `-worktrees` and would be the
   single highest-value remaining change.
