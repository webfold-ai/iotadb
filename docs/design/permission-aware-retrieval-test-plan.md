# Test plan: permission-aware retrieval

**Status: PLAN ONLY. No test code in this slice.** Draft PR, gates not run (the build box is held by
a compile). Companion to `permission-aware-retrieval.md`; read that first for the model.

Base: iotadb `origin/main` = `04037c3610581a2eee308e908a18b417f6459649`, read 2026-12-11.

- **Crate:** `iotadb` (the library package; this is not a server-face feature).
- **Integration tests:** `tests/permission_aware_retrieval.rs`, public API only - the pattern is
  `tests/doctree_citation.rs`, whose header states the rule: in-crate unit tests can pass while the
  public surface still misses what an external caller needs, so the flow is tested from outside.
- **Unit tests:** `#[cfg(test)] mod tests` inside `src/memory/access.rs`, for the pure predicate
  (`Access::permits`, the intersection) only.
- **Fixtures:** none. Every seed is a `MemoryRecord` built in the test with `from_text`
  (`src/memory/mod.rs:147`) plus the new `with_access`; data-only fixtures would add files without
  adding a contract.

## Seeds

One store, three records, two identities. `t-a` and `t-b` are tenants; `scope-a` is a namespace of
`t-a`.

| record | text (the searched words) | access | owner identity |
|---|---|---|---|
| 1 | `beacon charging takes 2 hours` | `tenant: t-a`, `scope: scope-a`, `readers: []` | visible to `A` (its scopes contain `scope-a`) |
| 2 | `beacon charging takes 90 minutes` | `tenant: t-a`, `scope: scope-a`, `readers: [Reader { principal: "agent-b" }]` | visible to `B` only |
| 3 | `beacon charging takes 45 minutes` | `tenant: t-b`, `scope: scope-b`, `readers: [Reader { principal: "agent-a" }]` | visible to nobody of `t-a`, even though it names `agent-a` |

Identities: `A = Identity { tenant: "t-a", principal: "agent-a", scopes: ["scope-a"] }`,
`B = Identity { tenant: "t-a", principal: "agent-b", scopes: ["scope-a"] }`.
Every query is `"beacon charging"`, so BM25 retrieves all three before any filter.

## Tests, and the mutation each one pins

Each row states what a consumer sees if it regresses, and the specific mutation that must make the
test fail - a test that survives its mutation proves nothing.

| # | test | file | asserts | fails if (mutation) |
|---|---|---|---|---|
| T1 | `two_identities_over_one_store_get_different_result_sets` | `tests/permission_aware_retrieval.rs` | `A` sees record 1 and not 2; `B` sees record 2 and not 1; both over the same `MemoryStore` | the ACL check is removed from `is_searchable` (`src/memory/mod.rs:1126`): both identities get all three records |
| T2 | `an_empty_reader_list_is_the_namespace_default` | `tests/permission_aware_retrieval.rs` | record 1 (no readers) is visible to `A` and to a second identity in `scope-a`, invisible to an identity of `t-a` whose scopes do not contain `scope-a` | the default branch is `true` instead of `id.scopes.contains(scope)`: a caller outside the namespace sees it |
| T3 | `an_explicit_grant_cannot_widen_past_the_tenant` | `tests/permission_aware_retrieval.rs` | record 3, which grants `agent-a`, is invisible to `A`, and the receipt's `effective_scopes` is empty for it | the tenant check is dropped or `||`-ed with the reader check (`if self.tenant != id.tenant && …`): a cross-tenant grant leaks |
| T4 | `exactly_one_decision_is_recorded_per_query` | `tests/permission_aware_retrieval.rs` | one `retrieve` call records exactly one receipt on a counting `DecisionAudit`; two calls record two; the receipt's `decision_id` is the telos `receipt_hash` for the same inputs | the `authorize` call is moved into the per-hit loop or into each methodology arm: N receipts for one query |
| T5 | `a_denied_query_returns_no_hits_and_names_the_source` | `tests/permission_aware_retrieval.rs` | an authorizer that denies yields `RetrieveResult::Denied { receipt }`, zero hits, and the MCP reply carries `denied: "<source>"` with no text, score or excerpt | the `Denied` arm falls through to the match, or the reply renders the hit text with the denial |
| T6 | `a_forged_scope_claim_cannot_widen_the_result` | `tests/permission_aware_retrieval.rs` | for `A`, the hits with `scope: "scope-b"` (and `tenant`/`principal` keys rejected by name) are a subset of the honest hits and contain neither record 2 nor 3; stripping the payload scope gives exactly the honest set | the effective set becomes `payload_scope.unwrap_or(identity)` or the identity is built from `args`: the forged request returns the victim's record |
| T7 | `a_denied_record_never_takes_a_limit_slot` | `tests/permission_aware_retrieval.rs` | with `limit = 1`, `A` gets record 1 even though record 2 outranks it | the filter runs after truncation (the current `recall` post-filter shape, `memoryfold_mcp.rs:346`): the result is empty |
| T8 | `the_decision_id_is_content_addressed` | `src/memory/access.rs` (unit) | the same `(allowed, layer, reason, policy_versions)` maps to the same `decision_id`; flipping `allowed` changes it | the id is a counter or a timestamp instead of the receipt hash |

T1, T3, T4 and T6 are the item's acceptance receipt (two identities, no widening, one recorded
decision, the forged claim). T2, T5, T7 and T8 pin the four edges most likely to be lost in a later
refactor: the namespace default, the refusal shape, the filter's position, and the id's meaning.

## What the box seat runs before any review

From `CONTRIBUTING.md`, on the build box, for the first code slice (none of it runs in this lane):

```sh
cargo fmt --check
cargo clippy -p iotadb --all-targets
cargo check --workspace --all-targets
cargo test --workspace --lib
cargo test -p iotadb --test permission_aware_retrieval
```

`cargo test --workspace --lib` is the CI gate `CONTRIBUTING.md` names; the last line is the new
integration file. Expected counts cannot be stated before the tests exist and are not invented
here.
