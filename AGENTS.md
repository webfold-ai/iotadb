# AGENTS.md: working in iotadb

Rules for any human or agent changing iotaDB, the durable store under the Webfold stack. The README describes the
workspace and the faces; this file holds the operating rules and the facts that have cost people time. Labels: "checked
<date>" was verified by a command that day, "as of <date>" is from a dated note.

## One home

iotaDB is the one home for durable state, retrieval (BM25 posting face) and the memory layer. Before you add a store,
an index, a ranker, a log or a key-value helper anywhere in the Webfold stack, find the existing face here and use it; if
a capability is missing, add it to the durable store here. A second copy of something that exists in a sibling
repository is a defect to delete, not a pattern to follow.

- Stateful features need a restart-survives test with a control that FAILS on the in-memory version
  (`iotadb-server/tests/event_log_restart.rs` is the pattern: start the server on a data directory, SIGKILL it, restart on the same
  ports, read back).
- RAM-only state is named so at every call site (`resp::new_ephemeral_state()`, `PostingStore::ephemeral()`); never use
  it for anything that must survive a restart. No naked tables or maps standing in for a store "until the face is ready".
- Benchmarks call iotaDB for retrieval. Never write a "reference" BM25 or ranker inside a harness; a private
  reimplementation is not our system. A benchmark result from a stale binary, shared or deleted state, or contaminated
  timing is discarded, not shown.
- The kvlog store path encodes multi-line values with the in-house codec (msgpack, hex), not `serde_json`. This is not a blanket rule for the crate: `iotadb-server/src/main.rs` itself still uses `serde_json` for HTTP bodies (checked 2026-11-22 at 5b4b587).

## The server

`iotadb-server` is the application server (HTTP, RESP2 and Postgres wire), not an embedded library wrapper. Everything
below was read from the source at 5b4b587 (checked 2026-11-22), `iotadb-server/src/main.rs` and its `Dockerfile`:

- Ports are positional arguments in the order HTTP, RESP, Postgres wire. Defaults 8080, 6379, 5432
  (`iotadb-server 8081 6379 5433` is the README's example). The Dockerfile exposes 8080, 6379, 5432.
- `IOTADB_DATA_DIR`: the data directory. The RESP journal (`rows.log`), the posting log (`posting.log`) and the event log
  live there. The server REFUSES to start without it.
- `IOTADB_EPHEMERAL=1`: opt in to a RAM-only run (tests only). It also seeds the demo corpus, which never mixes into a
  real data directory.
- Every face (HTTP, RESP2, Postgres wire) requires a kleis key with scope `iotadb:access` (`IOTADB_KLEIS_DIR` +
  `IOTADB_AUTH_TENANT`), and `IOTADB_BIND` defaults to `127.0.0.1`. The server refuses to start otherwise. Tests that start
  the binary set `IOTADB_ALLOW_UNAUTHENTICATED=i-understand-every-face-is-open` (exact value; loopback only); a non-loopback
  bind needs `IOTADB_ALLOW_NON_LOOPBACK_BIND=<the bind address>`. Details: `SECURITY.md`.
- Only the RESP row face and the posting face are durable at this revision; the column/fold, vector, stream, S3, Meili,
  rel-graph and SQL faces are RAM-only (README, "Durable faces now"). `iotadb-server/README.md` lists the details.
- The Docker image mounts a volume at `/data` (`ENV IOTADB_DATA_DIR=/data`) and runs as uid 10001.

### How tests start a real server

A test that needs a server starts the built binary as a child process on three free ports, with `IOTADB_DATA_DIR` set (or
`IOTADB_EPHEMERAL=1` for the negative control), waits for a ping, and kills it with SIGKILL so only what was journaled
survives (`iotadb-server/tests/event_log_restart.rs`). Consumers do the same with their own harness: the Webfold API
starts the server named by an environment variable and `cargo test -- --ignored`. A consumer harness that still sets the
pre-rename variable names (`SANGDB_DATA_DIR`, `SANGDB_EPHEMERAL`) starts a server that refuses to run: check the names
your harness sets against this list before blaming the server.

## Claims and the paper compiler

A claim is a record whose metadata carries `claim.*` keys; the chains are rebuilt from the journal by `iotadb::memory::claim_book::ClaimBook`, the one implementation the memory server and `iotadb-paper` share. Do not rebuild chains anywhere else.

- A chain step is **evidence** (the log grows by one entry) or a **publication** (same log, a published-claim or withdrawal key). Nothing else is honoured, and a status is never read from a stored key.
- Writers: `claim_add`, `claim_evidence`, `claim_publish` (confidence, recheck triggers, both wordings, checked by `claims_published` at write time; the status does not move) and `claim_withdraw` (a reason is required). `claim_evidence` carries the approval and any withdrawal forward.
- `iotadb-paper --draft d.json --store <dir> --out out/` compiles from the journal; `--claims` still takes JSON. A draft cites a claim by its claim id (the id of its first record). Opening a store repairs a torn tail the way the server does.
- `claim_publish` records an approval; it does not promote. The compiler still renders the wording only at status `tested` or better. The approval is the caller's own act, so a human decision about wording is a process rule (WF-RD-001), not something this tool enforces.

## Building, and the `Cargo.lock` finding

- Build on the box, never on the workstation: `~/.claude/bin/box-run <dir> -- env PATH=/home/user-admin/.cargo/bin:/usr/bin:/bin cargo build --release -p iotadb-server`.
  Private git dependencies authenticate through the forwarded ssh agent; `box-run` sets the git rewrite variables. Do not
  pipe the build through `tail` (the exit code becomes the filter's); `box-run` flattens its command with `$*`, so pass
  environment as `env VAR=val`, not `sh -c 'export ...'`; it refuses below 12 GB free on the box.
- Gates are the flake (`docs/NIX.md`): per-gate derivations run on the box at head and base. Hosted CI workflow files
  exist under `.github/`; they are not the gate and their status is not evidence. `docs/NIX.md` records the gates that
  were red when it was written (fmt, doc, audit configuration, an example that does not compile); re-run before relying
  on that table.
- **`cargo build --locked` fails whenever a manifest changes without `Cargo.lock`; check it, do not assume it.** The
  gate is `scripts/lock-drift-gate.sh` (`cargo metadata --locked --format-version 1`, seconds, no compile); run it
  before you rely on the lock, and put the regenerated `Cargo.lock` in the SAME commit as the manifest change that
  caused the drift. The drift is silent otherwise: an unlocked `cargo check` / `cargo test` (what
  `.github/workflows/ci.yml` runs) rewrites the lock in place and reports green.
  Measured history, newest first:
  - 2026-12-06 at `cf9bd5f` (main `33ca3fa9`): `iotadb-server/Cargo.toml` gained `sha2 = "0.10"` and `Cargo.lock` was
    not touched, so `cargo build --locked -p iotadb` AND `cargo build --locked -p iotadb-server --bins` both exited
    101 with `cannot update the lock file ... because --locked was passed to prevent this` (measured on the box).
    Fixed by a one-line lock regeneration: `cargo update -w` reported `Locking 0 packages to latest compatible
    versions` and added only the `sha2 0.10.9` edge to the `iotadb-server` package block. No third-party version and
    no git-dependency rev moved.
  - 2026-11-26 at `f669b79`: `cargo metadata --locked --format-version 1` exited 0; the lock was current then.
  - 2026-11-22 at `5b4b587`: `cargo metadata --locked --format-version 1` exited 101. PR #29 had fixed an earlier
    instance (merged 2026-11-17); main went stale again afterwards. Until it is fixed, build without `--locked` and
    record the source revision and the binary's sha256 with every result.
- The Dockerfile tries `--locked` first and falls back to an unlocked build, which hides this failure; do not read a
  green image build as proof the lock is current.
- Compare every input to GitHub's head before you build or test: `git fetch`, then `git rev-parse origin/main` against
  `gh api repos/webfold-ai/iotadb/commits/main --jq .sha`, the revision of the server binary you will run, and the pins in
  the consumer's `Cargo.toml` and compose files. Never test against a binary built earlier; rebuild from current main,
  delete the old output first, and record the source sha and the binary sha256 in the evidence.
- A prebuilt current server on the box (as of 2026-11-21, not re-checked): a fresh clone under
  `/home/user-admin/factory/.src/iotadb-main` (the directory exists: checked 2026-11-22), built with
  `cargo build --release -p iotadb-server` WITHOUT `--locked`, binary kept under
  `/home/user-admin/factory/.artifacts/iotadb-<sha>/iotadb-server`. A `nohup`ed build loses the forwarded ssh agent, so run
  it through `box-run`. Rebuild from current main rather than trusting that binary.
- The low-footprint cargo settings for the box are `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_INCREMENTAL=0`. Do not run
  `cargo test -p memoryfold` without `--lib`: it builds about 90 bench binaries (about 8 GB).
- **`cargo test --test <name>` has the same effect, and it filled the box disk on 2026-11-26.** An integration test makes cargo build
  every `[[bin]]` of the package first, and `src/bin/` holds about 90 bench binaries. In a fresh worktree on the box that is a new
  target directory under `/home/user-admin/factory/.target/<worktree>` of about 31 GB; the box went from 31.6 GB free to 0 MB and
  `box-run` then refused every build (it needs 6000 MB). Use `--lib` for unit tests, reuse one warm worktree for integration tests
  instead of creating a new worktree (a new worktree is a new target directory), and delete a finished worktree's target directory.

## Naming and history (internal note)

- The name is iotaDB. Write "iotaDB" in every new comment, doc and PR body; do not add new uses of the old name.
- History: on 2026-10-06 the owner decided that the former `sangdb`, `sangdb-core`, `kleis` and `lorelake` become ONE
  product in ONE repository with one vocabulary; `iotalake` survives only as a possible name for the lake service inside it.
  The merge landed on 2026-11-09 (merge commit 8c7e3f3 in the former `sangdb` repository, which now redirects to this
  one: checked 2026-11-22 by asking the GitHub API for the old repository path): the engine, the server, the journal (`iotadb-log`), the
  credential plane (`auth/kleis`) and memoryfold in one workspace. The separate core, server, kleis and memoryfold
  repositories were archived as of 2026-11-09. At head memoryfold is still a directory of this workspace and PR #39
  ("absorb memoryfold ... a module now") is open (checked 2026-11-22).
- Dependants keep some pre-rename identifiers (for example a client type and environment variable names in the Webfold
  API). They are an unfinished rename; they are renamed in their own PRs, not as a side effect of an unrelated change.
- kleis is the credential plane and also the zero-dependency twin of the formal kvlog spec: the `.kvlog` append-only
  format (`S\t{key}\t{value}\n` set, `D\t{key}\n` delete, last write wins, one line per value so multi-line values must be
  encoded first) is shared, so one tool reads the other's collection (as of 2026-09; the format notes are from the source
  at that time).
- The server is the application server for the stack. Do not rewrite a facility that exists in a sibling repository; if
  copies diverge, advance the consolidation instead of adding another copy.
