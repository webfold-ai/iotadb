#!/usr/bin/env python3
"""Acceptance harness for landscape-mcp. Run it; it decides pass/fail.

    python3 scripts/landscape_acceptance.py            # full acceptance + 10 questions
    python3 scripts/landscape_acceptance.py --quick    # latency gates only

Gates (from the task):
  1. initialize answers in under 1 second
  2. first query returns within 30 seconds cold (no cache file)
  3. warm query under 1 second (process restarted, cache file present)
  4. corpus size, cold and warm index build times reported
  5. the ten fixed questions re-reported against the grep -rIl baseline

Exit code 0 = all gates passed.
"""

import argparse
import json
import os
import statistics
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from landscape_bench import (  # noqa: E402
    BIN,
    MEMORY,
    QUESTIONS,
    Mcp,
    corpus_files,
    grep_baseline,
    pct,
    words,
)

CACHE = os.environ.get(
    "LANDSCAPE_CACHE", "/home/user/.cache/memoryfold/landscape-projects.idx"
)


def drop_cache():
    """Cold means cold: the cache file goes, and nothing else is touched."""
    if os.path.exists(CACHE):
        os.unlink(CACHE)


class Stopwatch:
    def __init__(self):
        self.mcp = None
        self.t0 = 0.0

    def start(self):
        self.t0 = time.perf_counter()
        self.mcp = Mcp()
        return self.mcp

    def stop(self):
        self.mcp.close()


def timed_call(mcp, method, params):
    t0 = time.perf_counter()
    r = mcp.call(method, params)
    return r, (time.perf_counter() - t0) * 1000.0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--quick", action="store_true", help="skip the ten questions")
    ap.add_argument("--repeats", type=int, default=10)
    ap.add_argument("--k", type=int, default=3)
    args = ap.parse_args()

    results = {}
    failures = []

    # ── gate 1: initialize under 1 s, cold (no cache at all) ────────────────
    drop_cache()
    print("COLD: no cache file, starting process ...", file=sys.stderr)
    w = Stopwatch()
    mcp = w.start()
    _, init_ms = timed_call(mcp, "initialize", {
        "protocolVersion": "2024-11-05",
        "capabilities": {},
        "clientInfo": {"name": "landscape-acceptance", "version": "1"},
    })
    _, list_ms = timed_call(mcp, "tools/list", {})
    print(f"  initialize {init_ms:.0f} ms, tools/list {list_ms:.0f} ms", file=sys.stderr)
    results["cold_initialize_ms"] = init_ms
    results["cold_tools_list_ms"] = list_ms

    # ── gate 2: first query within 30 s cold ───────────────────────────────
    first_query = "verify a worker completion claim with signed evidence"
    t0 = time.perf_counter()
    r = mcp.call("tools/call",
                 {"name": "landscape_search", "arguments": {"query": first_query, "k": args.k}},
                 timeout=120)
    first_ms = (time.perf_counter() - t0) * 1000.0
    status = r["result"]["structuredContent"].get("status")
    print(f"  first query {first_ms:.0f} ms (status: {status or 'ready'})", file=sys.stderr)
    results["cold_first_query_ms"] = first_ms
    results["cold_first_query_status"] = status or "ready"

    # warm query timings on the same (now built) process
    lat = []
    for _ in range(args.repeats):
        _, dt = timed_call(
            mcp, "tools/call",
            {"name": "landscape_search", "arguments": {"query": first_query, "k": args.k}})
        lat.append(dt)
    results["warm_query_median_ms"] = statistics.median(lat)
    results["warm_query_p95_ms"] = pct(lat, 95)

    cold_stats = mcp.call("tools/call", {"name": "landscape_stats", "arguments": {}})["result"]
    results["cold_corpus"] = {
        "repos": cold_stats.get("repos"), "files": cold_stats.get("files_read"),
        "records": cold_stats.get("records"), "mb": cold_stats.get("corpus_mb"),
        "cold_build_ms": cold_stats.get("build_ms"),
    }
    w.stop()

    # ── gate 3: warm restart ───────────────────────────────────────────────
    print("WARM: restarting process, cache file present ...", file=sys.stderr)
    w2 = Stopwatch()
    mcp2 = w2.start()
    _, init2_ms = timed_call(mcp2, "initialize", {
        "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "x", "version": "1"}})
    r2 = mcp2.call("tools/call",
                   {"name": "landscape_search", "arguments": {"query": first_query, "k": args.k}},
                   timeout=120)
    # Measured precisely: process spawn -> first query answer.
    warm_first_ms = (time.perf_counter() - w2.t0) * 1000.0
    warm_status = r2["result"]["structuredContent"].get("status")
    print(f"  warm restart: initialize {init2_ms:.0f} ms, first query {warm_first_ms:.0f} ms "
          f"(status: {warm_status or 'ready'})", file=sys.stderr)
    results["warm_restart_initialize_ms"] = init2_ms
    results["warm_restart_first_query_ms"] = warm_first_ms

    if args.quick:
        w2.stop()
    else:
        # ── gate 4: corpus size + the ten questions + baseline ──────────────
        files = corpus_files()
        print(f"baseline corpus: {len(files)} files", file=sys.stderr)
        rows = []
        for query, expected in QUESTIONS:
            sc = mcp2.call("tools/call",
                           {"name": "landscape_search", "arguments": {"query": query, "k": args.k}})
            hits = sc["result"]["structuredContent"]["hits"]
            got = []
            for h in hits:
                if h["repo"] not in got:
                    got.append(h["repo"])
            b_repos, b_ms = grep_baseline(query, files, args.k)
            rows.append({
                "query": query, "expected": expected, "top3": got,
                "hit": any(e in got for e in expected),
                "baseline_top3": b_repos,
                "baseline_hit": any(e in b_repos for e in expected),
                "baseline_ms": b_ms,
            })
        # landscape_stats returns its payload as the tool result directly.
        st = mcp2.call("tools/call", {"name": "landscape_stats", "arguments": {}})["result"]
        results["corpus"] = {
            "repos": st.get("repos"), "files": st.get("files_read"),
            "records": st.get("records"), "mb": st.get("corpus_mb"),
            "cold_build_ms": st.get("build_ms"), "cache_bytes": os.path.getsize(CACHE)
            if os.path.exists(CACHE) else 0,
        }
        w2.stop()
        results["questions"] = rows
        results["landscape_hits"] = sum(1 for r_ in rows if r_["hit"])
        results["baseline_hits"] = sum(1 for r_ in rows if r_["baseline_hit"])

    # ── verdict ────────────────────────────────────────────────────────────
    def gate(name, ok, detail):
        print(f"{'PASS' if ok else 'FAIL'}  {name}: {detail}")
        if not ok:
            failures.append(name)

    print()
    print("=" * 78)
    print("ACCEPTANCE")
    print("=" * 78)
    gate("initialize < 1000 ms (cold)", results["cold_initialize_ms"] < 1000,
         f"{results['cold_initialize_ms']:.0f} ms")
    gate("first query < 30000 ms (cold)", results["cold_first_query_ms"] < 30000,
         f"{results['cold_first_query_ms']:.0f} ms")
    gate("warm query < 1000 ms", results["warm_query_median_ms"] < 1000,
         f"median {results['warm_query_median_ms']:.0f} ms, p95 {results['warm_query_p95_ms']:.0f} ms")
    gate("warm restart first query < 1000 ms", results["warm_restart_first_query_ms"] < 1000,
         f"{results['warm_restart_first_query_ms']:.0f} ms")

    if not args.quick:
        c = results["corpus"]
        print()
        print(f"corpus: {c['repos']} repos, {c['files']} files, {c['records']} records, "
              f"{c['mb']} MB")
        print(f"cold index build: {results['cold_corpus']['cold_build_ms']} ms; "
              f"warm load: {c['cold_build_ms']} ms; cache file: {c['cache_bytes']/1024:.0f} KB")
        print()
        print("| # | question | expected | landscape top-3 | quality | baseline top-3 | quality | ms |")
        print("|---|---|---|---|---|---|---|---|")
        for i, r_ in enumerate(results["questions"], 1):
            print(f"| {i} | {r_['query']} | {'/'.join(r_['expected'])} | "
                  f"{', '.join(r_['top3']) or '-'} | {'HIT' if r_['hit'] else 'MISS'} | "
                  f"{', '.join(r_['baseline_top3']) or '-'} | "
                  f"{'HIT' if r_['baseline_hit'] else 'MISS'} | {r_['baseline_ms']:.0f} |")
        print()
        print(f"landscape top-3 hit rate: {results['landscape_hits']}/{len(results['questions'])}")
        print(f"grep -rIl baseline:       {results['baseline_hits']}/{len(results['questions'])}")

    print()
    if failures:
        print("FAILED GATES: " + ", ".join(failures))
        return 1
    print("ALL GATES PASSED")
    with open("docs/landscape-acceptance.json", "w") as fh:
        json.dump(results, fh, indent=2)
    return 0


if __name__ == "__main__":
    sys.exit(main())
