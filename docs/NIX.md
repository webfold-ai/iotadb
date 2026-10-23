# Building memoryfold with Nix (tas-nix-build)

`flake.nix` builds this crate on the platform's shared Nix build layer (`Tasmanian-Cloud/hosting-runtime`, directory
`nix/`, library `lib.mkRustFlake`; design: `docs/tas-nix-build.md` there, sections 3.1 and 15): one pinned compiler,
the same six gates as every other service, an SBOM, reproducible OCI images, and a reproducibility check.

## STATUS: the flake is wired and locked; at the pinned HEAD the crate does not compile

`memoryfold` at `bec19e1` (origin/main) fails to compile, for reasons in this repository, not in the build layer.
Reproduced outside Nix with plain `cargo check --lib` against the same locked graph: identical errors.

| What | Error |
|---|---|
| the library (`src/trace_ontology.rs`, 41 errors) | uses `SyntaxTerm::Atom(Atom::String(..))` (hashtrinity's `SyntaxTerm` is `Nb`/`B`/`Bu`/`Fourth`/`Unknown`, `Atom` is `Bool`/`Num`/`Str`), `Citation::new(SourceInfo, ..)` (no such function) and `DocTree::from_markdown(String)` (takes `&str`). Nothing else references the module. This breaks every binary, so **nothing in the real build compiles** |
| the `memoryfold-mcp` binary (20 errors; its test target 36) | `struct Journal` is defined twice (it clashes with the imported trait `Journal`), the tests `two_sessions_share_one_id_space_and_forget_hits_the_named_record` and `an_indexed_document_survives_its_source_file_being_deleted` are defined twice, `File`, `OpenOptions`, `err` and `j` are out of scope: a bad merge of `src/bin/memoryfold_mcp.rs`. `cargo test` aborts for every target because of it |

Both are product changes, so they are reported, not patched. To see the rest of the crate work, the flake carries a
**diagnostic** build (`diag-*` packages, below): the same tree with the one line `pub mod trace_ontology;` removed.
It is not wired into `nix flake check` and must never be released; the real outputs are the ones that have to go green.

## Commands

```sh
export NIX_CONFIG="sandbox-fallback = false"     # builders need sandbox = true; sandbox-fallback defaults to true
git add -N flake.nix flake.lock nix              # only git-tracked files are visible to a flake
nix build .#memfold                              # the local fused-retrieval CLI (add / retrieve / stats)    FAILS at HEAD
nix build .#memoryfold-mcp .#memorybench .#doctree_demo .#landscape_mcp                                    # FAIL at HEAD
nix build .#memoryfold-sbom                      # CycloneDX 1.5, builds (does not compile anything)
nix build .#memfold-oci-layout                   # (also .#memfold-oci, .#memoryfold-mcp-oci[-layout])    FAIL at HEAD
nix flake check --keep-going                     # all six gates (fmt clippy test doc deny audit)         ALL SIX FAIL at HEAD
nix run .#repro-check -- .#memoryfold-sbom       # build twice, compare
# the diagnostic build (trace_ontology removed): binaries, images, gates
nix build .#diag-memfold .#diag-memorybench .#diag-doctree_demo .#diag-landscape_mcp
nix build .#diag-memfold-oci-layout .#diag-memfold-oci
nix build .#diag-test-lib                        # `cargo test --lib`, the repository's own CI command
nix build .#diag-clippy .#diag-doc .#diag-test   # (these fail: findings below)
nix run .#repro-check -- .#diag-memfold
nix/memfold-smoke.sh "$(nix build .#diag-memfold --no-link --print-out-paths)/bin/memfold"   # run it for real
```

Packages: `memfold`, `memoryfold-mcp`, `memorybench`, `doctree_demo`, `landscape_mcp`; the other 76 `[[bin]]` entries
(benchmark adapters) have no package of their own (every package is one `cargo build --bin X` that recompiles the
library) but are compiled by the clippy, test and doc gates (`--all-targets`). Images: `memfold`, `memoryfold-mcp`
(`org.opencontainers.image.licenses = MIT OR Apache-2.0`; the library's default label is AGPL).

## What changed in the repository, and why

* `Cargo.toml` (the minimum): `modelfold`, `guardfold`, `aim-core`, `sangdb` were `path = "../<name>"` sibling
  checkouts that a hermetic build cannot see (the TODO comments said they were meant to become git URLs; the
  repositories exist). Now: `Webfold/modelfold` and `Webfold/guardfold` on their default branches **without `rev`**
  (`verdict`, reached through `sangsec`, depends on modelfold's default branch, and modelfold names guardfold's; a `rev`
  here would put two copies of each in the graph; `Cargo.lock` pins the commit, like `pii-core` already did),
  `Webfold/aim` (package `aim-core`, `rev 1ab27ad`) and `Webfold/sangdb` (`rev 657dc93`, on the branch of this series, not on the default branch).
* `Cargo.lock`: the committed lock matched neither layout (`guardfold 0.0.0`, `modelfold 0.0.0`, `[[patch.unused]]`,
  `aim-core` without a source). Regenerated minimally with `cargo metadata` (existing versions kept; 195 -> 266 packages).
* `flake.nix`, `flake.lock`: 14 inputs pinned by rev and narHash. `rustChannel = "1.99.0"` (no `rust-toolchain.toml`).
  No `deny.toml` is passed: the shared policy is used (the repository's own `deny.toml` allows FSL and wildcard git
  dependencies; adopting it is a decision, see "Gates").
* `nix/Cargo.lock`: the lock of the tree the flake builds (hashtrinity is a path there, see below). `nix/gen-lock.sh`
  syncs it (`--update` re-resolves, `--check` verifies). `nix/pin-multi.sh` locks the private inputs. `nix/memfold-smoke.sh`
  runs the built CLI.

### How the dependency graph is made reproducible

| Piece | Why |
|---|---|
| hashtrinity as a path through `.cargo/config.toml` `[patch]` to the pinned input (`92a8863`) | the graph holds hashtrinity at two revisions (`2c36b99` for modelfold, guardfold, sangsec, kleis; `92a8863` for memoryfold, sangdb, transport, relayfold) and the build layer takes one input per repository. The two revisions have identical sources apart from `Cargo.toml` (the apeiron pin and version requirement), a README and workflows. The path is the input's store path, **outside** the tree, because Crane stubs every package inside the tree during the dependency build (third-party crates then fail against the stub) and refuses a store path inside a `Cargo.toml` (`builtins.toFile`). `extraBuildInputs` puts the input in every build's closure. The same path makes `hashtrinity_derive`'s `#[path = "../../src/proc_masq.rs"]` resolve |
| `verdictVendorable` (TEMPORARY, defect 03) | verdict's workspace has a member (`verdict-companion`) with a path dependency outside the repository; Crane runs `cargo metadata` on the whole checkout. Same tree without that member, same rev |
| the tree's own `src`, named `memoryfold-src` | assembled derivation (`Cargo.toml` verbatim + `src`, `tests`, `examples` + `.cargo/config.toml`), so the lock, the toolchain and `cleanSource = false` are given explicitly; `fmtArgs = "-p memoryfold"` keeps `cargo fmt` off the path dependency. The name matters: Crane names the dependency source after it, so the real and the diagnostic build share one dependency derivation only if both sources are named alike |
| `crateNativeBuildInputs = [ git ]` | `git_history`'s tests run `git init` / `git commit` |

Revisions that are not on their repository's default branch (the layer's policy is "default branch only"; these are the
revisions the upstream manifests and locks name): `sangsec d2bdcb8` (the `fix/duplicate-is-ident-byte` branch,
as `Cargo.toml` says), `transport 829b91f` (the series branch head, ahead of main), `transcode f855e42` (diverged), `relayfold
84169b1` (ahead of main) and `sangdb 657dc93` (series branch head). `kleis a696e1d` is one behind master and stays: it
is on hashtrinity `2c36b99`, and a newer kleis changes `Kvlog::open` to return `KvlogError`, which `src/room.rs` does not handle
(4 errors, found by trying `319eac2`).

## Results (2026-10-23, x86_64-linux, Nix 2.34.6, `sandbox-fallback = false`, cold start for every memoryfold derivation)

| Item | Result |
|---|---|
| `.#memfold`, `.#memoryfold-mcp`, `.#memorybench`, `.#doctree_demo`, `.#landscape_mcp`, images, `repro-check` of them | **do not build** (above); `repro-check .#memfold`: BUILD-FAILED |
| `.#memoryfold-sbom` | builds: 221 components, CycloneDX 1.5; `repro-check`: REPRODUCIBLE. hashtrinity appears with a `file:///nix/store/...` purl rather than its git rev (it is a path in the build) |
| gate `fmt` | **fail**: 596 diff hunks in 86 files (the largest: `memoryfold_mcp.rs` 47, `landscape_tree.rs` 30, `journal.rs` 24, `landscape.rs` 21, `trace_ontology.rs` 15, `memfold.rs` 13). The CI runs `cargo fmt --all -- --check` too |
| gates `clippy`, `doc`, `test` | **fail to compile** the library (above). `test` additionally cannot compile the `memoryfold-mcp` test target |
| gate `deny` (shared policy) | **fail**: `bans`: 8 wildcard dependencies on `memoryfold` (git dependencies without a version); `licenses`: `modelfold` is `FSL-1.1-ALv2` (not in the shared allow-list; the repository's own `deny.toml` allows it), `kleis`, `sangdb`, `transcode` have no `license` field. The former `apeiron@a2b5093` GPL-3.0 `LICENSE` finding is gone (re-run 2026-10-23: the build patches every hashtrinity to the one `92a8863` input, whose apeiron pin is `255ca30`, Apache-2.0 with the SPDX field); `sources` ok |
| gate `audit` | **fail**: 6 advisories in the lock: `rustls 0.23.45` RUSTSEC-2026-0346/0347/0348/0349, `rustls-webpki 0.103.15` RUSTSEC-2026-0382, `webpki-roots 1.0.9` RUSTSEC-2026-0381 (`cargo update -p rustls -p rustls-webpki -p webpki-roots` in both locks, then `nix/gen-lock.sh --check`, is the likely fix; not done here, it changes what was measured). The log prints a "couldn't check if the package is yanked" line per crate (no network in the sandbox; the gate ignores `yanked` on purpose) |
| diagnostic `diag-memfold`, `diag-memorybench`, `diag-doctree_demo`, `diag-landscape_mcp` | build. `diag-memoryfold-mcp`: **does not build** (20 errors) |
| diagnostic `diag-memfold-oci[-layout]` | build; layout manifest digest `sha256:73d3db2bf0069f9f59a7976f9e55fd5b3aa12c86e5135b8484ca7db4f6e24e08` |
| `repro-check` | REPRODUCIBLE: `diag-memfold`, `diag-memorybench`, `diag-memfold-oci-layout`, `memoryfold-sbom` |
| diagnostic `diag-test-lib` (`cargo test --lib`, the CI command) | **282 passed, 13 failed, 3 ignored**. The same 13 fail under plain `cargo test --lib` outside Nix (debug profile): `auto::rrsi::driver` 1, `auto::rrsi::integration` 2, `memos` 3, `qa` 3, `screen` 1, crate root 3 (`context_windows_drop_superseded_and_retracted_anchors`, `memops_add_noop_supersede`, `noop_arm_skips_supersede`). The memory-operation tests expect `MemoryOp::Supersede`/`Noop` and the RRSI critic expects `Reject`; the code returns another outcome. Findings in the code; the one sandbox-caused failure (`git` missing) is fixed by `crateNativeBuildInputs` |
| diagnostic `diag-test` (all targets) | does not compile (`memoryfold-mcp` test target, 36 errors) |
| diagnostic `diag-clippy` (`--all-targets --no-deps -D warnings`, rustc 1.99.0) | **fail**: 60 errors in the library, 76 in its test target (unused imports and variables, needless borrows, non-snake-case names, dead code, ...); Clippy stops at the first failing crate, so the 81 binaries are not yet linted |
| diagnostic `diag-doc` (`--deny warnings`) | **fail**: 20 unresolved intra-doc links (`auto_runtime::Guard::build_conformal`, `Evaluator::calibrate`, `SearchLoop::finalize_evaluation`, ...) and 2 public docs linking to private items |

No gate was weakened and no product code was edited. The diagnostic tree removes one module declaration at build
time (asserted to apply) and is the only deviation from the repository.

## What was run

`nix/memfold-smoke.sh` runs the Nix-built `memfold` (the **diagnostic** build) from `/nix/store` against a throwaway
`MEMORYFOLD_STORE`: **21 of 21 assertions pass**. `help` exits 0, an unknown command exits 2; an empty store gives
`count 0` and no hits; three records added (one via stdin) get ids 0, 1, 2 and `count 3`; an empty text is refused
(exit 1); `retrieve` puts the right record on top for three different questions, `--k 1` bounds the result, the text
round-trips, and each hit carries `score`, `lexical`, `semantic`, `entity`, `temporal`; `stats` reports the count and
both log sizes; on disk `memory.kvlog` has three `S<TAB>rec:N<TAB><hex msgpack>` lines (record 2's hex decodes to the
added text), `rel.kvlog` has `S<TAB>memory:rec:2#mentions<TAB>entity:...`, and `count` is 3; after a restart (a new
process) the next id is 3, the old records are still retrieved, and the log has four lines (appended, not
rewritten). Mutation check: a wrapper that corrupts the top hit's id fails 2 assertions; one that lies about the
count fails 1. Note: the store is a `.kvlog` pair (the sangdb AOF twin), not JSONL; the default location is
`$HOME/.memoryfold` (files are created with the process umask, 0644).

The image runs too (this run was on the build one commit of flake changes earlier than the digest above: same sources, `git` not yet among the native inputs; the final tree's image was built and `repro-check`ed but not re-run in Docker): `diag-memfold-oci` loaded into a local Docker daemon and run with `--network none --read-only
--cap-drop ALL` as `65532:65532`, `MEMORYFOLD_STORE` on a mounted volume: `add` x2, `retrieve` (the right record),
`stats`, `help` all work; the files are owned by 65532. `doctree_demo` answered a query over a markdown file with
the right section; `memorybench --help` prints its usage (it needs a LongMemEval dataset, not run); `landscape_mcp`
answered MCP `initialize` and `tools/list` over stdio.

## Settings

The builders require `sandbox = true`, `sandbox-fallback = false`, `accept-flake-config = false`, no extra substituters
(`hosting-runtime/nix/README.md`).

## Pinning and re-pinning

* **The build layer.** `inputs.tas-nix.url` names `hosting-runtime` rev `b42be0f2381f77a09e6cc86bb42f6d398b2e7b7a`, the
  head of the branch `claude/vigilant-heisenberg-kjspke`, **which is not merged**. After a squash merge that commit can
  become unreachable and every consumer must move to the merge commit: edit `rev=` in `flake.nix` (keep `shallow=1`),
  lock it from a trusted checkout at that rev with `nix/pin-multi.sh tas-nix=<hosting-runtime checkout>`, review the
  `flake.lock` diff like a `Cargo.lock` diff, run `nix flake check --keep-going`. If the new layer carries the fixes for
  the defects below (git inputs per URL as a list, checkout top-level directories, `depsExtraArgs`, a
  `gitCheckoutOverrides` hook), delete the hashtrinity path patch and `verdictVendorable`, route hashtrinity through
  `gitInputs`, and re-run `nix/gen-lock.sh`.
* **Git dependencies** are `flake = false` inputs pinned by `rev` in `flake.nix`, in step with `nix/Cargo.lock` (a rev
  that differs from the lock is an evaluation error). To move one: change its `rev` in `Cargo.toml` (or run
  `cargo update -p <crate>` for the default-branch ones), `nix/gen-lock.sh` (syncs `nix/Cargo.lock`), then also sync
  the repository's own `Cargo.lock`, change the input's `rev` in `flake.nix`, `nix/pin-multi.sh <input>=<checkout>`.
  hashtrinity's input is the revision the *Nix* build uses for every crate; keep it on hashtrinity's default branch.
* **Private inputs.** `tas-nix`, `aim`, `apeiron`, `guardfold`, `kleis`, `modelfold`, `pii-svc`, `relayfold`, `sangdb`,
  `sangsec`, `transcode`, `transport`, `verdict`, `hashtrinity` are private repositories: a builder holds no credential.
  A job with a read-only credential runs, from a trusted clone of each repository (any clone that contains the rev):
  ```sh
  nix/pin-multi.sh tas-nix=<path> hashtrinity=<path> aim=<path> apeiron=<path> guardfold=<path> kleis=<path> \
    modelfold=<path> pii-svc=<path> relayfold=<path> sangdb=<path> sangsec=<path> transcode=<path> transport=<path> verdict=<path>
  ```
  (one `nix flake lock` for all of them, because locking one at a time needs the others fetchable; it refuses an input not
  pinned by a 40-hex rev and a checkout that is not at that rev or not clean; it puts the real URLs back). The tree
  reaches builders through the signed binary cache by narHash. Expected `apeiron` narHash at `255ca30`:
  `sha256-ABYuC2cGsd/4lrogqKsRc2u2RUyJps5toPVj4HfoKRk=`.

## Known limits (tas-nix defects found while doing this)

Written up with diffs where there is one in `nixlib-defects/` (`mf-*`, next to `01`..`07` and `kss-*`).

* Two revisions of one repository (hashtrinity) cannot be expressed in `gitInputs`, and the vendored-path workaround
  needs `depsExtraArgs`, which `mkRustPipeline` does not expose: hence the store-path patch above (mf-01, kss-01/02).
* A store path cannot appear in a `Cargo.toml` (Crane writes it with `builtins.toFile`) (mf-02).
* Defect 03 again: a git dependency whose workspace is not standalone (verdict) (mf-04).
* The name of `src` is part of the dependency derivation's identity (mf-03).
* The shared cargo-deny policy has no licence entry for FSL-1.1-ALv2 and bans wildcard git dependencies (mf-05).
* The SBOM names a path-replaced git dependency by store path (mf-06).

## NOT verified

* A green build of anything from the real tree: nothing compiles at HEAD.
* The 76 binaries without a package (benchmark adapters): not built or run anywhere, even in the diagnostic tree; they
  only appear in the clippy/test/doc compile, which fails earlier.
* `memoryfold-mcp` (does not compile), `memorybench` against a dataset, `landscape_mcp` over a real corpus, the
  `clickhouse` and `observability` features (off by default; `observability` is documented as broken).
* The repository's own `Cargo.lock` was checked with `cargo metadata --locked` only, not built (it holds hashtrinity at
  two revisions).
* Whether the 13 failing library tests pass against the sibling revisions the authors had locally (the path layout).
* Other systems; a second builder; the binary cache path for the private inputs (locked from local clones here).
* The `.#memfold` image under any runtime other than a local Docker daemon with `--network none`.
