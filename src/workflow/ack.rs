//! The AckManager — Temporal's outstanding-task tracker (`service/matching/ack_manager.go`).
//!
//! It tracks which dispatched tasks are acked and advances the **ack level**: the highest task ID
//! such that every task ≤ it is acked (the contiguous-completed frontier; the cursor persistence can
//! safely resume from). Temporal keeps a `treemap` (red-black tree) keyed by task ID, so `addTask`,
//! `completeTask`, and the `Min()`-loop that advances the level are each **O(log N)** (the advance
//! O(k·log N) for k contiguous acks).
//!
//! But task IDs are CONTIGUOUS (`readLevel++`), so the ack frontier is a **streaming-law rest
//! state** (`Substrate/Collapse`): certify the cursor once, advance it by a coordinate read, never
//! re-search the tree. A ring of acked-flags + a front pointer makes `add`/`complete`/`ack_level`
//! all **O(1)** (amortized — each task is advanced past exactly once). Same answer, no tree.

use std::collections::BTreeMap;

/// **Faithful Temporal** — the treemap ack manager. Each op O(log N); the advance loop O(k·log N).
pub struct AckTreemap {
    outstanding: BTreeMap<i64, bool>, // taskID → acked
    ack_level: i64,
}

impl AckTreemap {
    pub fn new(initial: i64) -> Self {
        Self {
            outstanding: BTreeMap::new(),
            ack_level: initial,
        }
    }
    pub fn add_task(&mut self, task_id: i64) {
        self.outstanding.entry(task_id).or_insert(false); // O(log N)
    }
    /// Mark acked and advance the ack level as far as the contiguous-acked prefix allows.
    pub fn complete_task(&mut self, task_id: i64) -> (i64, i64) {
        match self.outstanding.get(&task_id) {
            None => return (self.ack_level, 0),
            Some(&true) => return (self.ack_level, 0),
            Some(&false) => {}
        }
        self.outstanding.insert(task_id, true); // O(log N)
        let mut acked = 0;
        loop {
            // Min() then maybe Remove() — each O(log N)
            match self.outstanding.iter().next() {
                Some((&min, &true)) => {
                    self.ack_level = min;
                    self.outstanding.remove(&min);
                    acked += 1;
                }
                _ => break,
            }
        }
        (self.ack_level, acked)
    }
    pub fn ack_level(&self) -> i64 {
        self.ack_level
    }
}

/// **The collapse** — the ack frontier as a ring (the streaming-law rest state). `base` is the ID of
/// `ring[front]`; the ack level is `base + front - 1`. Contiguous IDs ⇒ O(1) everywhere; the front
/// advances past each task exactly once over the manager's life (amortized O(1) per complete).
pub struct AckRing {
    acked: Vec<bool>, // acked[i] ⇔ task (base+i) is acked; present iff i < len
    base: i64,        // ID of acked[0]
    front: usize,     // index of the lowest un-acked task; ack_level = base + front - 1
    ack_level: i64,
}

impl AckRing {
    pub fn new(initial: i64) -> Self {
        Self {
            acked: Vec::new(),
            base: initial + 1,
            front: 0,
            ack_level: initial,
        }
    }
    #[inline]
    pub fn add_task(&mut self, task_id: i64) {
        // contiguous fast path: task_id == base + len
        let idx = (task_id - self.base) as usize;
        if idx >= self.acked.len() {
            self.acked.resize(idx + 1, false); // amortized O(1) (geometric growth)
        }
        // (a re-add of an already-acked slot is a no-op, matching the treemap's `or_insert`)
    }
    #[inline]
    pub fn complete_task(&mut self, task_id: i64) -> (i64, i64) {
        let idx = task_id - self.base;
        if idx < self.front as i64 || idx >= self.acked.len() as i64 {
            return (self.ack_level, 0); // already past the frontier, or never added
        }
        let idx = idx as usize;
        if self.acked[idx] {
            return (self.ack_level, 0);
        }
        self.acked[idx] = true;
        // advance the frontier past contiguous acks — each slot advanced exactly once, ever
        let mut acked = 0;
        while self.front < self.acked.len() && self.acked[self.front] {
            self.ack_level = self.base + self.front as i64;
            self.front += 1;
            acked += 1;
        }
        (self.ack_level, acked)
    }
    #[inline]
    pub fn ack_level(&self) -> i64 {
        self.ack_level
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_matches_treemap() {
        // same task stream, completed in the same (shuffled) order → same ack level, every step
        let order = [3i64, 1, 0, 2, 6, 4, 5, 9, 7, 8];
        let mut tm = AckTreemap::new(-1);
        let mut rg = AckRing::new(-1);
        for i in 0..10 {
            tm.add_task(i);
            rg.add_task(i);
        }
        for &id in &order {
            let a = tm.complete_task(id);
            let b = rg.complete_task(id);
            assert_eq!(a.0, b.0, "ack level after completing {id}");
            assert_eq!(tm.ack_level(), rg.ack_level());
        }
        assert_eq!(rg.ack_level(), 9);
    }
}
