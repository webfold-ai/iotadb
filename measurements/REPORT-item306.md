# Item 306 — the deployed doc-index is built, current and not used

Investigated 2026-12-09 against the deployed Tier-1 lake in the lake container on a fleet host, read-only:
`/lake/stats`, `/lake/search`, and the lake's own `refs` / `manifests` / chunk files parsed in place. Source
revision: `e2e3927` (PR #8 + #7 merged). Operately task
`item-306-doc-id-index-so-ErwQ9U0ExDjFI2nskmNiYF`; Orca item 306.

## 1. What the deployed server reports

`POST /lake/search {"query":"cyclone","limit":10}` on the tier-1 host's lake endpoint (`http://<host>:8080`):

```
search_path                posting-pack
doc_index                  False
doc_index_fallback_reason  doc-index-no-entry
doc_index_chunk_reads      9
doc_index_range_reads      0
doc_index_bytes_read       247423743
metadata_micros            21119259
```

`/lake/stats` reports `doc_index: {shards: 8, with_index: 8, bound_to_current_head: 8}` and
`total_docs = 6077343`. So the tops are found and accepted; the failure is per hit: `FALLBACK_DOC_NO_ENTRY`
(`src/corpus_ingest.rs:2505`) is returned at `src/corpus_ingest.rs:2388` when a hit's doc id is not in its bucket.
`doc_index_lookup` is all-or-nothing (`src/corpus_ingest.rs:2249`): ONE hit with no entry sends the whole request
to `scan_hit_metadata`. The 9 chunk reads and 247 MB are the 8 top chunks (each ~30 MB, see §4) plus one bucket.

## 2. The index is not stale, partial or mismatched

Parsing the 8 `lexdoc:crawl_shard_N` refs and their version records in the lake's `manifests` file:

| shard | index head == shard head | entries | chunks in top | metadata chunks in history | table matches |
|---|---|---|---|---|---|
| 0 | yes | 498,701 | 993,386 | 993,386 | yes |
| 1 | yes | 448,541 | 895,307 | 895,307 | yes |
| 2 | yes | 463,504 | 981,521 | 981,521 | yes |
| 3 | yes | 484,273 | 959,902 | 959,902 | yes |
| 4 | yes | 479,460 | 1,016,722 | 1,016,722 | yes |
| 5 | yes | 485,227 | 960,694 | 960,694 | yes |
| 6 | yes | 481,284 | 958,893 | 958,893 | yes |
| 7 | yes | 473,992 | 961,848 | 961,848 | yes |

Every bucket hash in every top equals the corresponding TOC segment hash. So `head`, chunk table and bucket
table all agree with the current shard heads: the reasons `doc-index-stale-head`, `doc-index-table-mismatch` and
`doc-index-partial` are all excluded, which is what the server's `doc-index-no-entry` says too.

The entries do not cover the corpus: 3,814,982 entries against 6,077,343 docs. Checking the three hits of the
`cyclone` response in shard 2's buckets: `8590629657` and `8590445968` are present, `8590132993` is absent from
bucket 21 (3,579 entries, neighbours `8590131713, 8590132737, 8590133121, ...`) even though its metadata row
exists.

## 3. Root cause: a fixed two-part address, and the deployed rows span more than two chunks

`src/doc_index.rs:33` (at `e2e3927`):

```rust
pub const MAX_PARTS: usize = 2;
```

A metadata row is contiguous in the shard's metadata stream, but the index stored at most two
`(chunk, offset, len)` parts for it. `RowAccumulator::push` (`src/corpus_ingest.rs` at `e2e3927`, the parts array)
set `overflow` on the third part, and `index_row` (`src/corpus_ingest.rs:2091`) then stored `None` for the id:

```rust
let addressable = !acc.overflow && acc.line.len() <= 8*1024*1024 && acc.n_parts > 0 && ...;
```

Replicating the build's walk over shard 2's 597 history versions, reading every metadata chunk and splitting
rows exactly as the build does (read-only, no writes):

```
in-zone rows                 749,718
in the index                 463,504
missing                      286,214   (38.2%)
missing by parts             3:120588 4:87184 5:47675 6:20979 7:7268 8:1936 ... 19:1
indexed by parts             1:348773 2:114731
missing rows with <7 TSV fields   0
```

Every missing row spans three or more chunks; every indexed row spans one or two; no missing row is
undecodable. The oldest version alone contributes 98,668 missing rows and its rows span 1-19 chunks; the version
holding the absent hit spans 1-9. The cause is the chunk geometry of the older data: the ingest comment at
`src/corpus_ingest.rs:1203` records that "A 256-byte CDC target produced thousands of separately fsynced files
per MB", and rows here average 807 bytes (183-4213), so a row routinely crosses several 64-256-byte chunks.

## 4. Why the PR's 500k run did not need it

`measure_doc_index_500k` (`src/corpus_ingest.rs:5024`) builds its corpus through `ingest_records`, and
`StreamingIngester::new` forces `chunk_size = (16 KiB, 64 KiB, 256 KiB)` (`src/corpus_ingest.rs:1203`). At that
target a ~1 KiB row fits in one or two chunks, so `MAX_PARTS = 2` covered every row and the index answered
completely. It is the same search entry (`search_sharded_lake_measured`, used by `/lake/search`), so the
difference is the corpus's chunk geometry, not the call path. The deployed lake's older chunks were written with
the small target, and the index build reads history, so it met rows the 500k fixture never had.

## 5. The manifests file changed during the build: explained, and unrelated to the fallback

Measured in the lake container after the build:

- `manifests` has **5400 lines, 5400 distinct version keys, 0 duplicate lines, sorted by hash**. That is exactly
  the build log's final `"versions":5400`: it is a sorted key -> `Version` table, not an insertion-order append log.
- The 8 `lexdoc:` version lines are 11,417 bytes each, **91,336 bytes** in total. The observed growth was
  **91,473 bytes**; the remaining 137 bytes are not accounted for by these lines (the comparison copy in the
  report was taken before the posting-pack build, so its exact baseline cannot be reconstructed now).
- Because the table is sorted by hash, inserting 8 keys in the middle shifts every later byte: the old file is
  **not** a byte-exact prefix, and the first difference is wherever the first new key sorts. No existing version's
  content changed - a version's key is its own content hash.

It does not affect how the server locates a hit's record. Refs resolve by hash to a version, and the version line is
looked up by key; the doc index's `top.head` still equals the shard head and its chunk table still matches the
history (§2). The server reported `doc-index-no-entry`, not a stale-head or table-mismatch reason.

## 6. The fix

`DocEntry` is now one span - `(chunk, offset, len)` - and the reader walks to the next chunk ordinal in the table
until `len` bytes are read (`DocEntry::span`, `src/doc_index.rs`; the read loop in `doc_index_lookup`). This has no
part limit: a row may span as many chunks as the stream gives it. The bucket entry is 20 bytes instead of 21-33, so
the bucket chunks get smaller, not larger. `DOC_INDEX_VERSION` is 2; a revision-1 index is refused, `/lake/stats`
reports the shard as not current, and `iotadb-corpus-ingest --build-docindex` rebuilds it. Until the rebuild the
search falls back to the scan exactly as before (correct, slow).

The regression test is `a_row_spanning_more_than_two_chunks_is_still_indexed`
(`src/corpus_ingest.rs`): it ingests the fixture with `chunk_size = (16, 32, 64)`, asserts every metadata row is
addressable (`entries == 3`) and that the search answers through the index. On `e2e3927` it fails at
`left: 0, right: 3` ("every metadata row must be addressable"); with the fix it passes. All 47 `corpus_ingest`
tests and the 10 doc-index tests pass.

## 7. Memory record, corrected

The 500k note ("memory delta 448 KiB", "585 MiB VmHWM") is a small-lake figure and a process high-water mark, not
the build's cost. On the deployed 6M lake (8 shards):

- process RSS during the build: **~4.0 GB** - that is the loaded manifest (5400 versions, 522 MB of TSV on disk
  expanded into `Version` values), not this pass;
- per-shard build delta: **30-43 MB**, dominated by the top chunk: one 32-byte metadata-chunk hash per chunk in
  the shard's history, ~30 MB per top here (measured `top_bytes` 28.6-32.5 MB);
- entries 448k-499k per shard, 128 buckets per shard; 339,214,901 bytes written over 1033 chunks.

`VmHWM` may already have been reached before the build starts, so it must be reported beside, never instead of,
the RSS delta. Do not extrapolate the 500k delta to 6M.
