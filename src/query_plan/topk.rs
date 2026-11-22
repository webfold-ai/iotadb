//! The top-k heap. SeekStorm's `MinHeap`: a bounded min-heap that keeps the k best candidates.
//!
//! Scores are fixed-point integers, so the order is total and exact: higher score first, ties to the
//! lower doc id. That is what lets shards each keep a top-k and merge them with no loss.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

/// A candidate. `Greater` is better.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ranked {
    pub(super) score: i64,
    pub(super) doc: u64,
}

impl PartialOrd for Ranked {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Ranked {
    fn cmp(&self, o: &Self) -> Ordering {
        self.score.cmp(&o.score).then(o.doc.cmp(&self.doc))
    }
}

pub(super) struct TopK {
    k: usize,
    heap: BinaryHeap<Reverse<Ranked>>,
}

impl TopK {
    pub(super) fn new(k: usize) -> Self {
        Self {
            k,
            heap: BinaryHeap::with_capacity(k.min(4096) + 1),
        }
    }

    /// The k-th best score once the heap is full: a candidate must reach it to matter.
    pub(super) fn threshold(&self) -> Option<i64> {
        (self.k > 0 && self.heap.len() >= self.k)
            .then(|| self.heap.peek().map_or(i64::MIN, |r| r.0.score))
    }

    pub(super) fn offer(&mut self, doc: u64, score: i64) {
        if self.k == 0 {
            return;
        }
        let r = Ranked { score, doc };
        if self.heap.len() < self.k {
            self.heap.push(Reverse(r));
        } else if self.heap.peek().is_some_and(|w| r > w.0) {
            self.heap.pop();
            self.heap.push(Reverse(r));
        }
    }

    pub(super) fn into_sorted(self) -> Vec<(u64, i64)> {
        let mut v: Vec<Ranked> = self.heap.into_iter().map(|r| r.0).collect();
        v.sort_by(|a, b| b.cmp(a));
        v.into_iter().map(|r| (r.doc, r.score)).collect()
    }
}
