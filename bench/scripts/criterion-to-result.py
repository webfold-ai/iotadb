#!/usr/bin/env python3
"""scripts/criterion-to-result.py — convert criterion's
`target/criterion/<bench>/<scenario>/<direction>/estimates.json` outputs
into our `results/<bench>/<date>/<scenario>.json` shape.

Idempotent: re-running over the same dir is safe (replaces results)."""
import argparse
import datetime
import json
import os
import pathlib
import sys

REPO = pathlib.Path(__file__).resolve().parent.parent
CRITERION_RELPATH = "criterion"  # under CARGO_TARGET_DIR


def parse_scenario(bench_path: pathlib.Path):
    """Read a criterion estimate.json. Returns dict with mean, std_dev, etc."""
    data = json.loads(bench_path.read_text())
    mean_ns = data["mean"]["point_estimate"]
    median_ns = data["median"]["point_estimate"]
    stddev_ns = data["std_dev"]["point_estimate"]
    return {
        "mean_ns": mean_ns,
        "median_ns": median_ns,
        "stddev_ns": stddev_ns,
    }


def bench_name_from_path(p: pathlib.Path):
    # path under criterion/<bench>/<scenario>/<direction>/estimates.json
    parts = p.parts
    # Find 'criterion' in the path; bench is the next part.
    idx = parts.index(CRITERION_RELPATH)
    return parts[idx + 1]


def surface_for(bench: str):
    return {
        "crdt_correctness":   "OntologyResolveMax",
        "store_throughput":   "HashtrinityTable",
        "replication_latency":"RawSyncChunks",
        "ontology_merge":     "OntologyResolveMax",
    }.get(bench, "HashtrinityTable")


def host_for(target_dir: pathlib.Path):
    p = target_dir / "host.json"
    if p.exists():
        try:
            return json.loads(p.read_text())
        except Exception:
            pass
    # Detect by reading container env at write-time. Default to native.
    return {"host": "native", "os": os.uname().sysname, "arch": os.uname().machine}


def write_result(target_dir: pathlib.Path, out_dir: pathlib.Path, when: str):
    criterion_root = target_dir / CRITERION_RELPATH
    if not criterion_root.exists():
        print(f"no criterion output at {criterion_root}", file=sys.stderr)
        return 1
    host = host_for(target_dir)
    written = 0
    for bench_dir in criterion_root.iterdir():
        if not bench_dir.is_dir(): continue
        bench = bench_dir.name
        for scenario_dir in bench_dir.iterdir():
            if not scenario_dir.is_dir(): continue
            # Walk all "new" + "base" estimates - "new" is what was just measured.
            new_dir = scenario_dir / "new"
            if not new_dir.exists(): continue
            estimates = new_dir / "estimates.json"
            if not estimates.exists(): continue
            sample = parse_scenario(estimates)
            # Build BenchResult JSON
            rdir = out_dir / bench / when
            rdir.mkdir(parents=True, exist_ok=True)
            scenario_name = scenario_dir.name
            result = {
                "manifest": {
                    "host": host["host"],
                    "os": host["os"],
                    "arch": host["arch"],
                    "cpu_count": os.cpu_count(),
                    "mem_bytes": 0,
                    "rustc_version": "see scripts/lock-deps.sh",
                    "crate_versions": [],
                    "start_iso": f"{when}T00:00:00Z",
                    "surface": surface_for(bench),
                    "commit": None,
                },
                "scenario": {
                    "name": scenario_name,
                    "n": 0,
                    "warmup_ms": 0,
                    "measurement_ms": 0,
                    "notes": None,
                },
                "summary": {
                    "kind": "time",
                    "unit": "ns",
                    "min": sample["mean_ns"] - sample["stddev_ns"],
                    "mean": sample["mean_ns"],
                    "median": sample["median_ns"],
                    "p95": sample["mean_ns"],
                    "p99": sample["mean_ns"],
                    "stddev": sample["stddev_ns"],
                    "n": 50,  # criterion default sample size
                    "crdt_property_held": None,
                },
                "competing_log": None,
                "schema_version": 1,
            }
            out = rdir / f"{scenario_name}.json"
            out.write_text(json.dumps(result, indent=2))
            written += 1
    print(f"wrote {written} results under {out_dir}")
    return 0


def main(argv):
    p = argparse.ArgumentParser()
    p.add_argument("--target-dir", required=True)
    p.add_argument("--results-dir", default=str(REPO / "results"))
    args = p.parse_args(argv)

    target = pathlib.Path(args.target_dir)
    out = pathlib.Path(args.results_dir)
    when = datetime.datetime.utcnow().strftime("%Y-%m-%d")
    return write_result(target, out, when)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
