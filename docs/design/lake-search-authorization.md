# Lake search authorization: the caller identity on the request, one Cedar decision per search

**Status: DESIGN + FAILING-FIRST TESTS. NO GATES RUN.** Draft PR: the build box read 2,443 MB
free at 14:22Z (3,239 MB at 14:4xZ), under box-run's 6,000 MB floor, so `cargo` could not run in
this lane and nothing here is claimed green. The box seat runs the gates before review.

Base: iotadb `origin/main` = `9daf9860581602f7b7d31ecd239ef65553fe6ab7`, read 2026-12-11. The
policy surfaces were read in webfold-ai/telos at `92dd6c31` (local `main`). Every `file:line`
below was read at those commits; anything not verified is marked **UNKNOWN**.

Orca item 451 (catalog unification, facet 4). The measured defect from the item-373 batch-9
inventory: iotadb runs four half-catalogs and, in the lake's own HTTP face, the three posting
search routes answer any caller that reaches the router. This facet is the one that is a defect
on `main`, not a feature, so it goes first.

## 1. The done-means

> An unauthenticated caller is refused on all three search routes; an authorized one answers; a
> refused one's answer shape matches item 363's receipt.

Four things are load-bearing: **all three routes**, **an identity that is verified, not claimed**,
**one recorded Cedar decision**, and **a refusal that names the source, never the content**. §8
pins one test per thing and one mutation per test.

## 2. What exists today, measured

| layer | surface | file:line | holds | lacks |
|---|---|---|---|---|
| the routes | `search_posting` | `src/http.rs:514` | token membership over the posting corpus | any identity; any decision |
| the routes | `search_prefix_posting` | `src/http.rs:533` | the same index's prefix form | any identity; any decision |
| the routes | `bm25_posting` | `src/http.rs:556` | BM25 ranking, `k`, `or|and` | any identity; any decision |
| the mount | `router(state)` | `src/http.rs:783`, the three `.get(...)` at `:803-805` | path matching, query decoding | a per-route guard; `AppState` has no access field |
| the listener gate | `FaceAuth::check` | `iotadb-server/src/face_auth.rs:223` | a kleis key, its tenant, `iotadb:access` | it returns `()` - the verified identity is dropped at the gate
| the listener gate | `http_gate` | `iotadb-server/src/face_auth.rs:281` | refuses before the handler runs | forwards no identity into the request |
| the refusal | `refusal_response` | `iotadb-server/src/face_auth.rs:259` | 401 `{"error":"unauthorized"}` + `www-authenticate`, 403 missing-scope | no decision receipt |
| the policy engine | `Decision` | telos `telos-policy/src/engine.rs:112` | `allowed`, `layer`, `reason`, `policy_versions`, `receipt_hash` | nothing: the decision id already exists |
| the policy engine | `authorize_tool_call` | telos `telos-policy/src/engine.rs:554` | the Cedar-only tool-call decision | a generic resource name + a table context |
| the tool proposal | `ToolCallProposal` | telos `telos-policy/src/proposal.rs:117-230` | fixed constructors (`shell_command`, `file_read`, …) | `named(...)` / `with_context(...)`: `resource_name` is `&'static str` and there is no table field |

Two facts decide the design:

1. **The gate authenticates; it does not authorize and it does not pass the identity on.**
   `http_gate` (`face_auth.rs:281`) calls `auth.check(key)` and then `inner(req)`; `check`
   (`:223`) reads `KeyMeta` (`auth/kleis/src/lib.rs:98`: `id`, `tenant`, `scopes`, …) and drops it.
   So every route behind the gate runs as "some valid key of this tenant" - and a library
   embedder that mounts `router(state)` directly has no gate at all.
2. **The decision already has an id.** `Decision::receipt_hash` (`engine.rs:126`) is a BLAKE3
   hash over `(allowed, layer, reason, policy_versions)` (`:160`), and `policy_versions` carries
   the Cedar source hash. That is the "Cedar policy id + receipt" the item asks for; nothing new
   is needed for it, and iotadb must not invent a second one.

## 3. Identity: verified, carried on the request, never claimed by it

`src/access.rs` (new in iotadb):

```rust
/// The verified caller. Built ONLY by the listener gate from a checked key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub tenant: String,     // KeyMeta::tenant
    pub principal: String,  // KeyMeta::id (the key's own id, never a request value)
    pub scopes: Vec<String>,// KeyMeta::scopes
}
```

- `face_auth::http_gate` inserts it as a request extension after `check` succeeds
  (`req.extensions_mut().insert(caller)`); `FaceAuth::check` gains a `verify(&self, key) ->
  Result<KeyMeta, Refusal>` sibling and `check` stays the `Result<(), Refusal>` wrapper, so the
  RESP/Postgres `Authenticator::accepts` path (`face_auth.rs:245`) is untouched.
- The routes read `req.extensions().get::<Caller>()` and nothing else for identity. Not a header
  (the gate does not read one for identity either), not a body field, not `?tenant=`.
- The explicit `IOTADB_ALLOW_UNAUTHENTICATED` mode (`face_auth.rs:35`, `AuthMode::Unauthenticated`)
  is already documented as "every face is open": the gate inserts
  `Caller { tenant: "default", principal: "anonymous", scopes: [] }` there, and a configured
  authorizer still decides. That mode's warning line already says what it is.
- The honest limit, stated once: a library embedder can insert any extension it likes. The trust
  boundary is the process that builds the router; this design does not invent a stronger one.

## 4. The decision: one Cedar check, the engine in telos

`src/access.rs` also carries the receipt and the two traits - the same shapes item 363's merged
design (`docs/design/permission-aware-retrieval.md` §5.2) already names, so the memory and lake
paths converge on one vocabulary instead of two:

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchAction { Search, SearchPrefix, Bm25 }
impl SearchAction { pub fn resource_name(self) -> &'static str { /* iotadb.search | iotadb.search_prefix | iotadb.bm25 */ } }

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionReceipt {
    pub principal: String,               // Caller::principal
    pub action: String,                  // SearchAction::resource_name
    pub resource: String,                // the table
    pub allowed: bool,
    pub reason: String,
    pub policy_versions: Vec<(String, String)>, // telos Decision::policy_versions
    pub decision_id: [u8; 32],            // telos Decision::receipt_hash
}

pub trait SearchAuthorizer: Send + Sync {
    fn authorize(&self, caller: &Caller, action: SearchAction, table: &str) -> DecisionReceipt;
}
pub trait DecisionAudit: Send + Sync {
    fn record(&self, receipt: &DecisionReceipt);
}
```

`AppState` (`src/http.rs:151`) gains `pub access: Option<Arc<dyn SearchAuthorizer>>` and `pub
audit: Option<Arc<dyn DecisionAudit>>`. `None` for `access` is not "allow": it is
`503 {"error":"authorization unavailable"}` - a misconfigured server refuses, it never falls open.

**The engine stays in telos.** `iotadb-server/src/search_authz.rs` implements
`SearchAuthorizer` over `telos_policy::PolicyEngine::authorize_tool_call`, exactly as conduit's
`telos_gate.rs` does for MCP tool calls:

```rust
let ctx = AgentContext::no_budget(&caller.tenant);
let proposal = ToolCallProposal::named(action.resource_name())  // telos delta, below
    .with_context("tenant_id", &caller.tenant)
    .with_context("table", table);
let decision = engine.authorize_tool_call(&ctx, &proposal);
DecisionReceipt { /* mapped field for field from decision */ }
```

The telos side of that is one small PR, named here and not written here: `ToolCallProposal`
gains `named(&'static str)` and `with_context(&self, key, value)` (its `resource_name` is already
`&'static str`), and a Cedar rule permits an `iotadb.*` read when
`context.tenant_id == principal.tenant_id` and the resource name is one of the three. iotadb
defines the request and the receipt; it never parses Cedar.

`resource_name` is `&'static str` on purpose: the **table** is caller data and rides `context`,
never the resource type.

## 5. Exactly one decision, before the store

Each handler starts with the same three lines, before `lock_posting`:

```rust
let receipt = match authorize_search(&state, &req, SearchAction::Search, &name).await { Ok(r) => r, Err(refusal) => return refusal };
```

`authorize_search` (in `src/http.rs`, beside the handlers):

1. `Caller` absent -> `401` (never reaches the authorizer, never touches the store);
2. authorizer absent -> `503`;
3. one `authorize` call, `audit.record(&receipt)` once;
4. `!allowed` -> `403` with the receipt; `allowed` -> continue with the existing handler code.

Not per hit (that is N decisions), not after ranking (a denied caller must not make the server
touch the corpus, which is both a read and a timing side channel), and not in the server binary as
well (one place to decide, one place to disagree).

## 6. The refusal shapes (item 363's receipt)

- **401, no verified identity.** `{"error":"unauthorized"}` with `www-authenticate: Bearer` - the
  same body and header `face_auth::refusal_response` already returns (`face_auth.rs:259`).
- **403, Cedar denied.** The source is named, the content is not:

```json
{"error":"forbidden","denied":"docs",
 "decision":{"allowed":false,"reason":"cedar policy denies",
             "action":"iotadb.search","principal":"<key id>",
             "policy_versions":{"cedar":"<hash>"},"decision_id":"<64 hex>"}}
```

  No hit id, score, text or payload appears; `denied` is the table name (the source).
- **503, no authorizer.** `{"error":"authorization unavailable"}`.

## 7. The forged claim cannot widen

The attack: send `x-iotadb-tenant: victim`, `?tenant=victim`, or a body field. The rule, in three
parts: identity is read from the `Caller` extension only; the `Caller` is written only by the gate
from `KeyMeta`; no route, helper or authorizer reads a header, query parameter or body for it.
T2/T3 in the test file pin the first two cases. The mutation: a route that prefers
`req.headers()` over the extension, or the gate inserting headers it read from the request.

## 8. Test plan

| # | test | pins | mutation it fails on | in this PR |
|---|---|---|---|---|
| T1 | `the_three_search_routes_refuse_a_caller_with_no_identity` | no identity, all three routes -> 401 | a route that reads the store before the check | yes (red on main) |
| T2 | `a_forged_identity_header_cannot_widen_the_read` | header claims are not identity -> 401 | reading identity from a header | yes (red on main) |
| T3 | `a_bearer_header_without_the_gate_is_not_an_identity` | an unverified bearer is not identity -> 401 | trusting the header at the route | yes (red on main) |
| T4 | an authorized caller reads hits | `Caller` + an allowing authorizer -> 200 with the corpus's ids | a check that denies everyone | impl PR |
| T5 | a denied caller gets the 363 shape | 403, `decision.policy_versions.cedar` present, `decision_id` 64 hex, no `"id"` hit line | a refusal that leaks a hit or omits the receipt | impl PR |
| T6 | one receipt per request | a counting `DecisionAudit` sees exactly 1 | zero (no audit) or two (per-hit check) | impl PR |

The three tests in `tests/search_authorization.rs` compile on `main` and fail there by
construction (each route answers 200 today). T4-T6 need `Caller`/`SearchAuthorizer`, which do not
exist yet, so they are named here rather than committed un-compilable.

## 9. Integration map

| # | change | file |
|---|---|---|
| 1 | `Caller`, `SearchAction`, `DecisionReceipt`, `SearchAuthorizer`, `DecisionAudit` | `src/access.rs` (new) |
| 2 | `AppState.access` / `.audit`; `authorize_search`; the three handlers | `src/http.rs:151`, `:514`, `:533`, `:556` |
| 3 | `verify` returning `KeyMeta`; the gate inserts `Caller` | `iotadb-server/src/face_auth.rs:223`, `:281` |
| 4 | `CedarSearchAuthorizer` + the audit sink | `iotadb-server/src/search_authz.rs` (new) |
| 5 | wire it at startup (refuse to start if the policy does not load) | `iotadb-server/src/main.rs:266` |
| 6 | the existing search tests install a test gate + an allowing authorizer | `src/http.rs:1057-1188` |
| 7 | telos: `ToolCallProposal::named` / `with_context`, the Cedar rule | telos-policy (second PR, not this one) |

## 10. Not verified

- No code was built or run in this lane: the box disk was under the floor, and the workstation
  runs no cargo (R-C). The test file is a source read, not a measurement.
- `Request::extensions_mut` exists in servelet-core (`message.rs:80`) but the exact `Extensions`
  insert bound was read, not exercised.
- Whether telos's Cedar schema will accept a `Margin::Capability::"iotadb.search"` resource under
  the existing `mcp_tools.cedar` entity types is **UNKNOWN** - the rule may need its own Cedar
  bundle. That is the telos PR's decision, and it is why this design stops at the receipt.
- The listener's kleis scope vocabulary -> `Caller::scopes` is one-to-one today; a richer mapping
  belongs to item 449's identity work, not here.
