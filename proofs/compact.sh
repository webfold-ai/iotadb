#!/usr/bin/env bash
# Build with the ordinary host compiler before selecting Charon's metadata-only sysroot.
set -euo pipefail
cd "$(dirname "$0")/.."
focus=${APEIRON_HOME:?set APEIRON_HOME to an Apeiron checkout}/tools/cloud-proof/focus
if [[ ${1:-} == --install ]]; then "$focus" install; shift; fi
mode=compact
if [[ ${1:-} == --journal ]]; then mode=journal; shift; fi
(( $# == 0 )) || { echo "usage: $0 [--install] [--journal]" >&2; exit 2; }
target=$PWD/.box/compact-target
export CARGO_BUILD_JOBS=1 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0
cargo build --locked --manifest-path proofs/runner/Cargo.toml --target-dir "$target"
exec "$focus" exec bash -c 'export IOTADB_AENEAS_HOME="$JOIN_TOOLS" OCAMLRUNPARAM=o=40; exec "$1" "$2"' _ "$target/debug/iotadb-proofs" "$mode"
