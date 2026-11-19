# Adapter: integrating iotadb-log into the parent iotadb crate

The parent iotadb crate cannot build on this machine because hashtrinity is
on gitlab (unreachable from the box). The adapter is therefore
**not tested** in this branch and lives as documentation only — see
`COULD NOT TEST` below.

## What the adapter looks like

```rust
// In iotadb/src/workflow/store.rs (the existing DurableStore):

use iotadb_log::{
    Log as SdbLog, FsyncPolicy, IterRecord, Reader, Writer, FileWriter,
};
use std::path::Path;

pub struct DurableStore {
    log: SdbLog<FileWriter>,
    // node: BTreeMap<WfId, Vec<Event>>, // unchanged
    // adj: BTreeMap<WfId, Vec<WfId>>, // unchanged
}

// Open: replaces the read-the-whole-file path with iotadb-log's replay.
pub fn open(log_path: impl AsRef<Path>) -> std::io::Result<Self> {
    let path = log_path.as_ref().to_path_buf();
    let writer = FileWriter::open_append(&path)?;
    let policy = FsyncPolicy::EveryRecord;
    let (log, _rep) = SdbLog::open(writer, path.clone(), policy)?;
    // Replay the log into the in-memory maps (same shape as before).
    let mut node: BTreeMap<WfId, Vec<Event>> = BTreeMap::new();
    let mut adj: BTreeMap<WfId, Vec<WfId>> = BTreeMap::new();
    for rec in log.read_from(0) {
        let rec = rec?;
        let line = std::str::from_utf8(&rec.payload).unwrap_or("");
        // Parse the legacy S/D line shape (the existing parser).
        // ... (insert into node/adj as the current code does)
    }
    Ok(Self { log, node, adj })
}

// Append: append the legacy line bytes (NOT a separate S/D-shaped frame;
// use the legacy format the existing store writes) into the new log. The
// adapter writes the SAME `S\t{k}\t{v}\n` lines as today, gaining only the
// CRC + framing + fsync from iotadb-log.
pub fn append(&mut self, wf: &str, event: Event) -> std::io::Result<()> {
    let line = format!("S\t{}:{}\t{}", wf, event.event_id, encode(&event));
    self.log.append(line.as_bytes())?;
    self.node.entry(wf.to_string()).or_default().push(event);
    Ok(())
}

// link: same shape, same line format.
pub fn link(&mut self, parent: &str, child: &str) -> std::io::Result<()> {
    let line = format!("S\t@edge:{}\t{}", parent, child);
    self.log.append(line.as_bytes())?;
    self.adj.entry(parent.to_string()).or_default().push(child.to_string());
    Ok(())
}
```

## Why this is unblock-tested

The existing `store.rs` test suite exercises `state_survives_restart`,
`graph_survives_restart`, and `torn_final_record_is_truncated`. The
adapter should make all three pass:

- `state_survives_restart`: the new `append` writes through iotadb-log;
  `open` reads through iotadb-log; the in-memory maps are rebuilt
  identically from the same line bytes.
- `graph_survives_restart`: same — `link` writes the `@edge:` line, `open`
  reads it back, the adjacency list is rebuilt.
- `torn_final_record_is_truncated`: iotadb-log's recovery scans the file
  from offset 0 and drops anything past the longest valid prefix. A torn
  final S/D line has no trailing `\n`, so the recovery finds the longest
  prefix that ends in a valid record (which is exactly what the existing
  code does, but via iotadb-log's framing rather than via a hand-rolled
  `txt.split('\n')`).

**This branch only delivers the `iotadb-log/` crate itself.** Wiring it
into `iotadb/src/workflow/store.rs` is the follow-up commit once the
parent crate can build again.

## COULD NOT TEST

The build box cannot reach gitlab.example.invalid, so any path dependency
to hashtrinity fails. The parent iotadb crate therefore does not build on
the box, and the adapter above could not be compiled or tested there. The
unit tests on the `iotadb-log` crate are the only ones this branch can
prove.
