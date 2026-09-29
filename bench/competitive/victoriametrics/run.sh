#!/usr/bin/env bash
# VictoriaMetrics peer adapter — C2 (CONTRACTS.md). Same-box, pinned image.
set -euo pipefail
cd "$(dirname "$0")/.."
HOURS=${1:-24}
IMG=$(python3 -c "import json;print(json.load(open('upstreams.json'))['victoriametrics']['image'])")
SANGDB_SHA=$(cd ../../.. && git rev-parse HEAD 2>/dev/null || echo unknown)

[ -f fixtures/metrics.prom ] || python3 scripts/gen_metrics.py --hours "$HOURS" --out fixtures/metrics.prom
FIX_SHA=$(sha256sum fixtures/metrics.prom | cut -d' ' -f1)

echo "[vm-peer] starting pinned container on :8428"
docker rm -f vm-peer >/dev/null 2>&1 || true
docker run -d --name vm-peer -p 127.0.0.1:8428:8428 "$IMG" \
  -storageDataPath=/vm-data -retentionPeriod=100y -search.latencyOffset=0s -inmemoryDataFlushInterval=200ms >/dev/null
trap 'docker rm -f vm-peer >/dev/null 2>&1 || true' EXIT
for i in $(seq 60); do curl -sf http://127.0.0.1:8428/health >/dev/null && break; sleep 1; done

OUT="results/metrics-agg/victoriametrics-$(date -u +%Y%m%dT%H%M%SZ).json"
mkdir -p "$(dirname "$OUT")"

echo "[vm-peer] importing fixture (line protocol — remote_write protobuf is CONTRACTS.md's pinned limitation)"
T0=$(date +%s.%N)
curl -s -X POST --data-binary @fixtures/metrics.prom http://127.0.0.1:8428/api/v1/import/prometheus > /tmp/vm-import.json
T1=$(date +%s.%N)
python3 -c "print('import wall_s:', round($T1-$T0, 3))"
# C3/R1 ACK-boundary finding (2026-09-29, first live run): VM's import 204 does NOT
# mean query-visible — in-memory parts flush on a tick (default 5s). Poll until the
# first series is visible and RECORD the visibility delay; this delay is exactly the
# durability difference CONTRACTS.md C3 predicts between VM's throughput design and
# sangdb's per-record Log ACK.
VIS_T0=$(date +%s.%N)
for i in $(seq 100); do
  N=$(curl -s "http://127.0.0.1:8428/api/v1/series?match%5B%5D=%7Bservice%3D%22api%22%7D&start=1727600000&end=1727700000" | python3 -c "import json,sys;print(len(json.load(sys.stdin).get('data',[])))" 2>/dev/null || echo 0)
  [ "$N" -gt 0 ] && break
  sleep 0.1
done
VIS_T1=$(date +%s.%N)
VIS_DELAY=$(python3 -c "print(round($VIS_T1-$VIS_T0, 2))")
echo "series-visible delay after import-204: ${VIS_DELAY}s"
# Second, separate measurement: INSTANT /api/v1/query visibility (index
# propagation) — empirically LONGER than series-visibility even with
# latencyOffset=0s + 200ms flush (first measured run: ~3s vs ~2s).
QT0=$(date +%s.%N)
for i in $(seq 300); do
  G=$(curl -s -G --data-urlencode "query=requests_total" --data-urlencode "time=$QTIME" http://127.0.0.1:8428/api/v1/query | python3 -c "import json,sys;print(len(json.load(sys.stdin).get('data',{}).get('result',[])))" 2>/dev/null || echo 0)
  [ "$G" -gt 0 ] && break
  sleep 0.1
done
QT1=$(date +%s.%N)
QVIS_DELAY=$(python3 -c "print(round($QT1-$QT0, 2))")
echo "instant-query-visible delay after import-204: ${QVIS_DELAY}s"

echo "[vm-peer] pinned query set (CONTRACTS.md C2) — instant queries pinned INSIDE the fixture window"
# Fixture timestamps are synthetic (fixed epoch, 2024) — an instant query without
# time evaluates at wall-clock now and returns 0 groups. First run caught exactly
# this; time=<fixture end> is the corrected, pinned methodology.
QTIME=$(( 1727600000 + HOURS*3600 ))
RESULTS="{}"
for Q in 'sum(rate(requests_total[5m]))by(service)' 'max_over_time(latency_ms[1h])'; do
  R=$(curl -s -G --data-urlencode "query=$Q" --data-urlencode "time=$QTIME" http://127.0.0.1:8428/api/v1/query | python3 -c "
import json,sys
d=json.load(sys.stdin)
r=d.get('data',{}).get('result',[])
print(json.dumps({'groups': len(r), 'values_sample': [x.get('value') for x in r[:8]]}))")
  RESULTS=$(python3 -c "import json,sys;r=json.loads('''$RESULTS''');r['''$Q''']=json.loads('''$R''');print(json.dumps(r))")
done

python3 - "$OUT" "$HOURS" "$FIX_SHA" "$SANGDB_SHA" "$IMG" "$RESULTS" "$VIS_DELAY" "$QVIS_DELAY" << 'PY'
import json, sys
out, hours, fix, sha, img, results, vis_delay, qvis_delay = sys.argv[1:9]
json.dump({
  "peer": "victoriametrics-single-node", "fixture_hours": int(hours), "fixture_sha256": fix,
  "workload": "C2 metrics-agg",
  "ack_visibility_delay_s": float(vis_delay),
  "instant_query_visibility_delay_s": float(qvis_delay),
  "queries": json.loads(results),
  "_status": "MEASURED-PEER (sangdb side pending wire adapter + column-face time-bucket fold harness)",
}, open(out, "w"), indent=1)
json.dump({"git_sha": sha, "peer_image": img, "method": "same-box docker, line-protocol import"}, open(out.replace(".json", ".provenance.json"), "w"), indent=1)
print("wrote", out)
PY
