#!/usr/bin/env bash
# scripts/../docker/run-matrix.sh — bench the SAME code across
# (alpine, debian-slim, ubuntu) base images. Writes results to
# /bench/results which we expect to be a -v bind mount.
#
# This is the answer to "are the alpine numbers trustworthy" — we
# diff them against debian-slim/ubuntu. Differences > 5% should be
# investigated (CPU cgroup, name resolution quirks, libc).

set -euo pipefail
cd "$(dirname "$0")/../.."

MOUNT="$(pwd)/results/docker-matrix-$(date +%Y-%m-%d)"
mkdir -p "$MOUNT"

for variant in alpine debian-slim ubuntu; do
    echo "==== $variant ===="
    docker build -q -f "docker/$variant.Dockerfile" -t "sangdb-bench:$variant" .

    # Run the bench subset that's deterministic and short. The full
    # matrix runs in CI, where the time budget is larger.
    docker run --rm \
        -v "$MOUNT/$variant:/bench/results" \
        -e SANGDB_HOST=host.docker.internal \
        --add-host=host.docker.internal:host-gateway \
        "sangdb-bench:$variant" \
        -- dev bench=crdt_correctness,store_throughput \
        2>&1 | tail -10
done

echo
echo "matrix done. artefacts in $MOUNT"
echo "compare:"
for v in alpine debian-slim ubuntu; do
    echo "  $v: $(find "$MOUNT/$v" -name '*.json' 2>/dev/null | wc -l) jsons"
done
