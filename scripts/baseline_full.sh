#!/bin/bash
# baseline: full test + clippy on the box
set -eu
cd /home/user-admin/factory/embed-plane
echo "=== baseline: cargo test --quiet --all-targets ==="
cargo test --quiet --all-targets 2>&1 | tail -10
echo "=== baseline: clippy --all-targets counts ==="
WARNINGS=$(cargo clippy --quiet --all-targets 2>&1 | grep -c "^warning" || true)
echo "WARNINGS: $WARNINGS"
ERRORS=$(cargo clippy --quiet --all-targets 2>&1 | grep -c "^error" || true)
echo "ERRORS: $ERRORS"
