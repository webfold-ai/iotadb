//! The independent history checker.
//!
//! The simulator can make a cluster do anything; what it cannot do is *decide* whether the
//! result was safe. That decision belongs here, and it is written from scratch: it reads the
//! raw logs — `(index, term, command)` triples — and re-derives everything it checks. It never
//! calls into the core, never asks a node what it thinks, and never uses the state machine's
//! own `apply`. If the core and the checker agree, two independent implementations agree.
//!
//! The properties it checks are Raft's, stated as properties of the history:
//!
//! 1. **Election safety** — at most one leader per term.
//! 2. **Log matching** — if two logs hold the same `(index, term)`, they are identical up to
//!    that index.
//! 3. **Leader completeness** — a node whose log contradicts a committed entry never becomes a
//!    leader in a later term.
//! 4. **Commit agreement** — no two nodes commit different commands at the same index.
//! 5. **State machine safety** — a node's applied state equals what its own log says, and the
//!    committed prefix is the same everywhere.

use std::collections::{BTreeMap, BTreeSet};

use crate::types::{LogIndex, NodeId, Term};

/// One node's log, as the checker sees it.
#[derive(Clone, Debug, Default)]
pub struct NodeHistory {
    /// The log: index -> (term, command).
    pub log: BTreeMap<LogIndex, (Term, String)>,
    /// The highest committed index.
    pub commit_index: LogIndex,
    /// The highest applied index.
    pub applied_index: LogIndex,
    /// The state machine the node reports, as key -> value.
    pub machine: BTreeMap<String, String>,
    /// The snapshot the node holds, if any: the index it covers and the state it carries.
    pub snapshot: Option<(LogIndex, BTreeMap<String, String>)>,
}

/// The whole history of a run.
#[derive(Clone, Debug, Default)]
pub struct History {
    /// The nodes, by id.
    pub nodes: BTreeMap<NodeId, NodeHistory>,
    /// The leader history: `(term, leader)`.
    pub leaders: Vec<(Term, NodeId)>,
    /// The voters, as of the end of the run. The quorum is computed from this set.
    pub members: Vec<NodeId>,
}

impl History {
    /// The number of voters that make a majority.
    #[must_use]
    pub fn quorum(&self) -> usize {
        self.members.len() / 2 + 1
    }

    /// The committed prefix: the longest prefix a **quorum** of the voters has committed, and on
    /// which every voter that has committed it agrees.
    ///
    /// The checker's own derivation of "what was committed": an index is committed when a
    /// majority of the voters hold it as committed and none of them disagrees about it. A voter
    /// that is behind does not constrain the prefix; a voter that disagrees stops it.
    #[must_use]
    pub fn committed_prefix(&self) -> BTreeMap<LogIndex, (Term, String)> {
        let mut prefix: BTreeMap<LogIndex, (Term, String)> = BTreeMap::new();
        let quorum = self.quorum();
        let mut agreed_upto = 0u64;
        loop {
            let next = agreed_upto + 1;
            let mut agreed: Option<(Term, String)> = None;
            let mut holders = 0usize;
            let mut conflict = false;
            for node in self.nodes.values() {
                if node.commit_index < next {
                    continue;
                }
                let Some(entry) = node.log.get(&next) else {
                    conflict = true;
                    break;
                };
                holders += 1;
                match &agreed {
                    None => agreed = Some(entry.clone()),
                    Some(existing) if existing == entry => {}
                    Some(_) => {
                        conflict = true;
                        break;
                    }
                }
            }
            if conflict || holders < quorum {
                return prefix;
            }
            match agreed {
                Some(entry) => {
                    prefix.insert(next, entry);
                    agreed_upto = next;
                }
                None => return prefix,
            }
        }
    }
}

/// The result of a check.
pub type CheckResult = Result<(), Vec<String>>;

/// Check a history for the safety properties.
pub fn check(history: &History) -> CheckResult {
    let mut problems: Vec<String> = Vec::new();

    // 1. Election safety: one leader per term.
    let mut by_term: BTreeMap<Term, BTreeSet<NodeId>> = BTreeMap::new();
    for (term, leader) in &history.leaders {
        by_term.entry(*term).or_default().insert(*leader);
    }
    for (term, leaders) in &by_term {
        if leaders.len() > 1 {
            problems.push(format!(
                "election safety: term {term} had more than one leader: {leaders:?}"
            ));
        }
    }

    // 2. Log matching: same (index, term) means same log up to that index.
    let ids: Vec<NodeId> = history.nodes.keys().copied().collect();
    for i in 0..ids.len() {
        for j in (i + 1)..ids.len() {
            let a = &history.nodes[&ids[i]];
            let b = &history.nodes[&ids[j]];
            for (index, (term, command)) in &a.log {
                let Some((other_term, other_command)) = b.log.get(index) else {
                    continue;
                };
                if other_term != term {
                    continue; // a divergence, not a violation by itself
                }
                if other_command != command {
                    problems.push(format!(
                        "log matching: nodes {} and {} have the same (index {index}, term {term}) \
                         but different commands",
                        ids[i], ids[j]
                    ));
                }
                // Everything before it must match too.
                for prev in 1..*index {
                    match (a.log.get(&prev), b.log.get(&prev)) {
                        (Some(x), Some(y)) => {
                            if x != y {
                                problems.push(format!(
                                    "log matching: nodes {} and {} diverge at index {prev} \
                                     although they agree at index {index}",
                                    ids[i], ids[j]
                                ));
                                break;
                            }
                        }
                        (None, None) => {}
                        _ => {
                            problems.push(format!(
                                "log matching: nodes {} and {} have different lengths before \
                                 index {index}",
                                ids[i], ids[j]
                            ));
                            break;
                        }
                    }
                }
            }
        }
    }

    let committed = history.committed_prefix();

    // 3. Leader completeness: a node that became a leader after a term must hold every entry
    //    that was committed before that term.
    for (node_id, node) in &history.nodes {
        for (index, (term, _)) in &committed {
            let later_leader = history
                .leaders
                .iter()
                .any(|(leader_term, leader)| *leader == *node_id && leader_term > term);
            if !later_leader {
                continue;
            }
            match node.log.get(index) {
                None => problems.push(format!(
                    "leader completeness: node {node_id} became a leader after term {term} but \
                     its log does not hold the committed entry at index {index}"
                )),
                Some((node_term, _)) if node_term != term => problems.push(format!(
                    "leader completeness: node {node_id} became a leader after term {term} but \
                     its log contradicts the committed entry at index {index}"
                )),
                Some(_) => {}
            }
        }
    }

    // 4. Commit agreement: two nodes must not commit different commands at the same index.
    for i in 0..ids.len() {
        for j in (i + 1)..ids.len() {
            let a = &history.nodes[&ids[i]];
            let b = &history.nodes[&ids[j]];
            let upto = a.commit_index.min(b.commit_index);
            for index in 1..=upto {
                if let (Some(x), Some(y)) = (a.log.get(&index), b.log.get(&index)) {
                    if x != y {
                        problems.push(format!(
                            "commit agreement: nodes {} and {} committed different commands at \
                             index {index}",
                            ids[i], ids[j]
                        ));
                    }
                }
            }
        }
    }

    // 5. State machine safety: a node's applied state equals what its own log says, and the
    //    applied states agree on everything they have both applied.
    for (node_id, node) in &history.nodes {
        let expected = state_of(node);
        if expected != node.machine {
            problems.push(format!(
                "state machine safety: node {node_id} reports a state that its own log does not \
                 imply"
            ));
        }
    }
    for i in 0..ids.len() {
        for j in (i + 1)..ids.len() {
            let a = &history.nodes[&ids[i]];
            let b = &history.nodes[&ids[j]];
            let upto = a.applied_index.min(b.applied_index);
            let expected = state_upto(a, upto);
            let got = state_upto(b, upto);
            if expected != got {
                problems.push(format!(
                    "state machine safety: nodes {} and {} applied different states up to index {upto}",
                    ids[i], ids[j]
                ));
            }
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

/// The state a node has applied: its snapshot (if it has one) and the entries after it, up to
/// the index it has applied.
///
/// Written here, independently of the state machine the nodes use.
fn state_of(node: &NodeHistory) -> BTreeMap<String, String> {
    state_upto(node, node.applied_index)
}

/// The state a node has applied **up to a given index**: its snapshot (if it has one) and the
/// entries after it.
fn state_upto(node: &NodeHistory, upto: LogIndex) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let from = match &node.snapshot {
        Some((index, state)) => {
            map.extend(state.clone());
            index + 1
        }
        None => 1,
    };
    for (index, (_, command)) in &node.log {
        if *index < from || *index > upto {
            continue;
        }
        apply_command(&mut map, command);
    }
    map
}

/// Apply one command to a state map.
fn apply_command(map: &mut BTreeMap<String, String>, command: &str) {
    let line = command.trim_end_matches('\n');
    let mut parts = line.split('\t');
    match parts.next() {
        Some("S") => {
            let key = parts.next().unwrap_or_default().to_string();
            let value = parts.next().unwrap_or_default().to_string();
            map.insert(key, value);
        }
        Some("D") => {
            if let Some(key) = parts.next() {
                map.remove(key);
            }
        }
        _ => {}
    }
}

/// Apply a log prefix into a state map — written here, independently of the state machine the
/// nodes use.
#[cfg(test)]
fn apply_prefix(
    log: &BTreeMap<LogIndex, (Term, String)>,
    upto: LogIndex,
) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (index, (_, command)) in log {
        if *index > upto {
            break;
        }
        apply_command(&mut map, command);
    }
    map
}

/// Parse a snapshot's `.kvlog` data into a state map.
#[must_use]
pub fn parse_snapshot_data(data: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in data.split_inclusive('\n') {
        if line.trim().is_empty() {
            continue;
        }
        apply_command(&mut map, line);
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(entries: &[(u64, u64, &str)], commit: u64, applied: u64) -> NodeHistory {
        let mut log = BTreeMap::new();
        for (index, term, command) in entries {
            log.insert(*index, (*term, command.to_string()));
        }
        let machine = apply_prefix(&log, applied);
        NodeHistory {
            log,
            commit_index: commit,
            applied_index: applied,
            machine,
            snapshot: None,
        }
    }

    #[test]
    fn a_clean_history_passes() {
        let mut h = History {
            members: vec![1, 2],
            ..History::default()
        };
        h.nodes
            .insert(1, node(&[(1, 1, "S\tk\tv\n"), (2, 1, "S\tk2\tv2\n")], 2, 2));
        h.nodes
            .insert(2, node(&[(1, 1, "S\tk\tv\n"), (2, 1, "S\tk2\tv2\n")], 2, 2));
        h.leaders.push((1, 1));
        let problems = check(&h).err();
        assert!(problems.is_none(), "{problems:?}");
    }

    #[test]
    fn two_leaders_in_one_term_is_caught() {
        let mut h = History {
            members: vec![1, 2],
            ..History::default()
        };
        h.leaders.push((1, 1));
        h.leaders.push((1, 2));
        let problems = check(&h).expect_err("two leaders in one term");
        assert!(problems.iter().any(|p| p.contains("election safety")));
    }

    #[test]
    fn a_lagging_node_that_leads_later_is_caught() {
        // Node 3 was behind, and then it became a leader in a later term. It must hold every
        // entry that was committed before that term.
        let mut h = History {
            members: vec![1, 2, 3],
            ..History::default()
        };
        h.nodes.insert(1, node(&[(1, 1, "S\tk\tv\n")], 1, 1));
        h.nodes.insert(2, node(&[(1, 1, "S\tk\tv\n")], 1, 1));
        h.nodes.insert(3, node(&[], 0, 0));
        h.leaders.push((1, 1));
        h.leaders.push((2, 3));
        let problems = check(&h).expect_err("leader completeness");
        assert!(problems.iter().any(|p| p.contains("leader completeness")));
    }

    #[test]
    fn two_nodes_that_committed_different_commands_are_caught() {
        let mut h = History {
            members: vec![1, 2],
            ..History::default()
        };
        h.nodes.insert(1, node(&[(1, 1, "S\tk\tv\n")], 1, 1));
        h.nodes.insert(2, node(&[(1, 2, "S\tk\tother\n")], 1, 1));
        h.leaders.push((1, 1));
        let problems = check(&h).expect_err("commit agreement");
        assert!(problems.iter().any(|p| p.contains("commit agreement")));
    }

    #[test]
    fn a_state_that_does_not_match_the_log_is_caught() {
        let mut h = History {
            members: vec![1],
            ..History::default()
        };
        let mut n = node(&[(1, 1, "S\tk\tv\n")], 1, 1);
        n.machine.insert("k".into(), "wrong".into());
        h.nodes.insert(1, n);
        let problems = check(&h).expect_err("state machine safety");
        assert!(problems.iter().any(|p| p.contains("state machine safety")));
    }

    #[test]
    fn the_committed_prefix_is_the_agreed_one() {
        let mut h = History {
            members: vec![1, 2],
            ..History::default()
        };
        h.nodes
            .insert(1, node(&[(1, 1, "A\n"), (2, 1, "B\n")], 2, 2));
        h.nodes.insert(2, node(&[(1, 1, "A\n")], 1, 1));
        let prefix = h.committed_prefix();
        // Index 1 is committed by both; index 2 only by one, so it is not committed.
        assert_eq!(prefix.len(), 1);
        assert_eq!(prefix.get(&1).map(|(_, c)| c.as_str()), Some("A\n"));
    }
}
