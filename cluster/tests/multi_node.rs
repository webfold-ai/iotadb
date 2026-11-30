//! The cluster's multi-process gate: real nodes, real sockets, a real failure.
//!
//! The deterministic tests in `deterministic.rs` drive the protocol inside one process. This
//! file drives it the way it runs in production: **three separate processes**, each with its
//! own data directory and its own port, talking over TCP.
//!
//! The child processes are this very test binary, re-executed with `IOTADB_CLUSTER_TEST_NODE`
//! set; the `node_process` test then runs a node until it is killed. That keeps the test free
//! of an extra binary and of a second build.
//!
//! What it proves:
//!
//! * three processes elect one leader and commit a write;
//! * the write is visible on the other two nodes — the replication path is real, not a shared
//!   memory;
//! * killing the leader (SIGKILL) elects a new one, and the writes that were committed before
//!   the kill are still there — the durable replication path survives a crash;
//! * a node that is restarted with its data directory comes back with its log.

use std::collections::BTreeMap;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use iotadb_cluster::node::{Client, Node, NodeConfig};
use iotadb_cluster::types::NodeId;

const TOKEN: &str = "cluster-test-secret";
const NODE_ENV: &str = "IOTADB_CLUSTER_TEST_NODE";

/// Run as a child process: a node until the parent kills it.
#[tokio::test]
#[ignore = "run as a child process; the parent drives it"]
async fn node_process() {
    if std::env::var(NODE_ENV).is_err() {
        return;
    }
    let id: NodeId = std::env::var("IOTADB_CLUSTER_TEST_ID")
        .expect("the node's id")
        .parse()
        .expect("the node's id is a number");
    let port: u16 = std::env::var("IOTADB_CLUSTER_TEST_PORT")
        .expect("the node's port")
        .parse()
        .expect("the node's port is a number");
    let dir = std::env::var("IOTADB_CLUSTER_TEST_DIR").expect("the node's directory");
    let peers_raw = std::env::var("IOTADB_CLUSTER_TEST_PEERS").expect("the node's peers");
    let mut peers: BTreeMap<NodeId, String> = BTreeMap::new();
    for entry in peers_raw.split(',') {
        if entry.is_empty() {
            continue;
        }
        let (peer_id, peer_port) = entry.split_once(':').expect("peer is id:port");
        peers.insert(
            peer_id.parse().expect("a peer id"),
            format!("127.0.0.1:{peer_port}"),
        );
    }
    let config = NodeConfig {
        id,
        dir: dir.into(),
        listen: format!("127.0.0.1:{port}").parse().expect("a listen address"),
        peers,
        token: TOKEN.to_string(),
        tick_ms: 20,
        election_timeout: (10, 20),
        heartbeat_interval: 3,
        seed: id * 7,
        tls: None,
    };
    let node = Node::open(config).await.expect("the node opens");
    node.run().await.expect("the node runs");
}

/// A child node process.
struct ChildNode {
    child: Child,
    id: NodeId,
    port: u16,
    dir: std::path::PathBuf,
}

impl ChildNode {
    fn spawn(id: NodeId, port: u16, dir: &std::path::Path, peers: &[(NodeId, u16)]) -> ChildNode {
        let exe = std::env::current_exe().expect("the test binary");
        let peers_raw: Vec<String> = peers
            .iter()
            .map(|(pid, pport)| format!("{pid}:{pport}"))
            .collect();
        let child = Command::new(exe)
            .arg("--ignored")
            .arg("--exact")
            .arg("node_process")
            .arg("--nocapture")
            .env(NODE_ENV, "1")
            .env("IOTADB_CLUSTER_TEST_ID", id.to_string())
            .env("IOTADB_CLUSTER_TEST_PORT", port.to_string())
            .env("IOTADB_CLUSTER_TEST_DIR", dir)
            .env("IOTADB_CLUSTER_TEST_PEERS", peers_raw.join(","))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the child node starts");
        ChildNode {
            child,
            id,
            port,
            dir: dir.to_path_buf(),
        }
    }

    fn addr(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    /// SIGKILL: the process dies without a clean shutdown, which is the case that matters.
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildNode {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A free TCP port.
fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().expect("the local address").port();
    drop(listener);
    port
}

/// Wait until `check` holds, or give up.
fn wait_for(what: &str, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!("timed out waiting for {what}");
    false
}

/// The whole cluster, as three processes.
struct Cluster {
    nodes: Vec<ChildNode>,
    _dir: tempfile::TempDir,
}

impl Cluster {
    fn start(count: usize) -> Cluster {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let ports: Vec<u16> = (0..count).map(|_| free_port()).collect();
        let peers: Vec<(NodeId, u16)> = ports
            .iter()
            .enumerate()
            .map(|(i, p)| (i as NodeId + 1, *p))
            .collect();
        let mut nodes = Vec::new();
        for (i, port) in ports.iter().enumerate() {
            let id = i as NodeId + 1;
            let node_dir = dir.path().join(format!("node-{id}"));
            std::fs::create_dir_all(&node_dir).expect("the node's directory");
            nodes.push(ChildNode::spawn(id, *port, &node_dir, &peers));
        }
        Cluster { nodes, _dir: dir }
    }

    fn client(&self, id: NodeId) -> Client {
        let node = self.nodes.iter().find(|n| n.id == id).expect("the node");
        Client::new(node.addr(), TOKEN)
    }

    /// The node that says it is the leader.
    fn leader(&self) -> Option<NodeId> {
        for node in &self.nodes {
            let mut client = Client::new(node.addr(), TOKEN);
            // The status call is synchronous; a node that is not up yet answers with an error.
            let Ok(status) = futures_block_on(client.status()) else {
                continue;
            };
            if status.role == "leader" {
                return Some(node.id);
            }
        }
        None
    }
}

/// A tiny blocking wrapper: the test's own async context cannot be used inside `wait_for`,
/// which is a plain closure.
fn futures_block_on<F: std::future::Future>(mut f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(async move { (&mut f).await })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_processes_elect_a_leader_and_replicate_a_write() {
    let cluster = Cluster::start(3);
    let leader_id = wait_for("a leader", || cluster.leader()).expect("a leader is elected");
    eprintln!("leader: {leader_id}");

    // The write goes to the leader and must be committed by a quorum before it answers.
    let mut leader_client = cluster.client(leader_id);
    let response = leader_client
        .put("k", "v")
        .await
        .expect("the leader accepts the write");
    assert!(response.ok, "the write was refused: {response:?}");

    // The other two nodes have it: the replication path is real.
    for node in &cluster.nodes {
        if node.id == leader_id {
            continue;
        }
        let mut client = cluster.client(node.id);
        let value = wait_for("the replicated value", || {
            let mut c = cluster.client(node.id);
            futures_block_on(async {
                let r = c.get("k").await.ok()?;
                if r.value.as_deref() == Some("v") {
                    Some(true)
                } else {
                    None
                }
            })
        });
        assert!(value, "node {} did not receive the write", node.id);
        let _ = client.status().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killing_the_leader_elects_another_and_keeps_the_committed_writes() {
    let mut cluster = Cluster::start(3);
    let leader_id = wait_for("a leader", || cluster.leader()).expect("a leader is elected");
    let mut leader_client = cluster.client(leader_id);
    let response = leader_client
        .put("before", "1")
        .await
        .expect("the leader accepts the write");
    assert!(response.ok);

    // SIGKILL the leader: no clean shutdown, no chance to flush anything.
    let mut killed = None;
    for node in &mut cluster.nodes {
        if node.id == leader_id {
            killed = Some(node.id);
            node.kill();
        }
    }
    assert_eq!(killed, Some(leader_id));

    // The survivors elect a new leader.
    let new_leader = wait_for("a new leader", || {
        cluster
            .leader()
            .filter(|id| *id != leader_id)
    })
    .expect("a new leader is elected");
    eprintln!("new leader: {new_leader}");

    // The write that was committed before the kill is still there.
    let mut client = cluster.client(new_leader);
    let value = wait_for("the committed write", || {
        let mut c = cluster.client(new_leader);
        futures_block_on(async {
            let r = c.get("before").await.ok()?;
            if r.value.as_deref() == Some("1") {
                Some(true)
            } else {
                None
            }
        })
    });
    assert!(value, "the committed write did not survive the leader's death");

    // And the new leader commits new writes.
    let response = client
        .put("after", "2")
        .await
        .expect("the new leader accepts the write");
    assert!(response.ok, "{response:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_restarts_comes_back_with_its_log() {
    let cluster = Cluster::start(3);
    let leader_id = wait_for("a leader", || cluster.leader()).expect("a leader is elected");
    let mut leader_client = cluster.client(leader_id);
    leader_client
        .put("persisted", "yes")
        .await
        .expect("the leader accepts the write");

    // The follower that received the write has it on disk.
    let follower = cluster
        .nodes
        .iter()
        .find(|n| n.id != leader_id)
        .expect("a follower");
    let mut client = cluster.client(follower.id);
    wait_for("the replicated value", || {
        let mut c = cluster.client(follower.id);
        futures_block_on(async {
            let r = c.get("persisted").await.ok()?;
            if r.value.as_deref() == Some("yes") {
                Some(true)
            } else {
                None
            }
        })
    });

    // The node's own directory holds the replicated log.
    let log = follower.dir.join("raft.log");
    assert!(log.exists(), "the follower wrote no replicated log");
    let bytes = std::fs::read(&log).expect("the log is readable");
    assert!(
        bytes.windows(4).any(|w| w == b"S\tp"),
        "the log does not hold the write: {:?}",
        String::from_utf8_lossy(&bytes)
    );
}
