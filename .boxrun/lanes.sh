#!/bin/sh
# Box-side: build the lanes bench and run it. One job; the build is cached in
# /home/user-admin/factory/.target/<mirror>/ for every later run.
set -u
export PATH=$HOME/.cargo/bin:$PATH

say() { echo "=== $* ==="; }

say "build the bench"
cargo build --release --example lanes_bench > .box/build.log 2>&1
rc=$?
if [ $rc -ne 0 ]; then
  echo "BUILD FAILED (exit $rc) - not running a stale binary"
  grep -n "error\[" -A 12 .box/build.log | head -n 80
  exit $rc
fi
echo "build ok"

BIN="${CARGO_TARGET_DIR:-$PWD/target}/release/examples/lanes_bench"
say "run"
mkdir -p .box
"$BIN" --rows 5000 --queries 200 --dim 768 --trunc 16,64,256 --ontology-rows 2000 > .box/lanes_bench.json
cat .box/lanes_bench.json
say "done"
