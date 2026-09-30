# Validation backlog — DoD pillars that are owed, not done

1. **Lean theorem (Pillar 3), time-bucket fold** — **STATEMENT LANDED, BUILD PENDING**:
   `sanguine/proof/Runtime/SangTelemetry.lean` (committed to sanguine main) states
   `bucket_fold_order_free`, `bucket_fold_eq_naive`, and `bucket_fold_incremental` —
   all riding `Substrate/Collapse`'s streaming law, no new machinery. Bounds stated
   (O(N) scan, O(distinct buckets) memory, structural from the fold). **Blocked on**:
   `lake build` in the proofs checkout (requires building the mathlib oleans — hours,
   one command, not yet run). C2 numbers stay `MEASURED-WIRE` (not `VERIFIED`) until
   that build passes with 0 axioms.
2. **Wire adapters (Pillar 1, grounding)** — ✅ **CLOSED 2026-09-29**:
   `crates/sangdb-telemetry-wire` (in this repo's workspace) speaks Quickwit's
   `POST /api/v1/{index}/{ingest,search}` and VM's `/api/v1/import/prometheus` +
   `/api/v1/query` over sangdb's posting/column/Log faces. Pinned query subset
   implemented (AND-terms + needle full-text; max/count/rate-by/instant), 5/5 unit
   tests. Both-sides contract measurement DONE: C1 counts exact (4000/500/983,
   search 0.5–0.8ms, ACK=searchable 0.0s); C2 max/count EXACT (0.00e+00), rate
   ≤6.01e-03 (documented 1e-2 tolerance). Promotion into sangdb proper = release
   task, not a backlog item. remote_write protobuf remains optional.
3. **Provenance pairing** — ✅ **CLOSED 2026-09-29**: `scripts/verify-provenance.py`
   gates every raw result on a paired identity-carrying `.provenance.json`; current
   corpus passes. CI hook = run it after any results write.
4. **C4 native harness (Pillar 1, grounding)**: a compiled `sang` binary, run against
   `fixtures/authz_tuples.ndjson` via `EmbeddedSangDb`'s `sang db rel write|check`, to
   produce the sangdb-side numbers RESULTS.md's C4 table currently marks UNMEASURED.
   Unlike item 2 above, this is not a wire-adapter gap — sangdb's native Check/Write/
   LookupResources API already exists (`src/client.rs`, `src/ontology/relationships.rs`);
   the missing piece is a build artifact in this harness environment.
5. **`contract_checks/check_authz.py` (Pillar 4, falsifiability)**: boolean parity on the
   3 planted checks + LookupResources set parity + write-then-check consistency, once
   item 4 exists to check against.
6. **C5 native catalog face, if ever built (Pillar 1)**: if a native sangdb
   lakehouse-catalog face is ever implemented (closing the gap CONTRACTS.md C5 documents),
   it needs its own Lean-proof obligation for any "exact parity" claim against Lakekeeper's
   commit semantics — not filed yet because the face itself doesn't exist. Filing a
   contract without an implementation to check would be exactly the kind of invented
   comparison this document's discipline forbids.
