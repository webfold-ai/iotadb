//! The identifier encodings the Iceberg REST path uses.
//!
//! Two encodings, both fixed by the wire contract and both load-bearing because a namespace is
//! *one or more* levels inside a *single* path segment:
//!
//! * a namespace's levels are joined by the ASCII unit separator `U+001F`;
//! * the result is percent-encoded for the path, and `+` decodes to a space (a client that sends
//!   `name+with+space` and one that sends `name%20with%20space` mean the same namespace).
//!
//! This is the same pair lakekeeper's `NamespaceIdentUrl` applies
//! (`crates/lakekeeper/src/api/iceberg/v1/namespace.rs`) and the same pair the pinned `iceberg`
//! crate's `NamespaceIdent::to_url_string` produces for the JSON side. Our router hands us the
//! **raw** segment — `servelet-router` captures `:name` un-decoded, unlike axum — so the decode has
//! to happen here, once, and nowhere else.

use percent_encoding::{percent_decode_str, utf8_percent_encode, NON_ALPHANUMERIC};

/// The JSON-level encoding of a namespace: levels joined by `U+001F`, nothing escaped.
#[must_use]
pub fn namespace_wire(parts: &[String]) -> String {
    parts.join("\u{1f}")
}

/// The **path** encoding of a namespace: levels joined by `U+001F`, then percent-encoded.
#[must_use]
pub fn encode_namespace(parts: &[String]) -> String {
    utf8_percent_encode(&namespace_wire(parts), NON_ALPHANUMERIC).to_string()
}

/// Decode a `{namespace}` path segment into its levels.
///
/// Returns `None` for an empty namespace — a namespace with no levels is not a namespace.
#[must_use]
pub fn decode_namespace(raw: &str) -> Option<Vec<String>> {
    let decoded = percent_decode_str(raw).decode_utf8_lossy();
    let parts: Vec<String> = decoded
        .split('\u{1f}')
        .map(|part| part.replace('+', " "))
        .collect();
    if parts.is_empty() || parts.iter().all(String::is_empty) {
        return None;
    }
    Some(parts)
}

/// Decode a `{table}` / `{prefix}` / `{view}` path segment: percent-decoded, then `+` is a space.
///
/// The order is the reference's (`percent-decode`, then `+` → space), so a literal `+` in a name has
/// to be spelled `%252B` — the same wart lakekeeper has, kept because the point of this module is
/// to decode what clients actually send at lakekeeper-compatible clients.
#[must_use]
pub fn decode_segment(raw: &str) -> String {
    let decoded = percent_decode_str(raw).decode_utf8_lossy();
    decoded.replace('+', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn a_single_level_namespace_round_trips() {
        let p = parts(&["main"]);
        assert_eq!(encode_namespace(&p), "main");
        assert_eq!(decode_namespace("main").unwrap(), p);
    }

    #[test]
    fn a_multi_level_namespace_uses_the_unit_separator() {
        let p = parts(&["main", "sub"]);
        let encoded = encode_namespace(&p);
        assert!(
            !encoded.contains('/'),
            "one path segment, not two: {encoded}"
        );
        assert_eq!(decode_namespace(&encoded).unwrap(), p);
        assert_eq!(decode_namespace("main%1Fsub").unwrap(), p);
        assert_eq!(decode_namespace("main%1fsub").unwrap(), p, "either case");
    }

    #[test]
    fn a_space_is_either_percent_or_plus() {
        assert_eq!(
            decode_namespace("with+space").unwrap(),
            parts(&["with space"])
        );
        assert_eq!(
            decode_namespace("with%20space").unwrap(),
            parts(&["with space"])
        );
        assert_eq!(decode_segment("t+1"), "t 1");
        assert_eq!(decode_segment("t%201"), "t 1");
    }

    #[test]
    fn an_empty_namespace_is_not_a_namespace() {
        assert!(decode_namespace("").is_none());
    }
}
