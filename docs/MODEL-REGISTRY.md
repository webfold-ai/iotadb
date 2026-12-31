# Private model registry and reviewed agent memory

Use the same stock `huggingface_hub` client against native iotaDB. Model and dataset
repositories have independent durable refs and LFS authorization, even when their
names or blob hashes match. The existing dataset and Funes paths are unchanged.

## Registry quickstart

Set `HF_ENDPOINT` to the HTTPS native endpoint (loopback for development),
`HF_TOKEN` to a model-scoped key, and `HF_HUB_DISABLE_XET=1` for the basic
LFS transport. Provision repository-specific keys with `iotadb-mint-key`
using `--model-read org/model` or `--model-write org/model`.

```python
from huggingface_hub import HfApi, CommitOperationAdd, hf_hub_download
api = HfApi()
api.create_repo("org/model", repo_type="model", private=True, exist_ok=True)
head = api.model_info("org/model").sha
receipt = api.create_commit(
    "org/model", repo_type="model", parent_commit=head[:40],
    operations=[CommitOperationAdd("config.json", b'{"model_type":"bert"}')],
    commit_message="Version model config",
)
hf_hub_download("org/model", "config.json", revision=receipt.oid)
```

Models support create, info, refs, root tree, commits/add/delete, preupload,
basic LFS batch and streaming, and exact revision reads. Operator-only list
supports author, simple search and bounded limit. Scoped readers cannot list
the tenant or access a same-name dataset. Revisions are immutable; only main
is writable. This is registry storage, not model serving, training, Git hosting,
arbitrary branches/tags, full Hub search, or native Xet compatibility.
Never load untrusted weights or executable repository code.

## Agent memory publication

Publish an intentionally selected source to a **private, dedicated dataset**
on iotaDB or Hugging Face with stock Hub API. Use separate scoped credentials,
review exact bytes locally, and set `HUB_TOKEN` only for your chosen destination.
No background upload or automatic discovery of memories is performed.

```sh
sha256sum /path/to/.intent/memory.jsonl
python scripts/publish-memory.py --hub-origin "$HF_ENDPOINT" \
  --dataset org/telos-memory --source-id project-a \
  --reviewed-sha256 "$REVIEWED_SHA256" --approved-export \
  telos --memory-file /path/to/.intent/memory.jsonl --include-history
```

History includes superseded and retracted records. Review them as well; never
publish secrets, third-party data or customer memory without explicit approval.
For a reviewed Telos ATIF v2 export, choose `telos-atif --atif-file PATH`
instead. For a Nexus corpus export, use the authenticated Member route
`GET /datasets/:id/export/:revision`, review its bytes, and run
`nexus --nexus-origin ORIGIN --nexus-dataset ID --nexus-revision SHA256`
with a separate `NEXUS_TOKEN`. The exact current revision is required.
The publisher stores source metadata and JSONL in one parent-checked commit;
unchanged replay verifies the pinned object and performs no writes. The source
binding cannot silently switch. This is a reviewed snapshot, not streaming CDC
for all Telos/Nexus memory stores. Source limit is 128 MiB for Telos and 4 MB
for Nexus export. No actual external publication is part of tests.

## Verification

```sh
HF_HUB_DISABLE_XET=1 python scripts/test-hub-models.py target/release/iotadb-server
HF_HUB_DISABLE_XET=1 python scripts/test-publish-memory.py target/release/iotadb-server
```

Stock huggingface_hub 1.26.0 against an actual local release binary: model
create/list/refs/commit/delete, same-name kind isolation, scope isolation,
5 MiB basic LFS (109.70 ms upload, 93.94 ms download in one loopback run),
pinned reads, stale CAS and SIGKILL restart passed. Existing stock dataset
commit/Parquet and 33 MiB LFS regression passed. Funes actual indexed replay
performed 0 PUTs and 1 GET. Memory publication exercised real native durable
iotaDB using synthetic Telos memory/ATIF and Nexus manifest fixtures; replay,
binding, pinned history and restart passed. Native Nexus server, live Hugging
Face, production R2/DO and Xet are not qualified by these runs.


## Fine-tuning checkpoint artifacts

After a local trainer saves a checkpoint folder, publish it using stock
`HfApi.upload_folder`, with the scoped model writer and the observed parent:

```python
head = api.model_info("org/model").sha
receipt = api.upload_folder(
    repo_id="org/model", repo_type="model",
    folder_path="./adapter-checkpoint", parent_commit=head[:40],
    commit_message="Publish fine-tuning checkpoint",
)
```

Supports the usual storage layout (adapter config, safetensors, model card,
other opaque files). The stateless `/api/validate-yaml` endpoint checks card
front matter boundaries, limits request size and returns a warning that full
Hub YAML schema validation is not implemented. A scoped reader or a writer
of a different kind cannot call this preflight. This does not run a trainer
or guarantee every Transformers/PEFT loading workflow.

The actual native stock-client test published a synthetic adapter checkpoint
using `upload_folder`, downloaded its pinned files byte for byte and recovered
after SIGKILL. On the final release binary the 5 MiB model loopback test measured
173.29 ms upload / 67.23 ms download; 15.78 ms tiny adapter folder commit.
Native server peak RSS/PSS: upload 12,600/11,784 KiB, download 16,736/15,920 KiB,
adapter 16,796/15,980 KiB. The Python client peak RSS/PSS and sampled CPU
are recorded in [the benchmark receipt](benchmarks/model-registry-native-20270101.json).
These single-process, single-run, 25 ms sample peaks are not concurrency
or Cloudflare billing results.


## Continuous memory CDC (explicitly opt in)

Use a new, private, dedicated dataset. This is a different layout from the
reviewed snapshot publisher. Operator approval covers **future** changes of
one explicitly selected source, including historical retractions for Telos.
Do not enable this against unreviewed sensitive or customer data. Use separate
source and destination credentials and do not export tokens in logs.

```sh
python scripts/memory-cdc.py --hub-origin "$HF_ENDPOINT" --dataset org/telos-cdc \
  --source-id project-a --approve-continuous-export --interval 30 \
  telos --memory-file /path/to/.intent/memory.jsonl --include-history

python scripts/memory-cdc.py --hub-origin "$HF_ENDPOINT" --dataset org/nexus-cdc \
  --source-id corpus-a --approve-continuous-export --interval 30 \
  nexus --nexus-origin "$NEXUS_ORIGIN" --nexus-dataset corpus-a --workspace "$WORKSPACE_ID"
```

Use HUB_TOKEN for the destination, NEXUS_TOKEN for Nexus. Set interval 0 for
a single scheduled cycle. The cursor and immutable, content-addressed JSONL
segments are committed atomically with parent CAS. Each cycle reads the pinned
cursor; restart and uncertain acknowledgment therefore do not depend on local
state. A no-op creates no commit. Telos hashes the committed prefix each time,
so local read I/O is O(history) for rewrite detection, but only complete appended
lines are transferred. A torn tail is deferred; truncation or modification of
the committed prefix fails closed. Nexus checks Member access and current head
first; on change it fetches a bounded current manifest, partitions records
using the existing Funes segment helpers, and uploads only changed segments.
Removed samples disappear from the new head; immutable historical revisions
are retained. No continuous CDC for arbitrary other stores or ATIF is implied.

Nexus source fixture, real native destination: 256 sample initial 271,250 bytes,
unchanged head one source GET / 128 bytes / zero payload writes, one modification
and one deletion 39,243 payload bytes in two changed segments. Telos 294,546-byte
initial log, one 130-byte append, zero writes on replay, restart and torn tail
tested. Source prefix reads remain full scans; these are logical payload counts,
not Cloudflare R2 operations. Max 4,000 segments and 1 MB cursor, 3 MB Telos
new data per cycle and 4 MB Nexus export. Bounded commits reserve space for the
cursor and cap the estimated NDJSON body at 5.8 MB and edits below 256.
A Nexus delta exceeding one commit fails closed; no partial head is published.
A 4,005,120-byte Telos append drained in two commits (2,903,712 and
1,101,408 bytes), with no-op replay. Rotate explicitly into a fresh dataset
at the limits; no unbounded automatic compaction. The actual native Nexus
service was not executed here. No user data was published.

## Actual Transformers / PEFT qualification

```sh
python scripts/test-transformers-peft.py target/release/iotadb-server
```

PyTorch 2.9.1 CPU, Transformers 4.57.3, PEFT 0.18.0, stock Hub 0.36.0.
A tiny randomly initialized BERT was pushed using the actual Transformers
`push_to_hub`, loaded by immutable revision, trained for one LoRA step, and
pushed using actual PEFT. Loading pinned base and adapter revisions with
separate scoped credentials reproduced logits exactly. The base push took
64.30 ms and adapter push 33.69 ms in a single loopback run. PEFT's optional
unauthenticated base card lookup received 401 and was ignored by upstream;
the explicit base reader remained separate. No external pretrained weights
or real training dataset were used.

[CDC and PEFT evidence](benchmarks/memory-cdc-peft-native-20270101.json).
For the newer Worker Xet codec and cross-engine parity receipts, see
[iotaDB #72](https://github.com/webfold-ai/iotadb/pull/72). The native Hub
still uses the matching scoped Xet adapter, not a native CAS server.
