#!/usr/bin/env python3
"""Provenance gate (VALIDATION-BACKLOG item 3): every results/**.json raw file
must have a sibling .provenance.json carrying at least one identity field
(git_sha / peer_image / method). Exit 1 names every offender — CI-gateable."""
import json, sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent / "results"
IDENTITY_KEYS = {"git_sha", "peer_image", "method", "iotadb_commit", "host"}
missing, empty = [], []
for raw in sorted(ROOT.rglob("*.json")):
    if raw.name.endswith(".provenance.json"):
        continue
    prov = raw.with_name(raw.stem + ".provenance.json")
    if not prov.exists():
        missing.append(str(raw.relative_to(ROOT)))
        continue
    try:
        p = json.load(open(prov))
        if not any(k in p for k in IDENTITY_KEYS):
            empty.append(str(prov.relative_to(ROOT)) + " (no identity keys)")
    except json.JSONDecodeError as e:
        empty.append(str(prov.relative_to(ROOT)) + f" (unparseable: {e})")

if missing or empty:
    print("PROVENANCE GATE FAIL")
    for m in missing: print("  missing .provenance.json:", m)
    for e in empty: print("  identity-less:", e)
    sys.exit(1)
print(f"provenance gate OK: every raw result has a paired provenance file")
