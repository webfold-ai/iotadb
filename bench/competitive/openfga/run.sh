#!/usr/bin/env bash
# OpenFGA peer adapter — C4 (CONTRACTS.md). Same-box, pinned image, JSON + provenance out.
# Usage: ./run.sh [N_TUPLES]   (fixture generated if missing; --seed 42 deterministic)
set -euo pipefail
cd "$(dirname "$0")/.."
N=${1:-10000}
IMG=$(python3 -c "import json;print(json.load(open('upstreams.json'))['openfga']['image'])")
SANGDB_SHA=$(cd ../../.. && git rev-parse HEAD 2>/dev/null || echo unknown)
PEER_SHA="pinned-image:${IMG}"

[ -f fixtures/authz_tuples.ndjson ] || python3 scripts/gen_authz_tuples.py --n "$N" --out fixtures/authz_tuples.ndjson
FIX_SHA=$(sha256sum fixtures/authz_tuples.ndjson | cut -d' ' -f1)

echo "[openfga-peer] starting pinned container on :18080 (datastore-engine=memory — no external store needed)"
docker rm -f fga-peer >/dev/null 2>&1 || true
docker run -d --name fga-peer -p 127.0.0.1:18080:8080 "$IMG" run >/dev/null
trap 'docker rm -f fga-peer >/dev/null 2>&1 || true' EXIT
for i in $(seq 60); do curl -sf http://127.0.0.1:18080/healthz >/dev/null && break; sleep 1; done

OUT="results/authz-check/openfga-$(date -u +%Y%m%dT%H%M%SZ).json"
mkdir -p "$(dirname "$OUT")"

echo "[openfga-peer] creating store + authorization model"
STORE_ID=$(curl -s -X POST http://127.0.0.1:18080/stores -H 'Content-Type: application/json' -d '{"name":"sangdb-bench"}' | python3 -c "import json,sys;print(json.load(sys.stdin)['id'])")
MODEL_ID=$(curl -s -X POST "http://127.0.0.1:18080/stores/$STORE_ID/authorization-models" -H 'Content-Type: application/json' --data-binary @openfga/model.json | python3 -c "import json,sys;print(json.load(sys.stdin)['authorization_model_id'])")

echo "[openfga-peer] writing $N tuples (batched, 50/request — OpenFGA's per-request tuple cap)"
T0=$(date +%s.%N)
python3 - "$STORE_ID" "$MODEL_ID" << 'PY'
import json, subprocess, sys
store_id, model_id = sys.argv[1:3]
BATCH = 50
batch = []
def flush():
    if not batch:
        return
    body = json.dumps({"writes": {"tuple_keys": batch}})
    subprocess.run(
        ["curl", "-s", "-X", "POST", f"http://127.0.0.1:18080/stores/{store_id}/write",
         "-H", "Content-Type: application/json", "-d", body],
        check=True, stdout=subprocess.DEVNULL,
    )
    batch.clear()
for line in open("fixtures/authz_tuples.ndjson"):
    t = json.loads(line)
    batch.append(t)
    if len(batch) >= BATCH:
        flush()
flush()
PY
T1=$(date +%s.%N)
WRITE_WALL=$(python3 -c "print(round($T1-$T0, 3))")
echo "write wall_s: ${WRITE_WALL}"

echo "[openfga-peer] pinned check set (CONTRACTS.md C4) — planted, generator-independent ground truth"
check() {
  curl -s -X POST "http://127.0.0.1:18080/stores/$STORE_ID/check" -H 'Content-Type: application/json' \
    -d "{\"authorization_model_id\":\"$MODEL_ID\",\"tuple_key\":{\"user\":\"$1\",\"relation\":\"$2\",\"object\":\"$3\"}}" \
    | python3 -c "import json,sys;print(json.load(sys.stdin).get('allowed','ERR'))"
}
CT0=$(date +%s.%N)
DIRECT_ALLOWED=$(check "user:needle_direct" "viewer" "document:needle_doc_direct")
GROUP_ALLOWED=$(check "user:needle_indirect" "viewer" "document:needle_doc_group")
NEGATIVE_ALLOWED=$(check "user:needle_direct" "viewer" "document:needle_doc_group")
CT1=$(date +%s.%N)
CHECK_WALL=$(python3 -c "print(round(($CT1-$CT0)/3, 4))")
echo "avg check wall_s: ${CHECK_WALL} (direct=$DIRECT_ALLOWED group=$GROUP_ALLOWED negative=$NEGATIVE_ALLOWED)"

echo "[openfga-peer] list-objects (LookupResources-equivalent) for the planted transitive user"
LIST_OBJECTS=$(curl -s -X POST "http://127.0.0.1:18080/stores/$STORE_ID/list-objects" -H 'Content-Type: application/json' \
  -d "{\"authorization_model_id\":\"$MODEL_ID\",\"user\":\"user:needle_indirect\",\"relation\":\"viewer\",\"type\":\"document\"}")

python3 - "$OUT" "$N" "$FIX_SHA" "$SANGDB_SHA" "$PEER_SHA" "$WRITE_WALL" "$CHECK_WALL" "$DIRECT_ALLOWED" "$GROUP_ALLOWED" "$NEGATIVE_ALLOWED" "$LIST_OBJECTS" << 'PY'
import json, sys
out, n, fix, sha, peer, write_wall, check_wall, direct, group, negative, list_objects = sys.argv[1:12]
json.dump({
  "peer": "openfga", "fixture_tuples": int(n) + 3, "fixture_sha256": fix,
  "workload": "C4 authz-check",
  "write_wall_s": float(write_wall),
  "avg_check_wall_s": float(check_wall),
  "checks": {
    "direct_grant": {"expect": True, "got": direct == "True"},
    "group_transitive_grant": {"expect": True, "got": group == "True"},
    "negative": {"expect": False, "got": negative == "True"},
  },
  "list_objects_for_needle_indirect": json.loads(list_objects),
  "_status": "MEASURED-PEER (sangdb side pending native harness — needs a `sang` binary build; sangdb's own edge-face Check/Write/Expand/objects_of API already exists in src/client.rs + src/ontology/relationships.rs, unlike C1/C2 this is a build gap, not a missing native face)",
}, open(out, "w"), indent=1)
json.dump({"git_sha": sha, "peer_image": peer, "method": "same-box docker, datastore-engine=memory"}, open(out.replace(".json", ".provenance.json"), "w"), indent=1)
print("wrote", out)
PY
