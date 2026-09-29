#!/usr/bin/env python3
"""Deterministic namespace/table naming fixture for C5 (CONTRACTS.md). --seed 42 => stable
names across runs (there's no bulk random payload here — the workload is catalog metadata
operations, not data volume — so "fixture" is the operation list, not a data file)."""
import argparse, hashlib, json


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--n", type=int, default=50, help="namespace count (1 table per namespace)")
    p.add_argument("--seed", type=int, default=42)
    p.add_argument("--out", default="fixtures/catalog_ops.ndjson")
    a = p.parse_args()
    # seed is accepted for interface parity with gen_logs.py/gen_authz_tuples.py; naming here
    # is a pure deterministic sequence, not randomized, so it does not consume the RNG.
    with open(a.out, "w") as f:
        for i in range(a.n):
            op = {"namespace": f"bench_ns_{i}", "table": "t0"}
            f.write(json.dumps(op, sort_keys=True) + "\n")
    h = hashlib.sha256(open(a.out, "rb").read()).hexdigest()
    print(f"wrote {a.n} namespace/table ops sha256 {h}")


if __name__ == "__main__":
    main()
