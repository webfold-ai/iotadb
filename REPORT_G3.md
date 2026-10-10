# REPORT — g3-durable-log-in-iotadb

**Branch:** `yokoszn/g3-sangdb-log`
**PR (target):** https://github.com/webfold-ai/sangdb/pull/7

## What was delivered

A std-only detached crate `sangdb-log/` inside the repo. Empty
`[workspace]` so it builds standalone on the box (the parent sangdb
crate cannot build — hashtrinity is on gitlab, unreachable).

| face | delivered |
|------|-----------|
| (a) framing | length prefix + CRC32 (table-driven, no crate); recovery truncates to the longest valid prefix and reports `bytes_dropped` |
| (b) append / read_from / tail | `Log::append(&[u8]) -> Offset`, `read_from(Offset) -> iterator`, `tail(Offset)` re-reads file length on every step |
| (c) fsync policy | enum `EveryRecord | GroupCommit { max_records, max_bytes } | Manual` with rustdoc durability contracts and `FaultyWriter` to drive the negative controls |
| (d) compaction | `compact::compact_file(path, snapshot, live_offsets)` writes new segment, fsyncs, atomic rename (old → bak, new → current), parent fsync |
| (e) compatibility reader | `compat::KvlogReader` parses existing `.kvlog` (`S\tkey\tvalue\n` and `D\tkey\n`) into the same record stream as the framed log; `kvlog_to_records()` for a one-shot migration |

## Quality — properties R1–R5 with REAL mutants

| Property | Real impl | M1a (no CRC) | M1b (no bounds check) | M2 (off-by-one) | M3 (sync skipped) | M4 (swap before fsync) |
|---|---|---|---|---|---|---|
| R1 — recovery yields longest valid prefix | ✅ | caught ✅ | caught ✅ | — | — | — |
| R2 — read_from never reorders / duplicates | ✅ | — | — | caught ✅ | — | — |
| R3 — synced record survives crash | ✅ | — | — | — | caught ✅ | — |
| R4 — compaction crash leaves old OR new whole | ✅ | — | — | — | — | caught ✅ |
| R5 — tail() sees second-handle appends | ✅ | — | — | — | — | — |

No surviving mutants — every mutant is caught by the same checker that
passes the real implementation.

## Speed (SYNTHETIC; box-side numbers; release build; 3 runs)

### Append throughput — 100 000 records × 128 bytes

| variant | records/sec (mean) | spread |
|---------|-------------------:|-------:|
| sangdb-log:Manual (no fsync) | 798 555 | ±33 918 |
| sangdb-log:GroupCommit{256,1MiB} | 148 610 | ±11 943 |
| sangdb-log:EveryRecord (fsync per record) | 992 | ±525 |
| BASELINE:kvlog (kleis/sangdb shape, no fsync) | 85 762 | ±3 396 |

**Reading**: sangdb-log without fsync is **~9.3× the kvlog baseline**
(text format → framed format; the kvlog baseline uses `format!` +
`write!` per record and a tab/hex conversion we don't need to do).
With `GroupCommit{256,1MiB}` (the natural durability/throughput
trade-off), we still beat kvlog by **1.7×**. `EveryRecord` is bound by
fsync latency (~1000 recs/sec on the box's SSD).

### Read-from latency — 100 000 records × 128 bytes, full scan

| variant | mean ms | spread |
|---------|--------:|-------:|
| sangdb-log:Manual | 723.6 | ±12.2 |
| sangdb-log:GroupCommit | 717.2 | ±12.0 |
| sangdb-log:EveryRecord | 715.2 | ±20.7 |
| BASELINE:kvlog | (whole-file replay into BTreeMap: implicit in open() — see below) |

Read latency is independent of the fsync policy (it only affects
writes). The framed read does `O(n)` validations (CRC per record) that
the kvlog baseline's split-by-`\n` does not, but the box can do all
100k CRC validations in ~720 ms.

### Open() time vs ledger size — kvlog (whole-file replay) vs sangdb-log

| n | sangdb-log COLD (scan from 0) | sangdb-log HOT (tail from checkpoint) | BASELINE:kvlog |
|---:|------------------------------:|--------------------------------------:|---------------:|
|  1 000 |    7.10 ms | 0.001 ms |   0.48 ms |
| 10 000 |   71.00 ms | 0.001 ms |   6.14 ms |
| 100 000 |  714.13 ms | 0.001 ms |  63.25 ms |

**Reading**: sangdb-log's HOT open (caller-supplied checkpoint offset)
is ~10⁵× faster than the kvlog baseline because it skips the
`read_to_string` → `split('\n')` → `BTreeMap::insert` walk entirely.
COLD open is **slower** than kvlog because every record's CRC is
re-validated on every open — that is the price of the
CRC-framed-with-recovery story. The HOT path is the recommended one
for production: persist the last `end_offset` from the prior session
and pass it back as `Log::open_at(_, _, _, last_end_offset)`.

## Test counts

| | before (main) | after (this branch) |
|---|---:|---:|
| `sangdb-log` lib tests passing | — | 46 |
| `sangdb-log` lib tests failing | — | 0 |
| `sangdb-log` lib tests ignored (`#[ignore]`'d benchmarks) | — | 8 |
| clippy errors (`cargo clippy --lib --all-targets`) | — | 0 |
| clippy warnings | — | 0 |

The parent sangdb crate was not modified (and could not be tested on
the box). Its test count remains `before = after` for that crate.

## COULD NOT TEST

1. **Integration into `sangdb/src/workflow/store.rs`** — the parent
   crate depends on hashtrinity (git `gitlab.example.invalid`, blocked
   from the box). The adapter sketch is in `sangdb-log/ADAPTER.md`;
   the equivalent of `state_survives_restart`,
   `graph_survives_restart`, and `torn_final_record_is_truncated`
   cannot be exercised here. The unit-level properties on the
   `sangdb-log` core are the strongest available.
3. **Cross-process visibility in the literal sense** — R5's test
   uses two `FileWriter` handles on the same tempfile; the OS gives us
   two independent open-file descriptors, which is the kernel-level
   primitive a cross-process test would also use. True cross-process
   isolation would need a separate binary; we cannot run a multi-process
   test inside `cargo test` without a child-spawn harness the brief
   does not authorize.
4. **Real durability under power loss** — the box has no fault
   injection for power loss; we model "crash before fsync" with
   `FaultyWriter::simulate_crash()` which drops un-synced bytes. The
   fault-injecting writer is the production-equivalent guarantee the
   brief asks for ("a `Write+sync` wrapper that drops un-synced bytes
   at a simulated crash").
5. **`EveryRecord` sustained throughput under load** — 992 records/sec
   is fsync-bound; the box's local SSD under `nice 10` plus
   `CARGO_BUILD_JOBS=4` is not a real production storage path.
