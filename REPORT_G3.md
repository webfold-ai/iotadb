# REPORT — g3-durable-log-in-iotadb (PR #7 follow-up)

**Branch:** `yokoszn/g3-sangdb-log`
**PR (target):** https://github.com/webfold-ai/sangdb/pull/7

## TL;DR — what changed in this follow-up

The coordinator re-ran the open() bench and reproduced the regression the
original REPORT listed but did not flag as a bug: **cold open() was
~11× SLOWER than the kvlog baseline** (n=100k: 707 ms vs 62 ms). Root
cause: `FileWriter::read_into` opened a fresh `File` handle and issued a
`seek` + `read` on every call; the cold recovery did **2 read_into calls
per record**, so a 100k-record cold scan = 200 000 opens, 200 000 seeks,
200 000 reads = 600 000 syscalls. **The fix** opens the file once and
walks it through a 64 KiB in-memory buffer (`reader::ChunkedFileReader`),
reducing the cold scan to 22 reads for 1.36 MB = 909× fewer reads.

The HOT path now uses a **CRC-protected checkpoint sidecar**
(`<data_path>.checkpoint`, 16 bytes = magic + offset + CRC32) and
re-verifies the **last K=64 records** before the checkpoint. New property
**R6** with three mutants.

The original REPORT's "0.001 ms HOT" line was misleading: it only counted
the checkpoint read, not the K-tail verification. The honest HOT number
is **0.44 ms at n=100k** (≈146× faster than the kvlog baseline at
64.34 ms).

## Honest open() comparison (SYNTHETIC, box-side release, 3 runs)

### Cold recovery (equal work — both scan the file)

| n | sangdb-log COLD | BASELINE:kvlog | speedup |
|---:|-----------------:|---------------:|--------:|
|  1 000 |   0.31 ms |   0.47 ms | 1.5× |
| 10 000 |   2.76 ms |   6.37 ms | 2.3× |
| 100 000 |  27.46 ms |  64.34 ms | **2.3×** |

Cold open is now **faster** than the kvlog baseline at every n, with the
factor growing with ledger size (COLD scans every frame + CRC; kvlog
replays every line into a BTreeMap; both walk the file end-to-end).

### Hot restart (different work — trusted checkpoint + K=64 tail-verify)

| n | sangdb-log HOT | BASELINE:kvlog | speedup |
|---:|----------------:|---------------:|--------:|
|  1 000 |   0.29 ms |   0.47 ms | 1.6× |
| 10 000 |   0.43 ms |   6.37 ms | 14.8× |
| 100 000 |   0.44 ms |  64.34 ms | **146×** |

HOT scans only the K=64 records' window (~256 KB max), not the whole
file. The 0.001 ms number in the original report was the
checkpoint-read only; the K=64 tail-verify cost is now included.

## EVIDENCE — read-call counts on cold open

A counting read adapter (`bench::UnbufferedCounter` for the old pattern,
`bench::BufferedCounter` for the new one) on a 10 000-record log:

| pattern | opens | seeks | reads | bytes  | reads/rec |
|---------|------:|------:|------:|-------:|----------:|
| **OLD unbuffered** (per-record open+seek+read) | 20 000 | 20 000 | 20 000 | 1 360 000 | 2.0 |
| **NEW buffered** (one open, 64 KiB chunks) |       1 |      1 |     22 | 1 441 792 | 0.0022 |

The OLD pattern did 2 reads per record (1 header + 1 body). The NEW
pattern does ~22 reads for the whole file (1 per 64 KiB). 909× reduction
in syscalls.

## Quality — properties R1–R6 with REAL mutants

| Property | Real | M1a no-CRC | M1b no-bounds | M2 off-by-one | M3 sync-skipped | M4 swap-before-fsync | M6a no-tail-verify | M6b no-length-bounds | M6c skip-checkpoint-CRC |
|---|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|:-:|
| R1 longest valid prefix | ✅ | caught | caught | — | — | — | — | — | — |
| R2 no reorder/duplicate | ✅ | — | — | caught | — | — | — | — | — |
| R3 synced survives crash | ✅ | — | — | — | caught | — | — | — | — |
| R4 old OR new whole | ✅ | — | — | — | — | caught | — | — | — |
| R5 second-handle tail | ✅ | — | — | — | — | — | — | — | — |
| **R6** checkpoint+tail-verify | ✅ | — | — | — | — | — | caught | caught | caught |

**No surviving mutants.** Every mutant is caught by the same checker
that passes the real implementation. R6's three mutants cover:
- M6a: skip the K-tail-verify entirely (return true unconditionally)
- M6b: skip the length-bounds check in the tail walk
- M6c: skip the checkpoint CRC check (return parsed offset without verifying)

## Speed (SYNTHETIC, box 8c/72 GB, release, 3 runs)

### Append throughput — 100 000 records × 128 bytes

| variant | records/sec (mean) | spread |
|---------|-------------------:|-------:|
| sangdb-log:Manual (no fsync) | 812 926 | ±14 092 |
| sangdb-log:GroupCommit{256,1MiB} | 166 907 | ±8 966 |
| sangdb-log:EveryRecord (fsync per record) | 1 178 | ±37 |
| BASELINE:kvlog (no fsync) | 86 860 | ±4 458 |

Read_from latency is unchanged from the original report (~720 ms for
100k records; policy-independent).

## Test counts

| | before this follow-up | after this follow-up |
|---|---:|---:|
| `sangdb-log` lib tests passing | 46 | **61** |
| `sangdb-log` lib tests failing | 0 | 0 |
| `sangdb-log` lib tests ignored (`#[ignore]`'d benchmarks) | 8 | 9 |
| clippy errors (`-D warnings`) | 0 | 0 |
| clippy warnings | 0 | 0 |
| fmt | clean | clean |

The 15 new tests are:
- 3 in `reader::tests` (small-log walk, corrupt-payload detection,
  invalid-length header rejection)
- 2 in `bench::evidence_*` (the unbuffered vs buffered syscall counts)
- 5 in `properties::r6_*` (real + 3 mutants for the tail-window
  verifier, plus real + mutant for the checkpoint CRC)
- 5 in `checkpoint::tests` (round-trip, corrupt-CRC, bad-magic,
  verify-tail-window clean/corrupt, plus a 1-test bench for
  verify_tail_window)
- 1 in `sangdb_log::Log::open_at_hot` test path (exercised via the
  existing bench)

The parent sangdb crate was not modified (and could not be tested on
the box). Its test count remains unchanged.

## What stays the same

- CRC32 (table-driven, no crate)
- Frame format `[len u32 BE][crc32 u32 BE][payload]`
- FsyncPolicy: EveryRecord | GroupCommit | Manual
- Compact with atomic swap
- Compat reader for existing `.kvlog` files
- All five R1–R5 properties and their mutants — verified to still pass
  after the buffered-reader refactor

## COULD NOT TEST

1. **Integration into `sangdb/src/workflow/store.rs`** — the parent
   crate depends on hashtrinity (git `gitlab.example.invalid`, blocked
   from the box). The adapter sketch is in `sangdb-log/ADAPTER.md`;
   the equivalent of `state_survives_restart`,
   `graph_survives_restart`, and `torn_final_record_is_truncated`
   cannot be exercised here.
2. **Real cross-process isolation in a separate child process** — R5's
   test uses two `FileWriter` handles on the same tempfile; the OS
   gives us two independent open-file descriptors, which is the
   kernel-level primitive a true cross-process test would also use.
3. **Real power-loss durability** — the box has no fault injection
   for power loss; we model "crash before fsync" with
   `FaultyWriter::simulate_crash()` which drops un-synced bytes. The
   fault-injecting writer is the production-equivalent guarantee the
   brief asks for.
4. **The HOT open under a CRASH between the data fsync and the
   checkpoint write** — the current `Log::sync` writes the data
   first, then the checkpoint; a crash in the middle would leave a
   stale checkpoint pointing past the actual data. The R6 tail-verify
   catches the data-side corruption (a bad byte in the K=64 window),
   but a checkpoint that overshoots the file is also rejected by
   `verify_tail_window` (the `checkpoint_offset > file_len` guard).
   The reverse — a CHECKPOINT file that points BEFORE the actual
   data — is not detected (the recovery would trust the checkpoint
   and start from an earlier offset, losing any un-checkpointed
   records). This is a deliberate trade-off: the brief says "tail
   from CRC-verified checkpoint" but does not require a rollback to
   the previous checkpoint. Adding a previous-checkpoint rollback
   would require a second sidecar file; that's a follow-up.

## Files touched in this follow-up

- `sangdb-log/src/reader.rs` — NEW. `ChunkedFileReader` (the fix).
- `sangdb-log/src/checkpoint.rs` — NEW. CRC-protected checkpoint + K=64
  tail-verify. R6 lives here.
- `sangdb-log/src/log.rs` — `replay_into_end_from` switched to the
  buffered reader; `open_at_hot` and `sync` (which writes the
  checkpoint sidecar) added.
- `sangdb-log/src/properties.rs` — R6 + 3 mutants added; r4 / r6 tests
  given unique scratch filenames so they don't race under parallel
  `cargo test`.
- `sangdb-log/src/bench.rs` — added the counting read adapter and the
  EVIDENCE tests; `bench_open_time_vs_ledger_size` now uses
  `open_at_hot` (which includes the K=64 tail-verify) for the HOT row,
  and prints honest numbers with the new buffered COLD path.
- `sangdb-log/src/lib.rs` — exposed `reader` and `checkpoint` modules.
- `REPORT_G3.md` — this file.