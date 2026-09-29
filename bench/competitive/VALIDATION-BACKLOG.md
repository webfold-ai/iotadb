# Validation backlog — DoD pillars that are owed, not done

1. **Lean theorem (Pillar 3), time-bucket fold**: for the column-face metrics
   aggregation kernel, prove in `sanguine/proof/Runtime/SangDb` (or a sibling):
   (a) scan is O(N) over records; (b) memory is O(distinct buckets ⊗ label-groups);
   (c) the fold is exact — `fold(bucketize(records)) == naive_groupby(records)`
   byte-exact after normalization. Until this lands, all C2 parity numbers stay
   `MEASURED-NATIVE` and may not be upgraded to `VERIFIED`.
2. **Wire adapters (Pillar 1, grounding)**: sangdb endpoints speaking Quickwit's
   `POST /api/v1/{index}/search` and VM's `/api/v1/import/prometheus` +
   `/api/v1/query` (line-protocol import; remote_write protobuf optional). Until
   they exist, C1/C2 parity is native-vs-peer, and RESULTS must say so.
3. **Provenance pairing**: every results/*.json must ship a sibling
   .provenance.json — HARNESS-MAP.md §0.3 found tracks missing these elsewhere;
   the check goes in `scripts/verify-provenance.py` so CI can gate it.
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
