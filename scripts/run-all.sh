#!/usr/bin/env bash
# scripts/run-all.sh — orchestrator: build, run every Criterion bench,
# collect results, run evals. Designed to be idempotent: each step
# records its own .json under results/<bench>/<date>/.
#
# Usage
#   ./scripts/run-all.sh           # default — release profile
#   ./scripts/run-all.sh dev       # quick, debug profile
#   ./scripts/run-all.sh bench=store_throughput,crdt_correctness
#                              # only the listed benches
#
# Notes
#   - Each bench prints a one-line pass/fail summary to stdout
#     AND writes results/<bench>/<date>/<scenario>.json
#   - Run from the repo root; uses ./results/ as the artefact dir.

set -euo pipefail
cd "$(dirname "$0")/.."

PROFILE=release
TARGET=
BENCHES="crdt_correctness store_throughput replication_latency ontology_merge"

for arg in "$@"; do
    case "$arg" in
        dev)      PROFILE=dev; TARGET="/home/user/projects/.agent-work/cargo-target-sangdb-bench" ;;
        release)  PROFILE=release; TARGET="/home/user/projects/.agent-work/cargo-target-sangdb-bench" ;;
        bench=*)
            BENCHES="${arg#bench=}"
            ;;
        *)
            echo "unknown arg: $arg" >&2
            exit 1
            ;;
    esac
done

TARGET=${TARGET:-/home/user/projects/.agent-work/cargo-target-sangdb-bench}
mkdir -p "$TARGET"
export CARGO_TARGET_DIR="$TARGET"

echo "=== sangdb-bench: profile=$PROFILE benches=$BENCHES ==="
echo

cargo bench --profile "$PROFILE" --no-fail-fast $(echo "$BENCHES" | tr ',' ' ')

echo
echo "=== evals ==="

# Stop on any eval failure.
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
