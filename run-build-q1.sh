#!/bin/sh
set -e
cargo build --release --example lexbench 2>&1 | tee .box/build-q1.log
