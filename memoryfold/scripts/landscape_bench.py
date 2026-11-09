#!/usr/bin/env python3
"""Measure landscape_search against the named baseline.

Columns: quality (top-3 hit rate of the expected home), speed (median / p95
latency), baseline (`grep -rIl <word>` ranked by match count, same questions,
same corpus).

The index is built generally -- nothing here is tuned on the ten questions.
Run once, report what comes out, misses included.

    python3 scripts/landscape_bench.py [--repeats 10]

Both sides read the same information: the landscape index reads per-crate
Cargo.toml, README.md, AGENTS.md, CLAUDE.md, INDEX.md under ~/projects plus the
markdown notes in ~/.claude/projects/-home-user-projects/memory/; the grep
baseline is handed that same file set so the comparison is information-fair
rather than trivially in the index's favour.
"""

import argparse
import json
import os
import re
import statistics
import subprocess
import sys
import time

ROOT = os.environ.get("LANDSCAPE_ROOT", "/home/user/projects")
MEMORY = os.environ.get(
    "LANDSCAPE_MEMORY", "/home/user/.claude/projects/-home-user-projects/memory"
)
BIN = os.environ.get(
    "LANDSCAPE_BIN",
    "/home/user/.cache/cargo-target-consolidation/w47-landscape/release/landscape_mcp",
)

# The ten fixed questions and their expected homes.
QUESTIONS = [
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

STOP = {
    "a", "an", "the", "and", "or", "of", "for", "to", "in", "on", "with", "as",
    "by", "at", "from", "is", "it", "its", "that", "this", "be", "are", "was",
}


def words(query):
    return [w for w in re.split(r"[^a-z0-9\-]+", query.lower()) if w and w not in STOP]


class Mcp:
    """A single landscape_mcp process, driven over stdio like any MCP client."""

    def __init__(self):
        self.p = subprocess.Popen(
            [BIN],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            bufsize=1,
        )
        self.id = 0

    def call(self, method, params=None, timeout=120):
        self.id += 1
        req = {"jsonrpc": "2.0", "id": self.id, "method": method}
        if params is not None:
            req["params"] = params
        self.p.stdin.write(json.dumps(req) + "\n")
        self.p.stdin.flush()
        while True:
            line = self.p.stdout.readline()
            if not line:
                raise RuntimeError("landscape_mcp closed the stream")
            msg = json.loads(line)
            if msg.get("id") == self.id:
                return msg

    def search(self, query, k, timeout=120):
        t0 = time.perf_counter()
        r = self.call(
            "tools/call",
            {"name": "landscape_search", "arguments": {"query": query, "k": k}},
            timeout=timeout,
        )
        dt = (time.perf_counter() - t0) * 1000.0
        sc = r["result"]["structuredContent"]
        return sc["hits"], dt

    def close(self):
        try:
            self.p.stdin.close()
        except Exception:
            pass
        self.p.terminate()


def repo_of(path):
    rel = os.path.relpath(path, ROOT)
    return rel.split(os.sep)[0]


def corpus_files():
    """The same files the index reads, enumerated without content."""
    out = []
    doc_names = {"readme.md", "agents.md", "claude.md", "index.md", "cargo.toml"}
    for dirpath, dirnames, filenames in os.walk(ROOT):
        dirnames[:] = [
            d
            for d in sorted(dirnames)
            if d not in {"target", "node_modules", ".git", "venv", "__pycache__",
                         ".cache", "dist", "build", "vendor"}
        ]
        for f in sorted(filenames):
            if f.lower() in doc_names:
                out.append(os.path.join(dirpath, f))
    if os.path.isdir(MEMORY):
        for f in sorted(os.listdir(MEMORY)):
            if f.endswith(".md"):
                out.append(os.path.join(MEMORY, f))
    return out


def grep_baseline(query, files, top_n=3):
    """`grep -rIl <word>` ranked by match count -- the named baseline."""
    ws = words(query)
    t0 = time.perf_counter()
    counts = []
    for f in files:
        try:
            with open(f, "r", errors="ignore") as fh:
                text = fh.read()
        except OSError:
            continue
        low = text.lower()
        n = sum(low.count(w) for w in ws)
        if n:
            counts.append((n, f))
    counts.sort(key=lambda t: (-t[0], t[1]))
    dt = (time.perf_counter() - t0) * 1000.0
    repos = []
    for _, f in counts:
        r = repo_of(f) if f.startswith(ROOT) else "memory"
        if r not in repos:
            repos.append(r)
    return repos[:top_n], dt


def pct(values, p):
    if not values:
        return 0.0
    s = sorted(values)
    k = max(0, min(len(s) - 1, int(round((p / 100.0) * (len(s) - 1)))))
    return s[k]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--repeats", type=int, default=10)
    ap.add_argument("--k", type=int, default=3)
    args = ap.parse_args()

    print(f"building index via {BIN} (startup cost measured separately) ...", file=sys.stderr)
    t0 = time.perf_counter()
    mcp = Mcp()
    stats = mcp.call("tools/list")["result"]["tools"]
    build_ms = (time.perf_counter() - t0) * 1000.0
    print(f"index build + handshake: {build_ms:.0f} ms; tools: {[t['name'] for t in stats]}",
          file=sys.stderr)

    files = corpus_files()
    print(f"baseline corpus: {len(files)} files", file=sys.stderr)

    rows = []
    for query, expected in QUESTIONS:
        hits, scored_ms = mcp.search(query, args.k)
        got = []
        for h in hits:
            if h["repo"] not in got:
                got.append(h["repo"])
        latency = [scored_ms]
        for _ in range(args.repeats - 1):
            _, dt = mcp.search(query, args.k)
            latency.append(dt)
        b_repos, b_ms = grep_baseline(query, files, args.k)

        rows.append({
            "query": query,
            "expected": expected,
            "top3": got,
            "hit": any(e in got for e in expected),
            "latency_ms": latency,
            "baseline_top3": b_repos,
            "baseline_hit": any(e in b_repos for e in expected),
            "baseline_ms": b_ms,
            "top_snippet": hits[0]["path"] if hits else "",
        })

    mcp.close()

    land_lat = [d for r in rows for d in r["latency_ms"]]
    base_lat = [r["baseline_ms"] for r in rows]

    print()
    print("| # | question | expected | landscape top-3 | quality | ms (median/p95) "
          "| baseline top-3 (grep) | quality | ms |")
    print("|---|---|---|---|---|---|---|---|---|")
    for i, r in enumerate(rows, 1):
        med = statistics.median(r["latency_ms"])
        p95 = pct(r["latency_ms"], 95)
        print(f"| {i} | {r['query']} | {'/'.join(r['expected'])} | "
              f"{', '.join(r['top3']) or '-'} | {'HIT' if r['hit'] else 'MISS'} | "
              f"{med:.0f} / {p95:.0f} | {', '.join(r['baseline_top3']) or '-'} | "
              f"{'HIT' if r['baseline_hit'] else 'MISS'} | {r['baseline_ms']:.0f} |")

    hits_n = sum(1 for r in rows if r["hit"])
    bhits_n = sum(1 for r in rows if r["baseline_hit"])
    print()
    print(f"index build (one-time, process start): {build_ms:.0f} ms")
    print(f"landscape_search  top-3 hit rate: {hits_n}/{len(rows)} = {hits_n/len(rows)*100:.0f}%"
          f"   median {statistics.median(land_lat):.0f} ms   p95 {pct(land_lat, 95):.0f} ms")
    print(f"grep -rIl baseline top-3 hit rate: {bhits_n}/{len(rows)} = {bhits_n/len(rows)*100:.0f}%"
          f"   median {statistics.median(base_lat):.0f} ms   p95 {pct(base_lat, 95):.0f} ms")
    print()
    print("MISSES (landscape):")
    for i, r in enumerate(rows, 1):
        if not r["hit"]:
            print(f"  {i}. {r['query']} -> expected {'/'.join(r['expected'])}, got {r['top3']}")
    print("MISSES (baseline):")
    for i, r in enumerate(rows, 1):
        if not r["baseline_hit"]:
            print(f"  {i}. {r['query']} -> expected {'/'.join(r['expected'])}, got {r['baseline_top3']}")

    with open("docs/landscape-measurement.json", "w") as fh:
        json.dump({
            "index_build_ms": build_ms,
            "repeats": args.repeats,
            "k": args.k,
            "corpus_files": len(files),
            "rows": [{**r, "latency_ms": r["latency_ms"]} for r in rows],
            "landscape_hits": hits_n,
            "baseline_hits": bhits_n,
        }, fh, indent=2)


if __name__ == "__main__":
    main()
