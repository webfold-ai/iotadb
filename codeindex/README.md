# `iotadb-codeindex` — a repository as a corpus

The adapter the code-search track was missing: a **tree walk** on one side and iotaDB's own
**LXS3 BM25 segment** on the other. No new index format, no second scorer — the bytes come out of
`Bm25Index::segment_bytes` and go back in through `LexBm25Segment`, the same producer and reader the
lex face uses.

```sh
cargo run -p iotadb-codeindex --bin codeindex -- build <repo> [-o <dir>] [--chunk-lines 120] [--chunk-overlap 20]
cargo run -p iotadb-codeindex --bin codeindex -- search <dir> <query...> [-k 10] [--json]
cargo run -p iotadb-codeindex --bin codeindex -- stats <dir>
cargo run -p iotadb-codeindex --bin codeindex -- bench <dir> <queries-file> [-k 10] [--reps 200]
```

`build` writes `<dir>/{segment.lxs3,manifest.tsv}`; every other command reads only those two files,
so a query costs no walk.

## Measured — iotadb itself, `762d121`

Corpus: 482 files, 7.1 MiB of source, 325 Rust files. Walk + chunk + index, release build:

| | |
|---|---|
| documents (chunks) | **1,961** |
| read | 8.3 MiB (chunk overlap repeats 20 lines) |
| segment (`segment.lxs3`) | **1.1 MiB** — 13% of the source |
| index dir on disk | 1.3 MiB |
| `build` wall time | **839 ms** |
| skipped | 4 binary, 2 too-large (> 2 MiB) |

Query, release build, 9 queries × 50 reps, `k = 10`, searcher opened **once**:

| | |
|---|---|
| p50 | **44 µs** |
| p90 | 72 µs |
| p99 | **141 µs** |
| max | 170 µs |

Against a grep for the same symbol over the same tree (cold, `rg -l`): **10–20 ms**, unranked, and
it returns every match instead of the one definition site. `codeindex search` end to end (process
start + segment open + query + exit) is 10–20 ms — i.e. **the process is the latency, not the
index**; in a server that holds the searcher the query is the 44 µs number.

The measured cost of NOT holding it: with the segment reopened on every call, a debug build spent
**120–230 ms per query**, of which the query was under 1 ms. `CodeIndex::searcher()` exists for that
reason, and `bench` measures the same shape a server would use.

## A repository committed into the lake — one version, tree + index

`commit_repo` (= `commit_repo_indexed`) writes the worktree as ONE version: the listing is the
version's data chunk, and the lexical segment is filed in the **same version's TOC**
(`commit_tree_indexed` → `version.segments(IndexKind::Lex)`). So the index travels with the content,
cannot be stale, and a reader needs no sidecar directory, no cache and no `std` map:

```sh
codeindex lake <repo> [queries-file]
```

Measured on this repository, release, 960 files / 7.7 MiB of source:

| | |
|---|---|
| chunks in the lake | 552 (content-addressed, deduped by hash) |
| lexical segment (TOC) | **484.9 KiB — 6.4% of the source** |
| commit (walk + hash + segment) | **1,202 ms** |
| query, segment read from the store + candidates verified against blobs | **31–44 ms**, p50 36.8 ms |

That last row is the honest cost of verification, not of ranking: 242–325 candidates are checked
against their blobs, one chunk read each. The ranking itself is the engine's; the reads are the
price of proving each hit rather than trusting a candidate set. Storing the per-file text with the
segment (or a zone-filtered read) is the next knob if that number matters.

## In-memory vs. file: a chunk, not a file

The first version indexed one document per FILE. It was wrong, and the number said so: precision@1
against definition sites found by `rg` was **3/8** — a 40 000-token `src/lib.rs` loses the BM25
length normalisation to a 2 000-token test file that merely *mentions* the symbol.

Two changes, both measured on the clean set (8 symbols with exactly one definition site):

| indexing | precision@1 |
|---|---|
| file per document | 3/8 |
| 120-line chunks | 4/8 |
| + definition boost ×8 | 6/8 |
| + definition boost ×16 | 6/8 |
| **+ definition boost ×32** | **7/8** |

The eighth (`IndexInput`) is a ground-truth artifact: `rg -l` listed `src/vector.rs` first, but
`src/lib.rs` also defines `struct IndexInput`, and the hit points at it.

`a_definition_site_outranks_mentions` pins the behaviour, and
`DEFINITION-BOOST.md` records why the number is 32 rather than a guess.

## What this crate is NOT (one engine, one primitive per job)

`iotadb::memory` already holds the repository primitives — `memoryfold` was absorbed as a module in
`de9a0da` ("absorb memoryfold: it is iotadb, so it is a module now"), so they are in this same
crate, not a sibling project:

| job | the primitive | what this crate does with it |
|---|---|---|
| repo → chunks → BM25 ranking | `memory::codegraph_index::WebfoldCodeIndex` | **delegates** — `memory_search()` is the reference the segment is checked against |
| PageIndex tree over a corpus | `memory::doctree` (`DocTree`, `search_trace`, `to_pageindex_json`) | not used yet; it is the arm that replaces the definition boost |
| repo → crate → section tree | `memory::landscape_tree` | not used yet |
| reversible zoom levels | `memory::pyramid` (2…32 terms) | not used yet |
| Matryoshka vector index | `iotadb::mrl::MrlIndex` | not used yet — needs a text→vector lift the engine does not have |
| one BM25 formula | `iotadb-bm25` | both faces score through it |

So: `codeindex` adds exactly **two** faces to that set — the durable `LXS3` segment (a query
without the sources) and the canonical path tree (`iotadb::tree`) — plus the routes in
`iotadb::tree_http`. It does not add a third chunker or a second ranker, and
`the_two_faces_answer_the_same_question` pins that the segment and `memory::codegraph_index`
locate the same file for the same query.

## What is deliberately not here

* **`git` awareness.** The walk reads the worktree; it does not read objects, refs or history. A
  caller that already has blobs (`Lorelake::checkout`, an S3 listing) uses `CodeIndex::from_texts`.
* **A parser.** `definition_identifiers` is a line-shape signal for ranking, not a parse. A false
  positive costs one extra term; a wrong tree costs a wrong answer.
* **Positions / phrases.** The LXS3 segment has no positions, so `SearchMode` is intersection or
  union and a phrase query is two terms. That is the format's boundary, not this crate's choice.
* **A store.** The segment is bytes; writing them somewhere durable is the caller's job
  (`ChunkStore::put_chunk`, a TOC entry with `IndexKind::Lex`), and this crate does not grow a
  second one.
