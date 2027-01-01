# Hub artifacts on Workers and OpenCompute

Choose **artifact-v1** for a dedicated, writable repository. It uses the Wirefold Wasm verifier and iotaDB Lorelake chunks and manifests. **read-v1** still serves existing operator-published refs. Changing modes does not migrate an existing repository.

```mermaid
flowchart TD
    SDK["HF client"] --> Gate["Caretaker or Nexus gateway"]
    Gate -->|Authorized commit| W["iotaDB artifact Worker"]
    SDK -->|Signed LFS PUT| W
    SDK -->|Xet frames| X["Worker Xet codec"]
    X -->|Verified bytes| W
    W --> V["Wirefold Wasm"]
    V --> R["R2 chunks and manifests"]
    R -->|Verified sizes and identities| D["SQLite Durable Object"]
    D -->|Atomic revision and head| H["Published snapshot"]
    H -->|Cold read| W
```

The product gateways default to the existing dataset contract. For a new model repository set nativeKind to model in the publication and IOTADB_HUB_KIND to models on the Worker. This selects separate Durable Object state and scoped transfer signatures. Changing the kind does not migrate data. Configure a separate deployment and bucket for each product, tenant and backing repository. The Worker supports private creation, preupload, basic LFS, conditional NDJSON commits, revisions, recursive root trees, HEAD, file downloads and single ranges. No native iotaDB process is needed for this storage path. The Worker implements Xet directly in Rust/Wasm and JavaScript. Basic LFS remains available with Xet disabled. Git smart HTTP uses a separate private forge binding. The managed Cloudflare results below cover a previous build.

## Deploy privately

1. Build with `npm ci` and `sh build.sh`. Start from [wrangler.artifacts.toml](wrangler.artifacts.toml), select a fresh R2 bucket, set the exact two-component repository ID and configure an HTTPS blob origin. Keep workers.dev and preview URLs off.
2. Bind CONTENT and the SQLite LoreCoordinator as shown. Set three distinct secrets of 32–256 characters, IOTADB_HUB_TOKEN for reads, IOTADB_HUB_WRITER for writes and IOTADB_LFS_KEY for signed transfers. Keep the operator credential separate. Activate with IOTADB_MODE set to `single-bucket-v1` only after configuring the private ingress.
3. In [gateway setup](NATIVE-HUB.md), bind NATIVE_HUB to this Worker, set BLOB_ORIGIN equal to IOTADB_HUB_ORIGIN and use the repository reader and writer secrets in NATIVE_GRANTS. Keep `native:true` in the publication map. This selects the mutable API contract. Product and writer checks stay in the gateway. For basic LFS expose only /hub-lfs/ to external transfer clients. Suppress URL logging and shared caches. The general operator API is unavailable in this mode.
4. For optional external adapter or mirror ingestion set the adapter destination to the private Worker origin, writer to IOTADB_HUB_WRITER and blob to IOTADB_HUB_ORIGIN. Forward the signed transfer path without rewriting. A ticket lasts 900 seconds. Revoking a user does not recall a ticket or cached bytes. Use HTTPS, quota-limited staging and ingress limits.
5. On OpenCompute use the same module, secrets, R2-compatible binding and persistent SQLite Durable Object binding. Verify the actual deployment's storage, CPU, ingress size and subrequest limits before enabling writes. The test matrix uses the packaged workerd engine with local Miniflare bindings, not a live control plane.

## Enable the Worker Xet transport

Bind XET_ISSUER to the same Worker as NATIVE_HUB. Set XET_ORIGIN to BLOB_ORIGIN. Use one independent random secret of 32–256 characters for gateway XET_KEY and Worker IOTADB_XET_KEY. Set IOTADB_XET_KIND to the external product kind (models or datasets). For a native model namespace also set gateway XET_NATIVE_KIND to model. The gateway defaults to dataset and withholds Xet for a mismatched namespace.

Keep /token/ and /read/ private. Allow POST /v1/xorbs/default/{hash}, /v1/shards and /v2/shards, GET /v2/reconstructions/{hash} and /xet-parts/ with signed paths. Preserve Authorization and Range. The v2 shard endpoint returns a terminal NDJSON result after verification. Unsupported xorb grants return 404 for direct v1 xorb upload. Configure an R2 lifecycle rule to expire only xet-staging/ after one day. Tickets last 15 minutes. Limit staging traffic and concurrent uploads at ingress. An abandoned upload can otherwise consume storage indefinitely.

The [codec](src/xet.rs) decodes raw, LZ4 and byte-grouped LZ4 frames and computes Xet identities using Gearhash boundaries and the Xet BLAKE3 tree. The Worker bounds decoded xorbs at 72 MiB and shard requests at 8 MiB. It validates the ordered file recipe and both file hashes before registering the artifact. Every accepted shard requires both file and xorb bookends, all segment range stamps, reserved fields, canonical xorb headers and exact chunk hashes, lengths and offsets. The parser accepts minimal shards, streaming footers and full indexed MDB shards following [the upstream serialization](https://github.com/huggingface/xet-core/blob/2e226f85f16214b4eccc7ebb02a0e88cd9fcc908/xet_core_structures/src/metadata_shard/shard_format.rs). It checks the 200-byte footer, section locations, counters, byte totals and exact EOF. File, xorb and chunk tables must be sorted by unsigned little-endian truncated hash. Each target must be present exactly once, including when truncated keys collide. Only unkeyed upload metadata with zero creation time and zero or maximum expiry is accepted. Local cache timestamps, keyed lookup tables, partial indexes and unknown extensions are rejected. The streaming eligibility bit is allowed on verified file starts. The coordinator stores reconstruction metadata for files ingested with Xet enabled, including LFS uploads. Downloads encode uncompressed frames from verified R2 blocks on demand. Older files without metadata continue over LFS.

## Cross-session Xet reuse

These settings apply to the artifact Worker. The optional native Python
adapter retains its separate v1 upload protocol and limits.

Set IOTADB_XET_DEDUP to repository and allow GET /v1/chunks/default/{hash}
on the Xet origin. Leave the setting absent for session-only uploads.
Use a dedicated bucket per authorization domain. The discovery index admits
file starts and eligible chunk hashes only after the shard has passed file
verification. A write grant can retrieve an xorb-only shard and reuse the
referenced pages for this session. Readers cannot query discovery. Writers
must be trusted to see the repository's entire content. Keep this mode for repositories with separate access policies.

For cross-repository reuse, bind a dedicated R2 bucket as XET_POOL on each
participating Worker and set IOTADB_XET_DEDUP to shared. Keep CONTENT,
COORDINATOR and issuer secrets separate for every repository. **Every writer
in this pool must be permitted to read every member repository.** A writer
who knows a chunk hash can learn its containing xorb and reuse its content.
Never mix tenants or unequal read grants. Membership is configured by bucket
binding, never by client input. Use a fresh pool when the trust boundary
changes. Removing a binding cannot recall data already copied to a member.
A missing pool binding disables shared discovery.

```mermaid
flowchart TD
  A["Repository A writer"] --> W["A verifies shard"]
  W --> P["Shared R2 pages and lookup index"]
  W --> RA["A content and coordinator"]
  B["Repository B writer"] --> X["B checks its own grant"]
  X --> P
  P --> R["B verifies ranges and both identities"]
  R --> RB["B content and coordinator"]
```

Enabling this stores additional permanent Wirefold pages and indexes under
xet-dedup/ in repository mode or xet-pool/v1/ in shared mode. The staging expiry does not delete them. Aborted sessions can
leave unreferenced pages. Apply quotas before enabling and account for the
extra storage. There is no automatic garbage collector. Existing artifacts
require a new verified upload to populate this index.

A 513 MiB plus four byte repeated-pattern model exposed a client failure
when later reconstruction ranges received the entire file plan. The Worker
now selects overlapping chunks and supplies the initial byte offset. Reproduce
with `sh tests/large-xet.sh` using the variables below. These are synthetic
local transfers. They are separate from the 12 standard matrix cases and the
older managed QA measurements. See [large-file receipts](large-results.jsonl)
and [deduplication tests](proofs/README.md).
The current single-run uploads took 48.09 s on stock and 154.41 s on the
OpenCompute binary. Host memory pressure coincided with the second run.
Use these observations for correctness, not an engine speed ranking.

## What stays invariant

| Boundary | Check |
|---|---|
| Xet to Wirefold | Reconstruct ordered segments, verify Xet identity, size and SHA-256, then share the LFS artifact layout. |
| Transport to R2 | Stream into 4 MiB blocks independent of transport splits. Recheck existing chunks on deduplication. Require the declared byte count and SHA-256 before recording the artifact. |
| R2 to Lorelake | Wirefold BLAKE3 addresses chunks. The Wasm verifier checks the shared Lorelake version preimage. The coordinator checks all registered sizes. |
| Files to revision | Sort ASCII paths, serialize the native v1 file fields in order and omit false LFS flags. The revision is SHA-256 of the exact JSON. A version ID, Xet identity and Hub revision serve different purposes. |
| Staging to visibility | A synchronous SQLite transaction checks the generation, inserts the revision and moves main. A losing writer receives 409. The generation prevents an in-flight writer from winning after a pointer cycles back. |
| Replay | Cold downloads use the stored layout and reverify each touched chunk. The checksum of a full reconstruction must match the source. |

The critical durable state is **both** R2 and the coordinator database. Back them up together. There is no automatic catalog rebuild or cross-mode import. Failed transfers and losing publishers can leave unreachable chunks or receipts. Garbage collection is not included. The Worker transfer bound is 768 MiB per file and per shard, with 4,000,000 bytes per inline file and a 6,000,000-byte commit body. The largest tested file was 513 MiB plus four bytes. Platform limits may be lower.

## Evidence and reproduction

See [Xet verification](proofs/README.md) for Charon, Aeneas, Lean, Hegel, proptest and the Everystate and TLC publication checks.

Run from this directory on Linux with libz3, Python 3.12, httpx, huggingface_hub 1.26.0, hf-xet 1.8.2, Git LFS and Node 24. Point CARETAKER_HUB and NEXUS_HUB to the absolute deploy/hub/worker.mjs files from Caretaker #158 and Nexus #186. OPENCOMPUTE_WORKERD selects the packaged binary.

```sh
npm ci
sh build.sh
cargo test --locked --lib
npm test
python proofs/check.py
node test-native-model-kind.mjs
# Use a second checkout of PR 71 built with the server and key tools.
export HUB_CONTRACT="$PR71/scripts/hub_contract.py" NATIVE_BIN="$PR71/target/debug"
sh tests/artifact-matrix.sh > rerun.jsonl
python tests/check-parity.py rerun.jsonl
python tests/native-product.py edge 8 model "$CARETAKER_HUB" --xet --pattern
npx wrangler deploy --config wrangler.artifacts.toml --dry-run
```

[SMT obligations](proofs/artifact.smt2) model arbitrary integer interval splits, output positions, publication guards and head generations. Nine negated properties, including frame length and offset checks, are unsatisfiable. Three defective alternatives admit witnesses. This proves the arithmetic and transaction model under ordered gap-free layouts, correct byte identities and atomic storage. It does not verify the JavaScript, Rust compiler, hash functions, Xet decoder or platform implementation.

[Contract tests](tests/artifact-contract.py) exercise competing writes, wrong credentials, truncated and reordered transfers, idempotent receipts, missing blobs, malformed edits, cold restart, an empty-storage control and ranges crossing a block boundary. The [matrix](artifact-results.jsonl) compares actual stock client outputs to the committed [native fixtures](native-results.jsonl). It records the Worker, Wasm and executable digests. Times are single loopback observations. Upload timing covers create_commit, read timing includes metadata and local verification. Restart verification and git-lfs smudge are separate. The product checks and public upstream are fixtures. Storage and HTTP transfers run locally through workerd. No production billing or latency is inferred.

The 12 recorded cases and large-file timings predate the extracted parser and refer to commit 108c36d. See [current decoder checks](proofs/wire-verification.json) for the updated Wasm. The 12 recorded cases include two native transfers with the Python adapter, four Worker Xet transfers, four basic LFS transfers and two pinned imports. The native build combines the server sources from iotaDB #71 at 3ec1c66 with #72's existing branch. The [shared test](https://github.com/webfold-ai/iotadb/blob/2e3cebc36aa6afd8d6593453b67bc63a3c73ac37/scripts/hub_contract.py) checks the v1 snapshot bytes independently. Worker and Wasm digests on native rows identify the accompanying comparison build. Only the edge rows execute that Wasm. The [parity check](tests/check-parity.py) requires all 12 records, equal Xet upload commit IDs across all three backends and equal Worker Xet hashes on both engines. The [negative tests](tests/xet-contract.py) replay real hf-xet requests with truncation, altered identities and a different upload session.


## Managed Cloudflare QA (2027-01-01)

The existing artifact Worker and gateway at `1e9a6fbf` were deployed using a
separate QA R2 bucket and SQLite Durable Object. The [QA wrapper](qa-managed.mjs)
is intentionally test-only: bind its isolated bucket and coordinator as in the
artifact configuration, set independent QA_KEY and existing Xet secrets, and
never route production traffic through it. Set QA_TOKEN in the test client.
Run `python tests/managed-qa.py --endpoint "$QA_ENDPOINT" --mode plain`, then
`lfs` and `xet`. The endpoint must be the dedicated QA Worker.

| 5 MiB synthetic cold upload | Upload ms | Download ms |
|---|---:|---:|
| Direct R2 binding | 6838.28 | 1122.90 |
| Hub LFS | 6804.61 | 2760.74 |
| Hub Xet | 27517.03 | 9836.33 |

All downloaded digests matched; actual stock hf-xet uploaded three staging
objects and used v1 fallback for v2 shard upload. This is one trial per mode,
not a percentile workload benchmark. Account analytics observed 15 successful
PutObject and 30 GetObject, 30 Worker requests, 71 subrequests and 674.649 ms
aggregate CPU. The direct control object had two observed GETs (including
verification). DO analytics returned no rows; no inference of zero billing.
The [machine-readable receipt](managed-qa-results.json) records resource
scope and limits. The temporary authenticated QA route was disabled. No
production authority, customer data, production cutover or invoice reconciliation.
