# memoryfold

memoryfold extracted from fold monorepo. Webfold primitives underneath.

## What it is

memoryfold is part of the Webfold substrate — a Rust-native stack extracted from
the Webfold fold monorepo and now published as a stand-alone crate.

## Build

```sh
cargo build --release
```

## Surfaces

| Surface | Where |
|---|---|
| Crate root | `src/lib.rs` |
| Binary (if any) | `src/bin/<bin>` |

## Integration

Pin via Cargo:

```toml
[dependencies]
memoryfold = { path = "../memoryfold" }
```

Webfold substrate: crates.io: `memoryfold`

## License

SPDX: `Apache-2.0`. Webfold substrate (fold-extracted).

## Claims and link prediction (`src/claims.rs`, `proof/ClaimPromotion.lean`)

A claim is an ordinary record whose metadata carries `claim.subject`, `claim.relation`, `claim.object`, `claim.valid_time`,
`claim.status` and `claim.evidence` (the journal, supersession, `source_id` and replay are unchanged). `promote` moves a claim
one step (suggested, supported, tested, established) and only on matching evidence; an agent's own conclusion never moves it.
`LinkIndex` counts `(subject, relation) -> object` in a hashtrinity `Table`, merges and removes exactly, and `evaluate` scores it
against a relation-only frequency baseline on a time split, reporting the unseen-triple subset separately. The module is tested
standalone (12 tests) and its promotion rule is checked in core Lean; neither is a measurement on a real corpus.
