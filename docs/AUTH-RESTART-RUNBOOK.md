# Runbook: turning on face authentication (PR #79) on the CT 590 lorelake server

Status: written 2026-11-29 from source at the SHAs below. Nothing here was executed. Labels: **READ** = read from
source or from the coordinator's read of CT 590; **UNVERIFIED** = not checked, check it before relying on it.
No key values appear anywhere in this file; keys are named by file path only.

Source SHAs: iotadb `main` d7d2a184cc44fc686d84c034aabbba31d9c90934; PR #79 head
b5f06911c8f63d92a9b91de53c0e291c4a290610 (branch `yokoszn/authenticate-every-face`, open, mergeable).

## 0. What changes, in one paragraph

With #79 the server refuses to start unless it has a kleis credential store and tenant (`IOTADB_KLEIS_DIR`,
`IOTADB_AUTH_TENANT`), requires a key with scope `iotadb:access` on HTTP (`Authorization: Bearer`), RESP (`AUTH`) and
Postgres wire (password), and binds `127.0.0.1` unless told otherwise (READ: `iotadb-server/src/face_auth.rs`,
`SECURITY.md` at the #79 head).

## 1. The Tier-1 .au ingest is not affected (READ, from the coordinator)

`tier1-au-ingest` runs `curl WARC | /usr/local/bin/iotadb-corpus-ingest --out-dir /var/lib/lorelake/lake`: it writes
lake files directly and does not connect to 8080, 6379 or 5432. Do not restart, stop or reconfigure it for this change.
Expected ingest pause: none. Its checkpoint/resume behaviour is therefore not exercised by this change and was NOT
verified here (the unit and its driver are not in any repository I could read; it was crash-looping on item 45).

Trap: `iotadb-corpus-ingest --s3-publish` talks to the server's HTTP face. It signs with SigV4, which uses the
`Authorization` header, and #79's gate only accepts `Authorization: Bearer`. Against a gated server that publish gets
401, and the tool prints `warning: S3 publish failed` and exits 0 (READ: `src/bin/iotadb-corpus-ingest.rs`,
`src/s3_loop.rs:506`). The unit as read does not pass `--s3-publish`; keep it that way.

## 2. Lorelake server and the ingest sharing `/var/lib/lorelake/lake` (READ)

- The server only READS the lake directory: `IOTADB_LAKE_DIR` is loaded once at startup (`load_from_dir`);
  `durable_dir` is only printed, and nothing in `iotadb-server` seals to it. S3 PUTs through the server are RAM-only.
- The ingest writes with `seal_to_dir`: chunks are content-addressed files, the index files (`manifests`, `refs`,
  `notes`, `rows`) are written to a pid-named temp file and renamed (`write_atomic`, `src/lib.rs`). Last writer wins,
  nothing is torn.
- So a server restart during an ingest seal is safe for the data: the server loads the last renamed manifests. A
  manifest whose chunks are not on disk yet is dropped from the loaded view, so the newest versions can be absent
  until the next restart. The server does not see newer ingest output until it is restarted.
- Hazard: `iotadb-server/src/main.rs` does `load_from_dir(...).unwrap_or(None)`, so a load ERROR starts the server with
  an EMPTY lake and no message. After the restart check the lake is not empty (step 7), do not trust the banner.
- Not tested here: two processes sealing one directory at once (the code comment claims it is safe; I did not run it).

## 3. Mint keys (scope `iotadb:access`)  — UNVERIFIED end to end

kleis has no mint subcommand. Keys are issued over the kleis wire (`keys.issue`) or in-process
(`CredentialStore::create_with_meta`). The server takes an exclusive lock on the credential directory, so mint with the
iotadb-server STOPPED (or before its first start with #79), then start the server.

1. Create the directory and secret files as the service user, modes 0700 / 0600. Suggested paths (choose your own):
   `/etc/iotadb/kleis` (the store), `/etc/iotadb/kleis-roots` (tenant id + sha256 per line, `KLEIS_ROOTS_FILE`),
   `/etc/iotadb/kleis-issue-token` (`KLEIS_ISSUE_TOKEN_FILE`; must differ from every root), and a `KLEIS_ANCHOR` path
   outside the store directory (or `KLEIS_NO_ANCHOR=1`, which drops rollback detection).
2. `kleis serve <port> /etc/iotadb/kleis` with those variables set (127.0.0.1 only), then POST `/v1/keys.issue` with
   `{"tenant":"<tenant>","name":"<service>","scopes":["iotadb:access"],"issuer":{"sub":"owner","scopes":["iotadb:access"]}}`
   and the issue token as Bearer. The plaintext key is shown once: pipe it straight into its file
   (`... | jq -r .key > /etc/iotadb/keys/<service>.key`, then `chmod 0600`), never to a terminal or a log.
3. Write a curl header file next to each key (`/etc/iotadb/keys/<service>.hdr`, one line `Authorization: Bearer <key>`,
   0600) so step 7 can use `curl -H @file` without the key appearing in a command line.
4. Stop `kleis serve`. One key per consumer, named after it, so one can be revoked alone (`keys.revoke`).
5. Open question I did not check: the iotadb-server opens the store with plain `CredentialStore::open(dir)`; confirm it
   accepts a store written under `KLEIS_ANCHOR`/`KLEIS_ROOTS_FILE` (try it on a copy of the directory first).

## 4. Where each service reads its key — none can authenticate today

| Client (default-branch SHA) | Face | Reads a key? |
|---|---|---|
| tier1-au-ingest / `iotadb-corpus-ingest` (iotadb d7d2a18) | none (writes lake files); `--s3-publish` = HTTP + SigV4 | no, and SigV4 cannot pass the #79 gate |
| webfold-saas-api (b424c8a), via `webfold::iotadb` `IotadbClient` (RESP) and `PostingClient` (HTTP), env `IOTADB_RESP_ADDR`, `IOTADB_HTTP_ADDR` (webfold pin df666f2; webfold head 5156aa0) | RESP + HTTP | no: no `AUTH`, no Bearer in `src/iotadb.rs` or `src/iotadb/posting.rs` |
| roadrunner `lease-client-iotadb` (bd0cf5b), `lore-runner`, `pipeline-intake`; env `LORE_IOTADB_ADDR` (default 127.0.0.1:6390) | RESP | no: hand-rolled RESP2, no `AUTH` |
| caretaker-runner (b2f3f56), env `CARETAKER_RUNNER_IOTADB_ADDR`, over roadrunner's lease client | RESP | no |
| caretaker-fleetsec (b2f3f56), `RespStore`, env `FLEETSEC_IOTADB` | RESP | no: raw TCP, one command per connection, no `AUTH` |
| memorybench (5d212ae), conduit (18d8f81) | none: embedded `iotadb_log` / sealed directories | n/a (no network face) |
| iotadb's own tests and `bench/` | start servers | #79 sets `IOTADB_ALLOW_UNAUTHENTICATED` in its restart tests, including `lake_restart.rs`, so no test covers an authenticated `/s3` or `/lake` call |
| ai-gateway, workflow-worker, webfold-sdk, corpusforge | no face connection found by grep | n/a |

Method and limits: shallow clones of the default branches, grepped for `iotadb`, `sangdb`, `TcpStream`, the `IOTADB_*`
and `SANGDB_*` names and `AUTH`. GitHub org code search returned nothing useful, so repositories I did not clone (the
other ~70) are NOT covered. Nothing on CT 590 was readable from this machine (SSH host-key verification failed; I did
not bypass it), so the real list of connections to 8080/6379/5432 on CT 590 is unknown: run `ss -tn state established
'( sport = :8080 or sport = :6379 or sport = :5432 )'` there (read-only) before the restart and compare with this table.

Consequence: every client above that connects to the faces gets `-NOAUTH`/401 or connection refused after the
restart. Either keep those consumers pointed elsewhere, or land key-file support in each one first (an
`IOTADB_KEY_FILE`-style variable read at startup, sent on every connection, loud failure when the server answers
`-NOAUTH`/401). That client work is not done.

## 5. Server configuration

Add to the iotadb-server unit on CT 590 (unit name UNVERIFIED), keeping its existing `IOTADB_DATA_DIR` and
`IOTADB_LAKE_DIR`:

```
IOTADB_KLEIS_DIR=/etc/iotadb/kleis
IOTADB_AUTH_TENANT=<tenant>
# only if another host must reach it (no TLS: keys travel in cleartext, use a trusted network or a tunnel):
IOTADB_BIND=<this host's IP literal>
IOTADB_ALLOW_NON_LOOPBACK_BIND=<the same IP literal>
```

Misconfiguration exits with status 2 before any store is opened (READ). Never set `IOTADB_ALLOW_UNAUTHENTICATED` on a
reachable host (it is refused together with a non-loopback bind).

## 6. Restart (owner runs it; this note ran nothing)

1. `df -m /` on the box and on CT 590. Build the #79 binary on the box with `box-run` (`-p iotadb-server`, no `--locked`
   unless re-checked), record the source SHA and the binary's sha256, copy it next to the old one (keep the old binary
   for rollback).
2. Confirm the ingest is a separate unit and leave it running.
3. Stop iotadb-server, mint keys (step 3), add the environment (step 5), start it with the new binary, e.g.
   `systemctl restart iotadb-server` (exact unit name UNVERIFIED).
4. Expected downtime of the faces: process stop, journal and posting-log replay, and the lake index walk
   (`load_from_dir` registers chunk files without reading their bytes); duration at the current lake size is not
   measured. RAM-only faces lose their contents on any restart (column/fold, vector, stream, S3 PUTs, Meili, rel-graph,
   SQL; only the RESP rows and the posting log are durable at this revision, AGENTS.md).
5. Rollback: stop, restore the old binary and the old environment (the old binary ignores the new variables).

## 7. Verify from ANOTHER host (not CT 590)

Replace `<ip>` and the key-file paths; no key is ever typed or printed. Requires the non-loopback opt-in in step 5; with
loopback only, every probe below is expected to be "connection refused", which is itself the correct closed state.

- HTTP, no key: `curl -sS -o /dev/null -w '%{http_code}\n' http://<ip>:8080/` expect `401`.
- HTTP, key: `curl -sS -o /dev/null -w '%{http_code}\n' -H @/etc/iotadb/keys/<service>.hdr http://<ip>:8080/` expect `200`
  (a valid key without `iotadb:access` gives `403`; a revoked or foreign-tenant key gives `401`).
- RESP, no key: `redis-cli -h <ip> -p 6379 PING` expect `NOAUTH` and a closed connection.
- RESP, key: `REDISCLI_AUTH="$(cat /etc/iotadb/keys/<service>.key)" redis-cli -h <ip> -p 6379 PING` expect `PONG`.
- Postgres wire, no key: `psql -w "host=<ip> port=5432 user=x dbname=x" -c 'select 1'` expect a password-required or
  `28P01` failure.
- Postgres wire, key: `PGPASSWORD="$(cat /etc/iotadb/keys/<service>.key)" psql "host=<ip> port=5432 user=x dbname=x" -c 'select 1'` expect `1`.
- Lake not silently empty after the restart: with the key header, `GET /lake/<collection>/search?...` for a term known to be
  in the lake returns hits (the exact request shape is in `iotadb-server/src/lake_api.rs`; not exercised here).
- The key files stay on the hosts that need them (0600, service user); the other host's copy is the one used for the probe.
