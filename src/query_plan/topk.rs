//! The top-k heap. SeekStorm's `MinHeap`: a bounded min-heap that keeps the k best candidates.
//! Ordering is the exhaustive scorer's: higher score first, ties to the lower doc id.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

/// A candidate in the top-k heap. `Greater` is better: higher score, then lower doc id.
#[derive(Clone, Copy, Debug)]
pub(super) struct Ranked {
    score: f32,
    doc: u64,
}

impl PartialEq for Ranked {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Ranked {}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Ranked {
    fn cmp(&self, o: &Self) -> Ordering {
        self.score.total_cmp(&o.score).then(o.doc.cmp(&self.doc))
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
    /// The score a candidate must beat or tie to matter, once the heap is full.
    pub(super) fn threshold(&self) -> Option<f32> {
        (self.k > 0 && self.heap.len() >= self.k)
            .then(|| self.heap.peek().map_or(f32::MIN, |r| r.0.score))
    }
    pub(super) fn offer(&mut self, doc: u64, score: f32) {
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
    pub(super) fn into_sorted(self) -> Vec<(u64, f32)> {
        let mut v: Vec<Ranked> = self.heap.into_iter().map(|r| r.0).collect();
        v.sort_by(|a, b| b.cmp(a));
        v.into_iter().map(|r| (r.doc, r.score)).collect()
    }
}
