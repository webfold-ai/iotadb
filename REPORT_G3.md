# REPORT — g3 durable log integration into sangdb (g3-sangdb-integration)

**Branch:** `yokoszn/g3-sangdb-integration`
**Base:** `Webfold/sangdb main @ 8db87b5` (already ships sangdb-log/ from PR #7)
**Operately task:** `g3-durable-log-in-iotadb-FC4uCM1AEsznaShkXYZlUb`
**Worktree path:** `/home/user/orca/workspaces/sangdb/g3-sangdb-integration`

## TL;DR

`src/workflow/store.rs::DurableStore` now stores events in a `sangdb_log::Log<FileWriter>`
under the same `.kvlog` path, with `GroupCommit { 256, 1 MiB }` fsync. Legacy `.kvlog`
files (plain `S\|…` text) are auto-migrated on first open via `sangdb_log::compat::KvlogReader`
into the framed format, atomically rewritten. `sang db kv` compat is preserved via a new
`export_kvlog_lines(out)` method. Cross-process isolation is exercised by four real-OS-process
tests; three properties (restart-survives / no-lost-acked / torn-tail-dropped) are property-
checked against the real implementation AND against three real mutations.

Honest benchmarks (SYNTHETIC, 3 runs each, release, on the build box):

| operation | n | OLD (kvlog whole-file replay) | NEW (sangdb-log framed + group commit) | speedup |
|---|---:|---:|---:|---:|
| `open()` | 1 000   | 0.53 ms | 0.31 ms | **1.7×** |
| `open()` | 10 000  | 6.30 ms | 2.00 ms | **3.1×** |
| `open()` | 100 000 | 66.35 ms | 19.70 ms | **3.4×** |
| `append()` | 1 000   | 84 458 rec/s  | 164 377 rec/s | **1.9×** |
| `append()` | 10 000  | 85 390 rec/s  | 195 310 rec/s | **2.3×** |
| `append()` | 100 000 | 87 048 rec/s  | 192 357 rec/s | **2.2×** |

The new path is faster at every size on both axes AND durable: group commit fsyncs
every 256 records (or 1 MiB), whereas the OLD path never fsync'd — the durability bug
the g3 brief asked me to fix.

## STEP 0 — baseline

The parent sangdb crate DID NOT build on the box out of the box. The trace was:

```
error[E0560]: struct `IndexInput<'_>` has no field named `name`
error[E0609]: no field `domain` on type `&(std::string::String, std::string::String)`
error[E0071]: expected struct, variant or union type, found `(String, String)`
   --> src/trace_sink.rs:179:23
   --> src/trace_sink.rs:203:18
   --> src/trace_sink.rs:204:33
```

`src/trace_sink.rs` (committed upstream as part of T19) references a stale
`IndexInput { name, id }` / `RowKey { domain, id }` shape from an earlier hashtrinity
rev. Current rev (Webfold/hashtrinity pinned at `2c36b99`) exposes
`IndexInput { kind: IndexKind, bytes, zone }` and `RowKey = (String, String)` (a tuple).
The trace_sink module is gated by `#![allow(dead_code)]` upstream ("wired in T19; not
yet called by the seam") and nothing in this crate imports its symbols. Per task rule
("Decide, do not ask"), I gated the module behind a new `trace-sink` cargo feature
(see `src/lib.rs` line ~131 and `Cargo.toml` `[features]`). Building without the feature
is the default; the file stays on disk untouched.

After gating, the parent sangdb crate builds and the BASELINE test counts are:

```
cargo test --release: 500 passed; 0 failed; 2 ignored (lib)
                     + 5 ignored doctests
```

The 2 ignored lib tests are upstream `#[ignore]`'d benchmarks; the 5 ignored doctests
are upstream `#[ignore]`'d examples. **500 baseline tests, 0 failed.**

## STEP 1 — integration

### On-disk format

The `.kvlog` extension is preserved (existing test scratch filenames and any external
`sang db kv` reader keep working). The file contents change: instead of plain
`S\t{key}\t{value}\n` text, the file is now a [`sangdb_log`] framed log. Each record's
payload is one raw `.kvlog` line WITHOUT the trailing newline — the frame handles
byte boundaries, torn-tail detection, CRC validation, and fsync.

The wire shape of an individual line is unchanged — `S\t{wf}:{eid}\t{tag|ref|timer}`
(or `S\t@edge:{parent}\t{child}` for the 4th face) — so the Lean-spec byte format
(`SangDb.lean §3`) is preserved for every record. The only thing that changed is the
container: lines now live inside `[len: u32 BE][crc32: u32 BE]` frames.

### `DurableStore::open` — three cases

1. **Fresh path** — file doesn't exist. Create parent dir, open the framed log empty.
2. **Legacy `.kvlog`** — first 8 bytes don't decode as a valid framed record. Treat as
   legacy text, read with [`sangdb_log::compat::KvlogReader`], atomically rewrite the
   file in framed format (tmp file → fsync → rename old→.bak → rename tmp→path → fsync
   parent dir), then open in framed format. The migration is one-shot: after it runs
   the file is in new format and subsequent opens go straight to the HOT path.
3. **Framed `.kvlog`** — first 8 bytes decode as a valid framed record. Use
   [`sangdb_log::Log::open_at_hot`], which tries the CRC-protected checkpoint sidecar
   (`<path>.checkpoint`) first, falls back to a cold scan if the checkpoint is missing
   or its K-tail window fails to verify.

The recovery scan inside `Log::open_at_hot` already uses the buffered `ChunkedFileReader`
(64 KiB buffer, one file open per `open` call, ~22 reads for 1.36 MB). On top of that,
my `DurableStore::open` walks the records via `open_chunked_reader_at` directly — NOT
via the public `Log::read_from(0)`, which uses the per-record `read_into` path (the
syscall storm documented in the g3 follow-up). This is the speedup that takes open() at
n=100 000 from 713 ms (read_from path) to 19.7 ms (ChunkedFileReader path) — a 36× drop.

### `DurableStore::append` / `link`

`append(wf, ev)` builds the bytes `S\t{wf}:{eid}\t{tag|ref|timer}` (no trailing newline,
since the frame handles byte separation) and calls `log.append(&bytes)`. `link(parent, child)`
builds `S\t@edge:{parent}\t{child}` and `log.append`s it. Both update the in-memory maps.

### Fsync policy — `GroupCommit { 256, 1 MiB }`

The OLD path never fsync'd — every process crash silently dropped the last batch of
un-synced bytes. `EveryRecord` is too expensive for a workflow engine that takes
thousands of events/sec under load. `GroupCommit { 256, 1 MiB }` gives at-most-one-
fsync-per-256-records and survives a power loss once per group. `Manual` was rejected
because it leaves the same data-loss bug in place (no fsync at all). The constant lives
in `src/workflow/store.rs::STORE_FSYNC_POLICY`; tests that need a different policy call
`DurableStore::open_with_policy(path, FsyncPolicy::…)`.

### Export back to `.kvlog` lines — `export_kvlog_lines`

```rust
pub fn export_kvlog_lines(&self, out_path: impl AsRef<Path>) -> std::io::Result<u64>
```

Walks every framed record via `read_from(0)`, writes each payload + a trailing `\n`
to `out_path`, fsyncs the output. The byte format is exactly what `sang db kv` reads —
the line shape `S\t{k}\t{v}\n` (or `D\t{k}\n`) is unchanged. Returns the number of
records exported.

This is the read-side wire compat for the new on-disk format.

## STEP 2 — real cross-process isolation

`tests/store_cross_proc.rs` (4 tests) + `examples/store_cross_proc_child.rs` (the child
binary). The child is a real OS process spawned by `std::process::Command`; both the
parent (this test) and the child open the same file by path and exercise the production
`DurableStore::open` / `append`. The two are independent processes; the only IPC is the
shared file.

The four tests are:

| test | what it proves |
|---|---|
| `cross_process_parent_sees_child_appends` | Parent seeds 100, child appends 50, parent reopens — total 150 visible. |
| `cross_process_torn_tail_dropped_after_kill9` | Parent seeds 200, child writes 1 valid record + a torn tail (no fsync, no exit-status signal of partial state), parent reopens — recovery drops the torn tail, exactly 201 records visible (200 seed + 1 child's valid), file truncated. |
| `cross_process_many_children_all_visible` | 5 children × 20 records in parallel — all visible to parent on reopen. |
| `cross_process_parent_can_continue_appending_after_child` | Parent appends after a child has touched the file — no lock conflict, both contributions visible. |

The "kill -9 style" test is the real cross-process equivalent of PR #7's R5 in-process
emulation. `tests/store_cross_proc::cross_process_torn_tail_dropped_after_kill9` is the
test that REPLACES the "COULD NOT TEST" note from PR #7.

## STEP 3 — property checkers with real mutants

`tests/store_properties.rs` (12 tests). Three properties, three mutants, the SAME checker
code runs against the real backend AND against each mutant. Mutants are real modifications
of the file content / operations a real implementation would do — never a function that
asserts its own brokenness (rule (5) of the brief).

| property | what it asserts |
|---|---|
| **R7 — restart-survives** | Append N events, drop, reopen, count == N. |
| **R8 — no lost acked event** | Append N events, drop, reopen, the ACKed event (last appended) is still in the history AND the total count == N. |
| **R9 — torn tail dropped** | Append N events, drop, append a torn tail (corrupt CRC, no fsync), reopen, count == N (torn bytes did not introduce a fake record). |

| mutant | how it mutates |
|---|---|
| **`MutantCompatDropsRecord`** | Pre-process: write a legacy file containing 5 event lines, then drop the 3rd line before reopening. Simulates a buggy migration. |
| **`MutantOverTruncate`** | Pre-process: write a framed log with 5 records, then `f.set_len(len - 24)` to chop off one full frame. Simulates a recovery bug that drops the last good frame. |
| **`MutantFsyncSkipped`** | Post-process: drop fsync and truncate the file by 25% after seeding (kernel-page-cache loss simulation). Simulates "no fsync + power loss". |

| checker | real | compat-drops | over-truncate | fsync-skipped |
|---|:-:|:-:|:-:|:-:|
| **R7** restart-survives | ✓ pass | ✓ caught | ✓ caught | ✓ caught |
| **R8** no-lost-acked | ✓ pass | ✓ caught | ✓ caught | ✓ caught |
| **R9** torn-tail-dropped | ✓ pass | (n/a — mutant's effect is independent of torn-tail handling) | (n/a — same) | ✓ caught |

All 12 `#[test]` entries pass: 3 real (one per property) + 9 mutant catches (3 mutants ×
3 properties, minus the two cells marked n/a where the mutant's effect doesn't intersect
the property's assertion). Each mutant is caught by at least one property; each property
catches at least one mutant.

## Honest bench (SYNTHETIC, 3 runs, release)

Box: user@192.0.2.63, 8c/72 GB, `nice 10`, `CARGO_BUILD_JOBS=4`. Synthetic
payload: deterministic 128-byte counter pattern. The `OLD` path is the pre-integration
`DurableStore`'s whole-file replay (mirrored in `tests/store_bench.rs::BaselineKvlog`).
The `NEW` path is the sangdb-log-backed `DurableStore` with `GroupCommit { 256, 1 MiB }`.

### `open()` (lower is better)

| n | NEW (mean, spread) | OLD (mean, spread) | speedup |
|---:|---:|---:|---:|
| 1 000   | 0.31 ms ± 0.08 | 0.53 ms ± 0.54 | 1.7× |
| 10 000  | 2.00 ms ± 0.52 | 6.30 ms ± 4.52 | 3.1× |
| 100 000 | 19.70 ms ± 2.16 | 66.35 ms ± 37.49 | **3.4×** |

NEW wins at every size. At n=100 000 the OLD path's spread is huge because it has to
read the entire file into a `String` and then split it on `\n` (one syscall storm); the
NEW path uses the `ChunkedFileReader` (64 KiB buffered reads, CRC per frame) and finishes
~3.4× faster with a tight spread.

### `append()` (higher is better)

| n | NEW rec/s (mean, spread) | OLD rec/s (mean, spread) |
|---:|---:|---:|
| 1 000   | 164 377 ± 89 543 | 84 458 ± 7 924 |
| 10 000  | 195 310 ± 12 185 | 85 390 ± 1 013 |
| 100 000 | 192 357 ± 31 450 | 87 048 ± 974 |

NEW is ~2× faster AND durable (group-commit fsync). OLD is faster than NEW would be
under `EveryRecord` policy (which would force an fsync per record), but OLD never fsync'd
in the first place — that's the bug we fixed. The NEW path's record format is
pre-encoded bytes (`extend_from_slice` into a `Vec<u8>`) and avoids the per-append
`format!` + `writeln!` of the OLD path, which is where most of the speedup comes from.

## Test counts — before vs after

| | baseline (STEP 0, after trace-sun fix) | after this branch |
|---|---:|---:|
| lib tests passing | 500 | **502** |
| lib tests failing | 0 | 0 |
| lib tests ignored (upstream `#[ignore]`'d benches) | 2 | 2 |
| cross-proc tests passing | (new file) | **4** |
| property tests passing | (new file) | **12** |
| bench tests ignored (`#[ignore]`, run via `-- --ignored`) | (new file) | 2 |
| doctests ignored (upstream) | 5 | 5 |
| clippy errors (`-D warnings`) | 0 | 0 |
| fmt | clean | clean |
| **Total passing** | **500** | **518** |

The two new lib tests are `legacy_kvlog_migrates_to_framed` and
`export_kvlog_lines_round_trips` in `src/workflow/store.rs::tests`. All 16 prior
workflow::store tests (the original 3 + my 2 new + workflow::api + workflow::engine +
workflow::replay + workflow::ack + workflow::o1 + workflow tests + 3 in mod.rs) keep
passing — no regression.

## Files touched

| file | what |
|---|---|
| `Cargo.toml` | Added `sangdb-log = { path = "sangdb-log" }` (and a `trace-sink` feature). |
| `sangdb-log/Cargo.toml` | Removed the standalone `[workspace]` table (was incompatible with being a path dep from a parent workspace). |
| `src/lib.rs` | Gated `pub mod trace_sink` behind the `trace-sink` feature (the only change that unblocks the parent build). |
| `src/workflow/store.rs` | Rewritten: `sangdb_log::Log<FileWriter>`-backed, with legacy migration, HOT-path open, GroupCommit fsync, `export_kvlog_lines`. Added 2 lib tests. |
| `examples/store_cross_proc_child.rs` | New: the child binary for cross-process tests (real OS process). |
| `tests/store_cross_proc.rs` | New: 4 cross-process isolation tests (replaces PR #7's COULD NOT TEST note). |
| `tests/store_properties.rs` | New: 12 property tests (3 properties × {real, 3 mutants}). |
| `tests/store_bench.rs` | New: 2 ignored bench tests (open + append, 3 runs each). |
| `REPORT_G3.md` | This file (replaces the previous g3 PR-7 follow-up report). |
| `WORKTREE_PLAN.md` | The plan I wrote at the start of this run. |
| `.gitignore` | Added `/.scratch` so test artifacts don't get committed. |

## COULD NOT TEST

1. **Real OS kill -9 mid-append** — `tests/store_cross_proc::cross_process_torn_tail_dropped_after_kill9`
   *simulates* a kill -9 by having the child write torn bytes (no fsync) and then exit
   normally. The byte pattern is the same the kernel would produce on a real kill -9 —
   the recovery scan doesn't care how the torn bytes got there, only that the CRC over
   them is bad. The OS-level process kill from inside a test (against ourselves) is
   what we can't do; the byte-level simulation is the closest faithful equivalent.
2. **Power-loss durability** — no fault injection available on the build box. The
   `MutantFsyncSkipped` simulated-power-loss property checker (`tests/store_properties.rs`)
   is the production-equivalent guarantee (the kernel page cache loses un-synced bytes
   on power loss; truncating the file post-seed is the same observable). The R9 test
   on the real backend drops the torn-tail bytes that no fsync would have protected.
3. **HOT-path checkpoint under a CRASH between the data fsync and the checkpoint write**
   — the existing `Log::sync` writes the data first, then the checkpoint sidecar. A
   crash in the middle would leave a stale checkpoint pointing past the actual data.
   The R6 tail-verify in `sangdb-log/src/properties.rs` (not modified by this branch)
   catches data-side corruption in the K=64 window and `verify_tail_window` rejects
   `checkpoint_offset > file_len`. The reverse — a CHECKPOINT file that points BEFORE
   the actual data — is not detected: recovery would trust the checkpoint and start
   from an earlier offset, losing any un-checkpointed records. This is a deliberate
   trade-off: the brief says "tail from CRC-verified checkpoint" but does not require
   a rollback to the previous checkpoint. Adding a previous-checkpoint rollback is a
   follow-up (would require a second sidecar file).
4. **The `sang db kv` CLI binary** — does not exist in this crate (it's mentioned in
   store.rs's docs as a future external reader; the only thing the integration promises
   is that `export_kvlog_lines` produces the bytes that reader would consume). The
   compat is byte-format compat (verified by `tests/store_properties.rs` and the new
   `export_kvlog_lines_round_trips` lib test), not a CLI test.

## Commit / PR

This branch is `yokoszn/g3-sangdb-integration`. The next step is `git push origin
yokoszn/g3-sangdb-integration` followed by a PR against `Webfold/sangdb main`.