# Publish or mirror a private Hub repository

The native path uses the existing [iotaDB Hub and LFS implementation](https://github.com/webfold-ai/iotadb/commit/2e3cebc36aa6afd8d6593453b67bc63a3c73ac37) from the separate Funes branch. Build that server with its blob face and repository-scoped Kleis keys. This branch supplies the edge gateway and optional private Python adapters. The separate [artifact-v1 backend](ARTIFACTS.md) can replace the native storage service using R2 and a SQLite Durable Object. The original read-v1 mode remains read-only.

```mermaid
flowchart TD
  A["HF client"] --> B{"Product access"}
  B --> C["Caretaker grant and OCI pull"]
  B --> D["Nexus workspace and dataset role"]
  C --> E{"Transfer"}
  D --> E
  E -->|Inline| F["Native commit"]
  E -->|Xet| G["Verify reordered chunks and SHA-256"]
  E -->|Git LFS| H["Scoped blob upload"]
  G --> H
  H --> F
  F --> I["Immutable Lorelake revision"]
  E -->|Pinned mirror| J["Verify upstream file identities"]
  J --> H
```

## Configuration

Use separate native lakes per product and tenant. Existing native publications use the dataset namespace for both product types. The Worker translates model paths and returned commit URLs. A **new** native model publication may opt in with `"nativeKind":"model"` alongside `"native":true`, using the model-only Kleis scopes and separate model refs in iotaDB PR 71. Do not change an existing entry to this mode without an explicit verified data migration. Basic LFS is the default for native models. Enable Xet only with a model-specific issuer. Pinned mirrors still use the dataset namespace. In PUBLICATIONS replace sha with `"native":true` for each writable repository, retaining the product ACL fields. The native main ref moves, while previous hashes remain readable. A backing repository must have exactly one access policy. Configure the following in the product Worker.

- NATIVE_HUB is the private service binding to the native HTTP face. Forward the method, body and Authorization unchanged and preserve manual redirects.
- BLOB_ORIGIN is the exact client-reachable HTTPS origin configured as IOTADB_HUB_BLOB_ORIGIN. Expose only signed /hub-lfs/ actions. Keep the general blob and operator faces private.
- NATIVE_GRANTS is a secret JSON map like `{"team/tiny":{"reader":"<repo-read-key>","writers":{"<sha256-of-raw-product-token>":"<repo-write-key>"}}}`. Use high entropy tokens and a separate Kleis key per writer. Keep credentials out of vars and source control. Missing writer entries deny writes. The authority must also approve every operation.
- The client uses HF_ENDPOINT and its own product bearer as HF_TOKEN. Without the Xet service set HF_HUB_DISABLE_XET=1 before importing huggingface_hub. Use separate HF_HOME directories per identity and endpoint. Set lfs.url to the repository URL followed by .git/info/lfs and scope the Git Authorization header to that endpoint.

Private create, preupload, add/delete, parent preconditions and LFS basic transfers use main. Git smart HTTP clone, branch push, history replication and full README schema validation are outside this surface. Search uses Link pagination over static configuration. Worker environment size limits may require smaller catalogs.

## Xet

For the [Worker backend](ARTIFACTS.md) use its built-in Xet issuer. For the native server set XET_NATIVE_KIND=model on the gateway and nativeKind to model in XET_CONFIG when using model keys. Omit both for dataset-backed publications. Run hub_xet.py privately with Python 3.12, hf-xet 1.8.2 and httpx. Provide secret XET_CONFIG with keys kind (models or datasets), id, destination (native origin), writer (Kleis), blob (blob origin), issuer (independent random secret at least 32 characters) and origin (public Xet HTTPS origin). Bind XET_ISSUER to the private adapter with XET_KEY matching issuer and XET_ORIGIN matching origin. Only route /v1/ and /v2/ and signed transfer ranges to the data plane. Keep /token/ and /read/ private. Preserve Range and Authorization and provide NO_PROXY for loopback. Redact capability URLs and disable caching at ingress.

This is a single-process compatibility adapter for trusted writers. Stage on a quota-limited temporary volume and isolate each repo. It uses eight concurrent 15-minute staging sessions, 512 MiB per session, 128 xorbs per session, an 8 MiB shard limit and serial ingestion. Enforce ingress body and concurrency limits. Tokens and signed ranges can outlive product revocation up to their expiry. Native commits still require live authorization.

The client falls back from direct grants and shard v2 to xorb and shard v1 uploads. The adapter reads ordered file segments, reconstructs with the reference Xet decoder, rehashes with hf_xet and independently checks size and SHA-256 before invoking the existing LFS batch API. Only verified files reach durable storage. It does not certify the entire shard index or implement global chunk lookup. Warm reads use v2 reconstructions. After staging expiry or restart, new HEAD requests use native LFS. Refresh the download if a ticket expires midstream.

## First-read import

For a dedicated read-only mirror entry set native to true and upstream to a 40-character upstream Git revision. Bind MIRROR privately to hub_mirror.py and set MIRROR_KEY on both services. Install huggingface_hub 1.26.0 with hf-xet. Provide MIRRORS as a secret JSON array of objects like this one.

```json
{"kind":"models","id":"team/tiny","revision":"<40 hex>","source":"owner/source","destination":"https://private-lake.example","writer":"<repo-write-key>","files":{"weights.bin":{"size":42,"sha256":"<64 hex>","xet":"<optional 64 hex>"}}}
```

The first authorized metadata or file read pulls only approved public files from the configured commit. No client credentials reach upstream. Use a dedicated cache and process with no ambient HF credentials. Respect license restrictions. The importer serializes concurrent misses, verifies identities, and commits a provenance receipt with the files. It refuses a changed destination on restart. Use an empty repo with a single writer per pin. The importer supports up to 255 selected files subject to native inline commit limits. Avoid README.md in the selection because the direct native endpoint lacks the SDK's card validation route. Provision enough disk and request time for cold imports.

## Reproduce

Set BIN to the native release binary directory, CARETAKER_HUB and NEXUS_HUB to absolute paths of the respective deploy/hub/worker.mjs files. Install the pinned clients above, git-lfs and this directory's npm dependencies.

```sh
node tests/catalog.mjs
node tests/hub.mjs
python tests/native-product.py "$BIN" 33 model "$CARETAKER_HUB"
python tests/native-product.py "$BIN" 33 dataset "$NEXUS_HUB"
python tests/native-product.py "$BIN" 33 model "$CARETAKER_HUB" --xet
python tests/native-product.py "$BIN" 128 dataset "$NEXUS_HUB" --xet
python tests/native-product.py "$BIN" 33 model "$CARETAKER_HUB" --mirror
```

The local tests use real workerd gateways, iotaDB server, minted temporary keys, SDK and git-lfs 3.6.1. Freighter and Nexus authority responses are fixtures. The mirror test substitutes a local official Xet CAS for the upstream network. It rejects wrong SHA-256 and Xet identities, observes one import and reopens the receipt without another fetch. The catalog test checks 1,000 grants across 84 pages with 500 visible results. Timings in native-results.jsonl are single synthetic loopback observations, including client overhead. They do not measure production throughput.


Run `node test-native-model-kind.mjs` from this directory to exercise opt-in model routing, scoped authorization, legacy mapping and Xet refusal using a simulated service binding. This is not a deployed Worker or billable activity benchmark.

### Git smart HTTP

Bind GIT_TRANSPORT to a private forge that enforces repository and ref policy.
Store GIT_GRANTS as a secret keyed by the catalog ID. Each entry has a reader
service key and a writers map from caller token SHA-256 to a scoped forge key.
Receive-pack also requires the corresponding NATIVE_GRANTS writer and product
authorization. Supply the product bearer via a URL-scoped Git HTTP extraHeader.
Models use /owner/name.git and datasets use /datasets/owner/name.git.
The gateway streams packs and replaces caller credentials. The forge owns
Git refs. Pushing does not automatically publish a Hub snapshot.
See [the local Git integration test](tests/git-smart.py).
