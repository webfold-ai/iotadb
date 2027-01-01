#!/usr/bin/env python3
"""Bulk ingest driver for the Astra head-to-head baseline.

Astra's only ingest API is the OpenSearch-style bulk API on the preprocessor node:
    POST http://astra-preprocessor:8086/_bulk   Content-Type: application/x-ndjson
with one action line + one document line per event (see corpus/export_bulk.py).
There is no OTLP endpoint in Astra.

The driver measures:
  * ingest throughput (events/s and MB/s of the request payload) over the whole corpus
  * per-batch latency distribution
  * the fresh-data visibility latency: how long after an accepted bulk POST a freshly ingested
    document becomes visible to a query on the query node (i.e. the full
    preprocessor -> Kafka -> indexer -> chunk commit -> manager snapshot -> cache -> query path)

Usage:
  python3 ingest_bulk.py --bulk /corpus/bulk.ndjson --out /results/ingest.json \
      --preprocessor http://astra-preprocessor:8086/_bulk --query http://astra-query:8081/_msearch
"""
from __future__ import annotations

import argparse
import json
import os
import time
import urllib.request
import uuid


def _post(url: str, payload: bytes, content_type: str, timeout: float = 120.0):
    req = urllib.request.Request(url, data=payload, method="POST")
    req.add_header("Content-Type", content_type)
    t0 = time.perf_counter()
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        body = resp.read()
        status = resp.status
    return status, body, (time.perf_counter() - t0) * 1000.0


def _msearch(url: str, dataset: str, body: dict, timeout: float = 60.0):
    payload = (json.dumps({"index": dataset}) + "\n" + json.dumps(body) + "\n").encode("utf-8")
    status, raw, ms = _post(url, payload, "application/x-ndjson", timeout=timeout)
    return status, json.loads(raw.decode("utf-8")), ms


def percentile(values: list[float], p: float) -> float:
    if not values:
        return float("nan")
    s = sorted(values)
    if len(s) == 1:
        return s[0]
    k = (len(s) - 1) * p
    lo = int(k)
    hi = min(lo + 1, len(s) - 1)
    frac = k - lo
    return s[lo] * (1 - frac) + s[hi] * frac


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--bulk", default="/corpus/bulk.ndjson")
    ap.add_argument("--preprocessor", default="http://astra-preprocessor:8086/_bulk")
    ap.add_argument("--query", default="http://astra-query:8081/_msearch")
    ap.add_argument("--dataset", default="astra-bench")
    ap.add_argument("--batch-docs", type=int, default=5000)
    ap.add_argument("--batch-bytes", type=int, default=4 * 1024 * 1024)
    ap.add_argument("--out", default="/results/ingest.json")
    ap.add_argument("--marker", default="")
    ap.add_argument("--rate", type=float, default=0.0,
                    help="events per second ceiling for the ingest (0 = unthrottled)")
    args = ap.parse_args()

    marker = args.marker or ("freshmarkertoken" + uuid.uuid4().hex[:12])
    t_start = time.time()
    t0 = time.perf_counter()
    docs = 0
    payload_bytes = 0
    batches: list[dict] = []
    failed_total = 0
    total_docs_reported = 0
    errors: list[str] = []

    buf: list[str] = []
    buf_bytes = 0
    cur_docs = 0

    def flush() -> None:
        nonlocal buf, buf_bytes, cur_docs, docs, payload_bytes, failed_total, total_docs_reported
        if not buf:
            return
        payload = ("\n".join(buf) + "\n").encode("utf-8")
        try:
            status, body, ms = _post(args.preprocessor, payload, "application/x-ndjson")
            parsed = {}
            try:
                parsed = json.loads(body.decode("utf-8"))
            except Exception:
                parsed = {"raw": body[:200].decode("utf-8", "replace")}
            failed = int(parsed.get("failedDocs", 0) or 0)
            total = int(parsed.get("totalDocs", 0) or 0)
            failed_total += failed
            total_docs_reported += total
            batches.append({
                "docs": cur_docs,
                "bytes": len(payload),
                "status": status,
                "ms": round(ms, 3),
                "reported_total_docs": total,
                "reported_failed_docs": failed,
                "error": parsed.get("errorMsg"),
            })
            docs += cur_docs
            payload_bytes += len(payload)
        except Exception as exc:  # noqa: BLE001 - record the failure, keep going
            detail = ""
            try:
                detail = exc.read().decode("utf-8", "replace")[:400]
            except Exception:
                detail = ""
            errors.append("%s: %s %s" % (type(exc).__name__, exc, detail))
            batches.append({"docs": cur_docs, "bytes": len(payload), "status": -1,
                            "ms": None, "error": str(exc), "error_body": detail,
                            "payload_head": payload[:160].decode("utf-8", "replace")})
        buf = []
        buf_bytes = 0
        cur_docs = 0

    with open(args.bulk, "r") as fh:
        pending = None
        for line in fh:
            line = line.rstrip("\n")
            if not line:
                continue
            if pending is None:
                # the bulk format is (action line, document line) pairs: only ever flush on a
                # pair boundary, otherwise the next request starts with a document and the
                # OpenSearch bulk parser rejects it.
                pending = line
                continue
            buf.append(pending)
            buf.append(line)
            buf_bytes += len(pending) + len(line) + 2
            cur_docs += 1
            pending = None
            if cur_docs >= args.batch_docs or buf_bytes >= args.batch_bytes:
                flush()
                if args.rate > 0:
                    # pace the ingest: Astra's indexer must be able to roll the chunk over to S3
                    # before the next chunk starts, or it dies with ChunkRollOverException.
                    target = docs / args.rate
                    drift = target - (time.perf_counter() - t0)
                    if drift > 0:
                        time.sleep(drift)
    flush()
    ingest_s = time.perf_counter() - t0

    latencies = [b["ms"] for b in batches if b.get("ms") is not None]

    # ---- fresh-data visibility -----------------------------------------------------------
    # The probe waits for the LAST document of the corpus (the generator records its trace id in
    # plan.json) to become visible on the query node. No extra document is injected into the
    # dataset, so the pinned query set's oracle stays exact.
    plan = {}
    try:
        with open("/corpus/plan.json") as fh:
            plan = json.load(fh)
    except Exception:
        plan = {}
    last_event = plan.get("last_event") or {}
    marker = str(last_event.get("trace_id") or "")
    probe_ts_ms = int(last_event.get("timestamp_ms") or 0)
    ingest_done_at = time.perf_counter()
    visibility_s = None
    visibility_ms = None
    poll_count = 0
    poll = {
        "size": 0,
        "query": {"query_string": {"query": '"%s"' % marker}},
        "aggs": {"count": {"date_histogram": {"field": "@timestamp",
                                              "interval": "1d", "min_doc_count": 0}}},
    }
    deadline = ingest_done_at + 900.0
    while time.perf_counter() < deadline:
        poll_count += 1
        try:
            _s, resp, _ms = _msearch(args.query, args.dataset, poll, timeout=30.0)
            buckets = (resp.get("responses") or [{}])[0].get("aggregations", {}) \
                              .get("count", {}).get("buckets", [])
            total = sum(int(b.get("doc_count", 0)) for b in buckets)
            if total > 0:
                visibility_s = time.perf_counter() - ingest_done_at
                visibility_ms = (visibility_s) * 1000.0
                break
        except Exception:  # noqa: BLE001
            pass
        time.sleep(1.0)

    result = {
        "ingest": {
            "url": args.preprocessor,
            "dataset": args.dataset,
            "bulk_file": args.bulk,
            "docs_sent": docs,
            "payload_bytes": payload_bytes,
            "wall_seconds": round(ingest_s, 3),
            "events_per_second": round(docs / ingest_s, 2) if ingest_s > 0 else None,
            "mb_per_second": round(payload_bytes / ingest_s / (1024 * 1024), 4) if ingest_s > 0 else None,
            "batches": len(batches),
            "batch_docs": args.batch_docs,
            "batch_bytes_cap": args.batch_bytes,
            "batch_unit": "documents (one action line + one document line each)",
            "rate_limit_events_per_second": args.rate or None,
            "batch_latency_ms": {
                "p50": round(percentile(latencies, 0.50), 3),
                "p95": round(percentile(latencies, 0.95), 3),
                "p99": round(percentile(latencies, 0.99), 3),
                "max": round(max(latencies), 3) if latencies else None,
            },
            "reported_total_docs": total_docs_reported,
            "reported_failed_docs": failed_total,
            "errors": errors[:20],
            "error_count": len(errors),
            "per_batch": batches,
        },
        "fresh_data_visibility": {
            "_comment": "the last corpus document (trace id in plan.json) polled on the query "
                        "node after the ingest finished; no extra document is injected",
            "probe_trace_id": marker,
            "probe_timestamp_ms": probe_ts_ms,
            "ingest_done_at": ingest_done_at,
            "visible_after_ms": round(visibility_ms, 1) if visibility_ms is not None else None,
            "visible_after_seconds": round(visibility_s, 3) if visibility_s is not None else None,
            "poll_count": poll_count,
        },
        "node": os.environ.get("BENCH_NODE", "cp1-mini1"),
        "started_at_epoch": t_start,
    }
    out_dir = os.path.dirname(args.out)
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)
    with open(args.out, "w") as fh:
        json.dump(result, fh, indent=1, sort_keys=True)
    print(json.dumps({
        "docs_sent": docs,
        "events_per_second": result["ingest"]["events_per_second"],
        "mb_per_second": result["ingest"]["mb_per_second"],
        "failed": failed_total,
        "visible_after_ms": result["fresh_data_visibility"]["visible_after_ms"],
    }, sort_keys=True))


def _now_iso() -> str:
    return _iso(int(time.time() * 1000))


def _iso(ms: int) -> str:
    """epoch millis -> ISO-8601 UTC with milliseconds"""
    t = ms / 1000.0
    whole = int(t // 1)
    frac = int(round((t - whole) * 1000)) % 1000
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(whole)) + ".%03dZ" % frac


if __name__ == "__main__":
    main()
