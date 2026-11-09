#!/usr/bin/env bash
# runner.sh — execute the fireshose queue with the existing webfold capture
# command. This is the simplest possible execution model: one webfold
# capture call per fetch task. The resolve + write tasks are deferred to
# webfold-dag (the substrate).
#
# Usage:  ./runner.sh queue.jsonl [--parallel N] [--limit N] [--out out.warc.gz]
set -euo pipefail
QUEUE="${1:-queue.jsonl}"
PARALLEL="${2:-8}"
LIMIT="${3:-0}"

if [ ! -f "$QUEUE" ]; then
    echo "queue file not found: $QUEUE" >&2
    exit 1
fi
WEBFOLD="${WEBFOLD:-/home/user/.cache/cargo-target/release/webfold}"

# Filter to fetch tasks only (extract/resolve/write are DAG-managed)
FETCHES=$(grep '"type":"fetch"' "$QUEUE" | head ${LIMIT:-999999} | jq -r '.url + " " + .id')

echo "fireshose runner: $(echo "$FETCHES" | wc -l) fetch tasks, parallel=$PARALLEL, webfold=$WEBFOLD"

i=0
echo "$FETCHES" | while read -r url taskid; do
    out="fireshose/$(echo "$taskid" | tr ':' '_').warc.gz"
    mkdir -p fireshose
    echo "[$taskid] $url"
    "$WEBFOLD" capture "$url" -o "$out" --backend native --no-gzip || echo "  FAILED: $taskid"
    i=$((i+1))
done
