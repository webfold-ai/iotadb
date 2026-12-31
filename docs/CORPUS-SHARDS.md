# Corpusforge verified token shards → native and edge Hub

This is an opt-in consumer integration, not a replacement corpus format. Use Corpusforge's own verifier (the optional shard-sync tool or an equivalent wrapper that accepts `verify DIR`) and its exact token shard manifest and file names. Publish only explicitly reviewed manifest digests into a dedicated private SHA-256 Hub dataset. The native and edge Hub's pinned tree returns SHA-256 raw identities; compare those identities directly and stage only changed files. The source binding, manifest, changed/deleted paths commit atomically with the observed parent. Unchanged replay writes no payload and creates no commit. Does not interpret a Git SHA-1 OID as a raw SHA-256; arbitrary Hugging Face servers exposing Git trees require a separate path. The full local verification still reads every shard; no claim of delta-only source read I/O. Use immutable source dirs and valid scoped writer. The manifest approval implies review of referenced content.

```sh
python scripts/publish-corpus-shards.py --hub-origin "$HF_ENDPOINT" --dataset org/corpus \\
  --source-id corpus-v1 --directory SHARDS --verifier "$SHARD_SYNC" \\
  --reviewed-manifest-sha256 "$REVIEWED_SHA256" --approved-export
```

This is intentionally bounded at 256 edits, 5.8 MB estimated inline body and 64 MiB per shard. Large shard sets requiring multi-commit staging must use a future certified epoch flow; do not publish half a snapshot. No automatic external enrollment or deletion outside the dedicated repo.

The actual Corpusforge writer generated 8 token shard pairs (32 synthetic docs). Initial commit 4,197,055 B / 18 files, one changed source byte -> 526,660 B / 2 files incl manifest, replay zero. Native 352 ms initial / 71 ms delta / 35 ms replay; stock workerd 1,283 / 127 / 46 ms; OpenCompute-packaged workerd 964 / 135 / 40 ms. Exact initial and delta revision hashes matched across all three, and pinned original manifest plus zero-write restart replay were verified. Native uses previous #71 release binary, edge uses existing verified #72 build; no underlying storage code changed. Local Worker bindings are emulated, not managed billing. Results: [receipt](benchmarks/corpus-shards-20270101.json).
