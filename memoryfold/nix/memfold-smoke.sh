#!/usr/bin/env bash
# nix/memfold-smoke.sh [path-to-memfold]
# Run the Nix-built `memfold` (local fused-retrieval CLI: add / retrieve / stats) for real against a
# throwaway store (MEMORYFOLD_STORE), and assert what it does. Every `memfold` call is its own process,
# so reading the store back after the adds is the restart-persistence test; the script also reopens
# after appending and checks the on-disk `.kvlog` lines.
#   nix/memfold-smoke.sh "$(nix build .#diag-memfold --no-link --print-out-paths)/bin/memfold"
# (`.#memfold` itself does not build at the pinned HEAD: docs/NIX.md, "Status".)
set -euo pipefail
cd "$(dirname "$0")/.."
export PATH=/nix/var/nix/profiles/default/bin:$PATH
mf="${1:-$(nix build .#memfold --no-link --print-out-paths)/bin/memfold}"
[ -x "$mf" ] || { echo "no executable at $mf" >&2; exit 2; }
store="$(mktemp -d)"; trap 'rm -rf "$store"' EXIT
export MEMORYFOLD_STORE="$store" HOME="$store/home"
pass=0; fail=0
ok()   { pass=$((pass+1)); echo "ok   $1"; }
bad()  { fail=$((fail+1)); echo "FAIL $1"; }
check() { local what="$1"; shift; if "$@"; then ok "$what"; else bad "$what"; fi; }
jq_() { jq -r "$1" <<<"$2"; }

echo "binary: $mf ($(stat -c %s "$mf") bytes)"
set +e; "$mf" help >/dev/null 2>&1; rch=$?; set -e; [ "$rch" -eq 0 ] && ok "help: exit 0" || bad "help: exit $rch"
set +e; "$mf" frobnicate >/dev/null 2>&1; rc=$?; set -e
[ "$rc" -eq 2 ] && ok "unknown command: exit code 2" || bad "unknown command: exit code $rc (want 2)"

# empty store: stats and retrieve work and say so
out="$("$mf" stats)"; [ "$(jq_ .count "$out")" = 0 ] && ok "stats on an empty store: count 0" || bad "stats on empty: $out"
out="$("$mf" retrieve "anything" --k 3)"; [ "$(jq_ '.hits|length' "$out")" = 0 ] && ok "retrieve on an empty store: no hits" || bad "retrieve on empty: $out"

# add
a0="$("$mf" add --session 1 --source doc-devil "The Tasmanian devil is a carnivorous marsupial found only on the island of Tasmania.")"
a1="$("$mf" add --session 1 "Kleis is the credential plane replacement for Unkey and Vault.")"
a2="$(printf 'Alice moved to Hobart in 2024 and works at Tasmanian Cloud.' | "$mf" add --session 2)"
[ "$(jq_ .id "$a0")$(jq_ .id "$a1")$(jq_ .id "$a2")" = 012 ] && ok "add: ids 0,1,2 (third record via stdin)" || bad "add ids: $a0 $a1 $a2"
[ "$(jq_ .count "$a2")" = 3 ] && ok "add: count 3" || bad "add count: $a2"
set +e; "$mf" add "   " </dev/null >/dev/null 2>&1; rc=$?; set -e
[ "$rc" -eq 1 ] && ok "add: empty text refused (exit 1)" || bad "add empty: exit $rc"

# retrieve: the right record is on top for three different questions
top() { jq_ '.hits[0].id' "$("$mf" retrieve "$1" --k 3)"; }
[ "$(top 'marsupial in Tasmania')" = 0 ] && ok "retrieve: 'marsupial in Tasmania' -> record 0" || bad "retrieve marsupial"
[ "$(top 'credential plane Unkey')" = 1 ] && ok "retrieve: 'credential plane Unkey' -> record 1" || bad "retrieve unkey"
[ "$(top 'where does Alice live')" = 2 ] && ok "retrieve: 'where does Alice live' -> record 2" || bad "retrieve alice"
out="$("$mf" retrieve "marsupial in Tasmania" --k 1)"
[ "$(jq_ '.hits|length' "$out")" -le 1 ] && ok "retrieve: --k 1 bounds the result" || bad "retrieve --k 1: $out"
[ "$(jq_ '.hits[0].text' "$out")" = "The Tasmanian devil is a carnivorous marsupial found only on the island of Tasmania." ] && ok "retrieve: text round-trips" || bad "retrieve text"
for f in score lexical semantic entity temporal; do jq -e ".hits[0].$f | numbers" >/dev/null <<<"$out" || bad "retrieve: hit has numeric $f"; done; ok "retrieve: hit carries score, lexical, semantic, entity, temporal"

# stats
out="$("$mf" stats)"
[ "$(jq_ .count "$out")" = 3 ] && [ "$(jq_ .memory_kvlog_bytes "$out")" -gt 0 ] && [ "$(jq_ .rel_kvlog_bytes "$out")" -gt 0 ] && ok "stats: count 3, both logs non-empty" || bad "stats: $out"

# on disk: the iotadb AOF twin (S\trec:N\t<hex msgpack>), the rel graph, the count file
[ "$(grep -c '^S	rec:[0-9]*	[0-9a-f]*$' "$store/memory.kvlog")" = 3 ] && ok "disk: memory.kvlog has 3 'S rec:N <hex>' lines" || bad "disk: memory.kvlog format"
grep -q '^S	memory:rec:2#mentions	entity:' "$store/rel.kvlog" && ok "disk: rel.kvlog records record 2's entities" || bad "disk: rel.kvlog"
[ "$(cat "$store/count")" = 3 ] && ok "disk: count file is 3" || bad "disk: count file"
# the record text is hex(msgpack) in the log: it must decode to the text we added
python3 - "$store/memory.kvlog" <<'PY' && ok "disk: record 2's hex decodes to the added text" || bad "disk: hex does not contain the text"
import sys
for line in open(sys.argv[1]):
    _, key, hexv = line.rstrip("\n").split("\t")
    if key == "rec:2":
        assert b"Alice moved to Hobart" in bytes.fromhex(hexv); sys.exit(0)
sys.exit(1)
PY

# restart persistence: a new process appends after the existing records and still answers about the old ones
a3="$("$mf" add --session 3 "The Hobart office runs on Tasmanian Cloud hosting.")"
[ "$(jq_ .id "$a3")" = 3 ] && [ "$(jq_ .count "$a3")" = 4 ] && ok "restart: next id is 3, count 4 (appended, not rewritten)" || bad "restart add: $a3"
[ "$(top 'marsupial in Tasmania')" = 0 ] && ok "restart: old record still retrieved" || bad "restart retrieve"
[ "$(grep -c '^S	rec:' "$store/memory.kvlog")" = 4 ] && ok "restart: memory.kvlog has 4 records" || bad "restart: memory.kvlog"

echo "$pass passed, $fail failed"
[ "$fail" -eq 0 ]
