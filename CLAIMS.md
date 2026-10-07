# CLAIMS.md — memoryfold durable journal claims

Webfold-view CLAIMS format. Each claim is a tested behaviour, with the
control that proves the OLD build is wrong and the current build is right,
and the source of truth (file:line).

## C1 — A recorded memory survives a process restart
- **Old behaviour**: the JSONL journal was optional; if `MEMORYFOLD_STORE`
  was unset or unwritable, `OpenOptions::new().create(true).append(true).open(&path).ok()`
  returned `None` and every record succeeded in memory only.
- **Current behaviour**: `KvlogJournal::open` requires a writable
  `<dir>/memoryfold.kvlog`; the lock + write + fsync happen under
  `flock(LOCK_EX)`; a refusal is an `Err` that the mcp server propagates
  to the tool reply as `isError: true`.
- **Control**: `journal::tests::a_recorded_memory_survives_a_restart_and_forget_retracts_only_that_id`
  (C1 of TEST-PLAN.md) — restart-survival test with assert on seq+id.
- **Source of truth**: `src/journal.rs:267` (the `append` critical section
  with EX lock + `aof.set` + `fsync_handle.sync_data`).

## C2 — Silent memory-only fallback is impossible
- **Old behaviour**: `server.journal = OpenOptions::new().create(true).append(true).open(&path).ok();`
  allowed the server to start with `journal: None` and pretend every
  write succeeded. The reply did not say so.
- **Current behaviour**: `Server::open` returns `Err(...)` if the journal
  cannot be opened; the mcp server's `main` exits with code 2 unless
  `MEMORYFOLD_EPHEMERAL=1` is set. The reply ALWAYS carries
  `"durable": true` only after the line is fsynced, or `"durable": false`
  with `"warning": "EPHEMERAL store: ..."` if the operator chose that mode.
- **Control**: `journal::tests::a_writable_dir_is_required_and_a_failure_to_open_is_an_error`
  and `memoryfold_mcp::tests::a_read_only_dir_refuses_to_start_instead_of_silently_keeping_memory_only`.
- **Source of truth**: `src/bin/memoryfold_mcp.rs:107` (Server::open),
  `src/bin/memoryfold_mcp.rs:560` (startup refusal), every tool handler
  sets `durable: self.durable()` on its reply.

## C3 — Ids are global across processes
- **Old behaviour**: each process loaded the journal, set its own
  `next_id = records.len()`, and ignored what other processes wrote. Two
  processes could both assign id=0 and silently collide.
- **Current behaviour**: `KvlogJournal::open` reads the highest `id` from
  the AOF; every `append` re-reads the AOF under the EX lock and
  allocates from the highest seen. A `forget {id}` lines address the
  same record in every session.
- **Control**: `journal::tests::two_processes_get_distinct_global_ids_under_the_lock`
  and `memoryfold_mcp::tests::two_sessions_share_one_id_space_and_forget_hits_the_named_record`.
- **Source of truth**: `src/journal.rs:204` (`refresh_from_file`
  computes `next_id = max_id + 1` if any id was seen, else 0);
  `src/journal.rs:319` (the EX critical section re-reads before allocating).

## C4 — Replay applies the recorded decision, not the current policy
- **Old behaviour**: v1 JSONL lines had no `decision` field; replay
  re-ran the dedup policy and could change the canonical state if the
  policy changed. A future "fix" to the policy would silently rewrite
  history.
- **Current behaviour**: v3 lines carry `id`, `decision` (`add` /
  `supersede` / `noop`) and `supersedes`; replay applies exactly that.
  A future policy change cannot rewrite the journal.
- **Control**: `journal::tests::replay_applies_the_recorded_decision_and_does_not_re_decide`.
- **Source of truth**: `src/journal.rs:268` (the v3 codec in
  `render_event_v3`); `src/lib.rs:467` (`apply_recorded` uses the
  recorded op, not the policy).

## C5 — Orphan stores are importable losslessly
- **Old behaviour**: the JSONL store was the only store, and it was
  fragmented across `~/.local/share/memoryfold/store.jsonl`,
  `~/.webfold/memory.kvlog`, `~/projects/webfold-coding-agent/--repo/.webfold/memory.kvlog`,
  and per-worktree files. Recall saw only one of them.
- **Current behaviour**: `memoryfold-mcp import-orphans` discovers the
  legacy JSONL files and the orphan `.webfold/memory.kvlog` files via
  the A7 list, ingests them into the canonical `.kvlog`, and reports
  per-source counts. The originals are NEVER modified. The operation is
  idempotent: a re-run adds zero events.
- **Control**: `journal::tests::an_orphan_jsonl_store_is_ingested_losslessly`
  and `memoryfold_mcp::tests::an_orphan_jsonl_store_is_ingested_losslessly_and_idempotently`.
- **Source of truth**: `src/bin/memoryfold_mcp.rs:611` (`run_import_orphans`);
  `src/bin/memoryfold_mcp.rs:633` (`discover_orphan_stores`).

## C6 — A torn tail does not swallow the next append
- **Old behaviour**: a crash mid-`writeln!` left a partial last line;
  replay silently dropped it (acceptable) but the next writer's first
  line was sometimes glued to the torn line (catastrophic — that glued
  line had a single `S\t...` prefix that the parser could not split).
- **Current behaviour**: every `append` reads the last byte of the AOF;
  if it is not `\n`, the writer appends `\n` and fsyncs before writing
  the new line. The torn line is terminated cleanly; the new line
  starts on its own row.
- **Control**: `journal::tests::a_torn_tail_is_isolated_and_does_not_swallow_the_next_append`.
- **Source of truth**: `src/journal.rs:283` (the torn-tail repair inside
  the EX critical section).

## C7 — One canonical store path; one crate
- **Old behaviour**: A7's fragmentation list — five incompatible
  memory stores scattered across `~/.local/share/memoryfold`,
  `~/.webfold/`, `~/projects/webfold-coding-agent/--repo/`, and
  per-worktree `.webfold/memory.kvlog` files. `~/projects/webfold-coding-agent/--repo/.webfold/memory.kvlog`
  is a directory literally named `--repo`: a CLI flag parsed as a path.
- **Current behaviour**: the canonical store is `<dir>/memoryfold.kvlog`
  with `<dir>` = `$MEMORYFOLD_STORE` (override) or
  `$XDG_DATA_HOME/memoryfold` / `~/.local/share/memoryfold`. The
  `import-orphans` subcommand folds the A7 list into it. One crate
  (no second store, no second crate, per R22).
- **Control**: `journal::tests::store_dir_precedence_obeys_the_env_contract`
  (bin layer) over the pure `store_dir_from` — `MEMORYFOLD_STORE` wins, empty
  values fall through, XDG then HOME defaults, no-env relative fallback. The
  real orphan import ran against the live stores on 2026-10-07 (task
  memoryfold-mcp-run-the-a-FwknWaffzBBiHIe7IQqQ66): 15,478 records parsed,
  12,749 unique events appended, a re-run added 0, all originals' SHA-256
  unchanged.
- **Source of truth**: `src/bin/memoryfold_mcp.rs:36` (`store_dir`).

## C8 — JSON is rendered with the hashtrinity codec
- **Old behaviour**: `serde_json::Value` for the AOF lines.
- **Current behaviour**: the live path uses
  `hashtrinity::codec::render_surface(Surface::Json)` /
  `parse_surface(Surface::Json)`. The wire JSON still uses serde_json
  because that is what MCP itself speaks. House rule (from the brief)
  applies to journal durability, not to the wire.
- **Control**: covered by every journal test that parses back the lines
  it wrote. The serde_json path would produce a different shape and the
  parse would fail.
- **Source of truth**: `src/journal.rs:557` (render) and
  `src/journal.rs:649` (parse).

## C9 — `doc` lines carry the text
- **Old behaviour**: a `doc` line with a `path` re-read the file at
  replay. If the file moved, changed, or the machine was reinstalled,
  the PageIndex doc tree silently disappeared.
- **Current behaviour**: a `doc` line carries the text in the AOF
  value; the path is provenance only. Re-indexing the same `doc_id`
  writes a new `doc` line; replay replaces the in-memory tree.
- **Control**: `journal::tests::a_doc_line_carries_the_text_and_replay_does_not_re_read_a_path`
  and `memoryfold_mcp::tests::an_indexed_document_survives_its_source_file_being_deleted`.
- **Source of truth**: `src/journal.rs:430` (the v3 `doc` codec).

## Summary

| claim | test                                                | status   |
|-------|-----------------------------------------------------|----------|
| C1    | survival across restart                             | GREEN    |
| C2    | fail-closed on unwritable store                     | GREEN    |
| C3    | two processes get distinct global ids               | GREEN    |
| C4    | replay applies the recorded decision                | GREEN    |
| C5    | orphan import is lossless and idempotent            | GREEN    |
| C6    | torn tail is isolated, next append not swallowed    | GREEN    |
| C7    | one canonical path, one crate                       | GREEN    |
| C8    | hashtrinity codec on the journal wire               | GREEN    |
| C9    | doc text in the journal, not re-read from path      | GREEN    |
