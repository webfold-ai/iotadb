# Fireshose DAG (d)

The fireshose queue, expressed as a webfold DAG. Each catalogue row is
4 tasks: **fetch → extract → resolve → write**.

| File | Description |
|---|---|
| `generate.py` | emits the queue from the world model (org.ndjson) |
| `queue.jsonl` | 4648 tasks for 1162 orgs × 4 stages |
| `queue_demo.jsonl` | first 8 tasks (2 orgs × 4 stages), for inspection |
| `runner.sh` | one possible execution model — invoke webfold capture per fetch task |

## Task graph

```text
seeds: catalogue's org.ndjson (one row per source organisation)
  fetch (webfold native backend, --backend native)
    → extract (to_blocks + render, markdown)
      → resolve (link to publisher Org + parent Dataset, ontology.*)
        → write (memoryfold ontology.org table)
```

The queue is JSONL, one task per line. Each task has:

```json
{
  "id": "task:www.legislation.gov.au:fetch:0001",
  "type": "fetch" | "extract" | "resolve" | "write",
  "url": "https://...",
  "target_table": "ontology.org" | "ontology.dataset" | "ontology.document" | "ontology.event",
  "depends_on": [list of upstream task ids],
  "source": "Webfold/memoryfold/au-corpus-inventory/fireshose/generate.py",
  "as_of": "2026-10-10T00:00:00Z",
  "params": {...}
}
```

The graph is acyclic within each org (linear 4-stage pipeline). Across orgs
it is independent: there are no edges between orgs.

## Sizes

- 1162 distinct orgs from `org.ndjson`
- 4 tasks per org (fetch → extract → resolve → write)
- 4648 tasks total
- Average task count per org: 4
- At webfold-dag's typical 32-task parallelism: ~145 wall-clock cycles per
  org (sequenced), but orgs run in parallel → ~4 stages total for the whole
  queue (with 32-way parallelism), plus the per-org fetch latency
  (~200ms-2s per page, dominated by network)

## Failure modes

A `fetch` task can fail with:

- `tls`           — 15 rows (mostly server-cert SAN mismatch; one EPA
                      handshake EOF worth a separate RUST_LOG=trace pass)
- `http_403`      — 26 rows (bot block; real-Chrome UA + Accept-Language
                      via the captive curl path fixes some, not all;
                      some sites do TLS fingerprinting)
- `http_404`      — 193 rows (catalogue has dead URLs; the fireshose's
                      resolve task surfaces them as `event:fetch_failure`
                      in ontology.event)
- `timeout`       — 23 rows
- `http_5xx`      — 12 rows
- `refused`       — 137 rows (user's local DNS hijacks to 192.0.2.3; the
                      SSRF guard rightly refuses)
- `http_400`      — 2 rows

Each failure produces a `ontology.event` row (kind: fetch_failure) with
the URL, status, error, error_detail, and latency. The fireshose's
post-mortem is `webfold verify --diff this.jsonl baseline.jsonl`.

## What this PR is NOT

- This is a **queue file**, not a runtime. The execution engine is the
  existing `webfold capture` (one URL → WARC + CDX) or the native
  `acquire` (the foundation beneath `webfold verify`). webfold-dag is
  the substrate's task graph pattern; this queue is what feeds it.
- The DAG substrate is in `Webfold/webfold-dag-rename` (the
  `yokoszn/webfold-dag-rename` branch, renaming the exad→dag surface).
  The fireshose reads this queue and schedules tasks through it.
- This is NOT a replacement for the existing RAG build (the AGOR-via-
  webfold sibling agent). It feeds that build; the resolve task writes
  back to memoryfold.

## Run

```sh
# emit the full queue
python3 generate.py --out queue.jsonl

# run a small slice via webfold-dag
webfold-dag run --file queue_demo.jsonl --parallel 8

# verify what the DAG did
webfold verify --file urls.txt --diff fresh.jsonl this.jsonl
```

Operately task: launch-corpus-australian-BeNqhdbEIAZzLgENF2whRa.
