"""Validate six captures from hub_moto.py and emit comparable, non-secret records."""
import hashlib
import json
import math
import statistics
import sys
from pathlib import Path

source = Path(sys.argv[1])
rows = []
for engine in ['stock', 'fork']:
    for trial in [1, 2, 3]:
        lines = (source / f'final-{engine}-{trial}.log').read_text().splitlines()
        assert "Hub checks passed" in lines
        client = next(line for line in lines if line.startswith("HF client ")).split()[2]
        data = [json.loads(line) for line in lines if line.startswith("{")]
        assert data[0]["worker"] == hashlib.sha256(Path('worker.mjs').read_bytes()).hexdigest()
        assert data[-1]["signedMirrorGETs"] == 36
        assert [r['catalogFiles'] for r in data if 'catalogFiles' in r] == [1,10,50,100]
        assert sum(r.get('requests',0) for r in data) == 210
        assert all(len(r['memory']) == 1 for r in data if "memory" in r)
        assert sum(r.get('mirrorGets',0) for r in data if r.get('backend')=='s3-cache') == 1
        rows.extend(dict(engine=engine, trial=trial, client=client, **r) for r in data)
Path('hub-results.jsonl').write_text(''.join(json.dumps(r,separators=(',',':'))+'\n' for r in rows))

def percentile(values,q):
    return sorted(values)[math.ceil(len(values)*q)-1]

def samples(group):
    return [v for r in group for v in r['ms']]

def pss(group):
    return statistics.median(r['memory'][0]['pssKiB'] for r in group)/1024

print('''# Local Hub proxy measurements

[Raw observations](hub-results.jsonl) · [Method and setup](HUB.md)

Three fresh trials per engine, with clients 0.36.2, 1.33.0 and 0.36.2 respectively. Stock is workerd 2026-12-17. Fork is OpenCompute v0.5.0’s workerd 2026-12-01. Both use Miniflare 5.20261217.1 with local R2 and SQLite Durable Objects. Linux x86-64 shared host, Node 24.24.0, Rust 1.101.0. Source baseline 888e9d0c, main 2c32ead. The Worker, kernel and mirror executable hashes are in the observations. Native roundtrip SHA-256 was 1d8e734716610453d4e66231eebabeb231a47482aa6dfb2e0eda63b311cf85d4. The native roundtrip suite passed 61 checks on each runtime.

## Verified range requests

Each cell pools 90 sequential requests for bytes 100–1123 from a 128 KiB synthetic file split into two 64 KiB chunks. Nearest-rank latency includes body read and equality check. PSS is the median end-of-cell workerd snapshot, including local storage emulation and excluding the client, Rust helper and Moto. It is neither a peak nor a per-tenant allocation.

| Engine | Path | p50 ms | p95 ms | PSS MiB | Mirror calls |
|---|---|---:|---:|---:|---:|''')
for engine in ['stock','fork']:
    for route in ['r2','r2-pinned','r2-cache','dataset-r2','dataset-r2-cache','s3-native-moto','s3-cache']:
        g=[r for r in rows if r['engine']==engine and r.get('backend')==route and 'requests' in r]
        assert len(g)==3 and len(samples(g))==90
        print(f"| {engine} | {route} | {percentile(samples(g),.5):.2f} | {percentile(samples(g),.95):.2f} | {pss(g):.1f} | {sum(r['mirrorGets'] for r in g)} |")
print('''
## Restart timing

Median of three restarts with persistent local state. Setup includes Miniflare launch. First read starts after ready and includes byte comparison. The signed S3 fixture starts a native helper per uncached chunk. This deliberately counts process overhead and cannot predict remote network latency.

| Engine | Path | Ready ms | First read ms | PSS MiB |
|---|---|---:|---:|---:|''')
for engine in ['stock','fork']:
    for route in ['r2','r2-cache','s3','s3-cache']:
        g=[r for r in rows if r['engine']==engine and r.get('backend')==route and 'readyMs' in r]
        assert len(g)==3
        print(f"| {engine} | {route} | {statistics.median(r['readyMs'] for r in g):.2f} | {statistics.median(r['firstMs'] for r in g):.2f} | {pss(g):.1f} |")
print('''
## Catalog size

Each catalog aliases one file at distinct paths. First access is a new catalog in an already-running instance. Warm p50 pools 36 metadata reads. Ascending order and retained state preclude attributing RSS growth to the file count.

| Engine | Files | Median first ms | Warm p50 ms | PSS MiB |
|---|---:|---:|---:|---:|''')
for engine in ['stock','fork']:
    for n in [1,10,50,100]:
        g=[r for r in rows if r['engine']==engine and r.get('catalogFiles')==n]
        print(f"| {engine} | {n} | {statistics.median(r['firstMs'] for r in g):.2f} | {percentile(samples(g),.5):.2f} | {pss(g):.1f} |")
print('''
## Interpretation

The uncached mirror needed 31 chunk GETs for an initial read and 30 repeats. The cached path needed one. That reduces payload from 1,984 KiB to 64 KiB for 31 KiB delivered. This excludes ref and metadata work. The mirror recorder observed 36 GETs with a SigV4 Authorization prefix per suite including negative and cross-boundary cases. Moto does not establish AWS credential validation. Neither R2 billing nor managed CPU time was measured. Tests ran in fixed order on a shared host. Use the operation counts for this repeated-key case only. Do not extrapolate to random reads, large shards or independent isolates.

To regenerate, save stdout from tests/hub_moto.py in final-stock-1.log through final-stock-3.log and final-fork-1.log through final-fork-3.log. Run python tests/hub_summary.py LOG_DIRECTORY > HUB-RESULTS.md in this directory.
'''.rstrip())
