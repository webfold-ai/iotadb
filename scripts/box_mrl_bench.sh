#!/bin/bash
# Box-run the mrl_bench example with sensible defaults, write the JSON to .box/.
# box-run pins CARGO_TARGET_DIR to /home/user-admin/factory/.target/embed-plane,
# which the box-run wrapper exports for us. Read it from $CARGO_TARGET_DIR.
set -eu
cd /home/user-admin/factory/embed-plane
mkdir -p .box
# Cold build the example, then run the bench on the box.
cargo build --release --example mrl_bench 2>&1 | tail -3
echo "--- bench ---"
BIN="${CARGO_TARGET_DIR:-target}/release/examples/mrl_bench"
if [ ! -x "$BIN" ]; then
  # box-run exports CARGO_TARGET_DIR; if it's not set, fall back to local target.
  BIN="./target/release/examples/mrl_bench"
fi
"$BIN" --rows 5000 --dim 768 --queries 200 --trunc 16,64,256 > .box/mrl_bench.json
cat .box/mrl_bench.json
