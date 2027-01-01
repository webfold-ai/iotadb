#!/usr/bin/env python3
"""Export the canonical corpus to Astra's ingest format (OpenSearch bulk NDJSON).

Astra's only ingest API is the bulk API on the preprocessor node
(`POST /_bulk`, content-type application/x-ndjson, see
slackhq/astra docs/api/preprocessor_api.yaml). Each document is preceded by an action line:

    {"index":{"_index":"<dataset>","_id":"<id>"}}
    {"@timestamp":"...","level":"...","service":"...","message":"...","trace_id":"..."}

`<dataset>` must be a dataset that exists in the Astra manager (CreateDatasetMetadata).
There is NO OTLP ingest endpoint in Astra (the repo has a Zipkin API for traces only:
docs/api/zipkin_api.yaml), so bulk NDJSON is the whole ingest contract - which is what the
iotaDB side has to speak.

Usage:
  python3 export_bulk.py --in /corpus/corpus.jsonl --out /corpus/bulk.ndjson --dataset astra-bench
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import time


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--in", dest="src", default="/corpus/corpus.jsonl")
    ap.add_argument("--out", dest="dst", default="/corpus/bulk.ndjson")
    ap.add_argument("--dataset", default="astra-bench")
    args = ap.parse_args()

    t0 = time.time()
    sha = hashlib.sha256()
    docs = 0
    bytes_total = 0
    out_dir = os.path.dirname(args.dst)
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)

    with open(args.src, "r") as fin, open(args.dst, "wb") as fout:
        buf: list[str] = []
        for line in fin:
            line = line.rstrip("\n")
            if not line:
                continue
            doc = json.loads(line)
            action = json.dumps(
                {"index": {"_index": args.dataset, "_id": "e%d" % docs}},
                separators=(",", ":"),
            )
            buf.append(action)
            buf.append(line)
            docs += 1
            if len(buf) >= 40000:
                blob = ("\n".join(buf) + "\n").encode("utf-8")
                fout.write(blob)
                sha.update(blob)
                bytes_total += len(blob)
                buf = []
        if buf:
            blob = ("\n".join(buf) + "\n").encode("utf-8")
            fout.write(blob)
            sha.update(blob)
            bytes_total += len(blob)

    receipt = {
        "exporter": "bench/astra-h2h/corpus/export_bulk.py",
        "dataset": args.dataset,
        "docs": docs,
        "bulk_sha256": sha.hexdigest(),
        "bulk_bytes": bytes_total,
        "seconds": round(time.time() - t0, 3),
    }
    with open(args.dst + ".receipt.json", "w") as fh:
        json.dump(receipt, fh, indent=1, sort_keys=True)
    print(json.dumps(receipt, sort_keys=True))


if __name__ == "__main__":
    main()
