#!/usr/bin/env bash
# Quickwit peer adapter — C1 (CONTRACTS.md). Same-box, pinned image, JSON + provenance out.
# Usage: ./run.sh [N_LINES]   (fixture generated if missing; --seed 42 deterministic)
set -euo pipefail
cd "$(dirname "$0")/.."
N=${1:-100000}
IMG=$(python3 -c "import json;print(json.load(open('upstreams.json'))['quickwit']['image'])")
SANGDB_SHA=$(cd ../../.. && git rev-parse HEAD 2>/dev/null || echo unknown)
PEER_SHA="pinned-image:${IMG}"

[ -f fixtures/logs.ndjson ] || python3 scripts/gen_logs.py --n "$N" --out fixtures/logs.ndjson
FIX_SHA=$(sha256sum fixtures/logs.ndjson | cut -d' ' -f1)

echo "[quickwit-peer] starting pinned container on :7280"
docker rm -f qw-peer >/dev/null 2>&1 || true
docker run -d --name qw-peer -p 127.0.0.1:7280:7280 "$IMG" run --all-in-one >/dev/null
trap 'docker rm -f qw-peer >/dev/null 2>&1 || true' EXIT
for i in $(seq 60); do curl -sf http://127.0.0.1:7280/health >/dev/null && break; sleep 1; done

OUT="results/log-search/quickwit-$(date -u +%Y%m%dT%H%M%SZ).json"
mkdir -p "$(dirname "$OUT")"
echo "[quickwit-peer] creating index + ingesting $N lines"
curl -s -X POST http://127.0.0.1:7280/api/v1/indexes -H 'Content-Type: application/yaml' --data-binary @quickwit/index.yaml > /dev/null
# NDJSON bulk: each line prefixed with the index id per quickwit ingest API
sed "s/^/{\"index\":\"webfold-logs\",\"record\":/" fixtures/logs.ndjson | sed 's/$/}/' \
  | curl -s -X POST "http://127.0.0.1:7280/api/v1/webfold-logs/ingest" -H 'Content-Type: application/json' --data-binary @- > /tmp/qw-ingest.json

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

python3 - "$OUT" "$N" "$FIX_SHA" "$SANGDB_SHA" "$PEER_SHA" "$RESULTS" << 'PY'
import json, sys
out, n, fix, sha, peer, results = sys.argv[1:7]
json.dump({
  "peer": "quickwit", "fixture_lines": int(n), "fixture_sha256": fix,
  "workload": "C1 log-search", "queries": json.loads(results),
  "_status": "MEASURED-PEER (sangdb side pending wire adapter — native face numbers go in sibling files)",
}, open(out, "w"), indent=1)
json.dump({"git_sha": sha, "peer_image": peer, "host": "dev-box 192.0.2.103-class", "rustc": "n/a-peer"}, open(out.replace(".json", ".provenance.json"), "w"), indent=1)
print("wrote", out)
PY
