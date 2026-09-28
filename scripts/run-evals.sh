#!/usr/bin/env bash
# scripts/run-evals.sh — drive every eval/*.yaml spec against a live
# biota-sheets server. Asserts the CRDT property and writes a per-eval
# report under results/evals/<date>/<eval>.json.
#
# Requires: a running biota-sheets instance on $BASE_URL (default
# localhost:8039). If you need one, see scripts/run-biota-live.sh.

set -euo pipefail
cd "$(dirname "$0")/.."

BASE_URL=${BASE_URL:-http://127.0.0.1:8039}
DATE=$(date -u +%Y-%m-%d)
OUT=results/evals/$DATE
mkdir -p "$OUT"

PASS=0
FAIL=0
for spec in eval/*.yaml eval/*.json; do
    [[ -f "$spec" ]] || continue
    name=$(basename "$spec" .yaml)
    name=$(basename "$name" .json)
    cargo run --quiet --release --bin eval-runner -- "$spec" "$BASE_URL" > "$OUT/$name.txt" 2>&1 \
        && { echo "PASS $name"; PASS=$((PASS+1)); } \
        || { echo "FAIL $name — see $OUT/$name.txt"; FAIL=$((FAIL+1)); }
done

echo
echo "evals: $PASS passed, $FAIL failed"
[[ "$FAIL" -eq 0 ]]
