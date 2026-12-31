# Read models and datasets through iotaDB

This optional Worker exposes two read-only Hugging Face Hub client workflows over Lorelake. It supports repository metadata, recursive root trees, individual file downloads and snapshots. It does not implement Git, LFS uploads, Xet, search or inference.

```mermaid
flowchart TD
    A["HF client"] --> B["Worker checks read token"]
    B --> C["Read published ref from R2"]
    C --> D["SQLite Durable Object checks manifest and sizes"]
    D --> E{"Requested data"}
    E -->|Metadata or HEAD| F["Return metadata"]
    E -->|File or range| G{"Verified chunk in memory?"}
    G -->|Hit| H["Return requested bytes"]
    G -->|Miss| I["R2 or private S3 service"]
    I --> J["Verify chunk with Wirefold in Wasm"]
    J --> H
```

## Operator contract

Keep the [single-bucket controls](SELF_HOSTING.md) and the existing operator credential. Set `IOTADB_HUB=read-v1` and provision a **distinct** secret `IOTADB_HUB_TOKEN` of 32–256 characters. This grants read access to all published Hub repositories in the dedicated bucket. Do not mix independent tenants or operator-only material. Use a separate worker and bucket per security domain. Reserve the `api` and `datasets` URL prefixes and avoid an owner name that equals the bucket route. Defaults stay disabled.

Use `HfApi(endpoint=origin, token=read_token)` and pass the same endpoint and token directly to `hf_hub_download` or `snapshot_download`. Use a private cache directory per origin and identity. Do not send a Hugging Face account credential to a private mirror. See [client assertions](tests/hub_client.py).

| Read | Path |
|---|---|
| Metadata | `/api/{models,datasets}/{owner}/{repo}` with optional `/revision/{revision}` |
| Tree | `/api/{models,datasets}/{owner}/{repo}/tree/{revision}?recursive=true` |
| Model | `/{owner}/{repo}/resolve/{revision}/{path}` |
| Dataset | `/datasets/{owner}/{repo}/resolve/{revision}/{path}` |

File GET and HEAD support ETag, exact If-None-Match, single byte ranges and exact ETag If-Range. Only simple ASCII path components are supported. An interrupted stream must be treated as incomplete. Later chunk verification failures can terminate an already-started response.

### Models

Publish file versions through the existing verified chunk and manifest routes. Publish a single-chunk JSON catalog up to 64 KiB with at most 512 unique paths. An example shape follows.

```json
{"kind":"models","id":"team/tiny","files":[{"path":"weights/data.bin","version":"<64 lowercase hex Lorelake version>"}]}
```

Set `refs/hub/models/team/tiny/revisions/<catalog-version>` to the catalog version first. Then advance `refs/hub/models/team/tiny/main` using the normal parent and ETag rules. Retain published pins for old snapshots. A guessed staged digest alone does not grant a read. Model ETags use a lore- prefix so clients cannot mistake a Lorelake version for a file SHA-256. A range verifies every overlapping chunk before releasing its bytes. A tree may read one layout per distinct artifact. Account for provider subrequest limits on large repositories.

### Datasets

The [native dataset contract](https://github.com/webfold-ai/iotadb/pull/71) uses `hf/{owner}/{repo}/main` containing the 64 ASCII SHA-256 hex characters of a v1 JSON manifest. Under the same prefix, `revisions/{sha256}` contains the exact manifest bytes and `objects/{sha256}` the shard bytes. Each path is a Lorelake ref, with the normal `refs/` prefix on the wire. Preserve the original bytes, including whitespace.

```json
{"version":1,"files":[{"path":"data/train-00000.jsonl","size":123,"sha256":"<64 lowercase hex content digest>"}]}
```

Publish only approved data. The Worker reads this representation from already published refs. It does not run Funes or automatically transfer a local lake. The tests use synthetic bytes. Limit each object and manifest to 4,000,000 bytes and 512 chunks, with up to 10,000 unique file paths in a manifest. GET verifies both the Lorelake chunks and the complete SHA-256 before slicing even a short range. HEAD checks metadata without downloading the shard. The additional integrity check costs more than the model range path.

## S3 and cache policy

With no `S3_CHUNKS` binding the service reads R2. With that private service binding, file chunks come from the configured replica. Metadata, refs, catalog bytes and CAS authority stay on R2. The binding receives only `GET https://chunks.invalid/chunks/<digest>`. Its implementation must map the key to one configured origin and bucket, sign privately, refuse redirects and return raw bytes. No client URL or bearer is forwarded. Unavailable or corrupt mirror data fails the read. The included Rust adapter exercises the real native S3 client against a loopback emulator only. A production service binding must be provisioned independently.

Opt in to `IOTADB_HUB_CACHE=verified-v1` to reuse immutable bytes within a warm isolate. The FIFO bound is 16 entries, 256 KiB per entry and 512 KiB total payload. Allocation overhead, Wasm buffers and the DO's bounded metadata caches are additional. Mutable refs and credentials are never cached. The current implementation does not collapse concurrent misses. Cache hits can mask replica outages until eviction. Check cold and warm behaviour separately.

## Reproduce on Linux

From this directory, install the locked Node dependencies with `npm ci`, then `npm run build` with the wasm32-unknown-unknown Rust target installed. Use an isolated Python environment with `moto[server]==5.2.7`, `boto3==1.45.11` and `huggingface_hub==0.36.2` or `huggingface_hub==1.33.0`. Install socksio if the environment requires it.

```sh
export CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=128 CARGO_BUILD_JOBS=2
(cd ../.. && cargo build --locked --release --example lorelake_edge_roundtrip --example lorelake_s3_mirror)
export NATIVE_ROUNDTRIP="$PWD/../../target/release/examples/lorelake_edge_roundtrip"
export NATIVE_MIRROR="$PWD/../../target/release/examples/lorelake_s3_mirror"
npm test
python tests/hub_moto.py
npm run check:config
```

Set MINIFLARE_WORKERD_PATH to the verified OpenCompute workerd executable to repeat on that runtime. The provider daemon and managed Cloudflare billing are outside this local test. See [measurements](HUB-RESULTS.md).
