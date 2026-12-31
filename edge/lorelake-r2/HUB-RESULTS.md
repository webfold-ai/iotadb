# Local Hub proxy measurements

[Raw observations](hub-results.jsonl) · [Method and setup](HUB.md)

Three fresh trials per engine, with clients 0.36.2, 1.33.0 and 0.36.2 respectively. Stock is workerd 2026-12-17. Fork is OpenCompute v0.5.0’s workerd 2026-12-01. Both use Miniflare 5.20261217.1 with local R2 and SQLite Durable Objects. Linux x86-64 shared host, Node 24.24.0, Rust 1.101.0. Source baseline 888e9d0c, main 2c32ead. The Worker, kernel and mirror executable hashes are in the observations. Native roundtrip SHA-256 was 1d8e734716610453d4e66231eebabeb231a47482aa6dfb2e0eda63b311cf85d4. The native roundtrip suite passed 61 checks on each runtime.

## Verified range requests

Each cell pools 90 sequential requests for bytes 100–1123 from a 128 KiB synthetic file split into two 64 KiB chunks. Nearest-rank latency includes body read and equality check. PSS is the median end-of-cell workerd snapshot, including local storage emulation and excluding the client, Rust helper and Moto. It is neither a peak nor a per-tenant allocation.

| Engine | Path | p50 ms | p95 ms | PSS MiB | Mirror calls |
|---|---|---:|---:|---:|---:|
| stock | r2 | 5.50 | 9.72 | 117.8 | 0 |
| stock | r2-pinned | 5.63 | 10.89 | 122.4 | 0 |
| stock | r2-cache | 2.78 | 5.92 | 113.0 | 0 |
| stock | dataset-r2 | 13.37 | 35.45 | 135.7 | 0 |
| stock | dataset-r2-cache | 5.71 | 10.10 | 122.6 | 0 |
| stock | s3-native-moto | 17.51 | 24.54 | 120.4 | 90 |
| stock | s3-cache | 3.21 | 7.67 | 115.3 | 0 |
| fork | r2 | 4.32 | 7.39 | 117.6 | 0 |
| fork | r2-pinned | 4.21 | 10.90 | 122.6 | 0 |
| fork | r2-cache | 2.90 | 4.71 | 113.7 | 0 |
| fork | dataset-r2 | 11.79 | 22.45 | 135.7 | 0 |
| fork | dataset-r2-cache | 6.09 | 14.44 | 123.0 | 0 |
| fork | s3-native-moto | 18.37 | 30.92 | 120.4 | 90 |
| fork | s3-cache | 3.54 | 7.77 | 115.9 | 0 |

## Restart timing

Median of three restarts with persistent local state. Setup includes Miniflare launch. First read starts after ready and includes byte comparison. The signed S3 fixture starts a native helper per uncached chunk. This deliberately counts process overhead and cannot predict remote network latency.

| Engine | Path | Ready ms | First read ms | PSS MiB |
|---|---|---:|---:|---:|
| stock | r2 | 282.52 | 29.71 | 109.3 |
| stock | r2-cache | 225.70 | 27.67 | 108.9 |
| stock | s3 | 324.71 | 57.32 | 111.1 |
| stock | s3-cache | 241.22 | 51.99 | 111.2 |
| fork | r2 | 282.02 | 25.60 | 111.0 |
| fork | r2-cache | 223.62 | 27.42 | 110.9 |
| fork | s3 | 226.12 | 72.37 | 112.2 |
| fork | s3-cache | 221.74 | 116.17 | 112.6 |

## Catalog size

Each catalog aliases one file at distinct paths. First access is a new catalog in an already-running instance. Warm p50 pools 36 metadata reads. Ascending order and retained state preclude attributing RSS growth to the file count.

| Engine | Files | Median first ms | Warm p50 ms | PSS MiB |
|---|---:|---:|---:|---:|
| stock | 1 | 10.63 | 5.27 | 124.0 |
| stock | 10 | 11.12 | 5.74 | 130.4 |
| stock | 50 | 9.75 | 5.10 | 136.0 |
| stock | 100 | 11.55 | 5.08 | 141.4 |
| fork | 1 | 27.21 | 4.96 | 124.9 |
| fork | 10 | 9.02 | 5.86 | 131.0 |
| fork | 50 | 10.38 | 5.64 | 136.7 |
| fork | 100 | 12.95 | 5.89 | 142.2 |

## Interpretation

The uncached mirror needed 31 chunk GETs for an initial read and 30 repeats. The cached path needed one. That reduces payload from 1,984 KiB to 64 KiB for 31 KiB delivered. This excludes ref and metadata work. The mirror recorder observed 36 GETs with a SigV4 Authorization prefix per suite including negative and cross-boundary cases. Moto does not establish AWS credential validation. Neither R2 billing nor managed CPU time was measured. Tests ran in fixed order on a shared host. Use the operation counts for this repeated-key case only. Do not extrapolate to random reads, large shards or independent isolates.

To regenerate, save stdout from tests/hub_moto.py in final-stock-1.log through final-stock-3.log and final-fork-1.log through final-fork-3.log. Run python tests/hub_summary.py LOG_DIRECTORY > HUB-RESULTS.md in this directory.
