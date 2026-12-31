# A private Hub for agent memory and model checkpoints

A model's weights are only one part of the story. The datasets that trained it,
agent trajectories that evaluated it, and the memory used to make decisions
need durable, reviewable versions too. Lorelake is the versioned lake inside
iotaDB, and its Hub-shaped API keeps these artifacts in the same storage model
without requiring a second object store.

## Stay with familiar tooling

Set the stock Hugging Face client's endpoint to your private iotaDB service.
Use the usual repository creation, commit, file download and snapshot APIs.
Native model and dataset repositories are isolated namespaces even when they
have the same organization/name. Immutable revision IDs let a training job
or evaluation fetch the exact artifacts it used before.

For large model files, basic LFS streams the payload to content-addressed
storage. Use native credential scopes and disable Xet for this path. This
is not a claim of a complete Hugging Face Hub, Xet protocol support, or
inference/training hosted by iotaDB.

## Memory is data, not a special upload protocol

Funes exports incremental trajectories from its existing Lance index with
bounded segments. A real local indexed replay used no writes and one read.
Telos can publish explicitly reviewed memory logs or ATIF v2 traces through
the same Hub client. Nexus exposes an exact-head export of its authorized
managed corpus. Each memory publication includes an approved source digest
and a parent-checked commit to a private dedicated dataset, so retries do not
create redundant snapshots.

A private destination is still a data transfer. Review the selected files,
including any historical retractions, and use an appropriate destination
credential. No agent memory is automatically sent to an external service.

## What we actually measured

A local native release binary passed the stock Hugging Face client model and
dataset workflows, including 5 MiB model upload/download, 33 MiB dataset LFS,
revision pinning and restart recovery. The Telos entry point also published a
synthetic reviewed memory log with read-only replay. The Nexus source fixture
passed against the native destination; the actual native Nexus route still
requires execution. These are loopback results, not Cloudflare production
billing or throughput claims.

Read the [model registry and memory guide](../MODEL-REGISTRY.md) and the
[dataset and Funes guide](../DATASETS.md) to reproduce the supported workflows.
