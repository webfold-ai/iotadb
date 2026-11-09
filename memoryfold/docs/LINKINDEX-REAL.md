# LinkIndex on real timestamped triples

What this is: the plain count baseline in `src/claims.rs` (`LinkIndex`, `evaluate`, and the first-seen protocol
`evaluate_protocol` / `evaluate_windows`) run on triples extracted from real git histories, split at frozen time cutoffs.
What it is not: any evidence about a learned predictor, or about scientific claims. Dependency edges between Rust crates
and author-touches-file edges are not hypotheses, and a count baseline is the thing a learned predictor would have to beat,
not a predictor of discovery.

## Data

All triples are extracted by `examples/link_eval_git.rs`, which calls the `git` CLI through `std::process` and parses
`Cargo.toml` with a small hand parser (tables `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`,
`[target.X.dependencies]`, `[dependencies.foo]`; `[workspace.*]` is skipped). Time is the commit time (`%ct`).

| set | relation(s) | source | triples | unique | subjects | objects | span |
|---|---|---|---|---|---|---|---|
| dynamo-deps | `depends_on`, `dev_depends_on` | ai-dynamo/dynamo, full history, HEAD `1ecc8702a413`, 8107 commits, 1205 manifest versions | 2081 | 1903 | 90 | 305 | 2025-02-04 .. 2026-10-22 |
| dynamo-authors | `edited` | same clone, all 8107 commits | 75842 | 44017 | 476 | 14871 | 2024-12-20 .. 2026-10-24 |
| webfold-deps | `depends_on` | four small full-history clones: memoryfold `0489e36a6b91` (103 commits), webfold-bench `ccd2255c9863` (72), pii-svc `834a647fbd5d` (87), sangsec `d2bdcb87da36` (18) | 113 | 111 | 19 | 56 | 2026-05-10 .. 2026-10-23 |

Which clones on the box have history: `memoryfold` (103 commits), `webfold-bench` (72) and, under the scratch directory,
`pii-svc` (87) and `sangsec` (18). `fold`, `biota`, `bedrock`, `hashtrinity`, `galvanize`, `modelfold`, `verdict`,
`transcode`, `corpusforge` have 1 to 5 commits and cannot be split by time. `/home/user/upstream/dynamo` is a depth-1 clone, so
I cloned its full history again (`git clone --bare https://github.com/ai-dynamo/dynamo`, a third-party repository, not ours).
The dynamo sets are the only ones with enough triples to say anything; the Webfold set (113 triples, 14 to 69 test
positives) is shown only because it is our own history, and its percentages are each one or two triples.

Triple semantics for `deps`: a triple `(crate, depends_on, dependency)` is emitted at the commit where a manifest gains that
dependency relative to its first parent (every dependency of a manifest counts as added at the commit that creates it;
merge commits carry no diff and emit nothing). Removals are not modelled. Spot check: all 74 `[dependencies]` entries
of `dynamo-runtime` at HEAD appear in the extracted set for that crate.

## Commands

Build (the crate's private git dependencies were patched to local path dependencies in a private copy; that patch is not in
the commit; see "What compiled"):

```
cargo build --release --example link_eval_git
```

Run (wall clock, not taken under the measurement lock: about 10 s for dynamo deps, about 3 min for dynamo authors because every first-seen triple scans its candidates, a few seconds for the Webfold set):

```
B=target/release/examples/link_eval_git
git clone --bare https://github.com/ai-dynamo/dynamo dynamo.git        # HEAD 1ecc8702a413 when run
$B deps    dynamo.git --cutoff-frac 0.5,0.7,0.85 --ks 1,5,10 --window-days 30 --windows 3 --dump dynamo-deps.tsv
$B authors dynamo.git --cutoff-frac 0.5,0.7,0.85 --ks 1,5,10 --window-days 30 --windows 3
$B deps /home/user/memoryfold /home/user/webfold-bench pii-svc sangsec --cutoff-frac 0.5,0.7,0.85 --window-days 14 --windows 2
```

`--cutoff-frac f` freezes the cutoff at the commit time by which fraction `f` of all triples had been observed; the exact
epoch is printed and is in the outputs, so a cutoff can be re-frozen with `--cutoff YYYY-MM-DD`. Raw outputs are in
`docs/linkindex-real/` (`*.txt`; `dynamo-deps.tsv` and `webfold-deps.tsv` are the extracted triples as time, subject, relation,
object; the 5.8 MB authors triple file is not committed).

## Protocols

`evaluate` (existing): train on `time < cutoff`, test on every triple at or after the cutoff; model hit = true object in
the top k for `(subject, relation)` from counts; baseline hit = in the top k for the relation alone. `n_novel` counts test
triples whose exact `(s, r, o)` is absent from training.

First-seen protocol (new, after Hakken): train on `time <= cutoff`; a test positive is a unique `(s, r, o)` whose first
observation is after the cutoff, counted once. Arms: `subject-aware counts` (the `LinkIndex` model), `relation popularity`
(top k objects of the relation, skipping objects already linked to that subject), and `CN then PA` (Common Neighbors
count on the undirected train graph, then Preferential Attachment `deg(s) * deg(o)`, then popularity, skipping known
objects; my lexicographic choice of how to combine the two scores). Recall is reported micro (all positives) and macro (mean over
relations that have a positive). Windows keep the model frozen at the cutoff and score disjoint windows `(t, t+w]`,
`(t+w, t+2w]`, ...; a triple first seen in an earlier window is not a positive of a later one.

## Results

Percentages are hit@1 / hit@5 / hit@10. "Model" is the subject-aware count model.

### dynamo-deps (crate dependency additions)

| cutoff | n_train | n_test | n_novel | all: model | all: baseline | novel: model | novel: baseline |
|---|---|---|---|---|---|---|---|
| 2025-11-10 | 1038 | 1043 | 1006 | 0.2 / 0.7 / 1.2 | 3.8 / 18.8 / 28.1 | 0.0 / 0.0 / 0.0 | 3.8 / 18.9 / 27.8 |
| 2026-04-22 | 1456 | 625 | 615 | 0.0 / 0.2 / 0.2 | 3.5 / 22.6 / 31.4 | 0.0 / 0.0 / 0.0 | 3.6 / 22.9 / 31.5 |
| 2026-07-20 | 1735 | 346 | 305 | 1.2 / 4.0 / 6.9 | 3.2 / 20.8 / 33.8 | 0.0 / 0.0 / 0.0 | 3.0 / 21.0 / 32.5 |

First-seen protocol, open window after the cutoff (micro; macro over the two relations in brackets for hit@10):

| cutoff | train | positives | subject counts | popularity | CN then PA |
|---|---|---|---|---|---|
| 2025-11-10 | 1041 | 934 | 0 / 0 / 0 | 3.7 / 19.5 / 27.8 (25.4) | 3.6 / 19.3 / 27.6 (25.7) |
| 2026-04-22 | 1457 | 560 | 0 / 0 / 0 | 3.9 / 23.6 / 32.1 (33.4) | 3.8 / 22.9 / 31.4 (32.6) |
| 2026-07-20 | 1776 | 296 | 0 / 0 / 0 | 4.1 / 22.6 / 35.5 (35.6) | 3.7 / 19.6 / 28.0 (27.1) |

### dynamo-authors (author edits file)

| cutoff | n_train | n_test | n_novel | all: model | all: baseline | novel: model | novel: baseline |
|---|---|---|---|---|---|---|---|
| 2026-04-15 | 37905 | 37937 | 31754 | 0.3 / 1.2 / 1.9 | 0.3 / 1.7 / 2.6 | 0.0 / 0.0 / 0.0 | 0.2 / 0.9 / 1.2 |
| 2026-07-16 | 53062 | 22780 | 18026 | 0.4 / 1.7 / 2.8 | 0.7 / 1.9 / 2.8 | 0.0 / 0.0 / 0.0 | 0.3 / 0.8 / 1.2 |
| 2026-08-31 | 64452 | 11390 | 8056 | 1.2 / 3.1 / 4.6 | 0.8 / 2.4 / 3.5 | 0.0 / 0.0 / 0.0 | 0.3 / 0.9 / 1.4 |

| cutoff | train | positives | subject counts | popularity | CN then PA |
|---|---|---|---|---|---|
| 2026-04-15 | 37928 | 21057 | 0 / 0 / 0 | 0.2 / 0.8 / 1.2 | 0.2 / 0.7 / 1.2 |
| 2026-07-16 | 53114 | 13435 | 0 / 0 / 0 | 0.2 / 0.8 / 1.3 | 0.2 / 0.8 / 1.4 |
| 2026-08-31 | 64473 | 6677 | 0 / 0 / 0 | 0.3 / 1.0 / 1.6 | 0.3 / 1.2 / 1.8 |

### webfold-deps (113 triples; read as a smoke test, not a result)

| cutoff | n_train | n_test | n_novel | all: model | all: baseline | novel: baseline | protocol positives | popularity | CN then PA |
|---|---|---|---|---|---|---|---|---|---|
| 2026-09-12 | 44 | 69 | 69 | 0 / 0 / 0 | 15.9 / 27.5 / 31.9 | 15.9 / 27.5 / 31.9 | 52 | 21.2 / 25.0 / 34.6 | 21.2 / 25.0 / 34.6 |
| 2026-09-24 | 77 | 36 | 34 | 0 / 5.6 / 5.6 | 19.4 / 25.0 / 50.0 | 20.6 / 23.5 / 50.0 | 31 | 19.4 / 25.8 / 51.6 | 19.4 / 29.0 / 51.6 |
| 2026-10-01 | 95 | 18 | 16 | 0 / 0 / 11.1 | 16.7 / 27.8 / 33.3 | 18.8 / 25.0 / 31.2 | 14 | 21.4 / 28.6 / 28.6 | 21.4 / 28.6 / 28.6 |

### Windows

Per-window numbers for every cutoff are in the raw outputs. The windows are small and noisy: for dynamo-deps at 2025-11-10
the three 30-day windows hold 61, 5 and 46 positives and popularity hit@10 is 19.7%, 0% and 32.6%. For dynamo-authors the
windows hold 2000 to 5000 positives and popularity hit@10 stays in 1.1% to 2.2% with no visible decay across three months.
I would not read a trend from the dependency windows.

## What it shows, and what it does not

* **The subject-aware count model cannot hit a first-seen triple; this is by construction, not a finding.** It proposes
  only objects already seen with that `(subject, relation)`, so on the novel subset and on first-seen positives its hit
  rate is exactly 0.0% in every row above. Its non-zero "all" numbers come only from repeated triples (a crate re-adding a
  dependency, an author re-editing a file), which `evaluate` counts as hits and the first-seen protocol does not. The
  existing `evaluate` therefore cannot separate subject-aware counts from the baseline on discovery cases; the new
  protocol is what the comparison needs.
* On first-seen dependency additions, the relation-popularity baseline reaches about 4% / 20-24% / 28-36% (hit@1 / 5 / 10)
  on dynamo, because a few dependencies (the workspace's common crates) are added again and again by new crates. On
  author-edits-file it reaches about 0.2% / 0.8% / 1.3%, because there are about 15 000 candidate files and no file is that
  popular. Both numbers are measured and are what any predictor of new edges in these graphs has to beat.
* CN then PA is within about a point of popularity on author-file (bipartite, so Common Neighbors is always zero there and
  the rule reduces to degree popularity) and is equal or a few points below popularity on crate dependencies. On this data
  it adds nothing over popularity, which is the honest reading; the rule is one specific combination I chose, and other
  weightings were not tried.
* Single dataset per kind, one repository for the large sets, one fixed choice of cutoffs (by triple fraction), no confidence
  intervals, and a dependency graph whose edges are largely copied from sibling crates in the same workspace. Nothing here
  says anything about a learned hypothesis predictor, about knowledge-graph claims in a scientific literature, or about
  whether count baselines are hard to beat on such a graph.

## What compiled and ran

* Whole-crate build is not possible in this environment: `kleis` at the pinned rev and `relayfold` (needed by `sangdb`
  through `transport`) are private and unreachable here. In a private copy outside the repo I patched git dependencies to local
  paths (hashtrinity, sangsec, pii-core, modelfold, guardfold, aim-core; `kleis` replaced by the in-tree copy at
  `fold/kleis`, which is not the pinned rev) and removed from the private `lib.rs` two modules that do not compile there:
  `usage_rollup` (needs `sangdb`) and `trace_ontology` (uses `SyntaxTerm::Atom` / `Atom::String`, which the pinned hashtrinity
  does not have; this is an error in the repo itself, not in the patching). With that, `cargo check --lib`,
  `cargo test --lib claims` (16 passed), `cargo test --lib journal` (15 passed), `cargo test --example link_eval_git`
  (2 passed) and `cargo build --release --example link_eval_git` succeed. Nothing was run in CI.
* The extractor example only needs `memoryfold::claims` and hashtrinity, so it builds wherever `claims.rs` builds.
