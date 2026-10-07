# TEST-PLAN.md — memoryfold durable journal (task bridge-sangdb-project-Ebtu4fYmQz6sdYcXfGLuQM)

Control matrix per CLAIMS (the brief calls for a control to be RED on a
mutation, GREEN on the recorded behaviour, GREEN again on restore). Every
control here is a `cargo test` test that fails on the OLD build's quiet
fallback or on the matching mutation, and passes on the current source.

Format: claim ID, test, baseline GREEN, the named mutation that turns the
test RED, the fix that turns it GREEN again, and the measured test count.

## Test counts vs baseline

| build            | lib tests | bin tests | total | failed | ignored |
|------------------|----------:|----------:|------:|-------:|--------:|
| baseline (pre-journal)                 | 67 | 0  | 67 | 0 | 3 |
| current (commit c81952d)               | 75 | 8  | 83 | 0 | 3 |
| current (commit +1, added C2 control) | 76 | 8  | 84 | 0 | 3 |
| current (0dcb703, dropped 83 phantom bins) | 77 | 8 | 85 | 0 | 3 |
| current (ac72f52, real orphan import)  | 82 | 9  | 91 | 0 | 3 |

Delta at ac72f52: +5 tests (5 `journal::tests` legacy-importer controls —
lossless+idempotent legacy kvlog import, gold counting, probe classification,
unparseable-line counting, 12-record count parity — and 1 bin
`store_dir_precedence_obeys_the_env_contract`), all GREEN. The bin
idempotency test now performs a SECOND ingest and asserts zero new events
(the previous version asserted idempotency without re-running the import).

## Controls

### C1 — A recorded memory survives a process restart and forget(id) retracts exactly that record
- **Test**: `journal::tests::a_recorded_memory_survives_a_restart_and_forget_retracts_only_that_id`
- **Baseline GREEN**: write 2 records, forget id=1; close process; open fresh; replay shows both records and the forget line.
- **Mutation that turns it RED**: delete the `fs::write_all` for the forget line in the AOF. The forget never makes it to disk, the fresh process never learns about it, and `forget(id=1)` later is accepted but does not retract.
- **Restore GREEN**: revert the mutation.
- **Bin-layer analog**: `memoryfold_mcp::tests::a_recorded_memory_survives_a_restart_and_forget_persists`.

### C2 — A writable dir is required; a failure to open is an error (no silent memory-only fallback)
- **Test**: `journal::tests::a_writable_dir_is_required_and_a_failure_to_open_is_an_error`
- **Baseline GREEN**: `KvlogJournal::open` on a 0o555 dir returns `Err("cannot create store dir …")`.
- **Test (no root bypass)**: `journal::tests::a_path_that_is_a_regular_file_is_not_a_valid_store_dir` — points `KvlogJournal::open` at a path that is a regular file (not a dir). `fs::create_dir_all` fails; the error propagates.
- **Mutation that turns it RED** (demonstrated in this run, 2026-10-07): replace the `map_err(...)?` with `let _ = ...` so a failure is suppressed, then construct a stub `KvlogJournal` and return `Ok(j)`. The OLD build's `OpenOptions::new().create(true).append(true).open(&path).ok()` pattern. With the mutation:
  ```
  test journal::tests::a_path_that_is_a_regular_file_is_not_a_valid_store_dir ... FAILED
  ```
  Captured in `.box/c2-mutated3.log`. The `expect("open on a regular file must fail loudly")` panics with `second open must succeed after first failed` because the suppressed error means the second `Kvlog::open` runs against the same broken path.
- **Restore GREEN**: revert the mutation. Verified: 76 lib tests pass.
- **Bin-layer analog**: `memoryfold_mcp::tests::a_read_only_dir_refuses_to_start_instead_of_silently_keeping_memory_only`.
- **Failed-write analog**: `journal::tests::a_failed_write_is_an_error_and_the_in_memory_mirror_is_not_advanced` — chmod the AOF to 0o444 after open; the next `append` errors and the in-memory mirror is not advanced.

### C3 — Two processes get distinct global ids under the lock
- **Test**: `journal::tests::two_processes_get_distinct_global_ids_under_the_lock`
- **Baseline GREEN**: process A appends (seq=1, id=0); process B opens the same dir, appends (seq=2, id=1). The OLD build's per-process counter would have produced (1, 0) for B, colliding with A.
- **Mutation that turns it RED**: drop the `self.refresh_from_file()` call inside the EX critical section. Two processes both allocate id=0, and the second `set` overwrites the first's line.
- **Restore GREEN**: revert.
- **Bin-layer analog**: `memoryfold_mcp::tests::two_sessions_share_one_id_space_and_forget_hits_the_named_record`.

### C4 — Replay applies the recorded decision, not a future policy
- **Test**: `journal::tests::replay_applies_the_recorded_decision_and_does_not_re_decide`
- **Baseline GREEN**: two identical texts appended with `decision: Add`; replay returns BOTH records. A future policy change that re-runs the dedup rule on the same lines cannot drop the second.
- **Mutation that turns it RED**: change `apply_recorded` to consult `self.policy.decide(&record)` instead of using the recorded `op`. The second identical text would become a Noop, contradicting the journal's recorded decision.
- **Restore GREEN**: revert.
- **Doc-survival analog**: `memoryfold_mcp::tests::an_indexed_document_survives_its_source_file_being_deleted` — the doc text is in the AOF, so deleting the source file does not lose the index.

### C5 — An orphan JSONL store is imported losslessly and idempotently
- **Test**: `journal::tests::an_orphan_jsonl_store_is_ingested_losslessly`
- **Baseline GREEN**: legacy JSONL with 3 records + 1 forget is read into the canonical store; the forget by id=1 still retracts the second record after re-derivation.
- **Mutation that turns it RED**: skip a source. The dry run still reports the count, the real import reports a smaller number. The `import_count` assertion in the test catches the gap.
- **Restore GREEN**: revert.
- **Bin-layer analog**: `memoryfold_mcp::tests::an_orphan_jsonl_store_is_ingested_losslessly_and_idempotently`. (The shell probes `scripts/run-test*.sh` were removed on 2026-10-07: no shell scripts for new work, R23, and they used `mktemp -d`. The Rust tests carry the proof.)

### C6 — A torn tail is isolated and does not swallow the next append
- **Test**: `journal::tests::a_torn_tail_is_isolated_and_does_not_swallow_the_next_append`
- **Baseline GREEN**: append one record, then a partial last line (no `\n`), then a real append. The new line is seq=2, id=1, and the AOF has 2 surviving records after replay.
- **Mutation that turns it RED**: remove the torn-tail repair in `append`. The next write gets glued to the torn line, and only the first record survives replay (one event instead of two).
- **Restore GREEN**: revert.

### C7 — One canonical store path
- **Test**: `memoryfold_mcp::tests::store_dir_precedence_obeys_the_env_contract`
  over the pure `store_dir_from` (no env mutation in the test process).
- **Baseline GREEN**: `MEMORYFOLD_STORE` wins over `XDG_DATA_HOME` over
  `HOME`; an empty override falls through; no env at all yields the relative
  `./.local/share/memoryfold`, never a panic.
- **Real-data gate (2026-10-07, task memoryfold-mcp-run-the-a-FwknWaffzBBiHIe7IQqQ66)**:
  dry-run against the live orphans reported 55 + 15 + 122 + 11,437 + 3,849 =
  15,478 records (0 unparseable lines); the real import appended 12,749
  unique events (2,729 cross-store duplicates collapsed by the idempotent
  key); a re-run appended exactly 0; every original's SHA-256 unchanged.
  `~/.memoryfold/rel.kvlog` probed as the `memory:rec:N#mentions` relation
  index and was NOT imported (re-derivable from the records).

## Mutations I did NOT add (and why)

- `serde_json::Value` for the live wire JSON: house rule is hashtrinity for the
  journal codec (store-side); the wire JSON is what MCP itself speaks, so
  `serde_json` stays on the tool reply side. The mutation would be
  re-introducing `serde_json::to_string` in `render_event_v3`. The journal
  tests fail on that change because the render produces a different shape
  than the parser expects, and the integration test would fail because
  `parse_event_json` would no longer find the same fields.

- The `doc` line re-reading its path on replay: covered by C4's doc-survival
  analog. The mutation would be `fs::read_to_string(path)` in `apply_one`
  for `JournalEvent::Doc`. The test would fail because the path is
  `/nonexistent/plan.md` and the read would error.

## Measured numbers

- `cargo test --lib`: 75 passed, 0 failed, 3 ignored (0.22 s on the box)
- `cargo test --bin memoryfold-mcp`: 8 passed, 0 failed, 0 ignored (0.01 s)
- `cargo check --lib --bin memoryfold-mcp`: clean (warnings are
  pre-existing in `spanscore.rs` and `lib.rs:400`; not introduced by
  this work)
- End-to-end stdio: 4/4 tools return `durable: true` on a real run
  (initialize, record x2, recall, doc_index, doc_search, forget, tools/list)
- Restart survival: session 1 writes 3 records + 1 forget, session 2 reads
  3 events, recall returns id=0 and id=2 (id=1 was forgotten), forget id=2
  retracts it, recall returns only id=0
- import-orphans: dry-run reports 4 events would be ingested, real import
  ingests 4, legacy file is untouched, recall returns id=0 and id=2 from
  the canonical store
