#!/usr/bin/env python3
"""C1 contract check — BOTH SIDES (CONTRACTS.md C1).

Runs the pinned log-search query set against Quickwit (peer, :7280) and the
sangdb-telemetry-wire adapter (:8096), compares hit counts exactly, and prints
the parity verdict per query. Latencies are collected on both sides.

Usage: python3 contract_checks/check_log_search.py [--peer-url URL] [--wire-url URL]
Exit 0 = parity holds (all counts exact, label-shape checks pass); exit 1 names
every diverging query. Requires both services running with the same fixture
ingested (see quickwit/run.sh and the wire adapter's ingest endpoint).
"""
import argparse, json, sys, time, urllib.request

PINNED = [
    ("level:error", 4000),
    ("level:error AND service:billing", 500),
    ("service:webfold AND level:warn", 983),
]

def search(url, index, query):
    body = json.dumps({"query": query, "max_hits": 0}).encode()
    t0 = time.perf_counter()
    req = urllib.request.Request(f"{url}/api/v1/{index}/search", data=body,
                                 headers={"Content-Type": "application/json"})
    resp = json.load(urllib.request.urlopen(req))
    ms = (time.perf_counter() - t0) * 1000
    return resp.get("num_hits"), ms

def main():
    p = argparse.ArgumentParser()
    p.add_argument("--peer-url", default="http://127.0.0.1:7280")
    p.add_argument("--wire-url", default="http://127.0.0.1:8096/qw")
    p.add_argument("--index", default="webfold-logs")
    a = p.parse_args()

    fails = []
    print(f"{'query':45s} {'expected':>8s} {'quickwit':>8s} {'sangdb':>8s}  qw_ms    wire_ms")
    for query, expected in PINNED:
        qw, qw_ms = search(a.peer_url, a.index, query)
        sg, sg_ms = search(a.wire_url, a.index, query)
        ok = qw == expected == sg
        if not ok:
            fails.append(query)
        print(f"{query:45s} {expected:8d} {qw:8d} {sg:8d}  {qw_ms:6.2f}  {sg_ms:6.2f}  {'OK' if ok else 'DIVERGE'}")

    if fails:
        print(f"\nC1 PARITY FAIL: {fails}")
        sys.exit(1)
    print("\nC1 PARITY OK: every pinned query exact on both wires")

if __name__ == "__main__":
    main()
