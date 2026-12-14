//! Networked transport for the stream face's `Log`/`ConsumerGroup` over native gossip — the
//! `StreamGroups.lean` federation actually distributed, no iroh dependency.   CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`
//!
//! A published record broadcasts to the gossip topic; every subscribed peer mirrors it into its
//! own local [`Log`], so each peer's own `ConsumerGroup`s read it under the SAME isolation/poison-
//! containment guarantees already proven locally — the network layer changes nothing about that
//! proof, it just feeds the log from more than one place.
//!
//! Gossip makes no total-order guarantee across peers; a peer's own `Log` grows in the order IT
//! received messages. That is an honest property of gossip transport.

use super::{ConsumerGroup, Law, Log, Polled};
use crate::masq::Bytes;
use std::sync::Arc;
use tokio::sync::Mutex;
pub use transport::gossip::GossipError;
pub use transport::gossip::{bind_with_bootstrap as bind, topic_id_for as topic_id};
use transport::gossip::{GossipTopic, TopicId};
use transport::native::NativeEndpoint;
pub use transport::{PeerAddr, PeerId};

/// A `Log<Bytes>` kept in sync with a native gossip topic. Every message this peer receives on
/// the topic becomes a new record.
pub struct GossipLog {
    log: Arc<Mutex<Log<Bytes>>>,
    topic: Arc<GossipTopic>,
    _pump: tokio::task::JoinHandle<()>,
}

impl GossipLog {
    /// Join `topic` on a native endpoint, bootstrapping via `peers` (may be empty), and start
    /// mirroring every received message into a local `Log`.
    pub async fn join(
        endpoint: &NativeEndpoint,
        topic: TopicId,
        peers: Vec<PeerAddr>,
    ) -> Result<Self, GossipError> {
        let topic = Arc::new(GossipTopic::join(endpoint, topic, peers).await?);
        let log: Arc<Mutex<Log<Bytes>>> = Arc::new(Mutex::new(Log::new()));
        let pump_topic = topic.clone();
        let pump_log = log.clone();
        let pump = tokio::spawn(async move {
            while let Some(bytes) = pump_topic.recv().await {
                pump_log.lock().await.push(bytes);
            }
        });
        Ok(GossipLog {
            log,
            topic,
            _pump: pump,
        })
    }

    /// Broadcast a record to every peer on this topic.
    pub async fn publish(&mut self, record: Bytes) -> Result<(), GossipError> {
        self.topic.broadcast(record).await
    }

    /// The number of records this peer has received on the topic so far.
    pub async fn len(&self) -> usize {
        self.log.lock().await.len()
    }

    /// Whether no record has been received on the topic yet.
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// Poll a [`ConsumerGroup`] against this topic's local mirror, splitting valid from poison
    /// records under `law`.
    pub async fn poll(
        &self,
        group: &mut ConsumerGroup,
        law: &impl Law<Bytes>,
    ) -> (Vec<Bytes>, Vec<Bytes>) {
        let log = self.log.lock().await;
        let Polled { valid, poison } = group.poll(&log, law);
        (
            valid.into_iter().cloned().collect(),
            poison.into_iter().cloned().collect(),
        )
    }
}
