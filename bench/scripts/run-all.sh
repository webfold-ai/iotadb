#!/usr/bin/env bash
# Release-only Criterion + historical analytical comparisons; never overwrite evidence.
set -euo pipefail
cd "$(dirname "$0")/.."
ROOT=$(pwd)
OUT=${IOTADB_BENCH_OUT:?set IOTADB_BENCH_OUT to a new receipt directory}
OUT=$(realpath -m "$OUT")
mkdir "$OUT"
bash scripts/verify-active-substrate.sh "$OUT/substrate"
export CARGO_TARGET_DIR="$OUT/target"
export CARGO_INCREMENTAL=0
BENCHES=(crdt_correctness store_throughput ontology_merge replication_latency)
for arg in "$@"; do
  case "$arg" in
    release) ;;
    bench=*) IFS=, read -r -a BENCHES <<< "${arg#bench=}" ;;
    *) echo "unknown arg: $arg" >&2; exit 2 ;;
  esac
done
printf 'lane\tstatus\n' > "$OUT/status.tsv"
failed=0
run() {
  local label=$1; shift
  printf '%q ' "$@" > "$OUT/$label.command"; printf '\n' >> "$OUT/$label.command"
  if "$@" > "$OUT/$label.log" 2>&1; then
     printf '%s\tcompleted\n' "$label" >> "$OUT/status.tsv"
  else
     printf '%s\tfailed\n' "$label" >> "$OUT/status.tsv"; failed=1
  fi
}
for b in "${BENCHES[@]}"; do
  case "$b" in crdt_correctness|store_throughput|ontology_merge|replication_latency) ;;
    *) echo "unknown bench: $b" >&2; exit 2 ;;
  esac
  run "$b" cargo bench --locked -p iotadb-bench-bin --bench "$b"
done
run analytical-build cargo build --release --locked -p iotadb-bench-analytical --examples
bin="$CARGO_TARGET_DIR/release/examples"
for size in "200000 1000000" "1000000 5000000" "5000000 20000000"; do
  read -r build probe <<< "$size"
  for round in 1 2 3; do
    if (( round % 2 )); then arms=(ours hb); else arms=(hb ours); fi
    for arm in "${arms[@]}"; do
      run "join-$build-$probe-$round-$arm" "$bin/join_hash" "$arm" "$build" "$probe" 3
    done
  done
done
for round in 1 2 3; do
  if (( round % 2 )); then arms=(ours hb); else arms=(hb ours); fi
  for arm in "${arms[@]}"; do
    run "groupby-$round-$arm" "$bin/groupby_clickhouse" "$arm" 200000 200000 3
  done
  if [[ -n ${CLICKHOUSE_BIN:-} && -x $CLICKHOUSE_BIN ]]; then
    run "clickhouse-$round" bash scripts/groupby-clickhouse.sh "$CLICKHOUSE_BIN" 200000 200000
  else
    printf 'clickhouse-%s\tunavailable\n' "$round" >> "$OUT/status.tsv"
    failed=1
  fi
done
run cold-scan "$bin/cold_scan_clickhouse"
if [[ -n ${GRAPH_TRAIN_TSV:-} && -n ${GRAPH_TEST_TSV:-} ]]; then
  sha256sum "$GRAPH_TRAIN_TSV" "$GRAPH_TEST_TSV" > "$OUT/graph-fixtures.sha256"
  run graph-face "$bin/graph_face_classifier" "$GRAPH_TRAIN_TSV" "$GRAPH_TEST_TSV"
else
  printf 'graph-face\tunavailable\n' >> "$OUT/status.tsv"; failed=1
fi
# Missing archived eval specifications are not a pass.
shopt -s nullglob
specs=(eval/*.yaml eval/*.yml)
if (( ${#specs[@]} == 0 )); then printf 'evals\tunavailable\n' >> "$OUT/status.tsv"; failed=1; fi
for spec in "${specs[@]}"; do
  run "eval-$(basename "$spec")" cargo run --release --locked -p iotadb-bench-bin --bin eval-runner -- "$spec"
done
exit "$failed"
