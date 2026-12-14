//! bedrock::iotadb::partition — content-defined column partitioning + per-partition min/max
//! statistics, so a predicate scan can skip whole partitions before touching their bytes
//! (Snowflake's micro-partition pruning — the mechanism it uses INSTEAD of a b-tree index).
//!
//! **Checked against the Lean spec first** (per `fold/AGENTS.md`'s rung order — read the proof
//! before writing the Rust): `proof/Runtime/Iotadb.lean` (as of its last change, 2026-07-20) has   CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`
//! no partition/min-max/pruning concept anywhere — grepped exhaustively, its only "chunk"/
//! "partition" occurrences are the unrelated parallel-task row-range split (`collapsePar`) and the
//! incremental-snapshot's fixed 4 KB content-addressed blocks. Its column store is still one whole
//! `.col` file per column, read in full on every scan (`loadCol`/`scanGroup`). So this module is
//! NOT a mirror of an already-landed Lean design — it is the Rust-side realization of the
//! partitioning + pruning design ahead of the Lean spec catching up, built to the same packed
//! little-endian u64 row layout Lean's `packCol`/`getU64` already use, so a partition here and a
//! whole `.col` file there agree on what row `i` means.
//!
//! **Not a new chunking scheme** — the law of subtraction (`song/AGENTS.md`: find the face that
//! already does this before adding a mechanism). Partitioning reuses `crate::iotadb`'s existing
//! content-defined gear-hash chunker (`lorelake::find_boundaries`, the same primitive
//! `lorelake::chunk`/`ChunkStore::put_chunk` already use for dataset/model versioning) rather than
//! inventing a second chunk-size policy. The one thing added on top: a packed u64 column is fixed-
//! width ROWS, not an arbitrary byte blob, so a raw gear-hash boundary (content-defined, blind to
//! row edges) could in principle fall mid-row and tear a value across two partitions — every
//! boundary is snapped up to the next 8-byte row edge before slicing. That snap is the only new
//! logic here; `min_size`/`avg_size`/`max_size` and the boundary-finding itself stay entirely
//! lorelake's.
//!
//! ## The three moves (`bedrock/src/iotadb/http.rs`'s module doc names theirs the same way)
//! 1. **Partition** — [`PartitionedColumn::build`] packs a `&[u64]` column into fixed-width LE
//!    bytes, finds gear-hash boundaries via `lorelake::find_boundaries`, row-aligns them, and
//!    stores each resulting chunk in a `ChunkStore` keyed by content hash — many small partitions,
//!    not one monolithic column blob.
//! 2. **Stats** — every partition gets a [`PartitionStats`] (`min`/`max`/`rows`) computed once at
//!    write time from the rows it actually holds, kept in a `wirefold::Table` (never a raw
//!    `HashMap`/`HashSet` — `fold/AGENTS.md`'s rule for this codebase).
//! 3. **Prune** — [`PartitionedColumn::matching_partitions`] consults stats BEFORE touching a
//!    partition's bytes: [`PartitionStats::can_match`] proves a partition cannot satisfy
//!    `col <op> lit` from its min/max alone, so the caller skips decoding/scanning it entirely.
//!    [`PartitionedColumn::scan_where`] wires this into an actual query path: prune, then decode
//!    and test only the partitions pruning could not rule out.

use crate::{find_boundaries, ChunkStore};
use wirefold::Table;

// ── the packed row format — byte-for-byte `proof/Runtime/Iotadb.lean`'s `packCol`/`getU64` ────────   CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`

/// Little-endian u64 column encoding — the same packed layout Lean's `packCol` writes to a `.col`
/// file, so a partition's decoded bytes and a whole-column file agree on what row `i` means.
#[must_use]
pub fn pack_u64(values: &[u64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 8);
    for v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Decode row `row` of a packed LE-u64 byte buffer — Lean's `getU64`, realized in Rust.
#[must_use]
pub fn unpack_u64(bytes: &[u8], row: usize) -> u64 {
    let o = row * 8;
    u64::from_le_bytes(bytes[o..o + 8].try_into().expect("row index in range"))
}

/// How many complete u64 rows `bytes` holds.
#[must_use]
pub fn row_count(bytes: &[u8]) -> usize {
    bytes.len() / 8
}

// ── the predicate — the same six ops `proof/Runtime/Iotadb.lean`'s `Op` inductive names ───────────   CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`

/// A column predicate operator — `proof/Runtime/Iotadb.lean`'s `Op` (`eq ne lt gt ge le`), realized   CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`
/// in Rust so a partition's stats and a scanned row can both be tested against the same six cases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    Lt,
    Gt,
    Ge,
    Le,
}

/// The row-level test — Lean's `Op.test`. Pruning ([`PartitionStats::can_match`]) decides WHICH
/// partitions to visit; this decides which ROWS within a visited partition actually match.
#[must_use]
pub fn op_test(op: Op, a: u64, b: u64) -> bool {
    match op {
        Op::Eq => a == b,
        Op::Ne => a != b,
        Op::Lt => a < b,
        Op::Gt => a > b,
        Op::Ge => a >= b,
        Op::Le => a <= b,
    }
}

// ── per-partition stats — computed once at write time, the concrete pruning mechanism ─────────────

/// Per-partition min/max/row-count, computed once at write time from the rows the partition
/// actually holds. This — not an index — is the concrete pruning mechanism (Snowflake
/// micro-partition metadata).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartitionStats {
    pub min: u64,
    pub max: u64,
    pub rows: usize,
}

impl PartitionStats {
    /// Compute stats from a partition's own decoded values. `None` only for a genuinely empty
    /// partition, which [`PartitionedColumn::build`] never actually creates.
    fn from_values(values: &[u64]) -> Option<Self> {
        let min = *values.iter().min()?;
        let max = *values.iter().max()?;
        Some(PartitionStats {
            min,
            max,
            rows: values.len(),
        })
    }

    /// Can this partition possibly hold a row where `col <op> lit`? `false` is a PROOF the
    /// partition cannot match, decided from `min`/`max` alone — before a single byte of the
    /// partition is decoded or scanned. `true` means only "not ruled out" — the caller still has
    /// to scan to know for sure.
    #[must_use]
    pub fn can_match(&self, op: Op, lit: u64) -> bool {
        match op {
            Op::Eq => self.min <= lit && lit <= self.max,
            // Only provably skippable when EVERY row is the same value and it equals `lit` — the
            // one case where "not equal to lit" is knowable without reading a row.
            Op::Ne => !(self.min == self.max && self.min == lit),
            Op::Lt => self.min < lit,
            Op::Gt => self.max > lit,
            Op::Ge => self.max >= lit,
            Op::Le => self.min <= lit,
        }
    }
}

// ── the partitioned column ──────────────────────────────────────────────────────────────────────

/// One column, partitioned into content-defined chunks with per-partition min/max stats — the
/// concrete Rust realization of "many small partitions instead of one monolithic column file,"
/// wired so a predicate scan can prune before it decodes.
pub struct PartitionedColumn {
    /// Partition bytes, content-addressed and deduplicated — the same `lorelake::ChunkStore` any
    /// other blob in this codebase goes through, reused verbatim as the partition storage.
    chunks: ChunkStore,
    /// Partition order: each partition's content hash, oldest-to-newest, so the column's row order
    /// is exactly the concatenation of these partitions in this sequence.
    order: Vec<String>,
    /// hash → stats. A `wirefold::Table`, never a raw `HashMap` (`fold/AGENTS.md`'s rule for
    /// this codebase — `Table::put`/`get` in place of `entry().or_insert()`).
    stats: Table<String, PartitionStats>,
}

impl PartitionedColumn {
    /// Partition `values` (one column's u64 rows) via `lorelake`'s own gear-hash boundary finder
    /// over the packed LE bytes, row-aligning each boundary and computing + storing every
    /// resulting partition's min/max stats. `min_size`/`avg_size`/`max_size` are
    /// `lorelake::find_boundaries`'s own knobs (byte sizes) — reused verbatim, not a second
    /// chunk-size policy.
    #[must_use]
    pub fn build(values: &[u64], min_size: usize, avg_size: usize, max_size: usize) -> Self {
        let packed = pack_u64(values);
        let mut chunks = ChunkStore::new();
        let mut order = Vec::new();
        let mut stats = Table::new();

        let raw_boundaries = find_boundaries(&packed, min_size, avg_size, max_size);
        let mut start = 0usize;
        for raw in raw_boundaries {
            // Snap UP to the next row edge: lorelake's boundary is content-defined over the raw
            // bytes and blind to the 8-byte row width, so left un-aligned it could tear a u64 in
            // half across two partitions. This is the one correctness patch layered on lorelake's
            // own boundary detection; the size policy is entirely lorelake's.
            let aligned = (raw.div_ceil(8) * 8).min(packed.len());
            if aligned <= start {
                continue; // a boundary that rounds back onto the previous one adds no rows
            }
            let piece = &packed[start..aligned];
            let hash = chunks.put_chunk(piece);
            let rows = row_count(piece);
            let piece_values: Vec<u64> = (0..rows).map(|r| unpack_u64(piece, r)).collect();
            if let Some(s) = PartitionStats::from_values(&piece_values) {
                stats.put(hash.clone(), s);
            }
            order.push(hash);
            start = aligned;
        }

        PartitionedColumn {
            chunks,
            order,
            stats,
        }
    }

    #[must_use]
    pub fn partition_count(&self) -> usize {
        self.order.len()
    }

    #[must_use]
    pub fn stats_of(&self, partition: usize) -> Option<&PartitionStats> {
        self.order.get(partition).and_then(|h| self.stats.get(h))
    }

    /// The query path's pruning consult: which partition indices *could* satisfy `col <op> lit`,
    /// decided from min/max stats ALONE — no partition bytes touched, no chunk looked up. This is
    /// the concrete mechanism a scan uses to skip partitions before touching their data.
    #[must_use]
    pub fn matching_partitions(&self, op: Op, lit: u64) -> Vec<usize> {
        (0..self.order.len())
            .filter(|&i| self.stats_of(i).map_or(true, |s| s.can_match(op, lit)))
            .collect()
    }

    /// Decode one partition's rows. Only meant to be called for a partition
    /// [`matching_partitions`](Self::matching_partitions) did not prune.
    #[must_use]
    pub fn scan_partition(&self, partition: usize) -> Vec<u64> {
        let Some(hash) = self.order.get(partition) else {
            return Vec::new();
        };
        let Some(bytes) = self.chunks.get_chunk(hash) else {
            return Vec::new();
        };
        (0..row_count(bytes))
            .map(|r| unpack_u64(bytes, r))
            .collect()
    }

    /// The full pruned predicate scan — the query-path wiring: prune first
    /// ([`matching_partitions`](Self::matching_partitions)), decode and row-test only what
    /// survives. A partition ruled out by stats is never passed to
    /// [`scan_partition`](Self::scan_partition) at all.
    #[must_use]
    pub fn scan_where(&self, op: Op, lit: u64) -> Vec<u64> {
        let mut out = Vec::new();
        for i in self.matching_partitions(op, lit) {
            out.extend(
                self.scan_partition(i)
                    .into_iter()
                    .filter(|&v| op_test(op, v, lit)),
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Force exactly 2-row (16-byte) partitions regardless of content: `min_size == max_size == 16`
    /// means the gear-hash mask branch can never fire before the max-size branch also would, so
    /// every boundary lands deterministically at a 16-byte multiple — no dependence on hash
    /// internals, so the test is stable across any change to the gear table.
    fn build_fixed(values: &[u64]) -> PartitionedColumn {
        PartitionedColumn::build(values, 16, 16, 16)
    }

    #[test]
    fn partitioning_splits_a_column_into_multiple_chunks() {
        let col = build_fixed(&[10, 20, 30, 40, 50, 60]);
        assert_eq!(
            col.partition_count(),
            3,
            "6 rows at 2 rows/partition = 3 partitions"
        );
        assert_eq!(col.scan_partition(0), vec![10, 20]);
        assert_eq!(col.scan_partition(1), vec![30, 40]);
        assert_eq!(col.scan_partition(2), vec![50, 60]);
    }

    #[test]
    fn stats_reflect_the_actual_rows_each_partition_holds() {
        let col = build_fixed(&[10, 20, 30, 40, 50, 60]);
        assert_eq!(
            col.stats_of(0),
            Some(&PartitionStats {
                min: 10,
                max: 20,
                rows: 2
            })
        );
        assert_eq!(
            col.stats_of(1),
            Some(&PartitionStats {
                min: 30,
                max: 40,
                rows: 2
            })
        );
        assert_eq!(
            col.stats_of(2),
            Some(&PartitionStats {
                min: 50,
                max: 60,
                rows: 2
            })
        );
    }

    #[test]
    fn a_single_small_column_is_one_partition_with_correct_stats() {
        // min/avg/max sizes far larger than the data: never a forced cut, one partition.
        let col = PartitionedColumn::build(&[5, 1, 9, 3], 4096, 4096, 4096);
        assert_eq!(col.partition_count(), 1);
        assert_eq!(
            col.stats_of(0),
            Some(&PartitionStats {
                min: 1,
                max: 9,
                rows: 4
            })
        );
    }

    #[test]
    fn equality_pruning_proves_out_of_range_partitions_impossible() {
        let col = build_fixed(&[10, 20, 30, 40, 50, 60]); // partitions: [10,20] [30,40] [50,60]
                                                          // 35 can only live in the middle partition (min 30, max 40) — the other two are PROVEN
                                                          // impossible from stats alone, never scanned.
        assert_eq!(col.matching_partitions(Op::Eq, 35), vec![1]);
        // 100 is outside every partition's range — every partition is pruned, none scanned.
        assert_eq!(col.matching_partitions(Op::Eq, 100), Vec::<usize>::new());
        // 40 is the top edge of partition 1 (inclusive) and cannot appear anywhere else.
        assert_eq!(col.matching_partitions(Op::Eq, 40), vec![1]);
    }

    #[test]
    fn range_pruning_skips_partitions_whose_whole_range_is_on_the_wrong_side() {
        let col = build_fixed(&[10, 20, 30, 40, 50, 60]);
        // Lt 25: only partition 0 (max 20) can hold anything under 25.
        assert_eq!(col.matching_partitions(Op::Lt, 25), vec![0]);
        // Gt 45: only partition 2 (max 60) can hold anything over 45 (partition 1's max is 40).
        assert_eq!(col.matching_partitions(Op::Gt, 45), vec![2]);
    }

    #[test]
    fn scan_where_prunes_then_returns_exactly_the_matching_rows() {
        let col = build_fixed(&[10, 20, 30, 40, 50, 60]);
        assert_eq!(col.scan_where(Op::Eq, 40), vec![40]);
        assert_eq!(col.scan_where(Op::Lt, 25), vec![10, 20]);
        assert_eq!(col.scan_where(Op::Gt, 45), vec![50, 60]);
        assert_eq!(col.scan_where(Op::Eq, 999), Vec::<u64>::new());
    }

    #[test]
    fn not_equal_is_provably_skippable_only_for_a_singleton_partition() {
        let uniform = PartitionStats {
            min: 5,
            max: 5,
            rows: 3,
        };
        assert!(
            !uniform.can_match(Op::Ne, 5),
            "every row is 5, so `!= 5` is provably impossible"
        );
        assert!(
            uniform.can_match(Op::Ne, 6),
            "every row is 5, so `!= 6` cannot be ruled out"
        );

        let spread = PartitionStats {
            min: 5,
            max: 10,
            rows: 4,
        };
        assert!(
            spread.can_match(Op::Ne, 7),
            "a mixed-value partition can never prove `!=` impossible"
        );
    }

    #[test]
    fn row_packing_round_trips_the_same_layout_leans_packcol_uses() {
        let values = [1u64, 2, 3, u64::MAX, 0];
        let bytes = pack_u64(&values);
        assert_eq!(row_count(&bytes), values.len());
        for (i, &v) in values.iter().enumerate() {
            assert_eq!(unpack_u64(&bytes, i), v);
        }
    }
}
