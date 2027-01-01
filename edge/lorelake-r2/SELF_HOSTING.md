# IotaDB Lorelake on Cloudflare R2 + Durable Objects

This is a real, narrow storage service for the existing `iotadb::s3_loop` protocol, not an alternate database or preview. The native client uses the same BLAKE3 chunks, canonical TSV manifests, ordered parents, TOC and R2 ref objects. The shared Rust kernel is compiled against the root's Wirefold tag v0.2.1 and Apeiron v0.2.0. The Worker only supplies the R2/DO bindings and HTTP wire. Native `Version::content_hash` uses the same shared function without changing stored bytes.

## Authority and portability

- `chunks/<hash>`, `manifests/<hash>`, `refs/<name>` remain ordinary immutable content and conditional ref objects in R2. No new blob format, no duplicate content in the DO, no native service or S3 credentials required by Workers.
- SQLite DO per logical bucket records verified chunk addresses and lengths and admitted manifest parents. Indexed batches of up to 64 names make manifest validation local, not one R2 request per chunk. Chunks can upload in parallel; metadata is the only coordinated unit.
- R2's conditional PUT is the linearization point for mutable refs. A successful response requires the chunk receipt or valid manifest receipt first. Competing CAS writers have one winner. The native client pins the previous ref hash and ETag in one GET; missing ancestors are staged parent-first using bounded concurrent chunk scratch buffers, then one final conditional ref PUT. A lost response is resolved by exact ref readback, not rebasing on a new ETag. Transitive fast-forward is accepted, stale ETag and sibling are refused. The DO does not keep a second authority for refs.
- Existing R2 objects can be registered without rewriting them. The owner must disable other writers first, then register chunks and parent-first manifests using the side-effect-free-on-R2 registration route. Native read-only S3 export remains portable; do **not** allow a direct S3 writer to bypass the receipt and CAS policy.
- The legacy version digest omitted the total-byte field. The admission layer measures the exact sum of acknowledged chunk sizes and index lengths; an existing manifest with same digest but different bytes is rejected (422), not an idempotent 412.
- One physical bucket is dedicated to one independently authenticated operator/namespace; no multi-tenant SaaS OAuth claim. Use independent workers/buckets or an authenticated tenant router before making this a customer API. No public DNS or Worker URL in the default config.

## Self-host

Requirements: Rust toolchain for IotaDB (tested Rust 1.97), Node 24, npm, Cloudflare account with R2 and SQLite Durable Objects enabled. From this directory:

```sh
rustup target add wasm32-unknown-unknown
npm ci
npm run build
npm test
npm run check:config
```

The locked standalone edge crate has no host sockets/filesystem dependency. The core is Rust/Wasm; the Worker binding layer is JavaScript. For the actual native-to-Worker integration, build `cargo build --locked --example lorelake_edge_roundtrip` from the IotaDB root on the approved builder, then run `NATIVE_ROUNDTRIP=/absolute/path/to/target/debug/examples/lorelake_edge_roundtrip npm test`. This runs real native publish and reopen after Workerd restarts. The test creates only local R2 and DO state and removes its private test directory.

For your own Cloudflare sandbox, change `bucket_name` to your **existing dedicated** empty or migrated R2 bucket and the worker name to an owned unique name. If none exists, create a dedicated bucket in the account first; review its pricing before doing so. Use the Wrangler secret prompt (`npx wrangler secret put IOTADB_OPERATOR_TOKEN`) for an independent random >=32-character token; never put its value into code, command history or R2. Keep the mode disabled until the private service binding, scope and R2 import have been checked. Set `IOTADB_MODE=single-bucket-v1` in the sandbox config only after those checks and deploy with `npx wrangler deploy`. Keep workers.dev/preview URLs off. A native client requires an explicitly approved TLS endpoint/private ingress to the Worker; another Worker can use a private service binding with the independent operator credential. This repo does not create that ingress.

### Existing native client

Use the exact native `iotadb::s3_loop::Client::from_endpoint` with the fixed logical bucket, region `auto`, and a protected bearer credential file via `set_bearer_key_file`. Call `probe(&client)` and verify both `client.capabilities().create_if_absent` and `compare_and_swap` before publishing. Before this change, probe returned its result without setting the Client's capabilities; the next write used unconditional PUT. This change records measured capabilities atomically and the publish uses one snapshot. The adapter refuses unconditional mutations of chunks, manifests and refs. The older native fallback remains available for intentionally non-CAS stores, not this adapter.

### Existing R2 imports

Quiesce writers. From the approved authenticated endpoint, ListObjectsV2 with `prefix=chunks/` and `prefix=manifests/`, following the continuation token. For each known valid hash, send `POST /lorelake/chunks/<hash>?register=1` with an empty body. Then register `POST /lorelake/manifests/<hash>?register=1` in parent-first topological order. 200 means the exact existing blob was verified and the receipt registered; 422 indicates corruption, a missing dependency or noncanonical metadata. Do not hide errors. Ref bodies are unchanged and remain readable. Recovering from lost DO state uses this same import. Never delete immutable data while a version refers to it.

## Supported scope

Native S3-loop subset only: authenticated bucket check, list-type=2 on chunks/manifests/refs with cursor, HEAD, GET, single byte range for immutable chunks, create-only chunk/manifest PUT and conditional forward ref PUT. Probe keys alone can be deleted. Bounds: a single chunk up to 4 MiB, one manifest up to 256 KiB, ASCII ref names up to 256 chars, arbitrary count of commits across the bucket. A large object can be represented by many chunks; larger individual manifests, full AWS SigV4, multipart, object deletion/GC, generic S3 APIs, the database's RESP/Postgres/query server, hosted Webfold Ory/tenant integration, and production OpenCompute qualification are separate work. The S3-style endpoint uses bearer authentication rather than pretending to validate AWS signatures.

## Executed on exact source

Rust 1.97 portable locked unit test and release Wasm, SHA-256 `7480beb52b939714629d3f0819bc8784ec8ad9b31ef74488243daed3a563a529` (33,267 bytes). Real Workerd via Miniflare 5.20261217.1: 49 assertions on SQLite DO and R2, including disabled/auth/foreign path, bad digest, missing chunks/manifest, exact duplicate, forged byte count, range, concurrent CAS, sibling refusal, cursor, full restart and R2-only object import with unchanged version/ETag.

The native Rust library was built from exact IotaDB base 2c32eadac8328649eea75d1c01241b8a93627512 plus the shared hash and S3-loop changes in this candidate, using the previously qualified **external consumer lock subset** (sha256 017e063d57a6a05fbcad03ad27d2b4ed282cc5544ca963aedc67c041aa2c09e3). The full workspace lock cannot resolve the unrelated offline Iceberg catalog dependency in this executor; no full workspace/release gate claim. Native executed through actual HTTP twice: first publish and a subsequent indexed publish, exact replica and lazy index read; restart Workerd and a separate native process repeated exact replica/cold/lazy reads. The two native version hashes were `ea771783341f9f158e976deee9f776b54005868762e79d9410456fb05a3c4d6b` and `0fbdbee873c3a8fe555e951a80d7a605b3f371e84c29b93c2d37c39d227ef15a`. Wrangler 4.177.0 dry-run validated the exact R2 and SQLite DO bindings: 48.08 KiB upload, 18.91 KiB gzip, mode disabled. No production data or operations. Hosted provider deployment and OAuth remain separate.

## Offline catch-up and ref-scoped native retrieval

The earlier sequential native proof did not cover offline commits. Reproduced against the previous exact candidate: publish the first two versions, make two more offline, publish the fourth once. The remote returned 422 (unregistered parent) and retained the second. A first correction to publication exposed a second native bug: replication called `receive` on every object in a bucket listing, advancing the chosen ref to whichever unrelated or intermediate manifest happened to be visited. The corrected native client traverses only the pinned ref's parent closure, registers verified manifests independently and invokes `receive` once at the target. It checks total data length, index offset/size and chunk digest before admission, returns a rejected report without moving the ref on corruption, and never reads unrelated bucket objects. Cold start now does one ref GET plus exactly the reachable manifests; it does not issue a whole-bucket LIST or fetch data/index chunks eagerly. The separately verified existing R2 import must be registered in dependency order; the automatic publisher assumes previously registered remote manifest closures are immutable and complete.

Executed: 61 real Workerd/R2/SQLite DO checks, same locked native library subset described above, with a real HTTP proxy cutting the connection after the upstream conditional ref PUT succeeded. Retrying with the same condition then exact ref readback succeeded. Native published A and B, made C and D offline, sent only D once, verified all four versions and both indexed versions after runtime restart, refused an unpublished sibling without uploading its manifest or ref, preserved local divergence while importing the target, and skipped all immutable transfers and ref write for an exact re-publish. Native manifests_seen and cold_start manifests_fetched both equal exactly four even when unrelated manifests exist in the bucket. Native hashes C `860f2ef0ef79f4b042920a8c12bf43fac6597032fc584953e39f99c0c8a55ce2` and D `607bff2808e32a8255affd7acf345409f3b80965f73f93ede9f8b57a4e17feb3`; A/B unchanged. Actual native test fixture uses synthetic data only. Still not a full production release, customer OAuth or full workspace build.

Updated Wrangler dry-run (4.177.0): 48.83 KiB upload, 19.12 KiB gzip, default-disabled configuration, no provider mutation.


## OpenCompute runtime target (local qualification, not a public deployment)

OpenCompute v0.5.0 pins workerd 2026-12-01 (fork revision
`6c573ed5afeddc47c6f00960a22037a157288f3c`); its release runtime
lock caps compatibility dates at 2026-12-15. The previous 2026-12-29
configuration was beyond that bound. Both the default Wrangler file and
the R2/SQLite DO tests now use 2026-12-15. The Worker source and shared
Rust/Wasm bytes are unchanged.

After the locked Wasm build, run the actual provider acceptance gate on
a host supporting Unix sockets and with at least 10 GiB available capacity:

```sh
OCD=/absolute/path/to/checksum-verified/ocd node tests/opencompute.mjs
```

It creates its own loopback portable instance and synthetic data, allocates
a dedicated logical R2 bucket, uploads the original module and Wasm via
the v4 API with SQLite DO migration, tests exact binary GET/range,
competing conditional writes, stale/sibling refusal, clean runtime reopen,
DO receipt recovery and unchanged raw R2 import. It does not take an
existing instance URL, reuse a credential, or touch hosted resources.
For a disposable small-capacity filesystem only, set
`OCD_TEST_SMALL_DISK=1` to lower the generated test instance's free-space
thresholds. Do not use that override in production.

Executed: the 60 non-native Workerd HTTP/DO/R2 checks passed twice at the
new compatibility date: once using the locked stock Miniflare runtime,
once using the exact checksum-verified workerd embedded in OpenCompute
v0.5.0 (SHA-256
`9d472de108b8dec35860e5cf939ff0895ced50c6ce2b2dba2829b5397b3915e3`)
under Miniflare. The original Wasm hash remained
`7480beb52b939714629d3f0819bc8784ec8ad9b31ef74488243daed3a563a529`;
the locked native unit test and Wrangler dry-run also passed. Miniflare's
R2 facade is **not** OpenCompute's R2 backend. The checksum-verified
OpenCompute executable's actual portable startup failed before readiness
with a private gateway unavailable; the test executor independently
refuses AF_UNIX sockets. Thus the provider-level gate above is prepared
and syntax-checked, not passed. This does not establish hosted OpenCompute
or production deployment.

OpenCompute's Local/S3 object authority holds R2 payloads, while its
single-node workerd persists SQLite DO storage on the instance disk.
Keep Lorelake's canonical objects and conditional ref as the data
authority, not a second object format in DO storage. For a separate
OpenCompute instance or Cloudflare migration, export the logical R2
objects through the authenticated provider interface, disable all
external writers, import the immutable objects first, then use the
registration API above to rebuild receipts in parent-first order.
Only after exact ref and object readback may the new client write.
Do not copy OpenCompute's private physical storage prefixes or assume
a portable local instance tests the S3-backed deployment. No customer
authentication or distributed availability is implied by this adapter.

## Model and dataset reads

See [the optional read-only Hub API](HUB.md) for model and dataset layouts, verified S3 mirrors and local measurements.
