# Cross-source conflict resolution with citations, at retrieval

**Status: DESIGN FOR APPROVAL. NO CODE IN THIS SLICE.** Draft PR, gates not run (the build box is
disk-gated today); the box seat runs them before review. Nothing here is compiled or executed by
this PR.

Base: `origin/main` = `04037c3610581a2eee308e908a18b417f6459649`, read 2026-12-10. Two other surfaces
were read for the layering argument (section 4): telos at `92dd6c31` and peregrine-agent at
`0d184e760`. Every `file:line` below was read at those commits; a claim that was not verified is
marked **UNKNOWN** and is not claimed.

Orca item 362. From the item-360 competitor comparison: Unblocked resolves contradictions across
sources by recency, authority and proximity and ships source links; we have a citation-preserving
context packer and in-store curation, but nothing that resolves a disagreement between two
documents.

## 0. Collision check (done before writing)

`gh pr list -R webfold-ai/iotadb --state open` returned **no open PRs**. Remote branches other than
`main`: **none** (`git branch -r` → `origin/main` only). No existing document in `docs/design/`
covers conflict resolution (`faces-on-chunks.md`, `group-commit-fsync-bound.md`,
`snapshot-durability.md` are the three there are).

## 1. The done-means

> two seeded documents that disagree return one answer carrying both citations, the winning rule
> (recency/authority), and a conflict record; removing the losing document removes the record; a tie
> with no rule is reported unresolved, not silently picked.

Five words in that sentence are the whole contract: **one answer**, **both citations**, **the
rule**, **the record**, **removal**, **tie**. The test plan (`conflict-resolution-test-plan.md`)
pins one test per word.

## 2. What already exists, bottom-up

Read at the shas above; the "lacks" column is what item 362 has to add.

| layer | surface | file:line | holds | lacks |
|---|---|---|---|---|
| ontology | conflict record | `src/ontology/conflicts.rs:62` `Conflict { entity_id, property_name, competing, detected_by }`; detector `:105` `detect_conflicts`; resolver `:157` `resolve_by_max` | two or more sources asserting different scalar values for one `(entity, property)`, with every competing `(episode_id, value)` kept | a citation per side, a memory record id per side, an ordering *rule* with a name, and an `Unresolved` verdict |
| ontology | fork reporting | `src/ontology/mod.rs:632` `Standing { Facts, Cycle }`; `:872` `resolve`; `:896` `resolve_weighted` | the principle already written down at `:627-630`: "a fork … is a real state … collapsing either into 'no answer' — or into one arbitrarily chosen winner — is exactly the silent loss this layer exists to prevent" | values and citations (it carries fact ids only) |
| memory store | records, hits, retrieval | `src/memory/mod.rs:116` `MemoryRecord` (`session`, `turn`, `text`, `source_id`, `metadata`); `:269` `Hit` (carries `source_id` and `metadata`); `:707` `retrieve`; `:735` the `Qa` arm; `:1134` `search`; `:1126` `is_searchable`; `:1040` `retract`; `:1248` `record` | both documents, their temporal coordinates, their metadata, one ranked hit list, and the answer selection | any assembly of a disagreement |
| memory | citations | `src/memory/citation.rs:75` `Citation`; `:276` `cite_range`; `:325` `verify`; `:180` `quote_digest` | a byte-range citation that verifies against its source text | any notion of *two* documents
| memory | the answer | `src/memory/qa.rs:121` `AnswerSpan { answer, byte_range, record_id }`; `:145` `answer_span`; `:182` `answer_span_in_passage` | the single best sentence across hits, with coordinates | it is exactly the silent pick the tie rule forbids: it ranks sentences and returns one |
| memory | context packer | `src/memory/context_pack.rs:208` `RenderedSpan`; `:287` `pack_context`; `:179` `EpisodeTurn::from_record` | per-turn byte spans into the packed text | source metadata: `from_record` keeps only `date`/`session_date`/`resolved_date`, so a claim key never reaches the packer |
| code index | search | `iotadb-codeindex` (`codeindex/src/lib.rs`), the one repository → chunks → BM25 pipeline; the earlier `memory::codegraph_index` second ranker was removed (item 151) | its own LXS3 segment, not `MemoryStore` | anything conflict-aware |
| peregrine | memory tool | `src/cmd/memory.rs:67` `replay_aof`; `:142` `recall`; `:151` `store.search`; `:187` `retract`; `src/store.rs:81` `peregrine_dir`; `:135` `memory_aof` | per-repo `<repo>/.ptyktos/memory.kvlog`; per-machine the same store rooted at `$HOME` (both `.ptyktos/memory.kvlog` files exist on this machine) | any conflict output; `recall` calls `search`, not `retrieve` |
| telos | plan context | telos `telos-harness/src/workspace/plan_graph/context.rs:221` `query_context`; `:229` `Search` | a retrieval surface: substring search over `BTreeMap<String, ContextEntry>` | it is **not** iotadb-backed (its own msgpack journal), so an iotadb conflict record cannot reach it without re-pointing plan context at iotaDB |

Two read-only findings worth recording, neither fixed here:

1. telos `context.rs:149` accepts frame schema `1..=7` on the `plan_context` writer path while
   `plan_graph.rs:305` writes `SCHEMA = 8`. Any `plan_context` write after a schema-8 frame would be
   refused with "plan scope or schema mismatch". Read only, not exercised (no build in this lane).
2. `MemoryStore` already has a *write-time* single-store update policy: `MemoryOp::Supersede` at
   `src/memory/mod.rs:72` (`Supersede` at `:78`) with `MemOpsPolicy` at `:85`. Conflict resolution is the *read-time*
   cross-source counterpart, and the two must not double-decide: a superseded record is already
   excluded by `is_searchable` (`:1126`), so a superseded pair is never a conflict.

## 3. What a conflict record is

A conflict record is **the two cited sides, the rule that ordered them, and the losing side's
identity**:

```rust
// src/memory/conflict.rs (proposed; no code in this slice)
pub enum ResolutionRule { Recency, Authority, Proximity }

pub enum Verdict {
    /// A rule strictly ordered the pair; sides[0] is the winner.
    Resolved(ResolutionRule),
    /// No rule ordered the pair. Both sides are reported; neither is chosen.
    Unresolved,
}

pub struct CitedSide {
    pub record_id: usize,      // MemoryRecord::id, the removal key
    pub source_id: String,     // record.source_id, or "rec:<id>" when absent
    pub value: String,         // the claim value this side asserts
    pub citation: Citation,    // cite_range over the record text
    pub recency: (usize, usize), // (record.session, record.turn)
}

pub struct CitedConflict {
    pub id: String,                 // quote_digest over the two quote_sha values: stable, content-addressed
    pub subject: String,            // the claim key both sides assert (e.g. "beacon.charge_time")
    pub detected: crate::ontology::Conflict, // the ontology's record, reused not redefined
    pub sides: [CitedSide; 2],      // winner first when resolved, record-id order when unresolved
    pub verdict: Verdict,
}
```

The wire shape follows the item's acceptance receipt, with `null` for what a tie does not have:

```json
{
  "answer": "The beacon reaches full charge in 90 minutes.",
  "citations": [
    { "source_id": "docs/design/beacon-charging.md", "byte_range": [412, 452], "quote_sha": "…" },
    { "source_id": "tickets/BEACON-4471.md",         "byte_range": [96, 150],  "quote_sha": "…" }
  ],
  "conflicts": [{
    "id": "c:…",
    "subject": "beacon.charge_time",
    "winner": { "record_id": 2, "source_id": "tickets/BEACON-4471.md", "value": "90 minutes" },
    "loser":  { "record_id": 1, "source_id": "docs/design/beacon-charging.md", "value": "2 hours" },
    "rule": "recency",
    "resolved": true,
    "citations": [ { "…": "both sides, winner first" } ]
  }]
}
```

An unresolved conflict renders `"winner": null, "loser": null, "rule": null, "resolved": false` and
keeps both citations. **Both citations are present in every case**; only the choice between them
changes.

## 4. Where it belongs: the lowest layer that can hold it

Four layers could plausibly hold the record. The bottom-up rule picks the lowest that can, and the
answer is a split:

1. **Ontology (`src/ontology/conflicts.rs`)** is already the lowest layer holding a conflict
   *record*: `Conflict` at `:62` and the tested detector at `:105`. It must keep owning detection -
   a second divergence detector in the memory layer would be the duplicate `AGENTS.md`'s "one home"
   rule calls a defect. But it cannot hold the citations: `Citation` lives in `src/memory/citation.rs`
   and the ontology layer has no document text, so making it depend on memory inverts the layering
   (`src/memory/context_pack.rs:20` already imports `crate::ontology::Relationships`).
2. **Memory retrieval (`src/memory/mod.rs:735`)** is the lowest layer that has *both* sides' record
   ids, byte-range citations, metadata, temporal coordinates and the query at once. So the
   citation-bearing record is a memory-layer wrapper over the ontology's detection, in a new
   `src/memory/conflict.rs` next to `qa.rs`, assembled in the `Qa` arm.
3. **The context packer** is higher and cannot see the claim key at all
   (`EpisodeTurn::from_record`, `context_pack.rs:179`).
4. **Consumers** (peregrine `recall`, the code index, telos plan context) are higher still; each
   would reimplement the rule, and telos is not even backed by iotadb.

Conclusion: **detection in `src/ontology/conflicts.rs`, the cited record in `src/memory/conflict.rs`,
assembly in `MemoryStore`.** Nothing is persisted.

## 5. The winning-rule order

The rule set is data (`ConflictPolicy { rules: Vec<ResolutionRule> }`), not a hard-coded chain,
because the right order is an owner policy question and this design should not freeze it in code.

| rule | input | in slice 1? | why |
|---|---|---|---|
| `Recency` | `(session, turn)` from `MemoryRecord` (`src/memory/mod.rs:120`, `:122`) | **yes** | the only rule whose inputs every record already carries; deterministic; no model, no new metadata |
| `Authority` | a source-authority rank per `source_id` | no | needs a source-authority model that does not exist yet (metadata key `source.authority` or telos-policy) |
| `Proximity` | query-relative span distance | no | both documents are retrieved *for the same query*, so proximity cannot discriminate between them; it is a location signal, not a truth signal |

Default order: `[Recency, Authority, Proximity]`, and slice 1 ships `[Recency]` only (the others are
absent, not ignored). The first rule that **strictly** orders the pair decides; an absent rule is
skipped. Recency compares `(session, turn)` - **not** `id`. That is deliberate: `id` is unique, so an
id tie-break would make a genuine tie impossible to express and the tie test unfalsifiable.

The counter-argument is recorded because it may move the order later: a system-of-record document
that is older than a chat message arguably outranks it, which would put `Authority` first. That is
exactly why the order is a policy field: changing it is a config change, not a code change.

## 6. Tie behaviour: reported, never picked

If no rule in the policy strictly orders the pair, the verdict is `Unresolved`. Concretely:

- The record carries both sides and both citations, with `winner`/`loser`/`rule` as `null`.
- `answer` is **not** `qa::answer_span`'s output. In an unresolved conflict the answer field carries
  an explicit statement naming both sources and that they disagree with no rule to order them; the
  single-sentence extractor would otherwise return one side's sentence and silently pick.
- `resolve_by_max` (`src/ontology/conflicts.rs:157`) is **not** the resolver for this. It is
  CRDT-correct for convergence, but it is `Iterator::max_by_key`, which returns the *last* maximal
  element on a tie - its own doc (`:157`, "Ties") says a tying `order_key` makes the result
  order-dependent. The tie-aware resolver computes the maximum and then checks whether any other
  element shares it: two or more maxima → `Unresolved`.
- `Standing` (`src/ontology/mod.rs:632`) is the precedent for the semantics: a fork is reported,
  every branch kept.

## 7. Query-path integration point

At `04037c36`:

- New: `impl MemoryStore { pub fn answer(&self, query: &str, limit: usize) -> AnswerReport }` next
  to `retrieve` (`src/memory/mod.rs:707`). It runs `search` (`:1134`), groups the hits by claim
  subject, builds one `CitedConflict` per diverging subject, and only then asks
  `qa::answer_span` (`qa.rs:145`) for the winner's sentence.
- `RetrieveResult` (`src/memory/mod.rs:611`): the `Qa` arm (`:735-741`) returns the report. Additive
  is preferred - either a new `Answer(AnswerReport)` variant or an added field on `Qa`. Both in-tree
  matches on `Qa` already use `..` (`landscape.rs:236`; the former `codegraph_index.rs` match was removed with that module), so either is
  source-compatible with them; the constructor at `:740` is the one site to update.
- Consumers: peregrine `recall` (`src/cmd/memory.rs:151`) calls `search` directly, so it needs a
  one-line switch to `answer` in a later slice; the code index (now `iotadb-codeindex`, not `MemoryStore`) needs no change here and goes
  through `retrieve` and inherits it.

The claim key comes from record metadata (`MemoryRecord::metadata`, `src/memory/mod.rs:133`;
`with_metadata` at `:208`; carried on `Hit.metadata` at `:275`): `claim.subject` and `claim.value`.
That is the deterministic disagreement definition for slice 1. Semantic contradiction detection
(two documents that disagree without sharing a claim key) is a later slice - `src/memory/judge_llm.rs`
is the existing hook.

Mapping into the ontology detector is a small adapter: one `Entity` per side
(`Entity { entity_id: subject, properties: [Property::new(property, PropertyValue::String(value))], .. }`,
`src/ontology/mod.rs:284-308`), episode id `rec:<record_id>`, then `detect_conflicts`
(`src/ontology/conflicts.rs:105`) does the grouping and the "same value is not a conflict" check it
already tests.

## 8. Removal of the loser removes the record

By construction, because **nothing is persisted**: the conflict set is recomputed from the live hit
list on every query.

- `retract` (`src/memory/mod.rs:1040`) marks the record; `is_searchable` (`:1126`) drops it from
  `search_over` (`:1149`), so the pair cannot form and no record is emitted. `record()` (`:1248`)
  still returns the retracted record - the history is kept, only the conflict disappears.
- Physical removal (replaying the AOF without the loser's line) is the same: fewer records, no pair.
- The answer text is unchanged, because the winner's sentence was already the answer.

No tombstone, no invalidation hook and no stale cache is needed for slice 1. If a later slice caches
the conflict ledger for cost reasons, *that* cache is where the removal hook belongs.

## 9. What the second slice adds

1. **Authority sources**: `SourceAuthority` (source_id → rank), fed from record metadata
   `source.authority` or from telos-policy if the ranking becomes a policy decision; the rule slots
   into the policy order with no change to the record shape.
2. **The removal hook**: only if the conflict set becomes persisted or cached; today removal is
   automatic.
3. **Semantic disagreement**: detect contradictions that share no claim key (judge hook).
4. **Proximity** and the multi-hop case, where proximity can actually discriminate.
5. **Consumer wiring**: peregrine `recall` → `answer`; re-pointing telos plan context at iotaDB if
   its context entries are ever migrated (out of scope here; it is a separate store today).

## 10. Not verified

- No code was built or run: no `cargo` in this lane (the build box is disk-gated today). Every
  statement is a source read, not a measurement.
- The telos schema pin (section 2, finding 1) was read, not exercised.
- Whether the claim key should be metadata or a first-class ontology `Entity` at ingest is an open
  question; metadata is chosen because it is data-only and needs no schema change.
- Line numbers will drift; each claim names the symbol as well as the line, and the sha it was read
  at.
