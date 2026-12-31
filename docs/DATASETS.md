# Lorelake datasets and Funes export

Lorelake stores named versions backed by content-addressed chunks. The server
exposes durable S3-shaped object storage with `IOTADB_LAKE_DIR`, sharded
corpus search at `/lake/:collection/search`, and bounded peer search. The native
Rust API also supports version history, branching and merging. These are
different faces of the same lake, not separate copies of your corpus.

## Export Funes agent memory

[Funes](https://github.com/huggingface/funes/blob/main/docs/export.md) exports
ATIF v1.7 trajectories. Use a fresh directory and explicitly choose a published,
reviewed memory or review a local export with your own secret detection and
authorization process. Local Funes exports are unredacted; even published
memory requires review. Never send these files to an untrusted endpoint.

```sh
funes export ./trajectories --memory your-org/your-reviewed-memory
# Set IOTADB_TOKEN to a trusted operator Kleis key using your secret manager.
python scripts/funes-export.py ./trajectories \
  --endpoint https://your-iotadb-host --dataset your-org/agent-memory \
  --approved-export --publish-main --incremental-buckets 16
```

The tool does NOT run Funes, upload to Hugging Face, or claim to perform secret
scrubbing. It refuses redirects and non-loopback plaintext endpoints. It packs
ATIF records into deterministic JSONL shards (each at most 4,000,000 bytes),
rejects duplicate sessions and oversized trajectories, and preserves the
structured trajectory fields. JSONL is ready for dataset tooling, not directly
a trained model or a BM25 index. Build the retrieval index from a reviewed
snapshot if needed.

Each shard is created under `/s3/hf/<org>/<repo>/objects/<sha256>`; immutable
replays use conditional create and verify an existing object byte-for-byte.
The manifest at `revisions/<sha256>` lists every shard with its path, SHA-256
and byte size. A revision becomes visible only after all referenced shards
are written. A failed export can leave unreachable immutable objects; it
does not change the main alias. With stable incremental buckets, the main alias uses an ETag compare-and-swap. Unchanged shards are reused from the verified previous manifest; their immutable keys must remain protected, and reads verify the actual bytes. Without incremental mode the legacy main update remains last-writer-wins. Omit main for independent immutable snapshots.
Only the caller's dataset publication process should write these reserved
refs. The existing Kleis gate applies; namespace paths are not ACLs; dataset-only Kleis keys are described below. Use separate deployments for mutually untrusted tenants.

## Private Hub-shaped dataset API

Available on a durable lake server with the default `all` node role, behind the same HTTP
authentication. Use an authenticated client; there is no public endpoint
exception. Snapshot IDs are 64-digit SHA-256 content hashes, not Git commits.

| Request | Purpose |
| --- | --- |
| POST /api/repos/create | Create a private dataset |
| POST /api/datasets/org/repo/preupload/main | Regular-file upload negotiation |
| POST /api/datasets/org/repo/commit/main | Atomic bounded NDJSON add/delete commit |
| GET /api/datasets/org/repo | Current main snapshot ID and file list |
| GET /api/datasets/org/repo/revision/REV | Exact snapshot ID and file list |
| GET /api/datasets/org/repo/tree/REV?recursive=true&expand=false | Recursive root file listing (no Git tree metadata) |
| HEAD /datasets/org/repo/resolve/REV/data/train-00000.jsonl | Length, SHA-256 ETag, X-Repo-Commit |
| GET /datasets/org/repo/resolve/REV/data/train-00000.jsonl | Verified JSONL bytes |

REV is `main` or an exact 64-digit lowercase revision. GET checks the
manifest hash and the file's SHA-256 before returning bytes. HEAD uses the
manifest and stored version length without reading the whole file. Clients
should pin the returned revision rather than follow main on subsequent reads.

This implements private dataset create, regular-file commit, info and whole-file resolution. Commit uses a single native durable transaction, and accepts a parent of 64 lowercase hexadecimal characters or an exact 40-character prefix for stock clients. Configure IOTADB_HUB_ORIGIN to the public HTTPS origin. For the separate private model registry and reviewed memory publication, see [Model registry](MODEL-REGISTRY.md). The dataset surface does not implement repository list/search,
Git server, native Xet, regular-file range resume, HF account credentials, or the datasets server. Native basic Hub LFS is available as described [below](#native-streaming-hub-lfs).
The stock `huggingface_hub==1.26.0` client passed `HfApi.dataset_info`
and `hf_hub_download`, plus `snapshot_download` against the final native implementation. Full
`datasets` client compatibility is not certified; some clients assume
40-character Git commit hashes. Standard HTTP clients can use the routes above.
Do not advertise full Hub compatibility.

## Cost and format choices

- A 100-trajectory shard fits in one object when under 4 MB: one shard write,
  one manifest write and an optional main update instead of 100 file writes.
  Incremental replays read main and its verified manifest, issue zero PUTs on no change, and rewrite only changed buckets and the two publication refs. The source export still scans all input sessions.
- Use SHA-256 DASL CIDs for portable exact bytes, DRISL/MASL for interoperable
  metadata graphs, BDASL/Bao for large sparse verified reads, and RASL/FISL for
  retrieval and discovery only when there are independent origins. This
  exporter uses SHA-256 hex digests, not serialized DASL CIDs or CAR archives.
  Native Lorelake chunk identities remain unchanged.
- On native storage measure seal latency, physical bytes, CPU and peak RSS.
  On R2 separately measure Class A/B operations, Worker CPU and DO activity.
  Do not infer bill savings from local shard counts alone.

## Restart test

```sh
cargo build --release -p iotadb-server
python scripts/test-funes-export.py target/release/iotadb-server
```

Synthetic input only. The test executes the exporter against the actual
server, verifies immutable replay, file resolution and HEAD, kills the server,
reopens its persisted lake, and checks an ephemeral negative control.


## Native measurement (2026-12-31)

Executed against a freshly rebuilt native release server from main
`2c32eadac8328649eea75d1c01241b8a93627512` plus this branch's final
Hub implementation (binary SHA-256
`40d717592e037376416efb25e9412566ace82431b3c2c2fabfc22fd1865f380e`).
One run per workload, separate temporary durable lake directories, loopback
HTTP, synthetic ATIF records, sequential writes, no warm cache. Each PUT uses
the same native durable seal. The per-file baseline does not include a
publication pointer; sharding includes the manifest and main pointer.

| Sessions | Per-file PUTs | Sharded PUTs | Per-file wall ms | Sharded wall ms | Per-file lake file bytes | Sharded lake file bytes |
|---:|---:|---:|---:|---:|---:|---:|
| 100 | 100 | 3 | 146.36 | 16.24 | 601679 | 31014 |
| 1000 | 1000 | 3 | 5717.84 | 88.13 | 52367459 | 283761 |

The final 100-session restart test passed (18.50 ms initial publish): immutable replay, HEAD/GET and SHA-256
checks, a true SIGKILL/reopen, and the RAM-only negative control (data lost).
Funes's real export schema was inspected, but the test input is synthetic,
not a real user's private memory. The stock HF client additionally resolved the SHA-256 revision, downloaded a file, and downloaded the complete snapshot. The measurements are wall-clock and logical
on-disk file lengths (not allocated extents, worker billing, or percentiles).
Unlike per-file storage, packed records require reading a shard to recover an
individual session. Measure that cost for the actual retrieval workload.

Reproduce:

```sh
python scripts/bench-funes-export.py target/release/iotadb-server
python -m pip install huggingface_hub==1.26.0
HF_HUB_DISABLE_TELEMETRY=1 HF_HUB_DISABLE_XET=1 HF_HUB_DISABLE_IMPLICIT_TOKEN=1   python scripts/test-funes-hub.py target/release/iotadb-server
```

## Parquet and stock-client write verification (2026-12-31)

```sh
python -m pip install huggingface_hub==1.26.0 pyarrow==27.0.0
python scripts/parquet-import.py ./part.parquet --endpoint https://your-iotadb-host \
  --dataset your-org/corpus --approved-import
python scripts/test-hub-write.py target/release/iotadb-server
```

Local Parquet import preserves original bytes below 4 MB; oversized files are
re-encoded in bounded row batches, with consistent Arrow schemas and Zstd.
This importer does not expose arbitrary remote URL import; native basic LFS is a separate Hub transfer surface, and Xet is not implemented. Dataset-only Kleis scopes limit HTTP consumers to one authorized repository. The operator and deployment remain tenant-wide; use separate deployments for mutually untrusted tenants.

Executed on the native release server: real stock client private create,
exist_ok, regular add/delete, four concurrent CAS writers (one winner),
malformed commit atomicity, pinned old revision, full snapshot download,
10,000-row Parquet equality and SIGKILL/reopen. The synthetic 5,246,991-byte
Parquet input produced three shards and two publication refs (40,305 attempted
upload bytes; synthetic compressibility is not indicative of general data).

| Funes 1,000 sessions | PUTs | GETs | Attempted upload bytes | Reused shards |
| --- | ---: | ---: | ---: | ---: |
| Initial | 18 | 1 | 265929 | 0 |
| Unchanged | 0 | 2 | 0 | 16 |
| One changed session | 3 | 2 | 17191 | 15 |

## Comparable read/write workloads

One sequential native loopback run, synthetic ATIF, verified complete read and
point read; packed includes manifest and main. Milliseconds are wall time.

| Sessions | Layout | PUTs | Write ms | Scan GETs | Scan ms | Point GETs | Point bytes |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | per file | 100 | 256.26 | 100 | 114.16 | 1 | 262 |
| 100 | packed | 3 | 11.46 | 3 | 3.16 | 3 | 26500 |
| 512 | per file | 512 | 2564.84 | 512 | 662.02 | 1 | 263 |
| 512 | packed | 3 | 17.87 | 3 | 4.09 | 3 | 135269 |

Actual isolated Cloudflare R2 Standard bucket, REST object API, exact same
16-record control payload as native --rest-control (simple manifest, not
Hub protocol). All bytes verified. No invoice or Worker-binding latency
measurement; REST timings include management API/network/pacing overhead.

| Backend | Layout | PUTs | Write ms | Scan GETs | Scan ms | Point GETs | Point ms | Point bytes |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Native | per file | 16 | 26.49 | 16 | 14.87 | 1 | 0.45 | 261 |
| Native | packed | 3 | 3.84 | 3 | 1.99 | 3 | 1.82 | 4288 |
| R2 REST | per file | 16 | 16922 | 16 | 13859 | 1 | 774 | 261 |
| R2 REST | packed | 3 | 2737 | 3 | 2778 | 3 | 1584 | 4288 |

Reproduce native with `python scripts/bench-dataset-native.py target/release/iotadb-server`
and `--rest-control` for the small control. The Worker R2 binding harness is
`scripts/bench-r2-dataset.mjs`; a complete binding receipt was not obtained.
Choose packed snapshots for scan-heavy datasets, not random session lookup.
Use native indexes or immutable indexed ranges and independently verified
BDASL proofs for large sparse reads. Do not add CAR/BDASL merely to reduce
object counts: measure the retrieval path.

## Indexed Funes deltas and exact verification

Opt-in layout; existing compact exports and the stock Hub file API are unchanged.
Use a reviewed explicit change feed (Funes supports repeatable `--session`
selectors) rather than recursively scanning unrelated sessions for a delta.

```sh
python scripts/funes-indexed.py --endpoint "$ORIGIN" --dataset org/memory   publish ./initial --buckets 16 --approved-export
python scripts/funes-indexed.py --endpoint "$ORIGIN" --dataset org/memory   publish ./changed-sessions --parent "$PINNED_REVISION" --delete-session "$DELETED" --approved-export
python scripts/funes-indexed.py --endpoint "$ORIGIN" --dataset org/memory   point "$PINNED_REVISION" "$SESSION"
```

A delta is explicit upsert/delete input, not an automatic upstream CDC cursor.
It reads only affected bucket data and indexes; unrelated manifest entries
are retained under the previously verified revision. Main is ETag-fenced.
An empty delta performs no writes. On publication conflict, unreachable
immutable objects may remain, but the old snapshot stays readable.
Input spools to temporary disk by bucket; each bucket is capped at 64 MiB
and each shard/index at 4 MB. Index files live under `_iotadb/`; HF clients
should select `data/*.jsonl` when loading trajectories.

A pinned manifest authenticates the bucket index; the index authenticates
the exact record span. The native S3 read with `Range` plus
`x-iotadb-range-sha256` checks the supplied independently trusted digest,
uses existing chunk range reads, and does not reconstruct the full shard.
Ordinary S3 ranges retain their existing full-object verification behavior.
This is a checksum-protected native span, not a general Bao proof: the
client independently verifies the returned row and its session ID. Cold
reads include manifest, layout, index, and data; a reused Snapshot caches
only immutable metadata. Disk-backed span lookup currently walks chunk
metadata before the selected span, not a constant-time offset directory.

## Dataset-scoped Kleis keys

The default broad `iotadb:access` key is an operator credential. For consumers
mint a key scoped to one exact repository with no broad access:

```sh
iotadb-mint-key "$KLEIS_DIR" "$TENANT" reader "$KEY_FILE" --dataset-read org/memory
iotadb-mint-key "$KLEIS_DIR" "$TENANT" writer "$KEY_FILE" --dataset-write org/memory
```

Read grants allow Hub metadata/files and exact S3 dataset object/revision reads.
Write grants additionally allow Hub create, preupload and commit for that
repository, but not raw S3 mutations, unrelated routes, or RESP/Postgres.
Raw S3 mutation and current Funes/Parquet publishing scripts still require
a trusted operator credential. Scope checks sit in the final HTTP gate,
not merely the Hub route. No wildcard grants; no cross-tenant lookup.
Revocation uses the existing Kleis key administrative tool with the server
stopped. This is repository capability isolation inside a tenant, not a
multi-tenant database instance or a complete HF identity service.

## Pinned Parquet range and OCI metadata interchange

Wirefold's bounded `prove-span` / `verify-span` example can authenticate exact
Parquet byte ranges against a pinned BDASL CID and total length. The integration
test uses real PyArrow footer and row-group reads through that verifier;
the producer currently builds an in-memory outboard. It is not a deployed
remote range service, and proof generation is not yet amortized.

```sh
python scripts/test-parquet-bdasl.py ../wirefold/target/release/examples/bao_pages
python scripts/oci-dataset-import.py --registry "$REGISTRY" --repository org/image   --digest "sha256:$DIGEST" --endpoint "$ORIGIN" --dataset org/image --approved-import
```

OCI import verifies original manifest bytes at the pinned registry digest
and publishes the original plus descriptor metadata; it does not copy image
layers, claim graph closure or trust unsigned location hints. Caretaker's
registry remains authoritative for layer bytes. Registry and lake credentials
are separate; redirects are refused.

## Executed verification (2026-12-31, indexed continuation)

Built fresh release server (SHA-256
`595e4d6213aa3d7aafc8c0a3bab23ed2df8f0b131dd067fabb6435b2d1c3ab8c`)
on isolated executor from the existing review branch source and the changes
here (designated box-run unavailable). The stock HF create/commit/delete,
competing CAS, malformed commit, pinned revision, 10k-row Parquet roundtrip,
SIGKILL recovery regression passed. Scoped stock-client create and write,
cross-repository and tenant denial, raw S3 mutation and RESP bypass denial,
revocation/restart passed. Nexus and Telos client fixtures passed against
the live native server, not the consumer service binaries. OCI metadata fixture
passed against native server, including zero-write replay and corrupted
registry response; registry edge was mocked.

| Indexed Funes, 512 sessions | PUTs | GETs | Upload bytes |
|---|---:|---:|---:|
| Initial (16 buckets, includes indexes/layout) | 35 | 1 | 225561 |
| One update + one deletion (same bucket) | 4 | 5 | 16418 |
| Empty delta | 0 | 3 | 0 |

Single record 264 bytes versus 7918-byte shard; cold point four GETs,
eight warm point reads eight GETs (17.59 ms total). Pinned old revision,
wrong range checksum, stale parent, SIGKILL/reopen and RAM-only failure controls passed.
A separate exact-payload microbenchmark with a **single point index** (not a
full dataset index) compares 8 reads of a 135058-byte shard:

| Native mode | GETs | Bytes | ms |
|---|---:|---:|---:|
| Full each time | 8 | 1080464 | 37.26 |
| Indexed cold | 24 | 4952 | 46.22 |
| Indexed warm | 10 | 2467 | 17.66 |
| Verified full reused | 1 | 135058 | 1.24 |

This is one sequential synthetic loopback run, not a bill, percentile, or
production throughput result. Full reuse wins on GET count and this native
latency; indexed reads win transfer bytes for sparse access. The native
and managed scripts use the same synthetic bytes and pinned point entry.

Parquet real fixture: 2349275-byte uncompressed file, 16 row groups; verified
trailer, 7855-byte footer and row group 10 (1024 rows, exact Arrow equality).
Four proofs carried 236657 bytes for 219737 requested bytes; corrupt proof
rejected before output. The producer regenerated its outboard for each
fixture request, so this is proof-byte evidence, not a remote latency benchmark.

Pinned OpenCompute workerd (version 2026-12-01, SHA-256
`9d472de108b8dec35860e5cf939ff0895ced50c6ce2b2dba2829b5397b3915e3`)
passed the existing native hibernation/eviction fixture, OpenCompute checkout
`f8dab90fbfc45107059ae7c9db146ecc9ac545e2`. Elapsed 10665 ms, peak child RSS
64772 KiB, exit 0. This is a direct runtime probe, not full OpenCompute
supervisor or Cloudflare production memory. Full OpenCompute startup was
not qualified here.

Reproduction: `scripts/test-funes-indexed.py`, `scripts/test-hub-scopes.py`,
`scripts/bench-native-indexed.py`, `scripts/test-oci-dataset.py`, and
`scripts/test-parquet-bdasl.py`. See each script's arguments.

### Managed Workers R2 binding counterpart (2026-12-31)

Executed on an isolated real Cloudflare Worker with a fresh R2 Standard bucket, via one conditionally fenced scheduled invocation. Exact same 512-record bytes, one pinned point index and eight reads as the native microbenchmark. All verified, including incorrect-digest negative control. Counts are actual binding calls, not invoices.

| Managed mode | GETs | Bytes | Worker ms |
| --- | ---: | ---: | ---: |
| Full each time | 8 | 1080464 | 1333 |
| Indexed cold | 24 | 4952 | 3677 |
| Indexed warm | 10 | 2467 | 1442 |
| Verified full reused | 1 | 135058 | 160 |

Setup three PUTs/135413 bytes; one extra negative-control GET; lock and receipt each add a PUT (any failed conditional schedule attempts are not in workload counters). These are measured Worker elapsed times, not CPU time, account invoice data or a full deployed dataset API. For repeated hot small shards, fetch and verify once; for sparse cold reads, weigh extra index GETs and latency against bytes saved. Both benchmark Workers and buckets from the two iterations were deleted, including all synthetic objects. The native and managed workload match byte-for-byte; no extrapolation to production traffic.

The real Superdocuments source round trip was repeated using the fresh server with a repository-scoped reader and writer, using its previously built source branch server; wrong digest and mutable revision rejected.

## Automatic Funes snapshot CDC

Use an explicitly approved published Funes memory and a dedicated new dataset:

```sh
IOTADB_TOKEN=... python scripts/funes-cdc.py --endpoint https://lake.example \
  --dataset org/agent-memory --memory org/funes-memory --approved-export --interval 60
```

The adapter calls the upstream `funes export` command without manual session
lists, validates its completion count and ATIF payloads, derives additions,
edits and deletions from canonical hashes, and commits only touched buckets
with parent CAS. It binds the destination layout to a hash of the source
identity. It refuses failed, incomplete, skipped or unexpectedly empty exports.
Explicit `--approved-local-unredacted` is required for local raw memory; do
not use it for data that has not been approved for the destination. Empty
snapshots need `--allow-empty`. It does not run a service automatically; use
the polling mode or a supervisor. A warm process caches only the verified
prior head and row fingerprints; loss of that cache rebuilds from immutable
dataset metadata. No separate authoritative checkpoint store.

This is automatic **snapshot-derived CDC**, not an upstream Lance transaction
log subscription; it still exports the full source snapshot on each poll.
The 128-session synthetic CLI fixture against native iotaDB exercised initial
publication (35 PUT/2 GET), unchanged warm poll (0 PUT/1 GET), two upserts and
one delete (6 PUT/8 GET, two touched buckets, 9246 upload bytes), failed/skip
rejection, SIGKILL/reopen and pinned history. The CLI process was a fixture
matching Funes' current export summary, not an executed upstream Funes binary.

## Native streaming Hub LFS

Enable the existing native streaming BLOB listener alongside the durable lake:

```sh
export IOTADB_BLOB_PORT=8082
export IOTADB_HUB_BLOB_ORIGIN=https://lake-blobs.example
# Configure TLS or trusted reverse proxy on that explicit external origin.
# In a disposable loopback test: http://127.0.0.1:8082
export HF_ENDPOINT=https://lake.example
export HF_HUB_DISABLE_XET=1
```

Stock Hub clients select LFS for additions over 4 MB, obtain a basic LFS
batch action, stream bytes to the existing chunked blob engine, and publish a
small `lfsFile` NDJSON commit entry only after the object is durably present
with the expected size and SHA-256. The manifest carries an optional
`lfs: true` file flag; regular-file v1 manifests remain byte-compatible.
Reads resolve against the pinned manifest and return a short-lived download
URL with linked size, ETag and revision headers. The BLOB listener serves
byte ranges directly. New LFS refs are repository-namespaced; physical
chunks reuse the existing BLOB content store. No duplicate lake payload.

Basic transfer capabilities are HMAC-authenticated and bound to method,
repository, expected digest, size and 15-minute expiry. The HMAC key is
process-local; restart invalidates old links. Scope is checked before action
issuance. Capability URLs are bearer secrets: do not log them or cache
redirect responses. Revoking a key blocks new actions but already-issued
URLs are valid until expiry or restart. The reserved BLOB namespace cannot
be written, deleted or mounted through generic BLOB HTTP routes. Dataset
commits cannot reference unuploaded/wrong-repository content.
Failed commits can leave staged LFS objects rooted in the BLOB store; no
automatic LFS orphan reclamation is implemented. The ordinary BLOB size,
concurrency and idle limits apply. Native LFS uses one streamed PUT per
object, not the multipart-resume protocol.

This is native Hugging Face Hub dataset LFS compatibility, not a Git server,
nor a native Xet CAS implementation. The upstream Xet client uses different
MerkleHash, shard, xorb, reconstruction and authorization protocols. Use
the documented `HF_HUB_DISABLE_XET=1` fallback for newer Python clients;
no Xet endpoint is advertised and no data is sent to a third-party CAS.
The read-only Workers Hub mirror needs an explicit LFS storage/transfer
adapter before it can serve these new manifest entries. No Cloudflare
production deployment or native Xet/FIPS qualification is claimed.

### Executed native LFS and automatic CDC qualification (2026-12-31)

Fresh native release build of the implementation, offline, server SHA-256
`a4b3ffd04554d7cd2bf44bbdb95af3892908b095368dbefc3b5b86f93385db51`.
`cargo check --offline -p iotadb-server --bin iotadb-server` passed.
The designated box-run was not available. Stock huggingface_hub 1.26.0,
loopback, synthetic data, one sequential test per size:

| File bytes | Upload + commit ms | Download + verify ms | Server baseline HWM KiB | Server peak HWM KiB |
| ---: | ---: | ---: | ---: | ---: |
| 34603012 | 570.5 | 1020.4 | 10140 | 25840 |
| 134217732 | 3037.6 | 2874.4 | 10388 | 29928 |

Both passed native upload, LFS upload/download batch, scoped authorization,
wrong digest, wrong length, tampered and wrong-method tickets, missing/cross-repo
objects, no re-upload action for existing content, exact 3-byte range, pinned
download SHA-256 equality, SIGKILL/reopen and stale-ticket denial.
The existing stock-Hub regular file, competing CAS, typed 10k-row Parquet,
repo-scoped/tenant and revocation regressions passed again. The Funes CDC
fixture passed again against this exact binary. Reproduce the LFS cases with
`python scripts/test-hub-lfs.py target/release 33` and `... 128`.
No production billable activity or concurrent throughput claimed.

### Xet upstream reuse candidate

OpenXet (https://github.com/ggoggam/openxet) declares Apache-2.0 in its
workspace, has a reusable `openxet-server` library, and exposes
`StorageBackend`, `ChunkIndex` and `FileIndex` traits. The current `AppState`
uses concrete `ObjectStoreBackend`, `ChunkIndexBackend` and `FileIndexBackend`
handles, so a generic injection seam is needed before a custom native adapter
can be mounted without a fork.
It pins Hugging Face's xet-core-structures and xet-data at 1.5.2 and claims
v1/v2 reconstruction and shard compatibility. These claims are not yet
independently qualified. Its existing object-store and SQLite/PostgreSQL
backends should not be introduced as another authoritative lake. Evaluate
a narrow adapter onto the native iotaDB BLOB/object and durable index faces,
with Kleis repository scopes, before exposing a CAS token endpoint. Xet
xorbs/shards are distinct from BDASL proofs or regular LFS objects; do not
pretend digest aliases provide Xet protocol conformance. Official:
https://huggingface.co/docs/xet/index.

## Local Funes Lance incremental CDC (2026-12-31)

Use the version-aware path for local Funes memory. The preceding full-snapshot
CDC is a fallback for sources without local, pinned Lance access. No separate
Funes fork, parser, authoritative database or checkpoint service is needed.

```sh
python -m pip install 'pylance==15.0.0' 'pyarrow==27.0.0'
export IOTADB_TOKEN=... # repository-scoped native dataset write key
python scripts/funes-lance-cdc.py --endpoint https://YOUR_IOTADB_ORIGIN \
  --dataset team/funes-memory --funes /path/to/funes \
  --approved-local-unredacted --interval 30
```

The default source is `$FUNES_HOME/memory/chunks.lance` (or
`~/.funes/memory/chunks.lance`), with `--memory-dir` for an explicit
memory directory. The publisher must be the sole writer for this dataset.
Local memory is potentially sensitive, including tool outputs and reasoning
blocks: only enable the explicit unredacted approval for authorized data and
a private destination. No Hugging Face network upload is made by the exporter.

- Open the current Lance snapshot once, fingerprint native fragment metadata
  (including deletion files and overlays), and reuse prior fragment/session
  membership. Only changed fragments need a session-ID scan. Collect the
  union of new and old memberships, including removed fragments, to identify
  candidate sessions. Funes' mutable language histogram is not schema drift;
  other schema or converter-version changes rebuild conservatively.
- Read complete candidate sessions across every matching fragment, projecting
  only non-vector columns. Use stock Funes export over a temporary Lance
  projection with null vectors; validate the export count and exact identities,
  then compare canonical ATIF digests against the pinned Lorelake bucket
  indexes. Upload only changed sessions/deletions via the existing publisher.
- Store the source version, schema/converter identity, fragment digests and
  memberships at `_iotadb/funes-lance-cursor.json`. Publish that content-addressed
  object with the indexed data and new manifest via the existing parent-fenced
  `main` CAS. A SIGKILL, failed exporter, competing writer or failed CAS cannot
  advance the cursor independently of the data. No local durable dependency.
  The existing indexed writer refuses to discard or silently retain an old
  Lance cursor. The generic dataset API still has write access; use a dedicated
  dataset and scoped credential. Old source versions are not required.
- Warm no-op checks destination head and source metadata, not the corpus.
  Cold startup reloads the durable checkpoint. A source rewind or conflicting
  same-version manifest fails closed unless explicitly rebuilt. A compaction
  changes physical fragments; conservatively recheck the affected memberships
  and export their sessions, but do not rewrite unchanged destination buckets.
  An ephemeral projection write is measured separately from destination writes.

### Native measurements and reproduction

Official Funes 1.16.0 Linux x86-64 binary SHA-256:
`742f97563d3679a01e62f8974f145b14d25f3b5dec71ced2032da193afb3242e`,
verified against the upstream release's SHA256SUMS. Pylance 15.0.0 matches
Funes' Lance dependency. PyArrow 27.0.0. Native iotadb-server release SHA-256:
`a4b3ffd04554d7cd2bf44bbdb95af3892908b095368dbefc3b5b86f93385db51`
(the same previously qualified PR server; this change is client-side).
Run from the repository root:

```sh
python scripts/test-funes-lance-cdc.py target/release/iotadb-server /path/to/funes 512
python scripts/test-funes-lance-cdc.py target/release/iotadb-server /path/to/funes 4096
python scripts/test-funes-native-index-cdc.py target/release/iotadb-server /path/to/funes
```

The scale test uses synthetic Funes-schema Lance memories, the real Funes
export executable as both the incremental converter and direct full-export
oracle, and the real native Lorelake service over loopback. It compares every
canonical session byte-for-byte after bootstrap, append, cross-fragment
session append, edit/delete, forced server restart, and compaction. Checks
pinned historical record reads, stale parent, failed exporter, cursor overwrite
guard, and a RAM-only negative restart control. Also checks native Hub
metadata and pinned file resolution, and vacuums the old source versions. Existing snapshot CDC and indexed retrieval regressions
passed.

The independent stock-Funes indexing test generated synthetic user, assistant,
tool-use and tool-result turns, then invoked actual `funes index --yes`
with its real BAAI/bge-small-en-v1.5 embedder. It indexed five initial chunks,
two chunks in a new session, then two more chunks in the first session.
The two-session direct Funes oracle and native indexed data agreed exactly
after each operation. New-session sync: two payload rows, five GETs/five PUTs,
1723 uploaded bytes. Existing-session sync: seven rows (including its prior
five), seven GETs/five PUTs; repeat indexing embedded zero chunks and sync
performed one GET, zero PUTs and zero payload row reads. Funes-native
indexing timings are separately recorded in the receipt.

4,096-session run, 16 destination buckets, sequential single samples:

| Operation | Source payload rows | Lance read IOPs / bytes | Destination GET / PUT | Destination downloaded / uploaded bytes | Elapsed ms |
| --- | ---: | ---: | ---: | ---: | ---: |
| Initial | 8193 | 1029 / 3384513 | 2 / 36 | 0 / 6759620 | 3942.11 |
| Warm unchanged | 0 | 3 / 20483 | 1 / 0 | 64 / 0 | 22.3 |
| New session | 2 | 8 / 30806 | 7 / 5 | 481206 / 481723 | 209.08 |
| Existing session append | 4 | 15 / 57799 | 7 / 5 | 481889 / 481962 | 302.34 |
| Edit + delete | 64 | 16 / 63703 | 20 / 7 | 1364314 / 881016 | 526.13 |
| Cold restart unchanged | 0 | 3 / 20865 | 4 / 0 | 54032 / 0 | 27.86 |
| Cold restart append | 1 | 5 / 28983 | 7 / 5 | 481714 / 482150 | 157.29 |
| Compaction (no logical change) | 8195 | 13 / 941342 | 21 / 3 | 757638 / 41322 | 1384.57 |

Stock Funes direct full export immediately following the new session
was 2078.89 ms (4097 sessions, no destination writes included). The incremental
append was 209.08 ms including destination publication. Initial vs new-session
append: 4096.5x fewer projected payload rows, 128.6x fewer measured local
Lance read IOPs, 109.9x fewer source bytes, 7.2x fewer destination PUTs.
These are workload-specific comparisons, not universal gains. Lance IOStats
counts Lance object I/O, not kernel disk syscalls. Destination GET/PUT counters
and bytes are actual native client requests/body bytes, not R2 billing, DO
SQL rows, network framing or invoice reconciliation. Oracle verification is
outside publication timing. No concurrent throughput or latency percentile
claim. Raw receipts are in `docs/benchmarks/funes-lance-cdc-20261231.json`.

Limitations: the cursor inherits the 4 MB regular object ceiling; partition
large source histories. A changed fragment can have many unchanged sessions;
a compaction can need full projection, although unchanged records are reused.
In the original v1 baseline, destination buckets were reconstructed as a unit (approximately 482 KB uploaded for one changed session at 4096 sessions and 16 buckets). The v2 layout and paired benchmark below address that amplification. This is pinned local Lance
manifest-driven CDC, not subscription to a source-native transaction journal
or a remote Hugging Face CDC consumer. Public/native Xet, Workers LFS and
production deployment are separate.

## Quickstart: private Hub and Funes

Use iotaDB's native server with `IOTADB_LAKE_DIR` configured for persistent
storage, `IOTADB_ENABLE_S3=1`, and the existing
Kleis gate. Set `IOTADB_HUB_ORIGIN` to your actual trusted HTTPS origin
for the dataset API; configure `IOTADB_HUB_BLOB_ORIGIN` and `IOTADB_BLOB_PORT` for signed LFS actions. See [the production acceptance guide](PRODUCTION-ACCEPTANCE.md)
and [the BLOB guide](BLOB.md). Do not expose an unauthenticated server.
Use a repository-scoped write key for publication and a separate read key
for consumers. Supply credentials via environment/secret management.

```sh
python -m pip install 'huggingface_hub==1.26.0' 'pylance==15.0.0' 'pyarrow==27.0.0'
export HF_ENDPOINT=https://YOUR_IOTADB_HOST
export HF_HUB_DISABLE_XET=1 # use the qualified basic LFS path
# Set IOTADB_TOKEN from your secret manager.
# Index the authorized local source using the original Funes application:
funes index /path/to/authorized-transcript.funes.jsonl --yes
python scripts/funes-lance-cdc.py --endpoint "$HF_ENDPOINT" \
  --dataset team/agent-memory --approved-local-unredacted \
  --segment-bytes 65536 --interval 30
```

The client creates immutable objects and a dataset head using the same
native store. A separate explicit repo creation using the Hub API is
supported for ordinary manually managed datasets. Use a dedicated dataset
for Funes, not an arbitrary Hub-commit destination. Do not overwrite
a CDC-managed head with a manual Hub commit.

### Read a pinned dataset with stock clients

```python
import os
from huggingface_hub import HfApi, snapshot_download

endpoint = os.environ["HF_ENDPOINT"]
token = os.environ["IOTADB_TOKEN"]  # repository-scoped read key
repo = "team/agent-memory"
api = HfApi(endpoint=endpoint, token=token)
info = api.dataset_info(repo)
path = snapshot_download(
    repo, repo_type="dataset", revision=info.sha,
    endpoint=endpoint, token=token, allow_patterns="data/*.jsonl",
)
print(info.sha, path)
```

The equivalent authenticated HTTP surface is
`GET /api/datasets/team/agent-memory` followed by
`GET /api/datasets/team/agent-memory/tree/REV?recursive=true&expand=false`
and `GET /datasets/team/agent-memory/resolve/REV/PATH`. Use the exact
manifest SHA and paths from the tree, not a guessed shard name.
Read a single indexed session via the existing range-verification client:

```sh
python scripts/funes-indexed.py --endpoint "$HF_ENDPOINT" \
  --dataset team/agent-memory point REV SESSION_ID
```

For independent ordinary dataset commits, the stock client
`HfApi.create_repo(repo, repo_type="dataset", private=True)` and
`HfApi.upload_file(path_or_fileobj=..., path_in_repo=..., repo_id=repo,
repo_type="dataset")` use the qualified create/preupload/commit interfaces,
including basic LFS where appropriate. [Native streaming Hub LFS](#native-streaming-hub-lfs)
documents the size limits, restart behavior and signed transfers.
The dataset surface is not model hosting or native Xet. See [the separate model registry](MODEL-REGISTRY.md).

### Bounded immutable segment layout (version 2)

New Lance CDC datasets default to 64 KiB target segments. Existing v1
datasets remain readable and retain their layout unless explicitly migrated
with `--segment-bytes 65536`. A migration is a parent-fenced repack using the
same checkpoint, not a new source export. Set `--segment-bytes 0` to select
the legacy whole-bucket layout; a changed setting explicitly repacks the
existing layout. A trajectory larger than the target forms its own segment
(up to the existing 4 MB file ceiling).

Only modified segments are fetched and replaced. New records fill a fitting
small segment or create an immutable segment; edited/deleted sessions remove
the stale bytes from the current JSONL view. Old revisions still reference
their original content. Untouched segment hashes remain unchanged. The
per-bucket index verifies coverage, offsets, identity and record hashes;
the cursor, index and manifest use the same native CAS. The 64 MiB bucket
and 10,000 file limits still apply. Fragmented workloads may need an
explicit repack or a less granular layout; there is no background compactor
or orphan reclamation. Current JSONL files may be in a different order
than v1. The logical session set is unchanged.

### Native benchmark: speed, I/O, CPU and memory

Paired fresh 4,096-session synthetic Lance datasets, 16 buckets, exact same
native server and stock Funes executable as the previous qualification.
One sample per phase, excluding the correctness oracle and HF download.
Linux procfs samples summed client-tree and separate server RSS/PSS at
approximately 25 ms intervals, so peaks are sampled lower bounds; CPU
uses process resource counters (server tick resolution 10 ms).
The client includes Python, Arrow, Lance and any Funes subprocess. It is
not a measurement of incremental Rust engine memory alone.

| Operation | Old GET/PUT | Segmented GET/PUT | Old upload B | Segmented upload B | Old ms | Segmented ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Initial | 2/36 | 2/120 | 6759620 | 6766051 | 3494.38 | 4388.56 |
| Warm no-op | 1/0 | 1/0 | 0 | 0 | 21.48 | 29.03 |
| Append new | 7/5 | 7/5 | 481723 | 169214 | 266.12 | 218.29 |
| Append existing | 7/5 | 7/5 | 481962 | 173446 | 205.47 | 188.37 |
| Edit/delete | 20/7 | 20/7 | 881016 | 277635 | 324.32 | 350.06 |
| Cold restart append | 7/5 | 7/5 | 482150 | 170017 | 140.66 | 108.10 |
| Compaction (source physical rewrite) | 21/3 | 21/3 | 41322 | 51552 | 1415.63 | 1402.58 |

| New-session append | Whole bucket | 64 KiB segments |
| --- | ---: | ---: |
| Client CPU ms | 145.71 | 148.57 |
| Server CPU ms | 170 | 120 |
| Client peak RSS KiB | 263284 | 260400 |
| Client peak PSS KiB | 261902 | 259018 |
| Server peak RSS KiB | 48628 | 59352 |
| Server peak PSS KiB | 47823 | 58547 |

Destination download bytes fell from 481206 to 168720 on one new session.
The improvement is in changed bytes and touched payload size, not physical
request count. Bootstrap PUTs and sampled server memory increased. Native
CPU and memory are not Cloudflare billable CPU/duration or R2 activity.
Cold one-off reads and full snapshot scans may incur extra file requests.
Choose the layout by actual workload rather than advertise all cost
dimensions as improved. Manifest, per-bucket indexes and cursor dominate
remaining metadata amplification. See the [raw paired receipts](benchmarks/funes-segments-native-20261231.json).

Reproduce from the repository root (Linux):

```sh
FUNES_BENCH_METRICS=1 python scripts/test-funes-lance-cdc.py target/release/iotadb-server /path/to/funes 4096 0
FUNES_BENCH_METRICS=1 python scripts/test-funes-lance-cdc.py target/release/iotadb-server /path/to/funes 4096 65536
FUNES_STOCK_HUB=1 FUNES_TEST_MIGRATION=1 python scripts/test-funes-lance-cdc.py target/release/iotadb-server /path/to/funes 512 0
FUNES_STOCK_HUB=1 python scripts/test-funes-lance-cdc.py target/release/iotadb-server /path/to/funes 512 4096
python scripts/test-funes-segments.py target/release/iotadb-server
```

Stock `huggingface_hub==1.26.0` downloaded the pinned 512-session v2
snapshot (261 data files at the intentionally small 4 KiB test target)
after append, edit and deletion; all canonical records matched, no duplicates.
The explicit v1-to-v2 migration retained the durable cursor, exact data and
old pinned history without source payload reads. The 4 KiB target is a
stress test, not a recommended default.

For the product-facing introduction, see
[Turn agent memory into a private, versioned dataset with iotaDB and Funes](articles/funes-private-dataset-hub.md).

### Stock Hub LFS: CPU and resident memory, same native server

Re-executed regular Hub create/commit/delete, competing CAS, Parquet
10,000-row equality and native restart tests. Also exercised actual stock
Hub LFS streaming for two distinct file sizes with valid and invalid
capabilities, exact range, repository isolation and SIGKILL/recovery.
Numbers below are sequential loopback upload+commit and download+SHA-256
verification, with the same procfs sampling methodology.

| Payload | Phase | Wall ms | client CPU ms | server CPU ms | client RSS/PSS KiB | server RSS/PSS KiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 33 MiB + 4 B | Upload+commit | 526.9 | 171.16 | 510 | 40004/39052 | 16336/15528 |
| 33 MiB + 4 B | Download+verify | 449.9 | 403.06 | 210 | 70004/69049 | 27920/27112 |
| 128 MiB + 4 B | Upload+commit | 1370.6 | 413.06 | 1180 | 39872/38920 | 16076/15268 |
| 128 MiB + 4 B | Download+verify | 1293.5 | 1254.71 | 560 | 90368/89413 | 31360/30552 |

The 128 MiB upload and download were approximately 93.4 and 99.0 MiB/s
respectively. The client download used more memory than the server, so
do not mistake server RSS for total application memory. These figures
are sampled, not a guaranteed memory cap or parallel throughput claim.
Reproduce:

```sh
IOTADB_BENCH_METRICS=1 python scripts/test-hub-lfs.py target/release 33
IOTADB_BENCH_METRICS=1 python scripts/test-hub-lfs.py target/release 128
```

### Interoperability with the Wirefold Worker

The native server owns the dataset and [model](MODEL-REGISTRY.md) APIs here. [The Worker implementation in #72](https://github.com/webfold-ai/iotadb/pull/72) can instead use a dedicated R2 bucket and SQLite Durable Object for a repository. New Caretaker model publications can select nativeKind=model and model-only keys. Existing dataset-backed publications and Nexus datasets retain their current routes. The Worker has its own opt-in Xet codec. Native clients can continue using LFS or the separate Xet adapter. The native server does not advertise a built-in Xet CAS.

Run `python scripts/test-hub-write.py target/debug/iotadb-server` with the stock SDK and PyArrow. It exercises [the shared v1 contract](../scripts/hub_contract.py) against a new disposable repository. The same helper runs in the Worker contract suite when HUB_CONTRACT points to its absolute filename. Both sides must sort paths identically, omit false LFS flags, reject missing deletes and stale parents without publishing partial writes, and resolve a pinned snapshot after its folder is deleted. Matching content IDs allow a comparison across deployments. They do not transfer bytes, ACLs or branch state between deployments.
