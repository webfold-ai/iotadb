# Weight codec and storage trials, 2027-01-01

Single Linux x86-64 CPU executor. See scripts/bench-native-weight-codecs.py.
Set MINILM to sentence-transformers/all-MiniLM-L6-v2 model.safetensors
(SHA-256 53aa51172d142c89d9012cce15ae4d6cc0ca6895895114379cacb4fab128d9db)
and NEURALZIP=1. The target is encoder.layer.1.intermediate.dense.weight,
cast using torch 2.9.1+cpu. The NeuralZip setup donor is layer 0, same shape.
This corrects the earlier repository search: the paper links to
[NeuralZip](https://github.com/MartinEBravo/neuralzip/tree/ae1b156510dbbbb6f63103cb66fa8354dd403fc1).
Built its native CPU extension for measurement only. Its ASSET_LICENSES.md
declares no root license. No upstream implementation vendored or linked into the product.
GPU package initialization omitted. No GPU, throughput-at-scale or end-to-end inference claim.

C-Blosc2 3.10.1 via blosc2 4.18.0, level 3. ZipNN 0.5.4 built with GCC.
One codec thread, one warmup, five measured runs, medians. Rows show stored
bytes, encode ms, decode ms. NeuralZip includes compact JSON metadata, setup
timed separately. ZipNN includes a new input clone: without it, repeated
BF16 round trips failed. input_changed compares original bytes to the tensor
after compressing it once. Do not give that build a shared writable buffer.
Successful measured decodes matched input bytes.

Icechunk 2.6.1 with Zarr 3.5.0 on local disk, single writer, uncompressed
256 KiB byte chunks. Rows show initial repository bytes, additional bytes
after a one-byte update, median 4 KiB read ms, median full read ms immediately
after that read. Four pairs of original and updated snapshot reads. Both
versions checked. Timings exclude opening the array. File lengths include
repository metadata. No remote requests or concurrent commit test.

```text
bfloat16 1179648
LZ4-SHUFFLE 1045518 3.332 0.455
LZ4-BITSHUFFLE 888724 1.179 0.293
ZSTD-SHUFFLE 838319 9.938 1.129
ZSTD-BITSHUFFLE 880621 2.709 0.321
input_changed True
ZipNN 787639 3.439 2.356
Icechunk 1312696 263600 2.262730999973428 16.130550499951823
setup_ms 48.598271000173554
NeuralZip 788339 1.75 2.86
float16 1179648
LZ4-SHUFFLE 1179680 0.201 0.035
LZ4-BITSHUFFLE 1108280 0.419 0.201
ZSTD-SHUFFLE 1006308 4.139 0.516
ZSTD-BITSHUFFLE 1107119 0.956 0.268
input_changed False
ZipNN 1004650 6.395 1.653
Icechunk 1312712 263605 1.6476834999821222 12.56647149989476
setup_ms 6.152467999982036
NeuralZip 1010208 0.861 0.731
float32 2359296
LZ4-SHUFFLE 2224962 2.184 0.672
LZ4-BITSHUFFLE 2074771 1.167 0.77
ZSTD-SHUFFLE 2018105 9.73 1.281
ZSTD-BITSHUFFLE 2066417 2.363 0.817
input_changed True
ZipNN 1967533 7.049 1.408
Icechunk 2361406 263704 1.6129709999859188 17.40847600001416
setup_ms 31.20970700001635
NeuralZip 1970038 4.869 4.005
```

## Native ULPack

Rust implementation of [algorithms 1 and 2](https://arxiv.org/abs/2610.14184)
with modular ZigZag, shared displacement shifts, two conditional refinements,
raw tail and interleaved static rANS. Local ULP1 framing, CPU only.
No claim of upstream archive compatibility. Feed examples/ulpack_factorial.rs
the three raw layer 1 tensors in BF16, F16 and F32 order. Each precision uses
three consecutive blocks at each size. Stride 0 means unchanged, 100 flips the
low bit of every hundredth word, 1 flips it on every word. These are artificial
updates, not training trajectories. See ulpack-native-20270101.csv.
All 54 restored exactly. The 256 KiB median at stride 100 was 2,119 bytes
excluding the mandatory base, 6.891 ms encode and 6.826 ms decode with both
hash checks. Small differences between methods should be retested on a dedicated host.

Rust 1.101.0 optimized isolated modules, Apeiron SHA-256, no full workspace
build. The exhaustive 16-bit test passed. verification/checkpoint/ulpack.py
using Z3 5.5.0 rejected 97 modeled counterexamples and found three injected
faults. The rANS check separates quotient and remainder recovery. This
does not prove the Rust parser, renormalization loop, allocation limits or
end-to-end codec. No extracted Lean verification.

## Tensorizer

CoreWeave tensorizer 2.12.1 TensorSerializer.write_state_dict produced
a v2 file containing 8x8 arange tensors in F32, BF16 and F16. A loopback
HTTP 206 adapter provided the Rust reader with bytes 0–72 and 73–262216,
then only 262295–262550, 262644–262771 and 262850–262977 for the three
tensors. Independent PyTorch raw-byte pins passed and intentionally bad
pins cleared the output. Additional malformed extent test passed. Index
overhead dominates this tiny case. This checks the callback and format,
not managed HTTP, production authorization, GPU or the live Lorelake backend.
