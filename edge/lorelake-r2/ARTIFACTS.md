# Hub artifacts on Workers and OpenCompute

Choose **artifact-v1** for a dedicated, writable repository. It uses the Wirefold Wasm verifier and iotaDB Lorelake chunks and manifests. **read-v1** still serves existing operator-published refs. Changing modes does not migrate an existing repository.

```mermaid
flowchart TD
    SDK["HF client"] --> Gate["Caretaker or Nexus gateway"]
    Gate -->|Authorized commit| W["iotaDB artifact Worker"]
    SDK -->|Signed LFS PUT| W
    SDK -->|Optional Xet upload| X["Private Xet adapter"]
    X -->|Verified LFS transfer| W
    W --> V["Wirefold Wasm"]
    V --> R["R2 chunks and manifests"]
    R -->|Verified sizes and identities| D["SQLite Durable Object"]
    D -->|Atomic revision and head| H["Published snapshot"]
    H -->|Cold read| W
```

The product gateways translate both models and datasets to the existing internal dataset contract. Configure a separate deployment and bucket for each product, tenant and backing repository. The Worker supports private creation, preupload, basic LFS, conditional NDJSON commits, revisions, recursive root trees, HEAD, file downloads and single ranges. No native iotaDB process is needed for this storage path. Xet transfers still need the optional Python and hf_xet adapter. Standalone LFS works without that adapter. Full Git transport, global Xet deduplication and managed Cloudflare deployment are outside this qualification.

## Deploy privately

1. Build with `npm ci` and `sh build.sh`. Start from [wrangler.artifacts.toml](wrangler.artifacts.toml), select a fresh R2 bucket, set the exact two-component repository ID and configure an HTTPS blob origin. Keep workers.dev and preview URLs off.
2. Bind CONTENT and the SQLite LoreCoordinator as shown. Set three distinct secrets of 32–256 characters, IOTADB_HUB_TOKEN for reads, IOTADB_HUB_WRITER for writes and IOTADB_LFS_KEY for signed transfers. Keep the operator credential separate. Activate with IOTADB_MODE set to `single-bucket-v1` only after configuring the private ingress.
3. In [gateway setup](NATIVE-HUB.md), bind NATIVE_HUB to this Worker, set BLOB_ORIGIN equal to IOTADB_HUB_ORIGIN and use the repository reader and writer secrets in NATIVE_GRANTS. Keep `native:true` in the publication map. This selects the mutable API contract. Product and writer checks stay in the gateway. Expose only /hub-lfs/ to external transfer clients. Suppress URL logging and shared caches. The general operator API is unavailable in this mode.
4. For Xet or mirror ingestion set the adapter destination to the private Worker origin, writer to IOTADB_HUB_WRITER and blob to IOTADB_HUB_ORIGIN. Forward the signed transfer path without rewriting. A ticket lasts 900 seconds. Revoking a user does not recall a ticket or cached bytes. Use HTTPS, quota-limited staging and ingress limits.
5. On OpenCompute use the same module, secrets, R2-compatible binding and persistent SQLite Durable Object binding. Verify the actual deployment's storage, CPU, ingress size and subrequest limits before enabling writes. The test matrix uses the packaged workerd engine with local Miniflare bindings, not a live control plane.

## What stays invariant

| Boundary | Check |
|---|---|
| Xet to LFS | The adapter reconstructs ordered segments, verifies the Xet file hash, byte length and SHA-256, then obtains a scoped LFS action. |
| Transport to R2 | Stream into 4 MiB blocks independent of transport splits. Recheck existing chunks on deduplication. Require the declared byte count and SHA-256 before recording the artifact. |
| R2 to Lorelake | Wirefold BLAKE3 addresses chunks. The Wasm verifier checks the shared Lorelake version preimage. The coordinator checks all registered sizes. |
| Files to revision | Sort ASCII paths, serialize the native v1 file fields in order and omit false LFS flags. The revision is SHA-256 of the exact JSON. A version ID, Xet identity and Hub revision serve different purposes. |
| Staging to visibility | A synchronous SQLite transaction checks the generation, inserts the revision and moves main. A losing writer receives 409. The generation prevents an in-flight writer from winning after a pointer cycles back. |
| Replay | Cold downloads use the stored layout and reverify each touched chunk. The checksum of a full reconstruction must match the source. |

The critical durable state is **both** R2 and the coordinator database. Back them up together. There is no automatic catalog rebuild or cross-mode import. Failed transfers and losing publishers can leave unreachable chunks or receipts. Garbage collection is not included. The transfer bound is 512 MiB, with 4,000,000 bytes per inline file and a 6,000,000-byte commit body. The largest tested file was 128 MiB plus four bytes. Platform limits may be lower.

## Evidence and reproduction

Run from this directory on Linux with libz3, Python 3.12, httpx, huggingface_hub 1.26.0, hf-xet 1.8.2, Git LFS and Node 24. Point CARETAKER_HUB and NEXUS_HUB to the absolute deploy/hub/worker.mjs files from Caretaker #158 and Nexus #186. OPENCOMPUTE_WORKERD selects the packaged binary.

```sh
npm ci
sh build.sh
cargo test --locked --lib
npm test
python proofs/check.py
sh tests/artifact-matrix.sh > rerun.jsonl
npx wrangler deploy --config wrangler.artifacts.toml --dry-run
```

[SMT obligations](proofs/artifact.smt2) model arbitrary integer interval splits, output positions, publication guards and head generations. Six negated properties are unsatisfiable. Two defective alternatives admit witnesses. This proves the arithmetic and transaction model under ordered gap-free layouts, correct byte identities and atomic storage. It does not verify the JavaScript, Rust compiler, hash functions, Xet decoder or platform implementation.

[Contract tests](tests/artifact-contract.py) exercise competing writes, wrong credentials, truncated and reordered transfers, idempotent receipts, missing blobs, malformed edits, cold restart, an empty-storage control and ranges crossing a block boundary. The [matrix](artifact-results.jsonl) compares actual stock client outputs to the committed [native fixtures](native-results.jsonl). It records the Worker, Wasm and executable digests. Times are single loopback observations. Upload timing covers create_commit, read timing includes metadata and local verification. Restart verification and git-lfs smudge are separate. The product checks and public upstream are fixtures. Storage and HTTP transfers run locally through workerd. No production billing or latency is inferred.
