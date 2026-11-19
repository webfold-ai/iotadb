#!/usr/bin/env bash
# scripts/run-all.sh — orchestrator: build, run every Criterion bench,
# convert to our result shape, aggregate into a summary.md, run evals.
# Each step is idempotent.
#
# Usage
#   ./scripts/run-all.sh           # default — release profile
#   ./scripts/run-all.sh dev       # quick, debug profile
#   ./scripts/run-all.sh bench=store_throughput,crdt_correctness
#
# Notes
#   - Each bench prints a one-line pass/fail summary to stdout
#     AND writes results/<bench>/<date>/<scenario>.json
#   - Run from the repo root; uses ./results/ as the artefact dir.
#   - Criterion writes its estimates to $CARGO_TARGET_DIR/criterion/.
#     scripts/criterion-to-result.py lifts those into our result shape.

set -euo pipefail
cd "$(dirname "$0")/.."

PROFILE=release
TARGET=
BENCHES="crdt_correctness store_throughput ontology_merge replication_latency"

for arg in "$@"; do
    case "$arg" in
        dev)      PROFILE=dev;       TARGET="/home/user/projects/.agent-work/cargo-target-sangdb-bench" ;;
        release)  PROFILE=release;   TARGET="/home/user/projects/.agent-work/cargo-target-sangdb-bench" ;;
        bench=*)  BENCHES="${arg#bench=}" ;;
        *)        echo "unknown arg: $arg" >&2; exit 1 ;;
    esac
done

TARGET=${TARGET:-/home/user/projects/.agent-work/cargo-target-sangdb-bench}
mkdir -p "$TARGET"
export CARGO_TARGET_DIR="$TARGET"

DATE=$(date -u +%Y-%m-%d)
echo "=== sangdb-bench: profile=$PROFILE benches=$BENCHES date=$DATE ==="
echo

cargo bench --profile "$PROFILE" --no-fail-fast $(echo "$BENCHES" | tr ',' ' ')

echo
echo "=== lifting criterion estimates -> results/<bench>/${DATE}/ ==="
python3 scripts/criterion-to-result.py \
    --target-dir "$CARGO_TARGET_DIR" \
    --results-dir ./results

echo
echo "=== aggregating ==="
python3 scripts/collect.py --date "$DATE" || true

echo
echo "=== evals ==="

set +e
./scripts/run-evals.sh "$@"
evals_rc=$?
set -e

echo
if [[ $evals_rc -eq 0 ]]; then
    echo "=== sangdb-bench: PASS ==="
else
    echo "=== sangdb-bench: FAIL (evals returned $evals_rc) ==="
fi
exit $evals_rc
