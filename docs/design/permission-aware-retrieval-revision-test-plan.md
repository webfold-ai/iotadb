# Test plan revision: permission-aware retrieval

**Status: PLAN ONLY. No test code in this slice.** Draft PR, gates not run (the build box is held by
a compile). Companion to `permission-aware-retrieval-revision.md`; read that first - it supersedes
the anchors of `permission-aware-retrieval-test-plan.md`, not its intent. The eight original tests
stay; their anchors and two of their assertions are restated here, and two tests are added for what
main changed since.

- iotadb `origin/main` = `166af5da92ab48efeb408b0f86dc0365ad9b4d5c`, read 2026-12-16.
- telos `main` = `5d1a61d383672b468170f61013afe775240c65f4`, read 2026-12-16.

- **Crate:** `iotadb` (the library package).
- **Integration tests:** `tests/permission_aware_retrieval.rs`, public API only (the pattern is
  `tests/doctree_citation.rs`).
- **Unit tests:** `#[cfg(test)] mod tests` in `src/memory/access.rs`, for the pure predicate
  (`Access::permits`, the intersection) only.
- **Fixtures:** none; records are built in the test with `from_text` (`src/memory/mod.rs`) plus
  `with_access`.

## Seeds (unchanged)

One store, three records, two identities. `t-a` and `t-b` are tenants; `scope-a` is a namespace of
`t-a`.

| record | text (the searched words) | access | owner identity |
|---|---|---|---|
| 1 | `beacon charging takes 2 hours` | `tenant: t-a`, `scope: scope-a`, `readers: []` | visible to `A` (its scopes contain `scope-a`) |
| 2 | `beacon charging takes 90 minutes` | `tenant: t-a`, `scope: scope-a`, `readers: [Reader { principal: "agent-b" }]` | visible to `B` only |
| 3 | `beacon charging takes 45 minutes` | `tenant: t-b`, `scope: scope-b`, `readers: [Reader { principal: "agent-a" }]` | visible to nobody of `t-a`, even though it names `agent-a` |

`A = Identity { tenant: "t-a", principal: "agent-a", scopes: ["scope-a"] }`,
`B = Identity { tenant: "t-a", principal: "agent-b", scopes: ["scope-a"] }`; every query is
`"beacon charging"`, so BM25 retrieves all three before any filter.

## Tests, and the mutation each one pins

| # | test | file | asserts | fails if (mutation) |
|---|---|---|---|---|
| T1 | `two_identities_over_one_store_get_different_result_sets` | `tests/permission_aware_retrieval.rs` | `A` sees record 1 and not 2; `B` sees record 2 and not 1; same `MemoryStore` | the ACL check is removed from `is_searchable` (`src/memory/mod.rs:938`) |
| T2 | `an_empty_reader_list_is_the_namespace_default` | same | record 1 is visible to `A` and to a second identity in `scope-a`, invisible to a `t-a` identity without `scope-a` | the default branch becomes `true` instead of `id.scopes.contains(scope)` |
| T3 | `an_explicit_grant_cannot_widen_past_the_tenant` | same | record 3 is invisible to `A`; `effective_scopes` is empty for it | the tenant check is dropped or `||`-ed with the reader check |
| T4 | `exactly_one_decision_is_recorded_per_query` | same | one `retrieve` records exactly one receipt on a counting `DecisionAudit`; two calls record two; `decision_id` equals telos's `receipt_hash` for the same `(allowed, layer, reason, policy_versions)` | `authorize` moves into the per-hit loop or into a methodology arm, or `retrieve` authorizes and `search` authorizes again (two receipts) |
| T5 | `a_denied_query_returns_no_hits_and_names_the_source` | same | a denying authorizer yields `Retrieval { decision.allowed == false, result: RetrieveResult::Hits(vec![]) }`, and the MCP reply carries `denied: "<source>"` with no text, score or excerpt | the deny falls through to the match, or the reply renders hit text with the denial |
| T6 | `a_forged_scope_claim_cannot_widen_the_result` | same | for `A`, hits with `scope: "scope-b"` (and `tenant`/`principal` keys refused by name) are a subset of the honest hits and contain neither record 2 nor 3; dropping the payload scope gives exactly the honest set | the effective set becomes `payload_scope.unwrap_or(identity)` or the identity is built from `args` |
| T7 | `a_denied_record_never_takes_a_limit_slot` | same | with `limit = 1`, `A` gets record 1 though record 2 outranks it | the filter runs after truncation (the `recall` post-filter shape, `src/bin/memoryfold_mcp.rs:375`) |
| T8 | `the_decision_id_is_content_addressed` | `src/memory/access.rs` (unit) | the same inputs map to the same `decision_id`; flipping `allowed` changes it | the id is a counter or a timestamp |
| T9 | `a_denied_record_never_reaches_the_conflict_report` | `tests/permission_aware_retrieval.rs` | two records that disagree (claim metadata, as `tests/conflict_resolution.rs` seeds them), one denied to `A`: `retrieve(Methodology::Qa { head: None }, ...)` returns a `RetrieveResult::Qa` whose `report` citations and sides name only the permitted side, and its unresolved statement names only permitted sources | the ACL is applied after `conflict::assemble_answer` (`src/memory/mod.rs:687`), or assembly fetches a record by an id outside `hits` (`src/memory/conflict.rs:313`, `:367`, `:478`) |
| T10 | `every_result_variant_carries_the_one_receipt` | `tests/permission_aware_retrieval.rs` | for one query per methodology (`Bm25`, `Qa`, `Context`, `Screen`), the returned `Retrieval.decision` is present and identical in count (one per call), while `Retrieval.result` keeps the variant's own payload - including `Qa`'s `report` | the receipt is attached to some variants only, or a second decision is made inside the `Qa` arm's assembly |

T1, T3, T4, T6 and T9 are the item's acceptance receipt; T2, T5, T7, T8 and T10 pin the edges most
likely to be lost in a later refactor: the namespace default, the refusal shape, the filter's
position, the id's meaning, and the receipt's exactly-once placement beside a `RetrieveResult` that
main has already changed once.

## What the box seat runs before any review

```sh
cargo fmt --check
cargo clippy -p iotadb --all-targets
cargo check --workspace --all-targets
cargo test --workspace --lib
cargo test -p iotadb --test permission_aware_retrieval
```

No gate was run in this lane, and no count is claimed. The last line's expected count cannot be
stated before the tests exist and is not invented here.
