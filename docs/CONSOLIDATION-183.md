# CONSOLIDATION-183: one posting / BM25 / vector / graph implementation

Orca item 183. Base: `origin/main` c6474f5 (checked 2026-12-05). Rule: `src/lib.rs` header ("five faces of ONE
`wirefold::Table` ... never a sixth engine") and README ("each file exists once"). Every wire is an adapter over the same
store. Everything below was read from source at c6474f5 unless it says otherwise; nothing was run against the lake host or any
live service.

## 1. Inventory

Format key. **LXS3** = `src/lex_bm25.rs` (magic `LXS3`, version 3): term directory + bit-packed posting/tf blocks +
doc-length block. The production lake is LXS3 (`corpus_ingest.rs` `flush_batch` writes it with `Bm25Index::build`), and
`tests/fixtures/legacy_persisted/lex_segment.bin` is LXS3 too (header bytes `4c 58 53 33 03 00 00 00`, read by
`tests/legacy_persisted.rs:135`). **LXS2** = `LexSegment` (`src/lib.rs:651`), membership only, no frequencies.

### Terms, postings, scores

| Place | What it is | Duplicates | Callers | On-disk |
|---|---|---|---|---|
| `bm25/src/lib.rs` (crate `iotadb-bm25`) | the Okapi formula only: `idf`, `tf_norm`, `term`, `Params` | nothing (it is the one formula) | `lex_bm25.rs:751,941`, `query_plan/exec.rs:185`, `query_plan/list.rs:44`, `query_plan/tests.rs:103`, `memory/mod.rs:1269`, `memory/doctree.rs:1565`, `codeindex` (Cargo dep) | none |
| `src/lex_bm25.rs:346` `Bm25Index` (writer), `:127` `LexBm25Segment` (reader), `:564` `Bm25Searcher`, `:587` `Bm25CorpusStats`, `:963` `lex_bm25_tokenize`, `:1002` `parity_tokenize` | the term index, posting lists, tf, doc lengths, BM25 top-k, multi-segment union | nothing at this level | `posting_durable.rs:36`, `corpus_ingest.rs:27,1666-1690`, `query_plan/{exec,list,parse}.rs`, `codeindex/src/lib.rs:49,664,686,723`, examples `bm25_parity_lex`, `lexbench`, `lanes_bench`, `retrieval_arms`; server via `lake_api.rs` -> `search_sharded_lake*` | **LXS3, deployed (the lake host lake) and fixture-pinned** |
| `src/posting_durable.rs:162` `PostingStore` | journal (`posting.log`) + per-table cached LXS3 segment; `bm25` `:377`, `bm25_planned` `:331` | none: it already builds `Bm25Index` and searches through `Bm25Searcher` | `http.rs:53,75,332`, `iotadb-server/src/main.rs:261`, `tests/posting_restart.rs` | journal frames (`iotadb-log`), no index on disk |
| `src/lib.rs:479` `PostingIndex` + `:423` `TrieNode` + `:468` `tokenize` | in-RAM inverted index and prefix trie, **Unicode** tokenizer that keeps 1-char tokens | LXS3 term directory and `find`/`prefix_range` (`lex_bm25.rs:296,312`) | `http.rs:486,505` (`/:table/search`, `/search_prefix`, rebuilt per request), `meili.rs:367` (rebuilt per query), `Db` cache `lib.rs:8884`, `trace_sink.rs:178`, examples `retrieval_arms`, `competitive_h2h` (bench-h2h tree) | none for the RAM use; LXS2 bytes for `trace_sink` |
| `src/lib.rs:651` `LexSegment` (LXS2) | membership reader for `PostingIndex::segment_bytes` | LXS3 | `trace_sink.rs:221,273`, `codeindex/src/lib.rs:864` (zone only), `tree_http.rs:645`, `tests/trace_sink_restart.rs` | **LXS2, written by `trace_sink`** |
| `src/meili.rs:52` `MeiliIndex` + `:346` `search` | RAM `Vec` of raw JSON docs, per-query `PostingIndex::build`, per-term AND, no score | `PostingStore` (docs + cached segment), `http.rs` search | `http.rs` nests it under `/meili`; no durable state | none (RAM only) |
| `src/query_plan/{mod,exec,list,parse,score}.rs` | planner over a `Bm25Searcher`: `+term -term "phrase"`, MaxScore, fixed-point score cell | calls the one formula and the one searcher; `score.rs` is the merge algebra, not a scorer | `posting_durable.rs:331`, `iotadb-server/src/plan_api.rs` | none |
| `src/memory/mod.rs:1255-1275` `lexical_score` over `Table<String, Vec<usize>>` | per-record token postings for the memory face | gathers tf/df/len only; formula is `bm25::term` | `memory::*` retrieval | journal |
| `src/memory/doctree.rs:1565`, `memory/landscape_tree.rs:497` `LexIndex`, `memory/landscape.rs:169`, `memory/spanscore.rs` | doc-tree and landscape lexical arms | formula via `bm25::term`; postings maps are tree-local (heading/card level, not documents) | memory faces, `bin/landscape_mcp.rs` | tree cache, no posting format |
| `examples/bm25_parity_lex.rs`, `examples/bm25_parity_mf.rs` | parity drivers | none: both call `Bm25Index`/`Bm25Searcher` (no private scorer; checked by grep for `ln(`, `idf`, `k1`) | manual | none |

### Vectors

| Place | What it is | Callers |
|---|---|---|
| `src/lsh.rs:87` `LshIndex` | multi-table LSH ANN, exact below a brute-force threshold; the vector face's index | `vector.rs:109,1456,1560`, `Db` cache `lib.rs:8902` |
| `src/vector.rs:1452` `VectorCollection`, `:729` `QuantIndex` | the vector face (collections, quantised segments `VQS2`, RRF `:276`) | `iotadb-server` vector routes, `tests/legacy_persisted.rs` (`vec_plain.bin`, `quant_segment.bin`, `vec_quant.bin`) |
| `src/lib.rs:999` `KdTree` | exact k-d tree, superseded by `LshIndex` (its own doc says so, `lib.rs:995`) | `http.rs:616,637` (`/nearest` routes, rebuilt per request), lib tests `:2947-2988` |
| `src/mrl.rs:172` `MrlIndex` | Matryoshka coarse-to-fine over the vector face | `retrieval_arms`, `competitive_h2h`, memory pipeline |

### Graph vectors

`src/graph_vec.rs` (477 lines): **not in the module tree.** `src/lib.rs` has no `mod graph_vec`, no file, example, test or
Cargo target refers to it, and the only mention is a doc line (`docs/DESIGN-NOTES.md:67,105`). It has never compiled in this
crate (it came in with the rename, c9cb2e2). It duplicates nothing that runs; it is a dead copy.

### Chosen survivors

* **Posting / BM25: LXS3 (`lex_bm25`) over `Bm25Index`/`Bm25Searcher`, formula in `iotadb-bm25`.** It is the deployed
  format, it is fixture-pinned, the durable store (`PostingStore`) and the lake already use it, and it carries the
  frequencies and lengths the others lack. `iotadb-bm25` stays because it is already the single formula and is a
  dependency of `codeindex`; folding it into `lex_bm25.rs` would not delete a copy, only move one.
* **Vector: `LshIndex` through `VectorCollection`.** Already the face's index; `KdTree` is the superseded copy.
* **Graph vector: none to keep.** `graph_vec.rs` is deleted; the graph face is the ontology `RelGraph` plus `code_edges`.
* **Store: `PostingStore` (journal) for tables, `Lorelake` for the lake.** Wires hold no index.

### Why the membership wires are not re-pointed blindly

`PostingIndex` and LXS3 do **not** tokenise alike. `tokenize` (`lib.rs:468`) splits on `char::is_alphanumeric`, keeps
1-character tokens and folds with `to_lowercase` (Unicode); `lex_bm25_tokenize` (`lex_bm25.rs:963`) keeps ASCII
alphanumerics only and drops tokens of one byte. Pointing `/:table/search` or `/meili/.../search` at LXS3 would change
answers for non-ASCII and 1-character queries. That is a behaviour change, not a deletion, so it is a decision for the
owner, recorded in section 4, not something this PR does silently.

## 2. The slow path (read from `iotadb-server/src/lake_api.rs` and `src/corpus_ingest.rs`)

`handle_search` (`lake_api.rs:202`) calls `search_sharded_lake[_filtered]` inside `spawn_blocking` after fanning out to
peers (each peer bounded by `timeout`, default 2.5 s). The local call is `search_sharded_lake_filtered_measured`
(`corpus_ingest.rs:1602`). Where the term index is and is not used:

1. **Used:** inside one opened LXS3 segment, `Bm25CorpusStats::observe` (`lex_bm25.rs:593`) and the search both locate a
   term by binary search (`LexBm25Segment::find`). That is the term index, and it is cheap once the segment is open.
2. **Not used: segment selection.** `:1610-1655` walks *every* ref whose name starts with the prefix and *every* version
   of each ref's parent chain, collecting every LXS3 TOC entry. There is no term-level or zone-level pruning, so the
   number of segments opened is the number of segment batches in the lake (5,373 manifest segments on the lake host).
3. **Not used: second read.** Pass 1 (`:1667`) opens every segment to sum `N`, tokens and `df`; pass 2 (`:1675`) reads
   every segment again and builds a `Bm25Searcher` for it, **even when pass 1 saw that none of the query terms is in
   that segment.** Each segment is therefore read twice from disk or S3.
4. **Not used: per-segment searcher build.** `search_segment_filtered` (`lex_bm25.rs:608`) calls
   `Bm25Searcher::with_parity`, whose `seg_doc_lens` (`:630-650`) decodes **every posting list of every term** and puts
   every doc id in a `HashSet` just to pair doc ids with the doc-length column. That is O(all postings in the segment)
   per segment per query, regardless of how many query terms match. This is the term index being bypassed for a scan.
5. **Chunk scan: metadata resolution.** After top-k, `:1706` iterates `shard_versions` (every version of every matching
   ref) and reads **every `chunk_hashes` entry of every version**, splitting lines, until it has rows for the k wanted
   ids; it never stops early and never uses which version the hit came from. With 6.54M metadata chunk files this is the
   O(corpus) chunk open the question describes. A hit is already known to come from one segment of one version.
6. **Chunk scan: filtered path.** With a metadata predicate, `:1681` reads all `chunk_hashes` of the segment's version
   **once per segment**. After compaction (`compact_manifests`, `:1515`) a version holds every segment of its ref and all
   their chunks, so the cost is segments x chunks per query.

Items 3-6 are the fix, in the surviving implementation, without a new index or format (section 3).
Items 2 and 6's per-version pruning use the zone map already stored in every TOC entry (`IndexSegment.zone`).

## 3. Merge, per face (state of this PR)

Legend: **DONE** = in this PR; **DECISION** = a deletion that changes answers, recorded for the owner, not done.

| Face | Survivor | Deleted | Unique behaviour ported | Formats that stay readable |
|---|---|---|---|---|
| posting / BM25 | LXS3 `lex_bm25` + `iotadb-bm25` formula | nothing yet (see DECISION below) | slow-path fixes below, in `Bm25Searcher::with_parity` and `search_sharded_lake_filtered_measured` | LXS3 read path byte-for-byte unchanged; `legacy_persisted` `lex_segment.bin` (LXS3 v3); the lake host lake (LXS3, manifests, chunks) unchanged |
| graph vector | none (ontology `RelGraph` + `ontology::code_edges`) | `src/graph_vec.rs` (not in the module tree, no caller; DONE) | opt-in code graph at commit time from `code-edges-codeindex` b6d7b7d (`WalkConfig::code_edges`, `codeindex/src/lib.rs`, test `commit_repo_fills_the_code_graph_only_when_asked`) | none involved |
| vector | `LshIndex` via `VectorCollection` | `KdTree` (`lib.rs:999`, `http.rs:616,637`): DECISION | none | `vec_plain.bin`, `quant_segment.bin`, `vec_quant.bin` unchanged |
| row, column, edge | unchanged (not touched in this PR) | none | none | unchanged |

DECISIONS (each is a deletion that changes answers, so it needs the owner, and each needs a build to verify):
1. `/:table/search`, `/search_prefix`, `/meili/.../search` use `PostingIndex` (Unicode, keeps 1-char tokens). Moving them
   to the cached LXS3 segment of `PostingStore` deletes the per-request index build and `PostingIndex`'s wire use, but
   changes tokenisation (section 1). The meili store would also have to take a stable u64 id for `_id` strings.
2. `/:table/nearest`, `/k_nearest` use exact `KdTree`; `LshIndex` is exact only below 256 points.
3. (Superseded by section 6.) `PostingIndex` was deleted. `LexSegment` (the LXS2 reader, no writer) remains because `trace_sink` nodes and `tree_http` trees already committed carry LXS2, and the fixture `lex_segment_v2.bin` pins it.

### Slow-path fixes in this PR (items 3-6 of section 2)

* `Bm25Searcher::with_parity` (`lex_bm25.rs`): when a segment's ids are exactly `min..=max`
  (`max-min+1 == n_docs`, true for every ingester segment) the id of the i-th length is `min+i`; the posting walk is skipped.
  Other segments take the old walk. No format change.
* `search_sharded_lake_filtered_measured` (`corpus_ingest.rs`): pass 1 records which segments carry any query term; pass 2
  does not re-read the others (was: read twice, searcher built for every segment). The metadata filter is computed once per
  version, not once per segment. Metadata resolution visits only versions whose Lex zone covers a hit id and stops when
  every hit has its row (was: every chunk of every version of every ref).
* Regression tests: `lex_bm25::tests::dense_id_fast_path_scores_equal_the_walk` (dense vs sparse ids, tie order, empty
  index); `corpus_ingest` test `test_sharded_ingest_and_bm25_search` now asserts `segment_reads == segments + segments with a
  query term` and bounds `metadata_chunk_reads`.

## 4. The other worktrees (read-only diffs against origin/main c6474f5)

| Tree | HEAD | What it carries that main lacks | Disposition |
|---|---|---|---|
| `b1-iotadb-78` | 27ec786 | nothing: its two commits (`codeface_spans`, column hardening) are identical to main's files (`git diff origin/main 27ec786 -- <those files>` is empty). Its own `lex_bm25.rs` is the old copy, behind by 39 commits | nothing to port; stale copy can be dropped by its owner |
| `bench-h2h-four-peers` | 8673b62 | uncommitted only: `examples/competitive_h2h.rs` (calls `Bm25Index`, `Bm25Searcher`, `PostingIndex`, `LshIndex`; no private scorer), python contract checks under `bench/competitive/` | not ported: a harness, not an implementation; python is excluded by owner rule R23. Needs a rebase if DECISION 1 lands |
| `code-edges-codeindex` | b6d7b7d | `WalkConfig::code_edges` + test; `tree.rs`/`tree_http.rs`/`mrl.rs`/`retrieval_arms` are already in main | PORTED (this PR); branch owner can drop `codeindex` hunks |
| `deploy-iotadb-pr122` | c3cfe64 | nothing (an ancestor of main) | none |
| `deploy-iotadb-pr123` | c6474f5 | nothing (main) | none |
| `hubert-build`, `hubert-fix` | cfe152a, c77a1a0 | nothing (ancestors, only untracked box scripts) | none |
| `iotadb-300k-metrics` | 1972c98 + uncommitted | uncommitted WIP: parallel chunk staging in `seal_to_dir` and `FsOps::stage_chunks` (`durable_fs.rs`, `lib.rs`), WARC `skip_bytes` via `fill_buf`, header match without allocation, `flate2` `zlib-rs`, an `observability.rs` metrics module, `serve_connection` re-export | NOT ported: ingest/seal/metrics, no posting, vector or graph logic; it overlaps `c3cfe64` (#122: sealing and metrics) on the same files, and it is a live lane's uncommitted work. Owner of that lane should rebase onto main and drop what #122 covers |
| `iotadb-corpus-explorer-ontology` (PR #123) | e7f9b4f | nothing: its files are identical to main (`git diff origin/main e7f9b4f -- <its files>` is empty) | none |

## 5. Non-native dependencies on a face or wire (recorded only; compression is item 184)

Read from `Cargo.toml` and a grep of every `.rs` file at c6474f5. Nothing here is changed by item 183.

| Dependency | Where used | Face / wire | Note |
|---|---|---|---|
| `zstd = "0.13"` (C library `zstd-sys`) | **declared in `Cargo.toml:60`; no `zstd` identifier appears in any `.rs` file in the workspace** | none | an unused C dependency; removing it is a one-line change that belongs to item 184 with the rest of the compression work |
| `flate2` (feature `zlib-rs`, Rust zlib, not the C zlib) | `corpus_ingest.rs:801` and `bin/iotadb-corpus-ingest.rs:226` (`MultiGzDecoder` on `.warc.wet.gz`), `bin/iotadb-corpus-ingest.rs:638` and `corpus_ingest.rs:2053` (`GzEncoder`, tests and the ingest tool's output) | ingest of the lake, not a query face | the `.warc.wet.gz` boundary named in item 184 |
| `aws-lc-rs` (C, optional, feature `fips`) | TLS provider when `fips` is on | wire TLS | optional, off by default |
| `rustls` with the `ring` provider (C and asm inside `ring`) | `iotadb-server`, `cluster`, `src/` TLS | wires (http, resp, pg) | default TLS path |
| `reqwest` (optional, features `citations`, `vlm`) | citation gate and VLM critic clients | memory/review, not a face | off by default |
| `serde_json` | `iotadb-server/src/main.rs`, `lake_api.rs`, HTTP bodies; `corpus_ingest`'s TSV is hand-rolled | wires | AGENTS.md already records this; the kvlog path uses the in-house codec |
| `servelet-*`, `transport`, `wirefold`, `apeiron`, `bm25` | the HTTP stack, the one Table, the one formula | wires and every face | native basis |

The face implementations chosen in section 1 are all on the native basis: `lex_bm25` writes its columns with
`wirefold::codec::bitpack_i64` and `PostingIndex`/`LshIndex`/memory postings sit on `wirefold::Table`; none of them pulls a
third-party index or codec.

## 6. After the owner's decisions (supersedes the DECISIONS list in section 3)

Decided by the owner (relayed 2026-12-05): one index, LXS3; delete `KdTree` for `LshIndex`; delete `PostingIndex` and the
LXS2 writer; keep an LXS2 reader only where a persisted fixture or deployed data needs it.

| Face | Survivor | Deleted in this PR | Persisted/deployed formats still readable |
|---|---|---|---|
| posting | LXS3 (`LexBm25Segment::member_ids`/`prefix_ids`, `Bm25Index`); `PostingStore::member`/`member_prefix` for `/:table/search` and `/search_prefix`; `meili` search on an LXS3 segment; `Db::search*` on a cached LXS3 segment (`DbPosting`); `trace_sink` and `codeindex::commit_repo_indexed` write LXS3 | `PostingIndex`, `TrieNode`, `tokenize`, the LXS2 writer (`PostingIndex::segment_bytes`, `from_segment`, `segment_input`, `lex_pack_columns`, `LexSegment::input`), the per-request index builds in `http.rs` and `meili.rs`, the `retrieval_arms` private keyword index | LXS3 untouched; LXS2 **reader** (`LexSegment::open/search/search_prefix`) kept because `trace_sink` nodes and `tree_http` trees already committed carry LXS2 and because of the new fixture `tests/fixtures/legacy_persisted/lex_segment_v2.bin` (178 bytes, written by the removed writer before deletion) |
| vector | `LshIndex` | `KdTree`, `LEAF_BRUTE_FORCE`, the k-d tests (ported to `LshIndex`), `http.rs` `/nearest` and `/k_nearest` now build an `LshIndex` | `vec_plain.bin`, `quant_segment.bin`, `vec_quant.bin` untouched |
| graph vector | none | `graph_vec.rs` | none |

### Exact behavioural differences from `PostingIndex` (tokenizer is now `lex_bm25_tokenize`)

| Input | Before (`PostingIndex`/LXS2 tokenizer: `char::is_alphanumeric`, Unicode `to_lowercase`) | After (LXS3 tokenizer: ASCII alphanumerics, ASCII lowercase, drop tokens of 1 byte) |
|---|---|---|
| query or text `a` | indexed and found | not indexed; empty result |
| `naïve` | one token `naïve` | split at the non-ASCII byte: `na`, `ve` (found as `na`, not as `naïve`) |
| `北京` | one token | no tokens; not found |
| `Quick`, `fox`, prefix `qu` | found | found, same ids (tested) |
| result order | postings insertion order / unspecified for prefix | ascending id |
| `/meili/.../search` | per-term AND over `PostingIndex`; per-query rebuild | same AND over an LXS3 segment; still a per-query rebuild (the meili store is RAM-only and holds string ids) |
| tree search (`tree_http`) and trace-node queries | LXS2 | LXS3 for new commits; old LXS2 commits still read (dual reader), with the query tokenised by the LXS3 tokenizer, so a Unicode or 1-character term no longer matches an old node |

The deployed production lake is unaffected: its segments are LXS3 and were built with `lex_bm25_tokenize`, which is now the only tokenizer.
Test: `lib.rs::the_lxs2_fixture_still_reads_and_lxs3_differs_only_on_unicode_and_one_char_tokens`.

### The production lake host (read-only, 2026-12-05, via the container console, no write, no restart, no key file read)

* `lorelake.service` runs `/usr/local/bin/iotadb-server 8080 6379 5432` with `IOTADB_DATA_DIR=the service's data directory`,
  `IOTADB_LAKE_DIR=the service's lake directory`, `IOTADB_ENABLE_S3=1`, `IOTADB_LAKE_WATCH_SECS=30`, `IOTADB_PEER_TIMEOUT_MS=5000`,
  `IOTADB_NODE_ROLE=all`, bound to the node address with the kleis tenant `webfold`. Lake dir: `chunks`, `manifests`
  (5,373 lines), `refs` (8), `notes`, `ontology-manifest`; data dir: `events`, `posting.log`, `rows.log`.
* `lorelake-metrics-exporter.service` runs `/usr/bin/python3 /usr/local/lib/lorelake-metrics-exporter.py` (247 lines, port 9811):
  it re-derives manifest, ref and chunk counts by reading `lake/manifests` and `lake/refs` itself, reads systemd and journal
  state, and probes `GET :8080/search?q=water`. That is a second reader of the lake format living outside the repository, in
  Python. Main already carries authenticated `/metrics` (#122, `iotadb-server/src/operations.rs`), so the exporter is the
  duplicate; retiring it is a deployment change (no write was made here) and belongs with the deploy lane.

### Not done in this PR (stated plainly)

* `memoryfold/`-named code, `src/memory/*` index internals and the column and edge faces were inventoried (section 1) and not
  changed: their postings are tree-local or `Table`-based and call the one formula; none duplicates the posting segment.
* `bench/crates/iotadb-telemetry-wire` keeps its own `Table<String, Vec<u64>>` postings (a harness for Quickwit's API in a
  separate workspace); only its unused `PostingIndex` import was removed.
* fmt and clippy were not run (judge by parity with main: none of the touched lines was formatted by hand differently).

## 7. Executed vs not (build box, `box-run`, dev profile, debug=0, incremental=0, head = this branch; 2026-12-05)

EXECUTED, all on the box, own mirror and target deleted afterwards (box free 6,800 MB at the end):
* `cargo test -p iotadb --lib`: 1310 passed, 1 failed, 6 ignored. The one failure, `fips::tests::the_banner_separates_module_identity_runtime_and_process_boundary` (`src/fips.rs:1442`), is in a file this PR does not touch (`git diff origin/main -- src/fips.rs` is empty); it was NOT re-run at base, so "pre-existing" is inferred, not measured.
  Includes the new tests: `lex_bm25::tests::dense_id_fast_path_scores_equal_the_walk`, `the_lxs2_fixture_still_reads_and_lxs3_differs_only_on_unicode_and_one_char_tokens`, `lsh_recall_above_the_brute_force_threshold_is_pinned` (recall@1 = 200/200 on 600 points, 4 dimensions), the tightened `test_sharded_ingest_and_bm25_search`, plus `lex_bm25::tests::*` (BM25 parity, determinism, negative controls, LXS2 still opens) and the lake compaction tests.
* `cargo test -p iotadb-codeindex`: 14 passed, including `commit_repo_fills_the_code_graph_only_when_asked`.
* `cargo test -p iotadb-server` (all targets): all passed, including `posting_restart` (SIGKILL restart plus the RAM-only control that loses the documents), `lake_restart`, `corpus_ontology`, `face_auth_*`.
* `cargo test -p iotadb --test legacy_persisted --test trace_sink_restart --test codeface --test codeface_http --test ontology_manifest --test store_zero_tail --test no_bedrock`: `legacy_persisted` 5 passed (the LXS3 `lex_segment.bin` fixture still opens and has the same postings), `trace_sink_restart` 9, `codeface` 12, `codeface_http` 6, `ontology_manifest` 13, `store_zero_tail` 3, `no_bedrock` 1.
  These ran with `autobins = false` applied to the box mirror's `Cargo.toml` only, because an integration test otherwise builds the ~90 bench binaries (about 31 GB, AGENTS.md); no test below uses `CARGO_BIN_EXE`. The repository's `Cargo.toml` is unchanged.
* `cargo build -p iotadb --example retrieval_arms --example bm25_parity_lex --example bm25_parity_mf`: built. The parity examples were built, not run (they need a corpus directory).
* `Cargo.lock` unchanged (`git diff origin/main -- Cargo.lock` empty).

FAILED, same cause before this PR: `tests/no_unframed_append_writers.rs` (2 of 4 fail) reports `OpenOptions` at `src/memory/git_history.rs:708`, a file this PR does not touch; not re-run at base.

NOT EXECUTED: the Nix/crane gate derivations at head and base (the box runs `cargo` directly here, headroom did not allow a second target for base); fmt and clippy; the base-side runs of any test above; the `bench/` workspace (its one edit is removing an unused import); the BM25 parity examples against a corpus; any run against the lake host or a live lake. The slow-path fixes are verified for correctness (results equal, read counts asserted) and not timed: no 5,373-segment lake was built, so no latency number is claimed.

## 8. Second pass: memory, column, edge, bench, lake-host exporter

**Metrics (lake-host exporter, source only; nothing deployed, restarted or written on the lake host).**
`iotadb-server/src/operations.rs` `Metrics::snapshot` now also computes, at load and reload and never on a scrape, what the
Python exporter (`/usr/local/lib/lorelake-metrics-exporter.py`, read-only inspection) re-derived by parsing `lake/refs` and
`lake/manifests`: `iotadb_lake_refs_bytes`, `iotadb_lake_manifests_bytes`, `iotadb_lake_indexed_docs` (zone rows of every
distinct Lex segment reachable from a ref: the exporter's `indexed_docs`), and `iotadb_binary_info{sha256}` (the server's own
binary; `iotadb::sha256_file`). Test: `operations::tests::snapshot_reports_indexed_docs_and_file_sizes_like_the_retired_exporter`.
Lines of the exporter and where they went:

| Exporter metric | Disposition |
|---|---|
| `refs_bytes`, `manifests_bytes`, `refs_lines`, `manifests_lines`, `indexed_docs` | server `/metrics` (`lake_refs_bytes`, `lake_manifests_bytes`, `lake_manifest_lines`, `lake_refs_count`, `lake_indexed_docs`) |
| `binary_info` (sha256 of iotadb-server) | server `iotadb_binary_info`; the exporter also hashed `iotadb-corpus-ingest` and a Python ingest script, which are other processes |
| `service_up`, `service_restarts`, `service_pid`, `service_rss_bytes` | not an iotaDB concern (systemd state); `iotadb_process_resident_memory_bytes` covers RSS; restarts and up belong to the node's systemd collector |
| `disk_free_bytes`, `disk_used_bytes`, `lake_disk_bytes` | not moved: a filesystem gauge (node collector), and `du` over 6.5M chunk files is exactly the IO a scrape must not do |
| `search_unauth_status` / `search_healthy` (probe expecting 401) | not moved: a server cannot probe its own auth boundary from inside it; keep it as an external check |
| `completed_*`, journal-derived `*_window`, `wets_per_hour`, `stage_seconds`, `tier1-au-ingest` | the Python ingest service's own state, not iotaDB |

Retiring the unit (`lorelake-metrics-exporter.service`) is a deployment step for the deploy lane once a build with this change runs on the lake host.

**Memory (`src/memory/*`, `landscape_tree`, `codegraph_index`, `doctree`, `codeface_http`): inventoried, nothing deleted at that time; `codegraph_index` (a second repo walker/chunker/ranker whose only caller was a codeindex test) was removed later in item 151, PR #44.** The
repository has no `memoryfold/` directory (merged in 2026-11-19). Findings:
* Formula: one (`iotadb-bm25`): `memory/mod.rs:1269`, `doctree.rs:1565`; `codegraph_index.rs:111` called `store.retrieve(Methodology::Bm25, ..)` (module since removed).
* Not duplicates of the BM25 index but distinct, separately measured scorers: `landscape_tree.rs:588` (`ln((n+1)/(df+1))` floored at 0.20, over repo cards, with stopwords and a 4-character stem key), `spanscore.rs:60` (`ln((1+N)/(1+df))` over the memory store's postings), `memory/mod.rs` hashed 64-slot embedding and Jaccard. Five tokenizers exist (`memory/mod.rs:1332` Unicode alphanumerics with ASCII lowercase; `room.rs:318` Unicode, 1-character kept; `landscape_tree.rs:248` ASCII with stopwords; `spanscore.rs:201`; `claims_published.rs:160`) and none equals `lex_bm25_tokenize`.
  Merging any of them changes what the memory pipeline retrieves. Owner rule R24 requires a labelled held-out set with a baseline before such a change, and none was built here, so no tokenizer or idf was merged. This is a stated boundary, not an oversight.
* `codeface_http::search_text` is already a thin adapter: it validates the ref and forwards one line to an external `folder-search` socket; the engine behind it is outside this repository (a second search engine in another repo, listed for the owner).
* `tree_http` search reads the version's own LXS3 segment (this PR); `codeindex` builds LXS3.

**Column / fold face: one implementation, nothing to delete.** `fold_group` and `group_sum` (`src/lib.rs:248,259`) are the only
group-by folds; `Db::group_sum` and the http `/fold` routes (`http.rs:71`) call them.

**Edge face.** Stores: `DurableRel` (`rel_store.rs`, what the server's `/rel/*` uses, `main.rs:36,302`), `RelGraph` (`lib.rs`, in-memory
twin kept as the WASM surface, with `rel_store`'s `agrees_with_relgraph_on_generated_graphs` pinning that they answer alike),
`Relationships` (ontology, with validity windows) and `Lorelake.edges` (`code_edges`). Deleted: the caller-less
`reachable(&[(u64,u64)], ..)` quadratic walk in `lib.rs` (its only user was its own test, now `edge_reachability` on `RelGraph::reachable_at_depth`).
Not merged: `RelGraph` into `DurableRel` (the WASM build needs the RAM form, `lib.rs` wasm_bindgen), and `Relationships` (different tuple model with
validity windows, used by `ontology::*`); merging stores would change the ontology's persisted shape.

**Bench `iotadb-telemetry-wire`: not changed beyond the earlier unused import.** Its `Table<String, Vec<u64>>` postings are the native
hashtrinity `Table` used as the posting face (not a third-party index), and its pinned Quickwit queries need exact `field=value`
compound tokens, which the LXS3 tokenizer cannot represent without a tokenizer or format change. It builds in the separate `bench/` workspace.

Executed for this pass (box, `-p iotadb --lib` and `-p iotadb-server --lib`, build of `iotadb-server`): `iotadb --lib` 1310 passed / 1 failed (same `fips` test as before), `iotadb-server --lib` 37 passed including the new metrics test, `cargo build -p iotadb-server` finished.

Base measurement (origin/main c6474f5, same box, own worktree and target, removed afterwards): `fips::tests::the_banner_separates_module_identity_runtime_and_process_boundary` FAILS at base, and `tests/no_unframed_append_writers.rs` fails 2 of 4 at base. Both failures are therefore pre-existing, not introduced by this PR (this supersedes "not re-run at base" in section 7 for these two).

## 9. Third pass (owner: whole faces, measure instead of citing)

### Edge face: one relation store (`rel_store::DurableRel`)
`RelGraph` is deleted. Facts read from source: the crate declares no `wasm-bindgen` dependency (`Cargo.toml`: `wasm = []` is an empty
feature), so `RelGraph`'s `#[cfg_attr(feature = "wasm", wasm_bindgen)]` surface was never compiled here, and its `to_text` blob had no other
reader in the tree. The server already runs on `DurableRel` (`iotadb-server/src/main.rs:36,302`). The exact differences, and what was done:

| `RelGraph` behaviour | `DurableRel` | Disposition |
|---|---|---|
| `relate`/`unrelate` return `()`, accept any string; a subject containing a space is split on read | returns `io::Result<bool>`, validates parts, keeps such a subject intact | `DurableRel` wins (the old behaviour was a bug its own doc named) |
| `check` FIFO userset walk | same walk (`rel_store.rs` `check`) | no port needed; the old differential test is replaced by `answers_keep_the_userset_laws_on_generated_graphs` (600 random writes and removals, >5,000 law checks) |
| `reachable_at_depth(ns, start, relation, depth)` | absent | PORTED to `DurableRel::reachable_at_depth` (`rel_store.rs`), tests `reachable_at_depth_returns_the_exact_level_frontier` (chain, depth 0 and past the end, self-loop parent case) |
| `to_text` / `from_text` | absent | retired with `RelGraph` (wasm-only blob; format and its two byte-pinning tests deleted) |
| RAM-only | `DurableRel::ephemeral()` (named RAM-only at the call site, as AGENTS.md requires) | same |
`Relationships` (`ontology/relationships.rs`) stays: it is not a copy but a different model (tuples with validity windows, `valid_from`/`valid_to`,
`Expand`/`LookupSubjects`) that the ontology reasons over.

### Bench `iotadb-telemetry-wire`: now on the one posting path
Its private `Table<String, Vec<u64>>` postings are gone. Exact `field=value` keys needed a way into the index that the running-text tokenizer
cannot give, so the ONE index gained an exact-token mode: `Bm25Index::build_exact` (`lex_bm25.rs`) takes each document's tokens verbatim
(lowercased), builds the same LXS3 segment, and is read by the same `LexBm25Segment::member_ids`. Test: `lex_bm25::tests::exact_mode_indexes_compound_keys_verbatim`.
`bench/` is a separate workspace; it was not built here (see the executed list).

### Column face: three group-by loops on one primitive (correcting section 8)
Section 8 called `fold_group`/`group_sum` the only group-by. Reading `sql_query_rows` and `execute_query` shows three accumulation loops, all on
`Table::insert_with` (the native fold): `fold_group` (`lib.rs:248`, `group_sum` `:259`; callers `http.rs:316`, `shuffle.rs:89,111`,
`ontology/store/mod.rs:554`, `Db::group_sum` `lib.rs:8079`), the analytical SQL path `sql_query_rows` (`lib.rs:1255-1300`, string rows) and the typed SQL path
`execute_query` (`lib.rs:8437-8470`, `SqlValue` keys on two tables). The SQL executors differ in row model (string `SqlTable` vs typed `Db`), not in the
fold. They were not merged in this pass.

## 10. Memory face: one tokenizer and one idf, measured (R24)

**What was merged.** `memory::tokenize` (Unicode alphanumerics, ASCII lowercase, drop 1-byte tokens) is deleted; every caller (`memory/mod.rs`,
`qa.rs`, `spanscore.rs`, `pyramid.rs`, `doctree.rs`) now calls `lex_bm25_tokenize`. The `spanscore` idf (`ln((1+N)/(1+df))`) is now `bm25::idf`.
Correction to section 8: `spanscore` never had its own tokenizer (it called `memory::tokenize`) and `claims_published::normalise` is a phrase matcher
for scale terms, not a retrieval tokenizer. The independent retrieval tokenizers were therefore `memory::tokenize`, `room.rs::tokens` and
`landscape_tree::lex_tokens`.

**The labelled held-out set (none existed in the tree; `memorybench` needs an external LongMemEval file).** Built by `examples/memory_tokenizer_eval.rs`
from the repository's own Markdown (`docs/`, `README.md`, `AGENTS.md`, 22 files exported at `origin/main` c6474f5 with `git archive`, so both builds read identical
bytes). Source = one file; held-out = files whose FNV-1a name hash is 0 mod 3 (6 files, 64 cases), train = the other 16 files (155 cases); nothing is tuned on either.
A positive case is a section: the question is its heading, the gold record is its body with the heading removed, evidence is that record. Negatives are every other
section of the file plus all sections of the next five files (about 64 records per case). Baseline on the same data: a random ranking (recall@k = k / records).
Limits stated: English technical prose, 64 held-out cases, so small differences are not resolvable, and non-ASCII text is not exercised.

**Results** (release build on the container, same corpus directory, before = cca2245 with the old tokenizer and idf, after = this branch; `memory::evaluate` and
`spanscore::evaluate` with fit on the first 70 % of the cases):

| split | metric | random baseline | before | after tokenizer (B) | after tokenizer + idf (C) |
|---|---|---|---|---|---|
| held-out (64) | evidence recall@1 | 0.0157 | 0.3438 | 0.3438 | 0.3438 |
| held-out | evidence recall@5 | 0.0783 | 0.5625 | 0.5625 | 0.5625 |
| held-out | evidence recall@10 | 0.1565 | 0.6250 | 0.6250 | 0.6250 |
| held-out | MRR@5 / @10 | n/a | 0.4307 / 0.4391 | 0.4307 / 0.4391 | 0.4307 / 0.4391 |
| train (155) | evidence recall@1 / @5 / @10 | 0.016 / 0.081 / 0.162 | 0.2839 / 0.4581 / 0.5871 | identical | not run |
| spanscore (219, 70/30) | train / held-out supported, held-out F1 | n/a | 0.5752 / 0.6364 / 0.0684 | 0.5752 / 0.6364 / 0.0684 | 0.5752 / 0.6364 / 0.0684 |

Quality is unchanged to four decimals on every metric. Cost: median query time per case (k=5, held-out) was 1,014 us before, 1,221 us after B and 1,060 us after C;
the train split moved the other way (685 us before, 643 us after B). One run each, so the cost difference is within run-to-run noise on a shared 4-CPU container;
no cost claim is made beyond "not measurably different". Decision: the single tokenizer and the single idf survive.

**Not merged, with the reason (measured or structural).**
* `room.rs::tokens` feeds the keyword mask stored with every persisted row. A row written under the Unicode tokenizer has mask bits for words (`naïve`) that the ASCII
  tokenizer would split, so a query hashed under the new tokenizer could find a clear bit and wrongly prune an old row. That is a persisted-data change and needs a
  migration, not a swap.
* `landscape_tree::lex_tokens` and its idf score repository cards with stopwords and a 4-character stem key; its tests are negative controls for exactly those. There is
  no labelled repository-routing set in the tree and the section set above is not one, so no measurement exists for it; it is left as the one remaining separate scorer.

### Executed vs not for sections 9 and 10

EXECUTED: the held-out evaluation (section 10) ran on the container (release, `examples/memory_tokenizer_eval.rs`) before, after the tokenizer merge and after the idf merge.
NOT EXECUTED at this head: `cargo test` for the pass-3 changes (`RelGraph` deletion and the `DurableRel` tests, `Bm25Index::build_exact` and its test, the memory tokenizer swap across `qa`, `pyramid`,
`doctree` and `spanscore` unit tests, the telemetry-wire bench workspace). The earlier head build on the container compiled `iotadb` and ran the evaluation, so the library built with the tokenizer and idf
merge; the `RelGraph` removal, `build_exact` and the bench edit were committed after the last full test run and have not been compiled. one build host became unreachable and a lock rule (one heavy build at a time)
was imposed, so the test run waits for it.

## 12. Executed at PR head 579b435 (build box, debug profile, own mirror and targets deleted afterwards)

| Run | Result |
|---|---|
| `cargo test -p iotadb --lib` | 1310 passed, 1 failed, 6 ignored. Failing: `fips::tests::the_banner_separates_module_identity_runtime_and_process_boundary` (fails at base c6474f5 too). New and changed tests all pass: `lex_bm25::tests::{dense_id_fast_path_scores_equal_the_walk, exact_mode_indexes_compound_keys_verbatim}`, `the_lxs2_fixture_still_reads_and_lxs3_differs_only_on_unicode_and_one_char_tokens`, `lsh_recall_above_the_brute_force_threshold_is_pinned`, `edge_reachability`, `rel_store::tests::*` (incl. `answers_keep_the_userset_laws_on_generated_graphs`, `reachable_at_depth_returns_the_exact_level_frontier`) |
| `cargo test -p iotadb-server` (all targets) | all passed: lib 37 (incl. the metrics test), corpus_ontology 5, event_log_restart 7, face_auth_e2e 5, face_auth_lake 7, fips_gate 8, lake_restart 1, no_bedrock 1, posting_restart 3, rel_restart 3, s3_restart 2 |
| `cargo test -p iotadb --test ...` (`autobins = false` on the box mirror only) | legacy_persisted 5, trace_sink_restart 9, codeface 12, codeface_http 6, ontology_manifest 13, store_zero_tail 3, no_bedrock 1 passed; `no_unframed_append_writers` 2 of 4 failed (`no_unframed_append_writer_exists_outside_the_converted_store`, `mutant_tree_with_a_hand_rolled_append_writer_is_caught`), the same two fail at base |
| `cargo test -p iotadb-codeindex` | 14 passed (incl. `commit_repo_fills_the_code_graph_only_when_asked`) |
| held-out evaluation (`memory_tokenizer_eval`) | reproduced: recall@1/5/10 = 0.3438 / 0.5625 / 0.6250, MRR 0.4307 / 0.4391, spanscore held-out supported 0.6364 |
| `bm25_parity_lex` (40 queries, 617 docs, 379 lines) | head and base give the same SHA-256 (31e4e503...a254): LXS3 ranking and score bits unchanged by the dense-id fast path |
| `bm25_parity_mf` (799 lines) | NOT identical, expected from the tokenizer swap: head 6ad39924..., base d22a8b24.... Store lexical lines: 399 of 399 score values differ in their last mantissa bits (about 1e-5 relative) while the id order is identical on every line; tree lines: 173 of 400 score values differ and 2 lines change order (query 22, ranks 6 and 7 swap, a near tie). No quality metric moves (held-out recall above) |
| clippy (`-p iotadb -p iotadb-server -p iotadb-codeindex --all-targets`) | 0 errors at head and at base; warnings in the changed files: base 62, head 66 before the fixes (new: `tree_http` very complex type, and two in the new example); fixed by a type alias with a lifetime and two one-line edits |
| rustfmt on changed files | base and head are both far from clean (2,324 vs 2,347 diff hunks, mostly `src/lib.rs`); the three files that were clean at base (`operations.rs`, `rel_store.rs`) or are new (`memory_tokenizer_eval.rs`) were formatted and are clean; the other files were not reformatted wholesale, to avoid unrelated churn |

Re-verified at 2047598 (box had room again): clippy 0 errors, 63 warnings in the changed files (base 62); `iotadb --lib` 1310 passed, 1 failed (the same fips test); `iotadb-server --lib` 37 passed; held-out recall/spanscore reproduced (0.3438 / 0.5625 / 0.6250, 0.6364); rustfmt clean on the three files. The remaining one extra clippy warning against base is not attributed (the changed-file filter also matches `auth/kleis/src/lib.rs`, untouched by this PR).

## 13. Follow-up (after the merge of #126): stale docs, the `/nearest` cost

* Stale text fixed: `README.md`, `iotadb-server/README.md` and `bench/AGENTS.md` named the deleted `RelGraph` and `PostingIndex`; they now name `rel_store::DurableRel` and the LXS3 reader.
  Limitation 3 in section 3 said `PostingIndex` remains; it does not (`LexSegment`, the LXS2 reader, does).
* `/:table/nearest` and `/k_nearest` used to rebuild an `LshIndex` over every point per request. The index is now built by the first query after a write and cached in the
  table (`http.rs` `VectorTable::index`), dropped by the next write to that table only. Test: `http::tests::the_vector_index_is_reused_until_the_table_is_written`.
  Known cost that remains: the first query after a write is O(corpus).
* Behaviour recorded: `/nearest` is **approximate above 256 points** (`LshIndex` scans exactly below that); the k-d tree it replaced was exact at any size. Recall on 600 random 4-dimensional points was 200/200 queries in the pinned test.
* Resident cost of the cache: a table that has been queried keeps a second copy of its vectors inside the cached `LshIndex` (the index stores its points) for as long as any snapshot that holds it lives; a write publishes a new snapshot and the old index is freed once its last reader finishes.
* Where the rebuild runs: the first query after a write builds the index inline in the request handler, on one tokio worker, so that query pays O(corpus) and blocks that worker for the build. Later queries only read the cached `Arc`.

## 14. Slice 1 (2026-12-09): the dead `matryoshka` module deleted

The plan on item 183 (section 6, slice 1) named `src/matryoshka.rs` as a dead duplicate of the MRL work in
`src/mrl.rs`. A whole-workspace search for the name (`rg -n -i matryoshka`) found no caller in `src/`,
`iotadb-server/`, `examples/`, `benches/`, `tests/` or the Cargo files: the only code references were the
module's own declaration at `src/lib.rs:166` and the module itself. The comments that mention Matryoshka in
`src/geo_embed.rs`, `iotadb-server/src/geo.rs`, `codeindex/README.md` and `examples/mrl_bench.rs` describe the
MRL algorithm and point at `iotadb::mrl`, which remains.

- Deleted: `src/matryoshka.rs` (188 lines: `truncate`, `truncate_query`, `matryoshka_score`,
  `matryoshka_dist2`, `best_dim_recall` and their tests) and `pub mod matryoshka;` at `src/lib.rs:166`
  (1 line). 189 lines removed in code.
- Survivor: `mrl::truncate_and_renormalize` (`src/mrl.rs:378`) with `MrlIndex` (`src/mrl.rs:172`).
- Attribution: the Kusupati et al. MRL entry in `ATTRIBUTION.md` stays; it cites the paper, and the surviving
  `src/mrl.rs` implements that paper's prefix-truncation property. Only the file it points at changed, from
  `src/matryoshka.rs` to `src/mrl.rs`.
- Docs: the vector-face rows in `docs/DESIGN-NOTES.md` (line 59 and the code bullet at line 105) and
  `docs/PRODUCTION-ACCEPTANCE.md:29` now list `src/vector.rs`, `src/lsh.rs` and `src/mrl.rs`. The historical
  gate-failure sentences at `docs/DESIGN-NOTES.md:281` and `docs/NIX.md:89` (a 2026 note about PR #15) were
  left as written; they record a past state and do not name the deleted file.
- Counts: nothing was added; 189 code lines and 4 documentation/attribution lines changed (3 rows rewritten,
  1 attribution path). The base and head test counts are in the slice 1 pull request.

## 15. Slice 2 (2026-12-10): the stale documentation rows

Documents only: no code change, no build. Read at `origin/main` `0a773cb`; every claim below maps to a file or
symbol read at that sha. Slice 2 of the item's plan: **done in this PR** (the document change is the deliverable;
the row closes when the PR merges).

`docs/DESIGN-NOTES.md`, rows changed (before → after):

- Workspace members listed `memoryfold` → the members `Cargo.toml` declares at `0a773cb` (`.`, `iotadb-log`,
  `iotadb-server`, `auth/kleis`, `bm25`, `cluster`, `crates/iotadb-catalog`, `codeindex`, `sim`), with memory as
  the engine's `src/memory/` module.
- `src/posting_durable.rs`, `src/lex_bm25.rs`, `src/meili.rs` as three separate things ("durable document store,
  BM25 scoring, Meilisearch-compatible surface") → one posting face: the durable store plus the one
  `Bm25Index`/`LXS3` ranking, the formula in `iotadb-bm25`, and `meili.rs` as a wire adapter with no index of its own.
- `src/vector.rs`, `src/lsh.rs`, `src/mrl.rs` as three peers → one vector index (`LshIndex`, cached per table
  by `http.rs` and reused until the next write) served through `VectorCollection`/`QuantIndex`, with `mrl.rs` as
  prefix truncation over the same `QuantIndex`; `codebook.rs` and `jev.rs` are no longer listed as vector-face
  code (checkpoint compression and the memory decision layer).
- The `memoryfold/` workspace-member line, map row and §7 paragraph → `src/memory/`; the benchmark binaries are
  `src/bin/*` (87 files).
- `iotadb::RelGraph` as the edge wire (§3.5 and §5) → `iotadb::rel_store::DurableRel` (the in-memory `RelGraph`
  was deleted).
- `memoryfold::trace_ontology::TraceNode` (§4.3 and §8) → `crate::memory::trace_ontology::TraceNode`.
- The `bm25/` row → the one scoring formula with no index of its own, naming the callers (`lex_bm25`,
  `memory`'s doctree).
- The dated `examples/mrl_bench.rs` gate row → its reason corrected (it named `matryoshka`, since deleted, and
  `mrl`, present again); the failure itself is dated and was not re-measured.

`docs/NIX.md`, rows changed:

- The pre-consolidation layout table → a then/now table: one workspace, one flake; `iotadb-core` merged into the
  `iotadb` package; `iotadb-server` a workspace member built by this flake; the workspace is not a
  binary-less library (`src/bin/` holds 87 binaries). The old "one flake per repository" decision is kept as
  the history it was and the current reason is stated next to it.
- "the six git sources of `Cargo.lock`: apeiron, wirefold, aim, relayfold, servelet, transport" → the flake derives
  them from the lock, which at `0a773cb` has 21 git entries over 16 URLs (`relayfold` is not among them).
- The `testSkip` row named two exclusions → the four `flake.nix` declares at `0a773cb`; the recorded run's
  counts stay labelled as the 2026-10-23 result.
- The hashtrinity note → keeps "no crate depends on hashtrinity" with the check that supports it (`Cargo.lock`
  has no `hashtrinity` package at `0a773cb`).
- The `tas-nix` pin → the rev `flake.nix` names at `0a773cb` (`webfold-ai/caretaker?dir=nix`), with the earlier
  unmerged `hosting-runtime` branch recorded as history.
- The `examples/mrl_bench.rs` sentence → dated, with its stale reason corrected.

What remains open after this slice:

- `docs/DESIGN-NOTES.md` §5 and §12 still call the S3, rel-graph and event-log faces RAM-only; `README.md` at
  `0a773cb` says they are durable (`/s3` with `IOTADB_LAKE_DIR`). That is a separate, code-facing claim and was
  not changed here.
- `nix build .#iotadb-sbom` (NIX.md, Commands): the flake at `0a773cb` explicitly names the three server
  packages and `iotadb-<gate>` checks; whether the caretaker pipeline still yields an `iotadb-sbom` package
  needs a `nix eval` (needs-a-build), so the line is left as recorded.
- The `bench-results/` map row and the "measured artifacts in-tree" sentence in DESIGN-NOTES §10: the directory
  is absent at `0a773cb` (deleted in `b95ad04`), which is not a consolidation change.
- This slice changed no code, and `docs/NIX.md` had no bm25-specific row to merge (searched at `0a773cb`).
