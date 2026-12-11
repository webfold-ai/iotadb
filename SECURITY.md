# Security policy

## Reporting a vulnerability

Please report suspected vulnerabilities privately through GitHub's security advisory form for
this repository ("Security" tab, "Report a vulnerability"). Do not open a public issue for a
security report.

Include the affected crate and version (or commit), a minimal reproduction, and the impact you
see. We aim to acknowledge a report within 3 working days.

## Scope

`iotadb` (the engine and its wire surfaces), `iotadb-log` (the durable journal), `iotadb-server`
(the daemon), `auth/kleis` (the credential plane) and `memoryfold`.

## Listener defaults (`iotadb-server`)

Closed by default, fail-closed. Before it opens any store the server decides who may connect and where it
listens, and it exits with status 2 on anything ambiguous.

- **Every face authenticates.** HTTP (including `GET /`), RESP2 and Postgres wire each require a kleis API key of
  the configured tenant (`IOTADB_AUTH_TENANT`, or `IOTADB_PLAN_TENANT`) that carries the scope `iotadb:access`,
  from the credential store in `IOTADB_KLEIS_DIR`. HTTP: `Authorization: Bearer <key>`, answered 401 (no or bad
  key) or 403 (valid key, no `iotadb:access`), unknown paths included. RESP2: only `AUTH <key>` (or
  `AUTH <user> <key>`) is heard first; any other command gets `-NOAUTH` and the connection is closed, a wrong key
  gets `-WRONGPASS` and is closed. Postgres wire: the server asks for a cleartext password, which is the key; a
  wrong one is a FATAL `28P01` and the connection is closed. `/plan/v1/*` keeps its own `plan:*` scope checks and
  now also needs `iotadb:access`.
- **Loopback by default.** The listeners bind `127.0.0.1`. `IOTADB_BIND` must be an IP address literal
  (hostnames are refused).
- **Two escape hatches, each needing an exact value, not merely being set** (any other non-empty value, and `1`,
  `true`, `yes`, is a startup error):
  - `IOTADB_ALLOW_NON_LOOPBACK_BIND=<the exact IOTADB_BIND address>` to listen on anything but loopback (this
    replaces the old default of `0.0.0.0`);
  - `IOTADB_ALLOW_UNAUTHENTICATED=i-understand-every-face-is-open` to run with no authentication at all (this
    replaces the old behaviour of never authenticating). It cannot be combined with `IOTADB_KLEIS_DIR`.
  - Both together (open and on the network) is refused outright.
  Either one logs a `WARNING` on stderr at startup and prints a `NON-LOOPBACK` / `DISABLED` line in the startup
  banner.
- **The `/s3` face takes SigV4.** S3 clients cannot send a Bearer, so on `/s3` paths (and only there) the SigV4
  `Authorization` header's access key id is read as the key: configure the S3 client with the iotaDB key as BOTH access
  key id and secret. The id is checked against kleis exactly like a Bearer key (tenant, scope, revoked, expired); the
  SigV4 signature itself is not verified, so the trust is that of a Bearer key. `iotadb-corpus-ingest` reads such a key
  from a file (`--s3-key-file` / `IOTADB_S3_KEY_FILE`), and its S3 publish exits non-zero on any refusal.
- **Minting.** `iotadb-mint-key <kleis-dir> <tenant> <name> <out-file>` mints a key with scope `iotadb:access` into a new
  0600 file and never prints it (server stopped: kleis locks the directory).
- **An unreadable lake stops the server.** `IOTADB_LAKE_DIR` that cannot be loaded exits with status 2 instead of starting
  with an empty lake.
- **Operational endpoints.** `/metrics`, `/version` and `/readyz` are behind the same gate as every other HTTP route.
  A dedicated scrape listener can be enabled with `IOTADB_METRICS_PORT`: it binds the same address (loopback by
  default), serves only those three endpoints, and applies the same authentication, so a metrics scrape port never
  needs to be an open second face. It is meant to replace a separate unauthenticated metrics exporter.
- **TLS is available for every face.** `IOTADB_TLS_CERT` and `IOTADB_TLS_KEY` (both or neither) serve HTTP, RESP2
  and Postgres wire over TLS. The Postgres face negotiates it the standard way (a client's `SSLRequest` is answered
  `S`, then the handshake); without a certificate it is declined with `N`. `IOTADB_PG_REQUIRE_TLS=1` refuses a
  plaintext Postgres session with a FATAL `28000` instead of asking for the password in the clear; it requires the
  certificate and key. The password message itself is still the cleartext-password form (the key), so it is only
  private inside TLS.
- **Limits that remain.** Without TLS, keys travel in cleartext, so a non-loopback bind needs a trusted network or a
  tunnel. There is no pre-authentication connection timeout or per-IP throttle yet.
  The server holds an exclusive lock on `IOTADB_KLEIS_DIR` and reads the keys when it starts: mint or revoke keys
  with the server stopped (a running kleis daemon on the same directory also blocks it), then restart.

## Supply chain

`cargo deny` (licences, bans, sources) and `cargo audit` run in CI
(`.github/workflows/supply-chain.yml`); `Cargo.lock` is committed.

## Contact

Security: security@webfold.ai. Privacy requests: privacy@webfold.ai.
