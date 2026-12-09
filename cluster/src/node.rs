//! The node: the async driver that owns a core, a storage and a transport.
//!
//! One node is:
//!
//! * a TCP listener (optionally TLS) that accepts peers and clients;
//! * a tick loop that advances the consensus core and ships the messages it produced;
//! * the durable storage ([`crate::storage::DiskStorage`]);
//! * a client surface: `Put`, `Get` and `Status`.
//!
//! Everything that decides *what* happens is in [`crate::core`]; this module only moves bytes
//! and turns them into ticks.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, Mutex};

use crate::core::{Config as CoreConfig, CoreMessage, Raft, Role};
use crate::storage::DiskStorage;
use crate::transport::{
    authorized, read_message, write_message, ClientCall, ClientRequest, ClientResponse, Envelope,
};
use crate::types::{Command, NodeId, PeerAddr};

/// How a node is configured.
#[derive(Clone, Debug)]
pub struct NodeConfig {
    /// This node's id.
    pub id: NodeId,
    /// The data directory: the replicated log, the snapshot and the persistent state.
    pub dir: PathBuf,
    /// The address to listen on.
    pub listen: SocketAddr,
    /// The other nodes, by id.
    pub peers: BTreeMap<NodeId, PeerAddr>,
    /// The shared secret every message carries.
    pub token: String,
    /// The tick, in milliseconds.
    pub tick_ms: u64,
    /// The election timeout range, in ticks.
    pub election_timeout: (u64, u64),
    /// The heartbeat interval, in ticks.
    pub heartbeat_interval: u64,
    /// The seed for the election-timeout jitter.
    pub seed: u64,
    /// The TLS certificate and key, when the transport is encrypted.
    pub tls: Option<TlsFiles>,
}

/// The certificate and key files for the TLS transport.
#[derive(Clone, Debug)]
pub struct TlsFiles {
    /// The PEM certificate chain.
    pub cert: PathBuf,
    /// The PEM private key.
    pub key: PathBuf,
}

/// A client call that is waiting for its entry to be committed.
struct PendingCall {
    index: u64,
    tx: mpsc::Sender<Envelope>,
}

/// A running node.
pub struct Node {
    id: NodeId,
    raft: Arc<Mutex<Raft>>,
    peers: BTreeMap<NodeId, PeerAddr>,
    token: String,
    tick_ms: u64,
    listen: SocketAddr,
    tls: Option<TlsFiles>,
    pending: Arc<Mutex<BTreeMap<u64, PendingCall>>>,
}

impl Node {
    /// Build a node and open its storage.
    ///
    /// # Errors
    /// When the storage cannot be opened.
    pub async fn open(config: NodeConfig) -> std::io::Result<Node> {
        let (storage, _report) = DiskStorage::open(&config.dir)?;
        let core_config = CoreConfig {
            id: config.id,
            peers: config.peers.keys().copied().collect(),
            election_timeout: config.election_timeout,
            heartbeat_interval: config.heartbeat_interval,
            seed: config.seed,
            max_entries_per_append: 64,
        };
        let raft = Raft::new(core_config, Box::new(storage))?;
        Ok(Node {
            id: config.id,
            raft: Arc::new(Mutex::new(raft)),
            peers: config.peers,
            token: config.token,
            tick_ms: config.tick_ms,
            listen: config.listen,
            tls: config.tls,
            pending: Arc::new(Mutex::new(BTreeMap::new())),
        })
    }

    /// This node's id.
    #[must_use]
    pub fn id(&self) -> NodeId {
        self.id
    }

    /// The address the node listens on.
    #[must_use]
    pub fn listen_addr(&self) -> SocketAddr {
        self.listen
    }

    /// Run the node until the process is stopped.
    ///
    /// # Errors
    /// When the listener cannot be bound.
    pub async fn run(self: Arc<Self>) -> std::io::Result<()> {
        let listener = TcpListener::bind(self.listen).await?;
        let acceptor = match &self.tls {
            Some(files) => Some(build_tls(files)?),
            None => None,
        };
        self.run_with(listener, acceptor, iotadb::accept::stderr_sink())
            .await
    }

    /// The node's loop over an already-bound listener: the accept task and the tick loop.
    /// [`Node::run`] is this with a fresh bind and the stderr sink; the unit test hands it an
    /// acceptor that injects errors and a sink it can read, so the row covers the wiring `run`
    /// actually uses rather than calling the helper directly.
    async fn run_with<A, S>(
        self: Arc<Self>,
        mut listener: A,
        acceptor: Option<Arc<rustls::ServerConfig>>,
        mut sink: S,
    ) -> std::io::Result<()>
    where
        A: iotadb::accept::Acceptor + Send + 'static,
        S: FnMut(&str) + Send + 'static,
    {
        let accept_node = Arc::clone(&self);
        tokio::spawn(async move {
            // The same guard as every server face: an accept error (EMFILE, ENFILE,
            // ECONNABORTED) is this listener's trouble, not the node's, and it is logged at most
            // once per interval with a back-off instead of a hot spin.
            let mut guard = iotadb::accept::AcceptGuard::new("cluster");
            loop {
                let (stream, _peer) = accept_resilient(&mut listener, &mut guard, &mut sink).await;
                let node = Arc::clone(&accept_node);
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Err(e) = node.serve_connection(stream, acceptor).await {
                        // A peer that goes away is normal (a partition, a restart).
                        let _ = e;
                    }
                });
            }
        });
        // The tick loop.
        loop {
            tokio::time::sleep(Duration::from_millis(self.tick_ms)).await;
            self.tick().await;
        }
    }

    /// One tick: advance the core, ship what it produced, and answer the calls that committed.
    pub async fn tick(self: &Arc<Self>) {
        let (outbox, committed, term, role) = {
            let mut raft = self.raft.lock().await;
            raft.tick();
            let outbox = raft.take_outbox();
            let committed = raft.commit_index();
            let term = raft.term();
            let role = raft.role().as_str().to_string();
            (outbox, committed, term, role)
        };
        // Answer the client calls whose entries are committed. The answer goes back through the
        // call's own connection: the call was parked with its sender when the entry was
        // proposed, and it is answered here, once the entry is committed.
        let ready: Vec<(u64, Envelope, mpsc::Sender<Envelope>)> = {
            let mut pending = self.pending.lock().await;
            let ids: Vec<u64> = pending
                .iter()
                .filter(|(_, p)| p.index <= committed)
                .map(|(id, _)| *id)
                .collect();
            let mut ready = Vec::new();
            for id in ids {
                if let Some(p) = pending.remove(&id) {
                    let response = ClientResponse {
                        ok: true,
                        value: None,
                        error: None,
                        term,
                        role: role.clone(),
                        leader: Some(self.id),
                    };
                    ready.push((id, Envelope::reply(&self.token, response), p.tx));
                }
            }
            ready
        };
        for (_, envelope, tx) in ready {
            let _ = tx.send(envelope).await;
        }
        // Ship the consensus messages.
        for (peer, msg) in outbox {
            let this = Arc::clone(self);
            tokio::spawn(async move {
                this.send_to(peer, msg).await;
            });
        }
    }

    /// Send one message to a peer and feed the answer back into the core.
    async fn send_to(self: &Arc<Self>, peer: NodeId, msg: CoreMessage) {
        let Some(addr) = self.peers.get(&peer).cloned() else {
            return;
        };
        let envelope = Envelope::raft(&self.token, msg);
        let Ok(mut stream) = TcpStream::connect(&addr).await else {
            // The peer is unreachable: that is a partition, not an error to shout about. The
            // election timer will make this node step down or re-elect on its own.
            return;
        };
        if write_message(&mut stream, &envelope).await.is_err() {
            return;
        }
        let Ok(reply) = read_message(&mut stream).await else {
            return;
        };
        if !authorized(&reply, &self.token) {
            return;
        }
        if let Some(msg) = reply.raft {
            let mut raft = self.raft.lock().await;
            let _ = raft.step(msg);
        }
    }

    /// Serve one connection.
    async fn serve_connection(
        self: &Arc<Self>,
        stream: TcpStream,
        acceptor: Option<Arc<rustls::ServerConfig>>,
    ) -> std::io::Result<()> {
        let (mut reader, mut writer): (Box<dyn AsyncRead + Unpin + Send>, Box<dyn AsyncWrite + Unpin + Send>) =
            match &acceptor {
                None => {
                    let (r, w) = stream.into_split();
                    (Box::new(r), Box::new(w))
                }
                Some(config) => {
                    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::clone(config));
                    let tls = acceptor.accept(stream).await?;
                    let (r, w) = tokio::io::split(tls);
                    (Box::new(r), Box::new(w))
                }
            };
        let (tx, mut rx) = mpsc::channel::<Envelope>(8);
        // The writer task: everything the node wants to answer goes through here.
        let writer_task = tokio::spawn(async move {
            while let Some(envelope) = rx.recv().await {
                if write_message(&mut writer, &envelope).await.is_err() {
                    break;
                }
            }
        });
        loop {
            let envelope = match read_message(&mut reader).await {
                Ok(e) => e,
                Err(_) => break,
            };
            if !authorized(&envelope, &self.token) {
                // A message without the right secret is not acted on, and the connection ends.
                break;
            }
            if let Some(msg) = envelope.raft {
                let mut raft = self.raft.lock().await;
                let _ = raft.step(msg);
                continue;
            }
            if let Some(call) = envelope.call {
                self.handle_call(call, &tx).await;
            }
        }
        drop(tx);
        let _ = writer_task.await;
        Ok(())
    }

    /// Handle a client's call.
    async fn handle_call(&self, call: ClientCall, tx: &mpsc::Sender<Envelope>) {
        let response = match call.request {
            ClientRequest::Status => {
                let raft = self.raft.lock().await;
                ClientResponse {
                    ok: true,
                    value: None,
                    error: None,
                    term: raft.term(),
                    role: raft.role().as_str().to_string(),
                    leader: raft.leader_id(),
                }
            }
            ClientRequest::Get { ref key } => {
                let raft = self.raft.lock().await;
                ClientResponse {
                    ok: true,
                    value: raft.machine.get(key).map(str::to_string),
                    error: None,
                    term: raft.term(),
                    role: raft.role().as_str().to_string(),
                    leader: raft.leader_id(),
                }
            }
            ClientRequest::Put {
                ref key,
                ref value,
            } => {
                let command = Command::Set {
                    key: key.clone(),
                    value: value.clone(),
                };
                if !command.is_encodable() {
                    ClientResponse {
                        ok: false,
                        value: None,
                        error: Some("a key or a value may not contain a tab or a newline".into()),
                        term: 0,
                        role: String::new(),
                        leader: None,
                    }
                } else {
                    let mut raft = self.raft.lock().await;
                    match raft.propose(command) {
                        Ok(Some(index)) => {
                            drop(raft);
                            let mut pending = self.pending.lock().await;
                            pending.insert(
                                call.id,
                                PendingCall {
                                    index,
                                    tx: tx.clone(),
                                },
                            );
                            // The answer comes when the entry is committed.
                            return;
                        }
                        Ok(None) => ClientResponse {
                            ok: false,
                            value: None,
                            error: Some("this node is not the leader".into()),
                            term: raft.term(),
                            role: raft.role().as_str().to_string(),
                            leader: raft.leader_id(),
                        },
                        Err(e) => ClientResponse {
                            ok: false,
                            value: None,
                            error: Some(e.to_string()),
                            term: 0,
                            role: String::new(),
                            leader: None,
                        },
                    }
                }
            }
        };
        let _ = tx.send(Envelope::reply(&self.token, response)).await;
    }
}

/// Build a TLS server configuration from PEM files.
fn build_tls(files: &TlsFiles) -> std::io::Result<Arc<rustls::ServerConfig>> {
    let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
        rustls_pemfile::certs(&mut std::io::BufReader::new(std::fs::File::open(&files.cert)?))
            .collect::<Result<_, _>>()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let key = rustls_pemfile::private_key(&mut std::io::BufReader::new(std::fs::File::open(
        &files.key,
    )?))
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?
    .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "no private key"))?;
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(Arc::new(config))
}

/// A client of a cluster node.
pub struct Client {
    addr: PeerAddr,
    token: String,
    next_id: u64,
}

impl Client {
    /// A client for the node at `addr`.
    #[must_use]
    pub fn new(addr: impl Into<PeerAddr>, token: impl Into<String>) -> Client {
        Client {
            addr: addr.into(),
            token: token.into(),
            next_id: 1,
        }
    }

    /// Send one call and wait for the answer.
    pub async fn call(&mut self, request: ClientRequest) -> Result<ClientResponse, String> {
        let id = self.next_id;
        self.next_id += 1;
        let envelope = Envelope::call(
            &self.token,
            ClientCall {
                id,
                request,
            },
        );
        let mut stream = TcpStream::connect(&self.addr)
            .await
            .map_err(|e| format!("cannot reach {}: {e}", self.addr))?;
        write_message(&mut stream, &envelope)
            .await
            .map_err(|e| format!("cannot send: {e}"))?;
        let reply = read_message(&mut stream)
            .await
            .map_err(|e| format!("no answer: {e}"))?;
        if !authorized(&reply, &self.token) {
            return Err("the node's answer did not carry the right secret".to_string());
        }
        reply.reply.ok_or_else(|| "the node's answer was not a reply".to_string())
    }

    /// Write a key. The call returns once the entry is committed.
    pub async fn put(&mut self, key: &str, value: &str) -> Result<ClientResponse, String> {
        self.call(ClientRequest::Put {
            key: key.to_string(),
            value: value.to_string(),
        })
        .await
    }

    /// Read a key.
    pub async fn get(&mut self, key: &str) -> Result<ClientResponse, String> {
        self.call(ClientRequest::Get {
            key: key.to_string(),
        })
        .await
    }

    /// Ask for the node's status.
    pub async fn status(&mut self) -> Result<ClientResponse, String> {
        self.call(ClientRequest::Status).await
    }
}

/// The role a node reports, as a string.
#[must_use]
pub fn role_name(role: Role) -> &'static str {
    role.as_str()
}

/// Accept one peer, surviving accept errors: the shared [`iotadb::accept::AcceptGuard`]
/// rate-limits the log and returns the back-off, so an EMFILE storm neither ends the node nor
/// hot-spins this loop. The listener is never re-bound.
async fn accept_resilient<A: iotadb::accept::Acceptor>(
    listener: &mut A,
    guard: &mut iotadb::accept::AcceptGuard,
    sink: &mut (dyn FnMut(&str) + Send),
) -> (TcpStream, SocketAddr) {
    loop {
        match iotadb::accept::Acceptor::accept(listener).await {
            Ok(accepted) => {
                guard.on_success(Instant::now(), sink);
                return accepted;
            }
            Err(e) => {
                let wait = guard.on_error(Instant::now(), &e, sink);
                tokio::time::sleep(wait).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A listener that injects `left` EMFILE errors, then delegates to the real one, counting
    /// every `accept()` call so the test can see the loop is not spinning.
    struct Flaky {
        inner: TcpListener,
        left: Arc<AtomicUsize>,
        calls: Arc<AtomicUsize>,
    }

    impl iotadb::accept::Acceptor for Flaky {
        async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.left.load(Ordering::SeqCst) > 0 {
                self.left.fetch_sub(1, Ordering::SeqCst);
                return Err(io::Error::from_raw_os_error(24)); // EMFILE
            }
            self.inner.accept().await
        }
    }

    /// N3: the row covers the wiring `Node::run` uses (`run_with`), not just the helper. An
    /// injected accept error goes through `AcceptGuard`: it is logged once, backed off (three
    /// errors = 100 + 200 + 400 ms), and the node accepts again. Reverting the error arm to
    /// `Err(_) => continue` leaves `lines` empty, so this row turns red.
    #[tokio::test]
    async fn the_run_accept_loop_backs_off_and_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let node = Arc::new(
            Node::open(NodeConfig {
                id: 1,
                dir: dir.path().to_path_buf(),
                listen: addr,
                peers: BTreeMap::new(),
                token: "test-token".to_string(),
                tick_ms: 50,
                election_timeout: (5, 10),
                heartbeat_interval: 2,
                seed: 7,
                tls: None,
            })
            .await
            .unwrap(),
        );
        let left = Arc::new(AtomicUsize::new(3));
        let calls = Arc::new(AtomicUsize::new(0));
        let flaky = Flaky {
            inner: listener,
            left: Arc::clone(&left),
            calls: Arc::clone(&calls),
        };
        let lines: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_lines = Arc::clone(&lines);
        let sink = move |line: &str| sink_lines.lock().unwrap().push(line.to_string());
        let running = tokio::spawn(async move { node.run_with(flaky, None, sink).await });
        let client = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let deadline = Instant::now() + Duration::from_secs(10);
        while calls.load(Ordering::SeqCst) < 4 {
            assert!(
                Instant::now() < deadline,
                "the accept loop never reached the fourth call"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        client.await.unwrap();
        let written = lines.lock().unwrap();
        assert_eq!(
            written.len(),
            1,
            "only the first failure is written inside the interval: {written:?}"
        );
        assert!(
            written[0].contains("cluster accept failed"),
            "{}",
            written[0]
        );
        running.abort();
    }
}
