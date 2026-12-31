#!/bin/sh
# Run after npm ci and sh build.sh. Write JSONL only after success of each case.
set -eu
cd "$(dirname "$0")/.."
: "${CARETAKER_HUB:?absolute path to Caretaker deploy/hub/worker.mjs}"
: "${NEXUS_HUB:?absolute path to Nexus deploy/hub/worker.mjs}"
: "${OPENCOMPUTE_WORKERD:?absolute path to OpenCompute workerd}"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export HF_HUB_DISABLE_PROGRESS_BARS=1 NO_PROXY=127.0.0.1
measure() {
  export HF_HOME="$tmp/$engine-$1-$2-${4:-lfs}"
  if ! python tests/native-product.py "$backend" "$@" >"$tmp/log" 2>&1; then
    cat "$tmp/log" >&2
    exit 1
  fi
  cat "$tmp/log" >&2
  python - "$tmp/log" "$engine" "${4:---lfs}" "$binary" <<'PY'
import sys, json, hashlib
from pathlib import Path
log, engine, mode, binary = sys.argv[1:]
row, = [json.loads(line) for line in Path(log).read_text().splitlines() if line.startswith('{"kind":')]
def digest(path):
    with open(path,"rb") as f: return hashlib.file_digest(f,"sha256").hexdigest()
if mode=="--xet" and engine!="native":
    assert "cold restart Xet v2 verified" in Path(log).read_text()
    row["xet"]=next(line.split()[-1] for line in Path(log).read_text().splitlines() if line.startswith("Worker Xet encoding verified"))
print(json.dumps(dict(engine=engine,mode=mode.lstrip("-"),runtime=digest(binary),
    worker=digest("worker.mjs"),wasm=digest("build/iotadb_lorelake_edge.wasm"),**row)))
PY
}
if [ -n "${NATIVE_BIN:-}" ]; then
  engine=native
  backend="$NATIVE_BIN"
  binary="$backend/iotadb-server"
  measure 33 model "$CARETAKER_HUB" --xet
  measure 128 dataset "$NEXUS_HUB" --xet
fi
backend=edge
for engine in stock opencompute; do
  binary="$PWD"/node_modules/@cloudflare/workerd-linux-64/bin/workerd
  if [ "$engine" = opencompute ]; then binary="$OPENCOMPUTE_WORKERD"; fi
  export MINIFLARE_WORKERD_PATH="$binary"
  "$binary" --version >&2
  node tests/aba.mjs >&2
  python tests/artifact-contract.py >&2
  HF_HOME="$tmp/$engine-contract" python tests/xet-contract.py >&2
  measure 33 model "$CARETAKER_HUB" --xet
  measure 128 dataset "$NEXUS_HUB" --xet
  measure 33 model "$CARETAKER_HUB"
  measure 33 dataset "$NEXUS_HUB"
  measure 33 model "$CARETAKER_HUB" --mirror
done
