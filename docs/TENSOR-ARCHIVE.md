# Native lossless model derivatives (opt-in)

`scripts/tensor-archive.py` uses upstream ZipNN 0.5.4 and Safetensors; it does not alter the native Hub or Wirefold identity, Xet protocol, existing canonical file paths, or Worker codec. Use only on explicitly selected, trusted all-BF16 Safetensors. Pack emits an opaque payload of independently encoded frames and an ordered manifest with original and stored SHA-256. Compression receives a private mutable copy (upstream mutates its input). Every compressed frame is decoded and checked before publication. Restore requires a trusted manifest digest, checks stored and raw identities, lengths and offsets, and only links the complete output after whole-file verification. Upstream C decoder is not a hostile-input security boundary: only trust manifests created by an authorized producer. This is a derived artifact, not a transparent existing Transformers/Xet storage codec. Do not replace the canonical model.safetensors with the derivative.

```sh
python scripts/tensor-archive.py pack model.safetensors packed
python scripts/tensor-archive.py restore packed restored.safetensors --trusted-manifest-sha256 "$MANIFEST_SHA"
python scripts/test-tensor-archive.py
python scripts/test-tensor-archive-hub.py --native target/release/iotadb-server --label native
```

The synthetic 8 MiB BF16 checkpoint was 8,388,688 B raw, 6,518,382 B zstd-3, 5,554,935 B including ZipNN manifest. Encode includes roundtrip verification and took 140.91 ms; restore 62.41 ms; zstd encode alone 44.72 ms. The stock Hub roundtrip on native iotaDB, stock workerd and OpenCompute-packaged workerd (local R2/DO emulation) verified original bytes and identical per-transport revision IDs. Managed Cloudflare QA with actual R2/SQLite DO and a 6 MiB checkpoint verified the original and derivative: 6,291,536 B raw / 4,166,198 B packed, direct R2 6.60 s up/0.86 s down, plain Hub 8.42/3.75 s, packed Hub 8.46/4.10 s. This is not a latency win on that single managed cold trial. Observed aggregate 5 PUTs / 18 GETs and 29 Worker requests / 89 subrequests / 1.51 seconds CPU; DO namespace observed, SQL rows and invoice unqualified. QA public route disabled afterward. No production change.

[Machine-readable receipt](benchmarks/tensor-archive-20270101.json). Next: native streaming codec behind authenticated canonical content layout, tensor-boundary and Xet cross-version dedup, bounded verified range decode; compare repeated real authorized checkpoints. No new format-family identity and no production default switch.


## Pinned Transformers / PEFT materialization

`tensor-model.py` packs a stock `save_pretrained` folder without rewriting original identity. Uniform F32/F16/BF16 weight files are compressed when smaller; mixed/uneconomic files remain raw. Use `pack_model`, `hub_fetch(repo,revision,endpoint,token)` and `transformers_load` or `peft_load` with a trusted descriptor hash; stock clients see verified local canonical files. Only eager local model loading, no remote code or offload; not transparent to unmodified remote `from_pretrained` calls. Native actual stock Transformers 4.57.3 and PEFT 0.18.0 trained one step, published both derivatives via private Hub, reconstructed and loaded exact logits. Base 2,715,880 -> 2,261,072 B, adapter 40,726 -> 37,607 B. See `docs/benchmarks/tensor-model-native-20270101.json`. No new dependencies; existing upstream Python tools. No managed benchmark for this loader yet.


## Bounded native range materialization and optional inference backends

The existing ZipNN manifest and canonical SHA-256 identity are unchanged.
`restore_ranges` validates all extents and total output budget before requesting
payload, coalesces complete frames up to 8 MiB per request, verifies every
stored and decoded frame, and publishes only the complete verified file.
`hub_range_fetch` requires a pinned direct Hub endpoint, exact HTTP 206,
Content-Range and Content-Length, refuses redirects and nonidentity content
encoding, and bounds the response read. It does not accelerate arbitrary
remote Hugging Face redirects. The manifest and raw-file fetch callbacks must
enforce their own transport limits; a local size check after fetch is not a
network quota. The native ZipNN decoder remains a trusted-producer boundary.

```python
# Load tensor-model.py with importlib as in test-tensor-model.py.
fetch = model.hub_fetch(repo, revision, endpoint, token)
ranges = model.hub_range_fetch(repo, revision, endpoint, token)
with model.materialized(fetch, descriptor_sha256, fetch_range=ranges) as path:
    # canonical, verified local safetensors
    pass
```

`transformers_load` and `peft_load` accept the same optional range callback.
`fastsafetensors_buffer` is an opt-in upstream native loader over verified
local files; no dependency added to the service. GDS is not the default and
upstream may fall back even when requested. `tensorizer_load` accepts an
explicitly published .tensors derivative (e.g. upstream TensorSerializer
output) and verifies the descriptor, complete file and upstream tensor hashes
before returning to the caller. It does not convert canonical Safetensors
into Tensorizer wire format, nor claim unverified network-to-GPU streaming.
Both adapters need real installed upstream packages and GPU qualification.

Executed here: raw-frame 12 MiB loopback range fixture, 13 -> 2 HTTP GETs
(same 12,582,918 bytes); exact original SHA-256 and no full payload fetch
through model materialization. Wrong digest, budget, body, HTTP status,
extent and redirect rejected without publishing an output. ZipNN, stock
Transformers/PEFT, Tensorizer and FastSafetensors are not installed in this
execution environment; no fresh native GPU or managed binding qualification.

## Reference checkpoint research

`scripts/bench-checkpoint-codecs.py` executes Zstd-3, byte shuffle, reference
XOR, reversible ordered-float residual and a reusable trained Zstd dictionary;
when already installed it also runs upstream xdelta3 and Blosc2. Compare
on raw same-shape tensor streams, not complete safetensors headers. Actual
synthetic BF16 bit patterns, 1,048,576 words (2 MiB), exact reconstruction:

| Changed fraction | Zstd | XOR/shuffle/Zstd | Ordered residual/shuffle/Zstd |
| --- | ---: | ---: | ---: |
| 1% | 1,629,653 B | 26,074 B | 37,877 B |
| 10% | 1,629,670 B | 163,827 B | 231,179 B |
| 100% +/- one bit-pattern step | 1,629,649 B | 353,291 B | 391,999 B |
| Independent random current bits | 2,097,209 B | 2,097,209 B | 2,097,209 B |

A 32 KiB reused Zstd dictionary provided no net advantage on this synthetic
distribution after charging the dictionary itself. Actual upstream Xdelta 3.3.0 (GCC -O3, DJW enabled, armor, LZMA and external compression disabled) also ran; its built-in test suite completed. Blosc2 was not installed. The reference transforms are research
baselines inspired by the questions asked in
[NeuralZip](https://arxiv.org/abs/2610.09916) and
[ULPack](https://arxiv.org/abs/2610.14184), **not** implementations of either
paper. Do not publish a delta as the canonical object; retain authenticated
reference identity and bound dependency depth, and account for base reads,
dictionary storage, decode CPU and recovery. See
`benchmarks/checkpoint-codecs-20270101.json` for timings and sizes.


## Verified VCDIFF derivatives

`scripts/tensor-delta.py` uses an explicitly supplied upstream Xdelta
executable, disables external compression transformations, pins base,
delta and target SHA-256 and sizes, bounds child output and timeout, and
rejects an uneconomic derivative. This is a single-reference local native
CLI, not a change to the canonical Hub file, Xet or the iotaDB core decoder.
Only trusted immutable input paths and authorized manifests are supported.
The base must be retained independently. Exact source/target identity is
checked; no chained delta format or automatic publication. The upstream C
decoder is not a hostile-input isolation boundary.

```sh
python scripts/tensor-delta.py --xdelta3 /path/to/xdelta3 pack base target derivative
python scripts/tensor-delta.py --xdelta3 /path/to/xdelta3 restore base derivative restored --manifest-sha256 "$PIN"
```

Actual 2,097,160-byte random-content insertion fixture: **379 B** VCDIFF
plus manifest, exact restore, wrong base/payload/manifest, output budget,
overwrite and uneconomic candidate rejected. Upstream benchmark on the
2 MiB synthetic tensor fixtures: 1% bit changes 69,537 B, 10% 724,736 B,
100% 2,110,985 B; XOR/shuffle/Zstd was stronger on that aligned workload.
Do not use a reference delta for unrelated checkpoints. The direct range
option also works through the existing loopback HF resolve adapter
(`tensor-model.py --direct-ranges`); raw-frame tests exercise the route.

## Optional Blosc2 derivative

`tensor-archive.py pack ... --codec blosc2` or
`pack_model(..., encoding="blosc2")` selects upstream Blosc2 Zstd on the
same independently hashed and bounded frames. Format version 2 marks this
explicit derivative; version 1 remains ZipNN, and older readers reject v2.
The payload retains the historical filename for the existing model descriptor
resolver. Each frame falls back to raw if compression is uneconomic. The
canonical Safetensors file/revision, Xet, and Worker codecs are unchanged.
Only operator-installed Blosc2 is used, no service dependency added. The
existing raw-frame regression and Python syntax check ran; actual Blosc2,
Torch, Safetensors and v2 compressed-frame tests need those upstream packages.
Do not enable by default until `scripts/test-tensor-blosc2.py` and the
stock Hub/inference integration pass with the actual codec. Bulk numerical
array support in Apeiron/Transcode is a separate native integration.
