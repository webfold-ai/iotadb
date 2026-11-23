# Bounding the GroupCommit fsync delay

**Problem.** `FsyncPolicy::GroupCommit { max_records, max_bytes }` closes a group only when a
count or byte threshold is reached. On a quiet log the last acknowledged records stay un-synced
*forever*; a power loss drops them. `runnerd` works around it with `EveryRecord` (~1150 leases/s
vs 8.6M/s in-memory, SYNTHETIC); `DurableStore` (`GroupCommit{256, 1 MiB}`) had the same hole.

## What changed

| piece | where |
|---|---|
| `GroupCommit { .., max_delay: Option<u64> }` (ticks, 1 tick = 1 ms; `None` = pre-G14 behaviour, clock never read) | `iotadb-log/src/policy.rs` |
| `Clock` trait, `SystemClock` (`Instant`-based ms), `ManualClock` (shared atomic, test/driver), `TICKS_PER_SECOND` | `iotadb-log/src/clock.rs` (new) |
| `Log<W, C: Clock = SystemClock>`; `open*_with_clock`; `Log::flush_due() -> Result<bool>`, `due_in()`, `unsynced_records()`, `oldest_unsynced_tick()`, `clock()` | `iotadb-log/src/log.rs` |
| `append` checks the oldest un-synced record's age **before writing** and syncs first if `age >= max_delay` | `Log::append` |
| `Log::sync()` now clears the group (it used to leave stale pending counters) | `Log::sync` |
| `DurableStore`: `STORE_FSYNC_POLICY` = `GroupCommit{256, 1 MiB, max_delay 100 ms}` (pub), `flush_due()`, `flush_due_in_ms()`, `sync()` | `src/workflow/store.rs` |
| `FaultyWriter::sync_count` (fsync probe) | `iotadb-log/src/writer.rs` |

`FsyncPolicy::GroupCommit` gained a field, so every struct-literal / pattern site stops compiling
on purpose: nobody keeps the old hole by accident. Update with `max_delay: None` to keep the old
semantics, or pick a bound.

## The guarantee (exact; also in the rustdoc of `FsyncPolicy::GroupCommit`)

*A record acknowledged at tick `t` is fsynced by tick `t + d` provided that, at some tick
`>= t + d`, the owner calls `Log::flush_due` or any further `append` happens.* Due means
`now - (tick of the oldest un-synced append) >= d` (saturating, so a backwards clock never panics
and only stretches the bound).

**Residual window, stated honestly:**

* **No hidden timer thread.** An idle log with nobody calling in keeps its last records un-synced,
  exactly as before. The bound is conditional on the owner's loop.
* **Loop period adds:** owner loop every `p` ticks ⇒ worst-case age `d + p` (+ fsync latency, not counted).
* **Young records may be lost:** a record younger than `d` and under the count/byte thresholds is
  not synced; a power failure loses it. That is what group commit is.
* **"Durable" = fsynced.** Bytes written but not fsynced survive a *process* crash (page cache);
  only a power loss / kernel panic loses them. `max_delay` bounds the power-loss window.

**Why no timer thread (decision):** `Log` is an owned `&mut self` value with a statically
dispatched, closure-free, Aeneas-extractable core. A thread would force `Arc<Mutex<Log>>`, break
that, and add shutdown/ordering surface. The guarantee holds on an idle log iff the owner drives
`flush_due` (one line in any event loop; `due_in()` says how long it may sleep). Not needed ⇒ not built.

## Quality — tests (build box, debug)

| suite | before (clean `origin/main`) | after |
|---|---|---|
| parent crate `cargo test --no-fail-fast` | **517 passed / 1 failed / 9 ignored** (see note) | **520 passed / 0 failed / 9 ignored** |
| `cargo test -p iotadb-log` | 61 passed / 0 failed / 9 ignored | 74 passed / 0 failed / 12 ignored (9 + 3 new benches) |

Note: the stated baseline is 518/0/9. On the build box, clean `origin/main` actually gives
517/1/9: `store_cross_proc::cross_process_many_children_all_visible` failed 6 of 6 runs
(a child `Log::open` panicked on `file_len - valid_bytes` underflow when a sibling appended during
the recovery scan). That one-token fix (`saturating_sub`) is included here because it blocks the
518 baseline; with it, the cross-process test passed 20 of 20 repeated runs on the box (it was 0 of 6
before), and 518 pre-existing + 2 new store tests = 520.

**Property checker, real mutants** (`properties.rs::g14_check`, one checker): drives the real
`Log<FaultyWriter, ManualClock>` through a 100-append steady drip and a scripted
drip → idle → `flush_due` → crash → reopen schedule. Durability is read from the writer's own
`committed` bytes and fsyncs from `FaultyWriter::sync_count`, never from the tracker's own
counters. It asserts: records older than `max_delay` survive a crash exactly; the young record is
lost (so the policy is not secretly `EveryRecord`); `flush_due` before `d` is a no-op; `flush_due`
after a flush issues no fsync; exact sync count.

| variant | checker result |
|---|---|
| real code (`Mutation::None`) | `Ok` |
| delay ignored (`is_due` never fires) | `Err` — steady-drip bound violated |
| clock stamped at the latest append, not the oldest un-synced | `Err` — steady-drip bound violated |
| `flush_due` syncs but does not reset the tracker | `Err` — redundant fsync after flush (drip phase passes; the script catches it) |

The mutants are one-line edits inside the real `GroupTracker::{is_due, note_append_time}` and
`Log::flush_due`, selected by a `#[cfg(test)]` switch; each test asserts the exact `Err` label,
so it is rejected for the right reason. Also tested: the `d-1`/`d` boundary, a backwards clock,
the clock never read for `None`/`EveryRecord`/`Manual`, an explicit `sync()` clearing the group,
a failed fsync leaving the group pending, and the `DurableStore` policy bound + a real-clock
`flush_due` test.

## Speed — SYNTHETIC, build box, `--release`, 100k × 128 B, 3 runs, final `sync()` for equal durable end state

| row | append/s mean | min – max | spread | baseline-relative | quality: worst-case un-synced window |
|---|---|---|---|---|---|
| `EveryRecord` | 1,166 | 1,140 – 1,187 | 48 | 0.0058× old group | 0 records (by construction: fsync before `append` returns) |
| `GroupCommit` no delay (old, 256 rec / 1 MiB) | 203,152 | 202,502 – 203,524 | 1,022 | 1.00× (reference) | up to 255 records; time **unbounded** when idle (measured: 136 rec still un-synced 10 s after the trickle stops) |
| `GroupCommit` + `max_delay` 50 ms (new, `SystemClock`) | 196,307 | 193,272 – 200,043 | 6,771 | 0.966× (−3.4%) | ≤ `d + p` (measured: 50–100 ms; 0 records when idle with the owner loop running) |
| `Manual` (no fsync, reference) | 732,888 | 712,426 – 757,371 | 44,945 | 3.6× | everything since the last explicit `sync()` (by construction: no automatic fsync) |
| BASELINE old kvlog write path | 87,317 | 87,227 – 87,466 | 240 | 0.43× | everything (by construction: never fsyncs) |

The −3.4% mean for the delay row is the same size as that row's own spread (≈6.8k/s) and the three
runs were taken sequentially on a box shared with another benchmark, so **the cost is not isolated**
(an `Instant::elapsed()` is tens of ns against ~5 µs per append and the delay adds no extra fsyncs
here: a 256-record group fills in ~1.3 ms ≪ 50 ms; the true overhead is probably below 1%). The
kvlog baseline is **not equal work** (opens the file per set, hex-doubles the value → ~2× bytes, no
fsync, no CRC); it is the old write path, as requested. `EveryRecord` ≈ 1.2k/s is the same order of
magnitude as runnerd's ~1150 leases/s (different workload).

## Unsynced window under a trickle — SYNTHETIC

One 128 B append every `gap`; owner loop (`flush_due`) once per gap; 5,000 records; virtual clock
(`ManualClock`), so exact and identical every run. Window measured from the writer's committed
bytes, peak sampled just before the owner acts. "Idle" = state 10 s after the trickle stops.

| gap | old: peak window | old: idle 10 s later | new (`max_delay` 50 ms): peak window | new: idle 10 s later |
|---|---|---|---|---|
| 1 ms | 255 rec / 255 ms | **136 rec / 10,136 ms, never drains** | 50 rec / 50 ms | 0 rec / 0 ms |
| 10 ms | 255 rec / 2,550 ms | **136 rec / 11,360 ms** | 5 rec / 50 ms | 0 rec / 0 ms |
| 100 ms | 255 rec / 25,500 ms | **136 rec / 23,600 ms** | 1 rec / 100 ms (= gap > delay: bound is `d + p`) | 0 rec / 0 ms |

Real-clock cross-check (`SystemClock`, 300 appends 2 ms apart, 3 runs): old peak age
528.0 ms (spread 0.37), 255 records; new peak age 51.8 ms (spread 0.07), 25 records.

## COULD NOT TEST

* Real power loss / disk-cache loss: fsync durability itself is modelled by `FaultyWriter`, not
  exercised against hardware.
* The "record younger than `max_delay` is lost" side at `DurableStore` level (needs an injected
  clock in `DurableStore`; pinned at the `Log` level with `ManualClock`, store test asserts only
  sleep-then-sync).
* `syndesi harness verify` locally (V1–V3 are bare `cargo` commands; local cargo is banned);
  V3 equivalent run on the build box (above); clippy clean for `iotadb-log`; rustfmt was only run (check mode) on the two new files, where it
  reports only line-wrapping diffs (the tree uses a compact style); nothing was reformatted.

## Follow-ups (not in this PR)

1. **runnerd (saga repo)**: switch `EveryRecord` → `GroupCommit{.., max_delay: Some(d)}` and call
   `Log::flush_due()` from its loop (`due_in()` for the sleep). Expected ~170× append/s vs
   `EveryRecord` here, with a bounded `d + p` loss window. Not changed here by instruction.
2. **Engine loop → `DurableStore::flush_due()`**: nothing in this crate drives it yet (only tests
   and examples construct a `DurableStore`); the first real owner must call it.
3. Optionally, `DurableStore::drop` could `sync()` (the cross-proc child's comment claims drop
   syncs; it does not).
4. Multi-process `Log::open` still races torn-tail truncation against a sibling's in-flight append
   (only the arithmetic underflow is fixed here).
