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

SPDX: `MIT`. Webfold substrate (fold-extracted).
