#!/usr/bin/env python3
"""Deterministic log fixture for C1 (CONTRACTS.md). --seed 42 => byte-identical."""
import argparse, hashlib, json, random

SERVICES = ["api", "billing", "webfold", "glossa", "arxiv", "relay", "auth", "storage"]
LEVELS = ["info"] * 88 + ["warn"] * 8 + ["error"] * 4  # 88/8/4 split
TEMPLATES = [
    "request {rid} completed in {ms}ms",
    "cache miss for key {rid}",
    "needle_{n}: exact injected marker {n}",
    "upstream timeout after {ms}ms for {rid}",
    "wallet balance read {bal} for {rid}",
]

def main():
    p = argparse.ArgumentParser()
    p.add_argument("--n", type=int, default=1_000_000)
    p.add_argument("--seed", type=int, default=42)
    p.add_argument("--out", default="fixtures/logs.ndjson")
    a = p.parse_args()
    rng = random.Random(a.seed)
    ts0 = 1_727_600_000_000  # fixed epoch ms — determinism, not now()
    with open(a.out, "w") as f:
        for i in range(a.n):
            ms = rng.randrange(5, 400)
            rec = {
                "ts": ts0 + i * 100,
                "level": rng.choices(LEVELS[:3] if False else LEVELS, k=1)[0] if False else LEVELS[i % len(LEVELS)],
                "service": SERVICES[rng.randrange(len(SERVICES))],
                "request_id": f"req_{rng.getrandbits(64):016x}",
                "msg": TEMPLATES[i % len(TEMPLATES)].format(
                    rid=f"req_{rng.getrandbits(64):016x}", ms=ms,
                    n=i % 1000, bal=round(rng.random() * 1000, 2)),
            }
            f.write(json.dumps(rec, sort_keys=True) + "\n")
    h = hashlib.sha256(open(a.out, "rb").read()).hexdigest()
    print(f"wrote {a.n} lines sha256 {h}")

if __name__ == "__main__":
    main()
