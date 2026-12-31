# Turn agent memory into a private, versioned dataset with iotaDB and Funes

Agents create valuable data as they work: conversations, tool calls, results,
decisions and repeatable workflows. Keeping that data in local session logs
makes it hard to build curated evaluation sets, share approved trajectories
or retrieve a specific historical session. Re-exporting all of it whenever
one session changes is also expensive.

**iotaDB's Lorelake brings private dataset storage, a Hugging Face-compatible
dataset API and incremental Funes export together in one durable store.**
It is a practical alternative for teams that want to self-host their
trajectory datasets, not a claim to reproduce the entire Hugging Face Hub.

## Your existing tooling, your storage

The native server supports private dataset creation, bounded regular-file
commits, basic LFS streaming, immutable snapshot reads, exact repository
credentials and Parquet imports. Existing Python clients can select the
iotaDB endpoint; no custom Hub client is required for the tested operations.

Funes is the proof-of-use integration. Keep using the stock Funes application
to index your transcripts and build embeddings. The iotaDB synchronization
client reads the native Lance dataset, identifies affected sessions and
invokes the stock Funes ATIF exporter. It publishes complete trajectories
and an atomic checkpoint to Lorelake. It never substitutes an independently
maintained memory database for Funes.

For an authorized private dataset, run the [Funes quickstart](../DATASETS.md#quickstart-private-hub-and-funes).
Then retrieve the exact published version using stock Python tooling:

```python
import os
from huggingface_hub import HfApi, snapshot_download

endpoint = os.environ["HF_ENDPOINT"]
token = os.environ["IOTADB_TOKEN"]
repo = "team/agent-memory"
revision = HfApi(endpoint=endpoint, token=token).dataset_info(repo).sha
snapshot = snapshot_download(
    repo, repo_type="dataset", revision=revision,
    endpoint=endpoint, token=token,
    allow_patterns="data/*.jsonl",
)
```

The pinned files contain the current ATIF records, without tombstones or
duplicate old versions. Consumers can use JSONL directly or convert it to
their preferred training/evaluation format. The separately authenticated
range interface also retrieves a single verified indexed trajectory.

## What changes when incremental really means incremental?

In a 4,096-session synthetic benchmark, the native Lance incremental path
read two payload rows for one new session, compared with 8,193 for the initial
import. No-change polling read zero payload rows and made zero destination
writes. The source metadata, cursor and data stayed consistent across forced
native server restarts. Stock Funes indexing, embeddings, tool outputs,
session append and replay were tested separately against the native server.

We then compared the original bucket-rewrite layout and a 64 KiB
copy-on-write segment layout on the same synthetic workload and server
binary. For one new session:

| Metric | Whole bucket | Bounded segments |
|---|---:|---:|
| Destination upload | 481,723 B | 169,214 B |
| Destination download | 481,206 B | 168,720 B |
| GET / PUT requests | 7 / 5 | 7 / 5 |
| Publication time | 266 ms | 218 ms |
| Client CPU time | 146 ms | 149 ms |
| Server CPU time | 170 ms | 120 ms |
| Sampled server peak RSS | 47.5 MiB | 58.0 MiB |
| Sampled server peak PSS | 46.7 MiB | 57.2 MiB |

That's 65% less destination traffic in each direction for this append.
The smaller segments did not reduce request count, and the measured server
resident memory was higher. Bootstrap also used 120 PUTs instead of 36.
This is a trade-off for frequently changing datasets, not a blanket
performance or cloud-cost win. The [complete receipts](../benchmarks/funes-segments-native-20261231.json)
include initial import, changes, deletion, compaction, restart, RSS, PSS and
CPU time. These are single sequential native loopback measurements, not
production Cloudflare billing or concurrent throughput.

## Why keep data in a standard dataset representation?

Content-addressed files and exact revisions let evaluation consumers pin a
known dataset. A compact segment replacement retains unchanged immutable
files and publishes a manifest that includes the new checkpoint. Readers
don't have to replay a private event format or apply deletes themselves.
Stock Hugging Face dataset metadata and snapshot downloads were verified
against the segmented layout after edits and deletions.

The current qualification is for private **dataset** API operations and
basic Hub LFS on the native server. It does not certify the entire Hub,
native Xet, the Funes remote-memory push/pull protocol, managed Workers LFS,
or production deployment. The synchronization client uses upstream
Lance Python bindings, while persistent state lives in the Rust iotaDB server.

**Try it:** [private dataset API and Funes guide](../DATASETS.md).
For an existing Funes memory, export only data you are authorized to share.
Agent transcripts can include secrets, personal data and unredacted tool
results. Keep the destination private and grant exact repository access.
