#!/bin/sh
set -eu
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:/usr/bin:/bin"
export CARGO_PROFILE_DEV_DEBUG=0
export CARGO_INCREMENTAL=0
cargo test -p iotadb --lib corpus_ingest::tests
cargo test -p iotadb --lib lex_bm25::tests
cargo test -p iotadb-server --lib
cargo test -p iotadb-server --test corpus_ontology -- --test-threads=1
cargo clippy -p iotadb -p iotadb-server --lib
cargo clippy -p iotadb-server --bin iotadb-server --test corpus_ontology
sha256sum "$CARGO_TARGET_DIR/debug/iotadb-server"
du -sm "$CARGO_TARGET_DIR"
df -m /
