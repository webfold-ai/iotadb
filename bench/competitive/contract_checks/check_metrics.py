#!/usr/bin/env python3
"""C2 contract check — BOTH SIDES (CONTRACTS.md C2).

Runs the pinned metrics query set against VictoriaMetrics (peer, :8428) and the
sangdb-telemetry-wire adapter (:8096) at the fixture-end timestamp, compares
group counts and per-group values (exact for max/count; documented tolerance for
rate — VM's extrapolation rule details are the residual), and prints the parity
verdict per query.

Usage: python3 contract_checks/check_metrics.py [--peer-url URL] [--wire-url URL] [--time T]
Exit 0 = parity holds within the contract tolerances; exit 1 names divergences.
Requires both services running with the same fixture imported.
"""
import argparse, json, sys, urllib.parse, urllib.request

PINNED = [
    ("sum(rate(requests_total[5m]))by(service)", 1e-2),  # residual = VM extrapolation rule details
    ("max_over_time(latency_ms[1h])", 0.0),              # must be EXACT
    ("count_over_time(requests_total[1h])", 0.0),        # must be EXACT
]
# Label semantics (verified against the live peer, encoded here so a regression
# is a test failure, not a discovery): max_over_time KEEPS __name__;
# count_over_time and sum() DROP it.
KEEP_NAME = {"max_over_time(latency_ms[1h])"}

def q(url, query, time):
    u = f"{url}/api/v1/query?" + urllib.parse.urlencode({"query": query, "time": str(time)})
    try:
        d = json.load(urllib.request.urlopen(u))
    except urllib.error.HTTPError as e:
        raise RuntimeError(f"{e.code} on {u} body={e.read()[:120]!r}") from None
    return {json.dumps(x["metric"], sort_keys=True): x["value"][1] for x in d["data"]["result"]}

def main():
    p = argparse.ArgumentParser()
    p.add_argument("--peer-url", default="http://127.0.0.1:8428")
    p.add_argument("--wire-url", default="http://127.0.0.1:8096/vm")
    p.add_argument("--time", type=int, default=1727686400, help="fixture-end epoch s (instant queries evaluate INSIDE the fixture window)")
    a = p.parse_args()

    fails = []
    for query, tol in PINNED:
        vm = q(a.peer_url, query, a.time)
        sg = q(a.wire_url, query, a.time)
        keep_name = query in KEEP_NAME
        norm = lambda d: {
            (lambda m: json.dumps({k: v for k, v in m.items() if keep_name or k != "__name__"}, sort_keys=True))(json.loads(k)): v
            for k, v in d.items()
        }
        nvm, nsg = norm(vm), norm(sg)
        if set(nvm) != set(nsg):
            only_vm = set(nvm) - set(nsg)
            only_sg = set(nsg) - set(nvm)
            fails.append(f"{query}: group sets differ (vm-only={len(only_vm)}, sangdb-only={len(only_sg)})")
            continue
        worst = 0.0
        for k in nvm:
            fa, fb = float(nvm[k]), float(nsg[k])
            rel = abs(fa - fb) / max(abs(fa), 1e-12)
            worst = max(worst, rel)
        ok = worst <= tol
        if not ok:
            fails.append(f"{query}: worst rel diff {worst:.2e} > tolerance {tol:.0e}")
        verdict = "EXACT" if worst == 0.0 else (f"OK (worst {worst:.2e})" if ok else "DIVERGE")
        print(f"{query:45s} groups vm={len(vm)} sangdb={len(sg)}  worst_rel={worst:.2e}  tol={tol:.0e}  {verdict}")

    if fails:
        print("\nC2 PARITY FAIL:")
        for f in fails:
            print("  ", f)
        sys.exit(1)
    print("\nC2 PARITY OK: pinned set within contract tolerances on both wires")

if __name__ == "__main__":
    main()
