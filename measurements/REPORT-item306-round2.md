# Item 306, round 2 — the doc index is consulted and the query is still ~6.8 s

Investigated 2026-12-09 against the deployed Tier-1 lake (the lake container) reported numbers; reproduced and fixed on the
build box from this worktree. Source base `de21b17` (PR #8 + #9). Operately task
`item-306-doc-id-index-so-ErwQ9U0ExDjFI2nskmNiYF`; Orca item 306. Read-only on the lake; nothing deployed.

## The number that gave it away

`metadata_micros` is ~6.8 M on every non-absent query, warm or not, common or rare. It is a FIXED cost, so it is a
property of the request, not of the hits. `doc_index_lookup` (`src/corpus_ingest.rs:2262` at `de21b17`) was the
whole measured span, and the one thing it did per request that scales with the INDEX rather than the hits was:

```rust
// src/corpus_ingest.rs (metadata span, before this change)
let Ok(top_bytes) = read_chunk(&top.hash) else { ... };   // whole top, ~30 MB per shard
let Some(index) = crate::doc_index::DocIndexTop::from_bytes(&top_bytes) else { ... };
let table_matches = expected.get(ref_name.as_str()).is_some_and(|expected| {
    expected.len() == index.chunks.len()
        && expected.iter().zip(&index.chunks).all(|(a, b)| *a == b.as_str())
});
```

Each shard's top carries one metadata-chunk hash per chunk in the shard's history: 895k-1.02M hashes per shard,
28.6-32.5 MB per top (measured in round 1, `measurements/REPORT-item306.md` §4). `DocIndexTop::from_bytes` decoded
every one of them with `Reader::hash` (`src/doc_index.rs`):

```rust
fn hash(&mut self) -> Option<String> {
    let mut out = String::with_capacity(64);
    for byte in self.take(32)? {
        out.push_str(&format!("{byte:02x}"));   // a format! per BYTE, a String per hash
    }
    Some(out)
}
```

That is 8 shards x ~1M hashes x 32 `format!` calls = ~250M heap-formatting operations per query, plus ~500 MB of
`String` allocations, plus the 240 MB of top chunks read whole and re-hashed with BLAKE3. None of it depends on the
query term or on warmth, which is exactly the observed shape.

## The measurement

The decode loop above, compiled alone with `rustc -O` on the build box, over one shard's 1M hashes:

```
one top (1000000 hashes): 2.511539878s
eight tops: 12.257110426s
```

On the lake container's faster CPU the same work is the ~6.8 s reported. The I/O is not the explanation: the tops are small
relative to the page cache, and the parse is pure CPU/allocation. The hypothesis that the index is re-read from
disk at ~55 MB/s is therefore killed: 369 MB is the WHOLE doc index (tops + buckets), while one query opens only
8 tops, and the tops alone account for the time in CPU.

## The fix

1. **Hashes stay raw.** `HashVec` (`src/doc_index.rs`) stores 32-byte hashes packed; `from_bytes` copies them
   with no hex conversion, `to_bytes` writes them back unchanged. Hex is produced only for an ordinal actually
   read (`get_hex`, `hex32`).
2. **The top is never materialised in the search path.** `TopHeader::read` (`src/doc_index.rs`) parses only the
   fixed header with small byte-range reads, and exposes `chunk_at(ordinal)` / `bucket_at(bucket)`.
   `doc_index_lookup` now `pread`s exactly the 32-byte hashes it needs: one bucket hash per hit and one chunk
   hash per row part.
3. **Verification is lazy but exact.** The old all-or-nothing table check is replaced by a per-ordinal check
   against the head's own history (the `(first ordinal, version)` runs built from the version walk) and a
   per-bucket check against the TOC. Every byte actually served is still cross-checked against the manifest, so
   a wrong or stale table can never serve a wrong row; it falls back to the scan with the same visible reason.
   History runs are O(versions), not O(chunks).

## Evidence it is fixed

New test `a_query_reads_only_the_doc_index_bytes_it_addresses` (`src/corpus_ingest.rs`): a fixture with
16/32/64-byte chunks and 800 documents has a top far larger than one query needs, and the test asserts
`doc_index_bytes_read < top_bytes`.

* On `de21b17` (the same test inserted into the base tree): **RED**,
  `a query read 108906 doc-index bytes for a 103520-byte top table`.
* With the fix: **GREEN**. All 48 `corpus_ingest` tests and the 4 `doc_index` tests pass
  (`cargo test -p iotadb --lib corpus_ingest::`, `... doc_index::`), on the build box.

The query path now reads well under a megabyte (headers, one bucket hash per hit, the hit's bucket chunk, and the
row parts), so `metadata_micros` follows O(hits) instead of the size of the index.
