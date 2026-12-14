//! The HTTP and ring-hash surface this crate builds on, in one place.
//!
//! Every HTTP type iotadb-core serves or fetches with (`Router`, `Request`, `Response`,
//! `Method`, `StatusCode`, `PathParams`, `Client`, `serve`, the error types) comes from the
//! servelet crates, and the consistent-hash ring comes from `transport::load_balance`.
//! Re-exporting them here keeps a single import path for the rest of the crate and for
//! consumers such as iotadb-server, so a consumer needs no direct servelet dependency.

pub use servelet_client::Client;
pub use servelet_core::{
    oneshot, Error, Method, Request, Response, Result, Service, StatusCode, Uri,
};
pub use servelet_h1::{serve, serve_connection};
pub use servelet_router::{BoxHandler, PathParams, Router};
pub use servelet_tls::serve_tls;
pub use transport::load_balance::{consistent_ring_index, CONSISTENT_HASH_VNODES};
