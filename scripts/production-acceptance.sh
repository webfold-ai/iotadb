#!/usr/bin/env bash
# The production acceptance gate for iotaDB.
#
# # What this is
#
# One entry point that runs every gate a production claim depends on, records the exact
# command and the exact outcome of each, and exits non-zero if any of them failed. A gate that
# is skipped is reported as skipped, not as passed; a gate that is not run is not evidence.
#
# # How to run it
#
# On the build box (one package per invocation, because the box's target cap and the house
# rule about one heavy consumer at a time):
#
#   ~/.claude/bin/box-run <worktree> -- env PATH=/home/user-admin/.cargo/bin:/usr/bin:/bin \
#       bash scripts/production-acceptance.sh <gate> [<gate> ...]
#
# With no gate named, every gate runs in order. The gates are:
#
#   lock        the lockfile is current (`cargo metadata --locked`)
#   fmt         `cargo fmt --check`
#   clippy      `cargo clippy` over the library targets
#   log         the journal's own tests (`iotadb-log`)
#   engine      the engine's own tests (`iotadb`)
#   kleis       the credential plane's tests (`kleis`)
#   bm25        the one BM25 formula's tests
#   sim         the deterministic simulation's tests
#   cluster     the cluster's deterministic tests
#   cluster-mp  the cluster's multi-process tests
#   server      the server's integration tests (real processes, SIGKILL)
#   fips        the FIPS gate: the compiled server in every mode, with and without TLS
#   proofs      the proof receipt gate (the Lean kernel check is a precondition)
#   build       the release server binary
#   build-fips  the release server binary with the FIPS module
#
# # The receipt
#
# Every run appends a line to the receipt file (PRODUCTION-ACCEPTANCE-RECEIPT by default, or
# $IOTADB_ACCEPTANCE_RECEIPT), with the gate, the command, the exit code and the git SHA. A
# receipt is evidence of a run; the run's own output is the evidence of the result.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

RECEIPT="${IOTADB_ACCEPTANCE_RECEIPT:-$ROOT/PRODUCTION-ACCEPTANCE-RECEIPT}"
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
export CARGO_INCREMENTAL="${CARGO_INCREMENTAL:-0}"

SHA="$(git rev-parse HEAD 2>/dev/null || echo unknown)"
mkdir -p "$(dirname "$RECEIPT")"

FAILED=0
SKIPPED=0
PASSED=0

note() {
    printf '%s\n' "$*"
}

record() {
    # record <gate> <exit-code> <command>
    local gate="$1" code="$2" cmd="$3"
    printf '%s gate=%s exit=%s sha=%s cmd=%s\n' \
        "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$gate" "$code" "$SHA" "$cmd" >>"$RECEIPT"
}

run_gate() {
    local gate="$1"
    shift
    local cmd="$*"
    note ""
    note "=== gate: $gate"
    note "--- $cmd"
    "$@"
    local code=$?
    record "$gate" "$code" "$cmd"
    if [ "$code" -eq 0 ]; then
        note "--- gate $gate: PASS"
        PASSED=$((PASSED + 1))
    else
        note "--- gate $gate: FAIL (exit $code)"
        FAILED=$((FAILED + 1))
    fi
    return 0
}

skip_gate() {
    local gate="$1" why="$2"
    note ""
    note "=== gate: $gate"
    note "--- SKIPPED: $why"
    record "$gate" "skipped" "$why"
    SKIPPED=$((SKIPPED + 1))
}

gate_lock() {
    run_gate lock cargo metadata --locked --format-version 1
}

gate_fmt() {
    run_gate fmt cargo fmt --all --check
}

gate_clippy() {
    # The library targets only: the workspace holds about ninety benchmark binaries under
    # `src/bin/`, and building every one of them is a disk problem, not a lint problem.
    run_gate clippy cargo clippy -p iotadb --lib --all-features
    run_gate clippy-kleis cargo clippy -p kleis --lib
    run_gate clippy-cluster cargo clippy -p iotadb-cluster --lib
    run_gate clippy-sim cargo clippy -p iotadb-sim --lib
}

gate_log() {
    run_gate log cargo test -p iotadb-log --lib
}

gate_engine() {
    run_gate engine cargo test -p iotadb --lib
}

gate_kleis() {
    run_gate kleis cargo test -p kleis --lib
}

gate_bm25() {
    run_gate bm25 cargo test -p iotadb-bm25 --lib
}

gate_sim() {
    run_gate sim cargo test -p iotadb-sim
}

gate_cluster() {
    run_gate cluster cargo test -p iotadb-cluster --lib
    run_gate cluster-deterministic cargo test -p iotadb-cluster --test deterministic
}

gate_cluster_mp() {
    run_gate cluster-mp cargo test -p iotadb-cluster --test multi_node -- --test-threads=1
}

gate_server() {
    # The server's integration tests start real processes and SIGKILL them; they are the
    # restart-survives evidence.
    run_gate server cargo test -p iotadb-server --test event_log_restart
    run_gate server-posting cargo test -p iotadb-server --test posting_restart
    run_gate server-rel cargo test -p iotadb-server --test rel_restart
    run_gate server-lake cargo test -p iotadb-server --test lake_restart
    run_gate server-auth cargo test -p iotadb-server --test face_auth_e2e
}

gate_fips() {
    # The FIPS gate is about the COMPILED server's behaviour, not about a build flag: the
    # server must refuse to run outside a boundary it cannot hold, and must serve TLS when it
    # is asked to.
    run_gate fips-build cargo build --release -p iotadb-server --features iotadb-server/fips
    run_gate fips-gate cargo test -p iotadb-server --test fips_gate --features iotadb-server/fips
    run_gate fips-gate-default cargo test -p iotadb-server --test fips_gate
}

gate_proofs() {
    # The receipt gate: the Lean kernel check is a precondition of a green run. It fails until
    # `iotadb-proofs check --write-receipt` has been run on a machine with the pinned toolchain,
    # and it fails again when any bound file changes. That is the point.
    # Keep this in the standalone proof runner: a root-package integration test also builds
    # the benchmark binaries under src/bin/, exceeding the bounded build lane's disk budget.
    run_gate proofs cargo test --locked --manifest-path proofs/runner/Cargo.toml --test receipt
}

gate_build() {
    run_gate build cargo build --release -p iotadb-server
}

gate_build_fips() {
    # Compile the inspected AWS-LC candidate, not a certificate-coverage claim. The current
    # source mismatch must still make required mode refuse startup in the server gate.
    if ! command -v cmake >/dev/null 2>&1; then
        skip_gate build-fips "cmake is not installed: the AWS-LC-FIPS module cannot be built here"
        return 0
    fi
    run_gate build-fips cargo build --release -p iotadb-server --features iotadb/fips
}

ALL_GATES=(lock fmt clippy log engine kleis bm25 sim cluster cluster-mp server fips proofs build build-fips)

GATES=("$@")
if [ "${#GATES[@]}" -eq 0 ]; then
    GATES=("${ALL_GATES[@]}")
fi

note "iotadb production acceptance"
note "sha:     $SHA"
note "receipt: $RECEIPT"

for gate in "${GATES[@]}"; do
    case "$gate" in
        lock) gate_lock ;;
        fmt) gate_fmt ;;
        clippy) gate_clippy ;;
        log) gate_log ;;
        engine) gate_engine ;;
        kleis) gate_kleis ;;
        bm25) gate_bm25 ;;
        sim) gate_sim ;;
        cluster) gate_cluster ;;
        cluster-mp) gate_cluster_mp ;;
        server) gate_server ;;
        fips) gate_fips ;;
        proofs) gate_proofs ;;
        build) gate_build ;;
        build-fips) gate_build_fips ;;
        *)
            note "unknown gate: $gate"
            FAILED=$((FAILED + 1))
            ;;
    esac
done

note ""
note "================================"
note "passed:  $PASSED"
note "failed:  $FAILED"
note "skipped: $SKIPPED"
note "================================"
if [ "$FAILED" -gt 0 ]; then
    note "THE GATE IS RED. A non-zero check is a failed gate, not a success."
    exit 1
fi
if [ "$SKIPPED" -gt 0 ]; then
    note "The gate ran with skipped gates. A skipped gate is not a passed gate."
    exit 2
fi
note "THE GATE IS GREEN."
exit 0
