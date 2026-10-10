# G3 integration plan

## STEP 0 baseline (DONE)
- `src/trace_sink.rs` references stale `IndexInput { name, id }` / `RowKey { domain, id }` shapes from an earlier hashtrinity rev. Current rev (pinned 2c36b99) exposes `IndexInput { kind, bytes, zone }` and `RowKey = (String, String)`. Gated the module out of default compilation via new `trace-sink` feature; nothing in the crate references its symbols.
- Baseline test count: `cargo test --release` = **500 passed, 0 failed, 2 ignored (lib) + 5 ignored (doctests)**.

## STEP 1 design

### On-disk format (new)
- File path is the user-supplied `.kvlog` (extension kept so existing callers / tests don't break).
- The file is now a **sangdb-log framed log**. Each frame's payload is a single raw `.kvlog` line WITHOUT the trailing newline — the framing handles byte separation.
  - For events: `S\t{wf}:{eid}\t{tag|ref|timer}` (no `\n`)
  - For adjacency: `S\t@edge:{parent}\t{child}` (no `\n`)
- Per the Lean-spec byte format (`SangDb.lean §3`), the wire for a kvlog record stays `S<TAB>key<TAB>value` (or `D<TAB>key`); the only thing that changes is that bytes are framed with `[len:u32 BE][crc32:u32 BE]` headers. An external reader that wants the raw lines uses `DurableStore::export_kvlog_lines(out_path)`.

### Open path
1. **Detect format**: read first 8 bytes.
   - If they decode as a valid sangdb-log frame (`decode_at` returns `Ok`) → **new format**, replay via `Log::read_from(0)`.
   - Else → **legacy format**, parse with `compat::KvlogReader`.
2. **Migration**: when legacy is detected, rewrite the file in new format atomically:
   - Build new file at `<path>.migrate.tmp`
   - Replay the legacy content into in-memory maps (same parse rules as the old store)
   - Write each line into the new file as a sangdb-log record (payload = line bytes)
   - fsync + rename old→old.bak + rename tmp→path + fsync parent dir
   - Reopen in new format and resume.

### Append / link
- `append(wf, ev)` formats `S\t{wf}:{eid}\t{tag|ref|timer}` (no `\n`) and calls `log.append(line_bytes)`.
- `link(parent, child)` formats `S\t@edge:{parent}\t{child}` (no `\n`) and calls `log.append(line_bytes)`.

### Fsync policy
- `GroupCommit { max_records: 256, max_bytes: 1 MiB }` — durable across process crashes (no per-record fsync cost), still survives power loss once per group.
- Rationale: the existing kvlog path never fsynced (broken), EveryRecord is too slow for a workflow engine that takes thousands of events/sec under load, and the production engine (bedrock) already uses group-commit semantics.
- Documented in module-level rustdoc.

### Export back to kvlog
- `pub fn export_kvlog_lines(&self, out_path: impl AsRef<Path>) -> std::io::Result<()>` — walk every record via `read_from(0)`, write each payload + a trailing `\n` to the output. Drops any un-synced records.

### What we DO NOT touch
- The in-memory `node` / `adj` maps and the `state` / `history` / `children` / `workflows` accessors — those are pure projections of the in-memory data and don't know what the durable format is.
- The legacy `.kvlog` extension.
- The API surface (signatures, return types).

## STEP 2 real cross-process test
- `cross_process_parent_tail.rs` example binary: spawn itself with `--child` arg, parent tails via `Log::tail`, child appends records, parent observes them, both sync, child exits.
- `cross_process_kill9.rs`: parent writes checkpoint, spawns child that appends a partial record (no fsync), child is killed -9. Parent reopens, torn tail dropped, earlier records intact.

## STEP 3 controls
- Three property checkers (R7 restart-survives, R8 no lost acked event, R9 torn tail dropped) run on the real `DurableStore` AND on three mutants:
  1. fsync skipped (override the policy)
  2. checkpoint ignored (fall back to cold scan only)
  3. compat migration drops a record
- Each is run on the real store and the three mutants — same checker code, different in-memory wiring.

## Bench
- Three sizes (1k / 10k / 100k) for open() and append(). 3 runs each, mean + spread.
- Baseline = current kvlog path. New = sangdb-log-backed path.

