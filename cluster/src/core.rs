//! The deterministic Raft core.
//!
//! This is the part of the cluster that decides *what happens*, with no I/O of its own: it
//! consumes messages and ticks, and it produces messages to send. Everything that touches the
//! disk or a socket lives one layer up (see [`crate::storage`] and [`crate::node`]).
//!
//! # Why it is written this way
//!
//! A cluster is only trustworthy if its safety properties can be *checked*, not asserted. So the
//! core is synchronous and deterministic: given the same messages, the same ticks and the same
//! seed, it produces the same decisions on every machine. That makes it possible to drive three
//! nodes inside one process, cut the network between them at an exact point, and let an
//! **independent history checker** decide whether anything unsafe happened.
//!
//! # The properties this core is built to hold
//!
//! * **Election safety** — at most one leader per term.
//! * **Leader append-only** — a leader never overwrites or deletes its own entries.
//! * **Log matching** — if two logs contain an entry with the same index and term, the logs are
//!   identical up to that index.
//! * **Leader completeness** — an entry present in one node's log is present in the log of every
//!   leader that was elected later.
//! * **State machine safety** — a committed command is never applied differently on two nodes.
//!
//! The commit rule is the one that makes the last two hold: a leader commits an entry only when
//! a **majority** of the current voters have it *and* it is from the leader's own term. An entry
//! from an earlier term is committed only indirectly, by the current term's entries that follow
//! it.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use crate::types::{Command, Entry, LogIndex, Machine, NodeId, Snapshot, Term};

/// The role a node currently plays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// It follows a leader.
    Follower,
    /// It is asking for votes.
    Candidate,
    /// It leads.
    Leader,
}

impl Role {
    /// The role's name, for traces and the status line.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Follower => "follower",
            Role::Candidate => "candidate",
            Role::Leader => "leader",
        }
    }
}

/// A message between two nodes.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CoreMessage {
    /// A candidate asks for a vote.
    RequestVote {
        /// The candidate's term.
        term: Term,
        /// The candidate's id.
        candidate_id: NodeId,
        /// The candidate's last log index.
        last_log_index: LogIndex,
        /// The candidate's last log term.
        last_log_term: Term,
    },
    /// The answer to a vote request.
    RequestVoteResponse {
        /// The responder's term.
        term: Term,
        /// Whether the vote was granted.
        vote_granted: bool,
        /// The responder's id.
        from: NodeId,
    },
    /// A leader sends entries (or a heartbeat, with no entries).
    AppendEntries {
        /// The leader's term.
        term: Term,
        /// The leader's id.
        leader_id: NodeId,
        /// The index the entries follow.
        prev_log_index: LogIndex,
        /// The term of `prev_log_index`.
        prev_log_term: Term,
        /// The entries to append.
        entries: Vec<Entry>,
        /// The leader's commit index.
        leader_commit: LogIndex,
    },
    /// The answer to an append.
    AppendEntriesResponse {
        /// The responder's term.
        term: Term,
        /// Whether the entries were accepted.
        success: bool,
        /// The highest index the responder now has.
        match_index: LogIndex,
        /// The responder's id.
        from: NodeId,
        /// On a rejection, the index the leader should retry from.
        conflict_index: LogIndex,
    },
    /// A leader sends a snapshot to a follower that is too far behind.
    InstallSnapshot {
        /// The leader's term.
        term: Term,
        /// The leader's id.
        leader_id: NodeId,
        /// The snapshot.
        snapshot: Snapshot,
    },
    /// The answer to a snapshot installation.
    InstallSnapshotResponse {
        /// The responder's term.
        term: Term,
        /// The last index the snapshot covers.
        last_included_index: LogIndex,
        /// The responder's id.
        from: NodeId,
    },
}

/// The durable side of a node: the log, the snapshot and the persistent term/vote.
///
/// The bound is `Send` because a node's storage is shared with the async tasks that drive it.
pub trait Storage: Send {
    /// The index of the last entry in the log.
    fn last_log_index(&self) -> LogIndex;
    /// The term of the last entry in the log.
    fn last_log_term(&self) -> Term;
    /// The index of the first entry still in the log. After a snapshot this is
    /// `snapshot.last_included_index + 1`.
    fn first_log_index(&self) -> LogIndex;
    /// The term of the entry at `index`, if the log still has it.
    fn term_at(&self, index: LogIndex) -> Option<Term>;
    /// Up to `max` entries starting at `from`.
    fn entries_from(&self, from: LogIndex, max: usize) -> io::Result<Vec<Entry>>;
    /// Append entries to the log.
    fn append(&mut self, entries: &[Entry]) -> io::Result<()>;
    /// Drop every entry from `index` onwards (a divergent suffix).
    fn truncate_from(&mut self, index: LogIndex) -> io::Result<()>;
    /// The current snapshot, if there is one.
    fn snapshot(&self) -> Option<Snapshot>;
    /// Snapshot the state machine up to `upto` and drop the log entries it covers. `data` is the
    /// state machine's contents, as `.kvlog` lines.
    fn take_snapshot(&mut self, upto: LogIndex, data: String) -> io::Result<Snapshot>;
    /// Install a snapshot: the state machine becomes the snapshot's, and the log is reset.
    fn restore(&mut self, snapshot: &Snapshot) -> io::Result<()>;
    /// Persist the term and the vote.
    fn save_state(&mut self, term: Term, voted_for: Option<NodeId>) -> io::Result<()>;
}

/// The core's configuration.
#[derive(Clone, Debug)]
pub struct Config {
    /// This node's id.
    pub id: NodeId,
    /// The other nodes' ids (the initial voters are `id` plus these).
    pub peers: Vec<NodeId>,
    /// The election timeout range, in ticks.
    pub election_timeout: (u64, u64),
    /// The heartbeat interval, in ticks.
    pub heartbeat_interval: u64,
    /// The seed for the election-timeout jitter.
    pub seed: u64,
    /// How many entries a leader sends in one append.
    pub max_entries_per_append: usize,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            id: 1,
            peers: Vec::new(),
            election_timeout: (10, 20),
            heartbeat_interval: 3,
            seed: 0,
            max_entries_per_append: 64,
        }
    }
}

/// The deterministic Raft core.
pub struct Raft {
    /// This node's id.
    pub id: NodeId,
    role: Role,
    term: Term,
    voted_for: Option<NodeId>,
    commit_index: LogIndex,
    last_applied: LogIndex,
    members: BTreeSet<NodeId>,
    votes: BTreeSet<NodeId>,
    leader_id: Option<NodeId>,
    next_index: BTreeMap<NodeId, LogIndex>,
    match_index: BTreeMap<NodeId, LogIndex>,
    election_elapsed: u64,
    heartbeat_elapsed: u64,
    round: u64,
    config: Config,
    outbox: Vec<(NodeId, CoreMessage)>,
    /// The replicated state machine.
    pub machine: Machine,
    storage: Box<dyn Storage>,
}

impl Raft {
    /// Build a core over a storage.
    ///
    /// The membership is taken from the storage's log (the last configuration command that was
    /// appended), so a restart rejoins with the membership it had.
    pub fn new(config: Config, storage: Box<dyn Storage>) -> io::Result<Raft> {
        let mut members: BTreeSet<NodeId> = BTreeSet::new();
        members.insert(config.id);
        for p in &config.peers {
            members.insert(*p);
        }
        // Recover the membership from the log: the last appended configuration wins.
        let first = storage.first_log_index();
        let last = storage.last_log_index();
        if last >= first {
            let entries = storage.entries_from(first, usize::MAX)?;
            for entry in entries {
                if let Some(Command::Config { members: m }) = entry.parsed() {
                    members = m.into_iter().collect();
                }
            }
        }
        let term = storage.term_at(last).unwrap_or(0);
        let mut raft = Raft {
            id: config.id,
            role: Role::Follower,
            term,
            voted_for: None,
            commit_index: 0,
            last_applied: 0,
            members,
            votes: BTreeSet::new(),
            leader_id: None,
            next_index: BTreeMap::new(),
            match_index: BTreeMap::new(),
            election_elapsed: 0,
            heartbeat_elapsed: 0,
            round: 0,
            config,
            outbox: Vec::new(),
            machine: Machine::new(),
            storage,
        };
        // The state machine starts from the snapshot the storage holds.
        if let Some(snapshot) = raft.storage.snapshot() {
            if !raft.machine.restore(&snapshot.data) {
                return Err(io::Error::other("the stored snapshot is not well formed"));
            }
            raft.last_applied = snapshot.last_included_index;
            raft.commit_index = raft.commit_index.max(snapshot.last_included_index);
        }
        Ok(raft)
    }

    /// The current role.
    #[must_use]
    pub fn role(&self) -> Role {
        self.role
    }

    /// The current term.
    #[must_use]
    pub fn term(&self) -> Term {
        self.term
    }

    /// The leader this node believes in, if any.
    #[must_use]
    pub fn leader_id(&self) -> Option<NodeId> {
        self.leader_id
    }

    /// The commit index.
    #[must_use]
    pub fn commit_index(&self) -> LogIndex {
        self.commit_index
    }

    /// The current voters.
    #[must_use]
    pub fn members(&self) -> Vec<NodeId> {
        self.members.iter().copied().collect()
    }

    /// The number of voters that make a majority.
    #[must_use]
    pub fn quorum(&self) -> usize {
        self.members.len() / 2 + 1
    }

    /// Is this node the leader?
    #[must_use]
    pub fn is_leader(&self) -> bool {
        self.role == Role::Leader
    }

    /// Take the messages the core wants sent.
    pub fn take_outbox(&mut self) -> Vec<(NodeId, CoreMessage)> {
        std::mem::take(&mut self.outbox)
    }

    /// How many messages are waiting to be sent.
    #[must_use]
    pub fn outbox_len(&self) -> usize {
        self.outbox.len()
    }

    /// Propose a command. Only a leader accepts one.
    ///
    /// Returns the index the command was given, or `None` when this node is not the leader.
    pub fn propose(&mut self, command: Command) -> io::Result<Option<LogIndex>> {
        if self.role != Role::Leader {
            return Ok(None);
        }
        let index = self.storage.last_log_index() + 1;
        let entry = Entry {
            index,
            term: self.term,
            command: command.encode(),
        };
        self.storage.append(std::slice::from_ref(&entry))?;
        // A configuration change takes effect as soon as it is appended (Raft §6, single-server
        // change). The quorum for the *entry itself* is still the one that was in force when it
        // was appended, because the leader has not yet heard from the new configuration.
        self.maybe_switch_membership(&entry);
        self.replicate_to_all();
        self.maybe_advance_commit();
        Ok(Some(index))
    }

    /// Advance the logical clock by one tick.
    pub fn tick(&mut self) {
        self.election_elapsed += 1;
        self.heartbeat_elapsed += 1;
        match self.role {
            Role::Leader => {
                if self.heartbeat_elapsed >= self.config.heartbeat_interval {
                    self.heartbeat_elapsed = 0;
                    self.replicate_to_all();
                }
            }
            Role::Follower | Role::Candidate => {
                if self.election_elapsed >= self.election_timeout() {
                    self.start_election();
                }
            }
        }
    }

    /// The current election timeout, in ticks.
    ///
    /// It is randomised per round, deterministically: the same node, term and round always get
    /// the same timeout, so a test can replay a schedule exactly and two nodes rarely collide.
    ///
    /// The mix **separates** the nodes: the seed and the id are mixed independently, because a
    /// plain XOR of the two cancels when they are equal — and a test's seeds are often the
    /// node's own id. With the XOR, every node then picked the same timeout, every node
    /// campaigned in the same tick, and no election ever completed.
    #[must_use]
    pub fn election_timeout(&self) -> u64 {
        let (lo, hi) = self.config.election_timeout;
        if hi <= lo {
            return lo;
        }
        let span = hi - lo;
        let mixed = splitmix64(
            self.config
                .seed
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add(self.id.wrapping_mul(0xBF58_476D_1CE4_E5B9))
                ^ self.term.wrapping_mul(0x94D0_49BB_1331_11EB)
                ^ self.round,
        );
        lo + (mixed % span)
    }

    /// Handle an incoming message.
    pub fn step(&mut self, msg: CoreMessage) -> io::Result<()> {
        match msg {
            CoreMessage::RequestVote {
                term,
                candidate_id,
                last_log_index,
                last_log_term,
            } => self.handle_request_vote(term, candidate_id, last_log_index, last_log_term),
            CoreMessage::RequestVoteResponse {
                term,
                vote_granted,
                from,
            } => self.handle_vote_response(term, vote_granted, from),
            CoreMessage::AppendEntries {
                term,
                leader_id,
                prev_log_index,
                prev_log_term,
                entries,
                leader_commit,
            } => self.handle_append_entries(
                term,
                leader_id,
                prev_log_index,
                prev_log_term,
                entries,
                leader_commit,
            ),
            CoreMessage::AppendEntriesResponse {
                term,
                success,
                match_index,
                from,
                conflict_index,
            } => self.handle_append_response(term, success, match_index, from, conflict_index),
            CoreMessage::InstallSnapshot {
                term,
                leader_id,
                snapshot,
            } => self.handle_install_snapshot(term, leader_id, snapshot),
            CoreMessage::InstallSnapshotResponse {
                term,
                last_included_index,
                from,
            } => self.handle_snapshot_response(term, last_included_index, from),
        }
    }

    /// The entries this node has applied but that the caller may want to observe.
    #[must_use]
    pub fn applied_index(&self) -> LogIndex {
        self.last_applied
    }

    /// The storage, so a checker can read the log without going through the core.
    #[must_use]
    pub fn storage(&self) -> &dyn Storage {
        self.storage.as_ref()
    }

    /// Take a snapshot of the state machine, dropping the log entries it covers.
    pub fn snapshot(&mut self, upto: LogIndex) -> io::Result<Snapshot> {
        let snapshot = self
            .storage
            .take_snapshot(upto, self.machine.snapshot_data())?;
        if !self.machine.restore(&snapshot.data) {
            return Err(io::Error::other("the snapshot is not well formed"));
        }
        Ok(snapshot)
    }

    // ── internals ─────────────────────────────────────────────────────────

    fn handle_request_vote(
        &mut self,
        term: Term,
        candidate_id: NodeId,
        last_log_index: LogIndex,
        last_log_term: Term,
    ) -> io::Result<()> {
        if term > self.term {
            self.become_follower(term);
        }
        let can_vote = self.voted_for.is_none() || self.voted_for == Some(candidate_id);
        let up_to_date = last_log_term > self.storage.last_log_term()
            || (last_log_term == self.storage.last_log_term()
                && last_log_index >= self.storage.last_log_index());
        let grant = term == self.term && can_vote && up_to_date;
        if grant {
            self.voted_for = Some(candidate_id);
            self.storage.save_state(self.term, self.voted_for)?;
            // A vote is a promise not to campaign: restart the timer.
            self.election_elapsed = 0;
        }
        self.outbox.push((
            candidate_id,
            CoreMessage::RequestVoteResponse {
                term: self.term,
                vote_granted: grant,
                from: self.id,
            },
        ));
        Ok(())
    }

    fn handle_vote_response(
        &mut self,
        term: Term,
        vote_granted: bool,
        from: NodeId,
    ) -> io::Result<()> {
        if term > self.term {
            self.become_follower(term);
            return Ok(());
        }
        if self.role != Role::Candidate || term != self.term || !vote_granted {
            return Ok(());
        }
        self.votes.insert(from);
        if self.votes.len() >= self.quorum() {
            self.become_leader();
        }
        Ok(())
    }

    fn handle_append_entries(
        &mut self,
        term: Term,
        leader_id: NodeId,
        prev_log_index: LogIndex,
        prev_log_term: Term,
        entries: Vec<Entry>,
        leader_commit: LogIndex,
    ) -> io::Result<()> {
        if term < self.term {
            self.outbox.push((
                leader_id,
                CoreMessage::AppendEntriesResponse {
                    term: self.term,
                    success: false,
                    match_index: 0,
                    from: self.id,
                    conflict_index: self.storage.last_log_index() + 1,
                },
            ));
            return Ok(());
        }
        if term > self.term {
            self.become_follower(term);
        }
        self.role = Role::Follower;
        self.leader_id = Some(leader_id);
        self.election_elapsed = 0;
        self.heartbeat_elapsed = 0;

        // The consistency check.
        let first = self.storage.first_log_index();
        if prev_log_index > self.storage.last_log_index() {
            self.outbox.push((
                leader_id,
                CoreMessage::AppendEntriesResponse {
                    term: self.term,
                    success: false,
                    match_index: 0,
                    from: self.id,
                    conflict_index: self.storage.last_log_index() + 1,
                },
            ));
            return Ok(());
        }
        if prev_log_index >= first {
            match self.storage.term_at(prev_log_index) {
                Some(t) if t == prev_log_term => {}
                Some(t) => {
                    // Conflict: report the first index of the conflicting term, so the leader can
                    // skip the whole term in one round trip.
                    let mut conflict = prev_log_index;
                    while conflict > first {
                        match self.storage.term_at(conflict - 1) {
                            Some(prev) if prev == t => conflict -= 1,
                            _ => break,
                        }
                    }
                    self.outbox.push((
                        leader_id,
                        CoreMessage::AppendEntriesResponse {
                            term: self.term,
                            success: false,
                            match_index: 0,
                            from: self.id,
                            conflict_index: conflict,
                        },
                    ));
                    return Ok(());
                }
                None => {
                    self.outbox.push((
                        leader_id,
                        CoreMessage::AppendEntriesResponse {
                            term: self.term,
                            success: false,
                            match_index: 0,
                            from: self.id,
                            conflict_index: first,
                        },
                    ));
                    return Ok(());
                }
            }
        } else if prev_log_index + 1 < first {
            // The follower is so far behind that the entries the leader wants to send are gone
            // from its log: it needs a snapshot.
            self.outbox.push((
                leader_id,
                CoreMessage::AppendEntriesResponse {
                    term: self.term,
                    success: false,
                    match_index: 0,
                    from: self.id,
                    conflict_index: first,
                },
            ));
            return Ok(());
        }

        // Append, dropping any conflicting suffix.
        if !entries.is_empty() {
            let last_new = entries.last().expect("not empty").index;
            let mut to_append = Vec::new();
            for entry in &entries {
                match self.storage.term_at(entry.index) {
                    Some(t) if t == entry.term => continue, // already have it
                    Some(_) => {
                        // Divergent: drop everything from here and append the rest.
                        self.storage.truncate_from(entry.index)?;
                        to_append
                            .extend(entries.iter().filter(|e| e.index >= entry.index).cloned());
                        break;
                    }
                    None => {
                        to_append.push(entry.clone());
                    }
                }
            }
            if !to_append.is_empty() {
                self.storage.append(&to_append)?;
                for entry in &to_append {
                    self.maybe_switch_membership(entry);
                }
            }
            let _ = last_new;
        }

        // Advance the commit index.
        if leader_commit > self.commit_index {
            let new_commit = leader_commit.min(self.storage.last_log_index());
            self.commit_index = new_commit;
            self.apply_committed();
        }

        self.outbox.push((
            leader_id,
            CoreMessage::AppendEntriesResponse {
                term: self.term,
                success: true,
                match_index: self.storage.last_log_index(),
                from: self.id,
                conflict_index: 0,
            },
        ));
        Ok(())
    }

    fn handle_append_response(
        &mut self,
        term: Term,
        success: bool,
        match_index: LogIndex,
        from: NodeId,
        conflict_index: LogIndex,
    ) -> io::Result<()> {
        if term > self.term {
            self.become_follower(term);
            return Ok(());
        }
        if self.role != Role::Leader || term != self.term {
            return Ok(());
        }
        if success {
            self.match_index.insert(from, match_index);
            self.next_index.insert(from, match_index + 1);
            self.maybe_advance_commit();
            // The follower may still be behind: send it more.
            let next = self.next_index.get(&from).copied().unwrap_or(1);
            if next <= self.storage.last_log_index() {
                self.send_append_to(from);
            }
        } else {
            // Back up to the index the follower suggests.
            let mut next = self.next_index.get(&from).copied().unwrap_or(1);
            if conflict_index > 0 {
                next = conflict_index;
            } else if next > 1 {
                next -= 1;
            }
            self.next_index.insert(from, next.max(1));
            self.match_index.insert(from, next.saturating_sub(1));
            self.send_append_to(from);
        }
        Ok(())
    }

    fn handle_install_snapshot(
        &mut self,
        term: Term,
        leader_id: NodeId,
        snapshot: Snapshot,
    ) -> io::Result<()> {
        if term < self.term {
            self.outbox.push((
                leader_id,
                CoreMessage::InstallSnapshotResponse {
                    term: self.term,
                    last_included_index: 0,
                    from: self.id,
                },
            ));
            return Ok(());
        }
        if term > self.term {
            self.become_follower(term);
        }
        self.role = Role::Follower;
        self.leader_id = Some(leader_id);
        self.election_elapsed = 0;
        self.storage.restore(&snapshot)?;
        if !self.machine.restore(&snapshot.data) {
            return Err(io::Error::other("the received snapshot is not well formed"));
        }
        self.last_applied = snapshot.last_included_index;
        self.commit_index = self.commit_index.max(snapshot.last_included_index);
        self.outbox.push((
            leader_id,
            CoreMessage::InstallSnapshotResponse {
                term: self.term,
                last_included_index: snapshot.last_included_index,
                from: self.id,
            },
        ));
        Ok(())
    }

    fn handle_snapshot_response(
        &mut self,
        term: Term,
        last_included_index: LogIndex,
        from: NodeId,
    ) -> io::Result<()> {
        if term > self.term {
            self.become_follower(term);
            return Ok(());
        }
        if self.role != Role::Leader {
            return Ok(());
        }
        self.match_index.insert(from, last_included_index);
        self.next_index.insert(from, last_included_index + 1);
        self.maybe_advance_commit();
        Ok(())
    }

    fn become_follower(&mut self, term: Term) {
        if term > self.term {
            self.term = term;
            self.voted_for = None;
            let _ = self.storage.save_state(self.term, self.voted_for);
        }
        self.role = Role::Follower;
        self.leader_id = None;
        self.votes.clear();
        self.election_elapsed = 0;
        self.heartbeat_elapsed = 0;
    }

    fn become_leader(&mut self) {
        self.role = Role::Leader;
        self.leader_id = Some(self.id);
        self.heartbeat_elapsed = 0;
        self.next_index.clear();
        self.match_index.clear();
        for peer in self.members.iter().copied().filter(|m| *m != self.id) {
            self.next_index
                .insert(peer, self.storage.last_log_index() + 1);
            self.match_index.insert(peer, 0);
        }
        // A new leader commits a no-op, so the entries it inherited are committed in its term.
        let index = self.storage.last_log_index() + 1;
        let entry = Entry {
            index,
            term: self.term,
            command: Command::Noop.encode(),
        };
        if self.storage.append(std::slice::from_ref(&entry)).is_ok() {
            self.replicate_to_all();
            self.maybe_advance_commit();
        }
    }

    fn start_election(&mut self) {
        self.term += 1;
        self.role = Role::Candidate;
        self.voted_for = Some(self.id);
        self.votes.clear();
        self.votes.insert(self.id);
        self.round += 1;
        self.election_elapsed = 0;
        self.heartbeat_elapsed = 0;
        let _ = self.storage.save_state(self.term, self.voted_for);
        let last_index = self.storage.last_log_index();
        let last_term = self.storage.last_log_term();
        for peer in self.members.iter().copied().filter(|m| *m != self.id) {
            self.outbox.push((
                peer,
                CoreMessage::RequestVote {
                    term: self.term,
                    candidate_id: self.id,
                    last_log_index: last_index,
                    last_log_term: last_term,
                },
            ));
        }
    }

    fn replicate_to_all(&mut self) {
        let peers: Vec<NodeId> = self
            .members
            .iter()
            .copied()
            .filter(|m| *m != self.id)
            .collect();
        for peer in peers {
            self.send_append_to(peer);
        }
    }

    fn send_append_to(&mut self, peer: NodeId) {
        let next = self.next_index.get(&peer).copied().unwrap_or(1);
        let last = self.storage.last_log_index();
        if next > last {
            // Nothing new to send; a heartbeat keeps the connection and the timer alive.
            let prev_log_index = last;
            let prev_log_term = self.storage.last_log_term();
            self.outbox.push((
                peer,
                CoreMessage::AppendEntries {
                    term: self.term,
                    leader_id: self.id,
                    prev_log_index,
                    prev_log_term,
                    entries: Vec::new(),
                    leader_commit: self.commit_index,
                },
            ));
            return;
        }
        let entries = match self
            .storage
            .entries_from(next, self.config.max_entries_per_append)
        {
            Ok(e) => e,
            Err(_) => return,
        };
        let prev_log_index = next.saturating_sub(1);
        let prev_log_term = if prev_log_index == 0 {
            0
        } else {
            self.storage.term_at(prev_log_index).unwrap_or(0)
        };
        self.outbox.push((
            peer,
            CoreMessage::AppendEntries {
                term: self.term,
                leader_id: self.id,
                prev_log_index,
                prev_log_term,
                entries,
                leader_commit: self.commit_index,
            },
        ));
    }

    /// Advance the commit index if a majority has the entry, and apply what became committed.
    fn maybe_advance_commit(&mut self) {
        if self.role != Role::Leader {
            return;
        }
        let mut matches: Vec<LogIndex> = Vec::with_capacity(self.members.len());
        for member in self.members.iter().copied() {
            let m = if member == self.id {
                self.storage.last_log_index()
            } else {
                self.match_index.get(&member).copied().unwrap_or(0)
            };
            matches.push(m);
        }
        matches.sort_unstable();
        matches.reverse();
        let quorum = self.quorum();
        if matches.len() < quorum {
            return;
        }
        let candidate = matches[quorum - 1];
        if candidate <= self.commit_index {
            return;
        }
        // Only an entry from the leader's own term may be committed directly; an earlier term's
        // entry is committed by the current term's entries that follow it.
        if self.storage.term_at(candidate) != Some(self.term) {
            return;
        }
        self.commit_index = candidate;
        self.apply_committed();
    }

    fn apply_committed(&mut self) {
        while self.last_applied < self.commit_index {
            self.last_applied += 1;
            let index = self.last_applied;
            let entry = match self.storage.entries_from(index, 1) {
                Ok(mut e) if !e.is_empty() => e.remove(0),
                _ => break,
            };
            if let Some(cmd) = entry.parsed() {
                self.machine.apply(&cmd);
            }
        }
    }

    /// A configuration command takes effect when it is appended.
    fn maybe_switch_membership(&mut self, entry: &Entry) {
        if let Some(Command::Config { members }) = entry.parsed() {
            if entry.term == self.term || self.role != Role::Leader {
                let new: BTreeSet<NodeId> = members.into_iter().collect();
                if new != self.members {
                    self.members = new;
                    self.next_index.clear();
                    self.match_index.clear();
                    for peer in self.members.iter().copied().filter(|m| *m != self.id) {
                        self.next_index
                            .insert(peer, self.storage.last_log_index() + 1);
                        self.match_index.insert(peer, 0);
                    }
                }
            }
        }
    }
}

/// splitmix64 — the mixing function for the election-timeout jitter. It is a pure function of
/// its inputs, so the timeout a node picks is reproducible from the node's id, term and round.
fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}
