#!/bin/sh
# Restart-survival test: write, kill, restart, read, verify.
set -eu
DIR=$(mktemp -d)
export MEMORYFOLD_STORE="$DIR"
BIN="/home/user-admin/factory/.target/mf-durable/debug/memoryfold-mcp"

echo "== SESSION 1: record three memories, then exit =="
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_record","arguments":{"text":"the fleet supervisor auto-binds the next ready task","scope":"fleet"}}}'
  echo '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_record","arguments":{"text":"Billing backend is OpenMeter, Meteroid is dead","scope":"billing"}}}'
  echo '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"memory_record","arguments":{"text":"the Pi gate Override modal hung unattended agents","scope":"intent"}}}'
  echo '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"memory_forget","arguments":{"id":1}}}'
} | "$BIN" 2>"$DIR/s1.stderr" >"$DIR/s1.stdout"
echo "s1.stderr: $(cat "$DIR/s1.stderr")"
echo "s1 stdout last 100 chars: $(tail -c 200 "$DIR/s1.stdout")"

echo "== SESSION 2: recall from disk =="
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_recall","arguments":{"query":"which task does the supervisor pick","limit":5}}}'
  echo '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_forget","arguments":{"id":2}}}'
  echo '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"memory_recall","arguments":{"query":"which task does the supervisor pick","limit":5}}}'
} | "$BIN" 2>"$DIR/s2.stderr" >"$DIR/s2.stdout"
echo "s2.stderr: $(cat "$DIR/s2.stderr")"
echo "s2 stdout:"
cat "$DIR/s2.stdout" | head -10
echo "== AOF on disk =="
wc -l "$DIR/memoryfold.kvlog"
cat "$DIR/memoryfold.kvlog"
