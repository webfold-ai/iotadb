# The blob face

Streaming, content-addressed storage for large immutable objects (OCI layers first). Code: `src/blob.rs` (engine, in the
`iotadb` crate) and `iotadb-server/src/blob_http.rs` (the HTTP listener). Items 202 / 204a.

This file is the client contract: a client (Freighter's `IotaDbBlobBackend`) can be written from it without reading the code.

## Deviation: its own listener, and why

The blob face is NOT a route on the server's main HTTP port. The servelet HTTP stack iotaDB is pinned to (rev 098a594,
`servelet-h1/src/wire.rs`, `read_request_buffered`) reads the whole request body into a `Vec` before any handler runs and refuses a
body over 8 MiB, so no route there can stream a PUT, whatever the handler does. The blob face therefore runs a small HTTP/1.1
listener of its own (`blob_http.rs`) on `IOTADB_BLOB_PORT`.

The eventual fix is a **servelet change, in another repository** (`webfold-ai/servelet`): a streaming-request-body seam (a route that
opts in receives the body as an async reader with its own limit instead of a buffered `Vec`), then a servelet pin bump in this repo's
`Cargo.toml` and the blob routes mounted on the main router behind the existing gate. That needs its own item in that repository; it
is not done and not started here. Until then this listener is the supported path, with the subset below.

## Enabling it

| Setting | Meaning |
| --- | --- |
| `IOTADB_BLOB_PORT=<port>` | Turns the face on. **No default: unset means off.** Needs `IOTADB_DATA_DIR`; the server refuses to start without it. Not mounted when `IOTADB_NODE_ROLE` is not `all`. |
| bind address | `IOTADB_BIND`, **default `127.0.0.1`** (same as every face). A non-loopback bind needs `IOTADB_ALLOW_NON_LOOPBACK_BIND=<that address>`. |
| TLS | The server's own TLS configuration (`tls.rs`) applies to this listener too. |
| auth | The same kleis check as the other faces: `IOTADB_KLEIS_DIR` + `IOTADB_AUTH_TENANT`. Without them the server refuses to start unless `IOTADB_ALLOW_UNAUTHENTICATED=i-understand-every-face-is-open` (loopback only, tests). There is no unauthenticated route. |
| `IOTADB_BLOB_CHUNK=min,avg,max` | Chunking bytes. Default 262144,1048576,4194304. |
| `IOTADB_BLOB_MAX_BYTES` | Largest `Content-Length` a PUT may declare. Default 64 GiB. |
| `IOTADB_BLOB_MAX_CONNS` | Connections served at once. Default 256; one more is answered `503` and closed. |

One server process per data directory: a second process on the same directory is refused (`blob/refs.lock`).

## The HTTP contract

All requests are HTTP/1.1 with keep-alive. Every route needs the credential; authentication runs on the request head, before the path
is looked at and before any body byte is read.

**Auth header:** `Authorization: Bearer <kleis key>`. The key must belong to the server's tenant and carry scope `iotadb:access`.
No `Basic`, no query-string keys. `401` = missing/unknown/wrong-tenant key (`www-authenticate: Bearer`), `403` = valid key without the scope.

**Names:** the path after `/blob/` is the blob name, used raw (no percent-decoding). `^[0-9A-Za-z_./:-]{1,200}$`, and in addition no `..`
anywhere, no leading or trailing `/`, no `//`, no `.` segment, and no name ending in `/mount`. Anything else is `400 invalid_name`
before any side effect. A client should map an OCI digest to a name such as `oci/blobs/sha256-<hex>` (the native chunk key is BLAKE3, so the
SHA-256 is the name; the server verifies it while streaming).

| Operation | Request | Success | Notes |
| --- | --- | --- | --- |
| push | `PUT /blob/<name>`, **`X-Content-Sha256: <64 lowercase hex>`** (optionally `sha256:` prefixed), **`Content-Length: <n>`** | `201`, body `{"size":N,"sha256":"<hex>","chunks":K}`, `ETag: "<sha256>"` | The header is required (`428 digest_required` without it). Chunked request bodies are not supported (`411 length_required`). `Expect: 100-continue` is honoured. Re-PUT of a name replaces it atomically; re-PUT of identical content is fine. |
| exists / size | `HEAD /blob/<name>` | `200`, `Content-Length`, `X-Content-Sha256`, `Accept-Ranges: bytes`, `ETag` | `404` if absent. No body on any HEAD response, errors included. |
| pull | `GET /blob/<name>` | `200`, same headers, body streamed | A chunk that fails its integrity re-check cuts the connection mid-body: a short body against `Content-Length` is an error, never wrong bytes. Verify against `X-Content-Sha256` if you want the whole-object check. |
| range | `GET` + `Range: bytes=a-b` \| `a-` \| `-n` | `206`, `Content-Range: bytes a-b/size`, `Content-Length` of the part | `b` past the end is clamped. Start at or past the size, or `-0`, or any range on an empty blob: `416` with `Content-Range: bytes */size`. A syntactically unusable header (`bytes=5-2`, `items=`, multiple ranges `0-1,5-6`) is ignored and the whole object is served `200`. |
| delete | `DELETE /blob/<name>` | `204`, no body | `404` if absent. Removes the NAME only: **no bytes are freed until `iotadb-blob-gc` runs**, see "Garbage". |
| mount | `POST /blob/<dst>/mount?from=<src>` (no body) | `201`, body `{"size":N,"sha256":"<hex>","chunks":K,"copied_bytes":0}` | One journal record for a changed mount, no bytes copied; an unchanged reference is a no-op. `404` if `<src>` is absent. An existing `<dst>` is replaced. `from` must be the only parameter and a valid name. |

**Errors:** every error except HEAD's and the connection-cap `503` has `Content-Type: application/json` and the body
`{"error":"<code>","message":"<text>"}`; the message never echoes the request's name. Codes: `invalid_name` 400, `bad_digest` 400,
`bad_request` 400, `digest_required` 428, `length_required` 411, `too_large` 413, `digest_mismatch` 422 (message names the expected
and the actual SHA-256), `not_found` 404, `method_not_allowed` 405 (with `Allow`), `range_not_satisfiable` 416, `unauthorized` 401,
`forbidden` 403, `head_too_large` 431, `busy` 503, `corrupt` 500, `io` 500. A digest mismatch leaves no name and no ref.

**Connection behaviour a client must expect:** a refusal that happens before the request body was read (auth, name, missing/bad
header, size limit) is sent with `Connection: close`, and a client still writing its body may get a reset: read the response, do not
treat the reset as the answer. A body that stalls for 30 s, or ends early, abandons the upload with nothing visible. The request
head must arrive within 10 s.

**What this face does not have:** OCI-style resumable upload sessions (`POST` start, `PATCH` chunks, `PUT` finish). It takes the whole
blob in one `PUT`. A registry front-end that must accept `PATCH` chunks has to stage them itself (on its own disk) and `PUT` once on commit;
a resumable append session is a possible follow-up, not built.

## Storage and durability

Under `<IOTADB_DATA_DIR>/blob/`: `chunks/<2 hex>/<rest>` (BLAKE3 of the chunk, the lake's layout), `manifests/<2 hex>/<rest>` (BLAKE3 of
the manifest text), `refs.log` (the `iotadb-log` CRC-framed journal, fsync per record) and `refs.lock`. The manifest lists

`(BLAKE3, byte length)` per chunk, which is the offset table range reads use, plus the blob's SHA-256.
A push makes each chunk durable as it completes (temp file, fsync, rename, directory fsync), then the manifest, and only then appends ONE
record to `refs.log` if the selected reference changes. A crash before that record leaves the name as it was. Names exist only in the journal; they are never file system
paths. Chunk reads re-hash the bytes. RAM per upload is one chunk (at most `max`) plus a 256 KiB read buffer.

**What a restart does with `refs.log`** (every `refs.log` record is at most 267 bytes of payload, so the scan knows what a real record can be):

- *A record whose declared length is larger than 267 bytes, or a bad checksum with more bytes after it, is damage.* The server refuses to start and the
  file is left untouched. This includes a length field damaged to any larger value, in any record that is not the very last one.
- *A zero-filled tail* (the crash case) is dropped silently-but-reported; nothing is lost.
- *A damaged or cut-short LAST record, whose length is still at most 267, looks exactly like a torn write.* It is dropped (its push was never acknowledged, or the last record is damaged),
  the server prints a line naming the offset and byte count at start, and **the dropped bytes are kept in `blob/refs.log.torn.<offset>`**. At most
  one frame (275 bytes) can ever be dropped this way; a larger invalid tail is refused as damage, and so is a last record whose declared length exceeds 267. A length flipped to a
  value of at most 267 that merely reads as "cut short" is indistinguishable from a torn write; the saved copy is how an operator tells.
- *`refs.log` deleted or emptied* is an empty server: every name is gone and the chunks remain on disk (re-pushing a blob re-uses them). The server
  does not notice. Do not run garbage collection on such a store: see "Garbage".

Chunking is content-defined with blob-sized bounds, not the lake's 64 / 256 / 1024 bytes.

**Dedup verifies bytes.** A chunk or manifest file of the right length is compared byte for byte with the incoming bytes and rewritten (atomic rename)
when it differs, so re-pushing the same content repairs a same-length damaged file. The cost is one read of each already-stored chunk on a push.

## Notes on the HTTP subset

- Two `Authorization` headers: the first is used. Two different `Content-Length` values are refused; a `Content-Length` of digits with leading zeros
  (`007`) or surrounding spaces is accepted as its number.
- Connections are admitted before they authenticate. A client that opens `IOTADB_BLOB_MAX_CONNS` (default 256) connections and sends nothing holds them
  until each is closed by the 10 s head timeout, or 60 s idle between requests, and other clients get `503` meanwhile. Put the listener behind a
  network boundary; this is the same exposure as any unauthenticated-at-accept listener.

## Garbage and `iotadb-blob-gc`

`DELETE`, an aborted upload and a refused upload (digest mismatch, killed connection) remove or never create the NAME but leave their chunk
and manifest files on disk. **`DELETE` frees no disk by itself.** The space comes back when the offline collector runs:

```
iotadb-blob-gc <IOTADB_DATA_DIR> [--dry-run] [--list] [--throttle-us N] [--expect-removed N] [--allow-empty] [--accept-torn-tail]
```

Mark-sweep from the names: every name's manifest is read and its chunks are live; every chunk file no live manifest names, every manifest file no name
points at, and every stranded temp file is removed. Only **regular files named as 64 lowercase hex** (2 + 62, in a two-hex bucket directory) are
considered, plus stranded temp files of the exact pattern `<62 hex>.tmp.<digits>.<digits>`. A symlink (a bucket or a file), a file that merely
contains `.tmp.` in its name, and anything else is left alone and counted as `foreign_files`. It prints `key=value` lines (`live_blobs`, `live_chunks`,
`files_seen`, `would_remove` for a dry run or `removed` for a real one, `removed_chunks`, `removed_chunk_bytes`, `removed_manifests`, `removed_tmp`,
`foreign_files`, `missing_live_chunks`); `--list` adds one `would_remove <path>` / `remove <path>` line per file. Exit 0 done, 1 refused or failed, 2 usage.

**What it refuses (exit 1, nothing removed)**, because each of these looks like a store that lost names, and collecting would then delete their data:

- *The journal names no blob while chunk or manifest files exist* (`refs.log` deleted, emptied or never written). Override for a deliberate wipe: `--allow-empty` (a wipe removes more than half the files, so the real run also needs `--expect-removed N` from a dry run that was given `--allow-empty`).
- *The journal ends in bytes that are not a whole record, or a `refs.log.torn.*` copy exists* (a server start dropped a record: a name may be missing).
  Review it, then `--accept-torn-tail`. The server never deletes `refs.log.torn.*` files: move them away after review, or every collection refuses.
- *A live manifest is missing or unreadable.* (A live chunk that is missing is reported as `missing_live_chunks`, not repaired.)
- *The plan removes more than half of the files* and `--expect-removed N` is not given, or N differs from the plan. Run `--dry-run` first and pass its
  `would_remove` number. This catches a journal that silently lost records.
- *A removal fails* (it stops at the first error; every blob still reads; run it again).

**It never creates or truncates `refs.log`**, and a dry run takes no write lock and changes nothing. **A dry run always reports** (counts, and `--list` for the files) and never needs `--expect-removed`: the number gate applies to the real run only, and a dry run is how you get the number. The empty-journal and lost-tail refusals apply to dry runs too. A dry run takes a SHARED lock on `blob/refs.lock`, which a running server holds exclusively, so **a dry run beside a running server is refused** (exit 1) like a real run: stop the server first.

- **Offline.** A real run takes `blob/refs.lock`, so it refuses while a server has the directory open: stop the server, run it, start the server. There is
  no online mode and no HTTP route for it, so it cannot race an upload. (The library call `BlobStore::gc` refuses with `busy` while an upload is in flight,
  and uploads get `503 busy` while it runs.)
- **Safe to kill.** Only unreferenced files are removed, one at a time. A `kill -9` mid-run leaves every name readable; run it again to finish.
- **In the Docker image** as `/usr/local/bin/iotadb-blob-gc` (next to `iotadb-server`). Run it in a SEPARATE container on the data volume with the server container STOPPED
  (it takes the store's lock): `docker run --rm -v <volume>:/data --entrypoint iotadb-blob-gc <image> /data --dry-run`, then again with `--expect-removed N`. The image's
  `iotadb` user (uid 10001) owns `/data`, so the collector runs as the same user as the server.
- `refs.log` is not compacted (it grows by one record per push, mount and delete).

## Staging: can it be enabled on an existing iotaDB?

I have not inspected or touched any staging instance (the staging side or the memory container); this is what the face needs, from the code:

1. The server binary built from a revision that contains this PR (the face is compiled into `iotadb-server`; there is no separate service).
2. `IOTADB_BLOB_PORT` set, and that port published (the Dockerfile exposes only 8080, 6379, 5432). `IOTADB_DATA_DIR` must already be a persistent
   volume (the Docker image mounts `/data`); the blob bytes live there, so size the volume for the blobs (space from deletes comes back only when `iotadb-blob-gc` is run with the server stopped).
3. A kleis key with scope `iotadb:access` for Freighter, sent as `Authorization: Bearer`. For a non-loopback bind: `IOTADB_BIND=<addr>` with
   `IOTADB_ALLOW_NON_LOOPBACK_BIND=<addr>`, and TLS, because the key travels in the request.
4. A restart of the server (the listener is created at start). Existing faces are unaffected when the variable is unset.

A fresh instance on the memory container needs the same four things plus a data volume and a kleis directory for the tenant.

## Tests

`cargo test -p iotadb --lib blob::` (engine, incl. the mutation table and the write-order trace) and
`cargo test -p iotadb-server --test blob_face` (the real server: restart, SIGKILL, auth, hostile names, range and mount edges, limits); add
`--features mutants` for the three server-level mutant rows. The measurement is `iotadb-server/tests/blob_acceptance.rs` (`--ignored`).
The S3 face is unchanged (its defects are items 204b / 218).
Garbage collection: `cargo test -p iotadb --lib blob::` (the GC rows and mutants) and `cargo test -p iotadb-server --test blob_gc` (the real binaries, incl. SIGKILL of a collection mid-way; `--features mutants` for the three collector mutant rows).
Journal damage and the collector gates: `cargo test -p iotadb --lib blob::` rows `a_length_field_damaged...`, `a_zero_filled_tail...`, `a_damaged_last_record...`, `gc_offline_is_read_only...`; `cargo test -p iotadb-server --test blob_gc`.
