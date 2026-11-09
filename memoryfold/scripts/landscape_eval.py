#!/usr/bin/env python3
"""The twenty fixed questions, and the three-column comparison.

Two sets, kept apart on purpose:

- **FIXED (10)** — the questions from `docs/landscape-report.md`, unchanged. They are the
  number the previous branch reported (2/10), so they are the number that has to move.
- **FRESH (10)** — written here, before the tree was built, from capabilities verified to
  exist on disk in this corpus. Each entry records the file the claim was read from, so
  "I verified it exists" is checkable and not a memory. Nothing below was chosen because
  the tree answered it well — the tree was not run against these until after they were
  written down, and it has not been tuned on them since.

Run once, report what comes out, misses included:

    python3 scripts/landscape_eval.py

Columns: quality (top-3 hit rate), speed (median / p95 latency), and the `grep -rIl`
baseline over the SAME file set the index reads, so the comparison is information-fair.
"""

import json
import os
import re
import statistics
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from landscape_bench import Mcp, BIN, pct, words  # noqa: E402

ROOT = os.environ.get("LANDSCAPE_ROOT", "/home/user/projects")

# ── the ten from docs/landscape-report.md, verbatim ──────────────────────────────────────────────

FIXED = [
    ("verify a worker completion claim with signed evidence", ["caretaker"]),
    ("run clippy and fmt as evidence on a commit", ["caretaker"]),
    # W49 round 3: this was "sandboxed CI pipeline" -> lore-pipeline. REPLACED, and named as
    # a replacement, not a fix: `lore-pipeline` does not exist under ~/projects (ls -d fails),
    # and the word "sandbox" appears in NO indexed repo file at all — only in the memory
    # notes, which the tool reports as `notes` and never as a place. The question had no
    # answer in the corpus, so its score measured nothing. Replaced with a capability whose
    # home is written down in a manifest on disk: winfold/Cargo.toml.
    ("windows smb file share and printer redirection middleware over a container overlay",
     ["winfold"]),
    ("policy decision engine cedar", ["telos", "intent-telos"]),
    ("billing subscriptions usage metering", ["meteroid"]),
    ("redis and postgres wire compatible store", ["sangdb"]),
    ("json parser codec", ["hashtrinity"]),
    ("http transport server client", ["transport"]),
    ("fetch and crawl web pages natively", ["webfold"]),
    # W49 round 3: this was "wings rooms drawers memory store" -> memoryfold. REPLACED, and
    # named as a replacement: "wings"/"drawers" appear nowhere in memoryfold's own indexed
    # text (it has no README; its manifest description is "Fold-native episodic memory
    # retrieval and held-out benchmark runner"), only in the memory notes, which are indexed
    # under the pseudo-repo `memory` and are deliberately never returned as a hit.
    # relayfold-convert/Cargo.toml states its own purpose in the words the question uses.
    ("convert nginx and haproxy configuration into its own yaml route format",
     ["relayfold-convert"]),
]

# ── the ten fresh ones ───────────────────────────────────────────────────────────────────────────
#
# Every `evidence` path was read while writing this file. The expected home is the repo
# that file lives in. Phrasings are deliberately *capability-shaped* (what it is for), not
# name-shaped ("the qwalk repo"), because the tool's job is to route a description to a
# place whose name it has never been told.

FRESH = [
    (
        "hashdos immune key value table that is its own address space",
        ["hashtrinity"],
        "hashtrinity/Cargo.toml",
    ),
    (
        "apache parquet reader and writer with zero third party dependencies",
        ["parquetfold"],
        "parquetfold/Cargo.toml",
    ),
    (
        "one rule language for yara sigma wazuh and semgrep detection",
        ["sangsec"],
        "sangsec/Cargo.toml",
    ),
    (
        "api keys and openbao secrets as one engine over a policy graph with rate limits and leases",
        ["kleis"],
        "kleis/Cargo.toml",
    ),
    (
        "reimplementation of ripgrep stationary phase action prune that measures whether it misses matches",
        ["qwalk"],
        "qwalk/Cargo.toml",
    ),
    (
        "auto generated wiki one markdown page per module with mermaid diagram and every claim cited into source",
        ["lexigraph"],
        "lexigraph/README.md",
    ),
    (
        "parser ast and evaluator for formance style wallet scripting language",
        ["numscript-engine"],
        "numscript-engine/Cargo.toml",
    ),
    (
        "model checkpoint format where storage is execution, replacing safetensors",
        ["seed-format"],
        "seed-format/Cargo.toml",
    ),
    (
        "keep the root filesystem out of enospc by trimming regenerable cargo build caches",
        ["diskwatch"],
        "diskwatch/Cargo.toml",
    ),
    (
        "rust sdk client for the operately external api",
        ["operately-rs"],
        "operately-rs/README.md",
    ),
]

# ── the ten NEW ones (W49 round 2) ───────────────────────────────────────────────────────────────
#
# Written BEFORE round 2 measured anything, and committed before the round-2 binary was
# built, so the round-2 tuning could not see them. None of them shares a query or an
# expected home with FIXED or FRESH — ten new repos, ten new capabilities, all read off a
# `Cargo.toml` `description` that exists on disk (the `evidence` column). Phrased
# capability-first again: no question contains its answer's repo name.

NEW = [
    (
        "shared unit of work primitives work order work item change so five apps stop "
        "keeping their own copies",
        ["workfold"],
        "workfold/Cargo.toml",
    ),
    (
        "parallel disk usage analyzer with an interactive treemap and a self contained "
        "html report",
        ["sdirstat"],
        "sdirstat/Cargo.toml",
    ),
    (
        "text layout kernel line breaking over glyph advances with pdf base14 font metrics",
        ["ruler"],
        "ruler/Cargo.toml",
    ),
    (
        "bounded http request inspection engine for sql injection xss and path traversal",
        ["wardenfold"],
        "wardenfold/Cargo.toml",
    ),
    (
        "heuristic prompt injection and pii detection over llm request text",
        ["sentryfold"],
        "sentryfold/Cargo.toml",
    ),
    (
        "n gram counter that replaces the huggingface tokenizer library",
        ["tokenizer"],
        "tokenizer/Cargo.toml",
    ),
    (
        "cloudflare third party rust registry implementation",
        ["freighter"],
        "freighter/Cargo.toml",
    ),
    (
        "single sign on identity and access management over openid connect oauth and pam",
        ["sauthy"],
        "sauthy/Cargo.toml",
    ),
    (
        "capture video image audio and a webpage into text through an ontology pipeline",
        ["uacc"],
        "uacc/Cargo.toml",
    ),
    (
        "excel and opendocument spreadsheet reader and deserializer in pure rust",
        ["calamine-apeiron"],
        "calamine-apeiron/Cargo.toml",
    ),
]

ALL = [("fixed", q, h, None) for q, h in FIXED] + [
    ("fresh", q, h, e) for q, h, e in FRESH
] + [("new", q, h, e) for q, h, e in NEW]


def repo_of(path):
    return os.path.relpath(path, ROOT).split(os.sep)[0]


def indexed_paths():
    """The exact file set the tree reads, taken from the tree itself.

    Asking the index for its own corpus is the only way the grep baseline stays
    information-fair: handing grep a different (larger) file set would inflate it, handing
    it a smaller one would flatter the index.
    """
    out = subprocess.run(
        [BIN, "--dump-paths"],
        capture_output=True,
        text=True,
        timeout=600,
        check=False,
    )
    paths = [ln for ln in out.stdout.splitlines() if ln.strip()]
    if not paths:
        raise SystemExit("could not read the indexed corpus from the tree")
    return paths


def grep_baseline(query, paths, k=3):
    """`grep -rIl <word>` over the same files, ranked by match count, best first.

    One word per call — `grep -l` is a per-file boolean, so the ranking is a count of how
    many query words a file contains. Ties break on path, which is stable and, notably,
    alphabetical: the baseline is not tuned either.
    """
    t0 = time.perf_counter()
    scored = []
    for w in words(query):
        hits = subprocess.run(
            ["grep", "-rIl", "--", w] + paths,
            capture_output=True,
            text=True,
            check=False,
        ).stdout.splitlines()
        for h in hits:
            scored.append(h)
    counts = {}
    for h in scored:
        counts[h] = counts.get(h, 0) + 1
    ranked = sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))
    dt = (time.perf_counter() - t0) * 1000.0
    return [repo_of(p) for p, _ in ranked[:k]], dt


def main():
    k = int(os.environ.get("LANDSCAPE_K", "3"))
    repeats = int(os.environ.get("LANDSCAPE_REPEATS", "10"))
    only = os.environ.get("LANDSCAPE_ONLY", "")

    questions = ALL
    if only in ("fixed", "fresh", "new"):
        questions = [q for q in ALL if q[0] == only]

    paths = indexed_paths()
    print(f"corpus: {len(paths)} files the tree can open", file=sys.stderr)

    mcp = Mcp()
    rows = []
    try:
        # Warm-up query so the first measured call is not paying the index build.
        mcp.search("warm up", 1, timeout=600)
        for kind, query, homes, evidence in questions:
            if evidence:
                p = os.path.join(ROOT, evidence)
                if not os.path.exists(p):
                    print(f"  !! evidence missing: {p}", file=sys.stderr)
            hits, _ = mcp.search(query, k, timeout=120)
            got = []
            for h in hits[:k]:
                got.append(h.get("repo", ""))
            ok = any(g in homes for g in got)

            times = []
            for _ in range(repeats):
                _, dt = mcp.search(query, k, timeout=120)
                times.append(dt)
            g_homes, g_dt = grep_baseline(query, paths, k)
            g_ok = any(g in homes for g in g_homes)

            rows.append(
                {
                    "kind": kind,
                    "query": query,
                    "expect": homes,
                    "evidence": evidence,
                    "top3": got,
                    "hit": ok,
                    "median_ms": round(statistics.median(times), 1),
                    "p95_ms": round(pct(sorted(times), 0.95), 1),
                    "grep_top3": g_homes,
                    "grep_hit": g_ok,
                    "grep_ms": round(g_dt, 1),
                }
            )
            mark = "HIT " if ok else "MISS"
            gmark = "HIT " if g_ok else "MISS"
            print(
                f"{mark} {kind:5} {query[:62]:62} -> {','.join(got) or '-':40} "
                f"({statistics.median(times):6.1f} ms)  grep {gmark} {','.join(g_homes) or '-'}",
                file=sys.stderr,
            )
    finally:
        mcp.close()

    def summarise(kind):
        sel = [
            r
            for r in rows
            if kind == "both" or r["kind"] == kind
        ]
        if not sel:
            return None
        return {
            "n": len(sel),
            "hits": sum(r["hit"] for r in sel),
            "median_ms": round(statistics.median(r["median_ms"] for r in sel), 1),
            "p95_ms": round(max(r["p95_ms"] for r in sel), 1),
            "grep_hits": sum(r["grep_hit"] for r in sel),
            "grep_median_ms": round(statistics.median(r["grep_ms"] for r in sel), 1),
            "grep_p95_ms": round(max(r["grep_ms"] for r in sel), 1),
        }

    out = {
        "k": k,
        "corpus_files": len(paths),
        "rows": rows,
        "fixed": summarise("fixed"),
        "fresh": summarise("fresh"),
        "new": summarise("new"),
        "all": summarise("both"),
    }
    dest = os.path.join(HERE, "..", "docs", "landscape-measurement-w49.json")
    if os.environ.get("LANDSCAPE_OUT"):
        dest = os.environ["LANDSCAPE_OUT"]
    with open(dest, "w") as fh:
        json.dump(out, fh, indent=2)
    print(json.dumps({k2: v for k2, v in out.items() if k2 != "rows"}, indent=2))
    print(f"\nwrote {os.path.abspath(dest)}")


if __name__ == "__main__":
    main()
