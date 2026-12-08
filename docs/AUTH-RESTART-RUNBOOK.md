# Runbook: turning on face authentication (PR #79) on the tier-1 lorelake server

Status: written 2026-11-29 from source at the SHAs below plus read-only inspection of the tier-1 host (systemctl show/cat,
`ss`, the ingest script, `completed.log`, the journal tail; no secret file read, nothing changed, nothing restarted).
No step of this runbook was executed. Labels: **READ** = read from source or on the tier-1 host; **NOT CHECKED** = not verified; check it before relying on it.
No key values appear anywhere in this file; keys are named by file path only.

Source SHAs: iotadb `main` 97ec775f8500d28caa200c906bf88cec0a4cbb89 (checked 2026-11-29), which contains #79 (merged
7ed5502). **#83 is NOT on main**: it was stacked on the #79 branch and was merged into that branch after #79 had
merged, so its commit (2a5a4dc: SigV4 on `/s3`, `iotadb-mint-key`, loud lake load, non-zero ingest exit) never reached
main. It is re-landed on main as iotadb PR #85 (commit 73ecbbd, a clean cherry-pick onto 97ec775). Everything below that
says "#83" describes that commit; until #85 is merged the server for the tier-1 host must be built from the #85 branch
(`yokoszn/face-auth-s3-sigv4-on-main`), not from main.

## 0. What changes, in one paragraph

With #79 the server refuses to start unless it has a kleis credential store and tenant (`IOTADB_KLEIS_DIR`,
`IOTADB_AUTH_TENANT`), requires a key with scope `iotadb:access` on HTTP (`Authorization: Bearer`), RESP (`AUTH`) and
Postgres wire (password), and binds `127.0.0.1` unless told otherwise (READ: `iotadb-server/src/face_auth.rs`,
`SECURITY.md` at the #79 head).

## 1. The Tier-1 .au ingest and the tier-1 host as they were (READ on the tier-1 host on 2026-11-29, read-only, via `ssh root@<pve-host>` + `pct exec <ct>`)

- Units: `lorelake.service` (`/usr/local/bin/iotadb-server 8080 6379 5432`, user `lorelake`, started 2026-11-28 22:17:55 UTC,
  `EnvironmentFiles=/etc/lorelake/r2.env`, unit environment names `IOTADB_BIND`, `IOTADB_DATA_DIR`, `IOTADB_LAKE_DIR`,
  `IOTADB_ENABLE_S3`; no `IOTADB_KLEIS_DIR`/tenant) and `tier1-au-ingest.service`
  (`/usr/local/bin/webfold-tier1-au-ingest.sh`). I did not read `r2.env` (secrets); values were not read.
- The server listens on `0.0.0.0` for 8080, 6379 and 5432 today, with no authentication: it is open to the network now.
  No established connections to those ports at the time of the check (one snapshot, not a trend).
- The ingest does not connect to 8080/6379/5432 for its work: it runs, per WARC,
  `curl WARC | iotadb-corpus-ingest --input - --format warc --tld .au --shards 8 --batch-docs 25000 --resume --out-dir /var/lib/lorelake/lake`
  (plus `--s3-publish` only if `r2.env` sets `IOTADB_S3_PUBLISH=1` with an endpoint and bucket: NOT CHECKED — I did not read
  it). The target is almost certainly R2 (the file is named for it). READ in `src/s3_loop.rs` (`Client::from_endpoint`):
  the client keeps only host and port of its endpoint and signs `/bucket/key` at the root (the HTTP is done in the
  external `transport` crate), while the server mounts its object store under `/s3`. So `--s3-publish` cannot dial this
  server's own `/s3` face, with or without authentication, and #85's test (tested) reaches `/s3` by taking the signer's
  headers and sending them to `/s3/<path>` itself. The server DOES accept SigV4 signed with a minted key on `/s3`
  (tested), so a client that can send a path prefix works; the ingest tool cannot until `transport` can. Against R2 the
  ingest is unaffected by #79. What #83 changes for the ingest: a failed publish (401/403, or any
  failed chunk) now exits NON-ZERO instead of printing `warning:` and exiting 0, and `s3_loop::publish` no longer
  publishes a manifest over chunks that failed. Consequence for the script: under `set -e` + `pipefail` a failed publish
  stops the loop BEFORE `completed.log` is appended, so the WARC is redone from its start after the service restarts.
  If R2 is flaky that turns a formerly silent loss into a visible retry loop; check the R2 credentials work before
  installing the new `iotadb-corpus-ingest`.
- **The ingest restarts the server itself.** After every WARC the script runs
  `sudo systemctl restart lorelake.service || systemctl restart lorelake.service || true`. Consequences for #79:
  (a) a restart is routine, so the pause is a few seconds per WARC plus the lake index walk; (b) if the unit is
  ever left in a state the new server refuses (exit status 2: no kleis variables, or `IOTADB_BIND=0.0.0.0` without the
  exact `IOTADB_ALLOW_NON_LOOPBACK_BIND`), the next WARC's restart fails, `|| true` swallows it, and the ingest keeps
  running with the server DOWN and nothing alerting. (c) Do not replace `/usr/local/bin/iotadb-server` in place before the
  unit environment is ready: the next WARC restart would pick up the new binary with the old environment. Install the
  new binary at a new path and switch `ExecStart` and the environment in one `daemon-reload` + restart (step 6).
  **Make the failed start loud** (a change to `/usr/local/bin/webfold-tier1-au-ingest.sh` on the tier-1 host, for the owner: this
  work did not touch it). Replace the restart line with

  ```
  systemctl restart lorelake.service || { echo "[tier1-ingest] FATAL: lorelake.service failed to restart" >&2; exit 1; }
  sleep 2; systemctl is-active --quiet lorelake.service || { echo "[tier1-ingest] FATAL: lorelake.service is not active after restart" >&2; exit 1; }
  ```

  (`sudo` is not needed when the script already runs as root). The ingest then stops and `tier1-au-ingest.service`
  shows `failed` with that line in its journal, instead of running on with the server down. Also give the unit an
  `OnFailure=` handler (an alert unit) so a stopped ingest is noticed. Do not apply it while the item 45 crash loop is
  being fixed by another worker without telling them: the script is theirs too.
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
- Hazard (fixed in #83's commit, in iotadb PR #85, tested; STILL PRESENT on main 97ec775 at `iotadb-server/src/main.rs:284`):
  `load_from_dir(...).unwrap_or(None)` makes a load ERROR start the server with an EMPTY lake and no message. #85 makes it print
  `cannot load the lake in IOTADB_LAKE_DIR=...` and exit 2 (control: the same server on a good lake keeps running).
  With the OLD binary the hazard remains, so after any restart check the lake is not empty (step 7); and with the new
  binary an unreadable lake now makes the unit fail to start, which the ingest script's `|| true` would hide: apply the
  loud-restart change above first.
- In normal operation the two never overlap: the ingest script restarts the server only after the WARC's ingest command
  has returned (seal done). An owner's manual restart can overlap a seal; the points above cover that case.
- Not tested here: two processes sealing one directory at once (the code comment claims it is safe; I did not run it).

## 3. Mint keys (scope `iotadb:access`): `iotadb-mint-key` (tested)

#83's commit (iotadb PR #85, not yet on main) adds `iotadb-mint-key <kleis-dir> <tenant> <name> <out-file>` (built next to `iotadb-server`). It opens the
kleis store that `iotadb-server` will open (`CredentialStore::open(dir)`, the same call, so there is no anchor or
roots-file compatibility question), mints one key with scope `iotadb:access`, creates `<out-file>` NEW with mode 0600
(it refuses to overwrite) BEFORE minting so an unwritable path leaves no orphan key, and prints only the key id and the
path: the key is never printed or logged (the box test asserts neither stdout nor stderr contains it). kleis holds an
exclusive lock on the directory, so mint with `lorelake.service` STOPPED, or before its first start with the new unit.

```
install -d -m 0700 -o lorelake /etc/iotadb /etc/iotadb/kleis /etc/iotadb/keys
iotadb-mint-key /etc/iotadb/kleis <tenant> webfold-saas-api   /etc/iotadb/keys/webfold-saas-api.key
iotadb-mint-key /etc/iotadb/kleis <tenant> lore-runner        /etc/iotadb/keys/lore-runner.key
iotadb-mint-key /etc/iotadb/kleis <tenant> caretaker-runner   /etc/iotadb/keys/caretaker-runner.key
iotadb-mint-key /etc/iotadb/kleis <tenant> caretaker-fleetsec /etc/iotadb/keys/caretaker-fleetsec.key
iotadb-mint-key /etc/iotadb/kleis <tenant> ops-verify         /etc/iotadb/keys/ops-verify.key
chown -R lorelake /etc/iotadb/kleis; chown <service-user> /etc/iotadb/keys/<each>.key; chmod 0600 /etc/iotadb/keys/*.key
```

One key per consumer, named after it, so one can be revoked alone. Each service reads ITS file through `IOTADB_KEY_FILE`
(step 4). The key files are copied to the host that runs the consumer over a channel the owner trusts (the key is a
bearer secret and the faces have no TLS); never paste one into a chat, a ticket or a command line. For step 7 write a
curl header file from a key file without printing it, e.g. `printf 'Authorization: Bearer %s\n' "$(cat KEYFILE)" >
HDRFILE` with `umask 077`, so the probes can use `curl -H @HDRFILE`.

## 4. Where each service reads its key (state as of 2026-11-29: roadrunner merged, the rest open PRs)

Every client reads the SAME variable, `IOTADB_KEY_FILE` (a path; the file holds the key; set-but-unreadable is a startup
error; unset sends nothing). Each PR was tested on the build box against the REAL authenticating server (#83's commit,
keys minted by `iotadb-mint-key`): no key -> a specific error naming `IOTADB_KEY_FILE`; unknown key -> "refused";
file key -> works. roadrunner#13 was tested against a build of the #83 branch tip; caretaker#60, webfold#239 and the
webfold-saas-api#144 against a build of main 97ec775 plus #85. A `webfold-saas-api` is not deployable with a key until
webfold#239 is merged and the saas-api pin follows it.

| Client (default-branch SHA) | Face | Reads `IOTADB_KEY_FILE` after | Failure without a key |
|---|---|---|---|
| tier1-au-ingest / `iotadb-corpus-ingest` (iotadb main 97ec775) | none for its work (writes lake files); optional `--s3-publish` to R2 | n/a (R2 keeps its own `IOTADB_S3_*` keys; `--s3-key-file` is for an iotaDB `/s3` target, which the tool cannot dial yet: step 1) | publish failure exits non-zero (iotadb#85, not yet on main) |
| roadrunner `lease-client-iotadb`, `lore-runner`, `pipeline-intake`; env `LORE_IOTADB_ADDR` | RESP | roadrunner#13 (MERGED into master 2026-11-29, not by this work; master now 48f387a) | `lore-runner`/`pipeline-intake` exit 1 at startup on `-NOAUTH`; calls say `requires authentication ... IOTADB_KEY_FILE` |
| caretaker-runner and caretaker-fleetsec (main b2f3f56); envs `CARETAKER_RUNNER_IOTADB_ADDR`, `FLEETSEC_IOTADB` | RESP | caretaker#60 (open; its roadrunner git deps are back on `master`) | `StoreError::AuthRequired` / `AuthRejected` / `Config`; the fail-closed consumer policy sees them |
| webfold `IotadbClient` (RESP) and `PostingClient` (HTTP), used by `webfold-api` (webfold main 495f8be) | RESP + HTTP | webfold#239 (open) | `webfold-api` refuses startup: the first ping fails with the `IOTADB_KEY_FILE` message |
| webfold-saas-api (main 3100f70, pin df666f2 of webfold), `webfold-api`, `webfold-search`; env `IOTADB_RESP_ADDR`, `IOTADB_HTTP_ADDR` | RESP + HTTP | webfold-saas-api#144 (draft; needs webfold#239 merged, then its pin moved to the merge commit) | `connect()` fails at startup with the message |
| memorybench (5d212ae), conduit (18d8f81) | none: embedded `iotadb_log` / sealed directories | n/a (no network face) | n/a |
| ai-gateway, workflow-worker, webfold-sdk, corpusforge | no face connection found by grep | n/a | n/a |

The test harnesses that start a real server (`webfold` `iotadb::test_server`, saas-api `iotadb_test_server`, its
`races`/`automations` tests) now set `IOTADB_ALLOW_UNAUTHENTICATED`, which a #79 server needs to start without a
credential store and an older server ignores; iotadb's own restart tests already do (#79).

Method and limits: shallow clones of the default branches, grepped for `iotadb`, `sangdb`, `TcpStream`, the `IOTADB_*`
and `SANGDB_*` names and `AUTH`. GitHub org code search returned nothing useful, so repositories I did not clone (the
other ~70) are NOT covered. On the tier-1 host, one `ss` snapshot showed no established connections to 8080/6379/5432; run it
again (read-only) right before the restart and compare with this table:
`ss -tn state established '( sport = :8080 or sport = :6379 or sport = :5432 )'`.

**Ordering constraint (READ in `src/resp.rs` at #79: the open mode does not understand `AUTH`).** A server that does not
authenticate (today's, or #79 in the acknowledged open mode) answers `AUTH` with `-ERR unknown command`, which every
client above reports as a refused key. So a client with `IOTADB_KEY_FILE` set cannot talk to a pre-#79 server, and a
client without it cannot talk to a #79 server. There is no overlap window by design (it would be a downgrade path). The
order is therefore: (1) roll out the new CLIENT builds everywhere with `IOTADB_KEY_FILE` UNSET (they behave as before);
(2) in one short maintenance window swap the server (step 6) and set `IOTADB_KEY_FILE` on each consumer and restart it.
Consumers that are not upgraded are out for the duration and afterwards.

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

0. Before anything: the client builds from step 4 are deployed to every consumer with `IOTADB_KEY_FILE` unset, and the
   loud-restart change to the ingest script (step 1) is in. Then, in the maintenance window, steps 1-5 below, then set
   `IOTADB_KEY_FILE=/etc/iotadb/keys/<service>.key` in each consumer's unit and restart it; verify with step 7.
1. `df -m /` on the box and on the tier-1 host. Build the server on the box with `box-run` from main once iotadb#85 is merged (until
   then from the #85 branch; main alone has #79 but no `iotadb-mint-key`): `-p iotadb-server` builds BOTH
   `iotadb-server` and `iotadb-mint-key`; no `--locked` unless re-checked. Record the source SHA and each binary's
   sha256, copy them to the tier-1 host next to the old one (keep the old binary for rollback). #79 is merged; #85 targets main
   directly (it is not stacked), so merge it as it is.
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

## 7. Verify from ANOTHER host (not the tier-1 host)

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
