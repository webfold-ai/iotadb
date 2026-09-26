# sangdb

Sangdb — the canonical sangorm/data store engine, extracted from bedrock. Webfold primitives underneath.

## What it is

sangdb is part of the Webfold substrate — a Rust-native stack extracted from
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
sangdb = { path = "../sangdb" }
```

Webfold substrate: crates.io: `sangdb`

## License

SPDX: `MIT`. Webfold substrate (fold-extracted).
