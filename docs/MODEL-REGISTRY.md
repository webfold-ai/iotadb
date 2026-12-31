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
