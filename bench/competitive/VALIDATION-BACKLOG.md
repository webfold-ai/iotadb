# Validation backlog — DoD pillars that are owed, not done

1. **Lean theorem (Pillar 3), time-bucket fold** — ✅ **CLOSED 2026-09-30, VERIFIED**:
   `sanguine/proof/Runtime/SangTelemetry.lean` (sanguine main @ the VERIFIED commit)
   compiles clean against the built Substrate.Collapse oleans (mathlib dep chain,
   2203 targets). Axiom check: `bucket_fold_eq_naive` depends on NO axioms;
   `bucket_fold_order_free` [propext, Quot.sound]; `bucket_fold_incremental`
   [propext]. No sorryAx. C2's metrics-aggregation kernel is exactly-proven vs the
   naive group-by → the C2 row upgrades to `VERIFIED`.
2. **Wire adapters (Pillar 1, grounding)** — ✅ **CLOSED 2026-09-29**:
   `crates/iotadb-telemetry-wire` (in this repo's workspace) speaks Quickwit's
   `POST /api/v1/{index}/{ingest,search}` and VM's `/api/v1/import/prometheus` +
   `/api/v1/query` over iotadb's posting/column/Log faces. Pinned query subset
   implemented (AND-terms + needle full-text; max/count/rate-by/instant), 5/5 unit
   tests. Both-sides contract measurement DONE: C1 counts exact (4000/500/983,
   search 0.5–0.8ms, ACK=searchable 0.0s); C2 max/count EXACT (0.00e+00), rate
   ≤6.01e-03 (documented 1e-2 tolerance). Promotion into iotadb proper = release
   task, not a backlog item. remote_write protobuf remains optional.
3. **Provenance pairing** — ✅ **CLOSED 2026-09-29**: `scripts/verify-provenance.py`
   gates every raw result on a paired identity-carrying `.provenance.json`; current
   corpus passes. CI hook = run it after any results write.
4. **C4 native harness (Pillar 1, grounding)**: a compiled `sang` binary, run against
   `fixtures/authz_tuples.ndjson` via `Embeddediotadb`'s `reference-cli db rel write|check`, to
   produce the iotadb-side numbers RESULTS.md's C4 table currently marks UNMEASURED.
   Unlike item 2 above, this is not a wire-adapter gap — iotadb's native Check/Write/
   LookupResources API already exists (`src/client.rs`, `src/ontology/relationships.rs`);
   the missing piece is a build artifact in this harness environment.
5. **`contract_checks/check_authz.py` (Pillar 4, falsifiability)**: boolean parity on the
   3 planted checks + LookupResources set parity + write-then-check consistency, once
   item 4 exists to check against.
6. **C5 native catalog face, if ever built (Pillar 1)**: if a native iotadb
   lakehouse-catalog face is ever implemented (closing the gap CONTRACTS.md C5 documents),
   it needs its own Lean-proof obligation for any "exact parity" claim against Lakekeeper's
   commit semantics — not filed yet because the face itself doesn't exist. Filing a
   contract without an implementation to check would be exactly the kind of invented
   comparison this document's discipline forbids.
