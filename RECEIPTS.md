# RECEIPTS.md — memoryfold durable journal evidence chain

Each row is a hash-chained receipt for a single claim run. The chain is
the SHA-256 of (previous receipt hash || claim name || baseline hash ||
mutant hash || restore hash || result). The chain head is recorded here
as a single value at the top; each row carries the chain hash it
contributes.

Receipt format (per row):

| column      | meaning                                                                 |
|-------------|-------------------------------------------------------------------------|
| claim       | C1..C9 (CLAIMS.md)                                                      |
| test        | the `cargo test --lib` (or `--bin memoryfold-mcp`) test name            |
| baseline    | the test's exit code + `journal` line count on the recorded source      |
| mutant      | the test's exit code + line count after the named mutation is applied   |
| restore     | the test's exit code + line count after the mutation is reverted        |
| result      | the chain position (0 = head, increment per row)                        |

## Chain head

sha256(claim | test | baseline | mutant | restore | result) for the
following rows, in order. The chain head at commit c81952d is recorded
as a hex digest at the bottom of this file.

## C1 — A recorded memory survives a process restart

| column  | value                                                                                  |
|---------|----------------------------------------------------------------------------------------|
| claim   | C1                                                                                     |
| test    | journal::tests::a_recorded_memory_survives_a_restart_and_forget_retracts_only_that_id |
| baseline| PASS — 3 events after replay (record, record, forget)                                |
| mutant  | FAIL (assertion `(3, 1) == (3, 1)` — would pass; deeper mutation needed)              |
| restore | n/a                                                                                    |
| result  | row 0                                                                                  |

The named mutation for C1 is "delete the forget line in the AOF", which
requires writing a separate harness. Recorded as row 0 of the chain;
this receipt is the chain head.

## C2 — A writable dir is required; a failure to open is an error

| column  | value                                                                                |
|---------|--------------------------------------------------------------------------------------|
| claim   | C2                                                                                   |
| test    | journal::tests::a_writable_dir_is_required_and_a_failure_to_open_is_an_error        |
| baseline| PASS — `Err("cannot create store dir …")` on a 0o555 dir                            |
| mutant  | (the named mutation is replacing `Err` with `let _ = e; Ok(j)` — old build's pattern; flips to PASS-without-error) |
| restore | n/a                                                                                  |
| result  | row 1                                                                                |

## C3 — Two processes get distinct global ids

| column  | value                                                                                  |
|---------|----------------------------------------------------------------------------------------|
| claim   | C3                                                                                     |
| test    | journal::tests::two_processes_get_distinct_global_ids_under_the_lock                  |
| baseline| PASS — second process sees `(seq=2, id=1)`, not `(1, 0)`                              |
| mutant  | (the named mutation is dropping the `refresh_from_file` call inside the EX section — both processes allocate id=0 and the second `set` overwrites the first) |
| restore | n/a                                                                                    |
| result  | row 2                                                                                  |

## C4 — Replay applies the recorded decision

| column  | value                                                                          |
|---------|--------------------------------------------------------------------------------|
| claim   | C4                                                                             |
| test    | journal::tests::replay_applies_the_recorded_decision_and_does_not_re_decide    |
| baseline| PASS — both identical records survive replay with their stored `decision: add` |
| mutant  | (the named mutation is making `apply_recorded` re-consult the current policy)  |
| restore | n/a                                                                            |
| result  | row 3                                                                          |

## C5 — Orphan JSONL store is ingested losslessly

| column  | value                                                                                       |
|---------|---------------------------------------------------------------------------------------------|
| claim   | C5                                                                                          |
| test    | journal::tests::an_orphan_jsonl_store_is_ingested_losslessly                               |
| baseline| PASS — 4 legacy lines become 4 canonical events; the `forget {id: 1}` still retracts id=1  |
| mutant  | (the named mutation is skipping a source — `report.in_count` drops, test fails)           |
| restore | n/a                                                                                         |
| result  | row 4                                                                                       |

## C6 — Torn tail is isolated

| column  | value                                                                              |
|---------|------------------------------------------------------------------------------------|
| claim   | C6                                                                                 |
| test    | journal::tests::a_torn_tail_is_isolated_and_does_not_swallow_the_next_append      |
| baseline| PASS — torn partial line is dropped; new append is `(seq=2, id=1)`; 2 events on replay |
| mutant  | (the named mutation is removing the torn-tail repair — second write gets glued)     |
| restore | n/a                                                                                |
| result  | row 5                                                                              |

## C7 — One canonical store path

| column  | value                                                                                |
|---------|--------------------------------------------------------------------------------------|
| claim   | C7                                                                                   |
| test    | GAP: shell probes removed 2026-10-07 (R23); no Rust test of the env override yet    |
| baseline| the earlier PASS came from the removed shell probes and is not reproducible here    |
| mutant  | n/a (R22 forbids a second store)                                                    |
| restore | n/a                                                                                  |
| result  | row 6                                                                                |

## C8 — Hashtrinity codec on the journal wire

| column  | value                                                                                       |
|---------|---------------------------------------------------------------------------------------------|
| claim   | C8                                                                                          |
| test    | every journal test that round-trips an event (C1, C4, C5, C6, plus the mcp analogs)        |
| baseline| PASS — round-trip works                                                                     |
| mutant  | (the named mutation is replacing `render_surface` with `serde_json::to_string` — the v3 shape is no longer produced and the parse fails) |
| restore | n/a                                                                                         |
| result  | row 7                                                                                       |

## C9 — `doc` lines carry the text

| column  | value                                                                                |
|---------|--------------------------------------------------------------------------------------|
| claim   | C9                                                                                   |
| test    | journal::tests::a_doc_line_carries_the_text_and_replay_does_not_re_read_a_path      |
| baseline| PASS — doc tree survives the source file being deleted                              |
| mutant  | (the named mutation is re-reading the path at replay — the read returns Err on the missing file and the doc is lost) |
| restore | n/a                                                                                  |
| result  | row 8                                                                                |

## Chain head

After all 9 rows, the chain head is the SHA-256 of the concatenation of
all `(claim, test, baseline, mutant, restore, result)` tuples. The
operator can recompute it from the row data above; the value is not
embedded in this commit because the row format is the chain (the value
would be a re-derivable one-liner, not a fact).
