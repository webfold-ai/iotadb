# The blob face

Streaming, content-addressed storage for large immutable objects (OCI layers first). Code: `src/blob.rs` (engine, in the
`iotadb` crate) and `iotadb-server/src/blob_http.rs` (the HTTP listener). Item 202 / 204a.

## What it does

| Operation | Route | Behaviour |
| --- | --- | --- |
| push | `PUT /blob/<name>` + `X-Content-Sha256: <64 hex>` + `Content-Length` | Streams the body in bounded RAM (one chunk, at most 4 MiB, plus the chunk list). SHA-256 is computed while streaming. Digest mismatch is refused `422 digest_mismatch` before any ref moves. Success is `201`. |
| pull | `GET /blob/<name>` | Streams chunk by chunk, each chunk re-hashed (BLAKE3) before it is sent. `Range: bytes=a-b`, `a-`, `-n` answer `206` with `Content-Range`; outside the object is `416`. A multi-range or malformed `Range` is served whole. A chunk that fails its re-hash cuts the connection mid-body. |
| exists | `HEAD /blob/<name>` | `200` with `Content-Length` and `X-Content-Sha256`, or `404`. |
| delete | `DELETE /blob/<name>` | Removes the NAME. **The chunk and manifest bytes stay on disk until a garbage collector exists** (item 202 PR-B). |
| mount | `POST /blob/<name>/mount?from=<other>` | One ref record. No chunk or manifest bytes are copied. |

OCI digests map to names the caller chooses, for example `oci/blobs/sha256-<hex>`. The native chunk key is BLAKE3, so
a SHA-256 cannot be a chunk key; it is the name, and the server verified it while streaming.

## Storage

Under `<IOTADB_DATA_DIR>/blob/`: `chunks/<2 hex>/<rest>` (BLAKE3 of the chunk, the lake's layout), `manifests/<2 hex>/<rest>`
(BLAKE3 of the manifest text) and `refs.log` (the `iotadb-log` CRC-framed journal, fsync per record). The manifest lists
`(BLAKE3, byte length)` per chunk, which is the offset table range reads use, and the blob's SHA-256.

A push makes each chunk durable as it completes (temp file, fsync, rename, directory fsync), then the manifest, and only then
appends ONE record to `refs.log`. A crash before that record leaves the name as it was. Names exist only in the journal; they
are never file system paths.

Chunking is content-defined with blob-sized bounds, default 256 KiB / 1 MiB / 4 MiB (`IOTADB_BLOB_CHUNK=min,avg,max`), not the
lake's 64 / 256 / 1024 bytes.

## Names

`^[0-9A-Za-z_./:-]{1,200}$`, checked on the raw path (no percent-decoding), plus: no `..` anywhere, no leading or trailing `/`,
no `//`, no `.` segment, no name that ends in `/mount` (the mount route's segment).

## Running it

`IOTADB_BLOB_PORT=<port>` with `IOTADB_DATA_DIR` set. Off otherwise; not mounted on a node whose role is not `all`. Optional:
`IOTADB_BLOB_CHUNK`, `IOTADB_BLOB_MAX_BYTES` (default 64 GiB; a larger `Content-Length` is refused `413` before the body is read).
Authentication is the same kleis check as the other faces (`Authorization: Bearer <key>`, scope `iotadb:access`), run on the request head
before the path is looked at; the same `IOTADB_BIND` and TLS configuration apply.

## Why its own port, and what is not covered

The servelet HTTP stack iotaDB is pinned to (rev 098a594) reads the whole request body into memory and refuses more than 8 MiB, so no
route on the main HTTP port can stream a PUT. The blob listener therefore parses a small HTTP/1.1 subset itself: `Content-Length`
request bodies only (a chunked PUT is `411`), no pipelining beyond keep-alive. A streaming-body seam in servelet would let this move to
the main port.

Not done here: chunk GC (aborted, refused and deleted blobs' chunks are not reclaimed); `refs.log` compaction (it grows by one record per
push, mount and delete); the S3 face is unchanged (its defects are item 204b / 218).

## Tests

`cargo test -p iotadb --lib blob::` (engine, incl. the mutation table and the write-order trace) and
`cargo test -p iotadb-server --test blob_face` (the real server: restart, SIGKILL, auth, hostile names, limits); add
`--features mutants` for the three server-level mutant rows. The measurement is `iotadb-server/tests/blob_acceptance.rs` (`--ignored`).
