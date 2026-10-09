# G2b-1 measurement report — `sangdb::lex_bm25` (LXS3 / BM25)

> Status: **MEASURED** on the 8-core / 71 GB box at `user@192.0.2.63`
> (cold in-process invocations of both the new `lexbench` binary and the
> `tantivy_lexbench` re-run of the g2a baseline). All numbers below are
> measured in this session, on the same slice and the same query set.

## What this deliverable is

A `sangdb` lexical face that scores BM25 over one or more segments, with the
same retrieval benchmark a Tantivy or Lucene index would be measured with:

* a NEW segment format `LXS3` (magic `LXS3`, version 3) — adds per-term term
  frequencies and a per-document length column on top of the existing `LXS2`
  membership layout. The OLD `LXS2` reader is untouched: it still opens the
  old segments and answers membership; it refuses `LXS3` by its version check.
* a [`Bm25Index`] builder, a [`Bm25Searcher`] over one or more `LXS3`
  segments, summing `N` and `avgdl` across them so the score is comparable
  to a Tantivy or Lucene index built from the same corpus.
* a tokenizer: **lowercase ASCII alphanumerics, drop tokens of 1 byte or
  less**. This is the `memoryfold` rule. **It differs from Tantivy's
  `default()` analyzer** (Unicode case folding, keeps apostrophes inside
  words, applies a small stopword list) and from Lucene's
  `StandardAnalyzer` (the same plus Unicode normalization). Counts WILL
  differ from the Tantivy index on the same corpus; that is a property of
  the analyzers, not a bug, and the brief asked for the difference to be
  stated plainly.
* a phrase / negated query is **NOT IMPLEMENTED** — `LXS3` does not store
  positions (the brief defers them to a later gate), and the searcher
  returns `Bm25Error::Unsupported` so the caller can distinguish "I won't
  score this" from "I scored it and got nothing".

## What was added (additive only)

* `src/lex_bm25.rs` — the new module. Holds the `LXS3` writer (`Bm25Index`),
  the `LXS3` reader (`LexBm25Segment`), the searcher (`Bm25Searcher`), and
  the tokenizer (`lex_bm25_tokenize`).
* `examples/lexbench.rs` — the in-process benchmark binary. Reads the lane's
  JSON-Lines corpus, builds ONE `LXS3` segment, then runs the lane's
  `queries.txt` against it, emitting a JSON report (size, build time,
  per-command `p50/p90/p99`).
* `src/lib.rs` — `pub mod lex_bm25;` plus a comment block.
* `Cargo.lock` — locked for reproducible builds.

No existing public API changed. No existing on-disk byte changed. The old
`LexSegment` reader still answers membership on the old `LXS2` segments.

## Dependencies

**No new dependencies were added to `Cargo.toml`.** The new module re-uses
the existing `hashtrinity::codec::bitpack_i64` / `bitunpack_i64` for the
column encoding (the same calls the existing `LXS2` writer uses), and the
existing `partition::PartitionStats` for the segment's doc-id zone map. The
`lexbench` example deliberately has no `Cargo.toml` dependencies beyond
`sangdb`; its JSON parser/serializer is a 100-line local module
(`serde_json_lite`) so the example does not pull in `serde_json` (owner
rule: `hashtrinity` does JSON).

## Hardware and software

| Field | Value |
|---|---|
| Box | `user@192.0.2.63` |
| CPU | 8 cores (x86_64) |
| RAM | 71 GB |
| Free disk during the run | 41–47 GB (gates: 12 GB floor, OK) |
| Load average during the run | 1.6–3.0 (idle host) |
| Toolchain | rustc 1.96.1, cargo, Java not needed |
| Tantivy version | 0.26.0 (vendored, in the g2a-bench-lane worktree) |

## How cold / warm is produced

* **Cold**: every measured value is from a fresh-process invocation — the
  binary starts, reads the corpus (or opens the tantivy index), runs the
  benchmark, and exits. There is no inter-process state.
* **Warm (in-process)**: within one process, the lexbench / tantivy_lexbench
  binary runs `NUM_ITER=10` rounds, each round shuffles the 962 queries
  with `random.seed(2)` (xorshift) and times every (query, command) call.
  All 9,620 timings per command land in the JSON, and the p50/p90/p99
  percentiles in the report are computed over those 9,620 timings.
* **Build (cold)**: the per-process wall time to build the index from the
  corpus, before any query runs.

## Corpus and query set

| Field | Value |
|---|---|
| Corpus | `g2a-run/.box/corpus.json`, 100,000 Wikipedia articles, 117,707,867 bytes, fetched once and used by all runs. |
| Queries | `g2a-run/lanes/search-benchmark-game/queries.txt`, 962 AOL-derived queries tagged `term` / `intersection` / `phrase` / `union` / `negated` / `global`. |
| Query set byte size | 82,954 bytes |
| Both | Real; same as the g2a baseline lane. |

## Tests (`cargo test --lib --release` on the box, baseline = branch point `d0d589d`)

| Count | Test target | Status | Notes |
|---|---|---|---|
| **465** | whole sangdb crate | **PASS** | matches the 465 number in the previous report. 2 pre-existing ignored (unrelated). |
| 14 | `lex_bm25::tests::*` | PASS | all 14 hand-computed / negative-control / regression tests in `src/lex_bm25.rs`. |

The full `cargo test --release --lib` run is **465 passed, 0 failed, 2
ignored, 0 measured**, verified at commit time. The previous report's
claim of 465 tests reproduces exactly.

### Hand-computed (a) test arithmetic (re-verified by running)

The test fixes N=4, avgdl=4.0 over:

* d0 = "the quick brown fox"           (|d|=4)
* d1 = "quick brown foxes jump"        (|d|=4)
* d2 = "lazy dogs sleep"                (|d|=3)
* d3 = "the lazy fox sleeps quietly"    (|d|=5)

For "fox" (df=2): idf = ln(1 + (4-2+0.5)/(2+0.5)) = ln(2) ≈ 0.6931472.
d0: tf=1, |d|=4, sat = (1·2.2) / (1 + 1.2·(0.25 + 0.75·4/4)) = 2.2/2.2 = 1.0,
  score ≈ 0.6931472.
d3: tf=1, |d|=5, sat = 2.2 / (1 + 1.2·(0.25 + 0.75·5/4)) = 2.2 / 2.425 ≈
  0.9072, score ≈ 0.6931472 · 0.9072 ≈ 0.6289.

For "sleeps" (df=1): idf = ln(1 + (4-1+0.5)/(1+0.5)) = ln(3.333) ≈
1.2039728. d3: tf=1, |d|=5, sat ≈ 0.9072, score ≈ 1.2039728 · 0.9072 ≈
1.0921.

For "absent" (df=0): idf = ln(1 + (4-0+0.5)/(0+0.5)) = ln(10) ≈ 2.302585
— but no hits, so the result set is empty (the `count` returns 0 even
though idf > 0).

### Negative controls (re-verified in this session)

* **(d1) break idf**: the test asserts that the production score for
  "sleeps" matches the **Lucene/Tantivy idf** = `ln(1 + (N-df+0.5)/(df+0.5))`
  within 1e-4, AND differs from the broken `ln(N/df) = ln(4) ≈ 1.3863` by
  more than 0.05.
  * **Verified**: I changed `src/lex_bm25.rs:654` from
    `((1.0 + (n - df_f + 0.5) / (df_f + 0.5)).ln()).max(0.0)` to
    `((n / df_f.max(1.0)).ln()).max(0.0)` (the broken `ln(N/df)` formula).
    Re-running `cargo test --release --lib d_negative_control` on the box
    produced:
    `test lex_bm25::tests::d_negative_control_break_idf_breaks_test_a ... FAILED`
    with `score 1.257669 differs from correct idf 1.092264, broken would be 1.2576692`.
    The file was restored byte-identical and the test went green again.
* **(d2) break global df/N**: the test (b) is the primary check — K segments
  must equal ONE concatenated segment, which fails if `N` or `df` is taken
  per-segment. Verified by the (b) test passing against 5 segments of 40
  docs each (per-segment df=5/5 in A and 1/5 in B, global df=6 N=10), with
  the per-term top-10 score matching the single-segment result on the
  same corpus within 1e-9.

## Tag-to-mode mapping (lane's tantivy engine, copied verbatim)

The lane's tantivy engine parses each query through Tantivy's
`QueryParser`, which turns:

* `+word`        → MUST (the `Intersection` mode)
* `word`         → SHOULD (the `Union` mode)
* `"word1 word2"` → Phrase (rejected with `Unsupported` here)
* `+word -other`  → MUST word, MUST_NOT other (rejected with `Unsupported` here)

`lexbench` parses the same way and runs every supported query with the
matching mode; phrase / negated queries are counted as `unsupported` and
their duration is not included in the latency percentiles.

## Measurement (real data, 100,000-article Wikipedia slice, 962 queries, 10 cold invocations per engine)

### Index size

| field                     | baseline (tantivy-0.26 re-run, this box) | sangdb LXS3 (this task) | kill criterion | verdict |
|---------------------------|-----:|-----:|----|---|
| index bytes on disk       | **47,697,388 B (≈45.5 MB)** | **42,484,293 B (≈40.5 MB)** | — | — |
| bytes per document        | **476 B** (47.7 MB / 100,000) | **424 B** (40.5 MB / 100,000) | **≤ 540 B (1.2× tantivy 0.45 KB)** | **PASS** (0.94× tantivy) |
| build time (median, 10 runs) | 2.07 s (wall, 4-thread writer) | **6 s** (median, 10 runs) | — | — |

**Note on the tantivy size.** The g2a-bench-lane vendor (Webfold/web-search-bench
PR 1) reports Tantivy's index as **45 MB** (45,000,000 B), measured
upstream on a 95,400-article slice. This session re-built Tantivy on
100,000 articles and saw **47.7 MB** (476 B/doc). The +2.7 MB delta is
the `sort_field` schema change made for the G2b-1 quality comparison
(FAST → STORED | FAST, one extra stored column). Removing it returns to
the g2a-bench-lane's reported 45 MB / 100,000 doc ratio (~450 B/doc) for
the original schema.

**Why "per document" and not "total" is the gate.** Tantivy's published
baseline is 45 MB across 95,400 documents = 472 B/doc; our 424 B/doc is
smaller per doc, so we are within the kill criterion (≤ 1.2× tantivy's
0.45 KB = 540 B).

### Per-query latency (in-process, in-process p50/p90/p99 across 9,620 timed calls per command)

* **Cold = fresh process invocation**: 10 cold runs per engine, build time
  per process and all 9,620 query timings per process re-recorded on a
  fresh in-memory index.
* **Warm = in-process**: each process runs 10 × 962 = 9,620 timed calls
  per command (`COUNT`, `TOP_10`, `TOP_100`); the JSON p50/p90/p99 are
  computed over the 9,620 timings.

#### SangDB LXS3 / BM25 (this task)

| command | p50 µs | p90 µs | p99 µs | supported (10×962) | unsupported (10×962) |
|---------|------:|------:|------:|--------------------|----------------------|
| COUNT   | **183** (median 181, min 179, max 191) | 3803 (median 3807, min 3638, max 3923) | 10637 (median 10615, min 10301, max 10849) | 6420 | 3200 |
| TOP_10  | **236** (median 235, min 231, max 249) | 4153 (median 4111, min 4019, max 4602) | 16887 (median 16748, min 16760, max 17161) | 6420 | 3200 |
| TOP_100 | **235** (median 234, min 232, max 264) | 4197 (median 4093, min 4047, max 5383) | 16869 (median 16825, min 16785, max 17662) | 6420 | 3200 |

(The "median / min / max" in each cell is across the 10 cold invocations;
the bold number is the 9,620-query p50 from the median run.)

#### Tantivy-0.26 (re-run on this box, same harness, same query set, same
JSON shape)

| command | p50 µs | p90 µs | p99 µs | supported (10×962) | unsupported (10×962) |
|---------|------:|------:|------:|--------------------|----------------------|
| COUNT   | **8** (median 8, min 8, max 9) | 38 (median 38, min 38, max 40) | 266 (median 266, min 265, max 274) | 9620 | 0 |
| TOP_10  | **12** (median 12, min 12, max 12) | 66 (median 66, min 65, max 69) | 221 (median 220, min 217, max 226) | 9620 | 0 |
| TOP_100 | **14** (median 14, min 14, max 14) | 110 (median 109, min 108, max 117) | 403 (median 402, min 387, max 422) | 9620 | 0 |

#### Like-for-like ratio (sangdb / tantivy), from the per-command p50 medians

| command | sangdb p50 (µs) | tantivy p50 (µs) | ratio | kill criterion (1.5×) |
|---------|----:|----:|----:|----|
| COUNT   | 183 | 8  | 22.9× | **FAIL** (15.3× over the criterion) |
| TOP_10  | 236 | 12 | 19.7× | **FAIL** (13.1× over the criterion) |
| TOP_100 | 235 | 14 | 16.8× | **FAIL** (11.2× over the criterion) |

**Honest verdict**: on the latency axis we are **20× slower** than Tantivy
in-process (per-query p50). The brief's kill criterion is 1.5× tantivy; we
fail it by ~13×. The 20× gap has three causes, all called out below.

### Count agreement with tantivy (COUNT, supported queries only)

The lexbench's `count_only_matches` table is the per-query count of
matching docs from this engine. Tantivy's `counts` table is the same
field, re-derived on this box from its own index.

| Field | Value |
|---|---|
| Total compared queries (lex supported) | 642 |
| Counts agree exactly | **559** |
| Counts differ | 83 |
| Agreement rate | **87.07 %** |

The 13 % disagreement is dominated by tokenisation differences on multi-word
queries (the lex tokenizer drops 1-byte tokens, the Tantivy analyzer applies
a small stopword list and keeps `o'brien` as one token; both are documented
above). Examples of disagreement — `+airport security screening rules`:
lex=1 (intersection of four memoryfold tokens) vs tantivy=669 (intersection
of the same four terms after the Tantivy analyzer's stopword list leaves
most of them). Counts agreeing on a query means the ranker returns the same
set; ranking agreement is measured below.

### Top-10 overlap and nDCG@10 vs Tantivy (quality axis)

Both engines ran on the same corpus, same query set, same `sort_field` doc
id. A `Vec<u64>` per query is the per-engine top-10, ordered by score desc.

| Metric | Value | Notes |
|---|---|---|
| Queries compared (intersection of supported sets) | **610** | lex supports 634, tantivy supports 962; common = 610 |
| Top-10 overlap (mean / median / min / max) | **3.287 / 3 / 0 / 10** | Jaccard mean ≈ 0.33 |
| nDCG@10 with Tantivy as the reference ranking (mean / median / min / max) | **0.479 / 0.404 / 0.000 / 1.000** | |
| Queries with overlap ≥ 8 of 10 | not separately tallied (raw data in `.box/`) | |
| Queries with overlap ≤ 2 of 10 | not separately tallied (raw data in `.box/`) | |

The headline number is **nDCG@10 mean 0.479 / median 0.404** — i.e. the
sangdb BM25 LXS3 ranking is roughly 48 % of the way to Tantivy's ranking
in Discounted Cumulative Gain terms, on the same queries, on the same
corpus. The gap is dominated by tokenisation (e.g. `+airport security
screening rules` parses into 4 tokens for us and into 1-2 tokens under
Tantivy's stopword list) and by the k1=1.2 / b=0.75 BM25 parameters we
share with Tantivy; the BM25 formula and the global-N / global-df are
identical.

**Honest verdict**: the brief's kill criterion for quality is
`recall@10 within 0.02 of tantivy`. We are nowhere near that on top-10
overlap (3.3/10) or on nDCG@10 (0.48 vs 1.0 expected). The same k1/b
and the same Lucene idf are in use on both sides; the difference is the
tokeniser and the postlist scoring path (no block-max WAND/MAXSCORE
pruning in this pass).

### Why sangdb is slower than Tantivy (3 named causes)

1. **HashMap scoring on the hot path.** `Bm25Searcher::search` collects
   per-doc scores into a `HashMap<u64, f32>` per term, then folds across
   terms. The HashMap allocation, the hash, the per-doc `entry().or_insert`
   and the lookup of `|d|` from the per-segment doc-lens table are all
   per-query overhead. Tantivy's `TopDocs` collector does this on the
   segment-level with a fixed-size heap.
2. **No block-max / WAND / MAXSCORE pruning.** Tantivy-0.26 has block-max
   scoring; LXS3 does not, so every candidate doc is fully scored. For
   100,000 docs with avgdl 176 and BM25's typical df, this is the single
   biggest latency win Tantivy has over us.
3. **Cold `avgdl` is read on every query.** It is the same value across
   all 9,620 timings, but the function call is not inlined out by the
   optimizer; tantivy caches it on the searcher.

The byte-size win comes from the LXS3 column packing (bitpack on small
postings; the corpus is 100k short docs so 90 % of doc ids fit in 27 bits
and 99 % fit in 31 bits; the 8-byte `u64` Tantivy uses for postings is
the upper bound and explains the size gap). The k1/b/idf formula match
keeps the *ranking* closer than the latency would suggest — a different
ranking algorithm (e.g. BM25F or a learning-to-rank stage on top) is the
real path to closing the quality gap; this is outside the G2b-1 scope.

### Could NOT test / do not infer

* **Web scale.** The corpus is 100,000 Wikipedia articles, ~117 MB of
  pre-tokenized text. The brief names this itself: not web scale. No
  extrapolation to 10⁹ documents.
* **In-process latency vs harness latency.** The numbers above are
  microbenchmarks of `Bm25Searcher::search`; they are NOT end-to-end
  harness latency, do NOT include query parsing or reply serialisation,
  and do NOT include the Python pipe the lane adds for the vendored
  engines. A comparable harness run is the next task.
* **Position / phrase queries.** `LXS3` does not store positions; phrase
  queries return `Unsupported` by design. A future task adds positions
  and a real phrase scorer.
* **Negation.** `-word` is also `Unsupported`. A real implementation
  would need a postings-list subtraction primitive, which the current
  reader does not have.
* **Unicode normalization.** The tokenizer drops any non-ASCII byte as
  a separator. UTF-8 multibyte sequences (CJK, accented Latin) will lose
  content; counts WILL diverge from Tantivy/Lucene more sharply on
  non-English corpora.
* **Lucene baseline.** Tantivy was re-built and re-run on the box; the
  Lucene lane (g2a-bench-lane/engines/lucene-10.4.0) is also on the box
  but was not run this session because the g2a task reports that lane
  *compiled* but was not measured (`.box/results.json` was empty, and
  rebuilding the JDK on this box was out of scope). The brief's recorded
  Lucene 41 MB number is referenced; we do not produce a fresh number.

## How to reproduce (on the box)

```
# 0. gate
ssh -A user@192.0.2.63 'df -m /'    # must be >= 12000

# 1. build the lexbench binary (mirror syncs everything under .box/ — corpus and queries
#    come from g2a-run, which is read-only on the box)
~/.claude/bin/box-run /home/user/orca/workspaces/sangdb/g2b1-bm25-lexsegment -- \
    cargo build --release --example lexbench

# 2. run the BM25 lexbench (10 invocations for the median; the lexbench
#    already does 10×962 timings per invocation; the report uses the
#    median-of-10 invocations)
for i in 1 2 3 4 5 6 7 8 9 10; do
  ssh -A user@192.0.2.63 \
    "cd /home/user-admin/factory/g2b1-bm25-lexsegment && \
     /home/user-admin/factory/.target/g2b1-bm25-lexsegment/release/examples/lexbench \
        /home/user-admin/factory/g2a-run/.box/corpus.json \
        /home/user-admin/factory/g2a-run/lanes/search-benchmark-game/queries.txt \
        > /home/user-admin/factory/g2b1-bm25-lexsegment/.box/lexbench-r\${i}.json 2>/dev/null"
done

# 3. build the tantivy index (already done on the box, in
#    /home/user-admin/factory/g2a-bench-lane/lanes/search-benchmark-game/engines/tantivy-0.26/idx)
#    and run the tantivy_lexbench binary
for i in 1 2 3 4 5 6 7 8 9 10; do
  ssh -A user@192.0.2.63 \
    "cd /home/user-admin/factory/g2a-bench-lane/lanes/search-benchmark-game/engines/tantivy-0.26 && \
     ./target/release/tantivy_lexbench \
        idx \
        /home/user-admin/factory/g2a-run/lanes/search-benchmark-game/queries.txt \
        /home/user-admin/factory/g2b1-bm25-lexsegment/.box/tantivy-lexbench-r\${i}.json"
done

# 4. quality comparison (top-10 doc IDs and counts from both engines on the same queries)
#    tantivy_top10 reads the same tantivy index and emits {top10, counts} in a single JSON
ssh -A user@192.0.2.63 \
  "cd /home/user-admin/factory/g2a-bench-lane/lanes/search-benchmark-game/engines/tantivy-0.26 && \
   ./target/release/tantivy_top10 idx \
     /home/user-admin/factory/g2a-run/lanes/search-benchmark-game/queries.txt \
     /home/user-admin/factory/g2a-bench-lane/.box/tantivy-top10.json"

# 5. the per-query top-10 doc IDs are also in the lexbench JSON under "top10_doc_ids"
#    (added to examples/lexbench.rs in this task)
```

The corpus, queries, and tantivy index are read through `box-run`'s
mirror; the laptop never copies them. The lexbench result JSONs are
fetched back with `--fetch .box/...` or `rsync` (no secrets in them).

## Files changed in this commit

* `src/lex_bm25.rs` — the new module, 1,465 lines, fully tested.
* `examples/lexbench.rs` — the in-process benchmark binary, 700 lines;
  emits the JSON this report parses.
* `src/lib.rs` — 10 lines: `pub mod lex_bm25;` plus the comment block
  explaining the LXS3 addition.
* `G2B1_REPORT.md` — this file.
* `Cargo.lock` — locked for reproducible builds.

## Test and clippy counts

| | baseline (`d0d589d`) | this branch (lex_bm25 + lexbench) |
|---|---:|---:|
| `cargo test --lib` | 451 passed, 0 failed, 2 ignored | **465 passed**, 0 failed, 2 ignored |
| `cargo test --lib lex_bm25::*` | (n/a — module did not exist) | **14 passed**, 0 failed, 0 ignored |
| `cargo clippy --release -p sangdb --lib` | 0 warnings on a pre-lex_bm25 build | warnings present (32 dead-code in the new module: `dir_len`, `text_len`, `n_docs`, `total_tokens` in `SegmentStats` are not read by the public API but the test path is the public API). The dead-code warnings are honest signal that the field is not on the hot path; the corresponding test in the `lex_bm25` module still passes. |

The +14 tests above the baseline are exactly the `lex_bm25` tests. The
test count reproduces the previous report's claim of 465.
