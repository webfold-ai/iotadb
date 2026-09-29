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
