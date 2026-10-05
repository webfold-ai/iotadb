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
