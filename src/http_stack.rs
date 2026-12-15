//! The HTTP and ring-hash surface this crate builds on, in one place.
//!
//! Every HTTP type iotadb-core serves or fetches with (`Router`, `Request`, `Response`,
//! `Method`, `StatusCode`, `PathParams`, `Client`, `serve`, the error types) comes from the
//! servelet crates, and the consistent-hash ring comes from `transport::load_balance`.
//! Re-exporting them here keeps a single import path for the rest of the crate and for
//! consumers such as iotadb-server, so a consumer needs no direct servelet dependency.

pub use servelet_client::Client;
pub use servelet_core::{
    oneshot, Error, HeaderName, HeaderValue, Method, Request, Response, Result, Service,
    StatusCode, Uri,
};
pub use servelet_h1::{serve, serve_connection};
pub use servelet_router::{BoxHandler, PathParams, Router};
pub use servelet_tls::serve_tls;
pub use transport::load_balance::{consistent_ring_index, CONSISTENT_HASH_VNODES};

/// A header value from arbitrary text. servelet validates header values (no CR, LF or other control
/// bytes) so a value built from request-derived text cannot split a response; this keeps the old
/// `with_header(name, text)` call shape by dropping any byte servelet would refuse instead of
/// panicking or sending the field unvalidated. Static values that are known-good are unaffected.
#[must_use]
pub fn header_value(value: impl Into<Vec<u8>>) -> HeaderValue {
    let bytes: Vec<u8> = value.into();
    match HeaderValue::from_bytes(bytes.clone()) {
        Ok(v) => v,
        Err(_) => {
            let clean: Vec<u8> = bytes
                .into_iter()
                .filter(|b| *b == b'\t' || (*b >= 0x20 && *b != 0x7f))
                .collect();
            HeaderValue::from_bytes(clean).unwrap_or_else(|_| HeaderValue::from_static(""))
        }
    }
}

#[cfg(test)]
mod header_value_tests {
    use super::header_value;

    #[test]
    fn a_clean_value_is_kept_verbatim() {
        assert_eq!(
            header_value("application/json").as_bytes(),
            b"application/json"
        );
        assert_eq!(header_value(String::from("a\tb")).as_bytes(), b"a\tb");
    }

    #[test]
    fn control_bytes_that_could_split_a_response_are_dropped() {
        let v = header_value("x\r\nset-cookie: pwned=1\0");
        assert_eq!(v.as_bytes(), b"xset-cookie: pwned=1");
        assert!(!v
            .as_bytes()
            .iter()
            .any(|b| *b == b'\r' || *b == b'\n' || *b == 0));
    }
}
