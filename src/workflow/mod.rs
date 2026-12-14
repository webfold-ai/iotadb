//! IotaDB workflow matching and replay, re-derived from Temporal's `.s`.
//!
//! Reading Temporal's `.s` (via `iota adapt`): the matcher is ~83% Go ceremony (locking, receivers,
//! error plumbing); the irreducible essence is the match itself. And that essence collapses:
//! `matcher_data.go::findMatch` is **O(d·n)** — `tree.Scan` over every backlog task × the poller
//! heap, with the devs' own `TODO(pri): optimize so it's not O(d*n) worst case`. The match
//! constraints (lines 439–456) are a **`CellLaw`** (`UniversalThreat.lean §2`): a task↔poller pair
//! is a *wire*, matching = the contact intertwines, an incompatible pair is *friction*. Index the
//! pollers by their match-class and the match becomes a **HashTrinity GET** — O(log P), not O(d·n).
//! The O(d·n) scan is itself a complexity-DoS friction (an attacker filling the backlog).
//!
//! The core is pure logic — no I/O, no allocation in the hot path beyond the indices: wasm /
//! embedded safe. Persistence is the IotaDB KV log; this module is the workflow
//! feature of [`crate::iotadb`], not a separate persistence crate.

// Core is pure logic (no I/O, no globals) — wasm/embedded safe; `no_std` is a trivial follow-on
// (swap these to `alloc::collections` + a u8-keyed table). std for the first build + benchmark.
use std::collections::{BTreeMap, HashMap};

pub mod ack;
pub mod api;
pub mod engine;
pub mod o1;
pub mod replay;
pub mod store;
pub mod timer;

pub use api::Service;
pub use engine::{Command, WorkflowExecution};

/// Temporal's `effectivePriorityFactor` (matcher_data.go:21) — priority levels × this leave room
/// for intermediate levels; a poller's `minPriority` is a numeric max.
pub const EFFECTIVE_PRIORITY_FACTOR: i64 = 10;

// ─────────────────────────────────────────────────────────────────────────────
// §1. THE HASHTRINITY IN RUST (HashTrinityCore.hashmap_trinity)
// ─────────────────────────────────────────────────────────────────────────────

/// One structure (the table), one operation (`insert_with`) — the merge `f` is the only freedom
/// (`HashTrinityCore.merge_is_the_only_freedom`). The four standard merges are the four faces:
///   * **NB (Set)**  `|_, old| old`            — presence (idempotent)
///   * **B  (Map)**  `|new, _| new`            — replace (last write)
///   * **B/U (Accum)** `|new, old| new + old`  — count (the suffix filtration)
///   * **4th (Graph)** `|new, old| concat`     — adjacency
///
/// `get m k = m k` is O(1). The matcher's poller index is the **Map** face; the priority order
/// within a class is the **B/U accumulator** (a sorted multiset).
#[inline]
pub fn insert_with<K: std::cmp::Eq + std::hash::Hash, V>(
    m: &mut HashMap<K, V>,
    k: K,
    v: V,
    f: impl FnOnce(V, V) -> V,
) {
    match m.remove(&k) {
        Some(old) => {
            m.insert(k, f(v, old));
        }
        None => {
            m.insert(k, v);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// §2. THE WIRE — task and poller, and the CellLaw between them
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Forwarder {
    None,
    Parent,
    Validator,
}

#[derive(Clone, Debug)]
pub struct Task {
    pub eff_priority: i64, // lower number = higher priority (scanned first)
    pub seq: u64,          // FIFO tiebreak — the strict total order (matcher_data.go:140)
    pub is_query: bool,
    pub is_poll_forwarder: bool,
    pub has_forward_ctx: bool,
}

#[derive(Clone, Debug)]
pub struct Poller {
    pub heap_priority: i64, // pollerPQ order — lower = matched first (local polls before forwarders)
    pub seq: u64,
    pub query_only: bool,
    pub forwarder: Forwarder,
    pub has_forward_ctx: bool,
    pub min_priority: i64, // 0 = no limit; else the numeric-max priority accepted
}

/// **The match law — the per-cell `CellLaw`** (`UniversalThreat.lean §2`): a `(task, poller)` pair
/// intertwines iff every clause holds. Faithful to `findMatch` lines 439–456 — a violation of any
/// clause is friction at the cell (an incompatible match). `min_priority` is the only *per-poller*
/// clause; the rest are *per-class* (decided by the poller's class alone).
#[inline]
pub fn can_match(t: &Task, p: &Poller, allow_forwarding: bool) -> bool {
    if p.query_only && !t.is_query && !t.is_poll_forwarder {
        return false; // query-only poll matches only query (or a poll forwarder)
    }
    if t.is_poll_forwarder && !p.has_forward_ctx {
        return false; // poll forwarder matches only polls with a forwardCtx
    }
    if p.forwarder == Forwarder::Parent && !allow_forwarding {
        return false; // task forwarder matches only when forwarding is allowed
    }
    if p.forwarder == Forwarder::Validator && t.has_forward_ctx {
        return false; // validator (root) matches only local backlog tasks
    }
    if p.min_priority > 0 && t.eff_priority > EFFECTIVE_PRIORITY_FACTOR * p.min_priority {
        return false; // priority gate
    }
    true
}

/// The per-class key — everything in `can_match` *except* `min_priority` is decided by the poller's
/// class alone, so the class is the HashTrinity key. 8 classes max (3 bits), a constant.
#[inline]
fn poller_class(p: &Poller) -> u8 {
    (p.query_only as u8) | ((p.has_forward_ctx as u8) << 1) | ((p.forwarder as u8) << 2)
}

impl Forwarder {
    #[inline]
    fn as_u8(self) -> u8 {
        match self {
            Forwarder::None => 0,
            Forwarder::Parent => 1,
            Forwarder::Validator => 2,
        }
    }
}
// allow `(p.forwarder as u8)` in poller_class
impl From<Forwarder> for u8 {
    fn from(f: Forwarder) -> u8 {
        f.as_u8()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// §3. THE MATCHER — the scan (Temporal) and the GET (the collapse)
// ─────────────────────────────────────────────────────────────────────────────

/// The matcher state. Tasks ordered by (priority, seq); pollers in BOTH a flat list (for the
/// faithful scan baseline) and the **class index** (the HashTrinity Map face → a per-class btree by
/// heap-priority — the GET path).
#[derive(Default)]
pub struct Matcher {
    pub tasks: BTreeMap<(i64, u64), Task>,
    pub pollers: Vec<Poller>, // the scan baseline (Temporal's heap, flattened)
    index: HashMap<u8, BTreeMap<(i64, u64), Poller>>, // poller class → (heap_priority, seq) → poller
    task_index: HashMap<u8, BTreeMap<(i64, u64), Task>>, // task class → (priority, seq) → task
}

/// The task's class — everything in `can_match` decided by the task's attributes. Within a class the
/// CellLaw is identical, and `min_priority` is monotone in priority (better priority ⇒ more
/// acceptable), so the class's best-priority task represents it: if IT has no compatible poller, no
/// task in the class does. That's what collapses the backlog walk to an O(1)-in-T class join.
#[inline]
pub fn task_class(t: &Task) -> u8 {
    (t.is_query as u8) | ((t.is_poll_forwarder as u8) << 1) | ((t.has_forward_ctx as u8) << 2)
}

impl Matcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_task(&mut self, t: Task) {
        let cls = task_class(&t);
        insert_with(
            &mut self.task_index,
            cls,
            BTreeMap::new(),
            |new, mut old| {
                old.extend(new);
                old
            },
        );
        self.task_index
            .get_mut(&cls)
            .unwrap()
            .insert((t.eff_priority, t.seq), t.clone());
        self.tasks.insert((t.eff_priority, t.seq), t);
    }

    pub fn add_poller(&mut self, p: Poller) {
        self.pollers.push(p.clone());
        let cls = poller_class(&p);
        // the HashTrinity Map face: the class table; within it the B/U-ordered priority btree.
        insert_with(&mut self.index, cls, BTreeMap::new(), |new, mut old| {
            old.extend(new);
            old
        });
        self.index
            .get_mut(&cls)
            .unwrap()
            .insert((p.heap_priority, p.seq), p);
    }

    /// **Temporal's `findMatch` — O(d·n).** Scan backlog tasks in priority order; for each, scan
    /// EVERY poller to find a compatible one; return the first task that matches. Faithful to
    /// matcher_data.go:429–479 (`tree.Scan` × the poller loop).
    pub fn find_match_scan(&self, allow_forwarding: bool) -> Option<(Task, Poller)> {
        for task in self.tasks.values() {
            // the best-priority compatible poller for this task — the full O(P) scan over the heap
            let mut best: Option<&Poller> = None;
            for poller in &self.pollers {
                if can_match(task, poller, allow_forwarding) {
                    match best {
                        Some(b)
                            if (b.heap_priority, b.seq) <= (poller.heap_priority, poller.seq) => {}
                        _ => best = Some(poller),
                    }
                }
            }
            if let Some(p) = best {
                return Some((task.clone(), p.clone())); // first task with a match (priority order)
            }
        }
        None
    }

    /// **The collapse — the HashTrinity GET, O(log P) common case.** For each task (best first), GET
    /// its best compatible poller via the class index — enumerate the (constant) compatible classes,
    /// take the front of each class's priority btree, skipping only `min_priority` rejects. No scan of
    /// the whole poller set; no scan of the whole backlog when the best task matches.
    pub fn find_match_get(&self, allow_forwarding: bool) -> Option<(Task, Poller)> {
        // join over the ≤8 task-classes × ≤8 poller-classes (the CellLaw bipartite graph): for each
        // task-class peek its best task (O(log)), GET its best poller (O(log P)); the global best
        // wins. O(1) in the backlog T — the whole-queue scan never runs.
        let mut best: Option<(Task, Poller)> = None;
        for tree in self.task_index.values() {
            if let Some((_, task)) = tree.iter().next() {
                if let Some(p) = self.best_poller_for(task, allow_forwarding) {
                    let better = match &best {
                        Some((bt, _)) => (task.eff_priority, task.seq) < (bt.eff_priority, bt.seq),
                        None => true,
                    };
                    if better {
                        best = Some((task.clone(), p));
                    }
                }
            }
        }
        best
    }

    /// The GET: the best-heap-priority poller compatible with `task`, across the compatible classes.
    fn best_poller_for(&self, task: &Task, allow_forwarding: bool) -> Option<Poller> {
        let mut best: Option<Poller> = None;
        for cls in 0u8..8 {
            // is this class compatible with the task at the class level? (everything but min_priority)
            if !class_compatible(cls, task, allow_forwarding) {
                continue;
            }
            if let Some(tree) = self.index.get(&cls) {
                // front of the btree = best heap-priority; skip only min_priority rejects
                for poller in tree.values() {
                    if poller.min_priority > 0
                        && task.eff_priority > EFFECTIVE_PRIORITY_FACTOR * poller.min_priority
                    {
                        continue; // priority-gated; the next poller in this class may accept
                    }
                    match &best {
                        Some(b)
                            if (b.heap_priority, b.seq) <= (poller.heap_priority, poller.seq) => {}
                        _ => best = Some(poller.clone()),
                    }
                    break; // first accepting poller in this class is the class's best
                }
            }
        }
        best
    }

    /// Remove a matched task (and the poller is consumed) — the post-match update.
    pub fn remove_task(&mut self, eff_priority: i64, seq: u64) {
        if let Some(t) = self.tasks.remove(&(eff_priority, seq)) {
            if let Some(tree) = self.task_index.get_mut(&task_class(&t)) {
                tree.remove(&(eff_priority, seq));
            }
        }
    }

    pub fn remove_poller(&mut self, p: &Poller) {
        let cls = poller_class(p);
        if let Some(tree) = self.index.get_mut(&cls) {
            tree.remove(&(p.heap_priority, p.seq));
        }
        self.pollers
            .retain(|q| !(q.heap_priority == p.heap_priority && q.seq == p.seq));
    }
}

/// Class-level compatibility (everything in `can_match` decided by the poller's class alone) — lets
/// the GET enumerate only compatible classes. Mirrors `can_match` minus `min_priority`.
#[inline]
fn class_compatible(cls: u8, t: &Task, allow_forwarding: bool) -> bool {
    let query_only = cls & 1 != 0;
    let has_forward_ctx = cls & 2 != 0;
    let forwarder = match cls >> 2 {
        0 => Forwarder::None,
        1 => Forwarder::Parent,
        _ => Forwarder::Validator,
    };
    if query_only && !t.is_query && !t.is_poll_forwarder {
        return false;
    }
    if t.is_poll_forwarder && !has_forward_ctx {
        return false;
    }
    if forwarder == Forwarder::Parent && !allow_forwarding {
        return false;
    }
    if forwarder == Forwarder::Validator && t.has_forward_ctx {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normal_task(pri: i64, seq: u64) -> Task {
        Task {
            eff_priority: pri,
            seq,
            is_query: false,
            is_poll_forwarder: false,
            has_forward_ctx: false,
        }
    }
    fn normal_poller(pri: i64, seq: u64) -> Poller {
        Poller {
            heap_priority: pri,
            seq,
            query_only: false,
            forwarder: Forwarder::None,
            has_forward_ctx: false,
            min_priority: 0,
        }
    }

    #[test]
    fn scan_and_get_agree() {
        // random-ish mix; the collapse must return the SAME match as the faithful scan
        let mut m = Matcher::new();
        for i in 0..50 {
            m.add_task(normal_task((i % 7) as i64, i));
        }
        m.add_poller(Poller {
            query_only: true,
            ..normal_poller(5, 100)
        });
        for i in 0..10 {
            m.add_poller(normal_poller((i % 3) as i64, 200 + i));
        }
        let a = m.find_match_scan(true);
        let b = m.find_match_get(true);
        assert_eq!(a.is_some(), b.is_some());
        let (ta, pa) = a.unwrap();
        let (tb, pb) = b.unwrap();
        assert_eq!((ta.eff_priority, ta.seq), (tb.eff_priority, tb.seq));
        assert_eq!((pa.heap_priority, pa.seq), (pb.heap_priority, pb.seq));
    }

    #[test]
    fn best_priority_task_across_classes_agrees() {
        // the globally-highest-priority task with a match must be returned, even when the very best
        // task (a query) has no compatible poller and a lower-priority normal task does.
        let mut m = Matcher::new();
        m.add_task(normal_task(0, 1)); // best priority, normal — but only query-only pollers exist
        m.add_task(Task {
            is_query: true,
            ..normal_task(3, 2)
        }); // lower priority, a query
        for i in 0..200 {
            m.add_poller(Poller {
                query_only: true,
                ..normal_poller((i % 5) as i64, i)
            }); // ALL query-only
        }
        let a = m.find_match_scan(true);
        let b = m.find_match_get(true);
        assert_eq!(a.is_some(), b.is_some());
        let (ta, _) = a.unwrap();
        let (tb, _) = b.unwrap();
        assert_eq!((ta.eff_priority, ta.seq), (tb.eff_priority, tb.seq)); // both pick the query task
        assert_eq!(tb.eff_priority, 3); // the best (normal) task can't match; the query task does
    }

    #[test]
    fn query_only_law() {
        let mut m = Matcher::new();
        m.add_task(normal_task(0, 1)); // not a query
        m.add_poller(Poller {
            query_only: true,
            ..normal_poller(0, 1)
        });
        assert!(m.find_match_get(true).is_none()); // query-only poll can't take a normal task
        assert_eq!(
            m.find_match_scan(true).is_none(),
            m.find_match_get(true).is_none()
        );
    }
}
