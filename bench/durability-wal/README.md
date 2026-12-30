# Native durable row journal versus SQLite WAL

Base iotaDB `2c32eadac8328649eea75d1c01241b8a93627512`. This is the **actual** production RowJournal source plus its exact std-only iotadb-log, not a reimplementation and not the full RESP/SQL server. SQLite 3.46.1 through prepared native sqlite3 C API, WAL, synchronous=FULL, no auto-checkpoint, WITHOUT ROWID table. Each engine writes the same deterministic 2200 operations (257 repeatedly updated string keys, deletes every seventh operation, 64 or 4096 byte binary values, no user data); each `put/del` or SQLite autocommit return is recorded. Writer child returns the timing of all acknowledged calls and waits; parent SIGKILLs it without a graceful close, then separate process recovers and compares the entire 220-row (14,080 or 901,120 logical value bytes) map against the same independent operation oracle. Measured time is full reopen/materialization (not just first row); file sizes include sidecars. No query/SQL/transaction, cross-host replication, power-cut, or production claim.

## Findings

1. Actual base bug: two `RowJournal::open` handles were admitted. After first wrote 1300 records, second compacted and renamed the file; first's subsequent `put("unreachable-after-rename")` returned Ok on the replaced inode, but the acknowledged key was absent following reopen. The new fence regression **failed on base**, passed on candidate. A stable `rows.lock` advisory file is held from before replay until the log handle is dropped, including compaction; a competing real synthetic process received WouldBlock; following SIGKILL, new owner replay succeeds. Do not unlink the lock inode or open the same physical journal through an independently unfenced path; a local filesystem supporting exclusive advisory locks is required. No distributed lease/fencing claim. It is separate from R2 CAS.
2. Every copied row in the **unpublished** compaction temporary was being synced before the final sync. The candidate uses Manual there only, syncs the fully built temporary once before atomic rename, then synchronizes its parent directory on Unix. A sync/rename failure propagates. The original remains authoritative before rename; failed pre-publication leaves it in place. Post-rename directory sync failure returns an error instead of claiming success. Existing acknowledged mutation appends remain EveryRecord. This does not claim first-time directory creation or power-loss qualification on every filesystem. Abandoned-temp and all-face compaction tests pass. The exact same input journal copied to old and new implementations produced byte-identical compacted rows.log, 906,180 bytes SHA256 `397328b6282c29deba29b474b5d535066689b35d97c1eaf7b0774f7a14622625`, and a second reopen produced the same rows.

## Measurements

3 rounds per payload × 2 engines, alternating engine order. Actual ext2/ext3 reported scratch block filesystem on Linux x86-64 kernel 6.18.64, Rust 1.97 optimized, synthetic. 12 comparisons per run = 26,400 acknowledged mutations, all correct. Baseline and compact-only and final candidate runs each have raw CSV herein, 79,200 acknowledged operations total, 36 recovery checks. The candidate-vs-base byte equality control and cross-process fence are separate. Median of round-level p95 values (not pooled observations). Timing is noisy between rounds; report all controls, don't infer changed write throughput from this restart-only patch.

|  | Base iota | Base SQLite | Compact-only iota | Final iota | Final SQLite |
|---|---:|---:|---:|---:|---:|
| 64B write p95 ms | .591 | 1.170 | .511 | .561 | .802 |
| 64B write peak RSS KiB | 1760 | 2708 | 1772 | 1740 | 2708 |
| 64B files after crash bytes | 169665 | 9253336 | 169665 | 169665 | 9253336 |
| 64B complete reopen ms | 93.03 | 5.60 | 6.67 | 8.16 | 5.98 |
| 4KiB write p95 ms | .854 | 1.192 | .633 | .987 | .809 |
| 4KiB write peak RSS KiB | 1780 | 3776 | 1776 | 1780 | 3760 |
| 4KiB files after crash bytes | 7769985 | 23108704 | 7769985 | 7769985 | 23108704 |
| 4KiB complete reopen ms | 210.58 | 14.52 | 67.89 | 71.59 | 12.99 |

Compaction-only reopen improved 13.94×/3.10×; final fence+compaction improved 11.4×/2.94× versus base. Final SQLite is still 1.36×/5.51× faster at complete materialization. Final iota files after reopen 19,156 / 906,196 bytes, SQLite 28,672 / 1,052,672. Smaller bytes and RSS are real for this specific workload; SQLite also maintains a queryable on-disk B-tree, whereas iota's journal does not update the owner row table in this component harness, so this is not a database or compute win claim. PTRACE denied strace; no measured syscall count. Candidate nine native component tests passed (seven existing, two added). Full private workspace/server/clippy gate not executed.

## Reproduction

Run on a source checkout containing the base commit with Rust 1.97+ and Linux libsqlite3.so.0. Point only to an empty dedicated local scratch parent, not production. `BENCH_PARENT=/some/approved/scratch bash bench/durability-wal/run.sh base` and `BENCH_PARENT=... RUN_COMPONENT_TESTS=1 bash bench/durability-wal/run.sh candidate`. The script creates and deletes only its own temporary directory. Files must reside on a block filesystem for fsync latency rather than tmpfs. `bench.rs` can also be compiled with exact journal source copied to sibling `src/resp_durable.rs` and the native iotadb-log rlib using the same commands in the runner; retain both binaries and run `controls.py --base /path/base --candidate /path/candidate --scratch /approved/scratch` for competing process and byte equivalence.

## Distinct durability layers, not compute

Main's README/source identify RESP row, BM25/posting, event and relationship as durable; column/fold, vector, stream, Meili and SQL faces RAM only in current server; S3 seals before ack when IOTADB_LAKE_DIR set. Lorelake R2 edge candidate `cff69c2d8d8488367fb103647904dcac4e8b2087` uses Rust Wasm Wirefold/BLAKE3 chunks, canonical manifest, SQLite DO receipts per logical bucket and conditional R2 ref as sole CAS authority (not DO pretending to be a replicated database). Its exact SELF_HOSTING.md records 49 Workerd local assertions plus two actual native publishes and reconnect/restart, exact chunk/hash/version assertions, Wrangler dry-run with bindings disabled: previous proof, not rerun here and not hosted provider parity. Tasmanian fork OpenCompute `f8dab90fbfc45107059ae7c9db146ecc9ac545e2` states single-node pinned workerd, SQLite metadata and local or S3 object storage, product R2 + DO interfaces. Official [compatibility](https://open-compute.dev/docs/platform/compatibility/) documents local authority and blocked DO retry/timeouts; no distributed durability or actual native-to-OpenCompute end-to-end benchmark here. An old IotaDB-rivet branch `eeeba7f6fe79ed6b0188d715973f2c2ffd7c92bb` has ordered MVCC BTreeMap/WAL and optional hash index rebuilt on recovery, plus a RocksDB control with its own semantics. It is not another identical implementation of RowJournal or the DO adapter. Compare each with matching acknowledged transaction semantics and independently test native→R2/DO CAS/restart/open-compute against exact pinned release when mounted. No provider writes or customer data.

## Follow-up: validated one-pass recovery and unchanged IEEE CRC

The 4KiB restart initially still lost to SQLite. Profiled seven repetitions of the **same retained 7,769,985-byte synthetic journal** at PR #68 head 345026c1, measuring actual source functions (profile CSV files here). Recovered fresh processes use a warm OS page cache after writes; no privileged cold-cache drop or cold device claim. Separate diagnostic timings intentionally warm the page cache and instrument functions in the same process; they are decomposition, not additive benchmark totals.

| Diagnostic median | PR #68 | Combined |
|---|---:|---:|
| Raw full-file read | ~1.45 ms | ~1.05 ms |
| CRC only (actual framed bytes) | 14.88 ms | 3.22 ms |
| Decode/apply without I/O or CRC | ~0.81 ms | unchanged |
| Strict validation | 16.22 ms | fused below |
| Log::open second scan | 15.71 ms | removed duplicate prefix scan |
| read_from + CRC + decode/apply | 21.75 ms | fused below |
| Fused strict/decoded recovery | N/A | 4.35 ms |
| Compaction (including sync/rename) | 4.84 ms | 2.78 ms |
| Compacted generation replay | 6.17 ms | 0.53 ms |

The original strict scanner performed a CRC scan with one seek and allocation per frame, then the log constructor re-validated the prefix and finally read_from opened/seeks/CRC'd each frame again to decode actual rows. The change uses one bounded buffered strict walk with a reused payload buffer and visitor, calling the actual decode on verified records. The read handle is a clone of the same append inode, reset to offset zero before scanning; the stable exclusive local writer lock from PR68 remains held. The already verified offset is passed to the existing Log::open_at trusted-offset recovery; its tail outcome must agree with the strict scanner. All CRCs on that prefix have been actually evaluated, none exempted. The strict validation-only callers (including event log) use the same scan function; no separate scanner. Candidate does not publish partial rows before successful whole scan and recovery. Torn final frame vs mid-file damage, zero-filled vs nonzero/corrupt tail, oversized header, valid-CRC unknown semantic record all remain explicitly tested. Compaction still independently rereads the new generation; no reliance on unverified in-memory rows. A noncooperating process deliberately ignoring the exclusive owner lock is not an authorized writer.

The existing byte-serial IEEE CRC32 recurrence now computes eight states per loop using eight const tables derived from the identical reflected polynomial. Wire polynomial 0xEDB88320 and init/final XOR unchanged. No additional dependency, unsafe, new wire representation or weakened check. Tested zero and every one-bit basis input of its 96-bit linear transition, 4096 seeded arbitrary transitions, all lengths 0–1024 at all 16 alignments and larger boundaries up to 65,537 bytes against previous exact scalar recurrence; independent system zlib agreed on 640 seeded complete-payload vectors (raw `crc-oracle.csv`). This is an empirical/algebraic equivalence test, not an executed Lean/Aeneas proof. Existing generic log tests 76 passed,12 ignored; row-journal 10 passed; CRC module 7 passed (included in 76). Targeted rustfmt and Clippy exit zero (two dead-code warnings in standalone row module because event_log consumer omitted; actual full owner source invokes refuse_midfile_damage). Full locked private server and proof extraction remain unexecuted.

| Median per round (three rounds each) | PR68 row | one-pass only | combined row | same combined SQLite |
|---|---:|---:|---:|---:|
| 64B p95 append ms | .561 | .478 | .498 | .649 |
| 64B reopen ms | 8.16 | 2.68 | 2.16 | 6.46 |
| 64B write peak RSS KiB | 1740 | 1776 | 1768 | 2704 |
| 64B reopen peak RSS KiB | 1824 | 1860 | 1900 | 2604 |
| 4KiB p95 append ms | .987 | .698 | .576 | .704 |
| 4KiB reopen ms | 71.59 | 23.56 | 10.82 | 12.18 |
| 4KiB write peak RSS KiB | 1780 | 1792 | 1792 | 3792 |
| 4KiB reopen peak RSS KiB | 3572 | 3608 | 3620 | 4480 |

The named **4KiB recovery gap flipped in the median**, iota 1.13× faster on this measured row durability workload (range 9.05–24.50ms vs SQLite 11.54–24.97ms); latency varies and the ranges overlap. 64B median 2.99× faster than SQLite here. Combined versus PR68 4KiB 6.62× faster; versus original 210.58ms 19.46× faster. No support for blanket general database or all-query superiority. Each additional arm 12 runs/26,400 acknowledged writes all exactly recovered; total prior+new 60 crash/restart comparisons,132,000 acknowledged writes. Actual combined writer refused a second process (WouldBlock); after killing the sole writer, appended bytes equal the prior fixture byte-for-byte and old/new both compacted to the **same SHA256** 397328b6282c29deba29b474b5d535066689b35d97c1eaf7b0774f7a14622625 (906,180 bytes) and reopened twice exactly. No direct OS power-cut or distributed replication claim.

Reproduction runner supports `base`, `pr68`, `onepass`, and `candidate` modes. The earlier versions are extracted using exact git refs for the entire log source, so the prior CRC is not accidentally compared against the new one. The recorded intermediate one-pass arm was before the explicit initial rewind (native file's initial offset was already zero); the replay mode keeps that defensive rewind. Raw arm CSVs and phase profiles are preserved. `crc-oracle.rs` is a standalone source-bound independent test program (copy adjacent iotadb-log directory or use the reproduction shell command, then compare its csv against Python system zlib; production code remains Rust).
