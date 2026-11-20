# The review schema — the experiment-tracking schema, extended

The review records live in the **same schema** as the experiment records. This is an
extension, not a fork: one store, one set of faces, one writer.

## The five tracking faces, and the review faces beside them

| face | key | what it holds |
|---|---|---|
| run | `RunId` | the experiment: params, tags, status, lineage |
| attempt | `AttemptId` (`<run>#a<n>`) | one try at the run: status, attempt-scoped params |
| shard | `ShardId` (`<run>#s<n>`) | one partition of the run: status, record count |
| artifact | `ArtifactRef` | name, kind, size, and the `.chain` digest as the integrity column |
| metric | `(run, metric)` | the metric series |

and the review faces, added by this extension:

| face | key | what it holds |
|---|---|---|
| protocol | `<id>@v<n>` | every version of the pre-registration; the active one is the highest |
| report | `Report.id` | a document found by a search, and where it is in the flow |
| study | `Study.id` | the unit of analysis, and the reports that describe it |
| decision | `<round>:<reviewer>:<report>` | one reviewer's blinded call |
| arbitration | `<round>:<report>` | the third reviewer's call |
| appraisal | `<study>::<outcome>` | RoB 2 domains, and the overall judgement derived from them |
| grade | `<outcome>` | the GRADE certainty, and the reasons for every level |
| reference | `<citation key>` | a DOI, its year, and the evidence behind it |
| checklist | `<item 1..27>` | one PRISMA 2020 item and its evidence pointers |
| decision run | `<run id>` | a decision-endpoint run: endpoint, model string, suite, start |
| typed decision | `<run>:<question id>` | one typed answer: the chosen label, the probability map as delivered, the `cone_residual`, and the answer JSON **verbatim** |

`attempt` and `shard` did not exist before this extension; they are the two faces the
tracking schema names and the store did not yet carry.

## The rules the schema enforces

1. **The protocol is hashed and locked before any screening record exists.**
   `ReviewStore::record_decision` refuses while the protocol is unlocked
   (`ProtocolError::ScreeningBeforeLock`).
2. **A change after the lock is a new version, never an edit.**
   `ReviewStore::next_protocol_version` produces version *n+1*, unlocked; the locked version
   stays in the record with its hash. `verify_protocol` recomputes the hash and refuses a
   protocol whose bytes no longer match it.
3. **The flow is generated, never drawn.** `flow::flow` computes the counts from the records,
   and the identities it computes are asserted: `identified = removed + screened`,
   `screened = excluded + sought`, `sought = not_retrieved + assessed`,
   `assessed = excluded + included`.
4. **A record in flight stops the render.** An identified-but-unscreened report, an
   undecided screening, or an unarbitrated dispute makes the flow incomplete, and an
   incomplete flow does not render.
5. **The checklist is a gate.** All 27 PRISMA 2020 items must be recorded, must carry at least
   one evidence pointer, and every pointer must resolve inside the review
   (`protocol:`, `report:`, `study:`, `decision:`, `arbitration:`, `appraisal:`, `grade:`,
   `reference:`, `checklist:`, `artifact:`).
6. **Only blinded decisions count towards the kappa.** An unblinded second opinion is not an
   independent pair.
7. **The certainty is computed from the appraisal.** A RoB 2 `SomeConcerns` takes one level
   off the GRADE certainty, `High` takes two; the analyst's own downgrades and upgrades are
   applied on top and named.
8. **The citation gate fails closed.** Unverifiable, retracted, post-cutoff and DOI-less
   references reject the build.

## Where the records live

In iotadb, and only in iotadb:

- the record stream is committed to a `Lorelake` ref with `commit_indexed` / `append_indexed`
  and an `IndexInput::time` zone map over the record timestamps;
- the `.chain` checkpoint lives in its own ref beside the records (`<ref>.chain`) — the store's
  version of the intent agent's `.chain` sidecar — and the two are compared on every read;
- the whole lake is sealed with `seal_to_dir` and read back with `load_from_dir`.

The digest chain is the intent convention, reimplemented (the two live in different
repositories): `genesis = sha256("")`, `head' = sha256(head ‖ '\n' ‖ line_bytes)`, over the
**exact serialized bytes** of each record line.

The tables in `ReviewStore` are a **projection** of that stream, not a second store:
`ReviewStore::replay` rebuilds them from the records alone, and a test asserts the replayed
store equals the one that produced the records.

## MIGRATION

| old path | new path | note |
|---|---|---|
| `sangdb::experiment::ExperimentStore` | `iotadb::experiment::ExperimentStore` | unchanged; two faces added (`attempts`, `shards`) |
| — | `iotadb::review::ReviewStore` | the review records; a projection of one record stream |
| — | `iotadb::review::log` | the `.chain` digest column and the Lorelake persistence |
| `crates/intent/artifacts/*.chain` (peregrine-agent) | `iotadb::review::log` | the **convention** is reused, not the file: same genesis, same extension rule, same statuses (`Verified`, `LostTail`, `Diverged`) |

Nothing is migrated in place: the review records have no prior format. The intent
`artifacts/` layout is read as a convention only.

## The controls this is bound by

| control | how it is honoured |
|---|---|
| MIG-1 / MIG-4 (no new store; no `HashMap`/`Vec` as primary state) | one store — the iotadb lake; the tables are a projection of the record stream; `wirefold::Table` throughout |
| VERF-3 / VERF-6 | the numbers are computed and their identities asserted; a break is a located refusal (`GateError`, `LogError`), not a silent number |
| SEED-2 | no gradient, no autodiff: the flow is a fold over records, and the certainty is a rule over the appraisal |
| REG-1 | every claim carries its numbers: the flow's counts, the kappa per round, the certainty, and the gate's verdict |
| PRISMA 2020 | the 27-item checklist is machine-checked, and the report cannot render without it |

## The tests

| what | where |
|---|---|
| the flow's identities, the checklist gate, the incomplete-flow refusal | `src/review/flow.rs` |
| the kappa, the blinded-only rule, the arbiter | `src/review/screening.rs` |
| the RoB 2 aggregation, the GRADE downgrade | `src/review/appraisal.rs` |
| the fail-closed gate (unverifiable, retracted, post-cutoff, no DOI) | `src/review/citation.rs` |
| the chain, the seal/load round trip, the tamper and lost-tail detectors | `src/review/log.rs` |
| the PNG, the chart, the critic's refusal | `src/review/png.rs`, `src/review/writeup.rs` |
| the compiled PDF: the xref, the trailer, the image XObject, the metrics | `src/review/pdf.rs` |
| the typed decision records: the raw answer, the flagged row, the residual as a residual | `src/review/decision.rs` |
| the whole pipeline: records → lake → seal → load → report, and the tampered lake | `tests/review_pipeline.rs` |
