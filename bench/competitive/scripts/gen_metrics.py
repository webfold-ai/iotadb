#!/usr/bin/env python3
"""Deterministic metrics fixture for C2: 24h of 15s samples, 8 services x 4 metrics."""
import argparse, hashlib, math, random

SERVICES = ["api", "billing", "webfold", "glossa", "arxiv", "relay", "auth", "storage"]
METRICS = ["requests_total", "latency_ms", "errors_total", "queue_depth"]

def main():
    p = argparse.ArgumentParser()
    p.add_argument("--hours", type=int, default=24)
    p.add_argument("--interval-s", type=int, default=15)
    p.add_argument("--seed", type=int, default=42)
    p.add_argument("--out", default="fixtures/metrics.prom")
    a = p.parse_args()
    rng = random.Random(a.seed)
    n = a.hours * 3600 // a.interval_s
    t0 = 1_727_600_000  # fixed epoch s
    with open(a.out, "w") as f:
        for svc_i, svc in enumerate(SERVICES):
            for met in METRICS:
                for i in range(n):
                    ts = t0 + i * a.interval_s
                    wave = math.sin((i / n) * 2 * math.pi * 3 + svc_i)
                    if met == "requests_total":
                        v = 1000 + wave * 200 + i * 0.01
                    elif met == "latency_ms":
                        v = 40 + wave * 15 + rng.random() * 5
                    elif met == "errors_total":
                        v = (i * 0.002) + (2 if (i % 3600) < 3 else 0)
                    else:
                        v = max(0.0, 10 + wave * 8 + rng.random() * 2)
                    f.write(f"{met}{{service=\"{svc}\"}} {v:.6f} {ts}\n")
    h = hashlib.sha256(open(a.out, "rb").read()).hexdigest()
    print(f"wrote {8*4*n} samples sha256 {h}")

if __name__ == "__main__":
    main()
