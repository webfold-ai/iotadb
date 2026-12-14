//! The deterministic cluster's gates.
//!
//! Each test drives a real cluster — the production core, the production storage contract —
//! through one of the situations a cluster actually has to survive, and then lets the
//! **independent history checker** decide whether the cluster stayed safe. The checker never
//! asks a node what it thinks; it reads the raw logs.
//!
//! The situations: election, failover, a network partition, a split brain, the loss of the
//! quorum, a node that rejoins and catches up, a membership change, a snapshot, and a restart.

use std::collections::{BTreeMap, BTreeSet};

use iotadb_cluster::checker::{check, History, NodeHistory};
use iotadb_cluster::core::{Config, Role, Storage};
use iotadb_cluster::sim::Sim;
use iotadb_cluster::types::{Command, LogIndex, NodeId, Term};

fn config(id: NodeId, seed: u64) -> Config {
    config_with(id, seed, &[1, 2, 3])
}

/// A configuration for a node of a cluster with the given members.
fn config_with(id: NodeId, seed: u64, members: &[NodeId]) -> Config {
    Config {
        id,
        peers: members.iter().copied().filter(|p| *p != id).collect(),
        election_timeout: (10, 30),
        heartbeat_interval: 3,
        seed,
        max_entries_per_append: 8,
    }
}

fn three(seed: u64) -> Sim {
    Sim::new(vec![
        config_with(1, seed, &[1, 2, 3]),
        config_with(2, seed + 1, &[1, 2, 3]),
        config_with(3, seed + 2, &[1, 2, 3]),
    ])
}

/// Collect the history the checker reads, straight from the nodes' storage.
fn history(sim: &Sim) -> History {
    let mut h = History::default();
    for (id, node) in &sim.nodes {
        let storage = node.raft.storage();
        let mut log = BTreeMap::new();
        let first = storage.first_log_index();
        let last = storage.last_log_index();
        if last >= first {
            for entry in storage.entries_from(first, usize::MAX).expect("entries") {
                log.insert(entry.index, (entry.term, entry.command));
            }
        }
        h.nodes.insert(
            *id,
            NodeHistory {
                log,
                commit_index: node.raft.commit_index(),
                applied_index: node.raft.applied_index(),
                machine: node.raft.machine.state().clone(),
                snapshot: node.raft.storage().snapshot().map(|s| {
                    (
                        s.last_included_index,
                        iotadb_cluster::checker::parse_snapshot_data(&s.data),
                    )
                }),
            },
        );
    }
    h.leaders = sim.leaders.clone();
    // The voters, as of the end of the run: the union of what the nodes report.
    let mut members: BTreeSet<NodeId> = BTreeSet::new();
    for node in sim.nodes.values() {
        for m in node.raft.members() {
            members.insert(m);
        }
    }
    h.members = members.into_iter().collect();
    h
}

/// Assert the cluster is safe, with the checker's own verdict as the message.
fn assert_safe(sim: &Sim, what: &str) {
    if let Err(problems) = check(&history(sim)) {
        panic!("{what}: the cluster was not safe:\n{}", problems.join("\n"));
    }
}

#[test]
fn a_three_node_cluster_elects_one_leader() {
    let mut sim = three(1);
    let elected = sim.elect(200);
    if elected.is_none() {
        for (id, node) in &sim.nodes {
            eprintln!(
                "node {id}: role={:?} term={} members={:?}",
                node.raft.role(),
                node.raft.term(),
                node.raft.members()
            );
        }
    }
    let leader = elected.expect("a leader is elected");
    assert!(sim.nodes[&leader].raft.is_leader());
    // Give the heartbeats time to reach the others.
    sim.advance(20);
    assert_eq!(sim.leader(), Some(leader));
    assert_safe(&sim, "after the election");
}

#[test]
fn a_committed_write_reaches_every_node() {
    let mut sim = three(2);
    let leader = sim.elect(200).expect("a leader");
    sim.advance(10);
    let index = sim
        .propose(Command::Set {
            key: "k".into(),
            value: "v".into(),
        })
        .expect("the leader accepts the write");
    sim.advance(30);
    assert_safe(&sim, "after the write");
    for id in [1, 2, 3] {
        assert_eq!(
            sim.machine(id).get("k"),
            Some("v"),
            "node {id} did not apply the committed write"
        );
    }
    let leader_node = &sim.nodes[&leader];
    assert!(leader_node.raft.commit_index() >= index);
}

#[test]
fn the_leader_fails_over() {
    let mut sim = three(3);
    let leader = sim.elect(200).expect("a leader");
    sim.advance(10);
    sim.propose(Command::Set {
        key: "before".into(),
        value: "1".into(),
    });
    sim.advance(20);
    // The leader stops responding (it is isolated, not removed: its state must survive).
    for other in [1, 2, 3] {
        if other != leader {
            sim.cut(leader, other);
        }
    }
    let new_leader = sim
        .elect_among(
            300,
            &[1, 2, 3]
                .iter()
                .copied()
                .filter(|id| *id != leader)
                .collect::<Vec<_>>(),
        )
        .expect("a new leader is elected");
    assert_ne!(new_leader, leader);
    sim.advance(20);
    sim.propose_on(
        new_leader,
        Command::Set {
            key: "after".into(),
            value: "2".into(),
        },
    );
    sim.advance(30);
    assert_safe(&sim, "after the failover");
    // The new leader's writes are committed by the majority.
    assert_eq!(
        sim.machine(new_leader).get("after"),
        Some("2"),
        "the new leader did not apply its own write"
    );
}

#[test]
fn a_partition_cannot_make_two_committed_histories() {
    let mut sim = three(4);
    let leader = sim.elect(200).expect("a leader");
    sim.advance(10);
    // Two on one side (a quorum of three), one alone on the other (no quorum).
    let follower_a: NodeId = [1, 2, 3]
        .into_iter()
        .find(|id| *id != leader)
        .expect("a follower");
    let follower_b: NodeId = [1, 2, 3]
        .into_iter()
        .find(|id| *id != leader && *id != follower_a)
        .expect("the other follower");
    sim.partition(&[&[leader, follower_a], &[follower_b]]);

    // The minority side cannot commit anything: it has no quorum.
    let minority_before = sim.nodes[&follower_b].raft.commit_index();
    sim.advance(150);
    assert_eq!(
        sim.nodes[&follower_b].raft.commit_index(),
        minority_before,
        "the minority side must not be able to commit"
    );

    // The majority side keeps working.
    sim.propose_on(
        leader,
        Command::Set {
            key: "majority".into(),
            value: "yes".into(),
        },
    );
    sim.advance(50);
    assert_eq!(
        sim.machine(leader).get("majority"),
        Some("yes"),
        "the majority side did not commit its write"
    );
    assert_safe(&sim, "during the partition");

    // Heal: the old leader catches up and agrees.
    sim.heal_all();
    sim.advance(300);
    assert_safe(&sim, "after the partition healed");
    assert_eq!(
        sim.machine(follower_b).get("majority"),
        Some("yes"),
        "the node that was isolated did not catch up"
    );
}

#[test]
fn losing_the_quorum_stops_progress() {
    let mut sim = three(5);
    let leader = sim.elect(200).expect("a leader");
    sim.advance(10);
    // Only the leader is left: no quorum.
    sim.partition(&[&[leader]]);
    let before = sim.nodes[&leader].raft.commit_index();
    sim.propose(Command::Set {
        key: "nope".into(),
        value: "no".into(),
    });
    sim.advance(100);
    assert_eq!(
        sim.nodes[&leader].raft.commit_index(),
        before,
        "a leader without a quorum must not commit"
    );
    assert_safe(&sim, "after the quorum was lost");
}

#[test]
fn a_node_that_rejoins_catches_up() {
    let mut sim = three(6);
    let leader = sim.elect(200).expect("a leader");
    sim.advance(10);
    // A follower is down for a while.
    let follower = [1, 2, 3]
        .into_iter()
        .find(|id| *id != leader)
        .expect("a follower");
    for other in [1, 2, 3] {
        if other != follower {
            sim.cut(follower, other);
        }
    }
    for i in 0..10 {
        sim.propose(Command::Set {
            key: format!("k{i}"),
            value: "v".into(),
        });
        sim.advance(5);
    }
    sim.advance(30);
    // The follower rejoins.
    for other in [1, 2, 3] {
        if other != follower {
            sim.heal(follower, other);
        }
    }
    sim.advance(200);
    assert_safe(&sim, "after the rejoin");
    assert_eq!(
        sim.machine(follower).get("k9"),
        Some("v"),
        "the rejoining node did not catch up"
    );
}

#[test]
fn a_membership_change_takes_effect() {
    let mut sim = Sim::new(vec![config_with(1, 7, &[1, 2]), config_with(2, 8, &[1, 2])]);
    let leader = sim.elect(200).expect("a leader");
    sim.advance(20);
    assert_eq!(sim.nodes[&leader].raft.members().len(), 2);
    // Add node 3.
    sim.propose(Command::Config {
        members: vec![1, 2, 3],
    });
    sim.advance(20);
    assert_eq!(sim.nodes[&leader].raft.members().len(), 3);
    assert_safe(&sim, "after the membership change");
}

#[test]
fn a_snapshot_covers_the_log_and_the_cluster_stays_safe() {
    let mut sim = three(9);
    let leader = sim.elect(200).expect("a leader");
    sim.advance(10);
    for i in 0..10 {
        sim.propose(Command::Set {
            key: format!("k{i}"),
            value: "v".into(),
        });
        sim.advance(5);
    }
    sim.advance(20);
    // The leader snapshots the state machine.
    let upto = sim.nodes[&leader].raft.commit_index();
    sim.nodes
        .get_mut(&leader)
        .expect("leader")
        .raft
        .snapshot(upto)
        .expect("snapshot");
    sim.advance(30);
    assert_safe(&sim, "after the snapshot");
    // The snapshot's data is the machine's state.
    let snapshot = sim.nodes[&leader]
        .raft
        .storage()
        .snapshot()
        .expect("a snapshot");
    assert!(snapshot.last_included_index >= 1);
    assert!(snapshot.data.contains("S\tk0\tv\n"));
}

#[test]
fn the_whole_history_is_safe_over_many_seeds() {
    // The sweep: many seeds, a partition in the middle, writes on both sides, a heal. The
    // checker reads the raw logs afterwards.
    for seed in 0..12u64 {
        let mut sim = three(seed * 10);
        let leader = sim.elect(300).expect("a leader");
        sim.advance(10);
        let other: Vec<NodeId> = [1, 2, 3].into_iter().filter(|id| *id != leader).collect();
        sim.partition(&[&[leader], &other]);
        sim.advance(50);
        sim.propose(Command::Set {
            key: "isolated".into(),
            value: "1".into(),
        });
        sim.advance(50);
        sim.heal_all();
        sim.advance(200);
        sim.propose(Command::Set {
            key: "healed".into(),
            value: "2".into(),
        });
        sim.advance(100);
        assert_safe(&sim, &format!("seed {seed}"));
    }
}

#[test]
fn the_leaders_history_has_one_leader_per_term() {
    // The election-safety property, read straight off the history.
    let mut sim = three(21);
    let _ = sim.elect(200);
    sim.advance(50);
    let mut terms: BTreeMap<Term, BTreeMap<NodeId, u32>> = BTreeMap::new();
    for (term, leader) in &sim.leaders {
        *terms.entry(*term).or_default().entry(*leader).or_default() += 1;
    }
    for (term, leaders) in &terms {
        assert!(
            leaders.len() <= 1,
            "term {term} had more than one leader: {leaders:?}"
        );
    }
}

#[test]
fn a_follower_refuses_to_vote_twice_in_one_term() {
    use iotadb_cluster::core::CoreMessage;
    let _sim = three(31);
    // Take node 3 out of the cluster's sight and make it a candidate by hand.
    let mut raft = iotadb_cluster::core::Raft::new(
        config(3, 99),
        Box::new(iotadb_cluster::mem::MemStorage::new()),
    )
    .expect("core");
    raft.step(CoreMessage::RequestVote {
        term: 5,
        candidate_id: 1,
        last_log_index: 0,
        last_log_term: 0,
    })
    .expect("step");
    // A second candidate in the same term must be refused.
    raft.step(CoreMessage::RequestVote {
        term: 5,
        candidate_id: 2,
        last_log_index: 0,
        last_log_term: 0,
    })
    .expect("step");
    let outbox = raft.take_outbox();
    let grants: Vec<bool> = outbox
        .iter()
        .filter_map(|(_, m)| match m {
            CoreMessage::RequestVoteResponse { vote_granted, .. } => Some(*vote_granted),
            _ => None,
        })
        .collect();
    assert_eq!(grants, vec![true, false], "one vote per term");
}

#[test]
fn the_core_refuses_a_leader_that_is_behind() {
    use iotadb_cluster::core::CoreMessage;
    let mut raft = iotadb_cluster::core::Raft::new(
        config(1, 41),
        Box::new(iotadb_cluster::mem::MemStorage::new()),
    )
    .expect("core");
    // An append whose prev_log_index is beyond the follower's log is refused.
    raft.step(CoreMessage::AppendEntries {
        term: 2,
        leader_id: 2,
        prev_log_index: 5,
        prev_log_term: 2,
        entries: vec![],
        leader_commit: 0,
    })
    .expect("step");
    let outbox = raft.take_outbox();
    match outbox.first() {
        Some((_, CoreMessage::AppendEntriesResponse { success, .. })) => assert!(!success),
        other => panic!("unexpected response: {other:?}"),
    }
}

#[test]
fn a_node_that_restarts_keeps_its_term_and_its_log() {
    use iotadb_cluster::core::Raft;
    use iotadb_cluster::mem::MemStorage;
    let storage = MemStorage::new();
    let mut raft = Raft::new(config(1, 51), Box::new(storage)).expect("core");
    raft.propose(Command::Set {
        key: "k".into(),
        value: "v".into(),
    })
    .expect("propose");
    let term = raft.term();
    let last = raft.storage().last_log_index();
    // A restart: the same storage, a new core.
    let raft2 = Raft::new(config(1, 51), Box::new(raft.storage_snapshot())).expect("core");
    assert_eq!(raft2.term(), term);
    assert_eq!(raft2.storage().last_log_index(), last);
}

#[test]
fn the_roles_are_named() {
    assert_eq!(Role::Follower.as_str(), "follower");
    assert_eq!(Role::Candidate.as_str(), "candidate");
    assert_eq!(Role::Leader.as_str(), "leader");
}

/// A helper so the restart test can hand the storage over.
trait StorageSnapshot {
    fn storage_snapshot(&self) -> iotadb_cluster::mem::MemStorage;
}

impl StorageSnapshot for iotadb_cluster::core::Raft {
    fn storage_snapshot(&self) -> iotadb_cluster::mem::MemStorage {
        // The in-memory storage is cheap to rebuild from its own answers.
        let mut s = iotadb_cluster::mem::MemStorage::new();
        let first = self.storage().first_log_index();
        let last = self.storage().last_log_index();
        if last >= first {
            let entries = self
                .storage()
                .entries_from(first, usize::MAX)
                .expect("entries");
            s.append(&entries).expect("append");
        }
        s
    }
}

/// The index type is part of the public surface; this keeps the import used.
#[test]
fn the_index_type_is_u64() {
    let index: LogIndex = 7;
    assert_eq!(index, 7u64);
}
