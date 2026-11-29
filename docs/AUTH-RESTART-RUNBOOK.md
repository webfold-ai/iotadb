# Runbook: turning on face authentication (PR #79) on the CT 590 lorelake server

Status: written 2026-11-29 from source at the SHAs below plus read-only inspection of CT 590 (systemctl show/cat,
`ss`, the ingest script, `completed.log`, the journal tail; no secret file read, nothing changed, nothing restarted).
No step of this runbook was executed. Labels: **READ** = read from source or on CT 590; **UNVERIFIED** = not checked, check it before relying on it.
No key values appear anywhere in this file; keys are named by file path only.

Source SHAs: iotadb `main` d7d2a184cc44fc686d84c034aabbba31d9c90934; PR #79 head
b5f06911c8f63d92a9b91de53c0e291c4a290610 (branch `yokoszn/authenticate-every-face`, open, mergeable).

## 0. What changes, in one paragraph

With #79 the server refuses to start unless it has a kleis credential store and tenant (`IOTADB_KLEIS_DIR`,
`IOTADB_AUTH_TENANT`), requires a key with scope `iotadb:access` on HTTP (`Authorization: Bearer`), RESP (`AUTH`) and
Postgres wire (password), and binds `127.0.0.1` unless told otherwise (READ: `iotadb-server/src/face_auth.rs`,
`SECURITY.md` at the #79 head).

## 1. The Tier-1 .au ingest and CT 590 as it is today (READ on CT 590 on 2026-11-29, read-only, via `ssh root@192.0.2.103` + `pct exec 590`)

- Units: `lorelake.service` (`/usr/local/bin/iotadb-server 8080 6379 5432`, user `lorelake`, started 2026-11-28 22:17:55 UTC,
  `EnvironmentFiles=/etc/lorelake/r2.env`, unit environment names `IOTADB_BIND`, `IOTADB_DATA_DIR`, `IOTADB_LAKE_DIR`,
  `IOTADB_ENABLE_S3`; no `IOTADB_KLEIS_DIR`/tenant) and `tier1-au-ingest.service`
  (`/usr/local/bin/webfold-tier1-au-ingest.sh`). I did not read `r2.env` (secrets); values were not read.
- The server listens on `0.0.0.0` for 8080, 6379 and 5432 today, with no authentication: it is open to the network now.
  No established connections to those ports at the time of the check (one snapshot, not a trend).
- The ingest does not connect to 8080/6379/5432 for its work: it runs, per WARC,
  `curl WARC | iotadb-corpus-ingest --input - --format warc --tld .au --shards 8 --batch-docs 25000 --resume --out-dir /var/lib/lorelake/lake`
  (plus `--s3-publish` only if `r2.env` sets `IOTADB_S3_PUBLISH=1` with an endpoint and bucket: UNVERIFIED, I did not read
  it). If that endpoint is the local server (`http://127.0.0.1:8080`), #79 breaks the publish: SigV4 uses the
  `Authorization` header, #79's gate only accepts `Authorization: Bearer`, so it gets 401, and the tool prints
  `warning: S3 publish failed` and exits 0 (READ: `src/bin/iotadb-corpus-ingest.rs`, `src/s3_loop.rs:506`). If the
  endpoint is R2, it is unaffected. The owner checks which it is before the restart.
- **The ingest restarts the server itself.** After every WARC the script runs
  `sudo systemctl restart lorelake.service || systemctl restart lorelake.service || true`. Consequences for #79:
  (a) a restart is routine, so the pause is a few seconds per WARC plus the lake index walk; (b) if the unit is
  ever left in a state the new server refuses (exit status 2: no kleis variables, or `IOTADB_BIND=0.0.0.0` without the
  exact `IOTADB_ALLOW_NON_LOOPBACK_BIND`), the next WARC's restart fails, `|| true` swallows it, and the ingest keeps
  running with the server DOWN and nothing alerting. (c) Do not replace `/usr/local/bin/iotadb-server` in place before the
  unit environment is ready: the next WARC restart would pick up the new binary with the old environment. Install the
  new binary at a new path and switch `ExecStart` and the environment in one `daemon-reload` + restart (step 6).
- Checkpoint and resume (READ): the checkpoint is `/var/lib/lorelake/state/completed.log`, one WARC path appended after
  that WARC's ingest command returns; the loop skips every path already in it. At the check it had 694 lines, the last
  `...-00693.warc.gz` (so the loop is at WARC index 694, the 695th, not "#2"; the coordinator's "#2 of 100,000" does not
  match the file). A restart of the ingest, or of the server, resumes from the next unlisted WARC, not from #1. A WARC
  that was cut mid-way is not in the log and is redone from its start; `--resume` loads the existing lake and continues
  doc ids. I did not run it.
- Current state: the ingest is crash-looping (NRestarts=295) with a panic at `src/corpus_ingest.rs:494`
  (`assertion failed: self.is_char_boundary(new_len)`) in the first seconds of the next WARC: item 45, not this item.
  Do not restart the ingest unit for this change.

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
- In normal operation the two never overlap: the ingest script restarts the server only after the WARC's ingest command
  has returned (seal done). An owner's manual restart can overlap a seal; the points above cover that case.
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

Edit `lorelake.service` (`/etc/systemd/system/lorelake.service`, READ), keeping its existing `IOTADB_DATA_DIR`,
`IOTADB_LAKE_DIR` and `IOTADB_ENABLE_S3`, and the user `lorelake` must be able to read the kleis directory and write its
`LOCK` file:

```
IOTADB_KLEIS_DIR=/etc/iotadb/kleis
IOTADB_AUTH_TENANT=<tenant>
# the unit sets IOTADB_BIND today and the server listens on 0.0.0.0. Preferred: IOTADB_BIND=127.0.0.1 (or remove it);
# nothing was connected remotely at the check. If another host must reach it (no TLS: keys travel in cleartext, use a
# trusted network or a tunnel):
IOTADB_BIND=<this host's IP literal>
IOTADB_ALLOW_NON_LOOPBACK_BIND=<the same IP literal>   # exact match; 0.0.0.0 needs 0.0.0.0 here and is the worst choice
```

Misconfiguration exits with status 2 before any store is opened (READ). Never set `IOTADB_ALLOW_UNAUTHENTICATED` on a
reachable host (it is refused together with a non-loopback bind).

## 6. Restart (owner runs it; this note ran nothing)

1. `df -m /` on the box and on CT 590. Build the #79 binary on the box with `box-run` (`-p iotadb-server`, no `--locked`
   unless re-checked), record the source SHA and the binary's sha256, copy it next to the old one (keep the old binary
   for rollback).
2. Leave `tier1-au-ingest.service` alone (it is a separate unit and is crash-looping on item 45). Do the swap
   between WARCs if possible: `journalctl -u tier1-au-ingest -n 3` shows the stream state; remember the script restarts
   `lorelake.service` itself after each WARC and swallows a failure.
3. Install the new binary at a new path (e.g. `/usr/local/bin/iotadb-server-<sha8>`), mint keys (step 3, server stopped),
   change `ExecStart` to the new path and add the step-5 environment in ONE unit edit, then
   `systemctl daemon-reload && systemctl restart lorelake.service`. Check `systemctl is-active lorelake.service` and the
   startup banner (`journalctl -u lorelake -n 20`: it prints `AUTH  kleis tenant ...` and the bind line). If it exits
   with status 2 the message names the variable; fix the unit, do not fall back to `IOTADB_ALLOW_UNAUTHENTICATED`.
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
