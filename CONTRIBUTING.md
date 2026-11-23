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
