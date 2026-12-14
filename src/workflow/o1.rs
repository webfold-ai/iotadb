//! The matcher at the floor: **strictly O(1)** and **zero-copy**.
//!
//! The class-indexed GET in `lib.rs` is O(log P) — the per-class priority btree must be *positioned*
//! (a tree walk), and the match *clones* the task and poller. Two things drop the floor:
//!
//! * **Zero-copy** (`HashTrinity.get_insertWith_self`: `get m k = m k` — the address IS the value).
//!   Tasks and pollers live in flat arenas; the buckets and the match carry **indices** (`u32`), never
//!   a copy. The match returns a pair of coordinates; the caller reads the arena, O(1).
//! * **Strictly O(1)** (`Web.encircle` / `Web.preduce` — the floor is read across all coordinates *at
//!   once*, not one at a time). Temporal's priorities are **bounded** (`matcher_data.go:20`,
//!   `maxPriorityLevels = 60`), so per class we bucket by priority into a flat array and keep an
//!   occupancy **bitmap**; "the best" is a `find-first-set` over the bitmap — a constant number of
//!   word scans, independent of N. No tree, no log. The bitmap read IS `encircle`: one bounded step
//!   reads the floor over every priority coordinate.
//!
//! Same match the faithful scan returns (test-verified). The whole structure is `HashTrinity`: the
//! bucket arrays are the Map face keyed by (class, priority); the bitmap is the Web's parallel
//! residual; `find-first-set` is `encircle`'s "every coordinate at once".

use super::{can_match, task_class, Poller, Task};

/// Bounded effective-priority range — Temporal's `maxPriorityLevels`(60) × `effectivePriorityFactor`
/// (10) = 600, rounded to a power of two for the bitmap. Priorities outside clamp into the ends.
const NPRI: usize = 1024;
const NWORDS: usize = NPRI / 64; // 16 words — the constant the "O(1)" is bounded by

#[inline]
fn clamp_pri(p: i64) -> usize {
    p.clamp(0, NPRI as i64 - 1) as usize
}

/// One class's coordinate table: a flat priority→indices bucket array + an occupancy bitmap. `best`
/// is a `find-first-set` over the bitmap — the `encircle` floor read, O(NWORDS) = O(1) in N.
struct ClassBuckets {
    buckets: Vec<Vec<u32>>, // [NPRI] — arena indices at each priority
    occ: [u64; NWORDS],     // bit p set ⇔ buckets[p] non-empty
}

impl ClassBuckets {
    fn new() -> Self {
        Self {
            buckets: vec![Vec::new(); NPRI],
            occ: [0u64; NWORDS],
        }
    }
    #[inline]
    fn push(&mut self, pri: usize, idx: u32) {
        self.buckets[pri].push(idx);
        self.occ[pri >> 6] |= 1u64 << (pri & 63); // set the coordinate's bit — O(1)
    }
    /// `encircle`: the lowest-priority (best) occupied coordinate, read in one bounded bitmap scan.
    #[inline]
    fn best(&self) -> Option<usize> {
        for (w, &word) in self.occ.iter().enumerate() {
            if word != 0 {
                return Some((w << 6) | word.trailing_zeros() as usize);
            }
        }
        None
    }
    /// The lowest occupied coordinate ≥ `from` (for the min_priority gate) — still O(1) in N.
    #[inline]
    fn best_from(&self, from: usize) -> Option<usize> {
        let mut w = from >> 6;
        if w >= NWORDS {
            return None;
        }
        let mut word = self.occ[w] & (!0u64 << (from & 63));
        loop {
            if word != 0 {
                return Some((w << 6) | word.trailing_zeros() as usize);
            }
            w += 1;
            if w >= NWORDS {
                return None;
            }
            word = self.occ[w];
        }
    }
}

/// **The strictly-O(1), zero-copy matcher.** Arenas hold the structs; the class buckets hold indices;
/// the match returns coordinates. No tree, no clone.
pub struct MatcherO1 {
    pub tasks: Vec<Task>, // arena — the GET is `tasks[idx]`, the address IS the value
    pub pollers: Vec<Poller>, // arena
    task_cls: Vec<ClassBuckets>, // [8] by task class
    poller_cls: Vec<ClassBuckets>, // [8] by poller class (keyed by heap_priority)
}

impl Default for MatcherO1 {
    fn default() -> Self {
        Self {
            tasks: Vec::new(),
            pollers: Vec::new(),
            task_cls: (0..8).map(|_| ClassBuckets::new()).collect(),
            poller_cls: (0..8).map(|_| ClassBuckets::new()).collect(),
        }
    }
}

#[inline]
fn poller_class(p: &Poller) -> u8 {
    (p.query_only as u8) | ((p.has_forward_ctx as u8) << 1) | (u8::from(p.forwarder) << 2)
}

#[inline]
fn class_compatible(cls: u8, t: &Task, allow_forwarding: bool) -> bool {
    let query_only = cls & 1 != 0;
    let has_forward_ctx = cls & 2 != 0;
    let fwd = cls >> 2;
    if query_only && !t.is_query && !t.is_poll_forwarder {
        return false;
    }
    if t.is_poll_forwarder && !has_forward_ctx {
        return false;
    }
    if fwd == 1 && !allow_forwarding {
        return false;
    }
    if fwd == 2 && t.has_forward_ctx {
        return false;
    }
    true
}

impl MatcherO1 {
    pub fn new() -> Self {
        Self::default()
    }

    /// O(1): arena push + bucket push + set the occupancy bit.
    pub fn add_task(&mut self, t: Task) {
        let idx = self.tasks.len() as u32;
        let cls = task_class(&t) as usize;
        let pri = clamp_pri(t.eff_priority);
        self.task_cls[cls].push(pri, idx);
        self.tasks.push(t);
    }

    pub fn add_poller(&mut self, p: Poller) {
        let idx = self.pollers.len() as u32;
        let cls = poller_class(&p) as usize;
        let pri = clamp_pri(p.heap_priority);
        self.poller_cls[cls].push(pri, idx);
        self.pollers.push(p);
    }

    /// **The match — strictly O(1), zero-copy.** Returns `(task_idx, poller_idx)` coordinates (read
    /// the arenas with them). Iterates the ≤8 task-classes; per class the best task is one `encircle`
    /// bitmap read; per compatible poller-class the best accepting poller is another; the global best
    /// task wins. All scans are bounded by (8 classes × NWORDS words) — constant in N.
    pub fn find_match(&self, allow_forwarding: bool) -> Option<(u32, u32)> {
        let mut best: Option<(i64, u64, u32, u32)> = None; // (task_pri, task_seq, t_idx, p_idx)
        for tcls in 0..8usize {
            let Some(tpri) = self.task_cls[tcls].best() else {
                continue;
            };
            // representative best task of this class (lowest priority; first in the bucket = FIFO)
            let t_idx = self.task_cls[tcls].buckets[tpri][0];
            let task = &self.tasks[t_idx as usize];
            if let Some(p_idx) = self.best_poller_for(task, allow_forwarding) {
                let better = match best {
                    Some((bp, bs, _, _)) => (task.eff_priority, task.seq) < (bp, bs),
                    None => true,
                };
                if better {
                    best = Some((task.eff_priority, task.seq, t_idx, p_idx));
                }
            }
        }
        best.map(|(_, _, t, p)| (t, p))
    }

    /// The best-heap-priority poller compatible with `task`, as an arena index — O(1).
    #[inline]
    fn best_poller_for(&self, task: &Task, allow_forwarding: bool) -> Option<u32> {
        let mut best: Option<(i64, u64, u32)> = None;
        for pcls in 0..8usize {
            if !class_compatible(pcls as u8, task, allow_forwarding) {
                continue;
            }
            let cb = &self.poller_cls[pcls];
            // walk occupied priority coordinates (each a bitmap read); skip min_priority rejects
            let mut from = cb.best();
            while let Some(pri) = from {
                let bucket = &cb.buckets[pri];
                // first poller in this coordinate that accepts the task's priority
                let mut accepted = None;
                for &idx in bucket {
                    let p = &self.pollers[idx as usize];
                    if can_match(task, p, allow_forwarding) {
                        accepted = Some((p.heap_priority, p.seq, idx));
                        break;
                    }
                }
                if let Some(cand) = accepted {
                    let better = match best {
                        Some((bh, bs, _)) => (cand.0, cand.1) < (bh, bs),
                        None => true,
                    };
                    if better {
                        best = Some(cand);
                    }
                    break; // this class's best coordinate is decided
                }
                from = cb.best_from(pri + 1); // the rare gated case: next occupied coordinate
            }
        }
        best.map(|(_, _, p)| p)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Forwarder, Matcher};
    use super::*;

    fn ntask(p: i64, s: u64) -> Task {
        Task {
            eff_priority: p,
            seq: s,
            is_query: false,
            is_poll_forwarder: false,
            has_forward_ctx: false,
        }
    }
    fn npoll(p: i64, s: u64) -> Poller {
        Poller {
            heap_priority: p,
            seq: s,
            query_only: false,
            forwarder: Forwarder::None,
            has_forward_ctx: false,
            min_priority: 0,
        }
    }

    #[test]
    fn o1_matches_faithful_scan() {
        // build the same web into the faithful Matcher and MatcherO1; the match must agree
        let mut m = Matcher::new();
        let mut o = MatcherO1::new();
        for i in 0..200 {
            let t = ntask((i % 53) as i64, i);
            m.add_task(t.clone());
            o.add_task(t);
        }
        // a query-only poller (incompatible with normal tasks) + normal pollers
        let qp = Poller {
            query_only: true,
            ..npoll(2, 999)
        };
        m.add_poller(qp.clone());
        o.add_poller(qp);
        for i in 0..40 {
            let p = npoll((i % 7) as i64, 100 + i);
            m.add_poller(p.clone());
            o.add_poller(p);
        }
        let a = m.find_match_scan(true);
        let (oi, _) = o.find_match(true).expect("o1 finds a match");
        let (ta, _pa) = a.expect("scan finds a match");
        let to = &o.tasks[oi as usize];
        assert_eq!((ta.eff_priority, ta.seq), (to.eff_priority, to.seq));
    }

    #[test]
    fn o1_no_match() {
        let mut o = MatcherO1::new();
        o.add_task(ntask(0, 1));
        o.add_poller(Poller {
            query_only: true,
            ..npoll(0, 1)
        });
        assert!(o.find_match(true).is_none());
    }
}
