#!/usr/bin/env bash
# scripts/lock-deps.sh — freeze Cargo.lock, capture dep revisions as a
# snapshot. The snapshot is what `results/<bench>/<date>/manifest.json`
# cites when reviewers ask "what version was this?". Re-run after every
# dep bump.

set -euo pipefail
cd "$(dirname "$0")/.."

mkdir -p results/snapshots

# Pin all git deps to their current revs.
cargo update --workspace

# Capture git rev of every path/git dep.
DATE=$(date -u +%Y-%m-%d)
OUT=results/snapshots/$DATE
mkdir -p "$OUT"
{
    echo "=== sangdb-bench snapshot @ $DATE ==="
    echo "host: $(uname -srm)"
    echo "rustc: $(rustc --version)"
    echo "cargo: $(cargo --version)"
    echo
    echo "--- direct path deps ---"
    grep -A1 "^sangdb = " Cargo.toml || true
    grep -A1 "^hashtrinity = " Cargo.toml || true
    echo
    echo "--- dependency tree ---"
    cargo tree --workspace
} > "$OUT/env.txt"

# Hash the lockfile so we can detect drift
sha256sum Cargo.lock > "$OUT/Cargo.lock.sha256"

echo "snapshot written to $OUT"
