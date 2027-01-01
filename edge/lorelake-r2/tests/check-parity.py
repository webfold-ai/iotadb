"""Compare complete runs, including native results when NATIVE_BIN was supplied."""
import json
import sys
from pathlib import Path

rows = [json.loads(line) for line in Path(sys.argv[1]).read_text().splitlines()]
edges = {"stock", "opencompute"}
engines = edges | {"native"}
cases = {("xet", "model", 33), ("xet", "dataset", 128)}
expected = {(e, mode, kind, mib * 1048576 + 4)
            for e in engines for mode, kind, mib in cases}
expected |= {(e, mode, kind, 33 * 1048576 + 4)
             for e in edges for mode, kind in
             [("lfs", "model"), ("lfs", "dataset"), ("mirror", "model")]}
keys = [(r["engine"], r["mode"], r["kind"], r["bytes"]) for r in rows]
if len(keys) != len(expected) or set(keys) != expected:
    raise SystemExit("missing, unexpected or duplicate matrix case")
for mode, kind, mib in cases:
    group = [r for r in rows if r["kind"] == kind and r["mode"] == mode]
    if len({r["commit"] for r in group}) != 1:
        raise SystemExit(f"{kind} revision mismatch")
    if len({r["xet"] for r in group if r["engine"] in edges}) != 1:
        raise SystemExit(f"{kind} Xet identity mismatch")
    print(kind, group[0]["commit"])

# Bind recorded client runs to a separately produced proof/test receipt.
if len(sys.argv) >= 3:
    inputs = json.loads(Path(sys.argv[2]).read_text())["sha256"]
    for field, path in [("worker", "worker.mjs"), ("wasm", "build/iotadb_lorelake_edge.wasm")]:
        if any(row[field] != inputs[path] for row in rows):
            raise SystemExit(f"{field} differs from verification receipt")
    print("Worker and Wasm digests match verification receipt")

if len(sys.argv) == 4:
    large = [json.loads(line) for line in Path(sys.argv[3]).read_text().splitlines()]
    if len(large) != 2 or {r["engine"] for r in large} != edges:
        raise SystemExit("missing or duplicate large transfer")
    for field in ["commit", "xet", "pattern"]:
        if len({r[field] for r in large}) != 1 or not large[0][field]:
            raise SystemExit(f"large transfer {field} mismatch")
    for r in large:
        if (r["bytes"] != 513 * 1048576 + 4 or r["kind"] != "model"
                or r["worker"] != inputs["worker.mjs"]
                or r["wasm"] != inputs["build/iotadb_lorelake_edge.wasm"]):
            raise SystemExit("large transfer input or build mismatch")
    print("513 MiB + 4 bytes matched both engines and verification receipt")
