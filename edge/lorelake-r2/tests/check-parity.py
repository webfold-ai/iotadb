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
