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
}

/// The whole history of a run.
#[derive(Clone, Debug, Default)]
pub struct History {
    /// The nodes, by id.
    pub nodes: BTreeMap<NodeId, NodeHistory>,
    /// The leader history: `(term, leader)`.
    pub leaders: Vec<(Term, NodeId)>,
}

impl History {
    /// The committed prefix shared by every node that has committed it: index -> (term, command).
    ///
    /// The checker's own derivation of "what was committed": the longest prefix on which every
    /// node that has committed that index agrees. A node that is behind simply does not
    /// constrain the prefix.
    #[must_use]
    pub fn committed_prefix(&self) -> BTreeMap<LogIndex, (Term, String)> {
        let mut prefix: BTreeMap<LogIndex, (Term, String)> = BTreeMap::new();
        let mut agreed_upto = 0u64;
        loop {
            let next = agreed_upto + 1;
            let mut agreed: Option<(Term, String)> = None;
            let mut conflict = false;
            for node in self.nodes.values() {
                if node.commit_index < next {
                    continue;
                }
                let Some(entry) = node.log.get(&next) else {
                    conflict = true;
                    break;
                };
                match &agreed {
                    None => agreed = Some(entry.clone()),
                    Some(existing) if existing == entry => {}
                    Some(_) => {
                        conflict = true;
                        break;
                    }
                }
            }
            match (conflict, agreed) {
                (false, Some(entry)) => {
                    prefix.insert(next, entry);
                    agreed_upto = next;
                }
                _ => return prefix,
            }
        }
    }
}

/// The result of a check.
pub type CheckResult = Result<(), Vec<String>>;

/// Check a history for the safety properties.
#[must_use]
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
                        (Some(x), Some(y)) if x != y => {
                            problems.push(format!(
                                "log matching: nodes {} and {} diverge at index {prev} although \
                                 they agree at index {index}",
                                ids[i], ids[j]
                            ));
                            break;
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

    // 3. Leader completeness: a node whose log contradicts a committed entry must never become
    //    a leader in a later term.
    for (node_id, node) in &history.nodes {
        for (index, (term, _)) in &committed {
            let Some((node_term, _)) = node.log.get(index) else {
                continue;
            };
            if node_term == term {
                continue;
            }
            let later_leader = history
                .leaders
                .iter()
                .any(|(leader_term, leader)| *leader == *node_id && leader_term > term);
            if later_leader {
                problems.push(format!(
                    "leader completeness: node {node_id} became a leader after term {term} but its \
                     log contradicts the committed entry at index {index}"
                ));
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
        let expected = apply_prefix(&node.log, node.applied_index);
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
            let expected = apply_prefix(&a.log, upto);
            let got = apply_prefix(&b.log, upto);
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

/// Apply a log prefix into a state map — written here, independently of the state machine the
/// nodes use.
fn apply_prefix(log: &BTreeMap<LogIndex, (Term, String)>, upto: LogIndex) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (index, (_, command)) in log {
        if *index > upto {
            break;
        }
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
        }
    }

    #[test]
    fn a_clean_history_passes() {
        let mut h = History::default();
        h.nodes.insert(
            1,
            node(&[(1, 1, "S\tk\tv\n"), (2, 1, "S\tk2\tv2\n")], 2, 2),
        );
        h.nodes.insert(
            2,
            node(&[(1, 1, "S\tk\tv\n"), (2, 1, "S\tk2\tv2\n")], 2, 2),
        );
        h.leaders.push((1, 1));
        assert!(check(&h).is_ok());
    }

    #[test]
    fn two_leaders_in_one_term_is_caught() {
        let mut h = History::default();
        h.leaders.push((1, 1));
        h.leaders.push((1, 2));
        let problems = check(&h).expect_err("two leaders in one term");
        assert!(problems.iter().any(|p| p.contains("election safety")));
    }

    #[test]
    fn a_node_that_contradicts_a_committed_entry_and_leads_later_is_caught() {
        let mut h = History::default();
        h.nodes.insert(1, node(&[(1, 1, "S\tk\tv\n")], 1, 1));
        h.nodes.insert(2, node(&[(1, 2, "S\tk\tother\n")], 0, 0));
        h.leaders.push((1, 1));
        h.leaders.push((2, 2));
        let problems = check(&h).expect_err("leader completeness");
        assert!(problems.iter().any(|p| p.contains("leader completeness")));
    }

    #[test]
    fn a_state_that_does_not_match_the_log_is_caught() {
        let mut h = History::default();
        let mut n = node(&[(1, 1, "S\tk\tv\n")], 1, 1);
        n.machine.insert("k".into(), "wrong".into());
        h.nodes.insert(1, n);
        let problems = check(&h).expect_err("state machine safety");
        assert!(problems.iter().any(|p| p.contains("state machine safety")));
    }

    #[test]
    fn the_committed_prefix_is_the_agreed_one() {
        let mut h = History::default();
        h.nodes.insert(1, node(&[(1, 1, "A\n"), (2, 1, "B\n")], 2, 2));
        h.nodes.insert(2, node(&[(1, 1, "A\n")], 1, 1));
        let prefix = h.committed_prefix();
        assert_eq!(prefix.len(), 1);
        assert_eq!(prefix.get(&1).map(|(_, c)| c.as_str()), Some("A\n"));
    }
}
