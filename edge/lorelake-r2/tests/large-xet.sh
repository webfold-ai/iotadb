#!/bin/sh
# Use a fresh cache per engine. Test 513 MiB of repeated input plus four bytes.
set -eu
cd "$(dirname "$0")/.."
: "${CARETAKER_HUB:?}" "${OPENCOMPUTE_WORKERD:?}"
export DEDUP=repository NO_PROXY=127.0.0.1 HF_HUB_DISABLE_PROGRESS_BARS=1
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for engine in stock opencompute; do
  export HF_HOME="$tmp/$engine"
  unset MINIFLARE_WORKERD_PATH
  if [ "$engine" = opencompute ]; then export MINIFLARE_WORKERD_PATH="$OPENCOMPUTE_WORKERD"; fi
  python -u tests/native-product.py edge 513 model "$CARETAKER_HUB" --xet --pattern >"$tmp/run" || { cat "$tmp/run" >&2; exit 1; }
  python - "$engine" "$tmp/run" <<'PY'
from pathlib import Path
import json, sys, hashlib
engine,log=sys.argv[1:]
lines=Path(log).read_text().splitlines()
for msg in ["cold restart Xet v2 verified","cold restart R2 reconstruction verified","git-lfs smudge verified"]:
    if msg not in lines: raise SystemExit(f"missing {msg}")
row,=[json.loads(s) for s in lines if s.startswith('{"kind"')]
xet,=[s.split()[-1] for s in lines if s.startswith("Worker Xet encoding verified")]
if row["bytes"] != 513*1048576+4: raise SystemExit("wrong input size")
print(json.dumps(dict(engine=engine,pattern="alternating repeated words",xet=xet,**row,
    wasm=hashlib.sha256(Path("build/iotadb_lorelake_edge.wasm").read_bytes()).hexdigest(),
    worker=hashlib.sha256(Path("worker.mjs").read_bytes()).hexdigest())))
PY
done
