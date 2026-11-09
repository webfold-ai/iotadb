//! The masq shims that replace the four external crates monolith used to
//! `use` directly. All drop-in: a `use crate::masq as tracing;` at the
//! top of a file keeps every `tracing::info!()`, `tracing::warn!()`, … call
//! site working verbatim. Same idea for `bytes`. The
//! `serde_json::Error::to_string` / `serde::de::Error` / etc. patterns
//! from a true `thiserror` / `anyhow` masquerade aren't needed here —
//! hashtrinity already ships that surface as `hashtrinity::error::{Error,
//! Result, Context}` (see `hashtrinity/MASQUERADE.md` §`thiserror`+`anyhow`).

// ── `tracing` shim ── drop-in for `use tracing as ...;` ──────────────────
//
// The real `tracing` crate is a structured-logging framework (spans, fields,
// subscribers, async instrumentation). We don't want any of that. We want the
// ten-thousand existing `tracing::info!("format {}", x)` call sites to keep
// compiling when `tracing` is removed from `[dependencies]`. The shim's
// `info!` / `debug!` / `trace!` / `warn!` / `error!` macros expand to plain
// `eprintln!` with a `[LEVEL]` prefix for the two a human actually greps
// for (warn, error) and bare output for the other three. No async, no spans,
// no JSON. The masq's whole point: a known shape that ports existing code
// by adding one `use` line.

#[macro_export]
macro_rules! __masq_log {
    (info,  $($t:tt)*) => { { let _ = ::std::format!($($t)*); } };
    (debug, $($t:tt)*) => { { let _ = ::std::format!($($t)*); } };
    (trace, $($t:tt)*) => { { let _ = ::std::format!($($t)*); } };
    (warn,  $($t:tt)*) => { ::std::eprintln!("[WARN]  {}", ::std::format!($($t)*)); };
    (error, $($t:tt)*) => { ::std::eprintln!("[ERROR] {}", ::std::format!($($t)*)); };
}

#[macro_export]
macro_rules! info  { ($($t:tt)*) => { $crate::masq::__masq_log!(info,  $($t)*) } }
#[macro_export]
macro_rules! debug { ($($t:tt)*) => { $crate::masq::__masq_log!(debug, $($t)*) } }
#[macro_export]
macro_rules! trace { ($($t:tt)*) => { $crate::masq::__masq_log!(trace, $($t)*) } }
#[macro_export]
macro_rules! warn  { ($($t:tt)*) => { $crate::masq::__masq_log!(warn,  $($t)*) } }
#[macro_export]
macro_rules! error { ($($t:tt)*) => { $crate::masq::__masq_log!(error, $($t)*) } }

// ── `bytes` shim ── drop-in for `use bytes as ...;` ────────────────────────
//
// `gossip.rs`/`shuffle.rs` both pass a `Bytes` value straight into
// `transport::gossip::GossipTopic::broadcast`/`publish`, so this crate's `Bytes` has to be the
// SAME nominal type transport takes. transport uses the `bytes` crate's `Bytes`, so that is
// what is re-exported here rather than a second, structurally identical type.
pub use bytes::Bytes;
