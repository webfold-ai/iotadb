//! The types the cluster speaks: entries, commands, snapshots and membership.
//!
//! # The command encoding
//!
//! A command is one line of the house `.kvlog` text format — `S\t{key}\t{value}\n`,
//! `D\t{key}\n` — so the replicated log is a `.kvlog` file and the house reader can read it.
//! The consequence is the same one the format itself imposes: a key or a value may not contain a
//! tab or a newline. The client API refuses such a value rather than inventing an encoding the
//! store does not have.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A node's identity inside one cluster.
pub type NodeId = u64;

/// A Raft term. Terms increase monotonically and never repeat.
pub type Term = u64;

/// An index into the replicated log.
pub type LogIndex = u64;

/// A socket address a peer can be reached at.
pub type PeerAddr = String;

/// One command in the replicated log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Command {
    /// Set `key` to `value`.
    Set {
        /// The key.
        key: String,
        /// The value.
        value: String,
    },
    /// Delete `key`.
    Delete {
        /// The key.
        key: String,
    },
    /// A no-op entry: a new leader commits one, so it learns the commit index of the entries it
    /// inherited.
    Noop,
    /// Replace the voting membership. This is a **single-server** change: it takes effect when
    /// the entry is appended (Raft §6), not through joint consensus. The consequence is stated
    /// in `docs/CLUSTER.md`: a membership change may briefly require the old and the new
    /// configurations to agree, and an operator who needs joint consensus must not use this
    /// path.
    Config {
        /// The new voters.
        members: Vec<NodeId>,
    },
}

impl Command {
    /// The `.kvlog` line for this command.
    #[must_use]
    pub fn encode(&self) -> String {
        match self {
            Command::Set { key, value } => format!("S\t{key}\t{value}\n"),
            Command::Delete { key } => format!("D\t{key}\n"),
            Command::Noop => "N\t\n".to_string(),
            Command::Config { members } => {
                let ids: Vec<String> = members.iter().map(u64::to_string).collect();
                format!("C\t{}\n", ids.join(","))
            }
        }
    }

    /// Parse a `.kvlog` line.
    #[must_use]
    pub fn decode(line: &str) -> Option<Command> {
        let line = line.strip_suffix('\n')?;
        let mut parts = line.split('\t');
        match parts.next()? {
            "S" => {
                let key = parts.next()?;
                let value = parts.next()?;
                if parts.next().is_some() {
                    return None;
                }
                Some(Command::Set {
                    key: key.to_string(),
                    value: value.to_string(),
                })
            }
            "D" => {
                let key = parts.next()?;
                if parts.next().is_some() {
                    return None;
                }
                Some(Command::Delete {
                    key: key.to_string(),
                })
            }
            "N" => Some(Command::Noop),
            "C" => {
                let ids = parts.next()?;
                let mut members = Vec::new();
                if !ids.is_empty() {
                    for id in ids.split(',') {
                        members.push(id.parse().ok()?);
                    }
                }
                Some(Command::Config { members })
            }
            _ => None,
        }
    }

    /// Is this command's encoding well formed for the `.kvlog` format?
    #[must_use]
    pub fn is_encodable(&self) -> bool {
        match self {
            Command::Set { key, value } => {
                !key.is_empty()
                    && !key.contains('\t')
                    && !key.contains('\n')
                    && !value.contains('\t')
                    && !value.contains('\n')
            }
            Command::Delete { key } => {
                !key.is_empty() && !key.contains('\t') && !key.contains('\n')
            }
            Command::Noop => true,
            Command::Config { .. } => true,
        }
    }
}

/// One entry in the replicated log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// The entry's position in the log.
    pub index: LogIndex,
    /// The term the entry was created in.
    pub term: Term,
    /// The command, as one `.kvlog` line.
    pub command: String,
}

impl Entry {
    /// The command this entry carries.
    #[must_use]
    pub fn parsed(&self) -> Option<Command> {
        Command::decode(&self.command)
    }
}

/// A snapshot of the state machine, plus the log position it covers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// The last log index included in the snapshot.
    pub last_included_index: LogIndex,
    /// The term of that entry.
    pub last_included_term: Term,
    /// The state machine's contents, as `.kvlog` lines.
    pub data: String,
}

/// The state machine: a key/value map with last-write-wins semantics.
///
/// The same semantics the credential plane's `.kvlog` has, so a snapshot of this machine is
/// itself a `.kvlog` file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Machine {
    map: BTreeMap<String, String>,
}

impl Machine {
    /// An empty machine.
    #[must_use]
    pub fn new() -> Machine {
        Machine::default()
    }

    /// Apply one command.
    pub fn apply(&mut self, cmd: &Command) {
        match cmd {
            Command::Set { key, value } => {
                self.map.insert(key.clone(), value.clone());
            }
            Command::Delete { key } => {
                self.map.remove(key);
            }
            Command::Noop => {}
            // A configuration command does not change the state machine's data; it changes the
            // cluster's membership, which the core handles.
            Command::Config { .. } => {}
        }
    }

    /// The value of `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.map.get(key).map(String::as_str)
    }

    /// The whole state, as key/value pairs.
    #[must_use]
    pub fn state(&self) -> &BTreeMap<String, String> {
        &self.map
    }

    /// The number of live keys.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Is the machine empty?
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// The whole state, as `.kvlog` lines.
    #[must_use]
    pub fn snapshot_data(&self) -> String {
        let mut out = String::new();
        for (k, v) in &self.map {
            out.push_str(&format!("S\t{k}\t{v}\n"));
        }
        out
    }

    /// Restore from `.kvlog` lines. Returns `false` when the data is not well formed, so a
    /// corrupt snapshot is refused rather than silently applied.
    pub fn restore(&mut self, data: &str) -> bool {
        let mut map = BTreeMap::new();
        for line in data.split_inclusive('\n') {
            if line.is_empty() {
                continue;
            }
            match Command::decode(line) {
                Some(Command::Set { key, value }) => {
                    map.insert(key, value);
                }
                _ => return false,
            }
        }
        self.map = map;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_round_trips_through_the_kvlog_line() {
        for cmd in [
            Command::Set {
                key: "k".into(),
                value: "v".into(),
            },
            Command::Delete { key: "k".into() },
            Command::Noop,
            Command::Config {
                members: vec![1, 2, 3],
            },
        ] {
            assert_eq!(Command::decode(&cmd.encode()), Some(cmd));
        }
    }

    #[test]
    fn a_value_with_a_tab_cannot_be_encoded() {
        let cmd = Command::Set {
            key: "k".into(),
            value: "a\tb".into(),
        };
        assert!(!cmd.is_encodable());
        let cmd = Command::Set {
            key: "k".into(),
            value: "a\nb".into(),
        };
        assert!(!cmd.is_encodable());
    }

    #[test]
    fn the_machine_is_last_write_wins_and_snapshots_round_trip() {
        let mut m = Machine::new();
        m.apply(&Command::Set {
            key: "a".into(),
            value: "1".into(),
        });
        m.apply(&Command::Set {
            key: "a".into(),
            value: "2".into(),
        });
        m.apply(&Command::Delete { key: "a".into() });
        m.apply(&Command::Set {
            key: "b".into(),
            value: "3".into(),
        });
        let data = m.snapshot_data();
        let mut restored = Machine::new();
        assert!(restored.restore(&data));
        assert_eq!(restored, m);
        assert_eq!(restored.get("b"), Some("3"));
    }

    #[test]
    fn a_corrupt_snapshot_is_refused() {
        let mut m = Machine::new();
        assert!(!m.restore("not a kvlog line\n"));
    }
}
