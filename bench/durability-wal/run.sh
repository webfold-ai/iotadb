#!/usr/bin/env bash
set -euo pipefail
: "${BENCH_PARENT:?existing block-filesystem scratch directory (not production storage)}"
root="$(cd -- "$(dirname -- "$0")/../.." && pwd)"
base=2c32eadac8328649eea75d1c01241b8a93627512
tmp="$(mktemp -d "$BENCH_PARENT/iotadb-wal-bench.XXXXXXXX")"
trap 'rm -rf -- "$tmp"' EXIT
mkdir "$tmp/src" "$tmp/data"
cp "$root/bench/durability-wal/bench.rs" "$tmp/"
if [[ ${1:-candidate} == base ]]; then
 git -C "$root" show "$base:src/resp_durable.rs" > "$tmp/src/resp_durable.rs"
elif [[ ${1:-candidate} == candidate ]]; then
 cp "$root/src/resp_durable.rs" "$tmp/src/resp_durable.rs"
else
 echo 'usage: run.sh [base|candidate]' >&2; exit 2
fi
rustc --edition=2021 --crate-name iotadb_log --crate-type rlib -C opt-level=3 "$root/iotadb-log/src/lib.rs" -o "$tmp/libiotadb_log.rlib"
cd "$tmp"
rustc --edition=2021 -C opt-level=3 -Awarnings bench.rs --extern iotadb_log=libiotadb_log.rlib -o durability-bench
if [[ ${RUN_COMPONENT_TESTS:-0} == 1 ]]; then
 CARGO_MANIFEST_DIR="$tmp" rustc --edition=2021 --test -C opt-level=3 -Awarnings src/resp_durable.rs --extern iotadb_log=libiotadb_log.rlib -o row-tests
 ./row-tests >&2
fi
./durability-bench data
