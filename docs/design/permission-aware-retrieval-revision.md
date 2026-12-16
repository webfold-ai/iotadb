# Permission-aware retrieval, revision at main: re-anchored seams, four corrections, and the receipt shape

**Status: DESIGN REVISION. NO CODE IN THIS SLICE.** Draft PR, gates not run (the build box is held
by a compile); the box seat runs them before review. Nothing here is compiled or executed by this PR.

Supersedes the line anchors (not the reasoning) of `permission-aware-retrieval.md`, which was merged
as iotadb#20 on 2026-12-10T23:48:13Z with **zero reviews** (verified: `gh pr view 20` shows
`reviews: []`, `comments: []`). This page is that PR's review, done post-merge in the house pattern
for a merged-unreviewed change, and it re-reads every seam at today's main.

- iotadb `origin/main` = `166af5da92ab48efeb408b0f86dc0365ad9b4d5c`, read 2026-12-16.
- telos `main` = `5d1a61d383672b468170f61013afe775240c65f4`, read 2026-12-16 (the original design read
  `92dd6c31`; the policy tree moved, notably item 449's agent-as-employee principal).
- Every `file:line` below was read at those two commits. Anything not verified is marked **UNKNOWN**
  and is not claimed. The symbols are named beside the lines because lines drift.

Orca item 363, done-means:

> Two identities over one store get different result sets; a forged client scope claim cannot widen
> the result (the scope is read from the Cedar identity, never from the request); each query records
> its Cedar decision (allow/deny + policy id), and a refusal names the source, never the content.

## 1. Re-anchoring: the same symbols, at today's main

The merged design was anchored at `04037c36`. Main has moved by 49 merged PRs since, including two
that touch this exact layer: Orca item 362 slice 2 (`47bfbe5`, iotadb#32, the conflict-aware answer
inside `retrieve`) and Orca item 151 increment 1 (`1bd588d`, iotadb#44, six application dependencies
and the duplicated mechanisms dropped). Old line -> today's line, symbol-verified:

| surface | 04037c36 | 166af5d | note |
|---|---|---|---|
| `MemoryRecord` | `src/memory/mod.rs:116` | `:101` | `metadata` `:133` -> `:118`; `with_metadata` `:208` -> `:193` |
| `Hit` | `:269` | `:254` | `metadata` at `:260` |
| `MemoryStore` | - | `:481` | |
| `RetrieveResult` | `:611` | `:567` | **shape changed**, see C3 |
| `MemoryStore::retrieve` | `:707` | `:646` | signature unchanged: `(methodology, query, limit)` |
| `candidates` | `:1099` | `:911` | |
| `is_searchable` | `:1126` | `:938` | |
| `search` | `:1134` | `:946` | |
| `search_over` | `:1149` | `:961` | `is_searchable` filter at `:975` |
| `context_windows` | - | `:1016` | uses `is_searchable` at `:1024`, `:1035`, `:1044` |
| `record` | `:1248` | `:1060` | |
| `retract` | `:1040` | `:852` | |
| `landscape` caller | `src/memory/landscape.rs:233` | `:227` | the only in-tree `retrieve` caller; match `:229-232` |
| MCP `Server` | `src/bin/memoryfold_mcp.rs:97` | `:96` | |
| MCP `meta` map | `:102` | `:101` | `record id -> (scope, source, retracted)` |
| MCP `recall` | `:328` | `:359` | |
| MCP `scope = args.get` | `:339` | `:370` | |
| MCP post-filter | `:346` | `:375` | after `limit * 4` |
| MCP `doc_search` | `:420` | `:458` | |
| MCP `session_search` | `:471` | `:514` | |
| MCP `refuse_claim_keys` | `:627` | `:677` | |
| MCP `memory_recall` schema | `:958` | `:1140` | |
| `JournalEvent` | `src/bin/memoryfold_mcp.rs:175` | `src/memory/journal.rs:69` | it lives in the library now; `Record` fields `:70-84` |

telos at `5d1a61d3`:

| surface | line | note |
|---|---|---|
| `Decision` | `telos-policy/src/engine.rs:125` | `allowed` `:126`, `layer` `:127`, `reason` `:128`, `policy_versions` `:133`, `receipt_hash` `:139` |
| `compute_hash` | `:173` | BLAKE3 over `(allowed, layer, reason, policy_versions)` |
| `authorize_tool_call` | `:567` | |
| `eval_cedar_tool_call` | `:583` | principal `Margin::Agent::"agent-{tenant_id}"` `:589-592`; resource `Margin::Capability` with `name = tool.resource_name` `:599-603`; action `Action::"invoke"` `:610-614` |
| `AgentContext` / `ToolCallProposal` | `telos-policy/src/proposal.rs:7` / `:95` | `no_budget` `:29` |
| conduit gate | `conduit/src/telos_gate.rs:44` | `purpose` `:70`, `proposal_for` `:256`, `"mcp.tool.{tool_name}"` `:262` |
| `mcp_tools.cedar` | `telos-policy/policies/cedar/mcp_tools.cedar:25` | tenant check `:36`, cross-tenant forbid `:109-110`, empty-tenant forbid `:115-116`, payload cap `:138-139` |

## 2. Four corrections to the merged design

### C1. The decision to reuse is `authorize_tool_call`, and it does not evaluate `mcp_tools.cedar`

The merged design's table maps the retrieval receipt to `Mcp::Agent` / `Mcp::Tool` /
`Action::"invoke"` "from `mcp_tools.cedar:17`" and says it reuses the tool-call decision. Both
halves cannot be true at once, measured:

- `authorize_tool_call` (`engine.rs:567`) calls `eval_cedar_tool_call` (`:583`), which builds
  `Margin::Agent` (`:592`), `Margin::Capability` (`:601`) and `Action::"invoke"` (`:610`) - **not**
  `Mcp::Agent` / `Mcp::Tool`.
- The Cedar source it evaluates is `self.cedar_src` (`:569`), whatever `from_sources` was given
  (`:275`). The only in-repo default is `DEFAULT_PERMIT_CEDAR` = `default-permit.cedar` (`:86`).
- No Rust or TOML file in the telos tree references `mcp_tools.cedar` (grep over `*.rs`/`*.toml`:
  zero hits). It is a policy artefact with no code path in this tree.

So the retrieval decision reuses `authorize_tool_call` with the **Margin** triple and the bundle the
gate's engine is actually constructed with; the resource name is `mcp.tool.{tool}` as conduit's
`proposal_for` (`telos_gate.rs:262`) already writes it. `mcp_tools.cedar` is cited only as the
policy-authoring model for tenant rules, never as the bundle the receipt comes from. The merged
design's "UNKNOWN" note about `Margin::Agent` vs `Mcp::Agent` is resolved this way, and the
retrieval Cedar rule must be added to the bundle the engine loads (named in the code slice by its
constructor, not guessed here).

### C2. The HTTP face's identity is a tenant and one scope, not a scope set

The merged design says the HTTP identity comes "from the verified kleis key's tenant
(`IOTADB_AUTH_TENANT`) and its scopes". Measured in `iotadb-server/src/face_auth.rs`:

- `FaceAuth::check` (`:223`) accepts a key of the configured tenant (`:237`) that carries
  `ACCESS_SCOPE` (`:240`) - one scope, `iotadb:access` (`:21`).
- The key's other scopes are in the kleis metadata the check reads but discards: `check` returns
  `Result<(), Refusal>`, not the metadata.

Therefore, at the HTTP face today, `Identity.scopes` can only be `["iotadb:access"]` (every
authenticated key is the same), and the memory ACL would see one namespace per tenant until
`FaceAuth` returns the key's scope set. The concrete change this design requires is
`FaceAuth::identify(&self, key) -> Result<Identity, Refusal>` (tenant + the key's scopes +
a principal derived from the key id), with `check` kept as `identify(...).map(|_| ())` so no
listener changes behaviour. That is a face change, not a policy change, and it is the first code
step of the second slice. Until it lands, the HTTP face's ACL is tenant-only and this page says so
rather than claiming per-user scopes.

The stdio face is unchanged: no authentication, the launch environment is the identity, and the
supervisor is the trust boundary (the merged design's honest limit stands).

### C3. `RetrieveResult` changed, so the receipt is a wrapper, not a new variant

The merged design adds `RetrieveResult::Denied { receipt }` and "a receipt on every variant". At
main `RetrieveResult` (`mod.rs:567`) already changed: `Qa` now carries
`report: conflict::AnswerReport` (`:687-692`) besides `hits` and `answer`. Two in-tree matches are
exhaustive over its four variants with no wildcard - `landscape.rs:229-232` and
`tests/conflict_resolution.rs:223` - so a fifth variant breaks both, and adding a receipt field to
every variant breaks them again.

Revision: keep `RetrieveResult` as it is and put the one decision beside the one result:

```rust
// src/memory/access.rs (proposed)
pub struct Retrieval {
    /// Exactly one decision, made once for this query.
    pub decision: DecisionReceipt,
    /// The existing result type, unchanged. On a deny this is `RetrieveResult::Hits(Vec::new())`.
    pub result: RetrieveResult,
}

pub fn retrieve(&self, ctx: &QueryContext<'_>, methodology: Methodology, query: &str, limit: usize) -> Retrieval
```

A deny is fail-closed by construction: no hits, and the receipt says `allowed: false` with the
reason. A caller that ignores the receipt sees an empty list, never content. This preserves every
existing match on `RetrieveResult` and still satisfies "one decision recorded per query" - the
receipt is returned and handed to the audit sink.

### C4. `codegraph_index` is gone at main

The merged design's parenthetical about a second `retrieve` caller is stale: item 151 increment 1
(`1bd588d`, #44) removed `src/memory/codegraph_index.rs` from the module tree. At main,
`landscape.rs:227` is the only in-tree caller of `retrieve` (verified with `git grep` over `src`),
and the MCP tools still call `search` directly (`memoryfold_mcp.rs:363`) rather than `retrieve`.

## 3. Composition with the conflict-aware answer (new at main)

`RetrieveResult::Qa` (`mod.rs:687`) now calls `conflict::assemble_answer(self, &hits, query,
&ConflictPolicy::default())` before building the reply. The report can only name records that are
in `hits` or fetched by their ids from the store: `conflict.rs` calls `store.record(hit.id)` at
`:313`, `:367` and `:478`, and `assemble_conflicts` is `:337`.

That gives the ACL one rule to state and one test to pin:

- **The ACL runs before assembly, and nothing re-checks it afterwards.** Because `search_over`
  filters with `is_searchable` (`mod.rs:975`), `hits` is already permitted-only, so the
  `AnswerReport`'s citations, sides and unresolved statements cannot name a denied record. The
  same holds for context expansion (`context_windows`, `:1016`, filters anchors and neighbours at
  `:1024`, `:1035`, `:1044`).
- The forbidden shortcut is any path that fetches a record by an id that did not come from
  `hits`. `conflict.rs` does not today; a future one must take the same `ctx` and call
  `is_searchable`-equivalent. The test in the revised plan (T9) fails the moment a denied record
  appears in a report's citations.

## 4. What the revision keeps, unchanged

The merged design's five decisions stand as written; only their anchors and the four points above
change.

1. **Identity rides the query.** `retrieve`, `search`, `search_over` and `is_searchable` gain
   `ctx: &QueryContext<'_>` as the leading parameter; there is no identity-free overload (an
   optional identity with a permissive default is the bypass the merged design refused).
   `QueryContext { identity: Identity, authorizer: &dyn RetrievalAuthorizer, audit: &dyn
   DecisionAudit }`; `Identity { tenant, principal, scopes }`.
2. **The ACL is a typed field on the record, never `metadata`.** `MemoryRecord` (`mod.rs:101`)
   gains `access: Access`; `Access { tenant, scope, readers }`; `permits` checks the tenant
   unconditionally, then the namespace default (`identity.scopes` contains `scope`) when
   `readers` is empty, else the readers, which can only narrow. It joins `is_searchable`
   (`mod.rs:938`), the single predicate already shared by ranking and context expansion.
3. **Persistence.** `JournalEvent::Record` (`journal.rs:69`, fields `:70-84`) gains
   `access: Access`; old lines replay as `Access { tenant: <launch tenant>, scope: <recorded
   scope>, readers: vec![] }`, so existing data keeps its namespace semantics and gains a
   boundary without a migration pass.
4. **Ingest stamps from the identity, not the request.** The requested `scope` is stored only if
   it is in `identity.scopes`; readers are validated inside the tenant and a cross-tenant reader
   is refused with a reason.
5. **The payload is a filter, never a claim.** `tenant`, `principal`, `access` and `readers` are
   not arguments (the `refuse_claim_keys` pattern at `memoryfold_mcp.rs:677` is the model);
   the payload `scope` (`:370`) becomes `identity.scopes ∩ {payload scope}`.

## 5. One decision per query, exactly

- Public entry points authorize once: `retrieve` and `search` (the two query doors). `retrieve`
  calls `search` internally, so the authorization happens in the outer function and the inner
  calls go through private `search_authorized` / `search_over_authorized` variants. Without that
  split, one `retrieve` would record two decisions; with it, exactly one per public query.
- Not per hit, not per methodology arm (an arm would otherwise be skippable by picking a
  methodology), and not in the MCP front as a second decision.
- `DecisionReceipt { principal, action, resource, allowed, reason, policy_versions, decision_id,
  effective_scopes }`; `decision_id` is telos `Decision::receipt_hash` (`engine.rs:139`), already
  content-addressed, so no new id scheme is introduced.
- `DecisionAudit::record` is called once per query in the same place as the decision. The MCP
  reply renders it once: `"decision": {"allowed", "reason", "policy_versions", "decision_id"}`;
  on deny, `"denied": "<source>"` and no text, score or excerpt.

## 6. The forged claim (unchanged, re-anchored)

The attack is a request body carrying `{"scope": "victim", "tenant": "victim", "principal":
"victim"}`; today `scope` is read straight from `args` (`memoryfold_mcp.rs:370`). It cannot widen
because (1) the identity keys are not in the schema and are refused by name, (2) the payload scope
is intersected with the identity's scopes, and (3) `Access::permits` reads only `Identity` - there
is no code path from `args` to it. T6 pins it, with the mutation "replace the intersection with
`payload.unwrap_or(identity)`" (or "build the identity from `args`").

## 7. What remains

1. The first code slice (this design, implemented): `src/memory/access.rs`, the `ctx` parameter
   through the four functions, `Access` on the record and journal, the `Retrieval` wrapper, and
   the integration tests.
2. `FaceAuth::identify` (C2) and the kleis scope vocabulary shared with the stdio launch context.
3. The Cedar retrieval rule in the bundle the gate actually loads (C1), with its policy tests.
4. Groups and roles, a durable decision ledger, and the `session_search` transcript ACL - the
   merged design's own second-slice list, unchanged.

## 8. Not verified

- No code was built or run in this lane (the build box is held by a compile); every statement is a
  source read, not a measurement.
- Which `cedar_src` the deployed conduit gate constructs its engine with: **UNKNOWN** here; the
  code slice names the constructor and the receipt's `policy_versions` carries the bundle hash.
- Whether the pre-existing merged plan's tests still compile against the `Qa { report }` change:
  `tests/conflict_resolution.rs:223` matches a variant, so it compiles today; the new tests are
  written against the revised shape.
