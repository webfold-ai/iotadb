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
