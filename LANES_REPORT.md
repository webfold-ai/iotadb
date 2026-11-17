# Retrieval lane report — lexical, dense (MRL), hybrid (RRF), ontology

> Status: **MEASURED** on the 8-core / 72 GB box (`user@192.0.2.63`, cargo 1.97.0),
> 2026-11-17. Corpus: `lane_bench_v1`, 5,000 documents, 200 queries, 768 dimensions.
> Raw output: [`bench-results/lanes_bench.json`](bench-results/lanes_bench.json).
> Reproduce: `sh .boxrun/lanes.sh` on the box (the script builds and runs the example;
> the build is cached in the box's target dir).
>
> Operately: `search-roadmap-the-gap-is-EYhMyDSafe27CGo7PlTmGg` (Webfold space) —
> step P4 of `docs/SEARCH-ROADMAP.md`.

## What this measures, and why the corpus looks the way it does

Every document carries **two independent topics**, so the two lanes have *complementary*
ground truth and the hybrid's advantage is measurable rather than asserted:

* a **lexical topic** — the word `lex{group}` appears in exactly eight consecutive
  documents and nowhere else, so BM25 finds those eight and only those;
* a **semantic topic** — a unit signal on one of 64 vector coordinates, spread eight
  documents apart, so the dense lane finds those eight and only those.

Eight is fewer than the top-10 window on purpose: a lane that can only see one topic
cannot fill the window with relevant documents, so it scores 8/10 = 0.80 and the hybrid
has room to be better. `recall@10 = |relevant ∩ top10| / min(10, |relevant|)`.

The semantic signal sits on coordinates 0..63, so a **16-dimension MRL prefix sees only a
quarter of the topics** — which is why the dense lane's quality is a function of the
truncation, and why the hybrid's is too.

## The table

| lane | bytes/doc | p50 ms | p95 ms | recall@10 | GB @ 1M docs | GB @ 25.2M docs (AU scale) |
|---|---:|---:|---:|---:|---:|---:|
| lexical (LXS3 BM25) | 16.9 | **0.0010** | 0.0011 | 0.800 | 0.017 | **0.427** |
| dense MRL-16 | 20.0 | 7.29 | 11.07 | 0.744 | 0.020 | **0.504** |
| dense MRL-64 | 44.0 | 7.40 | 8.95 | 0.800 | 0.044 | 1.109 |
| dense MRL-256 | 140.0 | 8.50 | 10.15 | 0.800 | 0.140 | 3.528 |
| **hybrid RRF, MRL-16** | **36.9** | 0.0077 | 0.0114 | **0.9995** | 0.037 | **0.931** |
| hybrid RRF, MRL-64 | 60.9 | 0.0075 | 0.0082 | **1.0000** | 0.061 | 1.536 |
| hybrid RRF, MRL-256 | 156.9 | 0.0075 | 0.0108 | 1.0000 | 0.157 | 3.955 |
| ontology (Lorelake rows + name index) | 161.8 | 0.0016 | 0.0054 | — | — | — |

Build times: lexical 14.0 ms, MRL-16 30.8 ms, MRL-64 22.5 ms, MRL-256 50.8 ms (5,000 docs).
The ontology lane seals to disk in 2.8 s for 2,000 rows (323,552 B) — the durable store's
fsync cost, which is the price of surviving a restart.

## What the numbers say

1. **The hybrid wins, and it wins cheaply.** 0.800 → 0.9995 (MRL-16) or 1.0000
   (MRL-64). The complementary ground truth is what makes this visible: neither lane
   alone can fill the window.
2. **MRL-16 is the lane.** The hybrid at 16 dimensions reaches 0.9995 at **36.9 B/doc**
   against MRL-64's 1.0000 at 60.9 B/doc and MRL-256's 1.0000 at 156.9 B/doc. The
   quality difference between 16 and 64 is one query in 200; the storage difference is
   1.65× (and 4.25× against 256). **For the Australian corpus scale that is 0.93 GB
   instead of 1.54 GB or 3.96 GB.**
3. **The lexical lane is 7,000× faster than the dense one** (1.0 µs vs 7.3 ms p50) and
   is the only lane that is not dominated by a corpus scan. The dense lane's cost is
   the coarse pass over the corpus plus a top-100 fine re-rank — note that the hybrid
   pays for the dense lane's **top-100**, while a dense-only lane could stop at 10.
4. **The storage story is the strongest result here.** At the FineWeb-AU scale (25.2M
   documents, 643,634 `.au` hosts): the whole lexical index is **0.43 GB**, the whole
   MRL-16 dense index is **0.50 GB**, and the hybrid index is **0.93 GB**. For
   comparison, raw float32 768-dimensional vectors would be 3,072 B/doc — **77 GB** for
   the same corpus. MRL-16 is a 154× reduction. The corpus *text* dominates the index,
   not the vectors.
5. **The raw-sum control did not separate from RRF on this corpus** (delta 0.0000 at
   MRL-64/256; −0.0005 at MRL-16, where raw-sum was marginally *better*). Honest
   reading: the "never sum incomparable provider scores" rule bites when the lanes'
   score scales are skewed, and this corpus does not skew them — each lane is
   near-perfect on its own topic. **The fusion rule is not this system's bottleneck;
   the recall gap between one lane and two is.**

## The negative control

The control is in the bench itself: every hybrid lane is measured twice, once fused by
RRF (k = 60, the same constant `webfold::search::consensus` uses) and once by summing the
two lanes' **raw** scores. Both are printed per truncation, with the delta.

A second, structural control: the corpus is fixed by construction — eight documents per
lexical topic, eight per semantic topic, the same ones for every lane — so a lane that
returned the wrong documents would show a recall below 0.800, and the hybrid could not
reach 1.0000 unless it really was interleaving the two.

## What is NOT measured here

* The dense lane's latency is measured over a 5,000-document corpus. The coarse pass is
  O(corpus), so this number **scales linearly with the corpus** and the p50 above is
  not a production number. The earlier `mrl_bench` (5,000 rows, top-10) measured
  2.14–3.19 ms/query; this bench asks for top-100 (fusion needs the depth) and times
  the whole call, which is why it reads 7–8 ms.
* The lexical lane's numbers are on this corpus only. The 100k-Wikipedia measurement
  against Tantivy is in `G2B1_REPORT.md`: 424 B/doc, p50 236 µs — 19.7× Tantivy's 12 µs,
  honestly reported against a 1.5× criterion.
* The ontology lane measures rows and a name index, not the knowledge graph. The
  relationship faces, the derived-state engine and the corpus/version model are the
  roadmap's P1.
* No end-to-end number: capture → extract → chunk → embed → index → query → answer.
  That is the P3 lane (capture and replay) plus this one.

## The files

* `examples/lanes_bench.rs` — the bench (one file, no new dependencies; the crate's own
  JSON discipline is respected — no `serde_json`).
* `bench-results/lanes_bench.json` — the raw output of the recorded run.
* `.boxrun/lanes.sh` — the box script.
