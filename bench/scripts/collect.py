#!/usr/bin/env python3
"""scripts/collect.py — aggregate every results/<bench>/<date>/*.json
under a single manifest.csv + summary.md. Run after
scripts/run-all.sh to produce what reviewers actually read.

Output goes to results/aggregated/<date>/.
"""

import argparse
import csv
import datetime
import json
import os
import sys
from collections import defaultdict
from pathlib import Path


REPO = Path(__file__).resolve().parent.parent


def walk_results():
    """Yield (bench, date, scenario, path) for every results/<bench>/<date>/<file>.
    File must be *.json and have a top-level `summary` field to count."""
    for bench_dir in (REPO / "results").iterdir():
        if not bench_dir.is_dir():
            continue
        if bench_dir.name in ("aggregated", "snapshots", "evals"):
            continue
        for date_dir in bench_dir.iterdir():
            if not date_dir.is_dir():
                continue
            for f in date_dir.iterdir():
                if f.suffix != ".json":
                    continue
                try:
                    data = json.loads(f.read_text())
                except Exception:
                    continue
                if "summary" not in data:
                    continue
                yield bench_dir.name, date_dir.name, f.stem, data, f


def main(argv):
    p = argparse.ArgumentParser()
    p.add_argument("--date", help="filter to a single date (YYYY-MM-DD); default: latest")
    args = p.parse_args(argv)

    # Group by bench → scenario → list of samples
    rows = []
    for bench, date, scen, data, fpath in walk_results():
        if args.date and date != args.date:
            continue
        s = data.get("summary", {})
        m = data.get("manifest", {})
        rows.append({
            "bench": bench,
            "date": date,
            "scenario": scen,
            "min_ns": s.get("min"),
            "mean_ns": s.get("mean"),
            "median_ns": s.get("median"),
            "p95_ns": s.get("p95"),
            "p99_ns": s.get("p99"),
            "stddev": s.get("stddev"),
            "n": s.get("n"),
            "crdt_held": s.get("crdt_property_held"),
            "host": m.get("host"),
            "os": m.get("os"),
            "rustc": m.get("rustc_version"),
            "surface": m.get("surface"),
            "path": str(fpath.relative_to(REPO)),
        })

    if not rows:
        print("no results found. run scripts/run-all.sh first.")
        return 1

    # Write manifest.csv
    out_dir = REPO / "results" / "aggregated" / (args.date or "latest")
    out_dir.mkdir(parents=True, exist_ok=True)
    csv_path = out_dir / "manifest.csv"
    with open(csv_path, "w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=list(rows[0].keys()))
        w.writeheader()
        w.writerows(rows)
    print(f"manifest.csv → {csv_path}")

    # Write summary.md
    md = ["# iotadb-bench summary", ""]
    by_bench = defaultdict(list)
    for r in rows:
        by_bench[r["bench"]].append(r)
    for bench, rs in sorted(by_bench.items()):
        md.append(f"## {bench}")
        md.append("")
        md.append(f"runs: {len(rs)}, scenarios: {len({r['scenario'] for r in rs})}")
        md.append("")
        md.append("| scenario | mean | p95 | p99 | crdt_held | n |")
        md.append("|---|---|---|---|---|---|")
        for r in sorted(rs, key=lambda x: x["scenario"]):
            md.append(f"| {r['scenario']} | {r['mean_ns']:.1f} ns | "
                      f"{r['p95_ns']:.1f} ns | {r['p99_ns']:.1f} ns | "
                      f"{r['crdt_held']} | {r['n']} |")
        md.append("")
    md_path = out_dir / "summary.md"
    md_path.write_text("\n".join(md))
    print(f"summary.md  → {md_path}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
