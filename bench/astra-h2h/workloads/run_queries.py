#!/usr/bin/env python3
"""Pinned query-set runner for the Astra head-to-head baseline.

Runs every query in workloads/queries.json `iterations` times after a warmup, on the Astra query
node's OpenSearch-compatible endpoint (POST /_msearch), and records:
  * per-iteration wall latency (ms) -> p50/p95/p99/min/max/mean
  * hits returned (Astra reports hits.total.value = number of hits RETURNED)
  * the exact match count (sum of the date_histogram buckets of the SAME query, or the terms
    buckets for the aggregation queries) -- this is the correctness oracle
  * whether the exact count equals the corpus plan's expected value

Usage:
  python3 run_queries.py --queries /work/queries.json --plan /corpus/plan.json \
      --url http://astra-query:8081/_msearch --iterations 200 --warmup 10 --phase warm \
      --out /results/queries-warm.json
"""
from __future__ import annotations

import argparse
import json
import os
import time
import urllib.request


def _post(url: str, payload: bytes, timeout: float = 120.0):
    req = urllib.request.Request(url, data=payload, method="POST")
    req.add_header("Content-Type", "application/x-ndjson")
    t0 = time.perf_counter()
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        body = resp.read()
        status = resp.status
    return status, json.loads(body.decode("utf-8")), (time.perf_counter() - t0) * 1000.0


def _substitute(node, plan):
    if isinstance(node, str) and node.startswith("${") and node.endswith("}"):
        path = node[2:-1].split(".")
        cur = plan
        for part in path:
            cur = cur[part]
        return cur
    if isinstance(node, dict):
        return {k: _substitute(v, plan) for k, v in node.items()}
    if isinstance(node, list):
        return [_substitute(v, plan) for v in node]
    return node


def _resolve(path: str, plan):
    cur = plan
    for part in path.split("."):
        if isinstance(cur, list):
            cur = cur[int(part)]
        else:
            cur = cur[part]
    return cur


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


def _first_response(resp: dict) -> dict:
    responses = resp.get("responses") or []
    return responses[0] if responses else {}


def _exact_count(resp: dict) -> int:
    """Exact number of matching documents, taken from the aggregation of the SAME query."""
    agg = _first_response(resp).get("aggregations") or {}
    for name, body in agg.items():
        buckets = body.get("buckets")
        if isinstance(buckets, list):
            return sum(int(b.get("doc_count", 0)) for b in buckets)
    return 0


def _buckets(resp: dict) -> list:
    agg = _first_response(resp).get("aggregations") or {}
    out = []
    for _name, body in agg.items():
        for b in body.get("buckets", []) or []:
            out.append({"key": b.get("key"), "doc_count": int(b.get("doc_count", 0))})
    return out


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--queries", default="/work/queries.json")
    ap.add_argument("--plan", default="/corpus/plan.json")
    ap.add_argument("--url", default="http://astra-query:8081/_msearch")
    ap.add_argument("--dataset", default="astra-bench")
    ap.add_argument("--iterations", type=int, default=200)
    ap.add_argument("--warmup", type=int, default=10)
    ap.add_argument("--phase", default="warm")
    ap.add_argument("--out", default="/results/queries.json")
    args = ap.parse_args()

    with open(args.queries) as fh:
        qset = json.load(fh)
    with open(args.plan) as fh:
        plan = json.load(fh)

    dataset = args.dataset or qset.get("dataset", "astra-bench")
    results = []

    for q in qset["queries"]:
        count_body = _substitute(q["count_body"], plan)
        hits_body = _substitute(q["hits_body"], plan)
        expected = _resolve(q["oracle"], plan)

        def run(body):
            payload = (json.dumps({"index": dataset}) + "\n" + json.dumps(body) + "\n").encode("utf-8")
            status, resp, ms = _post(args.url, payload)
            first = _first_response(resp)
            hits = ((first.get("hits") or {}).get("total") or {}).get("value")
            return {
                "ms": ms,
                "status": status,
                "hits_returned": hits,
                "exact_count": _exact_count(resp),
                "buckets": _buckets(resp),
                "timed_out": first.get("timed_out"),
                "error": first.get("error"),
            }

        # warmup (not measured)
        warm_errors = []
        for _ in range(args.warmup):
            try:
                run(count_body)
                run(hits_body)
            except Exception as exc:  # noqa: BLE001
                warm_errors.append("%s: %s" % (type(exc).__name__, exc))

        count_lat: list[float] = []
        hits_lat: list[float] = []
        count_values: set[int] = set()
        hits_values: set[int] = set()
        bucket_values: list = []
        errors: list[str] = []
        statuses: set[int] = set()
        timed_out = 0
        t0 = time.perf_counter()
        for _ in range(args.iterations):
            try:
                r = run(count_body)
                count_lat.append(r["ms"])
                count_values.add(r["exact_count"])
                statuses.add(r["status"])
                if r["timed_out"]:
                    timed_out += 1
                if r["error"]:
                    errors.append(str(r["error"])[:200])
                bucket_values.append(r["buckets"])
            except Exception as exc:  # noqa: BLE001
                errors.append("%s: %s" % (type(exc).__name__, exc))
            try:
                r = run(hits_body)
                hits_lat.append(r["ms"])
                hits_values.add(r["hits_returned"] if r["hits_returned"] is not None else -1)
                statuses.add(r["status"])
                if r["timed_out"]:
                    timed_out += 1
                if r["error"]:
                    errors.append(str(r["error"])[:200])
            except Exception as exc:  # noqa: BLE001
                errors.append("%s: %s" % (type(exc).__name__, exc))
        elapsed = time.perf_counter() - t0

        oracle_match = None
        oracle_detail = None
        if isinstance(expected, list):
            # aggregation query: compare the bucket list (key -> doc_count)
            if bucket_values:
                got = sorted(bucket_values[0], key=lambda b: (-b["doc_count"], str(b["key"])))
                exp = sorted(expected, key=lambda b: (-b["doc_count"], str(b["key"])))
                oracle_match = ([(b["key"], b["doc_count"]) for b in got]
                                 == [(b["key"], b["doc_count"]) for b in exp])
                oracle_detail = {"expected": exp, "got": got}
        else:
            if count_values:
                oracle_match = (list(count_values)[0] == expected)
                oracle_detail = {"expected": expected,
                                  "got": sorted(count_values),
                                  "stable": len(count_values) == 1}

        results.append({
            "name": q["name"],
            "kind": q["kind"],
            "description": q["description"],
            "phase": args.phase,
            "iterations": args.iterations,
            "warmup": args.warmup,
            "count_request": {
                "latency_ms": {
                    "p50": round(percentile(count_lat, 0.50), 3),
                    "p95": round(percentile(count_lat, 0.95), 3),
                    "p99": round(percentile(count_lat, 0.99), 3),
                    "min": round(min(count_lat), 3) if count_lat else None,
                    "max": round(max(count_lat), 3) if count_lat else None,
                    "mean": round(sum(count_lat) / len(count_lat), 3) if count_lat else None,
                },
                "exact_count": sorted(count_values),
                "hit_count_is_stable": len(count_values) == 1,
            },
            "hits_request": {
                "latency_ms": {
                    "p50": round(percentile(hits_lat, 0.50), 3),
                    "p95": round(percentile(hits_lat, 0.95), 3),
                    "p99": round(percentile(hits_lat, 0.99), 3),
                    "min": round(min(hits_lat), 3) if hits_lat else None,
                    "max": round(max(hits_lat), 3) if hits_lat else None,
                    "mean": round(sum(hits_lat) / len(hits_lat), 3) if hits_lat else None,
                },
                "hits_returned": sorted(hits_values),
            },
            "oracle": {
                "path": q["oracle"],
                "expected": expected,
                "match": oracle_match,
                "detail": oracle_detail,
            },
            "http_statuses": sorted(statuses),
            "timed_out_count": timed_out,
            "errors": errors[:20],
            "error_count": len(errors),
            "wall_seconds": round(elapsed, 3),
        })

    out = {
        "phase": args.phase,
        "url": args.url,
        "dataset": dataset,
        "dataset_sha256": plan.get("dataset_sha256"),
        "corpus_events": plan.get("events"),
        "iterations_per_query": args.iterations,
        "warmup_per_query": args.warmup,
        "node": os.environ.get("BENCH_NODE", "cp1-mini1"),
        "queries": results,
    }
    out_dir = os.path.dirname(args.out)
    if out_dir:
        os.makedirs(out_dir, exist_ok=True)
    with open(args.out, "w") as fh:
        json.dump(out, fh, indent=1, sort_keys=True)
    for r in results:
        print("%-34s p50=%8.2fms p95=%8.2fms p99=%8.2fms exact=%s oracle=%s" % (
            r["name"],
            r["count_request"]["latency_ms"]["p50"],
            r["count_request"]["latency_ms"]["p95"],
            r["count_request"]["latency_ms"]["p99"],
            r["count_request"]["exact_count"],
            r["oracle"]["match"],
        ))


if __name__ == "__main__":
    main()
