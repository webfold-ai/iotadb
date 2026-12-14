//! `iotadb-log` — an append-only segmented durable log with CRC32 framing and
//! configurable fsync policy. std-only, Aeneas-extractable.
//!
//! ## What this crate is
//!
//! A standalone typed-crash-resistant replacement for the `kvlog` pattern that
//! `iotadb`'s `workflow::store` and kleis `kvlog.rs` currently use, addressing
//! five gaps the brief verifies:
//!
//! | gap | this crate |
//! |-----|-----------|
//! | whole-file replay on open | reads only the active segment + recovery scan, O(valid prefix) |
//! | no fsync | three [`FsyncPolicy`] modes — `EveryRecord`, `GroupCommit` (count / bytes / `max_delay`), `Manual` |
//! | no CRC | every record carries a CRC32 of its payload, table-driven |
//! | torn-tail only | torn bytes ANYWHERE in the segment are detected and the file is truncated to the longest valid prefix |
//! | second-process blindness | [`Log::tail`] re-reads the file length on every step — a separately-opened writer handle becomes visible the moment it syncs |
//!
//! ## Public surface
//!
//! - [`Log`] — append / flush_due / read_from / tail / sync / compact
//! - [`Clock`], [`SystemClock`], [`ManualClock`] — injected monotonic ticks for the `GroupCommit` `max_delay` bound
//! - [`FsyncPolicy`] — durability-mode enum
//! - [`frame::Record`], [`crate::frame::decode_at`], [`crate::frame::build_record`] — raw frame encode/decode
//! - [`writer::FileWriter`], [`writer::FaultyWriter`] — production + fault-injecting writers
//! - [`compact::compact_file`] — predicate-free compaction
//! - [`compat::KvlogReader`] — read existing `.kvlog` files into the same record stream
//!
//! ## Aeneas-extractable core
//!
//! Integer arithmetic only (no `f32`/`f64`), no `unsafe`, no closures in the
//! pure core, no trait objects — `W: Writer` is statically dispatched.
//! `BTreeMap`/`Vec` only (no `HashMap`).
//!
//! ## Layout
//!
//! ```text
//! [len u32 BE 4 bytes][crc32 u32 BE 4 bytes][payload len bytes]
//! ```
//!
//! A record's file offset is the byte offset of its length field. Offsets
//! are monotonic `u64` and survive across reopens (a fresh `Log::open`
//! recomputes `end` by replay).

pub mod checkpoint;
pub mod clock;
pub mod compact;
pub mod compat;
pub mod crc32;
pub mod frame;
pub mod log;
pub mod policy;
pub mod reader;
pub mod writer;

// Property checkers R1-R5 (live in `properties.rs`, only when `cfg(test)`).
#[cfg(test)]
pub mod properties;

// Bench harness — only when `cfg(test)`.
#[cfg(test)]
pub mod bench;

// ─── re-exports ──────────────────────────────────────────────────────────────

pub use crate::clock::{Clock, ManualClock, SystemClock, TICKS_PER_SECOND};
pub use crate::frame::{build_record, decode_at, FrameError, Record, HEADER_LEN, MAX_LEN};
pub use crate::log::{IterRecord, Log, Offset, ReadFrom, RecoveryReport, Tail};
pub use crate::policy::{FsyncPolicy, GroupTracker};
pub use crate::writer::{FaultyWriter, FileWriter, Reader, Writer, WriterError};
