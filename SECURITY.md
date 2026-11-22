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

`iotadb-server` binds its HTTP, RESP2 and Postgres-wire listeners to `0.0.0.0` by default and
does not authenticate those faces. Run it on a trusted network, or set `IOTADB_BIND=127.0.0.1`
for a per-user or embedded instance. Exposing an unauthenticated listener to an untrusted
network is a deployment error, not a vulnerability in the engine.

## Supply chain

`cargo deny` (licences, bans, sources) and `cargo audit` run in CI
(`.github/workflows/supply-chain.yml`); `Cargo.lock` is committed.
