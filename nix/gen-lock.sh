#!/usr/bin/env bash
# Regenerate nix/Cargo.lock for the tree the flake actually builds (the sources plus the flake's
# .cargo/config.toml [patch] for hashtrinity). Needs network and a credential for the private git
# dependencies (cargo resolves crates.io and the git dependencies). Lock-update job only.
#   nix/gen-lock.sh            sync nix/Cargo.lock with the manifest, keeping locked versions
#   nix/gen-lock.sh --update   re-resolve everything to the newest versions
#   nix/gen-lock.sh --check    fail if nix/Cargo.lock does not match the manifest
# The first run (no nix/Cargo.lock yet) starts from the repository's own Cargo.lock.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_NET_GIT_FETCH_WITH_CLI=true
tmp="$(mktemp -d)"; trap 'chmod -R u+w "$tmp"; rm -rf "$tmp"' EXIT
cp -r "$(nix build .#memoryfold-tree --no-link --print-out-paths)/." "$tmp/"
chmod -R u+w "$tmp"
start=nix/Cargo.lock; [ -f "$start" ] || start=Cargo.lock
case "${1:-}" in
  --check)  cp "$start" "$tmp/Cargo.lock"
            (cd "$tmp" && cargo metadata --locked --format-version 1 >/dev/null) && echo "nix/Cargo.lock is current" ;;
  --update) (cd "$tmp" && cargo generate-lockfile >/dev/null)      # re-resolve everything to the newest versions
            cp "$tmp/Cargo.lock" nix/Cargo.lock; echo "regenerated nix/Cargo.lock" ;;
  *)        cp "$start" "$tmp/Cargo.lock"                           # keep every locked version, only add/remove entries
            (cd "$tmp" && cargo metadata --format-version 1 >/dev/null)
            cp "$tmp/Cargo.lock" nix/Cargo.lock; echo "synced nix/Cargo.lock" ;;
esac
