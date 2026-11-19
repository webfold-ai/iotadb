#!/usr/bin/env python3
"""Deterministic authz-tuple fixture for C4 (CONTRACTS.md). --seed 42 => byte-identical.

Mirrors gen_logs.py's needle pattern: a handful of explicitly PLANTED tuples give the
pinned query set generator-independent ground truth, on top of a bulk deterministic mix
that exercises direct grants and one level of group-nesting (Zanzibar userset-rewrite).
"""
import argparse, hashlib, json, random

USERS = [f"user:u{i}" for i in range(200)]
GROUPS = [f"group:g{i}" for i in range(20)]
DOCS = [f"document:d{i}" for i in range(2000)]

# Planted, generator-independent ground truth (never touched by the random mix below).
PLANTED = [
    # direct grant — always allowed
    {"user": "user:needle_direct", "relation": "viewer", "object": "document:needle_doc_direct"},
    # group-transitive grant — allowed only via one hop of group nesting
    {"user": "user:needle_indirect", "relation": "member", "object": "group:needle_group"},
    {"user": "group:needle_group#member", "relation": "viewer", "object": "document:needle_doc_group"},
]
# Known-false pinned pair (planted subject/object exist; this relation was never written).
PLANTED_NEGATIVE = {"user": "user:needle_direct", "relation": "viewer", "object": "document:needle_doc_group"}


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--n", type=int, default=10_000, help="bulk tuple count (excludes planted)")
    p.add_argument("--seed", type=int, default=42)
    p.add_argument("--out", default="fixtures/authz_tuples.ndjson")
    a = p.parse_args()
    rng = random.Random(a.seed)

    # Mix: 70% direct user-viewer-document grants, 10% group membership, 20% group-viewer
    # grants on documents (the userset-rewrite edge C4's transitive Check exercises).
    with open(a.out, "w") as f:
        for t in PLANTED:
            f.write(json.dumps(t, sort_keys=True) + "\n")
        for i in range(a.n):
            bucket = i % 10
            if bucket < 7:
                tup = {
                    "user": USERS[rng.randrange(len(USERS))],
                    "relation": "viewer",
                    "object": DOCS[rng.randrange(len(DOCS))],
                }
            elif bucket == 7:
                tup = {
                    "user": USERS[rng.randrange(len(USERS))],
                    "relation": "member",
                    "object": GROUPS[rng.randrange(len(GROUPS))],
                }
            else:
                g = GROUPS[rng.randrange(len(GROUPS))]
                tup = {
                    "user": f"{g}#member",
                    "relation": "viewer",
                    "object": DOCS[rng.randrange(len(DOCS))],
                }
            f.write(json.dumps(tup, sort_keys=True) + "\n")
    h = hashlib.sha256(open(a.out, "rb").read()).hexdigest()
    print(f"wrote {len(PLANTED) + a.n} tuples sha256 {h}")


if __name__ == "__main__":
    main()
