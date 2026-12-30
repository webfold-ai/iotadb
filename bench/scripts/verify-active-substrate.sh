#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
[[ $# == 1 ]] || { echo "usage: $0 NEW_RECEIPT_DIRECTORY" >&2; exit 2; }
out=$(realpath -m "$1")
mkdir "$out" || { echo "receipt directory must not exist" >&2; exit 2; }
git rev-parse HEAD > "$out/source.txt"
git status --porcelain --untracked-files=no > "$out/dirty.txt"
rustc -Vv > "$out/rustc.txt"
cargo -V > "$out/cargo.txt"
sha256sum Cargo.lock > "$out/lock.sha256"
cargo metadata --locked --format-version 1 > "$out/metadata.json" 2> "$out/metadata.stderr" || { echo "blocked: cargo metadata failed" >&2; exit 1; }
python3 - "$out/metadata.json" > "$out/substrate.json" <<'PY'
import json,sys
d=json.load(open(sys.argv[1])); ids={n['id'] for n in d['resolve']['nodes']}
packages=[p for p in d['packages'] if p['id'] in ids]
active=[p for p in packages if p['name']=='apeiron']
retired=[p for p in packages if p['name'].lower()=='hashtrinity']
if retired or len(active)!=1 or 'github.com/webfold-ai/apeiron' not in (active[0].get('source') or ''):
    sys.exit('refused: expected exactly one Webfold Apeiron and no external Hashtrinity')
print(json.dumps([{'name':p['name'],'version':p['version'],'source':p.get('source'),'id':p['id']} for p in packages if p['name'] in ('apeiron','iotadb','wirefold')],indent=2))
PY
