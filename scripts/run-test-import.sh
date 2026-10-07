#!/bin/sh
# import-orphans subcommand test: stage a legacy JSONL file at the A7-discoverable path,
# run the import, verify the canonical store absorbs it and the legacy file is untouched.
set -u
DIR=$(mktemp -d)
export HOME="$DIR"  # so ~/.local/share/memoryfold/store.jsonl is inside $DIR
export MEMORYFOLD_STORE="$DIR/canonical"
BIN="/home/user-admin/factory/.target/mf-durable/debug/memoryfold-mcp"
LEGACY_DIR="$HOME/.local/share/memoryfold"
mkdir -p "$LEGACY_DIR"
LEGACY="$LEGACY_DIR/store.jsonl"
cat > "$LEGACY" <<'JSONL'
{"op":"record","scope":"billing","session":20731,"source":null,"text":"Billing backend is OpenMeter"}
{"op":"record","scope":"intent","session":20731,"source":null,"text":"intent main stopped compiling"}
{"op":"record","scope":"intent","session":20731,"source":null,"text":"the Pi gate Override modal hung unattended agents"}
{"op":"forget","id":1}
JSONL

echo "== legacy before import =="
ls -la "$LEGACY"
wc -l "$LEGACY"

echo "== DRY RUN =="
"$BIN" import-orphans --dry-run 2>"$DIR/dry.stderr" >"$DIR/dry.stdout"
cat "$DIR/dry.stderr"
cat "$DIR/dry.stdout"
echo "== canonical after dry run (should not exist) =="
ls "$DIR/canonical" 2>&1 || true

echo "== REAL IMPORT =="
"$BIN" import-orphans 2>"$DIR/imp.stderr" >"$DIR/imp.stdout"
cat "$DIR/imp.stderr"
cat "$DIR/imp.stdout"
echo "== canonical after import =="
ls "$DIR/canonical"
cat "$DIR/canonical/memoryfold.kvlog"

echo "== legacy after import (must be untouched) =="
ls -la "$LEGACY"
wc -l "$LEGACY"

echo "== recall from the canonical store =="
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_recall","arguments":{"query":"intent","limit":10}}}'
} | "$BIN" 2>"$DIR/recall.stderr" >"$DIR/recall.stdout"
cat "$DIR/recall.stderr"
cat "$DIR/recall.stdout"
