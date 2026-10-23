#!/usr/bin/env bash
# nix/pin-multi.sh name=<repo> [name=<repo> ...]
# Lock this flake's private inputs from trusted checkouts, all in ONE `nix flake lock` run, then put the
# real URLs back (so the lock names github.com but carries the narHash of the pinned tree).
#   <repo> is any git repository (a local clone, or a URL you hold a credential for) that contains the
#   rev named in flake.nix; the rev is fetched into a scratch repository and checked out clean.
# Like hosting-runtime/nix/scripts/pin-input.sh, but that script locks one input at a time and so
# cannot work when more than one input is unfetchable (each run needs the others). Refuses an input
# that is not pinned by a 40-hex rev. Needs git, jq, nix.
set -euo pipefail
here="$(cd "$(dirname "$0")/.." && pwd)"
cd "$here"
work="$(mktemp -d)"; trap 'chmod -R u+w "$work" 2>/dev/null || true; rm -rf "$work"' EXIT
args=(); names=()
for pair in "$@"; do
  name="${pair%%=*}"; repo="${pair#*=}"
  decl="$( { { grep -A3 -E "^\s*${name} = \{" flake.nix | grep -m1 'url = '; true; };
            grep -m1 -E "^\s*${name}\.url = " flake.nix; true; } | head -n1 | sed -E 's/.*url = "([^"]+)".*/\1/')"
  [ -n "$decl" ] || { echo "input $name not in flake.nix" >&2; exit 2; }
  rev="$(sed -E 's/.*[?&]rev=([0-9a-f]{40}).*/\1/' <<<"$decl")"
  [[ "$rev" =~ ^[0-9a-f]{40}$ ]] || { echo "$name not pinned by rev" >&2; exit 2; }
  subdir="$(sed -nE 's/.*[?&]dir=([^&"]+).*/\1/p' <<<"$decl")"
  co="$work/$name"
  git init -q "$co"
  git -C "$co" fetch -q --depth=1 "$repo" "$rev"
  git -C "$co" checkout -q --detach "$rev"
  [ "$(git -C "$co" rev-parse HEAD)" = "$rev" ] || { echo "checkout of $name not at $rev" >&2; exit 3; }
  [ -z "$(git -C "$co" status --porcelain --untracked-files=no)" ] || { echo "$name checkout dirty" >&2; exit 3; }
  args+=(--override-input "$name" "git+file://${co}?rev=${rev}&shallow=1${subdir:+&dir=${subdir}}")
  names+=("$name:$(sed -E 's#^git\+##; s/\?.*$//' <<<"$decl")")
done
nix flake lock "${args[@]}" >/dev/null
tmp="$(mktemp)"
for n in "${names[@]}"; do
  # The lock node of a root input is not always named after the input: resolve it.
  node="$(jq -r --arg n "${n%%:*}" '.nodes.root.inputs[$n]' flake.lock)"
  # Restore the real URL; drop `ref` (the scratch checkout's branch name), the rev is what is locked.
  jq --arg n "$node" --arg u "${n#*:}" '.nodes[$n].locked.url = $u | .nodes[$n].original.url = $u | del(.nodes[$n].locked.ref)' flake.lock >"$tmp" && cp "$tmp" flake.lock
done
rm -f "$tmp"
for n in "${names[@]}"; do node="$(jq -r --arg n "${n%%:*}" '.nodes.root.inputs[$n]' flake.lock)"; echo "pinned ${n%%:*} ($node) narHash $(jq -r --arg n "$node" '.nodes[$n].locked.narHash' flake.lock)"; done
