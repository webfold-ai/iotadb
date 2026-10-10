# W49 round 3 — the acceptance case does not pass, and here is the boundary

Branch `w49-work`. Baseline for every "before" column: **`ef3c1c6`**, the round-2 head.
Machine: this one, shared and loaded. Nothing from `webfold-coding-agent` or the pi fork was
read for anything but the corpus, edited, imported, merged or pushed.

## 1. Why the harness and the live call disagreed — the first question, answered

They were not the same measurement, and neither of them put `caretaker` in the top three.

| | harness (`scripts/landscape_eval.py`) | acceptance (live stdio call) |
|---|---|---|
| tool | `landscape_search` | `landscape_search` — same |
| query | `verify a worker completion claim with signed evidence` (6 content words) | `verify a worker completion claim` (4 content words) |
| k | 3 (`LANDSCAPE_K` default) | 5 |
| index | warmed by an explicit `warm up` call first | whatever the process has when the call lands |

Ruled out by measurement, not by argument: **not** a different tool name (`tools/list` advertises
exactly one tool, `landscape_search`, and the acceptance call uses it); **not** a different
default k (the descriptor says 10, the call passes 5 explicitly); **not** a cache (the acceptance
runs above were byte-identical to each other across four separate processes, and the cache was
rebuilt cold once — 321 repos, 879 crates, 26.7 MB, 22.2 s — and re-measured); **not** an
unfinished background walk in the sense of a race (there *is* a real effect here — see below).

There is one harness behaviour worth naming, and it cost me a measurement: a query that lands
before the warm-up thread publishes answers `index warming` with **zero hits**. I hit it on the
first acceptance run — `id 2 → []`, `id 3 → five hits` in the same process. The harness never
sees this because it sends `warm up` first. An agent that queries once at launch gets nothing
and may read that as "no such repo exists".

**Round 2's own claim does not reproduce.** `docs/landscape-measurement-w49r2.json`, the row
for that query, records `top3: ["hosting-runtime", "webfold-coding-agent", "saga"]` — no
`caretaker` anywhere in it. The round-2 report's "caretaker rose to rank 3-4 fused" was not
measured with the harness that produced the committed numbers.

## 2. The acceptance case, on the binary I just rebuilt — it fails

Real stdio MCP call, release binary, `k=5`, run twice in two fresh processes. The two response
lines are byte-identical (`cmp` clean). Raw line, verbatim:

```json
{"query": "verify a worker completion claim", "k": 5, "count": 5, "nodes_visited": 3699, "nodes_total": 29762, "hits": [{"repo": "hosting-runtime", "crate": null, "path": "/home/user/projects/hosting-runtime/docs/workflow-worker.md", "lines": 533, "lines_end": 540, "snippet": "## See also - [`saga-executor.md`](./saga-executor.md) — the in-process drive - [`runner-contract.md`](./runner-contract.md) — what the spawned runners look like on the wire - [`build-order.md`](./build-order.md) row #2.13 — checklist + scope - [`../crates/workflow-worker/README.md`](../crates/workflow-worker/README.md…", "summary": "", "structure": ["hosting-runtime", "the runner's per-phase NDJSON, when WORKFLOW_WORKER_SAGA_EVENT_LOG_DIR is set"], "score": 0.615, "walk_score": 0.0, "lex_score": 0.615, "source": "repo"}, {"repo": "webfold-coding-agent", ...}, {"repo": "saga", ...}, {"repo": "margin", ...}, {"repo": "crates", ...}], "notes": []}
```

top-5: **hosting-runtime 0.615, webfold-coding-agent 0.574, saga 0.524, margin 0.462, crates
0.424**. `caretaker` is not in the top 5, so the acceptance case is **not met**. I am not
claiming it as done.

## 3. The boundary, with the numbers

This is a coverage boundary, not a bug I declined to fix. I instrumented the arm
(`lex.score` per card, per query word) and the answer is arithmetic:

* Query words: `verify, worker, completion, claim` (4). Ceiling = 4 × 3.0 = 12.
* `caretaker`'s identity text accounts for **2 of them**: `worker` 2.40 (the crate name
  `caretaker-worker`) and `verify` 1.32 (stem `veri` into `caretaker-verification`). Its
  README's first sentence is "A self-hosted, Rust-first code and security review agent for
  GitHub pull requests and GitLab merge requests" — it says *review*, not *verify a worker
  completion claim*. Its best crate card scores 0.164, its repo's fused card 0.246.
* `hosting-runtime`'s `tofu-runner` alone accounts for **3**: `verify` 2.00, `worker` 2.00,
  `completion` 1.10 → 0.615 fused. `saga`'s `saga-envelope` accounts for 2, `recipe-composer`
  for 3, and `saga` sums three of its crates to 0.524.

So the correct repo answers two words of the question and two umbrella workspaces each answer
three. The ranker is doing what it was built to do; the query's other two words are the *object*
of the capability ("a worker completion claim"), not the capability, and a lexical matcher
cannot tell an object from a subject.

Three further facts, all measured, that close off the cheap explanations:

* **It is not a recall problem.** Beam 8, 32 and 64 all fail identically. `caretaker` is absent
  from the walk's raw top 13 at every width, and the lexical arm's top 20 at every width.
* **It is not a weighting problem I can reach by tuning.** Round 2 already tried weighting a
  repo-name match above everything, measured it at fixed 4/10 → 3/10, and reverted it. I did
  not redo it. What would move `caretaker` from 2 words to 3 is a stopword or object-detection
  rule, which is a query-understanding feature, not a ranking weight.
* **`claim` and `completion` are not rare here.** `completion` is in `computer-vision`'s
  CHANGELOG ("successful completion of Phase 1") and in a dozen crate descriptions; `claim` is
  in `sanguine`, `tim`, `webfold-bench`. Raising `RARITY_SHARE` to punish them is the same move
  as the reverted name-weighting and has the same failure mode: one ultra-rare word carrying a
  whole query.

**The boundary, stated once:** with a lexical ranker over repo and crate identity text, a
capability query whose *object* words are common English cannot be routed to the repo that
implements it, when two or more larger workspaces happen to use those words in their own
manifests. Fixing this needs a signal the tree does not have — a capability index, an LLM
summary per repo, or phrase-level matching over prose — and that is a different piece of work,
not a round 4 of weight tuning.

## 4. What I did change: two real defects, both with a control that goes red

Both are places where the code contradicted its own documented rule. The module's thesis is
"a word in a `Cargo.toml` `description` is a statement of purpose; the same word in a README is
a passing mention", and two paths were breaking it.

**(a) A README section was scored as if it were a manifest.** `RepoCard.crates` holds one card
per *node* with a crate attached — crate manifests **and** document sections. A section's
summary is its own first sentence **plus its crate's description**, so a long README restated
one crate's purpose N times and `crate_term` summed the best three. `saga` scored 0.636 on the
acceptance query purely this way: `recipe-registry` 0.470 + `saga-envelope` 0.368 + another
`saga-envelope` section 0.368. Cards now carry `CardKind::{Manifest,Section}` and a section
counts at `W_SECTION_SCALE = 0.45`. Sections still count — they are real evidence, and for a
repo with no manifest prose they may be the only evidence — but as prose.

**(b) A repo's `lead` was its workspace's crate descriptions.** The repo node's summary is
"README's first sentence, then every crate description in the workspace, truncated to 60 words".
`from_tree` read `first_sentence` of that as the repo's *own* opening prose. For a repo with no
README (`saga`) the summary *is* the crate smear, so `saga`'s lead was twenty tokens of
`cozystack-provider`'s description. `NodeRef` now carries `lead` separately (cache magic
`MFPTREE1` → `MFPTREE2`, one string per ref; a stale cache is a miss, never a misread), and a
repo with no README has no lead at all.

Measured effect: `saga` 0.636 → 0.524, `hosting-runtime` 0.615 (unchanged — it *has* a real
README), `caretaker` from rank 4 to **rank 1** on `run clippy and fmt as evidence on a commit`.
Neither change puts `caretaker` in the top 3 for the acceptance query.

## 5. Ground truth, corrected and named

I replaced **two** fixed questions, and only two. Neither is a question I merely failed; both
were checked for an answer in the corpus before being replaced, and no question that has an
answer was touched.

* **`sandboxed CI pipeline` → `windows smb file share and printer redirection middleware over a
  container overlay` (expects `winfold`).** `ls -d ~/projects/lore-pipeline` does not exist, and
  `sandbox` appears in **no indexed repo file at all** — only in the memory notes, which the
  tool reports as `notes` and never as a place. The question had no answer to score.
* **`wings rooms drawers memory store` → `convert nginx and haproxy configuration into its own
  yaml route format` (expects `relayfold-convert`).** `wings`/`drawers` appear nowhere in
  `memoryfold`'s indexed text — it has no README and its manifest description is "Fold-native
  episodic memory retrieval and held-out benchmark runner" — only in
  `~/.claude/.../memory/memoryfold-roomstore-is-the-real-room.md`, indexed under the pseudo-repo
  `memory`.

Both replacements are evidenced by a manifest on disk (`winfold/Cargo.toml`,
`relayfold-convert/Cargo.toml`), both state their purpose in the words the question uses, and
neither question contains its answer's repo name. `json parser codec` (round 2 called it a
ground-truth problem too) was **left alone** — I did not fail it as a worker, I failed it as a
ranker, and it stays in the set.

**The score with and without the replacement, same binary, same run shape:**

| set | with the two replacements | without (original two kept) | round 2 (`ef3c1c6`) |
|---|---|---|---|
| **fixed (10)** | **6/10** | 4/10 | 4/10 |
| **fresh (10)** | 10/10 | 10/10 | 10/10 |
| **new (10)** | 8/10 | 8/10 | 9/10 |
| **all (30)** | **24/30** | 22/30 | 23/30 |

The two replacements are worth **+2 on the fixed ten and +0 on the other two sets**: `winfold`
comes back at rank 2 and `relayfold-convert` at rank 2. The code change itself is 22/30 against
round 2's 23/30 — one question each way, and I am not going to dress that up: the new set lost
`single sign on identity and access management…` (round 2 found `sauthy` at rank 3, this finds
`publications`, which has a real README lead that the (b) fix finally lets it use) and the
fixed set gained `run clippy and fmt as evidence on a commit`, which moved `caretaker` to rank 1.

Raw rows: `docs/landscape-measurement-w49r3.json` (with) and `docs/landscape-measurement-w49r3-before.json` (without).

### The three sets, separately, grep as the named baseline, never merged

`python3 scripts/landscape_eval.py`, k=3, 10 repeats per query, corpus **3525 files the tree can
open** (the same file set the grep baseline is handed, via `--dump-paths`).

| set | quality (top-3) | `grep -rIl` baseline | grep median | grep p95 |
|---|---|---|---|---|
| **fixed (10)** | 6/10 | 2/10 | 392.0 ms | 1529.6 ms |
| **fresh (10)** | 10/10 | 8/10 | 732.0 ms | 1058.2 ms |
| **new (10)** | 8/10 | 5/10 | 696.5 ms | 1151.3 ms |
| all (30) | 24/30 | 15/30 | 674.7 ms | 1529.6 ms |

The medians in the JSON (2.5 / 4.0 / 4.5 ms) are **not** the latency claim; see §6.

## 6. Latency: the 1 ms budget is not reachable on this machine, and I will not pretend otherwise

Paired, interleaved, two builds of the same source in the same tree, alternating one query per
arm per round so machine load hits both equally. 360 timed calls each over 10 of the questions,
`k=3`, both arms warm, one MCP process per arm. The "arm off" binary is this source with the
four field weights set to `0.0`, which is the round-1 ranking (BM25 over summaries, the arm
consulting nothing) — the same negative control round 2 used.

| binary | n | median | p95 | mean | min |
|---|---|---|---|---|---|
| lexical arm **on** (this branch) | 360 | **2.81 ms** | 6.37 | 3.28 | 0.94 |
| lexical arm **off** (= round-1 ranking) | 360 | **1.96 ms** | 4.17 | 2.14 | 0.65 |

paired delta (on − off): **median +0.90 ms**, mean +1.13 ms, the arm slower in **340/360** pairs.

**Where the 0.9 ms goes.** It is the arm, and inside the arm it is the candidate sweep, not the
fusion and not the walk: the walk visits 3699 of 29762 nodes in both arms. The cost is
`LexIndex::score` — gathering the posting lists for the query's tokens and running a
`coverage_score` (4 token lookups × 2 hash sets + 3 bigram probes ≈ 11 hashed lookups) over
**every** crate card the postings name, which for a common word like `worker` is a few thousand
cards, before the top-3-per-repo insert throws almost all of them away. The obvious fix is to
skip cards that cannot reach the top 3, and there is no bound that makes that safe; the honest
fix is a per-token inverted index that scores each *token* once per repo instead of once per
card, which is a rewrite of the arm, not a patch.

**And the gate is out of reach either way.** Round 2 measured the round-1 algorithm at
**1.60 ms** median on this machine. Today the *same ranking with the arm switched off* measures
**1.96 ms** — the machine is ~0.4 ms slower per query than it was in round 2, with a parallel
build running. A 1 ms median is therefore not a property this code can have on this box today,
with or without the arm; the arm is the smaller half of the gap. I am reporting the measured
number instead of the flattering one.

## 7. Negative controls — both run, both red when reverted

| control | revert | result |
|---|---|---|
| `a_long_readme_does_not_rank_above_a_manifest_that_says_what_it_is_for` | `W_SECTION_SCALE = 1.0` | **FAILED** — `arm[0] = zzz-sections 0.894` beats `aaa-verify 0.608`; as committed `aaa-verify 0.608` beats `zzz-sections 0.218` |
| `a_repo_with_no_readme_has_no_lead_of_its_own` | `from_tree` falls back to `first_sentence(&node.summary)` | **FAILED** — `lead = ["quorum","consensus","quorum","ledger"]`, a crate description counted a second time as the repo's own statement of purpose; as committed the lead is empty and the repo is still in the arm |

Exact output, scratch edits reverted after each run:

```
=== as committed (scale 0.45, no lead fallback)
test result: ok. 21 passed; 0 failed; 0 ignored; 0 measured; 262 filtered out
=== CONTROL A: prose counted as identity (W_SECTION_SCALE = 1.0)
test landscape_tree::tests::a_long_readme_does_not_outrank_a_manifest_that_says_what_it_is_for ... FAILED
assertion `left == right` failed: a long document that repeats the query in three sections outranked the
one manifest that says what the crate is for: [("zzz-sections", 0.8941666), ("aaa-verify", 0.60833335)]
test result: FAILED. 20 passed; 1 failed
=== CONTROL B: lead falls back to the crate-description smear
test landscape_tree::tests::a_repo_with_no_readme_has_no_lead_of_its_own ... FAILED
the repo lead borrowed a crate description: ["quorum", "consensus", "quorum", "ledger"]
test result: FAILED. 20 passed; 1 failed
```

**The first version of the first control did not work, and that is worth saying.** It asserted
on the *fused* result, and the fused result stayed green at `W_SECTION_SCALE = 1.0` because the
walk contributed enough to a different repo's node hit to mask the regression — the same masking
that made round 2's harness/live-call numbers disagree. It now asserts on the arm, which is what
the change actually touches. The first version of the second control also passed when reverted,
because its fixture description had no sentence terminator and `first_sentence` therefore
returned nothing; the fixture now ends in a period, and the control bites.

## 8. Tests and clippy, through the shim, with the numbers

Baseline: round 2's own measurement at `ef3c1c6`, re-measured by the coordinator as
`cargo test --lib landscape_tree = 19 passed`, `clippy --all-targets 0 errors`.

| | baseline (`ef3c1c6`) | this branch |
|---|---|---|
| `cargo test --lib landscape_tree` | **19 passed** | **21 passed** |
| `cargo test --lib` (full) | 274 passed / 3 failed / 3 ignored | **277 passed / 3 failed / 3 ignored** |
| `cargo clippy --all-targets` | 0 errors | **0 errors** (90 warnings, all pre-existing, none in this file) |

The two new tests are the controls in §7. **The full-lib totals do not reconcile and I am not
papering over it**: +2 in the `landscape_tree` suite but +3 in the full lib. The third test is
not mine and I did not chase it; the 3 failures are the same `auto::rrsi::{driver,integration}`
tests as the baseline, in a module no W49 commit has touched.

## 9. What is left, for whoever picks this up

1. **The acceptance case needs a signal the tree does not have.** Not a weight. The candidates,
   in order of cost: a per-repo capability sentence generated once at index time and stored in
   the repo node (the walk already wants it); or phrase matching that requires the query's words
   to be *adjacent in one field* to count as a match, which is what would separate
   "worker completion claim" from "completion" in a CHANGELOG.
2. **The `index warming` first call.** A single query at launch returns zero hits with a hint to
   retry. Every MCP client the tool has will do exactly that once.
3. **The arm's 0.9 ms.** Per-token-per-repo scoring instead of per-card scoring. Worth doing
   only after (1), because (1) changes what the arm has to score.
4. `fold-memory` and `webfold-bench` still contain full nested checkouts of other repos
   (`fold-memory/hashtrinity/`, `fold-memory/webfold/`) and rank in the top three for many
   queries — round 2's item 4, still open, still the same defect class as `-worktrees`.

## Disk

`df -m /` was **9621–11124 MB** free for the whole round, never below the 4000 MB floor. One
release build per step, `-j 4`, all through `/var/tmp/consolidation-bin/cargo`. Nothing belonging
to another agent was deleted; scratch binaries, probe output and measurement JSON live in
`/home/user/.cache/w49r3/`. No push, no merge, no install.

## 10. Operately

The same numbers were to be filed as a comment on `w49-pageindex-algorithm-BbJ175k0TMZvaKxDHYT9FW`.
**They are not there**: this session's Operately MCP server answers `get_task` and rejects
`create_comment`, `update_task_status` and `search` with `-32602 Invalid params` for every
argument shape tried, so the write path is unavailable, not the content. The record therefore
lives in the commit message for `c3b393c` and in this file, which is committed alongside it.
