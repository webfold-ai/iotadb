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
