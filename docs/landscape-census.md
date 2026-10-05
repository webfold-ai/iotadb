# Landscape census — "what already exists for X?"

Date: 2026-10-05. Operately task: `w47-memoryfold-landscape-HqcKWGlITuDNJ8ibF8XKXI`.
Scope: read-only survey of every on-disk candidate for a capability index over
`~/projects` + the Claude memory notes. No new retrieval engine was built; the
home chosen is the one named in the task (**memoryfold**).

## 1. Census table

| # | Candidate | What it serves today | Does it run? | LOC | Verdict |
|---|---|---|---|---|---|
| 1 | `memoryfold::codegraph_index` (this worktree, `src/codegraph_index.rs`) | A `CodeIndex`-shaped trait backed by memoryfold's own BM25 `MemoryStore`. Per-repo registration, chunked file scan, `retrieve(repo, query, k) -> Vec<RetrievalHit{repo,path,lines,snippet,score}>`. **RetrievalHit already has exactly the target shape.** | Yes — builds and unit-tests green (3 tests in-file) | 192 | **EXTEND.** Correct home: same crate, same hit type, same BM25 path. Add `src/landscape.rs` + `src/bin/landscape_mcp.rs` rather than a new crate or a second index. |
| 2 | `fold-memory` (`~/projects/fold-memory`) | Aggregate fold-family workspace (appfold, netfold, webfold, opsfold, investfold, winfold, hexis, servefold, hashtrinity, …). Not a retrieval engine itself — a workspace root. | Not built/run for this task | n/a (workspace) | No capability index. Nothing to extend. |
| 2b | `fold-memory/src/lexigraph_adapter.rs` | **DOES NOT EXIST ON DISK.** Named in the task brief and in `codegraph_index.rs`'s own doc comment as "a one-file translation" of `lexigraph_core::CodeIndex`. A `find` across all of `~/projects` and `$HOME` returns nothing. | n/a — file missing | 0 | Recorded as a stale reference. The translation is redundant anyway: `WebfoldCodeIndex` already implements the same four methods against memoryfold's BM25 instead of cgrep's trigram index. |
| 3 | `lexigraph` (`~/projects/lexigraph`) | "DeepWiki for our repos": HTTP service on :7790. Register repos → tree-sitter symbol graph → auto-generated wiki with per-claim citations → `/chat` with an LLM rerank. Retrieval via cgrep trigram index + pademelon embeddings + RRF. Defines `trait CodeIndex { register_repo, status, retrieve, answer }` and `RetrievalHit`. | **No.** `curl http://127.0.0.1:7790/healthz` → not running; requires Docker compose + an OpenAI-compatible LLM endpoint. | 5354 (lexigraph + lexigraph-core) | Adjacent, not a home. It answers "what is in *this one repo*" and needs an LLM. The gap here is "which of 238 repos already does X" — a cross-repo capability question with no LLM in the path. Its `CodeIndex` trait is the shape `codegraph_index` already mirrors. |
| 4 | `codebase-memory-mcp` | **NOT ON DISK.** No directory, no crate, no reference outside docs. | n/a | 0 | Named only as an incumbent in `codegraph-mcp`'s doc table. Nothing to extend. |
| 4b | `codegraph-mcp` (`~/projects/codegraph-mcp`, actual name found on disk) | `webfold-codegraph-mcp`: 8 MCP tools over **symbol-level** code search inside registered repos (`code_search`, `callers`, `callees`, `impact`, `affected`, `tree_search`, `agent_usage`, `get_architecture`). axum HTTP (not stdio). Depends on `../memoryfold` by path. | Untracked — the directory has no `.git` of its own and its files are not committed in the `~/projects` super-repo. Never built here. | 639 (mcp) + 434 (tree-sitter) | Wrong altitude. It answers "where is this symbol in the repo I gave you". It indexes **code**, not **capability descriptions**. Keep as-is; the landscape index indexes Cargo.toml/README/AGENTS.md/CLAUDE.md text, which this never reads. |
| 5 | `citefold-mcp` (`~/projects/citefold`, branch `w6-citefold-mcp-skill`) | stdio MCP server: sources / archive / ask / verify with byte-exact citations over **ingested documents**. 7 tools. BM25 + extractive answering + exact citation verify. | Yes on its branch (not built on `main`; `main` is a 1-commit README scaffold). The **stdio MCP pattern** here is exactly what step 2 needs. | ~2500 across 18 src files + 12 test files | **Borrow the pattern, not the code.** citefold is per-corpus ingest-and-ask; the landscape index is a filesystem-wide read-only walk over 238 repos. citefold has no notion of a repo tree. |
| 6 | `~/.claude/projects/-home-user-projects/memory/` | The 166 markdown notes (~896 KB) that are the *entire* current knowledge of what exists. This is the thing step 2 makes queryable. | Yes (plain files) | 166 notes | **Index source**, not a candidate home. |

## 2. The gap, stated once

Three retrieval surfaces already exist and none answers the question in the WHY:

- `codegraph_index` / `lexigraph` — **intra-repo, symbol-level.** "Where is the auth middleware?"
- `codegraph-mcp` — the same, over MCP.
- `citefold-mcp` — **corpus-level, document-level.** "Quote this document about X with a byte range."

None of them is **cross-repo, capability-level**: "which repo already does X, and where in it?"
That is a whole-corpus question over *descriptive* text (Cargo.toml `description`, README, AGENTS.md,
CLAUDE.md, memory notes) rather than code. It is not a gap in BM25, chunking, or MCP plumbing —
all three exist. It is a gap in **what gets indexed**: the existing indexers are pointed at
source code by an explicit `register_repo` call, and nobody ever points one at
`~/projects` itself.

## 3. Decision

Extend `memoryfold` (home #1). Concretely:

- `src/landscape.rs` — a read-only streaming walker over `~/projects` + the memory notes,
  emitting `RetrievalHit`-shaped records into the **existing** `MemoryStore` BM25 path.
  No second index, no new scoring engine.
- `src/bin/landscape_mcp.rs` — a stdio MCP server exposing `landscape_search(query, k)`.
  Pattern borrowed from `citefold/src/mcp.rs`.
- JSON via `hashtrinity` — **except** this crate already carries `serde_json = "1"` as a direct
  dependency (`Cargo.toml` line 14, used by `src/json_compat.rs` and `src/audit/`), so
  `serde_json` is the house style for this crate and is reused rather than newly added.

## 4. Blockers and surprises

- **`lexigraph_adapter.rs` does not exist.** The task brief and the `codegraph_index.rs` module
  doc both point at it. Treated as a stale doc reference; `WebfoldCodeIndex` already fills the role.
- **`codebase-memory-mcp` does not exist.** Recorded as not-on-disk; `codegraph-mcp` is the
  real incumbent its doc table was referring to.
- Disk headroom at start: 18 GB free (above the 8 GB floor). Builds go through
  `/var/tmp/consolidation-bin/cargo`, one at a time.

## 5. Numbers recorded at census time

| Quantity | Value |
|---|---|
| Top-level dirs under `~/projects` | 335 |
| Of those, git repos | 238 |
| Memory notes under `~/.claude/projects/-home-user-projects/memory/` | 166 (896 KB) |
| memoryfold `codegraph_index.rs` | 192 lines |

---

# Addendum: STEP 2 + STEP 3 results (2026-10-05)

## What shipped

- `src/landscape.rs` — the cross-repo capability index. Read-only streaming walk over
  `~/projects` plus `~/.claude/projects/-home-user-projects/memory/`, feeding the
  **existing** `MemoryStore` BM25 path. No second index, no new scorer.
- `src/bin/landscape_mcp.rs` — stdio MCP server: `landscape_search(query, k)` and
  `landscape_stats()`. JSON via `hashtrinity` through `memoryfold::json_compat`; no
  `serde_json` added.
- `src/codegraph_index.rs` — `retrieve()` bug fixed (see below).
- `scripts/landscape_bench.py`, `scripts/landscape_acceptance.py` — the measurement harnesses.

## The codegraph_index failure: a real bug, not a stale test

`WebfoldCodeIndex::retrieve` built every `RetrievalHit` with `snippet: String::new()`
and `lines: Some((h.id, h.id))`. So it reported the repo *directory* as the path, the
*record id* as a line number, and an empty snippet — for every hit, forever. The module's
own doc comment admitted the gap ("Hit carries record id; adapter enriches with
file/line") and the enrichment was never written. `scan_files` now returns a per-record
source-file map alongside the records, and `retrieve` expands the hit id against it and
the store record. Two new tests cover it, one of them a negative control.

## Measurement (STEP 3)

Baseline: `grep -rIl <word>` ranked by match count, over the **same file set** the index
reads (10 061 files), so the comparison is information-fair.

| column | landscape_search | grep -rIl baseline |
|---|---|---|
| top-3 hit rate of the expected home | **2/10 (20 %)** | 0/10 (0 %) |
| median latency | 273 ms | 1586 ms |
| p95 latency | 398 ms | 13 262 ms |
| index build (one-time, cold) | 3.4–8.2 s | n/a |

Corpus: **287 repos, 2 242 files, 5 821 records, 6.7 MB**. Cache file 7.5 MB.

Round 1 (before the structural fixes) is kept verbatim in
`docs/landscape-measurement-round1.json`: index build **171 753 ms**, top-3 1/10,
median 537 ms, p95 1 994 ms. The prune plus the lazy build is a 20–50× cut in cold start.

### Startup acceptance (coordinator's four gates)

| gate | required | measured | verdict |
|---|---|---|---|
| `initialize` answers | < 1 s | **10 ms** (was: no reply in 60 s) | PASS |
| first query, cold | < 30 s | **9.4 s** | PASS |
| warm query | < 1 s | **273 ms** median, 398 ms p95 | PASS |
| warm restart, process spawn → first answer | (self-imposed) < 1 s | 880 ms unloaded, 2 197 ms under concurrent build load | **MARGINAL / FAIL under load** |

The warm-restart cost is the 797 ms cache load (read 7.5 MB, rebuild the store from
5 821 records) plus a 66 ms first query. It is dominated by `MemoryStore::from_records`,
not by I/O. Making it robustly sub-second needs a postings-level cache format, not a
bigger hammer on the walk.

## Miss classification — index failure vs table error

| # | question | expected | got | verdict |
|---|---|---|---|---|
| 1 | worker completion claim, signed evidence | caretaker | twn-group, webfold, webfold-bench | **index failure** — caretaker is indexed (README + AGENTS + manifest) but ranks below three repos that mention "verify"/"claim". |
| 2 | clippy and fmt as evidence on a commit | caretaker | tasmanian-cloud, hyperswitch-prism | **index failure** — same cause. |
| 3 | sandboxed CI pipeline | lore-pipeline | caretaker, security, hosting-runtime | **TABLE ERROR** — there is no `lore-pipeline` on this machine. The real home is `lore` (`lore/lore-pr`, `lore/lore-integration-tests`); the phrase appears only in the memory note `feedback_check-lore-pipeline-before-new-ci-systems.md`. |
| 4 | policy decision engine cedar | telos / intent-telos | **telos**, attic, twn-group | HIT (`intent-telos` does not exist; `telos` does). |
| 5 | billing subscriptions usage metering | meteroid | **meteroid**, worktrees, meteroid-clients | HIT at rank 1. |
| 6 | redis and postgres wire compatible store | sangdb | open-mercato, decision-engine, hosting-runtime | **index failure** — sangdb's README is short and its manifest has no `description` key, so its crate record carries almost no text. |
| 7 | json parser codec | hashtrinity | research, figma-import | **index failure**, and a regression from round 2: the depth-3 prune cut `hashtrinity`'s deeper crate READMEs. |
| 8 | http transport server client | transport | ai-projects, lore, faultbox | **index failure** — "transport" is a common word; sangdb/hashtrinity manifests all mention it. |
| 9 | fetch and crawl web pages natively | webfold | worktrees, fold-memory | **index failure** — webfold's manifest description is near-verbatim the query, so it should rank 1; something is diluting it. |
| 10 | wings rooms drawers memory store | memoryfold | captable, ontology-store, memoryfold-kleis-store | **index failure** — `memoryfold-kleis-store` is in the top 3, so the corpus is right and the scoring is picking the wrong member of the right family. |

So: **1 table error** (Q3, `lore-pipeline` does not exist; 1 of 10), **8 index failures**,
1 of which (Q7) is a regression introduced by the prune and should be re-examined before
anyone reads 20 % as the ceiling. Q9 in particular looks like a scoring bug rather than a
corpus gap and is the first thing to look at next.

## Blockers recorded

1. **`src/audit/` does not compile** (pre-existing, inherited from
   `yokoszn/agent-observability-stack` commit 6f91547, not on `origin/main`).
   - quadrant.rs line 4 had lost its `//` — fixed, one character.
   - `LorelakeAuditSink` targets `sangdb::Lorelake::open` and `::put_note`, neither of
     which exists; notes attach to a version via `Lorelake::annotate`. **Not rewritten** —
     coordinator approved gating `pub mod audit` behind a new non-default `observability`
     feature instead. Owner: yokoszn/agent-observability-stack.
2. **Four pre-existing test failures** on this base, untouched by this work:
   `auto::rrsi::driver::tests::round_critic_rejects_hard_coded_task_id`,
   `auto::rrsi::integration::critic_rejects_task_id_even_when_evaluation_would_pass`,
   `auto::rrsi::integration::full_pipeline_incumbent_advances_only_on_real_measured_gain`,
   `tree_optimize::tests::trigger_threshold_blocks_expand_below_k`.
3. **Disk floor.** Free space fell to 7.9 GB against a hard 8 GB build floor; builds were
   kept at one at a time and no build was started below the floor. This is the binding
   constraint on further measurement rounds.
4. **`fold-memory/src/lexigraph_adapter.rs` and `codebase-memory-mcp`** — still not on
   disk, as recorded in section 4.

## Not done, and why

The Operately task description also asks for "a mechanical gate [that] refuses new scripts
or crates unless a landscape query was made". That gate is **not** in this dispatch and is
not built. It is the obvious next step and it needs `landscape_search` to be good enough
to be worth gating on — at 2/10 against a 0/10 baseline it is better than grep and not yet
good enough to refuse work over.
