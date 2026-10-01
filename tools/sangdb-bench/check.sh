#!/usr/bin/env bash
# tools/sangdb-bench/check.sh — the governance gate for sangdb-bench's
# Wave 1 meta-lift: the lifted Antithesis S3 chaos crate, the Aeneas-
# extracted Lean model, and the hand-written proofs.
#
# Scoped to the new artifacts only (sangdb-bench-s3chaos + proof/) so
# that pre-existing clippy noise in sibling crates (e.g. the wire
# adapter from an earlier wave) does not block Wave 1 from being
# green. The full-workspace clippy is a separate, later wave; its
# blockers are filed in incidents/.
#
# Per governance/STANDARD.md Pillar 3 + 5, both must pass.

set -euo pipefail

REPO_DIR=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
cd "$REPO_DIR"

CRATE="sangdb-bench-s3chaos"

echo "=== check.sh: cargo fmt -p ${CRATE} ==="
cargo fmt -p "${CRATE}" -- --check

echo "=== check.sh: cargo clippy -p ${CRATE} --all-targets --no-deps -D warnings ==="
cargo clippy -p "${CRATE}" --all-targets --locked --no-deps -- -D warnings

echo "=== check.sh: cargo test -p ${CRATE} --locked ==="
cargo test -p "${CRATE}" --locked

echo "=== check.sh: lake build (proof/) ==="
cd "$REPO_DIR/proof"
AENEAS_MATHLIB_REV=v4.30.0-rc2 lake build

echo "=== check.sh: ALL GREEN ==="
