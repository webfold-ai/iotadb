# Test plan: cross-source conflict resolution with citations

**Status: PLAN ONLY. No test code in this slice.** Draft PR, gates not run (the build box is
disk-gated today). Companion to `conflict-resolution.md`; read that first for the record shape.

Base: `origin/main` = `04037c3610581a2eee308e908a18b417f6459649`, read 2026-12-10.

- **Crate:** `iotadb` (the library package; this is not a server-face feature).
- **Integration tests:** `tests/conflict_resolution.rs`, public API only - the pattern is
  `tests/doctree_citation.rs`, whose header states the rule: the in-crate unit tests can pass while
  the public surface is still missing what an external caller needs, so the flow is tested from
  outside.
- **Unit tests:** `#[cfg(test)] mod tests` inside `src/memory/conflict.rs`, for the resolver's tie
  logic only.
- **Fixtures:** `tests/fixtures/conflict-resolution/seed.json` plus the four seeded documents it
  names. Data only: no `.rs`, nothing the gates compile.

## Seeds

`seed.json` is a manifest, not code. Each case names its documents, the claim metadata each record
carries (`claim.subject` / `claim.value`, via `MemoryRecord::with_metadata`,
`src/memory/mod.rs:208`), the recency coordinates (`session`, `turn`), the query, and the expected
outcome.

| case | document | source_id | session/turn | claim subject | value |
|---|---|---|---|---|---|
| `recency` | `01-beacon-charging.md` | `docs/design/beacon-charging.md` | 1 / 4 | `beacon.charge_time` | `2 hours` |
| `recency` | `02-beacon-4471.md` | `tickets/BEACON-4471.md` | 2 / 1 | `beacon.charge_time` | `90 minutes` |
| `tie` | `03-pairing-window-release-notes.md` | `release-notes/pairing.md` | 3 / 2 | `beacon.pairing_window` | `30 seconds` |
| `tie` | `04-pairing-window-runbook.md` | `runbooks/pairing.md` | 3 / 2 | `beacon.pairing_window` | `60 seconds` |

Both documents in a case are retrieved by that case's query (BM25 shares the words: beacon,
charge/charging, pairing, window). The quoted span in each document is an exact substring of the
file; the test computes `byte_range` with `text.find(quote)` at load time instead of storing a
hand-written offset, so the fixture cannot drift out of sync with the citation verifier.

## Expected answer shape

For `recency`:

```
AnswerReport {
  answer: Some(AnswerSpan { answer: <sentence from record 2>, record_id: Some(2), .. }),
  conflicts: [CitedConflict {
    subject: "beacon.charge_time",
    verdict: Resolved(Recency),
    sides: [side(record 2), side(record 1)],        // winner first
    citations: [cite(2), cite(1)],                  // both, always
  }],
}
```

For `tie`:

```
AnswerReport {
  answer: <the unresolved statement naming both sources>,   // never one side's sentence
  conflicts: [CitedConflict {
    subject: "beacon.pairing_window",
    verdict: Unresolved,
    sides: [side(record 3), side(record 4)],        // record-id order when unresolved
    citations: [cite(3), cite(4)],
  }],
}
```

## Tests, and the mutation each one pins

Each row states what a consumer sees if it regresses, and the specific mutation that must make the
test fail - a test that survives its mutation proves nothing.

| # | test | file | seeds | asserts | fails if (mutation) |
|---|---|---|---|---|---|
| T1 | `two_documents_that_disagree_return_one_answer_with_both_citations` | `tests/conflict_resolution.rs` | `recency` | exactly one `answer` (from record 2); one conflict with `rule = recency`, `winner = 2`, `loser = 1`; `citations.len() == 2` and both `verify` against their records' text | the conflict assembly is removed from the `Qa` arm (`src/memory/mod.rs:735-741`): the answer then carries one citation and no record |
| T2 | `removing_the_losing_document_removes_the_record_and_keeps_the_answer` | `tests/conflict_resolution.rs` | `recency`, then `store.retract(1)` (`src/memory/mod.rs:1040`) | after retract: `conflicts` is empty, `answer` text is byte-identical to T1's; `record(1)` still returns the retracted record (`:1248`) | the conflict set is persisted or cached instead of recomputed per query, or `is_searchable` (`:1126`) stops filtering retracted ids: the record survives the removal |
| T3 | `a_tie_with_no_rule_is_unresolved_not_picked` | `tests/conflict_resolution.rs` | `tie` | verdict `Unresolved`; both citations present; `answer` is not equal to either side's `AnswerSpan.answer`, and names both sources | the resolver falls back to `resolve_by_max` / `max_by_key` (`src/ontology/conflicts.rs:157`) or to the qa ranking (`src/memory/qa.rs:145`) on a tie: one side is silently returned |
| T4 | `every_citation_verifies_and_a_mutated_quote_does_not` | `tests/conflict_resolution.rs` | `recency` | for each citation `citation::verify` (`src/memory/citation.rs:325`) is `Ok`; after shifting `byte_range` by one byte it is `Err(TextMismatch)` | citations are built from the query or the hit index instead of the record text: verification fails |
| T5 | `agreement_across_documents_is_not_a_conflict` | `src/memory/conflict.rs` (unit) | two records, same subject, same value | no conflict record; `detect_conflicts` (`src/ontology/conflicts.rs:105`) returns empty | the divergence check (`diverges`, `:86`) is dropped: agreement is reported as a conflict |
| T6 | `a_superseded_document_is_not_a_conflict_side` | `tests/conflict_resolution.rs` | `recency` ingested so record 1 is superseded by record 2 (`MemoryOp::Supersede`, `src/memory/mod.rs:72`, variant at `:78`) | no conflict, because the store already decided; only the live record cites | `is_searchable` (`:1126`) is bypassed by reading records directly: the superseded pair resurfaces as a conflict |
| T7 | `resolve_reports_unresolved_on_equal_order_keys` | `src/memory/conflict.rs` (unit) | two sides with equal `(session, turn)` | `Verdict::Unresolved` | the max-then-check-others logic is replaced by `max_by_key`: the last maximal element wins |

T1-T4 and T6 are the acceptance receipt; T5 and T7 are the two mutations most likely to be introduced by a later refactor (a second detector, a `max_by_key` shortcut).

## What the box seat runs before any review

From `CONTRIBUTING.md`, on the build box, for the first code slice (none of it runs in this lane):

```sh
cargo fmt --check
cargo clippy -p iotadb --all-targets
cargo check --workspace --all-targets
cargo test --workspace --lib
cargo test -p iotadb --test conflict_resolution
```

`cargo test --workspace --lib` is the CI gate `CONTRIBUTING.md` names; the last line is the new
integration file. Expected counts cannot be stated before the tests exist and are not invented
here.
