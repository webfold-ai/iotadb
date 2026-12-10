# Building iotadb with Nix (tas-nix-build)

`flake.nix` uses the canonical caretaker build layer, pinned by revision.
Git dependencies are derived from this repository's Cargo.lock, including multiple
revisions and legacy URLs: no hand-maintained pin may drift from the lock.
The previously separate engine, server, log, credential and memory repositories
have consolidated here (see AGENTS.md); the historical layout notes below are
not the current repository topology.

## Canonical standalone server (2026-11-23)

```sh
nix build .#iotadb-server
nix build .#iotadb-server-oci
nix build .#iotadb-server-oci-layout
```

These package the existing `iotadb-server`, not an embedded replacement. The
OCI image runs as10001, owns /data, sets IOTADB_DATA_DIR=/data and has no
published host ports. Deployment must attach persistent storage and restrict
the unauthenticated listeners to the API. Native image build passes on the box
with Rust1.99 after repairing the stale workspace lock. Locked metadata also
passes; no new library-wide gate or SIGKILL durability result is claimed.
The library's existing sandbox exclusions remain unchanged.

Operately: recover-and-coordinate-EJEk5DkyKYIfFfAk7EsdBq.

## Historical pre-consolidation layout (corrected to the current tree)

The table below records the three-repository shape as it was. The right column is what is true at `0a773cb`.

| Repository before consolidation | Then | Now (`0a773cb`) |
|---|---|---|
| `iotadb` (this) | the storage engine crate (`iotadb`) plus `iotadb-log`, one workspace; a **library**, no binary since PR #15 (`store_cross_proc_child` was removed); consumer `lore-runner` as a git dependency; did **not** depend on `iotadb-core` or `iotadb-server` | the ONE workspace root, one flake: engine + wires + `iotadb-server` + `auth/kleis` + `bm25` + `cluster` + `crates/iotadb-catalog` + `codeindex` + `sim`, and `src/bin/` holds 87 binaries |
| `iotadb-core` | the extracted engine library (rel/kv/sql faces) over `bedrock-http`/`bedrock-transport` | merged into the `iotadb` package: no separate repository and no separate flake |
| `iotadb-server` | the standalone daemon over `iotadb-core`, own flake (daemon, SBOM, OCI image) | a workspace member (`iotadb-server/`), built by THIS flake: `.#iotadb-server`, `.#iotadb-server-oci`, `.#iotadb-server-oci-layout` |

Layout decision, recorded as it was made before the consolidation: one flake per repository, because each had
its own `Cargo.lock` and its own remote; a flake cannot build a repository's dependency graph from another
repository's lock. A repository that was only a dependency of another was consumed there as a pinned git input
(`flake = false`), as `lore-runner` consumed this one at rev `20acbcd`. Rejected: one umbrella flake over all
three (they shared no workspace, no lock and no git history). After the 2026-11 consolidation there is one
workspace, one lock and one remote, so there is one flake.

## Commands

```sh
nix build .#iotadb-sbom                          # CycloneDX 1.5 (iotadb, iotadb-log)
nix build .#checks.x86_64-linux.iotadb-test      # one gate: fmt clippy test doc deny audit
nix flake check                                  # all six gates
nix run .#repro-check -- .#iotadb-sbom           # build twice, compare byte for byte
nix develop                                      # pinned toolchain + cargo-deny/audit/cyclonedx
```

Only git-tracked files are visible to Nix: `git add` new files first. Required Nix settings on any builder:
`sandbox = true`, `sandbox-fallback = false`, `accept-flake-config = false` (the default), Nix >= 2.34.5.

## What was changed to make it build, and why

- `flake.nix`, `flake.lock`: inputs pinned by rev in the URL and by narHash in the lock (`tas-nix`, and every
  git source the lock carries — the flake derives them from `Cargo.lock`, so no hand list: 21 entries over 16
  URLs at `0a773cb`, including three apeiron revisions, two guardfold and three wirefold). Toolchain: `rustChannel = "1.99.0"`
  (the repository has no `rust-toolchain.toml`; CI uses `stable`).
- `nix/deny.toml`: at the time of that gate run `deny.toml` was not valid TOML (`unknown-git` was defined twice
  under `[sources]`; `allow-org` was a string where cargo-deny wants a table), so neither `cargo deny` nor Nix
  could read it. `deny.toml` is valid now (cargo-deny 0.20.2 reads it and `cargo deny --workspace check licenses
  sources` passes at head; checked 2026-12-08). `nix/deny.toml` remains the Nix gate's copy of the policy with
  `allow-git` left empty for the flake to fill with the git inputs.
- Two pipelines are composed in `flake.nix`: the library defaults (fmt, doc, deny, audit, SBOM) and one with
  `cargoExtraArgs = "--locked --workspace --lib"` for test and clippy. The repository's CI runs
  `cargo test --workspace --lib`; the default `cargo test` also builds the examples, and the 2026-10-23 run
  failed on `examples/mrl_bench.rs` (finding below — its reason is dated, see the note there). Two because the library's doc gate adds `--workspace` itself and cargo rejects
  it twice (tas-nix defect 06).
- `extraSourceFilter` keeps `assets/**` (`src/lib.rs` `include_str!`s `assets/ontologies/*.json`).
- `testSkip` at `0a773cb` (`flake.nix`) names four exclusions: `lorelake_persist_tests::*`,
  `vector::tests::save_and_load_round_trips_via_file`, `s3::tests::object_store_round_trips_put_get_range_list_with_delimiter_and_multipart`
  and `git_history::tests::checkpoint_round_trips_and_blame_finds_session`. The first two hard-code `/var/tmp`,
  which does not exist in the Nix sandbox; all four stay in cargo CI. The recorded 2026-10-23 run skipped 22
  tests and ran 476 lib tests and 74 `iotadb-log` tests.
- The `hashtrinity-vendorable` block that used to be in `flake.nix` (a workaround for tas-nix defect 02, below) is gone: no
  crate in the graph depends on hashtrinity any more (checked at `0a773cb`: `Cargo.lock` has no `hashtrinity` package).
  wirefold's derive crate keeps `proc_masq.rs` inside its own package.

## Results (2026-10-23, x86_64-linux, Nix 2.34.6, `sandbox-fallback = false`, cold start)

| Item | Result |
|---|---|
| `iotadb-sbom` | builds (two components: `iotadb`, `iotadb-log`) |
| `repro-check` of `iotadb-sbom` | reproducible (`nix run .#repro-check -- .#iotadb-sbom`: REPRODUCIBLE; the SBOM is the only artifact of a library) |
| gate `test` | **pass**: 476 passed, 2 ignored (lib); 74 passed, 12 ignored (`iotadb-log`) |
| gate `fmt` | **fail**: 847 diff hunks (the tree is not `cargo fmt` clean) |
| gate `clippy` | **fail**: 79 errors in the lib, 96 in the lib tests (`unexpected cfg` for features `native`/`wasm`, unused imports, `contains()` vs `iter().any()`, `too_many_arguments`, doc-comment formatting, ...) |
| gate `doc` | **fail**: `iotadb-log` has 3 unresolved intra-doc links (`crate::properties`, `Log::compact`, `read_from`); cargo stops there, so the `iotadb` crate's own docs were not checked |
| gate `deny` | **fail**, two items remain (re-run 2026-10-23 at apeiron `255ca30`, hashtrinity `92a8863`, transport `829b91f`): bans: 3 wildcard dependencies (`hashtrinity` and `transport` git dependencies without `version`, path dependency `iotadb-log`); licences: `iotadb` itself has no `license` field and no `publish = false`. The `apeiron` item is gone: `255ca30` replaced the GPL-3.0 `LICENSE` text with Apache-2.0 and declares `license = "Apache-2.0"` |
| gate `audit` | **fail**, for a configuration reason: `.cargo/audit.toml` has `database.source`, which cargo-audit 0.22 rejects (`unknown field database`). Run with that file out of the way, the lock has **5 advisories**: `rustls 0.23.45` RUSTSEC-2026-0346/0347/0348/0349 and `rustls-webpki 0.103.15` RUSTSEC-2026-0382 (fix: update the lock) |
| default `cargo test` (examples included) | **fail** (2026-10-23): `examples/mrl_bench.rs` then imported `iotadb::mrl`, which PR #15 had replaced by `iotadb::matryoshka`. Dated: `matryoshka` was deleted in Orca item 183 slice 1 and `src/mrl.rs` exists again, so this reason no longer describes the tree (not re-measured: needs a build) |

No gate was weakened to obtain these results, and no product code was edited. The findings are the repository's.

Run: a library has nothing to start. What ran is the test gate (above): `iotadb`'s own tests, which include a
RESP server tests on loopback sockets (`src/resp.rs`) and durable-store tests on files inside the sandbox. The integration tests in `tests/` (including the cross-process store tests) are not run: `--lib` only, as in the repository's CI.

## Pinning and re-pinning the build layer

`inputs.tas-nix.url` at `0a773cb` names `webfold-ai/caretaker?dir=nix` at rev
`b8cda7e4590c8aa6576d834c6363a6266ae5b9d8` (`flake.nix`). Earlier it named a `hosting-runtime` branch head
(`b42be0f2381f77a09e6cc86bb42f6d398b2e7b7a`); **that branch was not merged**, which is why the pin moved. After the squash
merge the rev may become unreachable, and every consumer must move to the merge commit:

1. Edit `rev=` in `flake.nix`.
2. `nix flake lock --update-input tas-nix` where the repository is readable, otherwise from a trusted checkout
   at the new rev: `FLAKE_DIR=. <hosting-runtime>/nix/scripts/pin-input.sh tas-nix <checkout>` (it refuses a
   checkout at another rev or with local changes, locks, and restores the real URL).
3. Review the `flake.lock` diff like a `Cargo.lock` diff; `nix flake check`.
4. (Defect 02 no longer applies to this repository: hashtrinity is not a dependency.)

Git dependencies are pinned the same way: change the rev in `Cargo.toml`/`Cargo.lock` and in `flake.nix` together
(the library refuses a flake input at another rev than the lock), then re-lock the input. Private repositories
cannot be fetched by a builder: lock them from a checkout at the pinned rev, as above; builders substitute the tree
from the signed cache by narHash.

## Known limits (tas-nix defects found while doing this; patches are in the lead's report)

- 01: a library-only workspace (`bins = { }`) fails `nix flake check` because `packages.default` is `head []`;
  `flake.nix` composes `mkRustPipeline` itself and leaves `default` out.
- 06: `cargoExtraArgs` containing `--workspace` makes the library's doc gate fail with "the argument '--workspace' cannot be used multiple times" (the doc gate appends `--workspace`); see the two pipelines above.
- 02: a git dependency whose crate reaches outside its own directory cannot be vendored (hashtrinity's
  `hashtrinity_derive` has `#[path = "../../src/proc_masq.rs"]`). The flake hands the lib the same tree with that
  file also inside the crate.
