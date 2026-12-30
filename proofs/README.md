# iotaDB's proofs

*What is proved, how, and what is still missing.*

The pattern is wirefold's (wirefold main `75d43ff`, PR #22): one Rust program drives the whole
pipeline — Charon (Rust → LLBC), Aeneas (LLBC → Lean), `lake build`, and the axiom audit — and
writes a receipt that binds the tools and the files. There is no shell glue to trust.

| piece | where | role |
|---|---|---|
| the journal-fold model | `lean/Iotadb/Journal.lean` | the framing and the fold, proved |
| the axiom audit | `lean/Iotadb/Audit.lean` | `#print axioms` for every theorem the gate requires |
| the extraction root | `extract/lib.rs` | `#[path]`-includes the **real** `bm25/src/lib.rs` and the **real** `iotadb-log/src/{crc32,frame}.rs`; the `w_*` wrappers are Charon's roots |
| the pins | `PINS` | the Aeneas release archive (sha256), the Charon commit, the Rust and Lean toolchains, the Mathlib revision |
| the float boundary | `boundary-axioms.txt` | the S1 decision, the float axioms, and what is **not** proved about `f32`/`f64` |
| the receipt | `RECEIPT` | written only by a green `check --write-receipt`; `cargo test` recomputes the digests |
| the gate | `runner/tests/receipt.rs` | receipt digests are checked by the standalone runner, without building the engine's benchmark binaries |

## Commands

```sh
cargo run --manifest-path proofs/runner/Cargo.toml --release -- setup          # install/verify the pinned toolchain under .box/aeneas
cargo run --manifest-path proofs/runner/Cargo.toml --release -- regen --check  # Charon + Aeneas, fail on drift
cargo run --manifest-path proofs/runner/Cargo.toml --release -- lean           # lake build + the axiom audit
cargo run --manifest-path proofs/runner/Cargo.toml --release -- check --write-receipt   # all of it
```

Every step fails (non-zero exit) when a tool is missing, a pin differs, `lake build` fails, a
`sorry` or a forbidden token (`native_decide`, `bv_decide`, `ofReduceBool`, `implemented_by`)
appears in the hand-written Lean, or a theorem depends on an axiom other than `propext`,
`Classical.choice`, `Quot.sound`. Nothing is skipped silently.

## The toolchain, and what may be reused

`PINS` names the **published Aeneas release** (`nightly-2026.09.09-505b6ca`, archive sha256
`d5ba53b1…`), Charon commit `b104e24`, `nightly-2026-08-18`, Lean `v4.31.0` and Mathlib
`fabf563`. Those are the pins wirefold's proofs use and the ones apeiron's `proof/bootstrap.sh`
pins.

**A patched build is not interchangeable with the pinned release.** item 41's canonical
bootstrap is patched, and its build identity depends on the absolute path of the OCaml standard
library it was built against — so its identity is not the identity `PINS` names, and the two
extractors are not assumed to produce the same Lean. `setup` verifies the archive's sha256 and
Charon's commit before anything runs; a different toolchain is refused rather than silently
accepted. iotaDB's own extraction, model and receipt are its own artefacts: a shared build
cache does not supply iotaDB's proofs.

`lake` is run with `HOME` pointed at `.box/home` inside this lane, so `lake exe cache get`
writes into the lane and not into a shared `~/.cache/mathlib` another consumer owns.

## What is proved today

**The journal fold (S2).** `lean/Iotadb/Journal.lean` models the framing and the fold:

| theorem | statement |
|---|---|
| `scan_wellFormed` | a scan of a well-formed file returns exactly that file's payloads |
| `scanWhole_is_prefix` | the records the scan keeps are a prefix of the file's records |
| `scan_is_prefix` | the payloads the scan returns are a prefix of the file's records |
| `scanWhole_wellFormed` | every record the scan keeps is well formed |
| `scanTorn_ignores_the_tail` | a torn tail contributes no record |
| `scan_never_partial` | no returned record is partial: the header's length is the payload's length and the CRC matched |
| `apply_append` | the fold law: applying a list of operations is applying them one at a time |
| `replay_append` | the journal fold: `replay (append s ops) = apply s ops` |

The model uses Lean's core only — no Mathlib — and it was checked with the pinned Lean
`v4.31.0` on 2026-11-29: the file compiles with no errors, and the axiom audit reports only
`propext` and `Quot.sound` for every theorem (no `sorryAx`).

## What is NOT proved yet

1. **The refinement.** The theorems above are about the model. The statement that binds them to
   the executed Rust — "the extracted `decode_at` returns what this model says" — needs the
   extraction, and it is written against the names Aeneas generates
   (`lean/Iotadb/Refinement.lean`). This file is still missing. Charon ran on all six roots,
   and the pinned release regenerated the six wrappers. Execution refinement is still open.
2. **The BM25 properties (S1).** The float decision and the axioms are recorded in
   `boundary-axioms.txt`, and the extraction root for the real `bm25/src/lib.rs` is in place, but
   the four properties (`idf_nonneg`, `term_mono_tf`, `score_is_fold`, `score_perm_invariant`)
   are not yet stated in Lean. Two of them need a float algebra with a hand-rolled ordered-field
   structure (the model cannot use Mathlib's `ℝ` and still be about the opaque float), and the
   other two need `lex_bm25`'s own definitions of `score` and its combination, which are in the
   retrieval layer rather than in the formula crate. **This is the next piece of work.**
3. **The anti-vacuity witness.** The S1 task requires a concrete model of the float axioms. The
   plan is the rationals with `ln := identity`; it needs Mathlib's `ℚ`, so it lands with the
   Mathlib build.
4. **The receipt.** `proofs/RECEIPT` does not exist yet, because it may only be written by a
   green `check --write-receipt`, and no full run has passed. Until it does,
   `cargo test --locked --manifest-path proofs/runner/Cargo.toml --test receipt` fails: the gate
   says the Lean check has not been done. It builds only the standalone proof runner, not the
   root package's benchmark binaries.

## The rule this directory follows

A receipt is evidence of a **run**; the Lean kernel's verdict is the **proof**. A theorem count
is not evidence, a byte-identical extraction is not evidence of freshness, and a specification
is not an execution refinement. When the toolchain has run, the receipt will say which tools,
which files and which axioms — and the drift check will make any later edit fail until the gate
has been re-run.

## Compact extraction on Linux agents

Set `APEIRON_HOME` to an absolute Apeiron checkout with `tools/cloud-proof/focus`.
Run `proofs/compact.sh --install` once, then `proofs/compact.sh` with the cached
tools. The host Cargo builds the locked runner. Charon uses the standalone
extraction crate with the pinned metadata sysroot. The runner compares generated
Lean byte for byte in a separate staging directory and fails on drift or missing
output. This command never writes a proof receipt or replaces the Lake audit.

For the core-only journal check use `proofs/compact.sh --install --journal`,
then `proofs/compact.sh --journal`. It checks nine distinct theorem names
(including the well-formedness helper) and their axiom dependencies. The extraction uses exact IEEE words for half and one. See
`boundary-axioms.txt` for the opaque float operations. Partial translator
output is never accepted.
