//! The scheduled (timer) queue — Temporal's `service/history/queues/memory_scheduled_queue.go` and
//! every workflow/activity timer: tasks carry a fire-time; the processor fires those due, in order.
//! Temporal uses a **binary heap** by visibility time (`Add` O(log N), fire the due prefix O(k·log N)).
//!
//! THE HONEST FINDING (this one's a subtraction, not a collapse): the heap is **already the floor**
//! for low–moderate N. A binary heap is a single flat, cache-friendly array; replacing it with a
//! bucketed wheel only wins asymptotically and is *worse overall* at the timer counts most workflows
//! run (it pays per-slot allocation + slot-array setup the heap doesn't). So we DON'T collapse it —
//! Axiom XXII: don't grow structure where the floor is reached; Temporal got this one right.
//!
//! The collapse pays off where Temporal reached for a TREE or a SCAN it didn't need — the treemap
//! `AckManager` (→ the flat ring in `ack.rs`, 21.5× even at N=1000) and `findMatch`'s O(d·n) scan
//! (→ the GET in `lib.rs`). Those are strict wins at *every* N. The only thing that beats the heap
//! at all N for the timer is a hierarchical timing wheel (Linux/Kafka) — the production answer at
//! million-timer scale, and a separate, deliberate choice, not a forced collapse. Left unbuilt.

use std::collections::BinaryHeap;

/// Temporal's min-heap scheduled queue. `add` O(log N); `fire_due` O(k·log N) for k fired. This IS
/// the floor — see the module note.
#[derive(Default)]
pub struct TimerHeap {
    heap: BinaryHeap<std::cmp::Reverse<(i64, u64)>>, // (fire_time, seq), min-heap via Reverse
}

impl TimerHeap {
    pub fn new() -> Self {
        Self::default()
    }
    #[inline]
    pub fn add(&mut self, fire_time: i64, seq: u64) {
        self.heap.push(std::cmp::Reverse((fire_time, seq)));
    }
    /// Pop and return every task due at `now` (fire_time ≤ now), in time order.
    pub fn fire_due(&mut self, now: i64, out: &mut Vec<u64>) {
        while let Some(&std::cmp::Reverse((t, _))) = self.heap.peek() {
            if t > now {
                break;
            }
            let std::cmp::Reverse((_, seq)) = self.heap.pop().unwrap();
            out.push(seq);
        }
    }
    pub fn len(&self) -> usize {
        self.heap.len()
    }
    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }
}
