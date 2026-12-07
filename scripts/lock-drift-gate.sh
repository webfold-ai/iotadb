#!/usr/bin/env bash
# The lock-drift gate for iotaDB.
#
# # What this is
#
# One fast check that fails when `Cargo.lock` no longer matches the manifests. A stale lock means
# `cargo build --locked` exits 101, so a release build is not reproducible from the lock and any gate
# that passes `--locked` is red. This gate exists because the drift is silent otherwise: an unlocked
# `cargo check` / `cargo test` (what `.github/workflows/ci.yml` runs today) rewrites `Cargo.lock`
# in place and reports success.
#
# # Why `cargo metadata --locked` and not `cargo build --locked`
#
# The failure is a RESOLUTION failure, raised before a single crate is compiled, so
# `cargo metadata --locked` detects exactly the same condition as `cargo build --locked` in seconds
# instead of after a full workspace build. `cargo build --locked` and `cargo test --locked` are still
# the right confirmation after this gate is green; this gate is the cheap one that runs on every push.
#
# # How to run it
#
#   scripts/lock-drift-gate.sh
#
# Exits 0 when the lock is current, 1 when it has drifted, 2 on a usage/environment problem.
# POSIX sh compatible (no pipefail, no bashisms) so `sh scripts/lock-drift-gate.sh` works too.
# Requires `cargo` on PATH and network access for any git dependency that is not already vendored
# (the same requirement `cargo build --locked` has).

set -eu

if ! command -v cargo >/dev/null 2>&1; then
    echo "lock-drift-gate: cargo is not on PATH" >&2
    exit 2
fi

if [ ! -f Cargo.lock ]; then
    echo "lock-drift-gate: no Cargo.lock in $(pwd)" >&2
    exit 2
fi

echo "lock-drift-gate: cargo metadata --locked --format-version 1"

if cargo metadata --locked --format-version 1 >/dev/null; then
    echo "lock-drift-gate: PASS — Cargo.lock matches the manifests"
    exit 0
fi

cat >&2 <<'EOF'

lock-drift-gate: FAIL — Cargo.lock has drifted from the manifests.

`cargo build --locked` and `cargo test --locked` will exit 101 on this tree. Fix it in ONE reviewed
change, and keep the change minimal:

    cargo update -w        # workspace members only; no third-party version movement

Do NOT run a bare `cargo update`: that moves third-party versions too. If `cargo update -w` reports
"Locking N packages" with N > 0 for a registry crate, the drift is not only a workspace-member edge;
bump only the entry the error names and say why in the commit.

Commit the regenerated Cargo.lock together with whatever manifest change caused the drift, then
re-run this gate.
EOF
exit 1
