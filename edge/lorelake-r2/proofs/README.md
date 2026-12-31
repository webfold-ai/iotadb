# Xet verification

These checks cover the writable Lorelake Worker in [artifact mode](../ARTIFACTS.md).
Run from edge/lorelake-r2. The independent native comparison uses iotaDB PR 71.

```mermaid
flowchart TD
  R["Production Rust guards"] --> C["Charon LLBC"]
  C --> A["Aeneas Lean output"]
  A --> P["Standalone arithmetic interpretation"]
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
tools below. Set EVERYSTATE, TLA2TOOLS and OPENCOMPUTE_WORKERD to absolute paths.
The [local runner](verify.py) exits on any failure. It emits a JSON report with
source digests, tool versions, audited axioms, property results and both runtime
checks. The [committed report](verification.json) is a local run, not a signed
attestation. The separate transfer matrix takes several minutes.

```sh
python proofs/verify.py > verification-local.json
sh tests/artifact-matrix.sh > matrix-local.jsonl
python tests/check-parity.py matrix-local.jsonl verification-local.json
```

The third command checks that every transfer record identifies the Worker and
Wasm used in the verification run. To check the archived run directly, use
`python tests/check-parity.py artifact-results.jsonl proofs/verification.json`.

## Extraction and proof boundary

Use [the repository pins](../../../proofs/PINS). Install the pinned Rust nightly with
rustc-dev, rust-src and miri, and put Lean 4.31.0 on PATH. Keep the original release
archive next to the extracted tools. Python 3.12 is sufficient for these scripts.

```sh
(cd ../.. && cargo run --locked --manifest-path proofs/runner/Cargo.toml -- setup)
python proofs/extract.py
python proofs/check.py
cargo test --locked --lib
```

The small [translation crate](extract/Cargo.toml) points at the actual
[frame and CDC decisions](../src/xet_bounds.rs) used by the Wasm build.
The extraction check verifies the release archive and all three binaries, the
Charon commit and toolchain, then compares regenerated [Lean output](XetBounds.lean)
byte for byte. Changes require reviewing the new extraction before replacing that file.

[Prelude](Prelude.lean) interprets the emitted definitions using naturals and the
identity monad. The checker retains the definition bodies and drops Aeneas imports,
options and the global simplification attribute. This interpretation is a trusted
boundary. The two negative controls remove the raw length check and lower the minimum nonfinal chunk size. Each must cause a proof failure. The only numeric operations besides comparisons are constant multiplication
and addition. Review this assumption again if the guards change. The
[laws](Laws.lean) establish that the constants fit wasm32, characterize accepted
frame headers exactly, bound the chosen chunk by the available limit given a valid
cursor, characterize when a positive input is deferred and exclude short nonfinal
chunks. Only propext, Classical.choice and Quot.sound are permitted in the audit.
This does not build the full Aeneas Mathlib backend or verify the Rust compiler,
the scanner loop, the decoder or the cryptographic primitives.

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
