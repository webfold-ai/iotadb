#!/usr/bin/env bash
# Lakekeeper peer adapter — C5 (CONTRACTS.md). Unlike quickwit/victoriametrics (single
# `docker run`), this brings up docker-compose.yml (postgres + localstack S3 + lakekeeper +
# migrate), bootstraps the catalog, creates a warehouse, then drives namespace/table CRUD +
# one optimistic-concurrency commit-conflict check (R6) over the real Iceberg REST API.
# Usage: ./run.sh [N_NAMESPACES]   (fixture generated if missing; --seed 42 deterministic)
set -euo pipefail
cd "$(dirname "$0")/.."
N=${1:-50}
IMG=$(python3 -c "import json;print(json.load(open('upstreams.json'))['lakekeeper']['image'])")
IOTADB_SHA=$(cd ../../.. && git rev-parse HEAD 2>/dev/null || echo unknown)
PEER_SHA="pinned-image:${IMG}"

[ -f fixtures/catalog_ops.ndjson ] || python3 scripts/gen_catalog_ops.py --n "$N" --out fixtures/catalog_ops.ndjson
FIX_SHA=$(sha256sum fixtures/catalog_ops.ndjson | cut -d' ' -f1)

echo "[lakekeeper-peer] bringing up postgres + localstack S3 + lakekeeper (docker compose)"
docker compose -f lakekeeper/docker-compose.yml down -v >/dev/null 2>&1 || true
docker compose -f lakekeeper/docker-compose.yml up -d >/dev/null
trap 'docker compose -f lakekeeper/docker-compose.yml down -v >/dev/null 2>&1 || true' EXIT
for i in $(seq 60); do curl -sf http://127.0.0.1:8181/health >/dev/null 2>&1 && break; sleep 1; done

OUT="results/catalog-ops/lakekeeper-$(date -u +%Y%m%dT%H%M%SZ).json"
mkdir -p "$(dirname "$OUT")"

echo "[lakekeeper-peer] bootstrap + bucket + warehouse"
curl -s -X POST http://127.0.0.1:8181/management/v1/bootstrap -H 'Content-Type: application/json' -d '{"accept-terms-of-use": true}' >/dev/null
python3 -c "
import boto3
s3 = boto3.client('s3', endpoint_url='http://127.0.0.1:4566', region_name='us-east-1',
                   aws_access_key_id='minio-root-user', aws_secret_access_key='minio-root-password')
s3.create_bucket(Bucket='bench-warehouse')
"
WAREHOUSE_ID=$(curl -s -X POST http://127.0.0.1:8181/management/v1/warehouse -H 'Content-Type: application/json' -d '{
  "warehouse-name": "bench",
  "storage-profile": {"type":"s3","bucket":"bench-warehouse","region":"us-east-1","endpoint":"http://s3:4566","path-style-access":true,"flavor":"minio","sts-enabled":false},
  "storage-credential": {"type":"s3","credential-type":"access-key","aws-access-key-id":"minio-root-user","aws-secret-access-key":"minio-root-password"}
}' | python3 -c "import json,sys;print(json.load(sys.stdin)['warehouse-id'])")
echo "warehouse: $WAREHOUSE_ID"

echo "[lakekeeper-peer] creating $N namespaces + 1 table each (timed)"
T0=$(date +%s.%N)
python3 - "$WAREHOUSE_ID" << 'PY'
import json, subprocess, sys
wid = sys.argv[1]
base = f"http://127.0.0.1:8181/catalog/v1/{wid}"
for line in open("fixtures/catalog_ops.ndjson"):
    op = json.loads(line)
    ns, table = op["namespace"], op["table"]
    subprocess.run(["curl", "-s", "-X", "POST", f"{base}/namespaces", "-H", "Content-Type: application/json",
                     "-d", json.dumps({"namespace": [ns]})], check=True, stdout=subprocess.DEVNULL)
    body = json.dumps({
        "name": table,
        "schema": {"type": "struct", "fields": [
            {"id": 1, "name": "id", "type": "long", "required": True},
            {"id": 2, "name": "data", "type": "string", "required": False},
        ]},
    })
    subprocess.run(["curl", "-s", "-X", "POST", f"{base}/namespaces/{ns}/tables", "-H", "Content-Type: application/json",
                     "-d", body], check=True, stdout=subprocess.DEVNULL)
PY
T1=$(date +%s.%N)
CREATE_WALL=$(python3 -c "print(round($T1-$T0, 3))")
echo "namespace+table create wall_s: ${CREATE_WALL} ($N namespaces)"

FIRST_NS=$(python3 -c "import json;print(json.loads(open('fixtures/catalog_ops.ndjson').readline())['namespace'])")
echo "[lakekeeper-peer] load-table round-trip on $FIRST_NS/t0"
LOAD_OK=$(curl -s "http://127.0.0.1:8181/catalog/v1/$WAREHOUSE_ID/namespaces/$FIRST_NS/tables/t0" | python3 -c "import json,sys;d=json.load(sys.stdin);print('metadata-location' in d)")

echo "[lakekeeper-peer] R6: optimistic-concurrency commit conflict (stale assert-last-assigned-field-id)"
curl -s -X POST "http://127.0.0.1:8181/catalog/v1/$WAREHOUSE_ID/namespaces/$FIRST_NS/tables/t0" -H 'Content-Type: application/json' -d '{
  "requirements": [{"type": "assert-last-assigned-field-id", "last-assigned-field-id": 2}],
  "updates": [{"action": "add-schema", "schema": {"type":"struct","schema-id":1,"fields":[{"id":1,"name":"id","required":true,"type":"long"},{"id":2,"name":"data","required":false,"type":"string"},{"id":3,"name":"extra","required":false,"type":"string"}]}, "last-column-id": 3}, {"action":"set-current-schema","schema-id":-1}]
}' >/dev/null
CONFLICT_STATUS=$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:8181/catalog/v1/$WAREHOUSE_ID/namespaces/$FIRST_NS/tables/t0" -H 'Content-Type: application/json' -d '{
  "requirements": [{"type": "assert-last-assigned-field-id", "last-assigned-field-id": 2}],
  "updates": [{"action": "set-properties", "updates": {"bench":"stale-retry"}}]
}')
echo "stale-commit retry status: $CONFLICT_STATUS (expect 409)"

python3 - "$OUT" "$N" "$FIX_SHA" "$IOTADB_SHA" "$PEER_SHA" "$CREATE_WALL" "$LOAD_OK" "$CONFLICT_STATUS" << 'PY'
import json, sys
out, n, fix, sha, peer, create_wall, load_ok, conflict_status = sys.argv[1:9]
json.dump({
  "peer": "lakekeeper", "fixture_namespaces": int(n), "fixture_sha256": fix,
  "workload": "C5 catalog-ops",
  "namespace_and_table_create_wall_s": float(create_wall),
  "load_table_round_trip_ok": load_ok == "True",
  "r6_stale_commit_conflict_status": int(conflict_status),
  "r6_expected_status": 409,
  "_status": "MEASURED-PEER-ONLY (no iotadb native catalog face exists — see CONTRACTS.md C5 and lib.rs's row-face 'iceberg' entry, which is aspirational/unimplemented; this is a capability-gap reference contract, not a parity claim)",
}, open(out, "w"), indent=1)
json.dump({"git_sha": sha, "peer_image": peer, "method": "docker compose: postgres 17 + localstack:3.0 S3 + lakekeeper v0.13.6"}, open(out.replace(".json", ".provenance.json"), "w"), indent=1)
print("wrote", out)
PY
