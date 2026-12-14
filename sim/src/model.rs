//! The independent state model: what the journal *means*, written without reference to the
//! journal's implementation.
//!
//! This is the oracle the simulation checks the real log against. It is deliberately a second,
//! independent implementation of "a key/value log with last-write-wins semantics": if it
//! shared code with `iotadb-log` (or with the store that consumes the log), a bug in that code
//! would hide in both places at once and the comparison would prove nothing.
//!
//! The record encoding is the house `.kvlog` text format (`S\t{key}\t{value}\n`, `D\t{key}\n`),
//! so a record written by the simulation can be read by the same reader that reads a real
//! credential store's log. Keys and values are single-line and tab-free; the generator enforces
//! that, and [`Op::decode`] refuses anything else rather than guessing.

use std::collections::BTreeMap;

/// One operation on the modelled store.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Op {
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
}

impl Op {
    /// The record bytes for this operation, in the `.kvlog` text format.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Op::Set { key, value } => format!("S\t{key}\t{value}\n").into_bytes(),
            Op::Delete { key } => format!("D\t{key}\n").into_bytes(),
        }
    }

    /// Parse a record. `None` when the bytes are not a well-formed record — which is what a torn
    /// or corrupt write looks like.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Op> {
        let text = std::str::from_utf8(bytes).ok()?;
        let text = text.strip_suffix('\n')?;
        let mut parts = text.split('\t');
        match parts.next()? {
            "S" => {
                let key = parts.next()?;
                let value = parts.next()?;
                if parts.next().is_some() {
                    return None;
                }
                Some(Op::Set {
                    key: key.to_string(),
                    value: value.to_string(),
                })
            }
            "D" => {
                let key = parts.next()?;
                if parts.next().is_some() {
                    return None;
                }
                Some(Op::Delete {
                    key: key.to_string(),
                })
            }
            _ => None,
        }
    }
}

/// The reference state: a key/value map with last-write-wins semantics.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Model {
    map: BTreeMap<String, String>,
}

impl Model {
    /// An empty model.
    #[must_use]
    pub fn new() -> Model {
        Model::default()
    }

    /// Apply one operation.
    pub fn apply(&mut self, op: &Op) {
        match op {
            Op::Set { key, value } => {
                self.map.insert(key.clone(), value.clone());
            }
            Op::Delete { key } => {
                self.map.remove(key);
            }
        }
    }

    /// Apply a prefix of `ops` to a fresh model.
    #[must_use]
    pub fn of_prefix(ops: &[Op], len: usize) -> Model {
        let mut m = Model::new();
        for op in ops.iter().take(len) {
            m.apply(op);
        }
        m
    }

    /// The value of `key`, if any.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.map.get(key).map(String::as_str)
    }

    /// The whole state.
    #[must_use]
    pub fn state(&self) -> &BTreeMap<String, String> {
        &self.map
    }

    /// The number of live keys.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Is the model empty?
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Replay `records` (raw log payloads) into a model.
///
/// # Errors
/// The first payload that is not a well-formed record, with its index.
pub fn replay(records: &[Vec<u8>]) -> Result<Model, usize> {
    let mut m = Model::new();
    for (i, raw) in records.iter().enumerate() {
        let op = Op::decode(raw).ok_or(i)?;
        m.apply(&op);
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_round_trips() {
        let op = Op::Set {
            key: "k".into(),
            value: "v".into(),
        };
        assert_eq!(Op::decode(&op.encode()), Some(op.clone()));
        let del = Op::Delete { key: "k".into() };
        assert_eq!(Op::decode(&del.encode()), Some(del));
    }

    #[test]
    fn a_torn_record_is_refused_rather_than_guessed() {
        assert_eq!(Op::decode(b"S\tkey"), None);
        assert_eq!(Op::decode(b"S\tkey\tvalue"), None);
        assert_eq!(Op::decode(b""), None);
        assert_eq!(Op::decode(b"X\tkey\n"), None);
    }

    #[test]
    fn the_model_is_last_write_wins() {
        let ops = vec![
            Op::Set {
                key: "a".into(),
                value: "1".into(),
            },
            Op::Set {
                key: "a".into(),
                value: "2".into(),
            },
            Op::Delete { key: "a".into() },
            Op::Set {
                key: "b".into(),
                value: "3".into(),
            },
        ];
        let m = Model::of_prefix(&ops, ops.len());
        assert_eq!(m.get("a"), None);
        assert_eq!(m.get("b"), Some("3"));
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn a_prefix_model_differs_from_the_full_model() {
        let ops = vec![
            Op::Set {
                key: "a".into(),
                value: "1".into(),
            },
            Op::Set {
                key: "a".into(),
                value: "2".into(),
            },
        ];
        assert_eq!(Model::of_prefix(&ops, 1).get("a"), Some("1"));
        assert_eq!(Model::of_prefix(&ops, 2).get("a"), Some("2"));
    }
}
