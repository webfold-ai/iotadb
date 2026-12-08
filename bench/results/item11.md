# Item 11: real-WET ingest and authenticated upgrade operations

Operately: `iotadb-production-fips-HWnkbJKZmf0kqaRgRby5G2`.
Worker/terminal handle: `orca_session_id:3b7356fc-1ef5-48b1-a276-ccea896fb4a8`
(chat worker, no separate terminal opened).

## Result and limits

The per-object durability cost, not rewriting old chunk payloads, dominated this
fixture. Corpus metadata previously used the ontology's 64/256/1024-byte CDC
policy. With 200-document batches it wrote 1,916 objects for 852 documents.
The corpus-specific 16/64/256-KiB policy writes 44, without removing any file or
directory fsync. New batches after resume use the same policy; existing chunks
remain byte-for-byte unchanged. The generic seal implementation and atomic
manifest/ref publication ordering are unchanged. The existing disk-backed loader
already keeps old payloads out of the resident chunk-write loop.

Separate strace profiles counted **2,179 -> 93 fsync calls**, **1,920 -> 48
renames**, and **4,107 -> 149 opens** for the same real input. These instrumented
runs are NOT used for throughput. Summaries are adjacent to this file.

WET scanning also uses zlib-rs, consumes rejected payloads directly from the
buffer (no 64-KiB scratch initialization/copy per record), and reuses header strings
while avoiding lowercase allocations. Reader ordering and dedup winner ordering
are unchanged. Exact durable bytes matched with 1 and 16 configured readers.

**300,000 records/s is not achieved or established by this PR.** Four unique files
limit effective reader parallelism to four even with `--workers 16`. The live
40-file/34.79-second seal report is the motivating observation, not a measurement
reproduced here. This fixture shows the mechanism and improvement, not a claimed
40-file or AWS result. No live cluster was accessed or changed.

## Controlled before/after

Build box: `<build-box>`, release profile, `CARGO_PROFILE_DEV_DEBUG=0`,
`CARGO_INCREMENTAL=0`, lane `iotadb-300k-clean`. Source base was fetched and matched
GitHub main: `1972c980ea719ec0b5720f6ff42a581d7646d661` (descends from `85cd7e2`).
Implementation/binary source: `3a33a82beb01e3cd1937740db2cb37e0dbd8e926`.
Benchmark harness: `38083dacdc09ecf4e6cd774bfa1bad149c73ffc2`.

Four unique Common Crawl WET files (`00000`–`00003`), 268,328,869 compressed bytes,
86,529 conversion records, 691,445,404 uncompressed body bytes, 852 newly indexed
`.au` documents per invocation.
Each lake uses four deterministic shards and `--batch-docs 200`, so the first run
already has multiple batches; the second reopens that lake with `--resume`.
Every throughput run uses a new output directory, never the profile directory.
No S3 publication is configured: seal+publish here means local durable publication.

| Run | seal+publish ms | WET records/s | .au docs/s, ingest only | Query-visible new pages/s |
|---|---:|---:|---:|---:|
| Before, first | 1868.527 | 94011.673 | 925.677 | 298.552 |
| After, first | 64.257 | 117124.441 | 1153.255 | 1003.591 |
| Before, resume | 826.246 | 92426.465 | 910.069 | 453.880 |
| After, resume | 63.740 | 116651.432 | 1148.598 | 965.278 |
| After, 1 reader | 64.334 | 61565.567 | 606.200 | 562.620 |
| After, 16 configured / 4 effective | 54.630 | 116978.117 | 1151.814 | 1013.183 |

Query-visible wall time is measured outside the CLI, from process invocation
(including resume load) through local seal, cold query-node startup/loading and
an actual successful HTTP search over the resulting lake. It excludes server
shutdown and build time. The numerator is newly indexed pages, not historical
pages. This is not a hot cluster watcher/reload benchmark. First-run visible wall
was 2.853774525 -> 0.848951373 seconds; resume 1.877148187 -> 0.882647217 seconds.
Single-run comparisons on a shared build box are not confidence intervals.

Binary SHA-256:

- Before CLI: `0bfaa209ec667e35a23e6a5b76a03109fc742921e7fc68fa834926df2b2f89ee`
- After CLI: `b4bc3dfc08a534ca8be14c41a1eca6bcac2b84ab4894d200ac8bc776f0eea39d`
- Query server: `bfce0add3f7bdc9a3efd748285b57beb3633d9407b9c9b3cef57eab12e8b832e`

All input hashes, timings and exact-output comparison are in
`item11-38083da.json`. The CLI's printed query-visible rate covers local durable
publication only; the table above uses the stricter external HTTP measurement.

### Fixture admission correction

An initial broad copy/glob also included `real-0.warc.wet.gz`, a byte-identical
alias of file 00000 in the source staging directory. Those five-path measurements
are discarded. The harness now selects Common Crawl names and rejects duplicate
content hashes before timing. Only the admitted four-unique-file receipt above
is evidence. The fixture source was read-only; nothing in the other lane changed.

## Verification

All Cargo execution was on the build box, scoped by package/target:

- `cargo test --release -p iotadb --lib --bin iotadb-corpus-ingest -- --skip fips::tests::the_banner_separates_module_identity_runtime_and_process_boundary`:
  1,310 library tests and 5 CLI tests passed; 6 library tests ignored. One explicitly
  named pre-existing FIPS failure is filtered, not counted as passing.
- `cargo test --release -p iotadb-server`: 68 tests passed, one event benchmark
  ignored; includes authenticated operational endpoints under a non-loopback bind,
  manual/watcher reload, graceful real-process SIGTERM and SIGINT, stopped listener,
  readiness 503, draining metrics/version, retained 401 during drain, and completed
  in-flight federated search before exit 0. Existing TLS/FIPS transport tests pass.
- `cargo clippy --release -p iotadb --lib --bin iotadb-corpus-ingest` and
  `cargo clippy --release -p iotadb-server --all-targets`: exit 0, zero errors
  (existing warnings remain).
- Real-WET ignored search/HTML test explicitly executed against both admitted
  before/resume and after/resume lakes: each passed, five hits, raw HTML markers 0.
  CLI tests retain exit 2 for truncated/corrupt gzip, including after `--max-docs`.
- New multi-batch regression checks bounded object/fsync count, old bytes unchanged,
  resumed refs preserved, and an unchanged reseal writes zero chunk objects.
- `git diff --check` passed; no new prohibited names or bundled database artefacts.

### Known baseline failure, left open

The full initial library run returned 1,309 passed / 1 failed / 6 ignored. The same
single FIPS banner failure was reproduced from pristine base `1972c980`:
`cargo test --release -p iotadb --lib fips::tests::the_banner_separates_module_identity_runtime_and_process_boundary`.
The test uses `Mode::Off` but asserts module-version/approved-mode fields emitted
only when a module is present. The assertion at `src/fips.rs:1442` predates this
change (blame `55a2c87a`, existing FIPS lane). No FIPS assertion was weakened or
unrelated crypto code changed. Thus a completely green full library suite remains
an open acceptance item; this PR does not establish full production/FIPS acceptance.

## Resource cleanup

Peak observed target size: 2,818 MB, below the 6-GB limit. The owned
`factory/.target/iotadb-300k-clean`, WET staging copy, all temporary benchmark/profile
lakes, extracted baseline source and box `.box` directory were deleted after
receipts were saved. No other lane's source, corpus or target was removed.
Final `df -m /`: 722,051 MB total, 675,496 MB used, **16,133 MB available** (98%).

## Reproduction

Build pristine base's `iotadb-corpus-ingest` into an owned target subdirectory,
then current `iotadb-corpus-ingest` and `iotadb-server` via `box-run`, supplying
`IOTADB_BUILD_GIT_SHA` because its mirror omits Git metadata. Run:

```sh
python3 bench/item11_ingest.py /owned/base/iotadb-corpus-ingest \
  /owned/current/iotadb-corpus-ingest /owned/current/iotadb-server \
  /owned/real-wet /owned/new-benchmark-output
```

The output directory must not exist. The harness starts only loopback ephemeral
query processes, does not use deployment credentials, and asserts successful `.au`
HTTP results plus exact durable-byte equality across reader counts. Run syscall
profiling separately, never wrap the timed runs in strace. Delete this lane's WET,
benchmark lakes and target after saving receipts; do not delete another lane.
