#!/usr/bin/env bash
# R2: malformed input is fail-loud 400, prefix-ACK semantics (CONTRACTS.md C3-R2).
# Lines before the malformed one are ingested; the bad line and everything
# after is refused — no partial state across the bad line.
set -uo pipefail
WIRE="${WIRE_URL:-http://127.0.0.1:8096}"
PASS=0; FAIL=0
ok()   { echo "  PASS: $1"; PASS=$((PASS+1)); }
fail() { echo "  FAIL: $1"; FAIL=$((FAIL+1)); }

echo "== R2: malformed input is fail-loud with prefix-ACK =="
# Unique-per-run marker avoids the split-token false negative: a hyphen-
# separated marker ("good-1") tokenizes into [good, 1], so searching for the
# plain "good" would match an unrelated hit from another batch's tokens.
MARKER="R2fix-$(date +%s%N)A"

cat > /tmp/r2-batch.ndjson <<BATCH
{"ts":"2024-09-29T00:00:00.000Z","level":"info","service":"api","msg":"$MARKER"}
{"ts":"2024-09-29T00:00:01.000Z","level":"info","service":"api","msg":"$MARKER"}
NOT VALID JSON AT ALL
{"ts":"2024-09-29T00:00:02.000Z","level":"info","service":"api","msg":"$MARKER"}
{"ts":"2024-09-29T00:00:03.000Z","level":"info","service":"api","msg":"$MARKER"}
BATCH

H0=$(curl -s -X POST "$WIRE/qw/api/v1/webfold-logs/search" -H 'Content-Type: application/json' \
   -d "{\"query\":\"$MARKER\",\"max_hits\":0}" \
   | python3 -c "import json,sys;print(json.load(sys.stdin)['num_hits'])")
RESP=$(curl -s -o /tmp/r2-resp.json -w "%{http_code}" \
   -X POST --data-binary @/tmp/r2-batch.ndjson "$WIRE/qw/api/v1/webfold-logs/ingest")

[ "$RESP" = "400" ] && ok "batch with malformed middle line returns 400 (HTTP $RESP)" \
                   || fail "expected 400, got $RESP"

ERR=$(python3 -c "import json;print(json.load(open('/tmp/r2-resp.json')).get('error',''))")
echo "$ERR" | grep -q "bad ndjson line" \
   && ok "error body cites parse failure (\"$ERR\")" \
   || fail "error body unexpected: $ERR"

H1=$(curl -s -X POST "$WIRE/qw/api/v1/webfold-logs/search" -H 'Content-Type: application/json' \
   -d "{\"query\":\"$MARKER\",\"max_hits\":0}" \
   | python3 -c "import json,sys;print(json.load(sys.stdin)['num_hits'])")
ADDED=$((H1 - H0))
[ "$ADDED" -eq 1 ] \
   && ok "prefix-ACK semantics: 1 line before the malformed one ingested, bad line + everything after refused (added=$ADDED)" \
   || fail "expected +1, got +$ADDED"

echo "== RESULT: $PASS pass / $FAIL fail"
[ "$FAIL" -eq 0 ]
