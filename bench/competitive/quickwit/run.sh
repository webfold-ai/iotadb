#!/usr/bin/env bash
# Quickwit peer adapter — C1 (CONTRACTS.md). Same-box, pinned image, JSON + provenance out.
# Usage: ./run.sh [N_LINES]   (fixture generated if missing; --seed 42 deterministic)
set -euo pipefail
cd "$(dirname "$0")/.."
N=${1:-100000}
IMG=$(python3 -c "import json;print(json.load(open('upstreams.json'))['quickwit']['image'])")
IOTADB_SHA=$(cd ../../.. && git rev-parse HEAD 2>/dev/null || echo unknown)
PEER_SHA="pinned-image:${IMG}"

[ -f fixtures/logs.ndjson ] || python3 scripts/gen_logs.py --n "$N" --out fixtures/logs.ndjson
FIX_SHA=$(sha256sum fixtures/logs.ndjson | cut -d' ' -f1)

echo "[quickwit-peer] starting pinned container on :7280"
docker rm -f qw-peer >/dev/null 2>&1 || true
docker run -d --name qw-peer -p 127.0.0.1:7280:7280 "$IMG" run >/dev/null
trap 'docker rm -f qw-peer >/dev/null 2>&1 || true' EXIT
for i in $(seq 60); do curl -sf http://127.0.0.1:7280/health/livez >/dev/null && break; sleep 1; done

OUT="results/log-search/quickwit-$(date -u +%Y%m%dT%H%M%SZ).json"
mkdir -p "$(dirname "$OUT")"
echo "[quickwit-peer] creating index + ingesting $N lines"
curl -s -X POST http://127.0.0.1:7280/api/v1/indexes -H 'Content-Type: application/yaml' --data-binary @quickwit/index.yaml > /dev/null
# NDJSON bulk: each line prefixed with the index id per quickwit ingest API
T0=$(date +%s.%N)
# Quickwit ingest API content_length_limit ~10.5MB (node config) — chunk to <=8MB.
python3 - "$N" << 'PYGEN'
import sys
n = int(sys.argv[1])
CHUNK_BYTES = 8 * 1024 * 1024
chunk, chunk_n, chunk_i = [], 0, 0
size = 0
for i, line in enumerate(open("fixtures/logs.ndjson")):
    if i >= n: break
    # PLAIN NDJSON — the {"index","record"} wrapper form is accepted by the
    # ingest API (num_docs_for_processing ACK) and then EVERY doc fails the
    # doc mapper ("timestamp field is required") — accept-then-fail, recorded
    # in FAILURE-LEDGER as a peer-side C3 finding.
    rec = line
    if size + len(rec) > CHUNK_BYTES and chunk:
        open(f"/tmp/qw-bulk-{chunk_i}.json", "w").write("".join(chunk))
        chunk_i += 1; chunk, size = [], 0
    chunk.append(rec); size += len(rec)
if chunk:
    open(f"/tmp/qw-bulk-{chunk_i}.json", "w").write("".join(chunk))
    chunk_i += 1
print(chunk_i)
PYGEN
T0=$(date +%s.%N)
for f in /tmp/qw-bulk-*.json; do
  curl -s -X POST "http://127.0.0.1:7280/api/v1/webfold-logs/ingest" -H 'Content-Type: application/json' --data-binary @"$f" > /tmp/qw-ingest-part.json
  grep -q '"num_docs_for_processing"' /tmp/qw-ingest-part.json || { echo "INGEST FAILED at $f: $(head -c 200 /tmp/qw-ingest-part.json)"; exit 1; }
done
T1=$(date +%s.%N)
python3 -c "print('ingest wall_s:', round($T1-$T0, 3))"
T1=$(date +%s.%N)
python3 -c "print('ingest wall_s:', round($T1-$T0, 3))"
# C3/R1: quickwit's commit is the durability boundary — wait for the index commit
# (default commit_timeout_s=60? check index.yaml) then record how many of the ACKed
# lines are searchable; unindexed-but-ACKed docs are the expected loss vs iotadb Log.

# C3/R1 second datapoint: Quickwit's ingest-ACK is the INGEST-QUEUE ack, not the
# searchable ack — the indexer commits on a timer (default commit_timeout_s=60).
# Poll until the first pinned query is non-zero and RECORD the delay (mirrors the
# VM visibility measurement; iotadb Log ACK = per-record, synchronous-visible).
CT0=$(date +%s.%N)
for i in $(seq 120); do
  H=$(curl -s -X POST http://127.0.0.1:7280/api/v1/webfold-logs/search -H 'Content-Type: application/json' -d '{"query":"level:error","max_hits":0}' | python3 -c "import json,sys;print(json.load(sys.stdin).get('num_hits',0))" 2>/dev/null || echo 0)
  [ "$H" -gt 0 ] 2>/dev/null && break
  sleep 1
done
CT1=$(date +%s.%N)
COMMIT_DELAY=$(python3 -c "print(round($CT1-$CT0, 1))")
echo "searchable-after-ingest delay (commit boundary): ${COMMIT_DELAY}s"
echo "[quickwit-peer] pinned query set (CONTRACTS.md C1)"
echo '{"queries":[
 {"q":"level:error","name":"level_error"},
 {"q":"level:error AND service:billing","name":"level_error_billing"},
 {"q":"service:webfold AND level:warn","name":"webfold_warn"}
]}' > /tmp/qw-queries.json

RESULTS="{}"
for q in level:error "level:error AND service:billing" "service:webfold AND level:warn"; do
  HITS=$(curl -s -X POST http://127.0.0.1:7280/api/v1/webfold-logs/search \
    -H 'Content-Type: application/json' \
    -d "{\"query\":\"$q\",\"max_hits\":0}" | python3 -c "import json,sys;print(json.load(sys.stdin).get('num_hits','ERR'))")
  RESULTS=$(python3 -c "import json;r=json.loads('$RESULTS');r['''$(echo $q)''']={'num_hits':'$HITS'};print(json.dumps(r))")
done

python3 - "$OUT" "$N" "$FIX_SHA" "$IOTADB_SHA" "$PEER_SHA" "$RESULTS" "$COMMIT_DELAY" << 'PY'
import json, sys
out, n, fix, sha, peer, results, commit_delay = sys.argv[1:8]
json.dump({
  "peer": "quickwit", "fixture_lines": int(n), "fixture_sha256": fix,
  "workload": "C1 log-search",
  "searchable_after_ingest_delay_s": float(commit_delay),
  "queries": json.loads(results),
  "_status": "MEASURED-PEER (iotadb side pending wire adapter — native face numbers go in sibling files)",
}, open(out, "w"), indent=1)
json.dump({"git_sha": sha, "peer_image": peer, "host": "dev-box 192.0.2.103-class", "rustc": "n/a-peer"}, open(out.replace(".json", ".provenance.json"), "w"), indent=1)
print("wrote", out)
PY
