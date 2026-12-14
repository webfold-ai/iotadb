#!/usr/bin/env sh
# Run the promptfoo suite against ai-gateway and absorb the result into the record.
#
# The gateway is named by the environment, never by this script:
#   AI_GATEWAY_URL, AI_GATEWAY_PLATFORM_TOKEN, AI_GATEWAY_TENANT, GATEWAY_ROUTE
# Optional: PROMPTFOO_OUT (default evals/promptfoo/.out),
#           EXPERIMENT_RECORD_DIR (default $PROMPTFOO_OUT/record),
#           PROMPTFOO_VERSION (default 0.127.0).
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../.." && pwd)
out=${PROMPTFOO_OUT:-$here/.out}
record=${EXPERIMENT_RECORD_DIR:-$out/record}
mkdir -p "$out"

npx --yes "promptfoo@${PROMPTFOO_VERSION:-0.127.0}" eval -c "$here/promptfooconfig.yaml" -o "$out/results.json" "$@"

# The sidecar is the adapter's one contract for what ran this: it names the
# model behind the http provider (whose own id is a URL) and the target.
python3 - "$out/results.json.meta.json" <<'PY'
import json
import os
import sys

key = os.environ.get("MODEL_FIELD", "model")
doc = {
    key: os.environ["GATEWAY_ROUTE"],
    "target": "ai-gateway",
    "argv": "promptfoo eval -c evals/promptfoo/promptfooconfig.yaml",
}
json.dump(doc, open(sys.argv[1], "w"), indent=1)
PY

cargo run -q --manifest-path "$root/Cargo.toml" --bin experiment_record -- \
    ingest --data-dir "$record" --format agent-evals --path "$out/results.json"
cargo run -q --manifest-path "$root/Cargo.toml" --bin experiment_record -- \
    runs --data-dir "$record"
