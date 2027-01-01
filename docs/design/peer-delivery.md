# Verified tree distribution and Dragonfly comparison

Dragonfly is a distribution plane, not a versioned database. Lorelake owns the
version/tree/chunk identity and authorization remains in the existing product
gateways. Its peer fetch transport is not a Dragonfly scheduler or a Vortex
implementation.

The Rust `peer_fetch_tree` library operation uses the existing IOTATREE1
encoding and content store. Call it only for an authorized registered version.
It verifies the canonical tree root, deduplicates exact file references,
rejects contradictory extents and applies caller-specified limits before
fetching file objects. Every accepted peer **and origin** body is BLAKE3
verified; bad data is not a fallback condition. Warm objects are verified
locally. No ref is advanced by hydration. A partial failure can leave
independently verified chunks available for retry. Local and remote transfers
currently materialize objects in the existing memory-backed chunk path; for
durable use the existing lake seal is required. Network response allocation
must also be bounded by the transport. Tree symlink materialization, POSIX
sparse files, OCI mounting, scheduler/seed discovery and cross-tenant sharing
are outside this operation.

## Measured component receipt (2027-01-01)

Actual existing pinned Apeiron v0.2.0 BLAKE3/hex source, wirefold 0.2.1 re-export,
Rust optimized isolated module, loopback HTTP server, 64 identical 256 KiB
references, three trials:

| Path | GETs | Payload bytes | Median elapsed |
|---|---:|---:|---:|
| per-reference verified fetch | 64 | 16,777,216 | 97.856 ms |
| deduplicated delivery | 1 | 262,144 | 2.168 ms |

Two additional negative-control unit tests (wrong origin/peer digest, limits,
contradictory lengths and invalid address) pass. The full tree hydration test
is added but the full iotaDB workspace/build-box suite has not been run. This
is a loopback component benchmark, not a production R2 bill, not a Dragonfly
peer-cluster benchmark, and not evidence of a 64x advantage over Dragonfly.

## Head-to-head gates

Use the same pinned file set and identical cache/network conditions for native
iotaDB, direct origin, and Dragonfly's Rust client + scheduler/seed peer.
Measure 1/8/32/128 workers, cold and warm runs, overlap 0/50/95/99%, random
ranges, seed loss and stale inventory. Report source/peer GETs and bytes,
successful completion, P50/P95/P99, CPU seconds, peak RSS/PSS, disk bytes,
origin amplification and measured provider billing. Include a mixed-tenant
denial control and wrong-content/source fallback tests.

- [Dragonfly client](https://github.com/dragonflyoss/client) is Rust, with
  scheduler communication, cache and peer transfers. Reuse it out-of-process
  before introducing a second protocol/client dependency.
- [API](https://github.com/dragonflyoss/api) is the canonical service contract.
  Avoid claiming API compatibility unless actual upstream client calls pass.
- [Vortex](https://github.com/dragonflyoss/vortex-protocol/blob/main/docs/README.md)
  uses six-byte TLV framing and separate piece content; task/piece identity is
  not the same as a BLAKE3 content address. Keep whole-object or Bao checks in
  addition to transport integrity. No Vortex wire compatibility is claimed.
- [Nydus v3](https://github.com/dragonflyoss/nydus/blob/main/docs/guides/performance.md)
  benchmarks lazy kernel EROFS mounts, streaming conversion and global
  chunk-group deduplication. Compare native container readiness and full reads,
  not just transfer time or manifest size. Caretaker/Freighter remains the OCI
  authority, not another data store.

## Upstream protocol and client receipts (2027-01-01)

Vortex v0.2.0, upstream commit
[54fe59a](https://github.com/dragonflyoss/vortex-protocol/tree/54fe59a9306aa43e1e826441b2209d84a4dd0beb):
`cargo test --locked --lib --tests` passed 43 tests, including property,
packet-stream and backwards-wire checks. Executed upstream Criterion bench
with 10 samples, 0.5 s warmup and 0.5 s measurement. Estimates and confidence
intervals below are codec operations, not payload network throughput.

| Operation | Estimate | Interval |
|---|---:|---:|
| DownloadPiece packet encode | 17.235 ns | 15.380–21.000 ns |
| DownloadPiece decode | 22.900 ns | 20.920–26.731 ns |
| PieceContent packet encode | 21.209 ns | 19.112–22.933 ns |
| PieceContent decode | 121.43 ns | 112.36–130.74 ns |
| Vortex decode | 127.73 ns | 111.73–157.10 ns |

Rust client [f063dd2](https://github.com/dragonflyoss/client/tree/f063dd21d0612af966e2852ff0949889bbafacf2)
source inspection: TCP and QUIC Vortex transports, TCP range sendfile from page
cache, nonblocking socket readiness and blocking disk-read handoff. This is
the native baseline; buffered HTTP is not a substitute. No client build or
cluster throughput test was executed.

Canonical API [9cdc406](https://github.com/dragonflyoss/api/tree/9cdc406400f4771304fb4334d70405ad3878f040)
source inspection:

| Upstream service | Existing or missing local contract |
|---|---|
| Dfdaemon DownloadTask/Upload, SyncPieces | Verified chunk and tree reads; transport adapter, streaming piece scheduling missing |
| StatLocalTask, ListTaskEntries, persistent cache | Version/tree metadata and chunk store; peer cache inventory/eviction API missing |
| Scheduler AnnouncePeer/AnnounceCachePeer/AnnouncePersistentPeer | Shared reconciliation inventory; scheduler, peer routing and retry/lease lifecycle missing |
| Manager scheduler/seed discovery and KeepAlive | No compatible service implemented |
| Image preheat/stat | Caretaker OCI digest authority and admission hooks; live seed preheat and lazy mount qualification missing |

For native deployments, first reuse an upstream daemon sidecar or node
service with independently authenticated digest verification. Do not add
RocksDB or a second scheduler to the database by default. Cloudflare Workers
should use existing HTTP/R2/cache paths; native sendfile and EROFS are node
capabilities, not Worker features.
