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
  --approved-export --publish-main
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
does not change the main alias. The optional main alias is a single last-writer-
wins update, not compare-and-swap; omit it for independent immutable snapshots.
Only the caller's dataset publication process should write these reserved
refs. The existing Kleis gate applies; namespaces are paths, NOT tenant ACLs.
Use separate authenticated deployments for mutual tenant isolation.

## Read-only Hub-shaped API

Available on a durable lake server with the default `all` node role, behind the same HTTP
authentication. Use an authenticated client; there is no public endpoint
exception. Snapshot IDs are 64-digit SHA-256 content hashes, not Git commits.

| Request | Purpose |
| --- | --- |
| GET /api/datasets/org/repo | Current main snapshot ID and file list |
| GET /api/datasets/org/repo/revision/REV | Exact snapshot ID and file list |
| GET /api/datasets/org/repo/tree/REV?recursive=true&expand=false | Recursive root file listing (no Git tree metadata) |
| HEAD /datasets/org/repo/resolve/REV/data/train-00000.jsonl | Length, SHA-256 ETag, X-Repo-Commit |
| GET /datasets/org/repo/resolve/REV/data/train-00000.jsonl | Verified JSONL bytes |

REV is `main` or an exact 64-digit lowercase revision. GET checks the
manifest hash and the file's SHA-256 before returning bytes. HEAD uses the
manifest and stored version length without reading the whole file. Clients
should pin the returned revision rather than follow main on subsequent reads.

This is the dataset info and whole-file resolution subset of the Hub API.
It does not implement repository create/commit/list/search, model APIs,
Git, LFS/Xet, range resume, HF account credentials, or the datasets server.
The stock `huggingface_hub==1.26.0` client passed `HfApi.dataset_info`
and `hf_hub_download`, plus `snapshot_download` against the final native implementation. Full
`datasets` client compatibility is not certified; some clients assume
40-character Git commit hashes. Standard HTTP clients can use the routes above.
Do not advertise full Hub compatibility.

## Cost and format choices

- A 100-trajectory shard fits in one object when under 4 MB: one shard write,
  one manifest write and an optional main update instead of 100 file writes.
  Replays currently send conditional PUTs and verify existing bytes; they are
  not free and this is not an R2 billable-activity measurement.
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
