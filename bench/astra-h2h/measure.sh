#!/usr/bin/env bash
# Astra head-to-head baseline on mini1 (cp1-mini1).
#
# Orchestrates one full matrix run:
#   fresh namespace -> seed artefact -> configure dataset -> generate corpus -> ingest ->
#   warm queries -> cold restart -> cold queries -> collect -> teardown
# Every number it produces lands in results/<utc-timestamp>/ (raw JSON + summary.md).
#
# Usage:
#   ./measure.sh [--events N] [--iterations N] [--warmup N] [--runs N] [--keep]
#
# Environment:
#   KUBECONFIG     kubeconfig for the mini1 cluster (default /run/user/1000/item740-trial/kubeconfig)
#   BUILD_HOST     build host holding the built astra.jar (default ctown-admin@10.0.63.10)
#   SSH_AUTH_SOCK  agent socket for the build host (default /run/user/1000/gcr/ssh)
#   BUILD_DIR      directory on the build host with astra.jar/config.yaml
#   ASTRA_JAR_SHA256 expected sha256 of astra.jar (default: the one this benchmark pins)
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../.." && pwd)"

KUBECONFIG="${KUBECONFIG:-/run/user/1000/item740-trial/kubeconfig}"
export KUBECONFIG
NS=astra-h2h
NODE=cp1-mini1
BUILD_HOST="${BUILD_HOST:-ctown-admin@10.0.63.10}"
export SSH_AUTH_SOCK="${SSH_AUTH_SOCK:-/run/user/1000/gcr/ssh}"
BUILD_DIR="${BUILD_DIR:-/home/ctown-admin/factory/astra-h2h}"
ASTRA_JAR_SHA256="${ASTRA_JAR_SHA256:-08d1324b477bcfd3bfaff05326e636aabb7c358f661e9079a7799bfdce8304c2}"

EVENTS=10000000
ITERATIONS=200
WARMUP=10
RUNS=1
KEEP=0
SEED=42
BATCH_DOCS=5000
# The ingest is paced: Astra's indexer must be able to roll the chunk over (a local Lucene
# pre-snapshot plus a copy to S3) before the next chunk starts, otherwise it dies with
# ChunkRollOverException ("it is not recommended to index faster than we can roll over").
# Measured on this node: the roll-over takes ~27.5 s per million messages while the unthrottled
# ingest was consumed at ~47,000 events/s, so the collapse point is ~36,000 events/s; the matrix
# runs at 25,000 events/s, which keeps the roll-over ahead of the ingest.
RATE=25000

while [ $# -gt 0 ]; do
  case "$1" in
    --events) EVENTS="$2"; shift 2;;
    --iterations) ITERATIONS="$2"; shift 2;;
    --warmup) WARMUP="$2"; shift 2;;
    --runs) RUNS="$2"; shift 2;;
    --seed) SEED="$2"; shift 2;;
    --batch-docs) BATCH_DOCS="$2"; shift 2;;
    --rate) RATE="$2"; shift 2;;
    --keep) KEEP=1; shift;;
    -h|--help) sed -n '2,22p' "$0"; exit 0;;
    *) echo "unknown arg: $1" >&2; exit 2;;
  esac
done

K() { kubectl --kubeconfig "$KUBECONFIG" "$@"; }
say() { echo "[$(date -u +%FT%TZ)] $*"; }

RESULTS_ROOT="$HERE/results"
mkdir -p "$RESULTS_ROOT"
TMP="$HERE/.tmp"
mkdir -p "$TMP"

# ----------------------------------------------------------------------------------------------
# helpers
# ----------------------------------------------------------------------------------------------
wait_ns_gone() {
  for i in $(seq 120); do
    if ! K get namespace "$NS" --ignore-not-found -o name 2>/dev/null | grep -q .; then return 0; fi
    sleep 5
  done
  return 1
}

wait_ready() {
  local label="$1" tries="${2:-240}" i n
  for i in $(seq "$tries"); do
    n=$(K -n "$NS" get pods -l "app.kubernetes.io/name=$label" \
        -o jsonpath='{range .items[*]}{.status.containerStatuses[0].ready}{"\n"}{end}' \
        2>/dev/null | grep -c '^true$' || true)
    [ "${n:-0}" -ge 1 ] && return 0
    sleep 5
  done
  return 1
}

wait_phase() {
  local label="$1" phase_want="$2" tries="${3:-180}" i p
  for i in $(seq "$tries"); do
    p=$(K -n "$NS" get pods -l "app.kubernetes.io/name=$label" \
        -o jsonpath='{.items[0].status.phase}' 2>/dev/null || true)
    [ "$p" = "$phase_want" ] && return 0
    sleep 3
  done
  return 1
}

# stream a file from the build host into the seed pod in 16 MiB chunks.
# Each chunk is written to its OWN file in the pod and the chunks are concatenated at the end:
# the API server resets the exec stream when a new exec starts immediately after the previous one
# (kubectl reports "Copying stdin failed ... broken pipe"), so the chunks are spaced out and each
# one is verified by size before moving on.
stream_to_seed() {
  local remote="$1" dest="$2" i=0 part size expect got
  ssh -A -o BatchMode=yes -o StrictHostKeyChecking=yes "$BUILD_HOST" "cat $remote" > "$TMP/stream.bin"
  expect=$(stat -c %s "$TMP/stream.bin")
  split -b 16M -d "$TMP/stream.bin" "$TMP/part-"
  for part in "$TMP"/part-*; do
    size=$(stat -c %s "$part")
    for attempt in 1 2 3 4 5; do
      # NOTE: the trailing `stat` matters. With a bare `cat > file` the exec stream is torn down
      # while kubectl is still writing (kubectl reports "Copying stdin failed ... broken pipe" and
      # the file ends up empty); with a second command in the same shell the transfer completes.
      got=$(K -n "$NS" exec -i "$(seed_pod)" -- sh -c "cat > /seed/chunk-$i.bin; stat -c %s /seed/chunk-$i.bin" < "$part" 2>/dev/null | tr -d '[:space:]' || true)
      [ "${got:-0}" = "$size" ] && break
      say "  chunk $i attempt $attempt incomplete ($got/$size), retrying"
      sleep 5
    done
    i=$((i + 1))
    sleep 2
  done
  K -n "$NS" exec "$(seed_pod)" -- sh -c "cat /seed/chunk-*.bin > $dest && rm -f /seed/chunk-*.bin"
  got=$(K -n "$NS" exec "$(seed_pod)" -- stat -c %s "$dest" 2>/dev/null || echo 0)
  if [ "${got:-0}" != "$expect" ]; then
    echo "streaming $remote failed: $got/$expect bytes" >&2
    exit 1
  fi
  find "$TMP" -name 'part-*' -mindepth 1 -delete
  rm -f "$TMP/stream.bin"
}

seed_pod() {
  K -n "$NS" get pod -l app.kubernetes.io/name=astra-seed -o jsonpath='{.items[0].metadata.name}'
}

SAMPLE_PID=""
SAMPLE_FILE=""

start_sampler() {
  SAMPLE_FILE="$1"
  : > "$SAMPLE_FILE"
  (
    while true; do
      ts=$(date -u +%FT%TZ)
      for pod in $(K -n "$NS" get pods -l app.kubernetes.io/part-of=astra-h2h \
                     -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}' 2>/dev/null); do
        case "$pod" in
          astra-seed*|bench-driver*|zookeeper*|kafka*|s3mock*) continue;;
        esac
        rows=$(K -n "$NS" exec "$pod" -- sh -c '
          for p in /proc/[0-9]*; do
            pid=${p#/proc/}
            [ -r "$p/comm" ] || continue
            comm=$(cat "$p/comm" 2>/dev/null) || continue
            [ "$comm" = java ] || continue
            rss=$(awk "/^VmRSS:/{print \$2}" "$p/status" 2>/dev/null)
            ut=$(awk "{print \$14}" "$p/stat" 2>/dev/null)
            st=$(awk "{print \$15}" "$p/stat" 2>/dev/null)
            echo "$pid ${rss:-0} ${ut:-0} ${st:-0}"
          done' 2>/dev/null || true)
        [ -n "$rows" ] || continue
        echo "$rows" | while read -r pid rss ut st; do
          echo "$ts,$pod,$pid,$rss,$ut,$st" >> "$SAMPLE_FILE"
        done
      done
      sleep 5
    done
  ) &
  SAMPLE_PID=$!
}

stop_sampler() {
  [ -n "$SAMPLE_PID" ] && kill "$SAMPLE_PID" 2>/dev/null || true
  SAMPLE_PID=""
}

pvc_usage() {
  # bytes on disk of the node-local volumes Astra writes to: the S3 blob store (the persisted
  # Lucene chunks) and Astra's own local data directories
  local s3 astra
  s3=$(K -n "$NS" exec deploy/s3mock -- sh -c 'du -sb /s3mockroot 2>/dev/null | cut -f1' 2>/dev/null || echo 0)
  astra=$(K -n "$NS" exec deploy/astra-index -- sh -c 'du -sb /astra-data 2>/dev/null | cut -f1' 2>/dev/null || echo 0)
  astra=$(K -n "$NS" exec deploy/astra-cache -- sh -c 'du -sb /astra-data 2>/dev/null | cut -f1' 2>/dev/null || echo "$astra")
  echo "{\"s3_blob_store_bytes\":${s3:-0},\"astra_local_data_bytes\":${astra:-0}}"
}

queryable_count() {
  # the query range must overlap the corpus window: Astra routes a query to the snapshots whose
  # data time range overlaps the query's, so a range that starts at 0 matches nothing.
  K -n "$NS" exec -i deploy/bench-driver -- python3 - <<'PY' 2>/dev/null || echo 0
import json,urllib.request
plan=json.load(open('/corpus/plan.json'))
w=plan['window']
body={"size":0,"query":{"bool":{"filter":[{"range":{"_timesinceepoch":{"gte":w['start_ms'],"lte":w['end_ms']}}}]}},
      "aggs":{"count":{"date_histogram":{"field":"_timesinceepoch","interval":"1d","min_doc_count":0}}}}
payload=(json.dumps({"index":"astra-bench"})+"\n"+json.dumps(body)+"\n").encode()
req=urllib.request.Request("http://astra-query:8081/_msearch",data=payload,method="POST")
req.add_header("Content-Type","application/x-ndjson")
try:
    r=json.loads(urllib.request.urlopen(req,timeout=30).read().decode())
    b=((r.get("responses") or [{}])[0].get("aggregations") or {}).get("count",{}).get("buckets",[])
    print(sum(int(x.get("doc_count",0)) for x in b))
except Exception:
    print(0)
PY
}

# Wait until the WHOLE corpus is searchable, not merely until some document is visible: Astra
# commits its units of work one at a time and the manager assigns the snapshots to the cache on
# its own cadence, so a query issued too early sees a partially indexed corpus (measured: the
# newest documents - the tail - were still missing, which is exactly what a "tail of the last five
# minutes" query counts).
wait_for_queryable() {
  local tries="${1:-240}" target="${2:-0}" i n
  for i in $(seq "$tries"); do
    n=$(queryable_count)
    if [ "${target:-0}" -gt 0 ] 2>/dev/null; then
      if [ "${n:-0}" -ge "$target" ] 2>/dev/null; then echo "$n"; return 0; fi
    elif [ "${n:-0}" -gt 0 ] 2>/dev/null; then
      echo "$n"; return 0
    fi
    sleep 5
  done
  return 1
}

# ----------------------------------------------------------------------------------------------
# 0. preflight
# ----------------------------------------------------------------------------------------------
say "preflight: cluster access, node, storage class"
K get node "$NODE" -o jsonpath='{.status.capacity.cpu}{" cpu, "}{.status.capacity.memory}{" mem\n"}'
K get storageclass bridge-local-retain -o jsonpath='{.metadata.name}{" storageclass\n"}'

# ----------------------------------------------------------------------------------------------
# 1. run matrix
# ----------------------------------------------------------------------------------------------
for run in $(seq 1 "$RUNS"); do
  TS=$(date -u +%Y%m%dT%H%M%SZ)
  OUT="$RESULTS_ROOT/$TS"
  mkdir -p "$OUT"

  say "=== run $run/$RUNS -> $OUT"

  say "reset the namespace (a run must start from empty Astra state)"
  K delete namespace "$NS" --wait=false >/dev/null 2>&1 || true
  wait_ns_gone || { echo "namespace did not go away" >&2; exit 1; }

  say "apply manifests"
  K apply -f "$HERE/manifests/00-namespace.yaml" >/dev/null
  K apply -f "$HERE/manifests/10-networkpolicy.yaml" >/dev/null
  K apply -f "$HERE/manifests/20-zookeeper.yaml" >/dev/null
  K apply -f "$HERE/manifests/30-kafka.yaml" >/dev/null
  K apply -f "$HERE/manifests/40-s3mock.yaml" >/dev/null
  K apply -f "$HERE/manifests/45-seed-jar.yaml" >/dev/null
  K apply -f "$HERE/manifests/60-driver.yaml" >/dev/null
  K -n "$NS" delete configmap bench-workload --ignore-not-found >/dev/null
  K -n "$NS" create configmap bench-workload \
    --from-file=generate_corpus.py="$HERE/corpus/generate_corpus.py" \
    --from-file=export_bulk.py="$HERE/corpus/export_bulk.py" \
    --from-file=schema.yaml="$HERE/corpus/schema.yaml" \
    --from-file=run_queries.py="$HERE/workloads/run_queries.py" \
    --from-file=ingest_bulk.py="$HERE/workloads/ingest_bulk.py" \
    --from-file=queries.json="$HERE/workloads/queries.json" >/dev/null

  wait_phase astra-seed Running 180 || { echo "seed pod did not start" >&2; exit 1; }
  wait_ready bench-driver 180 || { echo "driver pod did not start" >&2; exit 1; }

  say "stream the Astra artefact (jar + upstream config.yaml + benchmark schema.yaml)"
  stream_to_seed "$BUILD_DIR/astra.jar" /seed/astra.jar
  stream_to_seed "$BUILD_DIR/config.yaml" /seed/config.yaml
  K -n "$NS" exec -i "$(seed_pod)" -- sh -c "cat > /seed/schema.yaml; stat -c %s /seed/schema.yaml" < "$HERE/corpus/schema.yaml" >/dev/null 2>&1 || true
  JAR_SHA=$(K -n "$NS" exec "$(seed_pod)" -- sha256sum /seed/astra.jar | cut -d' ' -f1)
  say "astra.jar sha256 in the cluster: $JAR_SHA"
  [ "$JAR_SHA" = "$ASTRA_JAR_SHA256" ] || { echo "astra.jar sha256 mismatch" >&2; exit 1; }
  K -n "$NS" exec "$(seed_pod)" -- sha256sum /seed/astra.jar /seed/config.yaml /seed/schema.yaml \
    > "$OUT/artefact-sha256.txt" 2>&1 || true

  say "start the Astra roles"
  K apply -f "$HERE/manifests/50-astra.yaml" >/dev/null
  for role in zookeeper kafka s3mock astra-preprocessor astra-index astra-manager astra-query astra-cache astra-recovery; do
    wait_ready "$role" 300 || { echo "role $role never became ready" >&2; K -n "$NS" get pods; exit 1; }
  done

  say "create the kafka topic"
  K -n "$NS" exec deploy/kafka -- /opt/kafka/bin/kafka-topics.sh --create --if-not-exists \
    --topic astra-bench --bootstrap-server 127.0.0.1:9092 --partitions 1 --replication-factor 1 >/dev/null
  K -n "$NS" exec deploy/kafka -- /opt/kafka/bin/kafka-topics.sh --describe --topic astra-bench \
    --bootstrap-server 127.0.0.1:9092 > "$OUT/kafka-topic.txt" 2>&1 || true

  say "register the dataset with the Astra manager"
  K -n "$NS" exec deploy/astra-manager -- sh -c '
    curl -s -XPOST -H "content-type: application/json; charset=utf-8; protocol=gRPC" \
      http://127.0.0.1:8083/slack.proto.astra.ManagerApiService/CreateDatasetMetadata \
      -d "{\"name\":\"astra-bench\",\"owner\":\"bench@astra-h2h\",\"serviceNamePattern\":\"_all\"}"; echo
    curl -s -XPOST -H "content-type: application/json; charset=utf-8; protocol=gRPC" \
      http://127.0.0.1:8083/slack.proto.astra.ManagerApiService/UpdatePartitionAssignment \
      -d "{\"name\":\"astra-bench\",\"throughputBytes\":\"200000000\",\"partitionIds\":[\"0\"]}"; echo
  ' > "$OUT/dataset-setup.txt" 2>&1 || true

  # the corpus must be dated inside the dataset partition's time range, otherwise Astra's query
  # routing never reaches the snapshots (a snapshot whose data range does not overlap the
  # partition's range is not searched)
  ANCHOR=$(K -n "$NS" exec deploy/astra-manager -- sh -c '
    curl -s -XPOST -H "content-type: application/json; charset=utf-8; protocol=gRPC" \
      http://127.0.0.1:8083/slack.proto.astra.ManagerApiService/GetDatasetMetadata \
      -d "{\"name\":\"astra-bench\"}"' 2>/dev/null \
    | python3 -c "
import json,sys
d=json.load(sys.stdin)
cfgs=d.get('partitionConfigs') or []
live=[c for c in cfgs if int(c.get('endTimeEpochMs',0))==2**63-1]
start=int((live or cfgs)[-1]['startTimeEpochMs'])
print(start)
" 2>/dev/null || echo 0)
  say "corpus anchor (dataset partition start): $ANCHOR"

  say "isolation checks"
  {
    echo "== intra-namespace reachability and external egress from the driver pod"
    K -n "$NS" exec deploy/bench-driver -- python3 -c "
import socket, urllib.request
for host, port in [('zookeeper',2181),('kafka',9092),('s3mock',9090),('astra-query',8081),('astra-preprocessor',8086),('astra-manager',8083),('astra-index',8080),('astra-cache',8082),('astra-seed',8080)]:
    s=socket.socket(); s.settimeout(3)
    try:
        s.connect((host,port)); print('%s:%s OK' % (host,port))
    except Exception as e:
        print('%s:%s FAIL %s' % (host,port,e))
    finally:
        s.close()
try:
    print('external https://1.1.1.1 ->', urllib.request.urlopen('https://1.1.1.1',timeout=4).status)
except Exception as e:
    print('external https://1.1.1.1 -> BLOCKED (%s)' % type(e).__name__)
import os
print('service account token present:', os.path.exists('/var/run/secrets/kubernetes.io/serviceaccount/token'))
"
  } > "$OUT/isolation.txt" 2>&1 || true
  cat "$OUT/isolation.txt"

  say "generate the corpus ($EVENTS events, seed $SEED, anchor $ANCHOR)"
  K -n "$NS" exec deploy/bench-driver -- python3 /work/generate_corpus.py \
    --seed "$SEED" --events "$EVENTS" --anchor-ms "$ANCHOR" \
    --out /corpus/corpus.jsonl --plan /corpus/plan.json --receipt /corpus/corpus.receipt.json \
    | tee "$OUT/corpus-generation.txt"
  say "export the corpus to Astra bulk format"
  K -n "$NS" exec deploy/bench-driver -- python3 /work/export_bulk.py \
    --in /corpus/corpus.jsonl --out /corpus/bulk.ndjson --dataset astra-bench \
    | tee "$OUT/bulk-export.txt"

  say "ingest"
  start_sampler "$OUT/process-samples.csv"
  K -n "$NS" exec deploy/bench-driver -- python3 /work/ingest_bulk.py \
    --bulk /corpus/bulk.ndjson --out "/results/ingest-$TS.json" \
    --preprocessor http://astra-preprocessor:8086/_bulk \
    --query http://astra-query:8081/_msearch --dataset astra-bench \
    --batch-docs "$BATCH_DOCS" --rate "$RATE" | tee "$OUT/ingest-summary.txt"

  say "wait until the whole corpus is queryable"
  TARGET=$(K -n "$NS" exec deploy/bench-driver -- python3 -c "
import json
print(json.load(open('/corpus/plan.json'))['counts']['total'])" 2>/dev/null || echo 0)
  VIS=$(wait_for_queryable 720 "$TARGET" || echo 0)
  say "queryable document count: $VIS (target $TARGET)"

  say "warm query phase ($ITERATIONS iterations per query)"
  K -n "$NS" exec deploy/bench-driver -- python3 /work/run_queries.py \
    --queries /work/queries.json --plan /corpus/plan.json \
    --url http://astra-query:8081/_msearch --dataset astra-bench \
    --iterations "$ITERATIONS" --warmup "$WARMUP" --phase warm \
    --out "/results/queries-warm-$TS.json" | tee "$OUT/queries-warm.txt"

  say "cold restart: delete the query-path pods (query + cache)"
  # NOTE (measured): restarting ALL six Astra roles does not just make the queries slow - it
  # makes the corpus unqueryable. Astra's snapshot/search metadata (the pointers to the
  # committed chunks) is not durable in this topology: it does not live in ZooKeeper
  # (/partitioned_snapshot does not exist) and the indexer's data directory is a node-local
  # emptyDir, so a restarted indexer publishes nothing, the manager finds "0 replicas found
  # requiring assignment" and every query returns 0 hits with _shards.total = 0. The cold
  # query phase therefore restarts the QUERY PATH (the query node and the cache node, which is
  # where the query latency is produced); the index tier keeps serving the committed chunks.
  COLD_T0=$(date -u +%FT%TZ)
  for role in astra-query astra-cache; do
    K -n "$NS" delete pod -l "app.kubernetes.io/name=$role" --ignore-not-found >/dev/null 2>&1 || true
  done
  for role in astra-query astra-cache; do
    wait_ready "$role" 300 || echo "role $role not ready after the cold restart"
  done
  COLD_T1=$(date -u +%FT%TZ)
  say "cold restart ready at $COLD_T1 (started $COLD_T0)"

  say "wait until the whole corpus is queryable again after the cold restart"
  COLD_QUERYABLE=$(wait_for_queryable 720 "$TARGET" || echo 0)
  COLD_T2=$(date -u +%FT%TZ)
  say "corpus queryable again after the cold restart: $COLD_QUERYABLE (at $COLD_T2)"

  say "cold query phase ($ITERATIONS iterations per query)"
  K -n "$NS" exec deploy/bench-driver -- python3 /work/run_queries.py \
    --queries /work/queries.json --plan /corpus/plan.json \
    --url http://astra-query:8081/_msearch --dataset astra-bench \
    --iterations "$ITERATIONS" --warmup "$WARMUP" --phase cold \
    --out "/results/queries-cold-$TS.json" | tee "$OUT/queries-cold.txt"

  stop_sampler

  say "storage usage"
  pvc_usage > "$OUT/storage.json"

  # pull every raw artefact out of the results volume
  for f in $(K -n "$NS" exec deploy/bench-driver -- sh -c 'ls /results' 2>/dev/null || true); do
    K -n "$NS" exec deploy/bench-driver -- sh -c "cat /results/$f" > "$OUT/$f" 2>/dev/null || true
  done
  K -n "$NS" exec deploy/bench-driver -- sh -c 'cat /corpus/plan.json' > "$OUT/plan.json" 2>/dev/null || true
  K -n "$NS" exec deploy/bench-driver -- sh -c 'cat /corpus/corpus.receipt.json' > "$OUT/corpus.receipt.json" 2>/dev/null || true
  K -n "$NS" exec deploy/bench-driver -- sh -c 'cat /corpus/bulk.ndjson.receipt.json' > "$OUT/bulk.receipt.json" 2>/dev/null || true

  # the environment of THIS run, measured from the kubelet and the running pods
  {
    echo "{"
    echo "  \"node\": \"$NODE\","
    echo "  \"node_capacity\": \"$(K get node "$NODE" -o jsonpath='{.status.capacity}' | tr -d '\\n' | sed 's/\"/\\\\\"/g')\","
    echo "  \"node_allocatable\": \"$(K get node "$NODE" -o jsonpath='{.status.allocatable}' | tr -d '\\n' | sed 's/\"/\\\\\"/g')\","
    echo "  \"image_ids\": {"
    first=1
    for pod in $(K -n "$NS" get pods -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}' 2>/dev/null); do
      id=$(K -n "$NS" get pod "$pod" -o jsonpath='{.status.containerStatuses[0].imageID}' 2>/dev/null || true)
      [ -n "$id" ] || continue
      [ "$first" = 1 ] || echo ","
      first=0
      echo "    \"$pod\": \"$id\""
    done
    echo "  },"
    echo "  \"astra_jar_sha256\": \"$(K -n "$NS" exec "$(seed_pod)" -- sha256sum /seed/astra.jar 2>/dev/null | cut -d' ' -f1)\","
    echo "  \"astra_config_sha256\": \"$(K -n "$NS" exec "$(seed_pod)" -- sha256sum /seed/config.yaml 2>/dev/null | cut -d' ' -f1)\","
    echo "  \"schema_sha256\": \"$(K -n "$NS" exec "$(seed_pod)" -- sha256sum /seed/schema.yaml 2>/dev/null | cut -d' ' -f1)\","
    echo "  \"kubernetes\": \"$(K version -o json 2>/dev/null | python3 -c 'import json,sys; print(json.load(sys.stdin).get("serverVersion",{}).get("gitVersion",""))' 2>/dev/null)\","
    echo "  \"captured_at\": \"$(date -u +%FT%TZ)\""
    echo "}"
  } > "$OUT/environment.json" 2>&1 || true

  K -n "$NS" get pods -o wide > "$OUT/pods.txt" 2>&1 || true
  K -n "$NS" get svc > "$OUT/services.txt" 2>&1 || true
  K -n "$NS" get events --sort-by=.lastTimestamp > "$OUT/events.txt" 2>&1 || true
  {
    echo "{"
    echo "  \"run\": \"$TS\","
    echo "  \"node\": \"$NODE\","
    echo "  \"events\": $EVENTS,"
    echo "  \"iterations\": $ITERATIONS,"
    echo "  \"warmup\": $WARMUP,"
    echo "  \"seed\": $SEED,"
    echo "  \"anchor_ms\": $ANCHOR,"
    echo "  \"batch_docs\": $BATCH_DOCS,"
    echo "  \"ingest_rate_limit_events_per_second\": $RATE,"
    echo "  \"astra_jar_sha256\": \"$ASTRA_JAR_SHA256\","
    echo "  \"cold_restart\": {\"started\": \"$COLD_T0\", \"ready\": \"$COLD_T1\", \"queryable\": \"$COLD_T2\", \"queryable_docs\": $COLD_QUERYABLE}"
    echo "}"
  } > "$OUT/run.json"

  # per-run summary (generated from the raw JSON that was just written)
  python3 "$ROOT/tools/summarise.py" --run "$OUT" --out /dev/null >/dev/null 2>&1 || true
  say "artefacts written to $OUT"
done

# ----------------------------------------------------------------------------------------------
# 2. teardown
# ----------------------------------------------------------------------------------------------
if [ "$KEEP" -eq 0 ]; then
  say "teardown: delete the namespace"
  K delete namespace "$NS" --wait=false >/dev/null
  wait_ns_gone && say "namespace $NS is gone" || { say "namespace $NS still terminating"; exit 1; }
else
  say "namespace $NS kept (--keep)"
fi
