# Permission-aware retrieval: identity on the query, an ACL filter, one Cedar decision per query

**Status: DESIGN FOR APPROVAL. NO CODE IN THIS SLICE.** Draft PR, gates not run (the build box is
held by a compile); the box seat runs them before review. Nothing here is compiled or executed by
this PR.

Base: iotadb `origin/main` = `04037c3610581a2eee308e908a18b417f6459649`, read 2026-12-11. The policy
surfaces were read in webfold-ai/telos at `92dd6c31` (local `main`), and conduit's gate from the
same tree (`conduit/src/telos_gate.rs` is tracked in it). Every `file:line` below was read at those
commits; anything not verified is marked **UNKNOWN** and is not claimed.

Orca item 363. From the item-360 comparison (`gap-2-permission-aware-retrieval.md`): Unblocked
filters retrieval by each source's permissions and keeps the source system the authority; we have a
Cedar gate at the *tool call* but retrieval carries no identity at all, and the memory `scope` is
documented as "a namespace, NOT an access boundary".

## 0. Collision check (done before writing)

`gh pr list -R webfold-ai/iotadb --state open` returned **one** open PR: #19, the draft design from
Orca item 362 (`item-362/conflict-resolution-design`). No document in `docs/design/` covers access
control (`faces-on-chunks.md`, `group-commit-fsync-bound.md`, `snapshot-durability.md`,
`conflict-resolution.md`, `conflict-resolution-test-plan.md` are the five there are). This design
extends the layer 362 measured (`src/memory/mod.rs:707`); the 362 pages are left untouched.

## 1. The done-means

> Two identities over one store get different result sets; a forged client scope claim cannot widen
> the result (the scope is read from the Cedar identity, never from the request); each query records
> its Cedar decision (allow/deny + policy id), and a refusal names the source, never the content.

Six things are load-bearing: **two identities**, **one store**, **different sets**, **scope from the
identity**, **one recorded decision**, **refusal names the source**. The test plan pins one test per
thing and one mutation per test.

## 2. What already exists, bottom-up

Read at the shas above. The "lacks" column is what item 363 adds.

| layer | surface | file:line | holds | lacks |
|---|---|---|---|---|
| memory store | the retrieval assembler | `src/memory/mod.rs:707` `MemoryStore::retrieve(&self, methodology, query, limit)` | every methodology arm (BM25/Fused/Pyramid/Qa/Context/…) over one store | any caller identity; every arm is a silent allow |
| memory store | records and hits | `src/memory/mod.rs:116` `MemoryRecord` (`id`, `session`, `turn`, `text`, `source_id`, `metadata`); `:133` metadata is "small caller-owned source metadata … it rides every hit"; `:269` `Hit` (carries `source_id`, `metadata`); `:208` `with_metadata` | the per-record source data a filter needs | a typed, non-caller-owned access field |
| memory store | the per-record predicate | `src/memory/mod.rs:1126` `is_searchable`; `:1149` `search_over`; `:1099` `candidates`; `:1134` `search` | one home that already excludes superseded/retracted records before ranking | it does not ask who is reading |
| MCP front | the retrieval tools | `src/bin/memoryfold_mcp.rs:328` `recall`; `:339` `scope = args.get("scope")`; `:346` post-filter by scope after `limit * 4`; `:420` `doc_search`; `:471` `session_search`; `:958`/`:977`/`:988` the tool schemas | the tools, the schemas, the store | any identity; `scope` is client-supplied and only labels |
| MCP front | the store handle | `src/bin/memoryfold_mcp.rs:97` `Server { store, meta, journal, … }`; `:102` `meta: HashMap<usize, (String, Option<String>, bool)>` (scope, source, retracted) | scope is kept beside the record | access is in a process-local map, not on the durable record |
| MCP front | the journal | `src/bin/memoryfold_mcp.rs:175` `JournalEvent::Record { id, decision, text, scope, source, session, metadata }`; `:201` the replay mirrors into `meta` | scope and source are durable and replayable | access; a new field replays as its default |
| telos policy | the tool-call policy | telos `telos-policy/policies/cedar/mcp_tools.cedar:25` read-only permit; `:36` `context.tenant_id == principal.tenant_id`; `:109` cross-tenant forbid; `:115` empty-tenant forbid; `:138` payload cap | tenant-aware MCP rules, hard forbids | a retrieval action, a scope attribute, an ACL concept |
| telos policy | the decision | telos `telos-policy/src/engine.rs:112` `Decision { allowed, layer, reason, policy_versions, receipt_hash }`; `:126` the 32-byte BLAKE3 `receipt_hash`; `:160` `compute_hash`; `:554` `authorize_tool_call`; `:579` principal `Margin::Agent::"agent-{tenant}"`; `:588` resource `Margin::Capability`; `:598` `Action::"invoke"` | a content-addressed decision id that is already the receipt | nothing: the retrieval decision reuses it |
| telos policy | the proposal | telos `telos-policy/src/proposal.rs:7` `AgentContext { tenant_id, … }`; `:29` `no_budget`; `:95` `ToolCallProposal` | the principal and the tool-call shape | the scope set of the caller |
| conduit | the tool gate | `conduit/src/telos_gate.rs:44` `ToolGateConfig`; `:70` purpose `conduit.mcp.tools_call`; `:79` `ToolGateDecision`; `:114` `map_decision`; `:179` `evaluate`; `:215` `evaluate_tool`; `:237` `decide`; `:256` `proposal_for` (`mcp.tool.{tool_name}`) | the one gate at the tool call | it stops at the call; the retrieval underneath is unguarded |
| telos hook | the memory tools | telos `telos-hook/src/memory_tools.rs:15` "**Scope is a namespace, NOT an access boundary.** The memory key reaches every scope of the instance"; `:77` recall's `scope` is "a post-filter, not an access boundary" | the models, the honest warning | enforcement |

Two facts from this table decide the design:

1. **The scope is not even on the record.** It lives in the server's process-local `meta` map
   (`memoryfold_mcp.rs:102`) and in the journal event (`:175`), not on `MemoryRecord`
   (`src/memory/mod.rs:116`). A boundary cannot be a field of one process's memory.
2. **The decision already has an id.** `Decision::receipt_hash` (`engine.rs:126`) is a BLAKE3 hash
   over `(allowed, layer, reason, policy_versions)` (`:160-171`): content-addressed, reproducible,
   and exactly the "policy id" the done-means asks to record. Nothing new is needed for it.

## 3. Where identity comes from (a)

### 3.1 Who calls retrieval today

- `MemoryStore::retrieve` has two in-tree callers: `src/memory/landscape.rs:233` (the landscape
  service's BM25 pool) and the code index (`iotadb-codeindex`; its `memory::codegraph_index` predecessor was removed in item 151). Neither carries a
  user: both are library-internal.
- The MCP tools do not call `retrieve` at all: `recall` calls `self.store.search` directly
  (`memoryfold_mcp.rs:342`), and `doc_search`/`session_search` walk their own trees
  (`:420`, `:471`).
- The process boundary is the only authenticated boundary today. The stdio front
  (`memoryfold_mcp`) is launched by its client; the HTTP server (`iotadb-server`) requires a kleis
  key with scope `iotadb:access` plus `IOTADB_AUTH_TENANT` (iotadb `AGENTS.md`, "The server",
  checked 2026-11-22).

### 3.2 The parameter the query gains

`retrieve` and `search` gain one leading parameter, `ctx: &QueryContext`:

```rust
// src/memory/access.rs (proposed; no code in this slice)
pub struct QueryContext<'a> {
    /// Who is asking. Built at the transport/process boundary, never from a request body.
    pub identity: Identity,
    /// Where the one decision per query is recorded.
    pub audit: &'a dyn DecisionAudit,
}

pub struct Identity {
    pub tenant: String,       // kleis tenant on the HTTP face; launch tenant on stdio
    pub principal: String,    // agent/session id
    pub scopes: Vec<String>,  // the namespaces this identity may see at all
}
```

```rust
pub fn retrieve(&self, ctx: &QueryContext<'_>, methodology: Methodology, query: &str, limit: usize) -> RetrieveResult
pub fn search(&self, ctx: &QueryContext<'_>, query: &str, day: usize, limit: usize, fusion: &FusionModel) -> Vec<Hit>
```

`retrieve` forwards `ctx` to every arm; `search_over` and `is_searchable` take it too (§4). This is
a breaking signature change, and that is deliberate: an optional identity with a permissive default
would be a bypass (`retrieve_unauthorized`) that a later caller will use. There are four in-tree
call sites to update (`memoryfold_mcp.rs:342`, `landscape.rs:233`, and
tests), and the compiler names every one.

### 3.3 How the front builds it

- stdio (`memoryfold_mcp`): at startup, from the launch context the supervisor set
  (`IOTADB_MEMORY_TENANT`, `IOTADB_MEMORY_PRINCIPAL`, `IOTADB_MEMORY_SCOPES`), parsed once into
  `Server`. The JSON request never reaches these fields.
- HTTP (`iotadb-server`): from the verified kleis key's tenant (`IOTADB_AUTH_TENANT`) and its
  scopes.
- The tool schemas (`memoryfold_mcp.rs:958`, `:977`, `:988`) gain **no** identity field. A request
  that carries `tenant`, `principal` or `access` is refused by name, the same way
  `refuse_claim_keys` (`:627`) refuses `claim.*` metadata today.

The honest limit, stated once: on stdio the launching process can lie about its own environment.
The trust boundary is the supervisor that launches it, and this design does not invent a stronger
one. The HTTP face already has a key.

## 4. The ACL filter: scope becomes a boundary (b)

### 4.1 The model

`MemoryRecord` gains a typed field, persisted in the journal event and replayed:

```rust
pub struct Access {
    /// The tenant that owns the record. Checked first and unconditionally.
    pub tenant: String,
    /// The namespace the record belongs to: the DEFAULT scope.
    pub scope: String,
    /// Explicit readers. Empty = the namespace default. Can only NARROW.
    pub readers: Vec<Reader>,
}

pub struct Reader {
    pub principal: String,
    pub scopes: Vec<String>,
}

impl Access {
    pub fn permits(&self, id: &Identity) -> bool {
        if self.tenant != id.tenant {
            return false;                       // never crossed, by any grant
        }
        if self.readers.is_empty() {
            return id.scopes.iter().any(|s| s == &self.scope);   // namespace default
        }
        self.readers.iter().any(|r| {
            id.principal == r.principal || id.scopes.iter().any(|s| r.scopes.contains(s))
        })
    }
}
```

Why a typed field and not `MemoryRecord::metadata` (`src/memory/mod.rs:133`): metadata is
*caller-owned* and *rides every hit*. An authorization decision read from a string a caller can
write is the same category error as the namespace-as-boundary it replaces. Metadata stays
provenance; `Access` is the boundary.

### 4.2 Where it is applied

`is_searchable` (`src/memory/mod.rs:1126`) is already the one per-record predicate, already called
by `search_over` (`:1149`) before scoring and truncation, and already excludes superseded and
retracted records. The ACL joins it:

```rust
fn is_searchable(&self, id: usize, ctx: &QueryContext<'_>) -> bool {
    !self.retracted.contains(id)
        && !self.superseded.contains(id)
        && self.records[id].access.permits(&ctx.identity)   // new
}
```

Consequences that matter:

- **Before ranking, not after.** The current `recall` post-filters after `limit * 4`
  (`memoryfold_mcp.rs:346`), so an invisible record still occupies a slot and can starve the
  visible ones. The predicate runs in `candidates`/`search_over`, so a denied record contributes
  nothing to the ranking.
- **One home.** No second ACL check in the MCP front, in `doc_search`'s tree walk, or in the Cedar
  adapter. The gap doc's rule is one home per capability.

### 4.3 Ingest

`memory_record` (`memoryfold_mcp.rs:236`) stamps `Access` from the request `QueryContext`, not from
`args`:

- `tenant` = the identity's tenant;
- `scope` = the requested `scope` if (and only if) it is in `identity.scopes`, else `global` - and
  the reply says which scope was stored;
- `readers` = empty by default; an explicit `readers` argument may only narrow (each reader is
  validated inside the tenant) and a reader outside the tenant is refused with the reason, not
  silently dropped.

Old journal lines replay with `Access { tenant: <launch tenant>, scope: <the recorded scope>,
readers: vec![] }`, so existing data keeps its namespace semantics and becomes a boundary at the
same time. No migration pass, no rewrite.

## 5. One Cedar decision per query (c)

### 5.1 The existing decision shapes, and which one is reused

- `mcp_tools.cedar` (`telos-policy/policies/cedar/mcp_tools.cedar`): principal `Mcp::Agent`,
  action `Action::"invoke"`, resource `Mcp::Tool`, context `{tenant_id, raw_payload_bytes,
  max_depth, may_act_granted, contains_pii, redacted}`. The hard forbids (`:109`, `:115`, `:138`)
  are principal/context rules, not per-record rules.
- `telos_gate.rs`: the same triple with `resource.name = "mcp.tool.{tool_name}"` (`:262`) and an
  `AgentContext::no_budget(tenant)` (`:226`).
- `Decision` (`engine.rs:112`): `allowed`, `layer`, `reason`, `policy_versions`, `receipt_hash`
  (the decision id).

Retrieval **reuses the tool-call decision**, not a new one: it is the same principal, the same
action, and a resource that is one of the retrieval tools the MCP front already exposes.

| field the done-means asks for | value in the retrieval receipt |
|---|---|
| entity (principal) | `Mcp::Agent::"agent-{tenant_id}"` (the shape at `mcp_tools.cedar:17`) |
| action | `Action::"invoke"` (reused; no new action in slice 1) |
| resource | `Mcp::Tool::"memoryfold.memory_recall"` (the tool at `memoryfold_mcp.rs:958`; `doc_search`/`session_search` likewise) |
| decision | `Decision::allowed` + `layer` + `reason` |
| decision id | `Decision::receipt_hash` (`engine.rs:126`), unchanged |
| context | `tenant_id` (identity), `scope` (identity's scopes, new), `raw_payload_bytes` |

The policy stays in telos: one new Cedar rule (proposed, not written in this slice) permits a
retrieval only when `context.tenant_id == principal.tenant_id` (the existing forbid at `:109`
already covers the negative) and every requested scope is in the principal's authenticated
scopes. iotadb carries the *request* and the *receipt*, never the rule.

### 5.2 The seam, because iotadb must not depend on telos-policy

```rust
// src/memory/access.rs (proposed)
pub struct DecisionReceipt {
    pub principal: String,        // entity
    pub action: String,           // action
    pub resource: String,         // resource
    pub allowed: bool,            // decision
    pub reason: String,
    pub policy_versions: Vec<(String, String)>,
    pub decision_id: [u8; 32],     // = telos Decision::receipt_hash
    pub effective_scopes: Vec<String>, // identity ∩ payload, recorded for audit
}

pub trait RetrievalAuthorizer {
    fn authorize(&self, identity: &Identity, resource: &str, payload_scope: Option<&str>) -> DecisionReceipt;
}

pub trait DecisionAudit {
    fn record(&self, receipt: &DecisionReceipt);
}
```

telos-policy (or conduit, next to `telos_gate.rs`) implements `RetrievalAuthorizer` by calling
`PolicyEngine::authorize_tool_call` and mapping its `Decision` into the receipt field for field.
iotadb defines the shape and the two traits; the engine stays in telos.

### 5.3 Exactly one, and where

The call is made **once, at the top of `retrieve`** (and `search`), before any methodology arm:

```rust
pub fn retrieve(&self, ctx: &QueryContext<'_>, methodology: Methodology, query: &str, limit: usize) -> RetrieveResult {
    let receipt = ctx.authorize("memoryfold.memory_recall", /* payload scope */);
    ctx.audit.record(&receipt);                       // exactly once
    if !receipt.allowed {
        return RetrieveResult::Denied { receipt };   // zero hits
    }
    // … the existing match, with ctx …
}
```

- Not in the per-hit loop (that is N decisions), not per arm (that is a way to skip the gate by
  choosing a methodology), not in the MCP front as well (that is two decisions per query and two
  places to disagree).
- `RetrieveResult` (`src/memory/mod.rs:611`) gains a `Denied { receipt }` variant and every other
  variant carries the receipt. Both in-tree matches on it use `..` (`codegraph_index.rs:114` was removed in item 151;
  `landscape.rs:236`), so the addition is source-compatible there.
- The MCP reply renders the receipt once: `"decision": {"allowed": …, "reason": …, "policy_versions": …, "decision_id": "<hex>"}`. On deny, `"denied": "<source>"` and no hit text, score or
  excerpt: the refusal names the source, never the content.

## 6. The forged claim cannot widen (d)

The attack: a client sends `{"query": …, "scope": "victim", "tenant": "victim", "principal": "victim"}`
in the tool arguments. Today `scope` is read straight from `args` (`memoryfold_mcp.rs:339`).

The rule, in three parts:

1. `tenant`, `principal`, `access` and `readers` are **not** arguments. The schema has no such
   property and the handler refuses them by name (the `refuse_claim_keys` pattern, `:627`).
2. `scope` in the payload is a **filter, not a claim**: the effective set is
   `identity.scopes ∩ {payload scope}` (intersection). It can only remove records.
3. The ACL predicate (`Access::permits`) reads only `Identity`. There is no code path from `args` to
   `Access::permits`.

Measured by T6 in the test plan: the forged request's hits are a subset of the honest request's, and
with `scope = victim` the victim's record is absent (it was already excluded by the ACL). The
mutation is to replace the intersection with `payload.unwrap_or(identity)` or to build the identity
from `args`: the victim's document then appears and the test fails.

## 7. Query-path integration, in full

| # | change | file |
|---|---|---|
| 1 | `QueryContext`, `Identity`, `Access`, `Reader`, `DecisionReceipt`, `RetrievalAuthorizer`, `DecisionAudit` | `src/memory/access.rs` (new) |
| 2 | `MemoryRecord.access` + `Access::permits`; `Hit` carries nothing new (the filter runs before) | `src/memory/mod.rs:116`, `:269` |
| 3 | `retrieve`, `search`, `search_over`, `is_searchable` take `ctx` | `src/memory/mod.rs:707`, `:1134`, `:1149`, `:1126` |
| 4 | `RetrieveResult` carries the receipt / `Denied` | `src/memory/mod.rs:611` |
| 5 | callers updated | `memoryfold_mcp.rs:342` (and the three retrieval handlers), `landscape.rs:233` |
| 6 | `Server` holds one `Identity` and one `RetrievalAuthorizer`/`DecisionAudit`, built at startup | `memoryfold_mcp.rs:97` |
| 7 | `JournalEvent::Record` gains `access`; replay defaults old lines | `memoryfold_mcp.rs:175`, `:201` |
| 8 | the schema refuses identity keys; the reply renders the receipt once | `memoryfold_mcp.rs:945`, `:1063` |
| 9 | the one Cedar rule (telos) | `telos-policy/policies/cedar/mcp_tools.cedar` |
| 10 | the `RetrievalAuthorizer` impl over `PolicyEngine::authorize_tool_call` | conduit, beside `src/telos_gate.rs` |

`doc_search` and `session_search` go through the same `QueryContext` and the same one decision.
Their ACL is thinner: `doc_search` filters `self.docs` by document access (the same `Access` on the
indexed document), and `session_search` reads raw transcripts, so its ACL is the filesystem's read
permission plus the identity's scopes - stated, not pretended to be more.

## 8. What the second slice adds

1. The real Cedar rule and its policy tests in telos (this slice is the design).
2. Groups and roles instead of a flat reader list; the per-source ACL sync that keeps the source
   system the authority (Unblocked's own property).
3. A durable decision ledger: today the receipt is returned and handed to a sink; persisting it as
   an OTel audit row is conduit's layer 3.
4. `session_search`'s transcript corpus ACL (per-session file ownership), which needs an owner on
   the transcript, not just on the store.
5. A kleis scope → `Identity.scopes` mapping table, so the HTTP face and the stdio launch context
   agree on one vocabulary.

## 9. Not verified

- No code was built or run: no `cargo` in this lane (the build box is held by a compile). Every
  statement is a source read, not a measurement.
- The stdio identity is only as trustworthy as the supervisor that launches the process; a process
  can lie about its own environment. Not solved here.
- The kleis key's scope structure was read from iotadb `AGENTS.md` (as of 2026-11-22), not from
  kleis's verification code.
- `PolicyEngine::authorize_tool_call`'s principal type is `Margin::Agent` (`engine.rs:579`) while
  `mcp_tools.cedar` describes `Mcp::Agent`: the two Cedar bundles are read by different call paths.
  Which entity type the retrieval rule should be written against is a telos-side decision and is
  **UNKNOWN** here; the receipt field is a string either way.
- Line numbers drift. Every claim names the symbol as well as the line, and the sha it was read at.
