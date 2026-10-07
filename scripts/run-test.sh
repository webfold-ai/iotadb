#!/bin/sh
set -eu
DIR=$(mktemp -d)
export MEMORYFOLD_STORE="$DIR"
BIN="/home/user-admin/factory/.target/mf-durable/debug/memoryfold-mcp"
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"memory_record","arguments":{"text":"the fleet supervisor auto-binds the next ready task","scope":"fleet"}}}'
  echo '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_record","arguments":{"text":"Billing backend is OpenMeter, Meteroid is dead","scope":"billing"}}}'
  echo '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"memory_recall","arguments":{"query":"which task does the supervisor pick","limit":5}}}'
  echo '{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"doc_index","arguments":{"doc_id":"ops","text":"# Ops\n\n## Pages\n\nEach page carries an id and a header.\n\n## Hooks\n\nHooks run before and after each task.","format":"markdown"}}}'
  echo '{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"doc_search","arguments":{"query":"how are pages identified","max_hits":2}}}'
  echo '{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"memory_forget","arguments":{"id":0}}}'
  echo '{"jsonrpc":"2.0","id":8,"method":"tools/list"}'
} | "$BIN" 2>"$DIR/stderr.log" >"$DIR/stdout.log"
echo "--- stderr ---"
cat "$DIR/stderr.log"
echo "--- AOF wc ---"
wc -l "$DIR/memoryfold.kvlog" 2>/dev/null
echo "--- AOF head (first 3 lines, first 200 chars) ---"
head -3 "$DIR/memoryfold.kvlog" 2>/dev/null | cut -c1-200
echo "--- stdout head ---"
head -2 "$DIR/stdout.log" | cut -c1-200
