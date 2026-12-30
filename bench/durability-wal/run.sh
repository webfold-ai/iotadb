#!/usr/bin/env bash
set -euo pipefail
: "${BENCH_PARENT:?existing block-filesystem scratch directory (not production storage)}"
root="$(cd -- "$(dirname -- "$0")/../.." && pwd)"
base=2c32eadac8328649eea75d1c01241b8a93627512
pr68=345026c14fe3b5195f6ea1c8c35bf4654f26cf39
tmp="$(mktemp -d "$BENCH_PARENT/iotadb-wal-bench.XXXXXXXX")"
trap 'rm -rf -- "$tmp"' EXIT
mkdir "$tmp/src" "$tmp/data"
cp "$root/bench/durability-wal/bench.rs" "$tmp/"
mode=${1:-candidate}
case "$mode" in
 base|pr68)
   ref="$base"; [[ "$mode" != pr68 ]] || ref="$pr68"
   git -C "$root" show "$ref:src/resp_durable.rs" > "$tmp/src/resp_durable.rs"
   git -C "$root" archive "$ref" iotadb-log/src | tar -x -C "$tmp"
   ;;
 candidate|onepass)
   cp "$root/src/resp_durable.rs" "$tmp/src/resp_durable.rs"
   mkdir -p "$tmp/iotadb-log"
   cp -R "$root/iotadb-log/src" "$tmp/iotadb-log/"
   if [[ "$mode" == onepass ]]; then
      git -C "$root" show "$pr68:iotadb-log/src/crc32.rs" > "$tmp/iotadb-log/src/crc32.rs"
   fi
   ;;
 *) echo 'usage: run.sh [base|pr68|onepass|candidate]' >&2; exit 2 ;;
esac
cd "$tmp"
rustc --edition=2021 --crate-name iotadb_log --crate-type rlib -C opt-level=3 iotadb-log/src/lib.rs -o libiotadb_log.rlib
rustc --edition=2021 -C opt-level=3 -Awarnings bench.rs --extern iotadb_log=libiotadb_log.rlib -o durability-bench
if [[ ${RUN_COMPONENT_TESTS:-0} == 1 ]]; then
 CARGO_MANIFEST_DIR="$tmp" rustc --edition=2021 --test -C opt-level=3 -Awarnings src/resp_durable.rs --extern iotadb_log=libiotadb_log.rlib -o row-tests
 ./row-tests >&2
 CARGO_MANIFEST_DIR="$tmp/iotadb-log" rustc --edition=2021 --test -C opt-level=3 iotadb-log/src/lib.rs -o all-log-tests
 ./all-log-tests --test-threads=2 >&2
fi
./durability-bench data
