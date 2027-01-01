# Xet verification

These checks cover the writable Lorelake Worker in [artifact mode](../ARTIFACTS.md).
Run from edge/lorelake-r2. The independent native comparison uses iotaDB PR 71.

```mermaid
flowchart TD
  R["Production Rust decoder and guards"] --> C["Charon LLBC"]
  C --> A["Aeneas Lean output"]
  A --> P["Pinned Aeneas backend and Mathlib"]
  P --> L["Lean 4 and axiom audit"]
  R --> T["Hegel and proptest"]
  T --> B["Codec tests"]
  M["Publication model"] --> E["Everystate"]
  M --> F["TLC"]
  E --> V["Compare counts and violations"]
  F --> V
  D["SQLite Durable Object"] --> S["Stale writer replay"]
```

## Reproduce the checks

Install the [client and Worker dependencies](../ARTIFACTS.md) and the pinned
tools below. Set NATIVE_BIN to the PR 71 server and key tool directory. Set CARETAKER_HUB, NEXUS_HUB, EVERYSTATE, TLA2TOOLS and OPENCOMPUTE_WORKERD to absolute paths.
The [local runner](verify.py) exits on any failure. It emits a JSON report with
source digests, tool versions, audited axioms, property results and both runtime
checks. The [wire parser receipt](wire-verification.json) covers the current decoder.
The [older report](verification.json) belongs to the archived transfer matrix at
108c36d. Install the system liblz4 shared library for the independent frame encoder. The separate transfer matrix takes several minutes.

```sh
python proofs/verify.py > verification-local.json
sh tests/artifact-matrix.sh > matrix-local.jsonl
sh tests/large-xet.sh > large-local.jsonl
python tests/check-parity.py matrix-local.jsonl verification-local.json large-local.jsonl
```

The final command checks that every transfer record identifies the Worker and
Wasm used in the verification run. To check the archived run directly, use
`python tests/check-parity.py artifact-results.jsonl proofs/verification.json large-results.jsonl`.

## Extraction and proof boundary

Use [the repository pins](../../../proofs/PINS). Install the pinned Rust nightly with
rustc-dev, rust-src and miri, and put Lean 4.31.0 on PATH. Keep the original release
archive next to the extracted tools. Python 3.12 is sufficient for these scripts.

```sh
(cd ../.. && cargo run --locked --manifest-path proofs/runner/Cargo.toml -- setup)
(cd ../../.box/aeneas/backends/lean && lake exe cache get && lake build Aeneas)
python proofs/extract.py
python proofs/check.py
cargo test --locked --lib
sh build.sh
python tests/xet-wire.py
```

The small [translation crate](extract/Cargo.toml) points at the actual
[parser, decoder and CDC decisions](../src/xet_bounds.rs) used by the Wasm build.
The extraction check verifies the release archive and all three binaries, the
Charon commit and toolchain, then compares regenerated [Lean output](XetBounds.lean)
byte for byte. Changes require reviewing the new extraction before replacing that file.

The proof runner imports Aeneas directly. It appends [the laws](Laws.lean) and [wire grammar](Wire.lean)
to the byte-identical generated file and invokes Lean with the backend's Lake
environment. No textual substitution of machine integers, result types or
operations is used. The local run used the release backend, Lean 4.31.0 and
Mathlib fabf563, with dependencies materialized from the pinned archive
revisions as local package paths. The ordinary Lake workflow above may require
more disk than fetching only the imported Mathlib modules.

| Extracted code or mathematical law | Audited obligation |
|---|---|
| frame_allowed | Exact codec, payload and output length decisions including raw equality |
| chunk_len | Upper bound, exact deferral and minimum nonfinal chunk |
| complete | Exact output length with no unread input |
| block_fits and terminal | Safe length subtraction, nonempty payload and exact terminal checksum space |
| lane_source | In-bounds checked arithmetic and exact source mapping for every output byte |
| laneInverse and laneInjective | Inverse mapping and absence of duplicate source positions, including uneven lanes |
| copy_literal | Loop terminates, preserves untouched bytes and copies each source byte at the specified offset |
| copy_match | Loop terminates and preserves the prefix and suffix. Each written byte equals the output byte one distance earlier, including overlapping copies |
| replay | For arbitrary instructions the outer loop terminates and preserves output length. Success implies a complete ordered Expansion derivation ending at the declared length |
| regroup | Every output byte equals the specified BG4 source byte, including uneven lanes |

[Wire.lean](Wire.lean) relates the Rust parser to a grammar defined over input
bytes, independently of lz4_flex. The eight additional audited theorems are:

| Theorem | What is checked |
|---|---|
| lengthSound | Nibbles below 15 consume no extensions. Saturated lengths consume zero or more 255 bytes followed by a terminating byte below 255. |
| descriptorSound | Magic, version, supported flags and the 7 or 15 byte starting position |
| wordExact | Little-endian payload length and uncompressed flag |
| tokenSound | Token progress, literal span, match length, little-endian distance and dictionary boundary |
| compressedSound | Each emitted instruction follows a token in order and the cursor ends exactly at the block boundary |
| blocksSound | Raw and compressed blocks, linked or independent dictionaries, checksum spacing and exact terminal position |
| parseSound | Every successful parse yields an instruction list derived from this input's wire grammar |
| frameSound | For arbitrary input and destination slices, the extracted kernel terminates, preserves destination length and on success expands precisely the runs derived from the input |

The 22 audited theorems accept only propext, Classical.choice and
Quot.sound. The runner requires Lean to reject an unchecked match distance, an incorrect match source,
a raw length mismatch and an undersized nonfinal chunk.

```mermaid
flowchart TD
  B["Encoded frame"] --> T["Proved block and token parser"]
  B --> F["lz4_flex frame decoder"]
  T --> R["Proved instruction replay"]
  R --> L["Literal copy"]
  R --> M["Overlapping match copy"]
  L --> E["Exact byte comparison"]
  M --> E
  F --> E
  E -->|Agreement| G["Proved BG4 regroup when requested"]
  E -->|Mismatch| X["Reject"]
```

For every compressed frame the Worker compares its decoded bytes with the
library output before optional BG4 regrouping. The extracted parser and replay
do not call the library. Their proof of accepted output holds even if that
second implementation is wrong. The comparison adds a second output buffer
and extra decode work. Raw Xet frames retain their length-checked fast path.

The theorem proves soundness for the supported structural grammar. It does
not establish that all valid LZ4 frames are accepted. Descriptor BD restrictions,
the optional content-size value and checksum values remain checked by the
independent runtime gate. The grammar tracks their positions. The library,
the Rust wrapper around both decoders, JavaScript, I/O and hashes are outside
the proof. [The differential corpus](../tests/xet-wire.py) encodes with
system liblz4 and calls the shipped Wasm exports for LZ4 and BG4. It checks
90 byte-exact outputs and 450 wrong-size, truncated or trailing-data cases.

The runtime suite captures a minimal SDK shard, then builds indexed and
streaming variants from its records. It mutates every index word and footer
field. A separate shared-pool run restarts with a new repository and private
bucket, rejects grant replay, checks an isolated pool miss and reconstructs
through the trusted pool without retransmitting an xorb.

Hegel runs 128 generated transport partitions against the production scanner.
Each emitted leaf must cover the next contiguous source interval and the final
sequence must equal one-shot scanning. Proptest exercises 256 BG4/LZ4 round trips
and 256 arbitrary frame inputs, including failures. These are development dependencies.
The separate SMT check covers nine arithmetic and publication obligations and three
deliberately false controls.

## Publication and recovery

```sh
# EVERYSTATE is a binary path and TLA2TOOLS points to the TLC jar.
python proofs/model.py
sh build.sh
node tests/aba.mjs
MINIFLARE_WORKERD_PATH="$OPENCOMPUTE_WORKERD" node tests/aba.mjs
```

[The specification](XetHub.tla) explores two writers, two content identities and
up to three successful generation changes. Verification adds an immutable receipt.
A writer may reuse any verified identity. Restart discards volatile sessions. A
successful publish must preserve readability of every historical pin and use a
current generation. The model abstracts storage, verified identity and synchronous
transactions. It checks bounded safety only. It makes no liveness claim.

| Run | Everystate | TLC |
|---|---|---|
| Generation check with persistent receipts | 570 distinct states | 570 distinct states |
| Publish before verifying | Readable violated | Readable violated |
| Lose durable receipts on restart | Readable violated | Readable violated |
| Compare only the pin on content changes | NoStale violated | NoStale violated |

Tested with [Webfold Everystate](https://github.com/webfold-ai/everystate/commit/426aa30d74f29523f2765c29602131bef0c07269)
and TLC 2.19 from tla2tools 1.7.4. The [runtime regression](../tests/aba.mjs)
also calls the actual SQLite coordinator through local RPC. It captures generation
1, publishes B, republishes A and requires the stale write to fail at generation 3
with B still readable. This applies to in-flight generation checks. An HTTP client
that later supplies only the same content hash cannot distinguish two occurrences
of that hash. See the [recorded client runs](../artifact-results.jsonl) for the
separate real-transfer tests.

## Multivariate hypothesis test

Set XET_MVHT to an output JSON path and run `python tests/xet-contract.py`.
The [recorded run](mvht.json) compares full retransmission with repository
deduplication using 12 randomized pairs of the same warm 524,297-byte fixture.
Each arm uses a new write grant. Measurements cover request body bytes and
elapsed time for xorb upload or lookup plus the successful shard POST. These
counts exclude response bytes, HTTP headers, retries and SDK telemetry. The
fixture replays SDK wire data. A separate fresh SDK process must discover a
chunk over HTTP and complete with no xorb POST.

For each outcome, square the sum of paired differences and divide by the
sum of squared differences. Sum the two standardized statistics. Enumerate
all 4,096 joint pair swaps, flipping both outcomes together. Two were at
least as extreme as observed (joint p = 0.00048828125). Median request body
sizes were 525,241 and 336 bytes. Median elapsed times were 99.6 and 63.8 ms.
The test targets the joint sharp null under exchangeable order with no
carryover. It does not establish an independent latency effect or population
performance. The Antithesis evidence in verification.json is a separate local
Hegel SDK assertion catalog and hit, without a hosted Antithesis campaign.
