# MEMORY-192: record / recall / forget on the shared iotaDB posting face

Orca item 192. The memory tools live in `telos-mcp` (webfold-ai/telos, `telos-hook/src/memory_tools.rs`) as a thin client of a
dedicated iotaDB instance; this repository holds the migration tool (`src/bin/memory_migrate.rs`, `memory-migrate`) and this note.
No memoryfold store, no per-session load, no new face: the data is the `memory` table of the durable posting face
(`POST /:table/posting/ingest`, `POST /:table/posting/delete`, `GET /:table/bm25`; `src/http.rs`, `src/posting_durable.rs`).

## Tools (telos-mcp)

| Tool | Arguments | Result | Bounds |
|---|---|---|---|
| `memory_record` | `text`, `scope?` (default `global`), `source?` | `{id, scope, durable: true}` after the server fsynced | text 8 KiB, scope 128 B, source 256 B |
| `memory_recall` | `query`, `scope?`, `limit?` (default 8) | `{memories: [{id, score, scope, source, ts, text}], truncated}`, `note` when a scope filter left fewer than `limit` | query 512 B, limit 20, text 2 KiB per hit, reply 32 KiB; unscoped asks the face for 4*limit hits, scoped for 1,000 (its maximum) |
| `memory_forget` | `{text, scope?}` (primary: the id is recomputed, so it cannot reach another scope) or `{id, scope}` (scope required, echoed) | `{id, scope, forgotten, final: true}` | FINAL: no tombstone, no undo |

The id is the first 8 bytes of SHA-256(scope, NUL, text), big-endian, masked to 53 bits, so the same text in the same scope is one document (an exact
repeat is an idempotent upsert) and the migration produces the same ids as live recording (pinned vectors in both repositories:
`("global","a fact") = 5360928627262043`, `("repo","a fact") = 502882347107593`). The payload carries `{scope, source, ts, text}`
because the BM25 route answers id, score and payload only.

**Semantics that are easy to get wrong.**

* **Scope is a namespace, not an access boundary.** The memory key reaches every scope of the instance; `scope` labels a memory and filters
  recall. Nothing here isolates one scope from another caller holding the key, and `{id, scope}` forget does not check the id against the scope
  named (the `{text, scope}` form cannot cross scopes because the id is recomputed from both).
* **Forget is final.** It deletes the document; there is no tombstone and no undo (memoryfold's retraction tombstones are not carried over).
* **An exact repeat of `memory_record` overwrites.** Same scope and text give the same id, so the stored `ts` and `source` are replaced by the
  repeat's, and for a migrated memory the legacy payload (`legacy_id`, `day`, `metadata`) is replaced too. It does not "change nothing".
* **Scoped recall is a post-filter on the top 1,000 matches** (the face's maximum `k`). When it returns fewer than `limit` hits the reply carries a
  `note` ("N of the top M matches of this query were in scope"): a match ranked below 1,000 for the query is not shown.

Not carried over from memoryfold: near-duplicate merge and supersede decisions, claim chains, retraction tombstones, the fused
lexical + hashed-semantic + entity + recency ranking, the doc tools.

## Credential and where it runs

* The tool reads a kleis key from the 0600 file named by `IOTADB_MEMORY_KEY_FILE` on every call and sends it as a bearer token; it never
  logs, echoes or stores it (test `record_sends_the_key_as_a_bearer_and_never_echoes_it`). `IOTADB_MEMORY_URL` defaults to `http://127.0.0.1:18081`
  (plain HTTP only; the client REFUSES a non-loopback host and `https://`, so the key never crosses a network in cleartext: use the loopback end of a tunnel). It refuses a key file with `mode & 0o077 != 0` (the error names the path only), and one call has one 20 s wall-clock deadline across connect, write and read.
* "Memory only" scope is not expressible in kleis today (one scope, `iotadb:access`, one tenant per server), so the memory data lives in a DEDICATED instance
  of the same binary with its own data directory and its own tenant `memory`: a key of that tenant reaches only memory data, and a key of another tenant is refused (measured below).
* Host: CT595 on mini1 (the pattern of `freighter-s3.service`: `iotadb-server` on loopback, own system user, `ProtectSystem=strict`). Capacity at the time of writing: 6.7 GB free
  memory, 27 GB free disk, loopback ports 18081/16380/15433 free (18080/16379/15432 are Freighter's). The unit below was NOT installed by this change; it is the owner's step.

```ini
# /etc/systemd/system/iotadb-memory.service (CT595)
[Unit]
Description=iotaDB memory instance (Orca item 192)
After=network-online.target
[Service]
User=iotadb-mem
ExecStart=/opt/iotadb-memory/bin/iotadb-server 18081 16380 15433
Environment=IOTADB_BIND=127.0.0.1
Environment=IOTADB_KLEIS_DIR=/var/lib/iotadb-memory/kleis
Environment=IOTADB_AUTH_TENANT=memory
Environment=IOTADB_DATA_DIR=/var/lib/iotadb-memory/data
UMask=0077
NoNewPrivileges=true
PrivateTmp=true
ProtectHome=true
ProtectSystem=strict
ReadWritePaths=/var/lib/iotadb-memory
Restart=on-failure
RestartSec=5
[Install]
WantedBy=multi-user.target
```

Key: on CT595, with the unit stopped, `iotadb-mint-key /var/lib/iotadb-memory/kleis memory laptop /root/memory.key` (creates the file 0600, prints only the key id), copy
the file to the laptop as `~/.config/iotadb/memory.key` (0600), start the unit. The laptop reaches it through a tunnel to the loopback port, for example
`ssh -N -J root@192.0.2.103 -L 127.0.0.1:18081:127.0.0.1:18081 root@192.0.2.103` (the route and the jump are an assumption, not tested here).
Session config: `IOTADB_MEMORY_URL=http://127.0.0.1:18081`, `IOTADB_MEMORY_KEY_FILE=$HOME/.config/iotadb/memory.key`.

## Migration of ~/.local/share/memoryfold (verified copy; nothing deleted or modified)

Done on the build box (`user@192.0.2.63`, directory `/home/user-admin/factory/mem192/`), staging only; production ingest is the owner's step with the same commands.

1. **Copy** (a file copy; only these two files; `archive/` and `harness/` were neither copied nor opened):
   `rsync -a --partial --inplace memoryfold.kvlog store.jsonl box:/home/user-admin/factory/mem192/src/`. `sha256sum` of source and copy are identical
   (`MANIFEST.src.sha256` = `MANIFEST.copy.sha256`): `memoryfold.kvlog` 465,079,075 B
   `7c3804cea77bc7ea11b3a75ed9d635916d41d6c572a534b860a0e406730bdb55`, `store.jsonl` 1,263,138 B
   `7cf960cb1154bbe4dc6b64b943c14a0172839d9d9ab1d3bcc231d7323bf10c2c` (full values; re-checked on the box after the fixes below).
2. **Decode on the box**: `memory-migrate decode src/memoryfold.kvlog decoded/` (streaming, one line resident; 3.1 s, peak RSS 25.5 MB).
   `counts.json`: 14,368 lines = 12,749 records (all `add`) + 1,619 docs + 0 forgets + 0 other lines + 0 unparsed; `reconciles: true`.
   Outputs: `records.jsonl` 5.9 MB, `docs.jsonl` 459 MB (the doc events, kept in the verified copy for a later folder-search decision; NOT ingested), `forgets.jsonl` empty.
3. **Ingest** (`memory-migrate ingest decoded/ URL KEYFILE`): the live set is records minus forgotten and superseded, `noop` dropped, keyed by the content id: 101 identical
   (scope, text) pairs collapse, so 12,749 records become **12,648** documents; ingested 12,648, table count after = 12,648.
4. **Verify**: (a) the posting.log of the stopped server, read with `PostingStore::open`, hashed over (id, SHA-256 of text) equals the same digest over the decoded
   records: `0f3de1246b40fbd1e7727556b7af8daffceef93448a9db83acb4e93bf3dba58a`, 12,648 documents, **match**; (b) 498 of 498 evenly spaced records are recalled by their six rarest words
   (AND) under their own id, and 300 of 300 again after a SIGKILL and restart.
   **What (a) is and is not:** the digest compares what the server stored with what `decode` produced, so it is an INGEST check. It is NOT an independent check of the decode: if `decode`
   misparsed or dropped a line, the expected side would be wrong in the same way and the digest would still match. The independent anchors are in step 4b.
4b. **Independent anchors** (`memory-migrate anchors <kvlog> [store.jsonl]`: raw byte-marker line counts, no JSON, no codec, no kvlog parsing; `grep -c` on the same markers gives the same numbers, run on the box):

    | source | raw count | what `decode` reported | agree |
    |---|---|---|---|
    | `memoryfold.kvlog` lines | 14,368 (`wc -l`; `grep -c '^S\te/'` 14,368) | `lines` 14,368, `set_lines` 14,368, 0 other, 0 unparsed | yes |
    | lines with `"op":"record"` | 12,749 | `records` 12,749 | yes |
    | lines with `"op":"forget"` | 0 | `forgets` 0 | yes |
    | lines with `"op":"doc"` | 1,619 | `docs` 1,619 | yes |
    | `store.jsonl` lines | 57 (55 with `"op":"record"`, 2 other) | not decoded | n/a |

    `store.jsonl` holds 55 record lines, not 12,749: it is a separate small file, not an independent copy of the journal, so it cannot anchor the journal count (it is reported, not reconciled; I did not compare its 55 records with the live set).
    So the raw line counts by event type agree with the decoded counts; that anchors the decode COUNT per event type, not the decoded TEXT (the text is only checked by the ingest digest and the 498/498 recall).
    Re-running `decode` with the fixed tool into a new directory produced `records.jsonl` and `docs.jsonl` byte-identical (`cmp`) to the first decode.
    **Collapsed duplicates (provenance).** `counts.json` now lists every collapse: 32 distinct (scope, text) ids absorbed 101 further records (12,749 - 101 = 12,648), each entry with the posting id, scope, SHA-256 of
    the text and ALL legacy ids merged (`collapsed_duplicates[]`; the last legacy id wins the stored payload, the others exist only in this list).
    **Output guard.** `decode` refuses an output directory equal to or inside the source directory (tested, including a not-yet-created and a `..` path); it never writes beside the journal.
    `ingest`, `stats` and `sample` refuse plain `http://` to a non-loopback host (https or loopback only) and give each request a 120 s total timeout.
5. Retire: the owner deletes `~/.local/share/memoryfold` after reading the receipt above. This change never touches it.

## Measurements (build box, release build, SYNTHETIC data only where stated)

* **telos-mcp RSS** (VmRSS, /proc): cold after `initialize` 2.6 MB; after `tools/list` 2.9 MB; after 1,000 memory_record calls 3.0 MB; after 10,000 records 3.0 MB; after 200 recalls
  (limit 20) 3.0 MB. Target < 30 MB: met. (The 10,000 test records are `rsstest N alpha beta gamma delta` strings, SYNTHETIC; the 12,648 migrated records are real.) Reproduce with `examples/memory_rss.rs`: `cargo run --release --example memory_rss -- <telos-mcp binary> http://127.0.0.1:PORT <key file> 10000 200` against a THROWAWAY instance (it writes the records and never forgets them); it prints `VmRSS` per stage. The figures above predate that example, which is the same drive (initialize, tools/list, N record calls, 200 recalls at limit 20) committed; re-measure with it before relying on the third digit.
* **Server RSS** (the shared instance, not the session): empty 8.6 MB; 22.6 MB after ingesting the 12,648 migrated records; 120 MB after 10,000 more (the cached segment is rebuilt after a write);
  after a SIGKILL restart 21.5 MB cold (replays posting.log), 56 MB after 200 recalls.
* **Durability**: after SIGKILL and restart the table count is unchanged (22,648 in the run with the 10,000 test records, 12,648 in the clean run) and recall still finds the records.
* **Refusals**: no key, a garbage key and a key of another tenant all answer 401.
* **Recall quality** (the labelled held-out set of docs section 10, 64 cases, same cases and split; the fused ranking is `memory::evaluate`, the posting row is `PostingStore::bm25` as the tools use it):

| evidence recall | @1 | @5 | @10 | query time (median) |
|---|---|---|---|---|
| fused ranking (the memoryfold ranking; baseline of #126) | 0.3438 | 0.5625 | 0.6250 | 712 us |
| posting-face BM25 (these tools) | 0.4062 | 0.6094 | 0.7344 | 47 us |

On this set keyword recall is not worse than the fused ranking; it is better at every cut. Limits: the set is English technical prose where the question is a heading and the gold record its body, which favours
lexical matching, and 64 cases cannot resolve small differences; nothing here measures conversational memories.

**Size of the gap.** In cases: posting BM25 26 / 39 / 47 of 64 at @1 / @5 / @10 against the fused ranking 22 / 36 / 40 of 64, a difference of 4, 3 and 7 cases. At n = 64 that is not resolved: read the table as "keyword recall is not worse here", not as "better".

**Generic-probe finding (not data loss).** A first `sample` probed each record with six generic words joined with OR and found only 47 % of the sampled records in the top 10. The data was intact (the digest matched and every record is stored); BM25 OR ranking puts records that share many common words above the one probed. The probe was changed to the record's six RAREST words with AND, which found 498 of 498. Consequence for the tools: recall by a few generic words is a weak query; a rare term finds the record. This is a property of the ranking, measured here on the migrated set, not a defect of the store.

## Tests

* telos: `cargo test -p telos-hook --bin telos-mcp` (memory_tools: scripted-server tests for record, recall, forget, the bearer key never echoed, scope filter, reply cap, oversize refusal before any connection,
  a refused key, a missing key file variable named; pinned id vectors).
* iotadb: `cargo test -p iotadb --bin memory_migrate` (id vector; output dir equal to or inside the source refused; plain http loopback-only; decode lists the collapsed duplicates with all legacy ids and the raw-marker anchors agree), plus the staging runs above (restart durability and the RAM-only control are the existing `iotadb-server/tests/posting_restart.rs`).
