# kleis

kleis, extracted from the fold monorepo, on the Webfold primitives.

## What it is

kleis is part of the Webfold stack — a Rust-native stack extracted from
the fold monorepo and kept as a stand-alone crate.

## Build

```sh
cargo build --release
```

## Durability and single-writer rules

* Every `.kvlog` append is `write` + `sync_data` before it returns; a failed write is rolled back or the log is
  poisoned. New directories/files are made durable (parent-directory `fsync`). Files are `0600`, dirs `0700`.
* `CredentialStore::open` **refuses** a corrupt record, an unknown record type, a malformed `S`/`D` record or a torn
  tail, with a typed error naming the file and byte offset. The explicit repair path is `StoreOptions::repairing()`
  (`KLEIS_REPAIR=1` for the binary): it may drop **only** a torn final record, writes
  `<log>.repair-report` (length + sha256 of what was dropped, never its content) and exposes it as
  `store.repairs()`. Mid-file corruption is never repaired: restore from backup.
* `<dir>/LOCK` is held exclusively (`flock`) for the life of the store. A second process, or a second store in the
  same process, gets `StoreError::Locked` naming the holder's pid. Keep `KLEIS_DIR` on a local filesystem (advisory
  locks are unreliable on NFS).
* **Replica topology.** One `KLEIS_DIR` has exactly one owning process. Running N replicas of an embedding service
  (e.g. deploy-api opens the store in-process) against a shared directory is now *refused* rather than silently
  diverging (a revocation on replica A used to be invisible to replica B). Supported shapes: (a) one kleis owner per
  directory with other services calling it over the wire (`kleis serve`), failing over by starting a new owner only
  after the old one has exited (the kernel releases the lock when it dies); (b) independent replicas, each with its OWN
  directory and its own anchor, which share nothing and therefore must be provisioned/revoked individually. There is no
  read-replica mode and no live reload.
* Revocation only moves forward: `rel_delete` refuses `revoked#actor` and any relation/object type in the monotone
  set (default `revoked`, `suspended`; extend with `StoreOptions::with_monotone_relations`, the defaults cannot be
  removed). The one escape hatch is `rel_delete_unchecked(&AdminAction{actor, reason}, ..)`, which writes an audit
  event first.
* `delete_account` cascades: account fields, API keys owned by it (`owner_sub`) and their permission tuples,
  sessions, `atok:` access tokens, authorization codes, group memberships and every other non-monotone tuple with the
  account as subject/object. `verify`, `verify_session`, `authenticate`, `oidc_get_access` also re-check that the
  owning account exists and is active (`disable_account` / `delete_account` deny immediately). Keys created with
  `account_bound` additionally require the account to exist.
* The wire: `keys.verifyKey` (Unkey-masquerade; kleis is the key authority, see "API keys" below) is tenant-scoped, enforces `scope`/`scopes`/`authorization.permissions` (all must be held;
  403) and enforces the key's rate limit (fixed window of `refillInterval` s, default 60; `tokens` per window; 429 with
  `retryAfter`; `refillRate` token-bucket refill is not modelled). Secret `GET` with `X-Kleis-Subject` additionally
  requires `secret:{path}#read` (`can_read`). `GET /v1/sys/kleis-status` (root token) reports epoch/anchor gauges.

## API keys: kleis is the key authority

API keys are issued, stored (only their SHA-256) and verified by kleis (`CredentialStore::create_with_meta` /
`verify_detailed` / `key_tenant`; `KeyMeta` carries tenant, id, owner, owner_sub, scopes, rate limit). There is no
Unkey instance in the platform: the `keys.createKey` / `keys.verifyKey` / `keys.listKeys` / `keys.deleteKey` routes
of the wire only *masquerade* Unkey's API so unmodified clients connect. Those routes are tenant-scoped (the
Bearer is that tenant's root token, which maps to a tenant id; a key of another tenant looks unknown), so they
cannot answer "which tenant owns this key?" for a caller that does not already know the tenant. That is what `keys.resolve` is for.

### `POST /v1/keys.resolve` (platform-internal)

For a **trusted platform service** (the customer portal, an API gateway) that receives a customer's key and needs
its tenant, id, owner and scopes. It is not part of any masqueraded API and is **off by default**.

* **Enable:** `KLEIS_SERVICE_TOKEN_FILE=<path>` when starting `kleis serve`: a regular file, mode `0600` (any
  group/other bit refuses to start), at most 1 KiB, one trailing newline tolerated, 32+ printable ASCII bytes with
  no spaces (e.g. `openssl rand -hex 32`). It must differ from every root token and from the key-administration
  token (refused at start). Without it the
  route answers `404 {"error":"no route"}`, byte-for-byte like any unknown path. The token is a *distinct
  credential*: no tenant root opens `keys.resolve`, and the service token opens no other route. kleis keeps only the
  SHA-256 of it and compares digests in constant time (neither content nor length leaks through timing). Rotate by
  restarting with a new file (the token is read once at start).
* **Request:** `Authorization: Bearer <service token>`, body `{"key": "<customer key>", "scopes": ["a", "b"]}`
  (`scopes` optional, all must be held, exact match, no wildcards). Bounds, checked before anything is looked up:
  body at most 4096 bytes (`413`), key 1..512 bytes, at most 16 scopes of 1..128 bytes, JSON nesting at most 64;
  anything malformed (including a non-string scope, which is refused rather than ignored) is `400`. Any other field,
  notably a `tenant`, is ignored: the tenant in the answer is the one stored on the key.
* **Rules:** exactly `keys.verifyKey`'s (`verify_detailed`): revoked, expired, quarantined by an acknowledged
  rollback, owner account missing/disabled/deleted, store epoch. A scope may be on the key or granted through the
  policy graph. A limited key spends one unit of its per-key window per resolve, the *same* counter `verifyKey`
  spends.
* **Answer** (the caller is trusted, so reasons are returned; the key itself never is):
  * `200 {"valid":true,"tenant","keyId","ownerId","ownerSub","name","scopes":[..],"expires":<unix ms|null>,"ratelimit":{limit,tokens,remaining,reset}|null,"epoch"}`
  * `200 {"valid":false,"code":"NOT_FOUND"|"REVOKED"|"EXPIRED"|"QUARANTINED"|"ACCOUNT_INACTIVE"}`. No tenant or other
    detail is given for a key that is not valid.
  * `403 {"valid":false,"code":"INSUFFICIENT_PERMISSIONS","tenant","keyId","epoch"}`
  * `429 {"valid":false,"code":"RATE_LIMITED","retryAfter","ratelimit",...}` (the key's window is spent) or
    `429 {"valid":false,"code":"RESOLVE_THROTTLED","retryAfter"}` (see below)
  * `401` bad or missing service token, `404` route disabled, `413`/`400` as above, `503` on a store error while
    counting (fail closed).
* **Abuse and enumeration.** A key is 128 random bits, so guessing is not a realistic attack, but the route is an
  oracle for "is this string a key" and its caller forwards attacker input. Per 60 s window kleis admits at most
  `KLEIS_RESOLVE_UNKNOWN_PER_MINUTE` (default 300; `0` answers no unknown key) `NOT_FOUND` answers; the next unknown
  key in the window gets `429 RESOLVE_THROTTLED` instead of a verdict. A key that *exists* (valid, revoked, ...) is
  always answered, so a flood of guesses can never lock real customers out, and the throttle reveals nothing (only
  keys that were not found are throttled). The counter is in-process and resets on restart. Wrong service tokens are
  deliberately *not* throttled (that would let a stranger lock the platform's own caller out); the token is
  high-entropy and the listener is loopback-only (`127.0.0.1`, as for every route of `kleis serve`). Put a
  TLS-terminating private-network proxy in front of it for a caller on another host; never expose it publicly.
  The server also reads a request until its `Content-Length` is satisfied (clients may send headers and body in
  separate segments), at most 64 KiB, with 5 s read/write timeouts.
* **Tenant coordinate.** The `tenant` returned is the tenant the key was *issued under*: an explicit, non-secret
  tenant id (see "Tenants and roots"), never a token.

Library use: `wire::handle(store, &TenantRoots, req, now)` is the tenant-root router (no platform-internal routes);
`wire::handle_with(store, &roots, &mut ServiceGates, req, now)` adds `keys.resolve` and the key-administration
routes, each behind its own gate (`ServiceGates::disabled()` makes it identical to `handle`).

## Tenants and roots

A **tenant** is an identifier: `[A-Za-z0-9][A-Za-z0-9_-]{0,63}` (`wire::valid_tenant_id`; the customer portal uses
the same rule). It appears in storage keys (`id:{tenant}:…`, `secret:{tenant}:…`, relation tuples, account keys),
in audit events and in responses, so it must never be a secret. A **root token** is a separate secret that *maps
to* a tenant: `wire::TenantRoots` is a configured set of `{sha256(root token) → tenant id}` (several roots may map
to one tenant for a rotation overlap; one digest maps to exactly one tenant). Before this change the root token
was the tenant string, so the secret was a storage key, was echoed by `keys.resolve` and was copied into audit
events.

* `kleis serve <port> <dir>` takes **no secret on the command line** (it is visible in `ps`). Configuration is
  files and environment:
  `KLEIS_ROOTS_FILE` (`0600`; one `<tenant-id> sha256:<64 hex>` per line, `#` comments; digest of the token, e.g.
  `printf %s "$TOKEN" | sha256sum`; unset = no root exists, so every Unkey/Vault route answers 401),
  `KLEIS_UNSEAL_SEED_FILE`, `KLEIS_RESERVED_TENANTS` (ids no root and no issued key may use),
  `KLEIS_SERVICE_TOKEN_FILE` (`keys.resolve`), `KLEIS_ISSUE_TOKEN_FILE` (key administration, below),
  `KLEIS_ISSUE_DENY_SCOPES`, `KLEIS_ISSUE_MAX_KEYS_PER_TENANT` (default 500), `KLEIS_ISSUE_PER_MINUTE`
  (default 120). The old `serve <port> <dir> <root-token> [seed]` form is refused with an explanation.
* Root tokens are 32+ printable ASCII bytes with no spaces, must not equal their tenant id, and the service tokens
  must differ from every root and from each other (refused at start).
* **Constant time.** A presented token is hashed and compared against every configured digest with no early exit
  (`TenantRoots::authenticate`); the service gates compare digests in constant time too.
* `POST /v1/sys/unseal` no longer replaces the seal of an already-unsealed store (a later, wrong seed used to be
  able to make every subsequent write unreadable).

### `POST /v1/keys.issue` · `keys.list` · `keys.revoke` (key administration)

Service-authenticated (`Authorization: Bearer <key-administration token>`, a credential distinct from every root and
from the `keys.resolve` token, off with 404 unless `KLEIS_ISSUE_TOKEN_FILE` is set) and taking an **explicit tenant
id** in the body, so the caller (the portal) mints keys for its session's tenant without holding any tenant root.

`keys.issue` body: `{"tenant","name","ownerId"?,"ownerSub"?,"ttl"?,"scopes":[…],"issuer":{"sub","scopes":[…]},
"ratelimit"?}`. Answer `200 {"key","keyId","tenant","scopes","expires"}`; the plaintext key is shown once.

* **Issuer privilege.** A key can never carry a scope its issuer does not hold: every requested scope must be in
  `issuer.scopes` (exact match; no wildcard, no case-folding, no trimming), else `403 SCOPE_NOT_HELD` naming the
  offending scopes, nothing created. `issuer` is mandatory (a key is always minted on behalf of a principal).
  `denied_scopes` (`KLEIS_ISSUE_DENY_SCOPES`) are refused even when held (`403 SCOPE_NOT_GRANTABLE`). The caller
  supplies `issuer.scopes` from its own authenticated session; kleis enforces the subset rule so a bug or a new
  caller on the portal side cannot mint beyond what it asserts. A tenant root (`keys.createKey`) is the top of its
  tenant's authority and is not subject to the rule; platform deployments do not hand roots to customers.
* **Bounds** (checked before anything is written): body ≤ 8 KiB (`413`); tenant a valid, non-reserved id; name 1..64;
  ≤ 16 scopes of 1..128 bytes (a non-string entry is a `400`, never dropped); `issuer.scopes` ≤ 64; `ttl`
  1..315360000; rate-limit tokens 1..1000000; `409 TENANT_KEY_LIMIT` at the per-tenant cap; `429 ISSUE_THROTTLED`
  past the per-minute budget (in-process, resets on restart; wrong tokens do not consume it).
* `keys.list` `{"tenant","ownerId"?}` → the tenant's unrevoked keys (metadata, never key material, ≤ 1000);
  `keys.revoke` `{"tenant","keyId"}` → `200 {"revoked":true}`, or `404` for an unknown id **or another tenant's id**.

## Migrating a store written with tenant == root token

A store written by the old wire keeps the root token as the tenant coordinate. It is neither served as if nothing
happened nor silently converted:

* **Detection, fail closed.** `wire::refuse_legacy_store(&store, &roots)` (called by `kleis serve` and by deploy-api
  before they listen) scans every collection for a tenant coordinate that hashes to a configured root token — keys,
  relations, secrets, leases, accounts, sessions, and the audit chain — and refuses to start with the counts per
  collection (never the token) if anything matches. It also refuses a store with an unfinished migration. To check a
  store against the roots it was once served with, list them (`<tenant> sha256:<hex>`) in the roots file.
* **Migration, explicit and audited.** `kleis migrate-tenant <dir> <legacy-token-file> <tenant-id> [--apply]`
  (`<legacy-token-file>` is an owner-only `0600` file holding the old root token; library:
  `CredentialStore::migrate_tenant`) takes the store's exclusive lock (stop the server first), prints what
  would move and changes nothing without `--apply`. With `--apply` it needs `KLEIS_ADMIN_ACTOR` (audited), and
  `KLEIS_UNSEAL_SEED_FILE` if the legacy tenant owns secrets (they are re-sealed: the tenant is part of the seal's
  key-derivation context). It is idempotent and resumable: a `migrating:` marker makes the server refuse to start
  until a re-run completes it. It refuses (nothing changed) a target that is not a valid tenant id or already has
  data (never merges), a legacy token containing `:` or another tenant containing `:` (a prefix move would be
  ambiguous — re-issue those keys instead), a missing seed, a secret that does not open (wrong seed).
* **Rotate afterwards.** The hash-chained audit events recorded `tenant={legacy token}` and cannot be rewritten, so
  the old root token remains in the store in clear. Treat it as compromised: configure a NEW root token for the
  tenant. The startup scan keeps refusing a store whose audit chain still names a configured root.
* `kleis oidc serve` (feature `oidc`) still uses its admin token as the tenant; it is not part of the credential
  wire and has not been moved to roots.

## Backup, restore and rollback

**What to back up.** The whole `KLEIS_DIR` as one consistent set: `keys`, `rel`, `rl`, `sec`, `lease`, `accounts`,
`sessions`, `meta` (`*.kvlog`). Take it from a quiesced store or a filesystem/volume snapshot (every append is
fsynced, so a crash-consistent snapshot is a valid store; a torn tail is then handled by `KLEIS_REPAIR=1`). Restore
all files together; restoring a subset is detected (log-length regression, below) and refused. Back up the unseal
seed separately (it is not in the directory). Do **not** back up `LOCK`.

**The anchor.** Everything in the directory is restorable, so rollback cannot be detected from inside it. kleis keeps
a monotone **epoch** in `meta.kvlog` that increments on every security-relevant write (key revocation, session close,
monotone-tuple write, any tuple delete, group removal, account delete/disable/enable, admin overrides, re-attestation)
plus a hash chain over those events, and publishes `(epoch, head digest)` to a `HeadAnchor` after each change.
`FileAnchor` writes it atomically (temp file, fsync, rename, directory fsync) and refuses to move backwards.

* **Put the anchor on separate storage** that the restore procedure does not touch (a different volume/disk, or a
  custom `HeadAnchor` over versioned/object-locked storage). `FileAnchor::outside_of` refuses a path inside the data
  directory; the binary also warns when both are on one filesystem. An anchor that is restored with the data protects
  nothing (the `restore_drill` test demonstrates it). Protect the anchor with filesystem permissions: it is checksummed
  against accidents, not authenticated.
* Binary configuration: `KLEIS_ANCHOR=<path to a file; empty/blank or a directory is refused>` (required; `KLEIS_NO_ANCHOR=1` is the explicit opt-out),
  `KLEIS_ANCHOR_POLICY=best-effort|fail-closed`, `KLEIS_INIT_ANCHOR=1` (one time, when introducing an anchor to a
  populated store), `KLEIS_ACK_ROLLBACK=<epoch>`, `KLEIS_REPAIR=1`.
* If publishing fails: `best-effort` (default) keeps the write and raises `anchor_stale` (`store.anchor_stale()`,
  `anchor_status()`, wire `anchorStale`/`anchorLag`); the next successful publish clears it. `fail-closed` returns an
  `AnchorUnavailable` error and does **not** apply the change (and refuses further security-relevant writes until
  `retry_anchor()` succeeds); verification and reads continue. Trade-off: while the anchor is down nothing can be
  revoked, deleted or disabled under `fail-closed`; under `best-effort` it can, and there is a window (the stale
  gauge) in which a restore of an older snapshot would not be detected.
* **Journal first, then act, then record that it was done.** Every security-relevant write appends its epoch event
  (one record: head, log lengths, platform generation, audit kind/detail) together with a replayable *intent* (the exact
  log operation), and publishes the head BEFORE it changes anything, so a change can never be durable without its event
  and anchor. After the change (and any resumable follow-up, e.g. the session purge of a disable or the cascade of a
  delete) an `applied` record stores the length of every log *after* it. Why: the event's lengths are from before the
  mutation, so restoring just the mutated log (e.g. `keys.kvlog` from the instant before a revocation) while the
  metadata and anchor stay current used to satisfy every check and silently undo a successful revocation; the
  `applied` lengths are now the floor a log may not fall below, and such a partial restore is a `LogRegression` like
  any other. A state that has the intent but no `applied` record is the crash window, and is bit-for-bit what a
  crash-consistent snapshot taken in that window contains; it is indistinguishable from a crash and is not a rollback
  (the anchor is not ahead), so `open` recovers **forward** by replaying the intent (idempotent) and finishing the
  follow-up. An intent whose event the anchor never saw (a `fail-closed` refusal, a crash before the publish) was never
  acknowledged to a caller and is discarded, not replayed. Consequence for one-time codes: once `oidc_take_code` has
  journaled a redemption the code is spent even if the process died before handing it out. An event is a single
  record, so a torn append loses the whole event, never half of it (`open_repairing` of a torn event leaves a
  consistent store at the previous epoch). Redeeming an OIDC one-time code is such an event, so a snapshot taken while
  a code was redeemable cannot be restored unnoticed. Stores written before `applied` existed are checked against the
  event lengths as before until their next security write.
* **Disable is not complete at the marker.** `disable_account` journals the event, writes the `disabled` marker as
  `purge:{hex tenant}:{hex user}` (the resumable intent), purges the account's sessions, access tokens and codes, and
  only then settles the marker to `1`. `open` finishes any `purge:` marker, retrying `disable_account` finishes it too,
  and `enable_account_unchecked` always purges before lifting the marker (it also covers a legacy `1` marker and tokens
  minted while the account was disabled), so re-enabling can never revive an old credential; the account must
  authenticate afresh.
* **Permissions.** Logs, `LOCK` and the data directory are created `0600`/`0700`; on open, existing group/other access
  is removed (`chmod`) and reported by `store.permission_fixes()` (`kleis serve` prints it). If it cannot be
  tightened (not the owner, read-only mount) the store refuses to open.
* **Identifiers.** `create_account` requires a non-empty tenant and username without `:` (the same rule delete/disable
  use). Accounts created before that rule can be listed with `nonconforming_accounts()` and handled by the audited
  admin methods `disable_account_legacy`, `delete_account_legacy` (tuples are not cascaded for a tenant containing `:`,
  because its key prefix is ambiguous), `enable_account_unchecked` and `reattest_account`. Note the OIDC admin API uses
  the admin token as the tenant: a token containing `:` can no longer create users.

**Behaviour on open.** Anchor epoch greater than the store epoch (restored from an older snapshot, or the directory
was wiped) or a log shorter than the store recorded at its last event (partial restore): the store **refuses to
serve** with an error naming the epoch. Same epoch but different digest, or an anchor that is empty for a populated
store, or unreadable: refused as well.

**Acknowledging a rollback** (`StoreOptions::acknowledge_rollback(anchor_epoch)` / `KLEIS_ACK_ROLLBACK`; the number
must equal the one in the refusal) enters the *platform epoch bump*: the epoch jumps to `anchor_epoch + 1`, a
`rolled_back_from` record and audit event are appended, the platform generation increases, **every session, access
token and one-time code is deleted**, and every API key and account that existed before the bump is **quarantined**
(`KeyCheck::Quarantined` / `AccountState::Quarantined`; they do not verify or authenticate). New keys and accounts
work immediately. The new head is published.

*Precise limit.* The anchor carries only `(epoch, digest)`: it proves the store went back and by how many security
events, not **what** was lost. Keys revoked, accounts deleted/disabled, and `revoked#actor`/`suspended` tuples
written since the snapshot are absent or reverted in the restored data and cannot be recovered from the store or the
anchor. That is why recovery is forced re-issuance: customers mint new keys, and an operator may re-attest
(`reattest_key`, `reattest_account`, audited, never resurrecting a revoked key) only what they have checked against the
system of record (portal/deploy-api database, audit log). Re-apply lost revocations from that system of record
(`rel_write("revoked","actor",..)`, `revoke`, `disable_account`) before re-attesting. Rate-limit counters also revert
to the snapshot. Other stores (edge release journal, vault replicas) are outside this mechanism.

**Restore drill.** `cargo run --example kleis-restore-drill` plays the whole sequence and asserts it (backup, advance,
restore, unanchored store serves the revoked key, anchored store refuses, acknowledge, quarantine, re-attest);
`cargo test --test restore_drill` covers the variants (wrong acknowledgement, partial restore, wiped directory,
crash mid-wipe). Run it after any change to storage, and rehearse the real procedure on a copy:
1. stop the service; restore the directory from backup; leave the anchor volume alone;
2. start it: expect `ROLLBACK DETECTED ... acknowledge_rollback(N)`;
3. confirm with the system of record that N is the epoch you expect, then start once with `KLEIS_ACK_ROLLBACK=N`;
4. re-apply revocations, re-issue/re-attest keys and accounts, then remove the flag (a stale flag is harmless).

## Surfaces

| Surface | Where |
|---|---|
| Crate root | `src/lib.rs` |
| Binary (if any) | `src/bin/<bin>` |

## Integration

Pin via Cargo:

```toml
[dependencies]
kleis = { path = "../kleis" }
```

Part of the Webfold stack: a member of the iotadb workspace (`auth/kleis`); not on crates.io.

## License

SPDX: `Apache-2.0` — the crate manifest's `license` field; the text is `LICENSE` at the workspace root.
