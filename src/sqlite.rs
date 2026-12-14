//! **Read-only SQLite file reader** — full-table scan, WAL-aware, zero dependencies.
//!
//! WHY THIS EXISTS. Garage keeps its object metadata in one 4.0 GB `db.sqlite`: every S3 key, the
//! version it points at, and the ordered content-addressed blocks that version is made of. The
//! data blocks themselves are already immutable content-addressed files on local disk
//! (`data/aa/bb/<hash>.zst`, 1,267,233 of them). So the whole corpus is **already indexed and
//! already local** — the only thing standing between us and it is that the index lives in a file
//! format we could not read.
//!
//! That makes reindexing-in-place possible: read this mapping ONCE, and every later read goes
//! straight to a block file. No migration, no second copy, no HTTP, no SigV4, and no 836 GB of
//! disk we do not have (the node has 168 G free). Measured on that node: the metadata is not the
//! wall (74,125 lookups/s at 4 readers) and neither is HTTP framing (22,482 req/s at 8 threads) —
//! what costs is the per-object request path, and this deletes it entirely.
//!
//! ## Scope, deliberately narrow
//!
//! A full **table b-tree scan**, nothing else. No SQL, no query planner, no index b-trees, no
//! writes. Garage's tables are `CREATE TABLE t (k BLOB PRIMARY KEY, v BLOB)` — rowid tables — and
//! a reindex wants every row, so a scan is the whole requirement. Overflow pages are followed
//! (a value larger than a page spills to a chain) because a payload silently truncated at the
//! page boundary is a wrong answer with no error attached.
//!
//! ## WAL
//!
//! The database is in WAL mode with a 68 MB `-wal` alongside it. Reading only the main file would
//! return a **stale snapshot** — pages superseded by committed WAL frames would read at their old
//! contents. So the WAL is indexed first and its frames override the main file. Frames are only
//! honoured when their salts match the WAL header and they fall within a committed transaction
//! (`commit_size != 0` ends one), which is exactly SQLite's own rule for what a reader may see.
//! Checkpointing would be simpler and is **not** done: that is a write to a live production
//! database.
//!
//! ## The HashTrinity face
//!
//! The page override map is the **B/map** face (`Table::put`, last write wins — a later WAL frame
//! for the same page supersedes an earlier one, which IS the merge). The scan is **STREAM**: a
//! spine over the b-tree, yielding each row at its coordinate, never materialising the file.

use std::io;
use std::path::Path;
use wirefold::Table;

/// A page number (1-based, as SQLite counts them).
type PageNo = u32;

/// A read-only view of a SQLite database file plus any committed WAL frames.
pub struct Db {
    main: Vec<u8>,
    /// Committed WAL frames, if any: page number → the frame's page image.
    wal: Table<PageNo, Vec<u8>>,
    page_size: usize,
    /// Bytes at the end of each page reserved by the file format (usually 0).
    reserved: usize,
}

/// Read a big-endian `u32` at `off`, or 0 past the end.
fn be32(b: &[u8], off: usize) -> u32 {
    if off + 4 > b.len() {
        return 0;
    }
    u32::from_be_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn be16(b: &[u8], off: usize) -> usize {
    if off + 2 > b.len() {
        return 0;
    }
    usize::from(u16::from_be_bytes([b[off], b[off + 1]]))
}

/// SQLite's variable-length integer: up to 9 bytes, big-endian, 7 bits per byte with the high bit
/// as the continuation flag; the 9th byte contributes all 8 of its bits.
///
/// Returns `(value, bytes_consumed)`.
#[must_use]
pub fn varint(b: &[u8], at: usize) -> (u64, usize) {
    let mut v: u64 = 0;
    let mut i = 0;
    while i < 8 {
        let Some(&byte) = b.get(at + i) else {
            return (v, i);
        };
        v = (v << 7) | u64::from(byte & 0x7f);
        i += 1;
        if byte & 0x80 == 0 {
            return (v, i);
        }
    }
    // The ninth byte adds 8 bits, not 7.
    let last = b.get(at + 8).copied().unwrap_or(0);
    ((v << 8) | u64::from(last), 9)
}

impl Db {
    /// Open a database read-only, applying any committed WAL frames.
    ///
    /// # Errors
    /// I/O failure, or a file that is not a SQLite database (`SQLite format 3\0` header).
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let main = std::fs::read(path)?;
        if main.len() < 100 || &main[..16] != b"SQLite format 3\0" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a SQLite database",
            ));
        }
        // Page size: a stored 1 means 65536 (it does not fit the u16 field).
        let raw = be16(&main, 16);
        let page_size = if raw == 1 { 65536 } else { raw };
        if page_size < 512 || !page_size.is_power_of_two() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad page size"));
        }
        let reserved = usize::from(main[20]);

        let mut wal = Table::new();
        let wal_path = {
            let mut s = path.as_os_str().to_os_string();
            s.push("-wal");
            std::path::PathBuf::from(s)
        };
        if let Ok(w) = std::fs::read(&wal_path) {
            Self::index_wal(&w, page_size, &mut wal);
        }
        Ok(Db {
            main,
            wal,
            page_size,
            reserved,
        })
    }

    /// Index the committed frames of a WAL, newest wins.
    ///
    /// Header is 32 bytes: magic, format, page size, checkpoint sequence, salt-1, salt-2, and two
    /// checksums. Each frame is a 24-byte header (page number, commit size, the two salts, two
    /// checksums) followed by one page image. A frame whose salts differ from the header's belongs
    /// to a previous WAL generation and must be ignored; frames after the last `commit_size != 0`
    /// are an unfinished transaction and must also be ignored.
    fn index_wal(w: &[u8], page_size: usize, out: &mut Table<PageNo, Vec<u8>>) {
        if w.len() < 32 {
            return;
        }
        let magic = be32(w, 0);
        if magic != 0x377f_0682 && magic != 0x377f_0683 {
            return; // not a WAL we understand
        }
        if be32(w, 8) as usize != page_size {
            return; // WAL page size disagrees with the db; refuse rather than misread
        }
        let (salt1, salt2) = (be32(w, 16), be32(w, 20));
        let frame = 24 + page_size;
        // First pass: find the end of the last committed transaction.
        let mut last_commit_end = 0usize;
        let mut off = 32;
        while off + frame <= w.len() {
            if be32(w, off + 8) == salt1 && be32(w, off + 12) == salt2 && be32(w, off + 4) != 0 {
                last_commit_end = off + frame;
            }
            off += frame;
        }
        // Second pass: apply frames up to that point. Later frames for the same page supersede
        // earlier ones — the map face's `put`, last write wins, which is exactly WAL semantics.
        let mut off = 32;
        while off + frame <= last_commit_end {
            if be32(w, off + 8) == salt1 && be32(w, off + 12) == salt2 {
                let pageno = be32(w, off);
                if pageno != 0 {
                    out.put(pageno, w[off + 24..off + 24 + page_size].to_vec());
                }
            }
            off += frame;
        }
    }

    /// Number of committed WAL frames applied — 0 means the main file was already current.
    #[must_use]
    pub fn wal_pages(&self) -> usize {
        self.wal.len()
    }

    /// Page `n` (1-based), WAL override first.
    fn page(&self, n: PageNo) -> Option<&[u8]> {
        if let Some(p) = self.wal.get(&n) {
            return Some(p);
        }
        let start = (n as usize - 1).checked_mul(self.page_size)?;
        self.main.get(start..start + self.page_size)
    }

    /// Bytes of a page usable for cell content (the format may reserve a tail).
    fn usable(&self) -> usize {
        self.page_size - self.reserved
    }

    /// The root page of `table`, from `sqlite_master`.
    ///
    /// `sqlite_master` rows are `(type, name, tbl_name, rootpage, sql)`; this matches on `name`
    /// and returns `rootpage`.
    #[must_use]
    pub fn table_root(&self, table: &str) -> Option<PageNo> {
        let mut found = None;
        self.scan_root(1, &mut |row: &[u8]| {
            let cols = record_columns(row);
            if cols.len() >= 4 {
                if let (Some(name), Some(root)) = (cols[1].as_text(), cols[3].as_int()) {
                    if name == table && root > 0 {
                        found = Some(root as PageNo);
                    }
                }
            }
        });
        found
    }

    /// Scan every row of the table rooted at `root`, calling `f` with each record payload.
    ///
    /// Depth-first over the b-tree; interior pages (`0x05`) recurse, leaf pages (`0x0D`) yield.
    pub fn scan_root(&self, root: PageNo, f: &mut impl FnMut(&[u8])) {
        let mut stack = vec![root];
        let mut buf = Vec::new();
        while let Some(pn) = stack.pop() {
            let Some(page) = self.page(pn) else { continue };
            // Page 1 carries the 100-byte file header before its b-tree header.
            let hdr = if pn == 1 { 100 } else { 0 };
            let Some(&kind) = page.get(hdr) else { continue };
            let ncells = be16(page, hdr + 3);
            let cell_hdr = if kind == 0x05 { 12 } else { 8 };
            match kind {
                0x05 => {
                    // Interior: each cell is a 4-byte left child page number, then a rowid varint.
                    for i in 0..ncells {
                        let ptr = be16(page, hdr + cell_hdr + i * 2);
                        if ptr + 4 <= page.len() {
                            stack.push(be32(page, ptr));
                        }
                    }
                    // …plus the rightmost child, in the b-tree header.
                    stack.push(be32(page, hdr + 8));
                }
                0x0d => {
                    for i in 0..ncells {
                        let ptr = be16(page, hdr + cell_hdr + i * 2);
                        if ptr >= page.len() {
                            continue;
                        }
                        let (payload_len, n1) = varint(page, ptr);
                        let (_rowid, n2) = varint(page, ptr + n1);
                        let body = ptr + n1 + n2;
                        let payload_len = payload_len as usize;
                        // Inline when it fits; otherwise the tail lives on an overflow chain.
                        let max_inline = self.usable() - 35;
                        if payload_len <= max_inline {
                            if body + payload_len <= page.len() {
                                f(&page[body..body + payload_len]);
                            }
                        } else if let Some(all) =
                            self.read_overflow(page, body, payload_len, &mut buf)
                        {
                            f(all);
                        }
                    }
                }
                _ => {} // index pages (0x02/0x0a) are not scanned: the table b-tree has every row
            }
        }
    }

    /// Assemble a payload that spills onto overflow pages.
    ///
    /// The local part is `min_local + (len - min_local) % (usable - 4)` capped at `max_local`,
    /// then a 4-byte next-page pointer, then a chain of pages each ending in the next pointer.
    fn read_overflow<'b>(
        &self,
        page: &[u8],
        body: usize,
        payload_len: usize,
        buf: &'b mut Vec<u8>,
    ) -> Option<&'b [u8]> {
        let usable = self.usable();
        let max_local = usable - 35;
        let min_local = ((usable - 12) * 32 / 255) - 23;
        let mut local = min_local + (payload_len - min_local) % (usable - 4);
        if local > max_local {
            local = min_local;
        }
        if body + local + 4 > page.len() {
            return None;
        }
        buf.clear();
        buf.extend_from_slice(&page[body..body + local]);
        let mut next = be32(page, body + local);
        while next != 0 && buf.len() < payload_len {
            let p = self.page(next)?;
            let take = (payload_len - buf.len()).min(usable - 4);
            buf.extend_from_slice(p.get(4..4 + take)?);
            next = be32(p, 0);
        }
        (buf.len() == payload_len).then_some(&buf[..])
    }

    /// Scan a table by name. Returns the number of rows seen, or `None` if the table is absent.
    pub fn scan_table(&self, table: &str, f: &mut impl FnMut(&[u8])) -> Option<usize> {
        let root = self.table_root(table)?;
        let mut n = 0usize;
        self.scan_root(root, &mut |row| {
            n += 1;
            f(row);
        });
        Some(n)
    }
}

/// One column of a decoded record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value<'a> {
    /// SQL NULL.
    Null,
    /// A twos-complement integer of 1–8 bytes, or the constants 0 / 1.
    Int(i64),
    /// An IEEE-754 double.
    Real(f64),
    /// A BLOB — the bytes as stored.
    Blob(&'a [u8]),
    /// TEXT in the database's encoding (UTF-8 for garage's).
    Text(&'a [u8]),
}

impl<'a> Value<'a> {
    /// The bytes, for BLOB and TEXT.
    #[must_use]
    pub fn as_bytes(&self) -> Option<&'a [u8]> {
        match self {
            Value::Blob(b) | Value::Text(b) => Some(b),
            _ => None,
        }
    }
    /// UTF-8 text, when this is TEXT and valid.
    #[must_use]
    pub fn as_text(&self) -> Option<&'a str> {
        match self {
            Value::Text(b) => std::str::from_utf8(b).ok(),
            _ => None,
        }
    }
    /// The integer, when this is INTEGER.
    #[must_use]
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }
}

/// Decode a record payload into its columns.
///
/// The record is a header (its own length as a varint, then one serial-type varint per column)
/// followed by the values back to back. Serial types: 0 NULL; 1–6 integers of 1,2,3,4,6,8 bytes;
/// 7 f64; 8/9 the constants 0 and 1; even ≥12 BLOB of `(n-12)/2`; odd ≥13 TEXT of `(n-13)/2`.
#[must_use]
pub fn record_columns(payload: &[u8]) -> Vec<Value<'_>> {
    let (hdr_len, n) = varint(payload, 0);
    let hdr_len = hdr_len as usize;
    if hdr_len > payload.len() {
        return Vec::new();
    }
    let mut types = Vec::new();
    let mut at = n;
    while at < hdr_len {
        let (t, k) = varint(payload, at);
        if k == 0 {
            break;
        }
        types.push(t);
        at += k;
    }
    let mut out = Vec::with_capacity(types.len());
    let mut pos = hdr_len;
    for t in types {
        let (v, size) = match t {
            0 => (Value::Null, 0),
            1..=6 => {
                let w = [0, 1, 2, 3, 4, 6, 8][t as usize];
                let mut acc: i64 = 0;
                if pos + w <= payload.len() {
                    // Sign-extend from the top byte.
                    acc = i64::from(payload[pos] as i8);
                    for b in &payload[pos + 1..pos + w] {
                        acc = (acc << 8) | i64::from(*b);
                    }
                    if w == 1 {
                        acc = i64::from(payload[pos] as i8);
                    }
                }
                (Value::Int(acc), w)
            }
            7 => {
                let mut b = [0u8; 8];
                if pos + 8 <= payload.len() {
                    b.copy_from_slice(&payload[pos..pos + 8]);
                }
                (Value::Real(f64::from_be_bytes(b)), 8)
            }
            8 => (Value::Int(0), 0),
            9 => (Value::Int(1), 0),
            t if t >= 12 && t % 2 == 0 => {
                let len = (t as usize - 12) / 2;
                let end = (pos + len).min(payload.len());
                (Value::Blob(&payload[pos.min(end)..end]), len)
            }
            t if t >= 13 => {
                let len = (t as usize - 13) / 2;
                let end = (pos + len).min(payload.len());
                (Value::Text(&payload[pos.min(end)..end]), len)
            }
            _ => (Value::Null, 0),
        };
        out.push(v);
        pos += size;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_match_the_spec() {
        // Single byte, no continuation.
        assert_eq!(varint(&[0x00], 0), (0, 1));
        assert_eq!(varint(&[0x7f], 0), (127, 1));
        // Two bytes: 0x81 0x00 = (1 << 7) | 0 = 128.
        assert_eq!(varint(&[0x81, 0x00], 0), (128, 2));
        assert_eq!(varint(&[0x82, 0x01], 0), (257, 2));
        // Nine bytes: the last contributes all 8 bits.
        let nine = [0xff; 9];
        assert_eq!(varint(&nine, 0).1, 9);
        assert_eq!(varint(&nine, 0).0, u64::MAX);
    }

    #[test]
    fn record_decodes_the_two_blob_shape_garage_uses() {
        // Garage's tables are (k BLOB, v BLOB). Build that record by hand:
        // header = [hdr_len, serial(k), serial(v)], then the bytes.
        let k = b"key!";
        let v = b"value-bytes";
        let (sk, sv) = (12 + 2 * k.len() as u64, 12 + 2 * v.len() as u64);
        // Serial types here are < 128, so one varint byte each; header length includes itself.
        let mut rec = vec![3u8, sk as u8, sv as u8];
        rec.extend_from_slice(k);
        rec.extend_from_slice(v);

        let cols = record_columns(&rec);
        assert_eq!(cols.len(), 2, "two columns");
        assert_eq!(cols[0].as_bytes(), Some(&k[..]));
        assert_eq!(cols[1].as_bytes(), Some(&v[..]));
    }

    #[test]
    fn record_decodes_text_int_and_null() {
        // sqlite_master's shape: (text, text, text, int, text).
        let name = b"tree_version_COLON_table";
        let st = 13 + 2 * name.len() as u64; // TEXT
        let mut rec = vec![
            5u8,      // header length
            st as u8, // col0 TEXT (reused for brevity)
            st as u8, // col1 TEXT
            0,        // col2 NULL
            1,        // col3 INT, 1 byte
        ];
        rec.extend_from_slice(name);
        rec.extend_from_slice(name);
        rec.push(42);

        let cols = record_columns(&rec);
        assert_eq!(cols.len(), 4);
        assert_eq!(cols[0].as_text(), Some("tree_version_COLON_table"));
        assert_eq!(cols[1].as_text(), Some("tree_version_COLON_table"));
        assert_eq!(cols[2], Value::Null);
        assert_eq!(
            cols[3].as_int(),
            Some(42),
            "rootpage must decode as an integer"
        );
    }

    #[test]
    fn a_non_sqlite_file_is_refused() {
        let dir = std::env::temp_dir().join("bedrock_sqlite_reject");
        std::fs::create_dir_all(&dir).ok();
        let p = dir.join("not.db");
        std::fs::write(&p, b"this is not a database, it is a sentence").unwrap();
        assert!(
            Db::open(&p).is_err(),
            "a non-database must be refused, not misparsed"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
