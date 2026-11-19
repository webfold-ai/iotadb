#!/usr/bin/env bash
# CONTRACTS.md C3 lanes R3 (idempotency), R4 (storage-pressure surfacing),
# R5 (concurrency) — measured against the wire adapter, honestly.
set -uo pipefail
WIRE="${WIRE_URL:-http://127.0.0.1:8096}"
PASS=0; FAIL=0
ok()   { echo "  PASS: $1"; PASS=$((PASS+1)); }
fail() { echo "  FAIL: $1"; FAIL=$((FAIL+1)); }

echo "== R3: duplicate re-ingest is idempotent =="
H1=$(curl -s -X POST "$WIRE/qw/api/v1/webfold-logs/search" -H 'Content-Type: application/json' -d '{"query":"level:error","max_hits":0}' | python3 -c "import json,sys;print(json.load(sys.stdin)['num_hits'])")
head -5000 fixtures/logs.ndjson > /tmp/r3-dup.ndjson
curl -s -X POST --data-binary @/tmp/r3-dup.ndjson "$WIRE/qw/api/v1/webfold-logs/ingest" > /dev/null
curl -s -X POST --data-binary @/tmp/r3-dup.ndjson "$WIRE/qw/api/v1/webfold-logs/ingest" > /dev/null
H2=$(curl -s -X POST "$WIRE/qw/api/v1/webfold-logs/search" -H 'Content-Type: application/json' -d '{"query":"level:error","max_hits":0}' | python3 -c "import json,sys;print(json.load(sys.stdin)['num_hits'])")
ADDED=$((H2 - H1))
# 5000 lines => 200 expected error-level lines; exact idempotency = exactly that, once
if [ "$ADDED" -eq 0 ]; then ok "re-ingest of 5000 already-ingested lines added 0 (idempotent, got $ADDED)"; else fail "re-ingest added $ADDED hits (expected 0 — duplicates are being double-counted)"; fi

echo "== R4: seal failure surfaces on /healthz (never silent) =="
# Unwritable seal dir: the server still serves reads+ingest but the seal FAILS —
# and the failure MUST be counted + exposed on /healthz (durability: degraded),
# never eprintln-and-forget. Dir stays 500 through the ingest (that's the point).
mkdir -p /tmp/wire-r4-probe && chmod 500 /tmp/wire-r4-probe
(SANGDB_WIRE_DIR=/tmp/wire-r4-probe BIND=127.0.0.1:8097 nohup ~/.cache/cargo-target/release/sangdb-telemetry-wire > /tmp/wire-r4.log 2>&1 &)
sleep 2
head -100 fixtures/logs.ndjson > /tmp/r4-line.ndjson
curl -s -X POST --data-binary @/tmp/r4-line.ndjson http://127.0.0.1:8097/qw/api/v1/webfold-logs/ingest > /dev/null
sleep 1.5
WIREH=$(curl -s http://127.0.0.1:8097/healthz)
echo "$WIREH" | grep -q '"seal_errors":[1-9]' && ok "seal errors counted + exposed on /healthz ($WIREH)" || fail "seal errors not surfaced: $WIREH"
for p in $(pgrep -f 'telemetr[y]-wire'); do grep -q 8097 /proc/$p/environ 2>/dev/null && kill -9 $p; done
chmod 755 /tmp/wire-r4-probe 2>/dev/null

echo "== R5: concurrent ingest + search (10 parallel workers) =="
for i in $(seq 10); do
  (curl -s -X POST --data-binary @/tmp/r3-dup.ndjson "$WIRE/qw/api/v1/webfold-logs/ingest" > /dev/null) &
done
ERRS=0
for i in $(seq 50); do
  C=$(curl -s -o /dev/null -w "%{http_code}" -X POST "$WIRE/qw/api/v1/webfold-logs/search" -H 'Content-Type: application/json' -d '{"query":"level:error","max_hits":1}')
  [ "$C" != "200" ] && ERRS=$((ERRS+1))
done
wait
if [ "$ERRS" -eq 0 ]; then ok "50 concurrent searches, zero errors under 10 parallel ingests"; else fail "$ERRS/50 concurrent searches errored"; fi

echo "== RESULT: $PASS pass / $FAIL fail"
[ "$FAIL" -eq 0 ]
