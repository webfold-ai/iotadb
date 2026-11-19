#!/usr/bin/env bash
# scripts/run-biota-live.sh — boot biota-sheets for the evals.
# Idempotent: kills any prior biota-live process bound to the same port
# before starting a fresh one. Used by the docker runners.

set -euo pipefail
cd "$(dirname "$0")/.."

PORT=${PORT:-8039}
DATA=${DATA:-/tmp/biota-live-sangdb-bench.json}
mkdir -p "$(dirname "$DATA")"
[[ -f "$DATA" ]] || cat > "$DATA" <<'JSON'
{
    "items": [
        { "id": "a", "title": "Apple", "sku": "A", "is_active": true,
          "pricing": { "currency_code": "AUD", "unit_price_gross": "10" } },
        { "id": "b", "title": "Banana", "sku": "B", "is_active": true,
          "pricing": { "currency_code": "AUD", "unit_price_gross": "20" } },
        { "id": "c", "title": "Cherry", "sku": "C", "is_active": true,
          "pricing": { "currency_code": "AUD", "unit_price_gross": "30" } }
    ],
    "total": 3
}
JSON

# Kill any prior biota-live on this port.
if command -v lsof >/dev/null 2>&1; then
    lsof -ti tcp:"$PORT" 2>/dev/null | xargs -r kill -9 || true
fi

CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-/home/user/projects/.agent-work/cargo-target-sangdb-bench}
mkdir -p "$CARGO_TARGET_DIR"
export CARGO_TARGET_DIR

# Build (release is what we bench). If --dev, build debug for quick iteration.
cargo build --release -p biota-sheets --bin biota-live \
    --manifest-path /home/user/projects/biota/Cargo.toml \
    --features xlsx 2>/dev/null \
    || cargo build -p biota-sheets --bin biota-live \
       --manifest-path /home/user/projects/biota/Cargo.toml \
       --features xlsx

BIN="$CARGO_TARGET_DIR/release/biota-live"
[[ -x "$BIN" ]] || BIN="$CARGO_TARGET_DIR/debug/biota-live"

"$BIN" "127.0.0.1:$PORT" "$DATA" --no-persist &
echo $! > /tmp/biota-live-sangdb-bench.pid
sleep 0.5
echo "biota-live up on $PORT (pid $(cat /tmp/biota-live-sangdb-bench.pid))"
