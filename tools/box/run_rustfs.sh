#!/bin/sh
# tools/box/run_rustfs.sh — start the local rustfs container for the G4 build box.
# Throwaway credentials, loopback bind only, g4- prefix so cleanup never touches
# other agents' containers.
#
# Usage (called by run_bench.sh on the box):
#   sh tools/box/run_rustfs.sh start <port> <data_volume> <access_key> <secret_key>
#   sh tools/box/run_rustfs.sh stop  <port> <data_volume>
set -eu
ACTION="$1"
PORT="${2:-19000}"
VOL="${3:-g4-rustfs-data}"
AK="${4:-g4ak}"
SK="${5:-g4sk}"
case "$ACTION" in
  start)
    # Remove any prior g4- rustfs container/volume from a previous run; we OWN
    # this prefix and the brief authorizes removing g4- prefixed things.
    docker rm -f g4-rustfs >/dev/null 2>&1 || true
    docker volume rm -f "$VOL" >/dev/null 2>&1 || true
    docker volume create "$VOL" >/dev/null
    docker run -d --name g4-rustfs \
      --restart=no \
      -p "127.0.0.1:${PORT}:9000" \
      -p "127.0.0.1:${PORT}:9001" \
      -e RUSTFS_ACCESS_KEY="$AK" \
      -e RUSTFS_SECRET_KEY="$SK" \
      -e RUSTFS_REGION=us-east-1 \
      -e RUSTFS_BUCKET=g4-sangdb \
      -v "${VOL}:/data" \
      rustfs/rustfs:latest >/dev/null
    # Wait for the port to come up (rustfs takes a few seconds).
    for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
      if curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:${PORT}/" 2>/dev/null | grep -qE '^(200|307|400|403|404)$'; then
        echo "g4-rustfs up on 127.0.0.1:${PORT}" >&2
        exit 0
      fi
      sleep 1
    done
    echo "g4-rustfs failed to start within 20s" >&2
    docker logs g4-rustfs >&2 || true
    exit 1
    ;;
  stop)
    docker rm -f g4-rustfs >/dev/null 2>&1 || true
    docker volume rm -f "$VOL" >/dev/null 2>&1 || true
    echo "g4-rustfs stopped" >&2
    ;;
  *)
    echo "usage: $0 start|stop <port> <volume> <ak> <sk>" >&2
    exit 2
    ;;
esac
