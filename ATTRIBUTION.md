# Attribution

What iotaDB is built from: the upstream implementations it follows, the papers it cites, the algorithms it
uses, the in-house modules it carries, and its dependencies. `NOTICE` carries the notices that must be
retained; `THIRD-PARTY-LICENSES.md` lists every locked dependency with its licence.

## Upstream implementations (Apache-2.0)

| what | where | source | licence |
|---|---|---|---|
| The `Domain` trait — the benchmark-environment interface of the RRSI harness search loop (the method set, ported to Rust) | `src/memory/auto/rrsi/domain.rs` | google-research/rrsi, `rrsi/domain.py`, the reference implementation of Xia et al., "Regularized Recursive Self-Improvement of Agent Harnesses", arXiv:2609.24972; https://github.com/google-research/rrsi | Apache-2.0 (the upstream `LICENSE` file is the Apache License 2.0; the upstream repository has no `NOTICE` file; observed 2026-12-08) |

## Upstream implementations (dual-licensed)

| what | where | source | licence |
|---|---|---|---|
| The findings record shape — the upstream findings table's 48 columns (the field names, their nullable state and the triage/workflow/status vocabularies) restated as an ontology object type with provenance; the ingest, store and read face are this repository's own | `src/ontology/findings.rs` | webfold-ai/0security, `packages/engine/src/storage/schema.ts`, branch `webfold/v0.49.0`, commit d0a0de73b5f34143e2b34d89539446bd0c72e4d3; https://github.com/webfold-ai/0security | MIT OR Apache-2.0 (the engine package declares `MIT OR Apache-2.0`; at that revision `packages/engine/LICENSE-MIT` carries "Copyright (c) 2026 0 Labs" and `packages/engine/LICENSE-APACHE` is the Apache License 2.0; the MIT notice is retained in `NOTICE`; observed 2026-12-26) |

How the findings record was done: the schema (column names, types, defaults and vocabularies) was restated as an iotadb ontology object type and record struct; the store, ingest parsing, dedup and provenance materialisation are this repository's own code. The census of the columns and their mapping is `UPSTREAM_COLUMNS` / `FINDING_COLUMN_NOTES` in the module, tested to stay total.

How it was done: the trait's method set was ported to Rust for the in-house search loop in
`src/memory/auto/rrsi/`. The loop's other ten primitives are either new code or reuse in-house crates; the
table in `src/memory/auto/rrsi/mod.rs` says which is which.

## Designs adopted (ideas, no code taken)

| design | where | source | licence of the source |
|---|---|---|---|
| A PageIndex-shaped document tree (hierarchical sections with titles and page ranges; the `tree.json` node shape is read and written) | `src/memory/doctree.rs` | VectifyAI/PageIndex; https://github.com/VectifyAI/PageIndex | MIT. The module doc records the difference: this tree is vectorless and asks no model for the section tree |

## Papers cited

- Xia et al., "Regularized Recursive Self-Improvement of Agent Harnesses", arXiv:2609.24972 — the RRSI loop
  (`src/memory/auto/rrsi/mod.rs`).
- Kusupati et al., "Matryoshka Representation Learning", arXiv:2205.13147 — the nested-dimension embeddings
  (`src/mrl.rs`).

## Algorithms in the public domain or published as reference

- Howard Hinnant's `days_from_civil` / `civil_from_days` date algorithms (`src/s3_loop.rs`; the same code is in the
  in-house `transport` crate, from which this copy was taken).

## In-house modules (same owner, moved between in-house repositories)

| module | file | moved from | evidence |
|---|---|---|---|
| the memory layer: episodic memory, the audit store, the RRSI loop | `src/memory/` | the `memoryfold` repository (absorbed 2026-11-19) and the RRSI ports of the `auto` repository | the manifest comment on the absorbed dependencies (`Cargo.toml`); `src/memory/auto/mod.rs` |
| `IotadbClient` trait and `EmbeddedIotadb` | `src/client.rs` | the archived in-house `syndesi` project | the module doc ("lifted from syndesi's `src/iotadb.rs` (2026-08-05)") |
| room memory, `plane_data_dir`, `json_escape` | `src/memory/room.rs` | `syndesi` | the module and function docs |
| the `ontology_reflect` binary | `src/bin/ontology_reflect.rs` | the in-house `biota` repository | the binary's header |
| the SQL lexer and token plan | `src/lib.rs` | the in-house Lean development (`Iotadb:sqlLex`, `planOfTokens`) | the module doc |
| the civic / open-data ontology | `src/ontology/civic.rs` | the earlier in-house ontology crate | the module doc |
| `DurableRel` | `src/rel_store.rs` | the deleted in-house `RelGraph` | the type's doc |
| the BOM types | `src/bom.rs` | a port of `modelfold::vision::corpus` (in-house, Apache-2.0), not a verbatim copy | the module doc |
| the HTTP, RESP, S3, Meilisearch, CRUD and client wire modules | `src/http.rs`, `src/resp.rs`, `src/s3.rs`, `src/meili.rs`, `src/crud.rs` | the former `iotadb-core` repository (archived) | the workspace manifest header |
| the server | `iotadb-server/` | the monolith's `src/bin/iotadb_server.rs` | `iotadb-server/src/main.rs` |
| the credential plane | `auth/kleis/` | the former kleis repository at commit b915834 | the manifest comment |

## Removed before publication (2026-12-08)

- `bench/crates/iotadb-bench-s3chaos/`, with `bench/proof/` and `bench/tools/iotadb-bench/`: 756 lines lifted
  verbatim from antithesishq/S3-Compatible-Workload, which carries no licence (no `LICENSE` file, no `license`
  field at the cited commit or at its head on 2026-12-08), plus the Lean proofs over that code. Both are in the
  repository's history.
- The OIDC login and admin pages in `auth/kleis/src/oidc_wire.rs` were rewritten: the earlier markup followed
  kanidm's templates (MPL-2.0). The earlier pages are in the repository's history.

## Dependencies

`THIRD-PARTY-LICENSES.md` is generated by `scripts/third-party-licenses.py` from
`cargo deny --workspace --all-features --locked list` on the build box; it lists every third-party package in
the committed `Cargo.lock` with its declared licence. Git dependencies come from the `webfold-ai`
organisation (Apache-2.0, pinned by revision) and, for `iotadb-catalog`, from lakekeeper's public forks
(Apache-2.0, pinned by revision; the reason is in `deny.toml`). The licence policy is `deny.toml`; no copyleft
or non-OSI licence is allowed in it. `bench/` is a separate Cargo workspace with its own lockfile; it pins two
private in-house repositories and is not part of the published build.

## Relicensing history

The repository's only `LICENSE` is the Apache License 2.0 (added 2026-11-11). No source file carries an SPDX
header. `deny.toml` carried an unused `FSL-1.1-ALv2` allowance — for substrate dependencies, never used by a
locked package — from 2026-11-11 until #102 removed it on 2026-11-29.

## Owner confirmation

- The first-party copyright holder is TWN Group Pty Ltd (the owner's answer on Orca item 59, events e1205, e1208
  and e1218: "copyright is TWN Group Pty Ltd", except for upstream code that was lifted, which keeps its real
  holders, licences and attribution). `NOTICE` and `LICENSE` carry that line.
