#!/bin/bash
# Box-run the mrl_bench example with --no-renorm. Same defaults as the main bench.
set -eu
cd /home/user-admin/factory/embed-plane
mkdir -p .box
cargo build --release --example mrl_bench 2>&1 | tail -3
echo "--- bench (no renorm) ---"
BIN="${CARGO_TARGET_DIR:-target}/release/examples/mrl_bench"
[ ! -x "$BIN" ] && BIN="./target/release/examples/mrl_bench"
"$BIN" --rows 5000 --dim 768 --queries 200 --trunc 16,64,256 --no-renorm > .box/mrl_bench_norenorm.json
cat .box/mrl_bench_norenorm.json
