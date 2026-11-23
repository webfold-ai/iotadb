//! Claim ledger and a link-prediction baseline, as a thin layer over memoryfold's existing records.
//!
//! memoryfold already keeps what a claim ledger needs: an fsynced append-only journal with global ids, a recorded
//! ADD / SUPERSEDE / NOOP decision per record (history is never rewritten), a session and turn coordinate, a
//! `source_id`, entities, and key/value `metadata`. This module adds only two small things on top of that, with no change to
//! the store:
//!
//! 1. [`Status`] and [`promote`]: the four-state promotion rule (suggested, supported, tested, established). Evidence
//!    moves a claim at most one step, and an agent's own conclusion never moves it.
//! 2. [`LinkIndex`]: counts of `(subject, relation) -> object` in a hashtrinity `Table`, folded in time order, merged and
//!    removed exactly by integer addition, with a time-split evaluation against a frequency baseline. It is the plain
//!    count baseline that any learned hypothesis predictor has to beat on triples that were not seen in training.
//!
//! A claim is stored as an ordinary [`crate::memory::MemoryRecord`] whose metadata carries the keys in [`keys`]; [`triple_from_metadata`]
//! reads them back. The module depends only on hashtrinity and std, so it can be tested without the rest of the crate.

use wirefold::Table;

/// Metadata keys that make a memory record a claim.
pub mod keys {
    pub const SUBJECT: &str = "claim.subject";
    pub const RELATION: &str = "claim.relation";
    pub const OBJECT: &str = "claim.object";
    /// Valid time of the assertion (when it was true or published), as an integer such as a year or an epoch day.
    pub const VALID_TIME: &str = "claim.valid_time";
    /// `suggested | supported | tested | established`.
    pub const STATUS: &str = "claim.status";
    /// Who produced the evidence: `source | agent | run | replication`.
    pub const EVIDENCE: &str = "claim.evidence";
    /// Id of the first record of the claim (the claim id); every superseding record repeats it.
    pub const ROOT: &str = "claim.root";
    /// Id of the record this one supersedes.
    pub const PREV: &str = "claim.prev";
    /// Evidence history, `;`-joined, see [`super::Evidence::encode`]. The status is always recomputed from this.
    pub const LOG: &str = "claim.log";
}

/// True for any metadata key in the claim namespace. The generic record path refuses these.
#[must_use]
pub fn is_claim_key(k: &str) -> bool {
    k.starts_with("claim.")
}

/// How far a claim has been established. Ordered: `Suggested < Supported < Tested < Established`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Status {
    /// A predictor or an agent proposed it.
    Suggested,
    /// A source passage states it, in context.
    Supported,
    /// An experiment ran with a stated baseline and controls.
    Tested,
    /// Independently reproduced.
    Established,
}

impl Status {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Status::Suggested => "suggested",
            Status::Supported => "supported",
            Status::Tested => "tested",
            Status::Established => "established",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Status> {
        Some(match s {
            "suggested" => Status::Suggested,
            "supported" => Status::Supported,
            "tested" => Status::Tested,
            "established" => Status::Established,
            _ => return None,
        })
    }

    fn up(self) -> Status {
        match self {
            Status::Suggested => Status::Supported,
            Status::Supported => Status::Tested,
            Status::Tested | Status::Established => Status::Established,
        }
    }

    fn down(self) -> Status {
        match self {
            Status::Suggested | Status::Supported => Status::Suggested,
            Status::Tested => Status::Supported,
            Status::Established => Status::Tested,
        }
    }
}

/// One piece of evidence about a claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Evidence {
    /// An agent concluded it. Never moves a claim: agent memory is not evidence.
    AgentConclusion,
    /// A source passage was found. Counts only if it states the claim in its own context.
    Source { in_context: bool },
    /// An experiment record. Counts only with a baseline and controls.
    Run { baseline: bool, controls: bool },
    /// An independent reproduction.
    Replication,
    /// A source or run that contradicts the claim.
    Contradiction,
}

/// The promotion rule. One step at a time, and only the evidence that matches the current state counts:
/// `Suggested` rises on an in-context source, `Supported` on a run with baseline and controls, `Tested` on a replication.
/// A contradiction lowers a claim one step (never below `Suggested`). Everything else leaves it where it is.
#[must_use]
pub fn promote(s: Status, e: Evidence) -> Status {
    match (s, e) {
        (Status::Suggested, Evidence::Source { in_context: true }) => s.up(),
        (
            Status::Supported,
            Evidence::Run {
                baseline: true,
                controls: true,
            },
        ) => s.up(),
        (Status::Tested, Evidence::Replication) => s.up(),
        (_, Evidence::Contradiction) => s.down(),
        _ => s,
    }
}

impl Evidence {
    /// Stable text form used in the journal: `agent`, `source:1`, `run:11`, `replication`, `contradiction`.
    #[must_use]
    pub fn encode(self) -> String {
        match self {
            Evidence::AgentConclusion => "agent".into(),
            Evidence::Source { in_context } => format!("source:{}", u8::from(in_context)),
            Evidence::Run { baseline, controls } => {
                format!("run:{}{}", u8::from(baseline), u8::from(controls))
            }
            Evidence::Replication => "replication".into(),
            Evidence::Contradiction => "contradiction".into(),
        }
    }

    /// Inverse of [`Evidence::encode`]; `None` on anything else.
    #[must_use]
    pub fn decode(s: &str) -> Option<Evidence> {
        Some(match s {
            "agent" => Evidence::AgentConclusion,
            "source:1" => Evidence::Source { in_context: true },
            "source:0" => Evidence::Source { in_context: false },
            "run:11" => Evidence::Run {
                baseline: true,
                controls: true,
            },
            "run:10" => Evidence::Run {
                baseline: true,
                controls: false,
            },
            "run:01" => Evidence::Run {
                baseline: false,
                controls: true,
            },
            "run:00" => Evidence::Run {
                baseline: false,
                controls: false,
            },
            "replication" => Evidence::Replication,
            "contradiction" => Evidence::Contradiction,
            _ => return None,
        })
    }
}

/// Parse a `;`-joined evidence log. Unreadable entries are skipped (they carry no weight).
#[must_use]
pub fn parse_log(log: &str) -> Vec<Evidence> {
    log.split(';').filter_map(Evidence::decode).collect()
}

/// Fold a sequence of evidence from `Suggested`, in order.
#[must_use]
pub fn status_after(evidence: &[Evidence]) -> Status {
    evidence
        .iter()
        .fold(Status::Suggested, |s, &e| promote(s, e))
}

/// One timestamped assertion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Triple {
    pub subject: String,
    pub relation: String,
    pub object: String,
    /// Valid time; the split for evaluation is on this.
    pub time: u64,
}

/// Read a claim back out of a record's metadata. `None` unless subject, relation, object and a numeric valid time are present.
#[must_use]
pub fn triple_from_metadata(metadata: &[(String, String)]) -> Option<Triple> {
    let get = |k: &str| {
        metadata
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.as_str())
    };
    Some(Triple {
        subject: get(keys::SUBJECT)?.to_string(),
        relation: get(keys::RELATION)?.to_string(),
        object: get(keys::OBJECT)?.to_string(),
        time: get(keys::VALID_TIME)?.parse().ok()?,
    })
}

/// Status stored on a record, `Suggested` when absent or unreadable (an unmarked claim has no evidence behind it).
#[must_use]
pub fn status_from_metadata(metadata: &[(String, String)]) -> Status {
    metadata
        .iter()
        .find(|(k, _)| k == keys::STATUS)
        .and_then(|(_, v)| Status::parse(v))
        .unwrap_or(Status::Suggested)
}

fn mix(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// 128-bit identity of a string: two independent 64-bit mixes of its bytes.
fn id(s: &str) -> u128 {
    let (mut a, mut b) = (0x9e37_79b9_7f4a_7c15u64, 0x1234_5678_9abc_def1u64);
    for &c in s.as_bytes() {
        a = mix(a ^ u64::from(c)).wrapping_add(0x9e37_79b9);
        b = mix(b.rotate_left(7) ^ u64::from(c));
    }
    (u128::from(a) << 64) | u128::from(b)
}

fn ctx_key(subject: &str, relation: &str) -> u128 {
    let s = id(subject);
    let r = id(relation);
    s ^ r
        .rotate_left(64)
        .wrapping_mul(0x0000_0100_0000_01b3_0000_0100_0000_01b3 | 1)
}

type Dist = Vec<(u128, i64)>;

fn bump(d: &mut Dist, obj: u128, by: i64) {
    match d.iter_mut().find(|(o, _)| *o == obj) {
        Some((_, c)) => *c += by,
        None => d.push((obj, by)),
    }
}

/// Counts of `(subject, relation) -> object` and `relation -> object`, exact under merge and removal.
#[derive(Default)]
pub struct LinkIndex {
    by_ctx: Table<u128, Dist>,
    by_rel: Table<u128, Dist>,
    names: Table<u128, String>,
    /// Number of triples folded (minus those removed).
    pub total: i64,
}

impl LinkIndex {
    #[must_use]
    pub fn new() -> Self {
        LinkIndex {
            by_ctx: Table::new(),
            by_rel: Table::new(),
            names: Table::new(),
            total: 0,
        }
    }

    fn add_signed(&mut self, t: &Triple, by: i64) {
        let o = id(&t.object);
        self.names.put(o, t.object.clone());
        let ck = ctx_key(&t.subject, &t.relation);
        let mut d = self.by_ctx.get(&ck).cloned().unwrap_or_default();
        bump(&mut d, o, by);
        self.by_ctx.put(ck, d);
        let rk = id(&t.relation);
        let mut d = self.by_rel.get(&rk).cloned().unwrap_or_default();
        bump(&mut d, o, by);
        self.by_rel.put(rk, d);
        self.total += by;
    }

    /// Fold one triple.
    pub fn fold(&mut self, t: &Triple) {
        self.add_signed(t, 1);
    }

    /// Remove one previously folded triple (exact unlearn: the counts return to what they were).
    pub fn unfold(&mut self, t: &Triple) {
        self.add_signed(t, -1);
    }

    /// Add another index's counts into this one. Exact and order-free: counts add, and a shard folded elsewhere can be
    /// merged in any order.
    pub fn merge(&mut self, other: &LinkIndex) {
        for (k, d) in &other.by_ctx {
            let mut mine = self.by_ctx.get(k).cloned().unwrap_or_default();
            for &(o, c) in d {
                bump(&mut mine, o, c);
            }
            self.by_ctx.put(*k, mine);
        }
        for (k, d) in &other.by_rel {
            let mut mine = self.by_rel.get(k).cloned().unwrap_or_default();
            for &(o, c) in d {
                bump(&mut mine, o, c);
            }
            self.by_rel.put(*k, mine);
        }
        for (k, n) in &other.names {
            self.names.put(*k, n.clone());
        }
        self.total += other.total;
    }

    fn top(&self, d: &Dist, k: usize) -> Vec<String> {
        let mut v: Vec<&(u128, i64)> = d.iter().filter(|(_, c)| *c > 0).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        v.iter()
            .take(k)
            .filter_map(|(o, _)| self.names.get(o).cloned())
            .collect()
    }

    /// The `k` most frequent objects for `(subject, relation)`, ties broken by object identity.
    #[must_use]
    pub fn predict(&self, subject: &str, relation: &str, k: usize) -> Vec<String> {
        match self.by_ctx.get(&ctx_key(subject, relation)) {
            Some(d) => self.top(d, k),
            None => Vec::new(),
        }
    }

    /// The `k` most frequent objects for `relation` alone: the baseline a subject-aware predictor has to beat.
    #[must_use]
    pub fn predict_relation_only(&self, relation: &str, k: usize) -> Vec<String> {
        match self.by_rel.get(&id(relation)) {
            Some(d) => self.top(d, k),
            None => Vec::new(),
        }
    }

    /// Count of one exact triple.
    #[must_use]
    pub fn count(&self, t: &Triple) -> i64 {
        let o = id(&t.object);
        self.by_ctx
            .get(&ctx_key(&t.subject, &t.relation))
            .and_then(|d| d.iter().find(|(x, _)| *x == o).map(|(_, c)| *c))
            .unwrap_or(0)
    }
}

/// Time-split evaluation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Eval {
    pub train: usize,
    pub test: usize,
    /// Test triples whose exact `(subject, relation, object)` was never seen in training: the discovery cases.
    pub novel: usize,
    pub hit_model: usize,
    pub hit_baseline: usize,
    pub hit_model_novel: usize,
    pub hit_baseline_novel: usize,
}

/// Train on triples with `time < cutoff`, test on `time >= cutoff`. A model hit means the true object is among the top `k`
/// objects predicted for `(subject, relation)`; a baseline hit means it is among the top `k` for the relation alone.
/// Reports the novel subset separately, since repeating a seen triple is not discovery.
#[must_use]
pub fn evaluate(triples: &[Triple], cutoff: u64, k: usize) -> Eval {
    let mut idx = LinkIndex::new();
    let mut ev = Eval::default();
    for t in triples.iter().filter(|t| t.time < cutoff) {
        idx.fold(t);
        ev.train += 1;
    }
    for t in triples.iter().filter(|t| t.time >= cutoff) {
        ev.test += 1;
        let novel = idx.count(t) == 0;
        if novel {
            ev.novel += 1;
        }
        let m = idx
            .predict(&t.subject, &t.relation, k)
            .iter()
            .any(|o| *o == t.object);
        let b = idx
            .predict_relation_only(&t.relation, k)
            .iter()
            .any(|o| *o == t.object);
        ev.hit_model += usize::from(m);
        ev.hit_baseline += usize::from(b);
        if novel {
            ev.hit_model_novel += usize::from(m);
            ev.hit_baseline_novel += usize::from(b);
        }
    }
    ev
}

// ── Hakken-style protocol ─────────────────────────────────────────────────────────────────────────────────────────
//
// `evaluate` above counts every test triple and calls a hit when the true object is in the top k. Two things about it
// matter. First, a repeated triple is not discovery, so the protocol below scores only triples whose exact
// `(subject, relation, object)` was first observed after the cutoff, each once. Second, the subject-aware count
// model can only predict objects it has already seen with that `(subject, relation)`, so on first-seen triples its
// hit count is zero by construction (the `subj` arm below is kept as that sanity check). The arms that can hit a
// first-seen triple are the relation popularity baseline (filtered: objects already linked to the subject for that
// relation are not proposed, since they cannot be new) and a Common-Neighbors-plus-Preferential-Attachment rule.

/// Recall of one arm at each requested `k`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Arm {
    /// Hits among the positives, aligned with the `ks` passed in.
    pub hits: Vec<usize>,
    /// Mean over relations that have at least one positive of that relation's recall, aligned with `ks`.
    pub macro_recall: Vec<f64>,
}

/// One frozen-cutoff, one-window evaluation on first-seen triples.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProtoEval {
    /// Triples observed at or before the cutoff (the model's training set).
    pub train: usize,
    /// Unique triples first observed in `(cutoff, end]`.
    pub positives: usize,
    /// Relations with at least one positive.
    pub relations: usize,
    /// Subject-aware counts. Zero on first-seen triples by construction.
    pub subj: Arm,
    /// Relation popularity, filtered of objects already linked to the subject.
    pub pop: Arm,
    /// Common Neighbors, then Preferential Attachment, then relation popularity, filtered the same way.
    pub cnpa: Arm,
}

fn rank_cmp(a: &(u128, i64, i64, i64), b: &(u128, i64, i64, i64)) -> std::cmp::Ordering {
    // (object, cn, pa, popularity): more common neighbors, then higher PA, then more popular, then identity.
    b.1.cmp(&a.1)
        .then(b.2.cmp(&a.2))
        .then(b.3.cmp(&a.3))
        .then(a.0.cmp(&b.0))
}

fn arm_new(nk: usize) -> Arm {
    Arm {
        hits: vec![0; nk],
        macro_recall: vec![0.0; nk],
    }
}

/// Train on triples with `time <= cutoff` and score the unique triples whose first observation lies in `(cutoff, end]`
/// (`end = u64::MAX` for an open window). The predictors are frozen at the cutoff.
#[must_use]
pub fn evaluate_protocol(triples: &[Triple], cutoff: u64, end: u64, ks: &[usize]) -> ProtoEval {
    protocol_core(triples, cutoff, cutoff, end, ks)
}

/// Model frozen at `cutoff`; positives are the unique triples first observed in `(lo, hi]`, `lo >= cutoff`.
fn protocol_core(triples: &[Triple], cutoff: u64, lo: u64, hi: u64, ks: &[usize]) -> ProtoEval {
    let nk = ks.len();
    let mut idx = LinkIndex::new();
    let mut adj: Table<u128, Vec<u128>> = Table::new();
    let mut edge_seen: Table<(u128, u128), bool> = Table::new();
    let mut first: Table<(u128, u128, u128), u64> = Table::new();
    for t in triples {
        let key = (id(&t.subject), id(&t.relation), id(&t.object));
        let f = first.get(&key).copied().unwrap_or(u64::MAX);
        if t.time < f {
            first.put(key, t.time);
        }
    }
    let mut ev = ProtoEval {
        subj: arm_new(nk),
        pop: arm_new(nk),
        cnpa: arm_new(nk),
        ..ProtoEval::default()
    };
    for t in triples.iter().filter(|t| t.time <= cutoff) {
        idx.fold(t);
        ev.train += 1;
        let (s, o) = (id(&t.subject), id(&t.object));
        for (a, b) in [(s, o), (o, s)] {
            if a == b || edge_seen.get(&(a, b)).is_some() {
                continue;
            }
            edge_seen.put((a, b), true);
            let mut v = adj.remove(&a).unwrap_or_default();
            v.push(b);
            adj.put(a, v);
        }
    }
    // popularity order per relation, computed once
    let mut pop_order: Table<u128, Vec<(u128, i64)>> = Table::new();
    for (rk, d) in &idx.by_rel {
        let mut v: Vec<(u128, i64)> = d.iter().copied().filter(|(_, c)| *c > 0).collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        pop_order.put(*rk, v);
    }
    // per relation: (degree, popularity, identity) order, and popularity by (relation, object)
    let mut deg_order: Table<u128, Vec<(u128, i64)>> = Table::new();
    let mut pop_count: Table<(u128, u128), i64> = Table::new();
    for (rk, v) in &pop_order {
        let mut w: Vec<(u128, i64)> = v.clone();
        for (o, c) in v {
            pop_count.put((*rk, *o), *c);
        }
        let dg = |o: &u128| adj.get(o).map_or(0, |n| n.len() as i64);
        w.sort_by(|a, b| {
            dg(&b.0)
                .cmp(&dg(&a.0))
                .then(b.1.cmp(&a.1))
                .then(a.0.cmp(&b.0))
        });
        deg_order.put(*rk, w);
    }
    let kmax = ks.iter().copied().max().unwrap_or(0);
    // positives: unique triples first seen in (cutoff, end], in a fixed order
    let mut seen_pos: Table<(u128, u128, u128), bool> = Table::new();
    // per relation: (positives, hits per arm per k)
    let mut per_rel: Table<u128, (usize, Vec<usize>, Vec<usize>, Vec<usize>)> = Table::new();
    for t in triples {
        let key = (id(&t.subject), id(&t.relation), id(&t.object));
        let f = first.get(&key).copied().unwrap_or(u64::MAX);
        if !(f > lo && f <= hi) || seen_pos.get(&key).is_some() {
            continue;
        }
        seen_pos.put(key, true);
        ev.positives += 1;
        let (sid, rid, oid) = key;
        // subject-aware counts (unfiltered)
        let subj_top = idx.predict(&t.subject, &t.relation, kmax);
        let subj_rank = subj_top.iter().position(|o| *o == t.object);
        // known objects for (subject, relation)
        let known: Vec<u128> = idx
            .by_ctx
            .get(&ctx_key(&t.subject, &t.relation))
            .map(|d| d.iter().filter(|(_, c)| *c > 0).map(|(o, _)| *o).collect())
            .unwrap_or_default();
        // filtered popularity
        let mut pop_rank: Option<usize> = None;
        let mut taken = 0usize;
        let empty: Vec<(u128, i64)> = Vec::new();
        for (o, _) in pop_order.get(&rid).unwrap_or(&empty) {
            if known.contains(o) || *o == sid {
                continue;
            }
            if *o == oid {
                pop_rank = Some(taken);
                break;
            }
            taken += 1;
            if taken >= kmax {
                break;
            }
        }
        // CN + PA. CN is counted by walking two hops from the subject; candidates with CN > 0 come first, ordered by
        // (CN, PA, popularity, identity); the rest follow in the precomputed (degree, popularity, identity) order, which is
        // the PA order because PA(s, o) = deg(s) * deg(o) and deg(s) is the same for every candidate.
        let ns: &[u128] = adj.get(&sid).map(|v| v.as_slice()).unwrap_or(&[]);
        let ds = ns.len() as i64;
        let mut cn: Table<u128, i64> = Table::new();
        let mut touched: Vec<u128> = Vec::new();
        for n in ns {
            for o in adj.get(n).map(|v| v.as_slice()).unwrap_or(&[]) {
                if *o == sid || known.contains(o) || pop_count.get(&(rid, *o)).is_none() {
                    continue;
                }
                if cn.get(o).is_none() {
                    touched.push(*o);
                }
                cn.add(*o, 1);
            }
        }
        let mut head: Vec<(u128, i64, i64, i64)> = touched
            .iter()
            .map(|o| {
                let dgo = adj.get(o).map_or(0, |v| v.len() as i64);
                (
                    *o,
                    cn.get(o).copied().unwrap_or(0),
                    ds * dgo,
                    pop_count.get(&(rid, *o)).copied().unwrap_or(0),
                )
            })
            .collect();
        head.sort_by(rank_cmp);
        let mut order: Vec<u128> = head.iter().take(kmax).map(|c| c.0).collect();
        if order.len() < kmax {
            let tail: &Vec<(u128, i64)> = if ds > 0 {
                deg_order.get(&rid).unwrap_or(&empty)
            } else {
                pop_order.get(&rid).unwrap_or(&empty)
            };
            for (o, _) in tail {
                if order.len() >= kmax {
                    break;
                }
                if *o == sid || known.contains(o) || touched.contains(o) {
                    continue;
                }
                order.push(*o);
            }
        }
        let cnpa_rank = order.iter().position(|o| *o == oid);
        let mut row =
            per_rel
                .get(&rid)
                .cloned()
                .unwrap_or((0, vec![0; nk], vec![0; nk], vec![0; nk]));
        row.0 += 1;
        for (i, &k) in ks.iter().enumerate() {
            if subj_rank.is_some_and(|r| r < k) {
                ev.subj.hits[i] += 1;
                row.1[i] += 1;
            }
            if pop_rank.is_some_and(|r| r < k) {
                ev.pop.hits[i] += 1;
                row.2[i] += 1;
            }
            if cnpa_rank.is_some_and(|r| r < k) {
                ev.cnpa.hits[i] += 1;
                row.3[i] += 1;
            }
        }
        per_rel.put(rid, row);
    }
    for (_, (n, a, b, c)) in &per_rel {
        ev.relations += 1;
        for i in 0..nk {
            ev.subj.macro_recall[i] += a[i] as f64 / *n as f64;
            ev.pop.macro_recall[i] += b[i] as f64 / *n as f64;
            ev.cnpa.macro_recall[i] += c[i] as f64 / *n as f64;
        }
    }
    if ev.relations > 0 {
        for i in 0..nk {
            ev.subj.macro_recall[i] /= ev.relations as f64;
            ev.pop.macro_recall[i] /= ev.relations as f64;
            ev.cnpa.macro_recall[i] /= ev.relations as f64;
        }
    }
    ev
}

/// The same frozen model scored on `n` consecutive disjoint windows `(t, t+w]`, `(t+w, t+2w]`, ...: how fast recall
/// decays as the future moves away from the cutoff. A triple first seen in an earlier window is not a positive of a later one.
#[must_use]
pub fn evaluate_windows(
    triples: &[Triple],
    cutoff: u64,
    w: u64,
    n: usize,
    ks: &[usize],
) -> Vec<ProtoEval> {
    (0..n as u64)
        .map(|i| protocol_core(triples, cutoff, cutoff + i * w, cutoff + (i + 1) * w, ks))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev_alphabet() -> Vec<Evidence> {
        vec![
            Evidence::AgentConclusion,
            Evidence::Source { in_context: true },
            Evidence::Source { in_context: false },
            Evidence::Run {
                baseline: true,
                controls: true,
            },
            Evidence::Run {
                baseline: true,
                controls: false,
            },
            Evidence::Replication,
            Evidence::Contradiction,
        ]
    }

    #[test]
    fn an_agents_conclusion_never_moves_a_claim() {
        for s in [
            Status::Suggested,
            Status::Supported,
            Status::Tested,
            Status::Established,
        ] {
            assert_eq!(promote(s, Evidence::AgentConclusion), s);
        }
    }

    #[test]
    fn a_step_moves_at_most_one_place() {
        for s in [
            Status::Suggested,
            Status::Supported,
            Status::Tested,
            Status::Established,
        ] {
            for e in ev_alphabet() {
                let n = promote(s, e);
                assert!((n as i32 - s as i32).abs() <= 1, "{s:?} {e:?} -> {n:?}");
            }
        }
    }

    #[test]
    fn weak_evidence_does_not_count() {
        assert_eq!(
            promote(Status::Suggested, Evidence::Source { in_context: false }),
            Status::Suggested
        );
        assert_eq!(
            promote(
                Status::Supported,
                Evidence::Run {
                    baseline: true,
                    controls: false
                }
            ),
            Status::Supported
        );
        assert_eq!(
            promote(Status::Suggested, Evidence::Replication),
            Status::Suggested
        );
        assert_eq!(
            promote(
                Status::Suggested,
                Evidence::Run {
                    baseline: true,
                    controls: true
                }
            ),
            Status::Suggested
        );
    }

    /// Reaching `Established` needs an in-context source, then a controlled run, then a replication, in that order.
    /// Checked over every evidence sequence up to length 6.
    #[test]
    fn established_needs_source_then_run_then_replication_in_order() {
        let alpha = ev_alphabet();
        let mut seqs: Vec<Vec<Evidence>> = vec![Vec::new()];
        for _ in 0..6 {
            let mut next = Vec::new();
            for s in &seqs {
                for &e in &alpha {
                    let mut v = s.clone();
                    v.push(e);
                    next.push(v);
                }
            }
            for v in &next {
                if status_after(v) == Status::Established {
                    let pos = |pred: &dyn Fn(&Evidence) -> bool, from: usize| {
                        v[from..].iter().position(|e| pred(e)).map(|p| p + from)
                    };
                    let a = pos(&|e| matches!(e, Evidence::Source { in_context: true }), 0)
                        .expect("source");
                    let b = pos(
                        &|e| {
                            matches!(
                                e,
                                Evidence::Run {
                                    baseline: true,
                                    controls: true
                                }
                            )
                        },
                        a + 1,
                    )
                    .expect("run");
                    let _c =
                        pos(&|e| matches!(e, Evidence::Replication), b + 1).expect("replication");
                }
            }
            seqs = next;
        }
    }

    #[test]
    fn contradiction_lowers_one_step_and_stops_at_suggested() {
        assert_eq!(
            promote(Status::Established, Evidence::Contradiction),
            Status::Tested
        );
        assert_eq!(
            promote(Status::Suggested, Evidence::Contradiction),
            Status::Suggested
        );
    }

    #[test]
    fn metadata_round_trip() {
        let md = vec![
            (keys::SUBJECT.to_string(), "geneA".to_string()),
            (keys::RELATION.to_string(), "regulates".to_string()),
            (keys::OBJECT.to_string(), "geneB".to_string()),
            (keys::VALID_TIME.to_string(), "2019".to_string()),
            (keys::STATUS.to_string(), "tested".to_string()),
        ];
        let t = triple_from_metadata(&md).unwrap();
        assert_eq!(
            (
                t.subject.as_str(),
                t.relation.as_str(),
                t.object.as_str(),
                t.time
            ),
            ("geneA", "regulates", "geneB", 2019)
        );
        assert_eq!(status_from_metadata(&md), Status::Tested);
        assert_eq!(status_from_metadata(&[]), Status::Suggested);
        assert!(triple_from_metadata(&md[..3]).is_none());
    }

    fn t(s: &str, r: &str, o: &str, time: u64) -> Triple {
        Triple {
            subject: s.into(),
            relation: r.into(),
            object: o.into(),
            time,
        }
    }

    #[test]
    fn fold_then_unfold_restores_counts_exactly() {
        let a = t("x", "r", "o1", 1);
        let b = t("x", "r", "o2", 2);
        let mut idx = LinkIndex::new();
        idx.fold(&a);
        idx.fold(&b);
        idx.fold(&b);
        assert_eq!(idx.predict("x", "r", 1), vec!["o2".to_string()]);
        idx.unfold(&b);
        idx.unfold(&b);
        assert_eq!(idx.count(&b), 0);
        assert_eq!(idx.count(&a), 1);
        assert_eq!(idx.total, 1);
        assert_eq!(idx.predict("x", "r", 5), vec!["o1".to_string()]);
    }

    #[test]
    fn shards_merge_exactly_in_any_order() {
        let ts: Vec<Triple> = (0..60)
            .map(|i| t(&format!("s{}", i % 6), "r", &format!("o{}", i % 4), i))
            .collect();
        let mut whole = LinkIndex::new();
        for x in &ts {
            whole.fold(x);
        }
        let (mut a, mut b, mut c) = (LinkIndex::new(), LinkIndex::new(), LinkIndex::new());
        for (i, x) in ts.iter().enumerate() {
            [&mut a, &mut b, &mut c][i % 3].fold(x);
        }
        let mut m1 = LinkIndex::new();
        m1.merge(&a);
        m1.merge(&b);
        m1.merge(&c);
        let mut m2 = LinkIndex::new();
        m2.merge(&c);
        m2.merge(&a);
        m2.merge(&b);
        assert_eq!(m1.total, whole.total);
        for x in &ts {
            assert_eq!(m1.count(x), whole.count(x));
            assert_eq!(m2.count(x), whole.count(x));
        }
        for s in 0..6 {
            assert_eq!(
                m1.predict(&format!("s{s}"), "r", 4),
                whole.predict(&format!("s{s}"), "r", 4)
            );
        }
    }

    #[test]
    fn fold_order_does_not_change_predictions() {
        let ts: Vec<Triple> = (0..40)
            .map(|i| t(&format!("s{}", i % 5), "r", &format!("o{}", i % 3), i))
            .collect();
        let mut fwd = LinkIndex::new();
        for x in &ts {
            fwd.fold(x);
        }
        let mut rev = LinkIndex::new();
        for x in ts.iter().rev() {
            rev.fold(x);
        }
        for s in 0..5 {
            assert_eq!(
                fwd.predict(&format!("s{s}"), "r", 3),
                rev.predict(&format!("s{s}"), "r", 3)
            );
        }
    }

    /// Synthetic data with planted structure (subject s_i links to object o_{i mod 4} and the structure persists after the
    /// cutoff, with new subjects appearing too): only checks that the code separates structure from frequency. It is not
    /// evidence about any real corpus.
    #[test]
    fn subject_aware_counts_beat_the_relation_only_baseline_on_planted_structure() {
        let mut ts = Vec::new();
        for round in 0..6u64 {
            for i in 0..40u64 {
                ts.push(t(
                    &format!("s{i}"),
                    "links",
                    &format!("o{}", i % 4),
                    round * 10 + i % 10,
                ));
            }
        }
        // pairs only appearing after the cutoff, to exercise the novel subset
        for i in 40..60u64 {
            ts.push(t(&format!("s{i}"), "links", &format!("o{}", i % 4), 100));
        }
        let ev = evaluate(&ts, 50, 1);
        assert!(ev.test > 0 && ev.train > 0);
        assert!(ev.hit_model > ev.hit_baseline, "{ev:?}");
        // novel subjects have no context, so the model cannot beat the baseline there: the numbers must say so honestly
        assert!(ev.novel > 0);
        assert!(
            ev.hit_model_novel <= ev.hit_baseline_novel + ev.novel,
            "{ev:?}"
        );
    }

    #[test]
    fn an_empty_or_one_sided_split_does_not_panic() {
        assert_eq!(evaluate(&[], 5, 3), Eval::default());
        let only_test = vec![t("a", "r", "o", 10)];
        let ev = evaluate(&only_test, 5, 3);
        assert_eq!((ev.train, ev.test, ev.novel, ev.hit_model), (0, 1, 1, 0));
    }

    #[test]
    fn dedup_is_not_quadratic_in_triples() {
        let start = std::time::Instant::now();
        let mut idx = LinkIndex::new();
        for i in 0..100_000u64 {
            idx.fold(&t(
                &format!("s{}", i % 5000),
                "r",
                &format!("o{}", i % 7),
                i,
            ));
        }
        assert_eq!(idx.total, 100_000);
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    }

    #[test]
    fn evidence_log_round_trips() {
        for e in ev_alphabet() {
            assert_eq!(Evidence::decode(&e.encode()), Some(e));
        }
        assert_eq!(Evidence::decode("established"), None);
        let log: Vec<String> = ev_alphabet().iter().map(|e| e.encode()).collect();
        assert_eq!(parse_log(&log.join(";")), ev_alphabet());
        assert_eq!(parse_log(""), Vec::new());
        assert!(
            is_claim_key(keys::STATUS) && is_claim_key("claim.note") && !is_claim_key("origin")
        );
    }

    #[test]
    fn protocol_scores_only_first_seen_triples_once_and_the_count_model_cannot_hit_them() {
        let ts = vec![
            t("s", "r", "a", 1),
            t("s", "r", "a", 20), // repeat of a seen triple: not a positive
            t("s", "r", "b", 20), // first seen after the cutoff
            t("s", "r", "b", 25), // repeated after the cutoff: still one positive
            t("q", "r", "a", 2),
        ];
        let ev = evaluate_protocol(&ts, 10, u64::MAX, &[1, 5]);
        assert_eq!((ev.train, ev.positives), (2, 1), "{ev:?}");
        assert_eq!(
            ev.subj.hits,
            vec![0, 0],
            "the count model only proposes objects it has already seen with the subject"
        );
        // existing `evaluate` has the same blind spot on its novel subset
        let old = evaluate(&ts, 10, 5);
        assert_eq!(old.hit_model_novel, 0);
    }

    #[test]
    fn common_neighbors_find_a_first_seen_link_that_popularity_misses() {
        let mut ts = vec![
            t("s", "r", "a", 1),
            t("a", "r", "c", 1),
            t("c", "r", "z", 1),
        ];
        for i in 0..4 {
            ts.push(t(&format!("q{i}"), "r", "p", 2)); // p is the popular object of r
        }
        ts.push(t("s", "r", "c", 50)); // s - a - c: one common neighbor
        let ev = evaluate_protocol(&ts, 10, u64::MAX, &[1, 3]);
        assert_eq!(ev.positives, 1);
        assert_eq!(ev.cnpa.hits[0], 1, "{ev:?}");
        assert_eq!(ev.pop.hits[0], 0, "{ev:?}");
        assert_eq!(ev.subj.hits, vec![0, 0]);
    }

    #[test]
    fn macro_recall_averages_over_relations_and_windows_are_disjoint() {
        let mut ts = vec![
            t("s1", "A", "x", 1),
            t("s2", "A", "x", 1),
            t("s3", "A", "x", 1),
            t("s4", "B", "y", 1),
            t("s5", "B", "y", 1),
        ];
        // relation A: two positives, one is the popular object x for a new subject (a hit), one is not
        ts.push(t("s6", "A", "x", 15));
        ts.push(t("s7", "A", "w", 16));
        // relation B: one positive, a hit
        ts.push(t("s8", "B", "y", 17));
        // a triple first seen in window 1 and repeated in window 2 is a positive only in window 1
        ts.push(t("s9", "A", "x", 25));
        ts.push(t("s9", "A", "x", 35));
        let ev = evaluate_protocol(&ts, 10, 20, &[1]);
        assert_eq!((ev.positives, ev.relations), (3, 2), "{ev:?}");
        assert_eq!(ev.pop.hits, vec![2]);
        assert!((ev.pop.macro_recall[0] - 0.75).abs() < 1e-12, "{ev:?}");
        let w = evaluate_windows(&ts, 10, 10, 3, &[1]);
        assert_eq!(
            w.iter().map(|e| e.positives).collect::<Vec<_>>(),
            vec![3, 1, 0]
        );
        assert!(w.iter().all(|e| e.train == 5));
    }
}
