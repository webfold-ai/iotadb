# scripts/ — end-to-end stdio probes for memoryfold-mcp

Three shell scripts that drive the live `memoryfold-mcp` binary over JSON-RPC
stdio. Each one is a small assertion: run the binary, send a small request
stream, inspect the reply stream and the on-disk `.kvlog`.

These are NOT `cargo test` tests. They are run on the build box (the
brief says `box-run <worktree> -- <cargo cmd>`), they require the
`memoryfold-mcp` binary to already exist on the box, and they assume the
box has the same PATH as the worker.

## Building first

```sh
/home/user/.claude/bin/box-run . -- cargo build --bin memoryfold-mcp
```

The box puts the build artefact at
`/home/user-admin/factory/.target/mf-durable/debug/memoryfold-mcp` (the
binary path the scripts hard-code).

## scripts/

- `run-test.sh` — initialize, record two memories, recall, doc_index,
  doc_search, forget, tools/list. Inspects the AOF on disk to confirm
  the lines written.
- `run-test-restart.sh` — session 1 writes 3 records + 1 forget; session 2
  (a fresh process) recalls, forgets, recalls. Confirms `durable: true`
  on every reply and that id=0 and id=2 are visible after the restart
  while id=1 is not.
- `run-test-import.sh` — stages a legacy JSONL at
  `$HOME/.local/share/memoryfold/store.jsonl`, runs
  `memoryfold-mcp import-orphans --dry-run`, then runs the real import
  and recalls from the canonical store. Confirms the legacy file is
  untouched.
