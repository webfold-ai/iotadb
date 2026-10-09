#!/bin/bash
# baseline: measure current build/test/clippy on the box
set -eu
cd /home/user-admin/factory/embed-plane
echo "=== baseline: cargo test --quiet ==="
cargo test --quiet 2>&1 | tail -10
echo "=== baseline: clippy counts ==="
WARNINGS=$(cargo clippy --quiet --lib 2>&1 | grep -c "^warning" || true)
echo "WARNINGS: $WARNINGS"
ERRORS=$(cargo clippy --quiet --lib 2>&1 | grep -c "^error" || true)
echo "ERRORS: $ERRORS"
