#!/bin/sh
set -e
cargo test --release --lib lex_bm25 2>&1 | tee .box/test-q1.log
