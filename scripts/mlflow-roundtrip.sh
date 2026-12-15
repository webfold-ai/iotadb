#!/bin/sh
# Run MLflow's own Python client round trip against the tracking face, on the build box.
#
#   box-run . -- env PATH="$HOME/.cargo/bin:/usr/bin:/bin" cargo build --example mlflow_tracking
#   box-run . -- sh scripts/mlflow-roundtrip.sh [port]
#
# It needs the example binary and an mlflow venv (`.box/mlflow-venv`, created with
# `python3 -m venv .box/mlflow-venv && .box/mlflow-venv/bin/pip install mlflow`); both live in
# the box-side `.box`, which survives the mirror sync. The server runs over a scratch data
# directory there, unauthenticated on loopback, and is killed when the client exits.
set -eu
PORT="${1:-5055}"
DATA=".box/mlflow-roundtrip-data-$$"
BIN="${CARGO_TARGET_DIR:-target}/debug/examples/mlflow_tracking"
PY="${PYTHON:-.box/mlflow-venv/bin/python}"
RECEIPT=".box/mlflow-roundtrip-receipt.json"

mkdir -p "$DATA"
cleanup() {
    kill "$SERVER" 2>/dev/null || true
    find "$DATA" -mindepth 1 -delete 2>/dev/null || true
    rmdir "$DATA" 2>/dev/null || true
}
"$BIN" "$DATA" "$PORT" &
SERVER=$!
trap cleanup EXIT INT TERM
i=0
while [ "$i" -lt 100 ]; do
    if curl -s -o /dev/null "http://127.0.0.1:$PORT/api/2.0/mlflow/experiments/get-by-name?experiment_name=probe"; then
        break
    fi
    i=$((i + 1))
    sleep 0.2
done
if "$PY" scripts/mlflow-client-roundtrip.py --uri "http://127.0.0.1:$PORT" --out "$RECEIPT"; then
    RC=0
else
    RC=$?
fi
echo "----- receipt -----"
cat "$RECEIPT"
exit "$RC"
