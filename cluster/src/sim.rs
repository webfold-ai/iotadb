//! The deterministic cluster simulator: several nodes in one process, with a network that can be
//! cut.
//!
//! The simulator exists so that the cluster's safety properties can be *checked* rather than
//! asserted. A real network makes failures rare, timing-dependent and hard to reproduce; here
//! the schedule is explicit: tick the clock, deliver the messages that the links allow, and
//! record what every node did. The same seed and the same schedule always produce the same
//! history, so a failing history is a failing test, not a story.
//!
//! The simulator drives the **same** [`Raft`] core the real node drives. There is no second
//! implementation of the protocol here.

use std::collections::{BTreeMap, BTreeSet};

use crate::core::{Config, CoreMessage, Raft, Role};
use crate::mem::MemStorage;
use crate::types::NodeId;

/// One node in the simulated cluster.
pub struct SimNode {
    /// The node's id.
    pub id: NodeId,
    /// The node's core.
    pub raft: Raft,
}

/// A cluster of simulated nodes with a network that can be partitioned.
pub struct Sim {
    /// The nodes, by id.
    pub nodes: BTreeMap<NodeId, SimNode>,
    /// The links that are up. A link is unordered: `(a, b)` and `(b, a)` are the same link.
    links: BTreeSet<(NodeId, NodeId)>,
    /// The current tick.
    pub tick: u64,
    /// The leader history: `(term, leader)`, in the order the leaders were elected.
    pub leaders: Vec<(u64, NodeId)>,
}

impl Sim {
    /// A cluster of `configs.len()` nodes, fully connected.
    #[must_use]
    pub fn new(configs: Vec<Config>) -> Sim {
        let mut nodes = BTreeMap::new();
        let mut links = BTreeSet::new();
        let ids: Vec<NodeId> = configs.iter().map(|c| c.id).collect();
        for config in configs {
            let id = config.id;
            let storage = MemStorage::new();
            let raft = Raft::new(config, Box::new(storage)).expect("core");
            nodes.insert(id, SimNode { id, raft });
        }
        for i in 0..ids.len() {
            for j in (i + 1)..ids.len() {
                links.insert((ids[i], ids[j]));
            }
        }
        Sim {
            nodes,
            links,
            tick: 0,
            leaders: Vec::new(),
        }
    }

    /// Is the link between two nodes up?
    #[must_use]
    pub fn link_up(&self, a: NodeId, b: NodeId) -> bool {
        self.links.contains(&(a.min(b), a.max(b)))
    }

    /// Cut a link.
    pub fn cut(&mut self, a: NodeId, b: NodeId) {
        self.links.remove(&(a.min(b), a.max(b)));
    }

    /// Restore a link.
    pub fn heal(&mut self, a: NodeId, b: NodeId) {
        self.links.insert((a.min(b), a.max(b)));
    }

    /// Cut every link that crosses between the groups. Nodes inside a group keep talking.
    pub fn partition(&mut self, groups: &[&[NodeId]]) {
        self.links.clear();
        for group in groups {
            for i in 0..group.len() {
                for j in (i + 1)..group.len() {
                    let (a, b) = (group[i], group[j]);
                    self.links.insert((a.min(b), a.max(b)));
                }
            }
        }
    }

    /// Restore every link.
    pub fn heal_all(&mut self) {
        let ids: Vec<NodeId> = self.nodes.keys().copied().collect();
        for i in 0..ids.len() {
            for j in (i + 1)..ids.len() {
                self.heal(ids[i], ids[j]);
            }
        }
    }

    /// Is a node reachable from the others?
    #[must_use]
    pub fn isolated(&self, id: NodeId) -> bool {
        self.nodes
            .keys()
            .filter(|other| **other != id)
            .all(|other| !self.link_up(id, *other))
    }

    /// Advance the cluster by one tick: every node's clock moves, the messages they produce are
    /// collected, and the ones the network allows are delivered.
    pub fn step(&mut self) {
        self.tick += 1;
        let mut deliveries: Vec<(NodeId, NodeId, CoreMessage)> = Vec::new();
        for node in self.nodes.values_mut() {
            node.raft.tick();
            let previous_role = node.raft.role();
            for (peer, msg) in node.raft.take_outbox() {
                deliveries.push((node.id, peer, msg));
            }
            if node.raft.role() != previous_role && node.raft.role() == Role::Leader {
                self.leaders.push((node.raft.term(), node.id));
            }
        }
        // Deterministic delivery order: by sender, then by recipient.
        deliveries.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        for (from, to, msg) in deliveries {
            if !self.link_up(from, to) {
                continue;
            }
            if let Some(node) = self.nodes.get_mut(&to) {
                node.raft.step(msg).expect("step");
            }
        }
    }

    /// Advance the cluster by `n` ticks.
    pub fn advance(&mut self, n: usize) {
        for _ in 0..n {
            self.step();
        }
    }

    /// Advance until a leader is elected, or `max_ticks` pass. Returns the leader.
    pub fn elect(&mut self, max_ticks: usize) -> Option<NodeId> {
        self.elect_among(max_ticks, &[])
    }

    /// Advance until one of `candidates` is the leader, or `max_ticks` pass.
    ///
    /// An empty candidate list means "any node". The candidate list matters when a node has
    /// been isolated: it still believes it leads, and a search over all the nodes would find it
    /// instead of the new leader on the other side of the partition.
    pub fn elect_among(&mut self, max_ticks: usize, candidates: &[NodeId]) -> Option<NodeId> {
        for _ in 0..max_ticks {
            self.step();
            let leaders: Vec<NodeId> = self
                .nodes
                .values()
                .filter(|n| n.raft.role() == Role::Leader)
                .map(|n| n.id)
                .filter(|id| candidates.is_empty() || candidates.contains(id))
                .collect();
            if leaders.len() == 1 {
                return Some(leaders[0]);
            }
        }
        None
    }

    /// The current leader, if there is exactly one.
    #[must_use]
    pub fn leader(&self) -> Option<NodeId> {
        let leaders: Vec<NodeId> = self
            .nodes
            .values()
            .filter(|n| n.raft.role() == Role::Leader)
            .map(|n| n.id)
            .collect();
        if leaders.len() == 1 {
            Some(leaders[0])
        } else {
            None
        }
    }

    /// Propose a command on the leader.
    pub fn propose(&mut self, command: crate::types::Command) -> Option<u64> {
        let leader = self.leader()?;
        self.propose_on(leader, command)
    }

    /// Propose a command on a particular node — the one that is the leader of its own side of a
    /// partition, when the cluster is split.
    pub fn propose_on(&mut self, id: NodeId, command: crate::types::Command) -> Option<u64> {
        let node = self.nodes.get_mut(&id)?;
        node.raft.propose(command).ok().flatten()
    }

    /// The state machine of a node.
    #[must_use]
    pub fn machine(&self, id: NodeId) -> &crate::types::Machine {
        &self.nodes.get(&id).expect("node").raft.machine
    }
}
