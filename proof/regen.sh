#!/bin/sh
# Regenerate and check the Aeneas extraction of the S3 chaos Generator kernel.
#
#   proof/regen.sh            regenerate S3Chaos.lean and build the Lean package
#   proof/regen.sh --check    fail if regeneration differs from the committed Lean file
#
# The aeneas toolchain is not vendored. It is expected at `target/aeneas/`
# (symlinked from /home/user/Workspace/aeneas by the workspace bootstrap) or
# pointed at by `$AENEAS_HOME`. Neither the tools nor the generated `.llbc` are
# source.
#
# The lifted Rust kernel lives at:
#   ../crates/sangdb-bench-s3chaos/src/lean/aeneas_target.rs
# (a stripped, RNG-free shape of `../crates/sangdb-bench-s3chaos/src/generator.rs` —
# aeneas cannot translate `rand`/`rand_chacha`/`aws-sdk-s3`, but the byte-stability
# contracts we want to prove in Lean are about the size bounds, not the RNG internals.)

set -eu

PROOF_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
REPO_DIR=$(CDPATH= cd -- "$PROOF_DIR/.." && pwd)
EXTRACT_DIR="$PROOF_DIR/extract"
AENEAS_TARGET="$REPO_DIR/crates/sangdb-bench-s3chaos/src/lean/aeneas_target.rs"

AENEAS_HOME=${AENEAS_HOME:-"$REPO_DIR/target/aeneas"}
LINK="$REPO_DIR/target/aeneas"
if [ "$AENEAS_HOME" != "$LINK" ]; then
    if [ -e "$LINK" ] || [ -L "$LINK" ]; then
        # bootstrap left a stale link/symlink; remove it before re-linking
        rm "$LINK"
    fi
    ln -s "$AENEAS_HOME" "$LINK"
fi

if [ ! -x "$LINK/charon/bin/charon" ] || [ ! -x "$LINK/bin/aeneas" ]; then
    echo "regen.sh: aeneas toolchain not found at $LINK/{charon/bin/charon,bin/aeneas}" >&2
    echo "            set AENEAS_HOME=/path/to/aeneas" >&2
    exit 2
fi

if [ ! -f "$AENEAS_TARGET" ]; then
    echo "regen.sh: aeneas_target.rs not found at $AENEAS_TARGET" >&2
    exit 2
fi

mkdir -p "$EXTRACT_DIR"

# 1. Run charon to produce LLBC
echo "regen.sh: charon --precise-drops --preset aeneas --format json ..."
( cd "$REPO_DIR/crates/sangdb-bench-s3chaos" && \
    CARGO_NET_OFFLINE=true \
    "$LINK/charon/bin/charon" rustc \
        --precise-drops \
        --preset aeneas \
        --format json \
        --dest "$EXTRACT_DIR" \
        -- "src/lean/aeneas_target.rs" )

LLBC_FILE="$EXTRACT_DIR/aeneas_target.llbc"
if [ ! -f "$LLBC_FILE" ]; then
    echo "regen.sh: charon did not produce $LLBC_FILE" >&2
    exit 2
fi

# 2. Run aeneas to produce the Lean model
echo "regen.sh: aeneas -backend lean ..."
TMP_DIR=$(mktemp -d)
"$LINK/bin/aeneas" -backend lean -dest "$TMP_DIR" "$LLBC_FILE" >/dev/null

GENERATED="$TMP_DIR/AeneasTarget.lean"
if [ ! -f "$GENERATED" ]; then
    echo "regen.sh: aeneas did not produce a Lean file" >&2
    rm -rf "$TMP_DIR"
    exit 2
fi

# 3. Commit-point: S3Chaos.lean is the checked-in artifact
COMMITTED="$PROOF_DIR/S3Chaos.lean"

if [ "${1:-}" = "--check" ]; then
    if ! diff -q "$GENERATED" "$COMMITTED" >/dev/null 2>&1; then
        echo "regen.sh --check: $COMMITTED is stale vs regenerated output." >&2
        echo "                run \`proof/regen.sh\` (no --check) to refresh." >&2
        rm -rf "$TMP_DIR"
        exit 1
    fi
    echo "regen.sh --check: $COMMITTED is up to date"
else
    cp "$GENERATED" "$COMMITTED"
    echo "regen.sh: wrote $COMMITTED"
fi

rm -rf "$TMP_DIR"

# 4. Build the Lean package (skipped under --check to keep the gate fast)
if [ "${1:-}" != "--check" ]; then
    cd "$PROOF_DIR"
    AENEAS_MATHLIB_REV=v4.30.0-rc2 lake build
fi
