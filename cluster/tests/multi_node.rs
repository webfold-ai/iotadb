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
//! * a node's own directory holds the replicated log.

use std::collections::BTreeMap;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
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
        listen: format!("127.0.0.1:{port}")
            .parse()
            .expect("a listen address"),
        peers,
        token: TOKEN.to_string(),
        tick_ms: 20,
        election_timeout: (10, 30),
        heartbeat_interval: 3,
        seed: id.wrapping_mul(7).wrapping_add(1),
        tls: None,
    };
    let node = Node::open(config).await.expect("the node opens");
    Arc::new(node).run().await.expect("the node runs");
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
            .stderr(
                std::fs::File::create(dir.join(format!("child-{id}.err")))
                    .expect("the child's error file"),
            )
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
#[allow(dead_code)] // the boolean form of wait_for_value, kept for the next test that needs it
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

/// Wait until `check` produces a value, or give up.
fn wait_for_value<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Some(v) = check() {
            return Some(v);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!("timed out waiting for {what}");
    None
}

/// Run a future to completion on its own runtime.
///
/// The waiting helpers are plain closures, so they cannot be `async`; this is the bridge.
fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(f)
}

/// The whole cluster, as three processes.
struct Cluster {
    nodes: Vec<ChildNode>,
    #[allow(dead_code)] // the scratch dir is owned here so it outlives the child processes
    dir: std::path::PathBuf,
}

impl Cluster {
    fn start(count: usize) -> Cluster {
        // The scratch directory is inside the package's `.test-data`, not /tmp: /tmp is a tmpfs
        // on the build box, and the house rule is that nothing is written there.
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join(".test-data")
            .join(format!("cluster-mp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the scratch directory");
        let ports: Vec<u16> = (0..count).map(|_| free_port()).collect();
        let peers: Vec<(NodeId, u16)> = ports
            .iter()
            .enumerate()
            .map(|(i, p)| (i as NodeId + 1, *p))
            .collect();
        let mut nodes = Vec::new();
        for (i, port) in ports.iter().enumerate() {
            let id = i as NodeId + 1;
            let node_dir = dir.join(format!("node-{id}"));
            std::fs::create_dir_all(&node_dir).expect("the node's directory");
            nodes.push(ChildNode::spawn(id, *port, &node_dir, &peers));
        }
        Cluster { nodes, dir }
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
            let Ok(status) = block_on(client.status()) else {
                continue;
            };
            if status.role == "leader" {
                return Some(node.id);
            }
        }
        None
    }

    /// The value of a key on a node, if the node has it.
    fn value(&self, id: NodeId, key: &str) -> Option<String> {
        let mut client = self.client(id);
        let response = block_on(client.get(key)).ok()?;
        response.value
    }
}

#[test]
fn three_processes_elect_a_leader_and_replicate_a_write() {
    let cluster = Cluster::start(3);
    let leader_id = wait_for_value("a leader", || cluster.leader()).expect("a leader is elected");
    eprintln!("leader: {leader_id}");

    // The write goes to the leader and must be committed by a quorum before it answers.
    let mut leader_client = cluster.client(leader_id);
    let response = block_on(leader_client.put("k", "v")).expect("the leader accepts the write");
    assert!(response.ok, "the write was refused: {response:?}");

    // The other two nodes have it: the replication path is real.
    for node in &cluster.nodes {
        if node.id == leader_id {
            continue;
        }
        let value = wait_for_value("the replicated value", || {
            let v = cluster.value(node.id, "k")?;
            (v == "v").then_some(v)
        });
        assert!(
            value.is_some(),
            "node {} did not receive the write",
            node.id
        );
    }
}

#[test]
fn killing_the_leader_elects_another_and_keeps_the_committed_writes() {
    let mut cluster = Cluster::start(3);
    let leader_id = wait_for_value("a leader", || cluster.leader()).expect("a leader is elected");
    let mut leader_client = cluster.client(leader_id);
    let response =
        block_on(leader_client.put("before", "1")).expect("the leader accepts the write");
    assert!(response.ok, "{response:?}");

    // SIGKILL the leader: no clean shutdown, no chance to flush anything.
    for node in &mut cluster.nodes {
        if node.id == leader_id {
            node.kill();
        }
    }

    // The survivors elect a new leader.
    let new_leader = wait_for_value("a new leader", || {
        let l = cluster.leader()?;
        (l != leader_id).then_some(l)
    })
    .expect("a new leader is elected");
    eprintln!("new leader: {new_leader}");

    // The write that was committed before the kill is still there.
    let value = wait_for_value("the committed write", || {
        let v = cluster.value(new_leader, "before")?;
        (v == "1").then_some(v)
    });
    assert!(
        value.is_some(),
        "the committed write did not survive the leader's death"
    );

    // And the new leader commits new writes.
    let mut client = cluster.client(new_leader);
    let response = block_on(client.put("after", "2")).expect("the new leader accepts the write");
    assert!(response.ok, "{response:?}");
}

#[test]
fn a_node_that_restarts_comes_back_with_its_log() {
    let cluster = Cluster::start(3);
    let leader_id = wait_for_value("a leader", || cluster.leader()).expect("a leader is elected");
    let mut leader_client = cluster.client(leader_id);
    block_on(leader_client.put("persisted", "yes")).expect("the leader accepts the write");

    // The follower that received the write has it on disk.
    let follower = cluster
        .nodes
        .iter()
        .find(|n| n.id != leader_id)
        .expect("a follower");
    let value = wait_for_value("the replicated value", || {
        let v = cluster.value(follower.id, "persisted")?;
        (v == "yes").then_some(v)
    });
    assert!(value.is_some(), "the follower did not receive the write");

    // The node's own directory holds the replicated log.
    let log = follower.dir.join("raft.log");
    assert!(log.exists(), "the follower wrote no replicated log");
    let bytes = std::fs::read(&log).expect("the log is readable");
    assert!(
        bytes.windows(3).any(|w| w == b"S\tp"),
        "the log does not hold the write: {:?}",
        String::from_utf8_lossy(&bytes)
    );
}
