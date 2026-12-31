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
# Set IOTADB_TOKEN to the scoped Kleis key using your secret manager.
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
refs. The existing Kleis gate applies; namespaces are paths, NOT tenant ACLs.
Use separate authenticated deployments for mutual tenant isolation.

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

This implements private dataset create, regular-file commit, info and whole-file resolution. Commit uses a single native durable transaction, and accepts a parent of 64 lowercase hexadecimal characters or an exact 40-character prefix for stock clients. Configure IOTADB_HUB_ORIGIN to the public HTTPS origin. It does not implement repository list/search, model APIs,
Git, LFS/Xet, range resume, HF account credentials, or the datasets server.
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
This does not expose arbitrary remote URL import or LFS/Xet. The current
authentication boundary is the deployment, not per-dataset ACLs. Use separate
deployments for mutually untrusted tenants.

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
