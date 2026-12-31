# Shared inventory and stock model clients (2027-01-01)

The existing Corpusforge publisher accepts `--inventory-dir NEW_DIR --wirefold-inventory PATH`.
The source ID, source manifest hash, private destination tree, content digests, and parent
commit remain authoritative. The receipt binds the inventory root to the reviewed source
manifest and committed Hub revision. Retain that receipt in trusted state; reuse using
`--reuse-inventory SOURCE_MANIFEST_SHA256 INVENTORY_SHA256` with the same inventory directory.
The source verifier still runs on each publication; unchanged index preparation is removed.
The publisher does not persist the root inside the Hub or authorize deletes from a membership diff.

Native end-to-end fixture: 4,197,055 initial payload bytes (18 files), 526,660 on one changed
shard (2 files, including manifest), zero unchanged or post-restart payload. First creation
373 ms, delta 131 ms, unchanged reuse 46/33/36 ms (single run). Two unchanged index roots
need only two manifest reads and no bucket reads. Delta requires three bucket reads, 128 bytes.
OpenCompute's pinned workerd binary ran the same Worker under local Miniflare orchestration;
R2 and SQLite DO were local, not managed Cloudflare. See test-corpus-shards-edge.py.
No production deployment.

## Transparent ZipNN-compatible stock client

The opt-in loopback resolve endpoint restores canonical safetensors from independently
pinned model archive descriptors. It exposes the standard HEAD/GET/range resolve path to
unmodified Transformers and PEFT, with a distinct local bearer token and exact revisions.
It does not implement a general Hub API, publish canonical files, or decode inside Workers.

Example (set HUB_TOKEN and LOCAL_HF_TOKEN in environment, local token >=32 characters):
```
python scripts/tensor-model.py --endpoint https://your-authorized-hub \
  --snapshot org/base REVISION ARCHIVE_SHA256 \
  --snapshot org/adapter REVISION ARCHIVE_SHA256
```
Set HF_ENDPOINT to the printed loopback URL in the client process before import;
pass LOCAL_HF_TOKEN as the usual token argument and the exact revision.
Archive data and canonical files are materialized to private temporary disk for the lifespan
of the endpoint; this is not sparse tensor streaming. Do not bind the sidecar publicly.

Real local iotaDB Hub: Transformers 4.57.3, PEFT 0.18.0, Torch 2.9.1+cpu, one trained
LoRA step. Base archive 2,261,072 vs 2,715,880 bytes (16.75% reduction);
adapter 37,607 vs 40,726 bytes (7.66% reduction). Stock clients in a separate
process loaded both via HTTP resolve, logits exactly equal. Authorization and Range
checks passed. Stock client process including import: 7.8–11.1 s in two observed runs.
This is not a large-model throughput claim.

## Process-tree resources

Linux 50 ms sample interval, sum of readable processes' RSS and PSS, not isolated
library memory and not a cloud invoice. Tests include server startup and restart;
the model workload includes Python/Torch imports and LoRA training.

| Workload | Wall s | CPU user+system s | Peak sampled RSS KiB | Peak sampled PSS KiB |
|---|---:|---:|---:|---:|
| Native verified corpus publication with reuse | 1.551 | 1.469 | 75,736 | 71,839 |
| OpenCompute workerd via Miniflare with reuse | 4.021 | 4.301 | 380,600 | 366,095 |
| Native model/adapter HTTP compatibility | 22.020 | 24.515 | 898,920 | 774,452 |

Run `scripts/bench-process-tree.py -- <test-command>`. Short spikes may be missed;
unreadable processes are counted separately, and shared RSS can double-count pages.

With retained index roots in the OpenCompute-workerd test, initial publication
1,438 ms, delta 174 ms, and unchanged reuse 52/46/62 ms (single run).
The test checks the old immutable Hub revision and actual delta; no-op publication
and process restart both retain the same index root.

Stock workerd (Miniflare default binary, same exact local Worker contract and fixture):
initial 1,240 ms, changed 176 ms, unchanged reuse 102/57/62 ms; 4.208 s end-to-end,
4.434 CPU seconds; 381,752 KiB peak sampled aggregate RSS and 367,256 KiB PSS.
Both stock and OpenCompute-workerd runs used emulated storage bindings and the same
reviewed roots. Single full test runs, not statistically qualified cross-runtime
latency distributions.
