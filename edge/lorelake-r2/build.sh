#!/bin/sh
set -eu
cd "$(dirname "$0")"
root=$(pwd)
target=${CARGO_TARGET_DIR:-"$root/target"}
case "$target" in /*) ;; *) target="$root/$target";; esac
export CARGO_TARGET_DIR="$target"
cargo build --release --locked --target wasm32-unknown-unknown
mkdir -p build
cp "$target/wasm32-unknown-unknown/release/iotadb_lorelake_edge.wasm" build/
