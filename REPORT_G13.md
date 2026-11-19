# REPORT — G13: `trace_sink` ported and ungated; writers audit

**Branch:** `yokoszn/g13-trace-sink` (from `origin/main` @ `7e32250`)
**Operately task:** `g13-iotadb-trace-sink-not-GJKl3WppAWOfDkxyVxzOFj` (not marked Done)

## Answer first

1. **`trace_sink` compiles and passes by default; the `trace-sink` cargo feature is gone.** There was
   **no missing upstream capability**. The stale shapes were never hashtrinity's: `IndexInput` is
   iotadb's own (`src/lib.rs:3358`, `{ kind: IndexKind, bytes, zone }`) and `RowKey` is iotadb's own
   (`src/ontology/store/mod.rs:152`, `(String, String)`). The only hashtrinity surface the sink needs
   is `codec::syntax` (`Term` derive, `render_surface`, `parse_surface`), which already builds at the
   pinned rev `2c36b99`. The old code also used `serde_json`, which this port drops.
2. **There is no remaining file-backed append/replay writer in `src/` to convert.** `DurableStore`
   (`src/workflow/store.rs`) is the only one, and it is already on `iotadb-log`. The brief says
   `REPORT_G3.md` lists unconverted writers; I did not find that list. What I checked: `REPORT_G3.md`
   at `9423c3d` and at `8db87b5` (PR #7's version), the PR #7 body (`gh pr view 7`),
   `iotadb-log/ADAPTER.md`, `git grep -i kvlog 8db87b5` (every `kvlog` mention outside `iotadb-log/src`
   before the store was converted: only `workflow/store.rs` and `workflow/api.rs`, and `api.rs` only
   goes through `DurableStore`), and a grep of the current `src/` (table below). So there are zero
   conversions, no per-writer open/append table, and nothing to hold a torn-tail control. A tripwire
   test now fails if one appears.
3. **Counts: baseline 520 passed / 0 failed / 9 ignored → 544 passed / 0 failed / 10 ignored.**

## 1. trace_sink

### Design decisions (all in the module doc, tested)

| decision | why |
|---|---|
| one ref per node: `tracenode:<len(session)>:<session>:<id>` | A ref has one head. `commit_indexed` chains the current head as a parent and parents feed `Version::content_hash`, so re-committing the *same* node under a shared `trace:<session>` ref gives a *different* hash and "resolve node X" becomes a chain walk. Per-node refs make commit idempotent and keep an updated node's history. The `<len>` prefix stops `a:b`+`c` aliasing `a`+`b:c` (tested). |
| nothing in `rows` | `seal_to_dir` seals chunks/manifests/refs/notes only and `load_from_dir` returns `rows`/`edges`/`posting`/`counts`/`log` **empty**. The old `rows.put`/`rows.get` design cannot pass restart-survives. Resolve/list go ref → manifest → `read_chunk_into`, which is the sealed part. |
| kind/actor/status/confidence → one `Lex` segment | `IndexKind` is only `Lex`/`Vec`/`Time`; the old `{name,id}` string indexes have no equivalent. A `PostingIndex<u64>` over four pseudo-documents (doc id = field) means "which field holds this token" is the posting list, so `tracenode_ids_where(session, field, value)` cannot match through the wrong field. |
| `temporal_range` → `Time` segment | Zone map = the range, so `tracenode_ids_in_window` prunes from the TOC alone. The zone is `u64` (`PartitionStats`), so a negative end is `TraceSinkError::NegativeTime`, not a cast. |
| `Term` derive + JSON surface, no `serde_json` | Same wire contract as `memoryfold::citation`. The `(i64,i64)` tuple, `Option`s, nested `Vec<struct>` and awkward text (quotes, `\n`, `\t`, unicode, numeric-looking strings) round-trip (test). |

### Quality — restart-survives with a real control (`tests/trace_sink_restart.rs`)

One checker, `check_restart_survives`, seals a lake, drops it, reloads with `load_from_dir` (chunk
bytes read back from files), and asserts: every session lists exactly the committed ids; every node
resolves equal; every `(field, value)` typed query equals an independent filter over the fixture
(plus cross-field misses); every time window equals the overlap filter. The same checker runs on the
real sink and on mutants. Each mutant test also asserts **which** property caught it.

| run | result | caught by |
|---|---|---|
| real sink | Ok | — |
| mutant: index commit dropped (`commit_indexed(.., &[])`) | Err | `[index kind=…]` |
| mutant: `Time` segment dropped | Err | `[time …]` |
| mutant: `Lex` built with kind/actor swapped | Err | `[index kind=…]` |
| mutant: original design (single `trace:<session>` ref + `rows`) | Err | `[list]` |
| mutant: TOC field stripped from the sealed `manifests` file | Err | `[index …]` |
| mutant: `refs` file lost | Err | `[list]` |
| mutant: never sealed | Err | `no lake on disk` |

Plus `survives_two_restarts_with_writes_between`, and 11 in-module tests (round trip, awkward text,
idempotent + deterministic hash, changed node chains onto its head, session isolation, colon aliasing,
typed + window queries, empty id/session, pre-epoch refusal, garbage bytes).

### Speed (SYNTHETIC, release, box, 3 runs, mean (min–max) ms) — `tests/trace_sink_bench.rs` (`#[ignore]`)

The old sink does not compile, so there is no "before" for it. Baseline = same payload committed
with **no index**, and the same queries answered by decoding every node. **Quality column:** for
commit/reload, every node resolves equal to the committed record after the reload; for queries, the
index answer is set-equal to the decode-everything answer (both asserted on every run).

| n | measure | indexed (real) | baseline | quality |
|---:|---|---:|---:|---|
| 1 000 | commit | 10.63 (9.87–12.14) = 94 076 rec/s | no index: 4.90 (4.60–5.24) = 204 049 rec/s | all 1 000 resolve equal after reload |
| 1 000 | reload (`load_from_dir`) | 5.68 (5.64–5.74) | no index: 4.48 (4.44–4.52) | all 1 000 resolve equal |
| 1 000 | 2 typed queries | 12.07 (12.00–12.19) via `Lex` | 24.20 (23.96–24.58) decode-all | set-equal |
| 1 000 | 1 time window | 0.17 (0.16–0.18) via TOC | 12.04 (11.80–12.35) decode-all | set-equal |
| 10 000 | commit | 107.72 (100.73–121.60) = 92 837 rec/s | no index: 47.88 (44.68–54.06) = 208 841 rec/s | all 10 000 resolve equal after reload |
| 10 000 | reload | 174.75 (162.28–188.55) | no index: 149.16 (138.20–154.76) | all 10 000 resolve equal |
| 10 000 | 2 typed queries | 132.74 (130.19–136.45) via `Lex` | 265.07 (258.57–270.06) decode-all | set-equal |
| 10 000 | 1 time window | 4.82 (4.37–5.61) via TOC | 134.45 (132.75–136.45) decode-all | set-equal |

Ratios from the table: the index costs **~2.2× on commit** (2.17× at 1k, 2.25× at 10k; two extra
segments per node) and **~1.2× on reload** (1.27× / 1.17×). It buys **~2.0× on a typed query**
(2.00× / 2.00×; it still reads one segment chunk per node, so it is O(refs)) and
**~71× at n=1 000 and ~28× at n=10 000 on a time window** (TOC only, no index byte read). A
per-session aggregate segment would make typed queries sublinear; that is not done here. The
quality assertions are in the bench and ran on every run of both sizes.

## 2. Writers audit (`grep` of `src/` for `OpenOptions`, `.append(true)`, `File::create`, `fs::write`, `write_all`, `sync_*`, `.kvlog`, replay-on-open)

| file:line | what it is | stays because |
|---|---|---|
| `src/workflow/store.rs` (`DurableStore`) | the only append + replay-on-open log | **already** `iotadb-log` (G3/G14) |
| `src/lib.rs:7028` `write_atomic`, `:7038` `seal_to_dir` | whole-file snapshot of `manifests`/`refs`/`notes` + one file per chunk, tmp+rename | snapshot, not a log: no append, no replay, not `.kvlog` S/D lines |
| `src/s3_loop.rs:1855-1883` `seal_to_dir_local` | same snapshot shape for the S3 loop | snapshot |
| `src/vector.rs:2327` `save_to` | tmp+rename dump of one vector collection | snapshot |
| `src/lib.rs:1108` `seal`, `:1120` `open_seed`, `:8167` `dump`, `:8386` `orm_seal`, `:8399` `orm_open_seed` | `.seed` pack/unpack of a table directory | snapshot/archive format |
| `src/ontology/reflect.rs:168,365` | writes a generated JSON reflection | derived artifact |
| `src/sqlite.rs:100` `Db::open` | reads a SQLite file + WAL, read-only | reader |
| `src/workflow/api.rs` `Service` | persists via `DurableStore::append` | already converted |

`tests/no_unframed_append_writers.rs` turns the finding into a guard: a pure `scan` over `(path,
text)` runs on the real tree (Ok), on a tree with an injected `OpenOptions…append(true)` writer
(Err), and on a tree where `store.rs` is renamed so the path-keyed allow-list stops exempting it
(Err).

Findings **not** fixed (out of this task's scope, named so they are not lost):
- `write_atomic` (`lib.rs:7028`), `vector.rs` `save_to` and `s3_loop.rs` `seal_to_dir_local` rename
  without an `fsync` of the file or of its directory (read from the code; not tested).
- `seal_to_dir` does not persist the ontology `rows`/`edges`/`posting`/`counts`/`log` faces; a
  restart drops them. That is why `trace_sink` keeps no state there.
- Kvlog writers named in the brief probably live in other repos (`kleis`, `bedrock`, `biota`); none
  is in this crate.

## Test counts (parent crate `cargo test`, debug, box)

| | passed | failed | ignored |
|---|---:|---:|---:|
| baseline, `origin/main` @ `7e32250` (504 lib + 4 cross-proc + 12 properties) | **520** | 0 | 9 |
| this branch | **544** | 0 | 10 |

Delta: **+24 passed** = 11 `trace_sink` lib tests (now in the default build) + 9
`tests/trace_sink_restart.rs` + 4 `tests/no_unframed_append_writers.rs`; **+1 ignored** = the bench.
No existing test changed. `rustfmt` clean on the touched files; `cargo clippy --lib --tests` reports
nothing in them (the crate has pre-existing warnings elsewhere).

## COULD NOT TEST

- Power-loss durability of `seal_to_dir` (no fault injection on the box); the restart tests reload
  from real files in a fresh `load_from_dir`, which is a process-restart equivalent, not a power cut.
- No cross-process test for `trace_sink` (single-process reload only).
- `syndesi harness verify` was not run (it would invoke local cargo; the rules forbid that). V3
  (`cargo test`) was run in full through `box-run`. V1/V2 were run only on the touched files
  (`rustfmt` and `cargo clippy --lib --tests`, filtered to them); a whole-repo
  `cargo fmt --check` / `clippy -D warnings` was not run and the crate has pre-existing warnings.
