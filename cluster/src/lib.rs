//! `iotadb-cluster` — distributed replication for iotaDB.
//!
//! # What this is
//!
//! A real cluster, not a mock: a deterministic consensus core, a durable replicated log built
//! on the house journal (`iotadb-log`), and a multi-process transport with wire authentication
//! and optional TLS.
//!
//! # The three layers
//!
//! | layer | what it is | where |
//! |---|---|---|
//! | the core | the Raft protocol: roles, terms, elections, replication, commit | [`core`] |
//! | the storage | the replicated log, the snapshot and the persistent term/vote | [`storage`] |
//! | the node | the async driver that owns a core, a storage and a transport | [`node`] |
//!
//! The core has no I/O at all: it consumes messages and ticks and produces messages. That is
//! what makes the cluster *checkable*: [`sim`] drives several nodes inside one process with a
//! network that can be cut at an exact point, and [`checker`] — an independent implementation
//! that reads the raw logs — decides whether anything unsafe happened.
//!
//! # What is replicated
//!
//! A key/value state machine with last-write-wins semantics ([`types::Machine`]). The commands
//! are written in the house `.kvlog` text format, so the replicated log is a `.kvlog` file and
//! the house reader can read it.
//!
//! # What is *not* here
//!
//! * **Joint consensus.** A membership change takes effect when it is appended (Raft §6's
//!   single-server change). `docs/CLUSTER.md` states what that costs.
//! * **The row face.** The RESP row store is not replicated by this crate yet; the cluster
//!   fronts its own key/value machine. `docs/CLUSTER.md` says so.
//! * **Client-driven reads.** A read is served by the local node's applied state; a stale read
//!   is possible on a follower. Linearizable reads need a leader round trip and are not
//!   implemented.

#![deny(missing_docs)]

pub mod checker;
pub mod core;
pub mod mem;
pub mod node;
pub mod sim;
pub mod storage;
pub mod transport;
pub mod types;

pub use core::{Config, CoreMessage, Raft, Role, Storage};
pub use node::{Client, Node, NodeConfig};
pub use storage::DiskStorage;
pub use types::{Command, Entry, LogIndex, Machine, NodeId, PeerAddr, Snapshot, Term};
