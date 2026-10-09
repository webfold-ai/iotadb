#!/bin/bash
# Box-side test/clippy snapshot for the embed-plane branch.
set -eu
cd /home/user-admin/factory/embed-plane
echo "=== lib.rs modules (sanity check the mirror is current) ==="
grep "pub mod " src/lib.rs | head -20
echo "=== cargo test --quiet --lib ==="
cargo test --quiet --lib 2>&1 | tail -5
echo "=== clippy --lib ==="
WARNINGS=$(cargo clippy --quiet --lib 2>&1 | grep -c "^warning" || true)
ERRORS=$(cargo clippy --quiet --lib 2>&1 | grep -c "^error" || true)
echo "WARNINGS: $WARNINGS"
echo "ERRORS: $ERRORS"
