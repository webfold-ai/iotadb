# Independent CPU reference checkpoint entropy codecs

Two independent implementations of the core published mechanisms, not
upstream wire-compatible or production-optimized replicas:

- [NeuralZip](https://arxiv.org/abs/2610.09916): 256 KiB chunks,
  normalized exponent-histogram JS clustering (0.05 threshold),
  up to 254 adjacent exponent-pair symbols, greedy parsing,
  deterministic Huffman code lengths and pruning when a packed symbol
  costs more than its singleton alternatives. Frozen setup reused from
  a reference model; raw fallback for unsuitable or uneconomic chunks,
  sign/mantissa preserved bit-for-bit. Bounded groups/sample size.
  The paper's calibrated scaling/codebook bank, GPU inference kernels,
  layout-aware multi-tensor container and exact setup selection are not
  implemented. Setup serialization is independent of the paper's format.
- [ULPack](https://arxiv.org/abs/2610.14184): reversible ordered-integer
  displacement over raw BF16/F16/F32 words, Huffman length codebooks
  conditioned on the reference exponent, sign and upper refinement
  bits conditioned on exponent and residual length, remaining bits
  verbatim. Uses own prefix coder/model metadata, not an implementation
  of the paper's exact entropy coder, GPU path, or archive format.

Search found no usable author repository. The third-party `mlcodec`
reimplementation reports ULPack results but the inspected
f01dba586ebfaac6a949fe635b23ed84d7c90e47 release explicitly restricts
commercial use (PolyForm Noncommercial). No code from it incorporated.
No external project dependency added.

The code is a raw tensor research adapter, not a replacement for the
canonical Safetensors/Hub/Xet object. External archive and target SHA-256
pins, setup/reference pins, exact lengths, frame limits, canonical
prefix checks, zero pad/trailing checks and final whole-object digest
are required. Do not pass untrusted descriptors to upstream/raw
parsers. No automatic product publication or default codec change.

## Executed evidence

```sh
python scripts/test-checkpoint-entropy.py
python scripts/bench-checkpoint-entropy.py
python verification/checkpoint/prove.py
```

Seeded bit patterns including signed zeros, infinities and NaN payloads,
three formats, packed and residual paths, corruption/reference/budget and
prefix rejection, 15k random order-map roundtrips, all passed. 54 randomized
paired benchmark cases (3 formats x 2 sizes x 3 update distributions x
3 trials); each of four codecs restored the exact target, 216 comparisons.
Median derivative bytes (% original), including encoded archive metadata:

| Pattern | Zstd-3 | XOR shuffle Zstd | Shared exponent | Conditioned residual |
|---|---:|---:|---:|---:|
| Sparse 1% bit-pattern steps | 90.72 | 1.35 | 76.87 | 6.86 |
| Dense bit-pattern steps | 90.72 | 17.56 | 79.06 | 13.05 |
| Independent random bits | 100.02 | 100.02 | 100.61 | 100.63 |

Neural setup separate median 14.97 ms / 2,457 B per frozen book. Add it
once per setup reuse group; reference bytes retained independently for
XOR and conditioned residuals. Median encode/decode (ms) over all cases:
Zstd 0.086/0.042, XOR 0.163/0.139, shared 9.897/20.003, conditioned
62.075/17.198. Whole benchmark process peak RSS 37,264 KiB, not per-codec
PSS. These are intentionally unoptimized Python CPU references versus
native Zstd; no native speed improvement claim. On independent data raw
fallback outside the derivative envelope should be preferred. Sparse XOR
wins; dense residual wins for bytes, but not CPU. No actual model
checkpoint trajectory, GPU, managed R2/DO or production workload run.

Joint exploratory sign-flip tests: paired log(size/encode/decode ratios),
block by dtype,size,pattern (18 strata), 8192 randomized block sign flips
preserving correlations, statistic squared standardized mean. Both
comparisons p=(0+1)/(8192+1)=0.000122; significance includes the large
negative speed effects, not a claim of performance superiority, and the
synthetic fixture does not represent real model distribution. See
`benchmarks/checkpoint-entropy-factorial-20270101.json` for individual
case order, exact timing, size, setup charge, and restoration.

SMT (actual installed libz3): 10 distinct counterexample queries UNSAT
(order inverse/forward for 16/32, ordered residual recovery, exponent
recombination for BF16/F16/F32 and extent); three deliberate faulty
queries SAT. See `verification/checkpoint/results.json`. These are
proofs of explicitly modeled bitvector/integer laws, not Aeneas/Charon
extraction or proofs of Huffman decoder, parser, filesystem, or GPU.
Aeneas/Charon/Lean4 not available; do not claim their execution.

Next: port the verified bit primitives into the existing Rust
Apeiron/Wirefold entropy kernels, then qualify real authorized
checkpoint sequences and against ZipNN, Xdelta, Xet and existing codecs.
