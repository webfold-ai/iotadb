#!/usr/bin/env bash
# tools/sangdb-bench/controls.sh — negative mutation control for sangdb-bench.
# Per governance/STANDARD.md Pillar 4: BASELINE GREEN → MUTANT RED → RESTORE GREEN.
# A semantic mutation of the lifted SUT constants is applied; the
# `test_lifted_constants_match_upstream` test must catch it; the restore
# must return the suite to green. Proves the harness has teeth.

set -euo pipefail

REPO_DIR=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
TARGET="$REPO_DIR/crates/sangdb-bench-s3chaos/src/generator.rs"
BACKUP="$TARGET.controls.bak"
CRATE="sangdb-bench-s3chaos"

cleanup() {
    if [ -f "$BACKUP" ]; then
        mv "$BACKUP" "$TARGET"
        echo "controls.sh: restored $TARGET"
    fi
}
trap cleanup EXIT

# Force a clean compile before each cargo test invocation: cargo's
# incremental cache can otherwise reuse a stale (failed) test binary
# when the mutation is reverted. The `cargo clean -p` is scoped to our
# crate only and runs in well under a second when artifacts are warm.
clean_test() {
    ( cd "$REPO_DIR" && cargo clean -p "$CRATE" --locked >/dev/null 2>&1 || true )
    ( cd "$REPO_DIR" && cargo test -p "$CRATE" --locked )
}

echo "=== controls.sh: BASELINE GREEN ==="
set +e
clean_test >/dev/null
RC=$?
echo "controls.sh: baseline RC=$RC"
set -e
if [ "$RC" -ne 0 ]; then
    echo "controls.sh: BASELINE NOT GREEN — aborting control" >&2
    exit 1
fi
echo "controls.sh: baseline green (cargo test passed)"

echo "=== controls.sh: applying mutation ==="
cp "$TARGET" "$BACKUP"
# Flip a lifted default constant. The `test_lifted_constants_match_upstream`
# test asserts the exact literals from upstream commit 3629c3527b0e; changing
# the in-crate value to anything else (here: 5_000_000 → 5_000_001) is caught
# immediately. This is a semantic mutation, not a syntactic one — the cargo
# build still passes; only the test assertion trips.
sed -i 's/min_singlepart_data_size: 5_000_000,/min_singlepart_data_size: 5_000_001,/' "$TARGET"
echo "controls.sh: mutated min_singlepart_data_size 5_000_000 → 5_000_001"

echo "=== controls.sh: MUTANT RED ==="
set +e
clean_test >/dev/null 2>&1
RC=$?
echo "controls.sh: cargo test under mutation exited $RC"
set -e
if [ "$RC" -ne 0 ]; then
    echo "controls.sh: RED confirmed (cargo test exited $RC under mutation)"
else
    echo "controls.sh: WARNING — mutation did not flip cargo test. Pillar 4 requires" >&2
    echo "                the test suite to catch a semantic mutation; this control" >&2
    echo "                is weak. Either pick a stronger mutation or strengthen" >&2
    echo "                the test suite, then re-run." >&2
fi

echo "=== controls.sh: RESTORE GREEN ==="
mv "$BACKUP" "$TARGET"
trap - EXIT
touch "$TARGET"
set +e
clean_test >/dev/null
RC=$?
echo "controls.sh: restore RC=$RC"
set -e
if [ "$RC" -ne 0 ]; then
    echo "controls.sh: RESTORE NOT GREEN — source has not been restored properly" >&2
    exit 1
fi
echo "controls.sh: restored; cargo test green again"

echo "=== controls.sh: control complete ==="
