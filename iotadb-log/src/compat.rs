//! Compatibility reader for the existing `.kvlog` format (kleis
//! `kvlog.rs` / iotadb `workflow/store.rs`, byte-identical to
//! `Iotadb.lean §3`).
//!
//! **On-disk format** (already shipped — DO NOT BREAK READ COMPATIBILITY):
//! - `S\t{key}\t{value}\n` — set, key→value, last-write-wins
//! - `D\t{key}\n` — delete key
//!
//! The compat reader parses an existing `.kvlog` and produces the same
//! record stream as the native framed log: each S/D line becomes one record
//! in the iteration, payload = the raw line bytes (including the trailing
//! `\n` for set records, just like the format on disk). Recovery uses the
//! same torn-tail rule as the existing code: a trailing fragment without a
//! `\n` is dropped.
//!
//! **This is a READER only.** It never writes to the `.kvlog` — writes go
//! to a native iotadb-log file. The migration is "open the legacy file
//! once, replay into our format, point new writes at the new file."

use crate::log::IterRecord;

/// One parsed line from a `.kvlog`:
/// - `Set { key, value }` for `S\t{k}\t{v}\n` lines
/// - `Del { key }` for `D\t{k}\n` lines
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KvlogLine {
    Set { key: Vec<u8>, value: Vec<u8> },
    Del { key: Vec<u8> },
}

/// Compat reader: parse a `.kvlog` byte slice into [`KvlogLine`]s.
pub struct KvlogReader<'a> {
    bytes: &'a [u8],
    pos: usize,
    /// Length of the longest valid prefix (everything before the first torn
    /// line — i.e. lines that didn't end in `\n`).
    pub valid_bytes: u64,
}

impl<'a> KvlogReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        // The legacy rule: any line that lacks a trailing `\n` is torn and
        // dropped. We pre-compute the longest prefix that ends in `\n` so
        // `valid_bytes` is available up front.
        let mut valid = bytes.len();
        if !bytes.ends_with(b"\n") {
            // Walk backwards to the previous `\n`.
            let mut i = bytes.len();
            while i > 0 && bytes[i - 1] != b'\n' {
                i -= 1;
            }
            valid = i;
        }
        Self {
            bytes,
            pos: 0,
            valid_bytes: valid as u64,
        }
    }

    /// Peek the next line without consuming it.
    pub fn peek(&self) -> Option<Result<KvlogLine, CompatError>> {
        let mut tmp = Self {
            bytes: self.bytes,
            pos: self.pos,
            valid_bytes: self.valid_bytes,
        };
        tmp.next()
    }

    /// `true` if a torn tail was dropped (legacy recovery rule).
    pub fn had_torn_tail(&self) -> bool {
        self.valid_bytes < self.bytes.len() as u64
    }
}

impl<'a> Iterator for KvlogReader<'a> {
    type Item = Result<KvlogLine, CompatError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.valid_bytes as usize {
            return None;
        }
        // Find the next `\n`.
        let start = self.pos;
        let mut end = start;
        while end < self.valid_bytes as usize && self.bytes[end] != b'\n' {
            end += 1;
        }
        if end >= self.valid_bytes as usize {
            return None;
        }
        let line = &self.bytes[start..end];
        self.pos = end + 1;
        Some(parse_line(line))
    }
}

fn parse_line(line: &[u8]) -> Result<KvlogLine, CompatError> {
    // Find the first `\t`.
    let mut i = 0;
    while i < line.len() && line[i] != b'\t' {
        i += 1;
    }
    if i == line.len() {
        return Err(CompatError::NoTab);
    }
    let tag = &line[..i];
    let rest = &line[i + 1..];
    if tag == b"S" {
        // Find the next `\t`.
        let mut j = 0;
        while j < rest.len() && rest[j] != b'\t' {
            j += 1;
        }
        if j == rest.len() {
            return Err(CompatError::MissingValue);
        }
        let key = rest[..j].to_vec();
        let value = rest[j + 1..].to_vec();
        Ok(KvlogLine::Set { key, value })
    } else if tag == b"D" {
        Ok(KvlogLine::Del { key: rest.to_vec() })
    } else {
        Err(CompatError::UnknownTag)
    }
}

/// Errors the compat reader can produce.
#[derive(Debug, PartialEq, Eq)]
pub enum CompatError {
    NoTab,
    MissingValue,
    UnknownTag,
}

impl core::fmt::Display for CompatError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            CompatError::NoTab => f.write_str("line missing tab separator"),
            CompatError::MissingValue => f.write_str("`S` line missing value tab"),
            CompatError::UnknownTag => f.write_str("unknown line tag (not `S` or `D`)"),
        }
    }
}

/// Build the native-format record stream from a `.kvlog` byte slice. Each
/// `S/D` line becomes one [`IterRecord`] whose payload is the line bytes
/// including the trailing `\n` (i.e. the exact bytes the legacy code would
/// split on `\n` to recover).
///
/// `offset` starts at the supplied `start_offset` and advances by
/// `record_encoded_size` for each line.
pub fn kvlog_to_records(bytes: &[u8], mut offset: u64) -> Vec<IterRecord> {
    let reader = KvlogReader::new(bytes);
    let mut out = Vec::new();
    for line in reader {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };
        let payload = match line {
            KvlogLine::Set { key, value } => {
                let mut v = Vec::with_capacity(2 + key.len() + value.len());
                v.extend_from_slice(b"S\t");
                v.extend_from_slice(&key);
                v.push(b'\t');
                v.extend_from_slice(&value);
                v.push(b'\n');
                v
            }
            KvlogLine::Del { key } => {
                let mut v = Vec::with_capacity(2 + key.len());
                v.extend_from_slice(b"D\t");
                v.extend_from_slice(&key);
                v.push(b'\n');
                v
            }
        };
        let rec_offset = offset;
        offset += payload.len() as u64;
        out.push(IterRecord {
            offset: rec_offset,
            payload,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_set_line() {
        let bytes = b"S\twf-1:1\t42|0|t1\n";
        let lines: Vec<_> = KvlogReader::new(bytes).collect();
        assert_eq!(
            lines,
            vec![Ok(KvlogLine::Set {
                key: b"wf-1:1".to_vec(),
                value: b"42|0|t1".to_vec()
            })]
        );
    }

    #[test]
    fn parses_a_del_line() {
        let bytes = b"D\tk1\nD\tk2\n";
        let lines: Vec<_> = KvlogReader::new(bytes).collect();
        assert_eq!(
            lines,
            vec![
                Ok(KvlogLine::Del {
                    key: b"k1".to_vec()
                }),
                Ok(KvlogLine::Del {
                    key: b"k2".to_vec()
                })
            ]
        );
    }

    #[test]
    fn drops_a_torn_final_line() {
        // legacy rule: line without `\n` is torn, dropped.
        let bytes = b"S\twf:1\t42\nS\twf:2\t";
        let mut r = KvlogReader::new(bytes);
        assert!(matches!(r.next(), Some(Ok(KvlogLine::Set { .. }))));
        assert!(r.next().is_none(), "torn final line dropped");
        assert!(r.had_torn_tail());
        // First complete record is bytes[0..10] = "S\twf:1\t42\n" (10 bytes).
        assert_eq!(r.valid_bytes, 10);
    }

    #[test]
    fn treats_unknown_tags_as_errors_but_continues_iteration() {
        // `Z` line — not S/D — returns an Err; subsequent valid lines still
        // appear on the iterator.
        let bytes = b"Z\tbogus\nS\tkey\tval\n";
        let mut r = KvlogReader::new(bytes);
        assert!(matches!(r.next(), Some(Err(CompatError::UnknownTag))));
        assert!(matches!(r.next(), Some(Ok(KvlogLine::Set { .. }))));
        assert!(r.next().is_none());
    }

    #[test]
    fn kvlog_to_records_round_trips_into_native_record_stream() {
        let bytes = b"S\twf:1\taa\nD\tother\nS\twf:2\tbb\n";
        let recs = kvlog_to_records(bytes, 0);
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0].offset, 0);
        assert_eq!(recs[0].payload, b"S\twf:1\taa\n".to_vec());
        let prev_len0 = recs[0].payload.len();
        assert_eq!(recs[1].offset, prev_len0 as u64);
        assert_eq!(recs[1].payload, b"D\tother\n".to_vec());
        let prev_len1 = recs[1].payload.len();
        assert_eq!(recs[2].offset, (prev_len0 + prev_len1) as u64);
        assert_eq!(recs[2].payload, b"S\twf:2\tbb\n".to_vec());
    }
}
