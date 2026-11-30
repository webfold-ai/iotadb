//! The wire protocol: framed JSON over TCP, with a shared secret on every message.
//!
//! # Framing
//!
//! A message is a four-byte big-endian length followed by that many bytes of JSON. A length
//! above [`MAX_MESSAGE`] is refused rather than allocated, so a peer cannot make the receiver
//! reserve an arbitrary amount of memory.
//!
//! # Authentication
//!
//! Every message carries the cluster's shared secret. A message whose secret does not match is
//! dropped and the connection is closed. The comparison is constant time, so a wrong secret
//! cannot be discovered a byte at a time.
//!
//! The secret is *authentication*, not *confidentiality*: the transport may be plain TCP or TLS.
//! When TLS is configured, the cluster's traffic is encrypted as well as authenticated, and the
//! provider is the one `iotadb::fips` selects. That selection is not a CMVP identity proof: with
//! the current AWS-LC candidate, `required` refuses and `permitted` explicitly falls back to ring.

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::core::CoreMessage;
use crate::types::NodeId;

/// The largest message the transport accepts.
pub const MAX_MESSAGE: usize = 8 * 1024 * 1024;

/// A client request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClientRequest {
    /// Write a key.
    Put {
        /// The key.
        key: String,
        /// The value.
        value: String,
    },
    /// Read a key.
    Get {
        /// The key.
        key: String,
    },
    /// Ask for the node's status.
    Status,
}

/// A client's call, with the id the answer carries back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientCall {
    /// The call's id.
    pub id: u64,
    /// What the client wants.
    pub request: ClientRequest,
}

/// The answer to a client call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientResponse {
    /// Did the call succeed?
    pub ok: bool,
    /// The value, for a read.
    pub value: Option<String>,
    /// The error, for a failure.
    pub error: Option<String>,
    /// The node's term when it answered.
    pub term: u64,
    /// The node's role when it answered.
    pub role: String,
    /// The leader the node knows about, if any.
    pub leader: Option<NodeId>,
}

/// One message on the wire.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    /// The shared secret that authenticates the sender.
    pub token: String,
    /// A consensus message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raft: Option<CoreMessage>,
    /// A client's call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<ClientCall>,
    /// The answer to a client's call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<ClientResponse>,
}

impl Envelope {
    /// A consensus message.
    #[must_use]
    pub fn raft(token: &str, msg: CoreMessage) -> Envelope {
        Envelope {
            token: token.to_string(),
            raft: Some(msg),
            call: None,
            reply: None,
        }
    }

    /// A client's call.
    #[must_use]
    pub fn call(token: &str, call: ClientCall) -> Envelope {
        Envelope {
            token: token.to_string(),
            raft: None,
            call: Some(call),
            reply: None,
        }
    }

    /// The answer to a client's call.
    #[must_use]
    pub fn reply(token: &str, reply: ClientResponse) -> Envelope {
        Envelope {
            token: token.to_string(),
            raft: None,
            call: None,
            reply: Some(reply),
        }
    }
}

/// Compare two secrets in constant time.
///
/// A mismatch must not be discoverable by measuring how long the comparison took, so the whole
/// comparison runs and the difference is folded into the result.
#[must_use]
pub fn secrets_match(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        // Still walk a fixed amount of work, so the length is the only thing the timing shows.
        let mut diff = 1u8;
        for (x, y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        for x in b.iter().skip(a.len()) {
            diff |= *x;
        }
        // The mismatch is already known; the walk above is the point, so it must not be
        // optimised away.
        let _ = std::hint::black_box(diff);
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Is this envelope authentic?
#[must_use]
pub fn authorized(envelope: &Envelope, token: &str) -> bool {
    secrets_match(&envelope.token, token)
}

/// Write one message.
pub async fn write_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    envelope: &Envelope,
) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(envelope)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    if bytes.len() > MAX_MESSAGE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the message is too large",
        ));
    }
    writer
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await?;
    writer.write_all(&bytes).await?;
    writer.flush().await
}

/// Read one message.
pub async fn read_message<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Envelope> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header).await?;
    let len = u32::from_be_bytes(header) as usize;
    if len > MAX_MESSAGE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the peer announced a message that is too large",
        ));
    }
    let mut bytes = vec![0u8; len];
    reader.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_comparison_is_exact() {
        assert!(secrets_match("abc", "abc"));
        assert!(!secrets_match("abc", "abd"));
        assert!(!secrets_match("abc", "ab"));
        assert!(!secrets_match("", "x"));
        assert!(secrets_match("", ""));
    }

    #[test]
    fn an_envelope_round_trips_through_json() {
        let env = Envelope::raft(
            "secret",
            CoreMessage::RequestVote {
                term: 3,
                candidate_id: 2,
                last_log_index: 7,
                last_log_term: 3,
            },
        );
        let bytes = serde_json::to_vec(&env).expect("json");
        let back: Envelope = serde_json::from_slice(&bytes).expect("back");
        assert_eq!(back, env);
        assert!(authorized(&back, "secret"));
        assert!(!authorized(&back, "other"));
    }

    #[tokio::test]
    async fn a_message_round_trips_through_the_framing() {
        let env = Envelope::call(
            "secret",
            ClientCall {
                id: 1,
                request: ClientRequest::Put {
                    key: "k".into(),
                    value: "v".into(),
                },
            },
        );
        let mut buf: Vec<u8> = Vec::new();
        write_message(&mut buf, &env).await.expect("write");
        let mut slice = buf.as_slice();
        let back = read_message(&mut slice).await.expect("read");
        assert_eq!(back, env);
    }

    #[tokio::test]
    async fn an_oversized_length_is_refused() {
        let mut buf: Vec<u8> = Vec::new();
        buf.extend_from_slice(&(MAX_MESSAGE as u32 + 1).to_be_bytes());
        let mut slice = buf.as_slice();
        let err = read_message(&mut slice).await.expect_err("too large");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
