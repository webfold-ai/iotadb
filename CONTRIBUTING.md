# Contributing

## Build and test

```
cargo build --workspace
cargo test --workspace --lib          # the command CI gates on
cargo check --workspace --all-targets
```

`bench/` is a separate workspace: `cd bench && cargo check --workspace --all-targets`.

## Before you open a PR

- Run `cargo fmt` on the files you changed (do not reformat the whole workspace) and
  `cargo clippy` on the crate you touched.
- Add a test that fails without your change. Claims about speed need a baseline measured on the
  same data; label synthetic numbers as synthetic.
- Do not use `/tmp` for fixtures in tests that must run in sandboxes; use a per-test directory.
- Keep one home per capability: extend the existing module rather than adding a copy.

## Naming

The project is `iotadb`. Do not introduce other names for the engine or its crates.

## Licence

By contributing you agree that your contribution is licensed under Apache-2.0 (see `LICENSE`).

## Commit sign-off

This repository is private. The procedure below applies to public open-source contributions once both the project and the contribution are public, as clause (d) requires. Keep confidential work in its authorized channel. This guidance gives no permission to publish it.

For new contributions, read the [Developer Certificate of Origin 1.1](DCO) and add your own sign-off to each commit you submit. Contributions stay under the existing open-source license applicable to the files. You retain your copyright. The DCO requires no separate CLA, copyright assignment, additional patent waiver or general permission to relicense your work.

Sign only when you can certify one of clauses (a)–(c) and acknowledge clause (d). Check any employer or third-party rights that affect your authority to submit the work. Use your own contributor details with Git:

```sh
git commit -s
```

Git adds a trailer like this fictional example:

```text
Signed-off-by: Example Contributor <contributor@example.invalid>
```

For your own most recent unpublished commit, use `git commit --amend --no-edit -s`. For a shared branch or an open pull request, ask a maintainer how to correct a missing sign-off while preserving shared history. Only the contributor can certify their authority. Never add a sign-off on behalf of another person or automatically sign third-party, bot or AI-assisted work.

The trailer records this certification. Cryptographic signing, tests, review and security reporting follow the repository's existing procedures. The policy applies prospectively and leaves earlier commits and agreements intact.
