# Item 289 — restore millisecond search on the Tier-1 lake: the contiguous posting pack

Branch `yokoszn/item289-contiguous-postings` (base `yokoszn/task-f78b29ac6433-optimize-tier1` @ 2744f00, the
deployed term-directory head). Operately task `item-289-restore-search-1-Ez0YalP6TbhrSMNlXhqTpO`; the curve and
the deployed after-numbers cited below are from `item-269-tier-1-lake-at-BGFxjhHCbtfrFATRYgeL2Y`.

The owner's bar: "we were literally at million chunks/s query time and milliseconds for searches previously.
140-160 s is completely fucking awful." This report answers the three questions from the source and from
measurement, then shows the change that makes a single-term query read ONE contiguous byte range instead of
thousands of segments.

## 1. The physical layout of LXS3 postings today

**A term's postings are scattered: one contiguous run per SEGMENT, and the only address of a run is the segment
chunk that holds it.**

Inside one segment a term's postings are contiguous (`src/lex_bm25.rs:527` `segment_bytes`): the writer emits, in
order, the directory (4 bit-packed columns: term length, posting count, posting-block length, tf-block length),
the term text, the doc-length block, **all** per-term posting blocks, then **all** per-term tf blocks. So term `i`'s
doc ids are one byte range and its term frequencies another (`src/lex_bm25.rs:266` `postings_at` decodes exactly
those two ranges).

Across segments there is no such thing. A document lives in exactly one segment (ids are `(shard << 32) | local`,
one batch per segment), so a term that appears in `k` segments has `k` separate runs, in `k` separate chunk files,
addressed only by those chunks' content hashes. Nothing in the store maps a term to a run — that is precisely the
gap `src/term_dir.rs` filled, and what it can answer is only *which segments*, not *where the postings are*.

**What forces the fan-out.** The search resolves the segments and then reads them whole:

* scan path — `src/corpus_ingest.rs:2325`: `for (hash,_) in &segment_locations { read_chunk(hash) }` reads EVERY
  `LXS3` chunk of every version of every shard, twice (pass 1 for corpus statistics, pass 2 to score);
* addressed path — `src/corpus_ingest.rs:2342`: `if !has_term[seg_idx] { continue; }` skips only the segments the
  term directory says do not carry the term; every remaining candidate is still `read_chunk`ed whole (`:2354`).

`read_chunk` is a whole-object read: `ChunkStore::read_chunk_into` (`src/lib.rs:2568`) `fs::read`s the entire chunk
file and re-hashes it. So a term in 7,165 segments costs 7,165 whole-segment reads — the deployed 33.4 s / 7.04 GB
for `cyclone`. **A term's full posting list cannot be read without touching every segment that contains it**, and
the reason is not the format's internals but that the run has no address of its own.

## 2. Does LXS3 store what BM25 needs?

Yes — all four inputs are stored, nothing has to be invented:

| BM25 input | where it is | file:line |
|---|---|---|
| per-doc term frequency | the per-term tf block, parallel to the posting block | `src/lex_bm25.rs:266`, written at `:527` |
| doc length `|d|` | the per-segment doc-length block (one entry per doc id) | `src/lex_bm25.rs:325` `doc_lengths`, `:293` `doc_len_pairs` |
| document frequency | the length of the term's posting list | `src/lex_bm25.rs:260` `doc_freq` |
| corpus size `N`, `avgdl` | per-segment `n_docs` / `total_tokens` in the 80-byte header, summed over segments | `src/lex_bm25.rs` header decode + `Bm25CorpusStats::observe` |

Nothing is missing. What is missing is only that these live in 6,244 segments per shard rather than in one place.
Corpus `df` is the sum of per-segment posting-list lengths (the term directory already does exactly that, and the
item-269 fix `07dd4d7` exists because an insert instead of an accumulate silently overwrote it).

## 3. What a contiguous per-term posting list costs to build and to read

Measured on the build box (10.0.63.10, 8 cores) with the repo's own deterministic corpus generator and the repo's
own search engine (`examples/lake_search_bench`), **cold corpus data** (`POSIX_FADV_DONTNEED` before every measured
phase, the same semantics the item-269 curve used). Nothing was measured on the workstation.

### Build (offline pass, one shard at a time)

| corpus | segments/shard | distinct terms/shard | postings/shard | pack bytes/shard | directory bytes/shard | build, 8 shards |
|---|---|---|---|---|---|---|
| 250,000 docs | 30 | 55,255 | 11,311,972 | 47,194,484 | 1,772,256 | **24.09 s** |
| 500,000 docs | 59 | 86,518 | 22,636,816 | 94,366,306 | 2,776,768 | **52.06 s** |

Per-unit costs are stable across the two sizes, which is what makes the extrapolation meaningful:

* **4.17 bytes per posting** (47,194,484 / 11,311,972 = 4.172; 94,366,306 / 22,636,816 = 4.169) — the run codec is
  delta-varint `(doc_id delta, tf, doc_len)`, no document text.
* **32.1 bytes per term** of directory (1,772,256 / 55,255 = 32.07; 2,776,768 / 86,518 = 32.09) — a 12-byte BLAKE3
  key plus `n`, pack-chunk ordinal, offset, length and a CRC32 of the run.
* For comparison, the same pass for the term directory took 3.96 s @250k and 11.93 s @500k.

### Read (per query afterwards)

500,000 documents, cold corpus data, `k=10`, one term:

| query | scan | addressed (term directory) | **posting pack** | pack scoring | metadata for the 10 hits |
|---|---|---|---|---|---|
| cyclone (in every segment, df 7,576) | 5,608 ms / 944 seg reads / 1.19 GB | 6,105 ms / 472 reads / 596 MB | **113 ms / 0 segment reads / 137 KB** | **7.7 ms** | 105.6 ms |
| climate (df 41,667) | 5,523 ms / 944 / 1.19 GB | 3,397 ms / 472 / 596 MB | **148 ms / 0 / 277 KB** | 52.6 ms | 95.6 ms |
| koala (rare, fixed df 21) | 3,177 ms / 490 / 619 MB | 227 ms / 18 / 22.9 MB | **118 ms / 0 / 109 KB** | 6.7 ms | 111.6 ms |
| zzzznotaword (absent) | 4,066 ms / 472 / 596 MB | 15 ms / 0 / 0 | **10 ms / 0 / 103 KB** | 9.0 ms | 0 ms |

Parity was asserted in the same run: `pack hits == scan hits for every query` — identical hits, identical scores,
identical order (`phase: pack-parity`).

### Extrapolation to the deployed corpus — **EXTRAPOLATION, NOT MEASURED**

Inputs taken from the deployed lake as reported: 6,077,343 docs, 6,244 segments per shard, 8 shards, 59-67M distinct
terms per shard, 14.67 GB of Lex segments.

* **Directory bytes**: 32.1 B/term × 59-67M terms = **1.89-2.15 GB per shard, 15.2-17.2 GB total**. This is the
  dominant new cost and it follows the vocabulary, which is ~700× the synthetic corpus's.
* **Pack bytes**: postings per shard on the deployed lake were NOT measured. Anchored two ways: at 4.17 B/posting,
  and against the deployed Lex bytes (1.83 GB/shard, of which roughly 0.7-0.8 GB is per-term text plus the four
  bit-packed directory columns for 59-67M terms, leaving ~1.0-1.1 GB for postings + tf + doc lengths; at ~2.5-3.5
  B/posting bit-packed that is ~290-440M postings/shard). **1.2-1.8 GB per shard, 9.7-14.7 GB total.**
* **Total added disk: ~25-32 GB on top of the existing 14.67 GB index.** That is a real cost and it is stated here
  rather than discovered in production. Two cheap reductions are available and NOT taken in this change: dropping
  `n` from the entry (derivable by decoding the run to its end) saves 4 B/term, and inlining short runs into the
  bucket chunk would remove both the entry's address fields and one read for the hapax tail that dominates a real
  vocabulary. Both change the on-disk format, so they belong in their own change.
* **Build time**: the pass reads every segment once (14.67 GB at the 105-110 MB/s anchor the item-269 report
  measured → ~2.5-4 min), writes ~25-32 GB of new chunks (~4-6 min at ~100 MB/s) and groups/sorts the postings
  (0.29 µs/posting measured at 500k → ~1.5-2.5 min/shard at 290-440M postings). **Order 10-25 minutes for the whole
  lake**, with the caveat that the per-partition grouping has not been run at a 60M-term vocabulary. **Corrected by the
  independent review (measured, not assumed):** the spill is 28 bytes per posting per shard (du-watcher peak 2.29 GB vs
  1.70 GB final at 500k), so at the 290-440M postings/shard estimate that is **8-12 GB of transient spill per shard**, not
  the ~1-2 GB this report first said. Peak RSS is one segment plus one partition only in phase A; phase B and the commit
  hold every run and every bucket entry, which the review measured at 1.10 GB RSS at 500k and extrapolated to ~9-12 GiB
  per build process at the deployed vocabulary (256 KiB x bucket count of BufWriters, ~64 B x 59-67M terms, plus the pack
  chunks at commit). **Measured afterwards at the DEPLOYED bucket count (16,384) on the box's 500k corpus, one shard per
  process: peak RSS 0.58-0.59 GiB** (59 segments, 86.5k terms, 22.6M postings, 94 MB pack per shard). The 256 KiB ×
  16,384 writer buffers are address-space reservation, not resident: with sparse buckets the same build peaked at 0.07
  GiB, so only the pages a bucket actually writes are resident. Scaling the measured vocabulary and pack components to
  60M terms gives **~5-6 GiB per shard (EXTRAPOLATION)**, which fits the 8 GB guest with little headroom - the build is
  already one shard at a time. **A separate hard precondition: the build keeps one file descriptor per bucket open, so
  `ulimit -n` must exceed bucket_count + segments. The box's default 1024 made it FAIL (EMFILE, `build` returned None);
  at 65,536 it ran.** Raise the limit (systemd `LimitNOFILE`) before the deployed run.
* **Read**: per query per shard the pack path reads one top chunk (the segment table: 6,244 × ~92 B ≈ 0.57 MB), one
  bucket chunk (60M / 16,384 buckets ≈ 3,662 entries × 32 B ≈ 117 KB) and the term's run (4.17 B × corpus df).
  For eight shards that is **~5.5 MB of fixed directory plus the run — against 7.04 GB today, roughly 1,000× less**,
  and at the measured cold read rate that is tens of milliseconds. **The posting side of a single-term query
  becomes a ~10-80 ms operation; it is not yet "milliseconds" end to end because of the metadata phase below.**

## What was built (the smallest change that answers from a contiguous list)

* `src/posting_pack.rs` (new) — one contiguous run per (shard, term): delta-varint `(doc_id, tf, doc_len)`,
  doc ids ascending; a top chunk (head, segment table, `N`, `total_tokens`, bucket + pack chunk addresses), bucket
  chunks (`key12 | n | chunk | offset | len | crc32`) and ~32 MiB pack chunks. A run never straddles a chunk, so a
  term's whole posting list is ONE byte range. The build spills to partition files; peak RAM is one segment plus one
  partition in phase A only - phase B and the commit hold every run and bucket entry (~9-12 GiB extrapolated at the
  deployed vocabulary, see above), so it is not bounded by one partition.
* `src/lib.rs` — `IndexKind::PostPack` (`p`) and `ChunkStore::read_chunk_range` / `Lorelake::read_chunk_range`: a
  `pread` at an offset. A range cannot be re-hashed against the chunk's content hash, so the directory carries a
  CRC32 of the run and the reader verifies that instead. **Corrected by the review:** an old binary DOES skip an unknown
  `p` TOC tag (`decode_toc`, `src/lib.rs:6215`), but because the version hash covers the TOC it then recomputes a
  different hash and refuses the lake with `manifest hash mismatch` (`src/corpus_ingest.rs:1466`). A `p` chunk therefore
  does break a reader that predates it, and rollback is NOT a binary swap alone (see the operator procedure).
* `src/corpus_ingest.rs` — `post_pack_ref`, `build_shard_posting_pack`, `commit_shard_posting_pack`,
  `posting_pack_health`, and `pack_search` (`:1990`): an UNFILTERED query resolves through the packs when EVERY
  shard ref has a pack bound to the head being walked and its segment table matches that walk; otherwise it falls
  back, with the reason on `SearchMemoryStats::pack_fallback_reason` (never silent). Scoring is the same
  `bm25::idf` / `bm25_term_score` / corpus `avgdl` / union fold the segment path uses, so scores are bit-identical.
* `src/lex_bm25.rs` — `LexBm25Segment::doc_len_pairs` (`:293`), now the single construction both the searcher and
  the pack build use for `(doc_id, |d|)`, so the two cannot disagree about a document's length.
* `src/bin/iotadb-corpus-ingest.rs` — `--build-postpack [--tmp-dir]`, the offline pass in the shape of
  `--build-termdir`. Verified on the box against a sealed 500k lake: 8 per-shard lines, then a seal that wrote 1
  new chunk and skipped 4,128 identical ones (the pass is idempotent).
* `iotadb-server` — `/lake/search` reports `search_path: "posting-pack"`, `pack_*` counters and
  `scoring_micros` / `metadata_micros`; `/lake/stats` reports `posting_pack` health per shard.

Tests: `cargo test --lib -p iotadb` on the box at the review-disposition head — **1,363 passed, 1 failed**
(`fips::tests::the_banner_...`, red on the base commit too), 6 ignored. New tests: run round-trip and damage refusal,
directory round-trip and damage refusal, case-folded keys, one contiguous run holding both segments' postings,
pack-vs-scan exact parity over five queries (single-term, two-term, rare, absent, DUPLICATE term — the last one fails
with the pack scoring a duplicate once and the scan twice, measured 2.000000x), stale pack not used, partial pack not
used, filtered query does not use the pack, a hash-consistent UNSORTED pack bucket falls back instead of narrowing,
a bucket refuses unsorted or duplicate keys, a bucket-supplied count cannot reserve past the run, and a pack version
is not readable by a pre-pack reader (the rollback fact). `cargo metadata --locked` passes on this head.

## What this does NOT fix — the next bottleneck, measured

At 500k, of the pack query's 113 ms for `cyclone`, **7.7 ms is the posting side and 105.6 ms is reconstructing the
ten hits' metadata rows** (105 metadata chunk reads, ~7 MB). That phase is shared by every path — scan, addressed
and pack all pay it (`src/corpus_ingest.rs` metadata reconstruction walks the metadata chunks of every version
whose Lex zone covers a wanted id). Addressing it is the next change if the bar is single-digit milliseconds
end to end; this change removes the posting fan-out, which was the 33-second part.

A metadata-FILTERED query (`domain`/`tld`/`host`/`path_prefix`) still resolves through the term directory: the pack
carries no metadata. That path is unchanged and still segment-bound.

## Operator procedure (NOT run — read-only rules forbid touching the deployed lake)

1. Install the new binary as `iotadb-server-<sha>` and `ln -sfn` the `iotadb-server` symlink; keep the old target
   name for rollback. Set `LimitNOFILE`/`ulimit -n` above bucket_count + segments (16,384 buckets => at least ~17k;
   65,536 is safe) - the default 1,024 fails the build with EMFILE. Check the guest's RAM against the ~5-6 GiB
   extrapolated per-shard peak above (one shard at a time; 8 GB fits with little headroom).
2. `systemctl stop lorelake`; back up BOTH `refs` AND `manifests` (`cp -a refs refs.pre-postpack-<stamp>`,
   `cp -a manifests manifests.pre-postpack-<stamp>`). The manifests snapshot is what makes rollback real.
3. `iotadb-corpus-ingest --build-postpack --out-dir /var/lib/lorelake/lake --shard-prefix crawl_shard
   --tmp-dir /var/lib/lorelake/lake/.postpack-tmp` (niced) — writes only new chunks, one `lexpost:` ref per shard, and
   the refs file. **Needs ~25-32 GB of free disk and, transiently, 8-12 GB of spill per shard.**
4. Start the server; the lake watcher reloads on the new refs. Verify `/lake/stats` → `posting_pack` shows
   `shards 8, with_pack 8, bound_to_current_head 8`, then a single-term `/lake/search` →
   `search_path: "posting-pack"`, `pack_fallback_reason: null`.
5. Rollback: stop, restore BOTH `refs` and `manifests` from the snapshots, `ln -sfn` the old binary target, start.
   Restoring `refs` alone is insufficient: a pre-pack binary refuses the lake while the manifests file still carries
   the `p` version lines (`manifest hash mismatch`, regression test
   `a_pack_version_is_not_readable_by_a_pre_pack_reader`). The `p` chunks are then unreferenced garbage.
   **The cost, stated plainly: a pre-pack reader recomputes a different version hash, so the pack and pre-pack
   versions are NOT interchangeable at runtime. 'Roll back the pack' is a lake restart plus a refs/manifests restore
   plus a binary downgrade - not a flag flip - and queries are down for the length of that sequence.**

## Housekeeping

* Builds and measurements ran only on 10.0.63.10 through `box-run`; the box corpora (`.box/lake250k`,
  `.box/lake500k`) and the shared target directory were deleted afterwards.
* The deployed lake at 10.7.46.27 was not touched: no restart, no write, no filtered query.
