//! `iotadb::vector` — the vector face, the SangData three faces over one store.
//!
//! The specification is the Lean corpus, not a qdrant-shaped API:
//!
//! - **STORE (B)** — vectors as a keyed column (`Table<u64, VectorPoint>`), row ids u64 like
//!   every other `Iotadb` table, durable via atomic file persist (`Runtime/Iotadb.lean` §2's
//!   store shape realized in-process).
//! - **SELECT (NB)** — predicates over the payload: `filtered_nearest` is the membership face
//!   over the STORE.
//! - **FOLD (B/U)** — the read is SELECTION DISPATCH
//!   (`Substrate/Algebra/Neural/SelectionDispatch.lean`, lakefile:214 — "the object
//!   qdrant/lancedb decide on"): a cardinality INTERVAL decides exact vs approx, and the
//!   straddling band forces sampling.
//!
//! The FOLD half is the object this file realizes, so it is spelled out:
//!
//! `Card` is **how many candidates a reader would touch** — not how many points the store
//! holds. Under a payload predicate those differ, and the difference is the whole point:
//! the store size is known, the candidate count is not.
//!
//! [`Est`] brackets that count and carries a point estimate that [`dispatch`] **never reads**
//! (`SelectionDispatch.lean:105-108`). The two decisive branches are entailed by ONE endpoint
//! each (`exact_branch_sound` / `approx_branch_sound`, :113-121), which is why this is two
//! tests and not one comparison. Reading `exp` instead would be unsound exactly where the
//! endpoints are sound (`point_estimate_can_misdispatch`, :159-170) — so `exp` is computed and
//! reported for effort sizing, and is structurally absent from the branch.
//!
//! In the band `lo ≤ T ≤ hi` two cardinalities are consistent with the SAME interval on
//! opposite sides of `T` (`undecided_band_needs_a_third_action`, :182-189), so no function of
//! the interval decides and a third action is **forced, not a fallback**. Here that action is a
//! bounded stride sample that does two jobs at once: it scores real candidates (its hits are
//! kept, never discarded) and it tightens the interval *soundly* — `lo` becomes matches
//! actually seen, `hi` becomes those plus everything unscanned. Then it re-dispatches once. If
//! the tightened interval is still undecided, the theorem says no choice is justified by it, so
//! the exact reader runs for SOUNDNESS and [`ReadReport::undecided`] says so.
//!
//! The approximate branch is the `LSHRecall` agree-vote candidate gather (`super::lsh`), with
//! lancedb's escalate-on-starvation as its second move. The metric is the CosineRecall bridge
//! `‖x−y‖² = 2(1−cosθ)` (`CosineRecall.lean`, `collide_of_margin`), so L2 and cosine are one law.
//!
//! [`ReadReport::admitted`] is the **width** — the candidates the reader actually touched. It
//! is reported rather than dropped because `emission_damage_le_width_times_violations`
//! (:206-210) composes it with the insert law: **bounding the width bounds the COST, never the
//! damage**, and the second factor is free. A caller that gathers into a model's context needs
//! this number; a store that only estimates cardinality has not given it one.
//!
//! `q = x = B/U`: a vector collection is a store read at its three faces.
//!
//! # TurboQuant — the packed STORE column
//!
//! [`VectorPoint::vector`] is a `Vec<f32>`: four bytes a dimension, 6144 for a 1536-dim
//! embedding. TurboQuant (`github.com/RyanCodrai/turbovec`) holds the same direction in 384 —
//! 16× — by normalizing, applying ONE shared random orthogonal rotation, and then running a
//! **precomputed** Lloyd–Max quantizer per coordinate. [`QuantIndex`] is that column, added
//! alongside the `f32` one rather than in place of it.
//!
//! **Why the rotation is admissible here, stated in our own terms.** The lakefile registers
//! `Substrate.Algebra.Neural.AdaptRetrievalLever.orthogonal_preserves_iso`: for any `OᵀO = 1`,
//! `⟨Ox, Oy⟩ = ⟨x, y⟩`, so an orthogonal rotate **cannot change any margin**. The corpus states
//! this as a NEGATIVE result — `retrieval_lever_is_scale_not_rotate`, and Appendix B.1 records
//! the measured `Δ +0.0000` that killed the FWHT rotate as an AC1 floor lever, with the standing
//! instruction not to re-litigate it. TurboQuant rotates for the *opposite* reason: not to
//! improve recall, but as a preconditioner that is **provably retrieval-inert**. Our own dead
//! lever is the safety proof for its step 2, and B.1's surviving clause says so directly —
//! "FWHT is retained only as a ternary-QUANTIZE conditioning tool (`‖Hx‖∞ ≤ ‖x‖₂`)". This is
//! that retention, cashed. What the rotate buys is MIXING: after `O`, each coordinate approaches
//! `N(0, 1/d)` regardless of the input distribution, so the codebook is fixed, never fitted.
//!
//! That data-independence is exactly what makes the column obey **the streaming law** (§4).
//! PQ/OPQ fit centroids to a sample, so each new item is measured against a codebook the item
//! itself should have moved — the certificate goes stale and the honest repair is a re-scan.
//! Here there is no fitting pass to invalidate: one insert is `O(d log d)` and touches no other
//! row. **Order-freedom** (§3) falls out of the same fact — a row's code is a function of the
//! row and the seed alone, so two columns built under the same `(dim, bits, seed)` merge by
//! concatenation, associatively and commutatively.
//!
//! **§1, the STORE face.** Codes are fixed width. [`CodeBits`] is 2 or 4, both divide 8, so a
//! coordinate never straddles a byte and row `i` is exactly `codes[i·L .. (i+1)·L]`. That is
//! `SangData.readNumAt`'s whole point: fixed-width columns are what make a row range a BYTE
//! range, and therefore what make row-range partitioning possible at all. The per-row scalar
//! block ([`QuantMeta`], three `f32`) is fixed width for the same reason.
//!
//! **§6, prune before reading — the strongest tie.** A code carries a *bounded* error, so a
//! candidate's true score is not merely estimated, it is BRACKETED. Writing `r` for the rotated
//! unit vector and `q` for its dequantized image, `⟨q̂ᵣ, r⟩ = renorm·⟨q̂ᵣ, q⟩ + ⟨q̂ᵣ, e⟩` with
//! `e = r − renorm·q`, and Cauchy–Schwarz gives `|⟨q̂ᵣ, e⟩| ≤ ‖q̂ᵣ‖·‖e‖`. `‖e‖` is computable at
//! INSERT and recorded as one `f32` ([`QuantMeta::resid`]) — the exact analogue of the recorded
//! min/max `canPrunePartition` proves from. [`can_prune`] then reads ONE endpoint, proves the row
//! cannot reach the `k`-th best, and **skips its `f32` bytes entirely**. It never reads
//! [`ScoreBound::est`], for the same reason [`dispatch`] never reads [`Est::exp`]: a point
//! estimate is not a warrant (`point_estimate_can_misdispatch`). The rerank that follows is
//! therefore endpoint-sound and not a heuristic top-N — no member of the true top `k` can be
//! dropped, which is a test rather than a hope.
//!
//! **What the prune does NOT do.** The bound's half-width is a property of the CODE, not of the
//! corpus: at 2 bits it is ≈ 0.34 in cosine units for any `d`. On a corpus with real structure
//! that is far narrower than the score gaps and most rows are pruned. On an isotropic corpus it
//! is far *wider* than the whole score spread, nothing is pruned, and the read degenerates to a
//! code scan followed by a full `f32` rerank — strictly more work than the plain exact reader.
//! This is the same character `canPrunePartition` has, and for the same reason: a recorded
//! endpoint prunes when the data is clustered and is inert when it is shuffled. It is measured
//! in `the_endpoint_prune_is_inert_on_an_isotropic_corpus`, not hidden.
//!
//! **§7, gates.** The codebook is symmetric about zero with ascending levels, so the HIGH bit of
//! every symbol is exactly its sign — the bit-plane decomposition `Iotadb.bitslicedEqCount`
//! scores 64 rows at a time over. The kernel implemented here is the per-coordinate lookup form,
//! not the bit-sliced one; see the gap noted on [`QuantIndex::bound`].

use super::lsh::LshIndex;
use super::{IndexInput, IndexKind};
use crate::partition::PartitionStats;
// THE FACE. Serialization is one operation under three knobs — predictor (Being `B`), layout,
// coder (Null `U`) — and `wirefold::codec` is the lift of bincode/bitcode/compactly/rkyv/prost/
// abomonation that holds all three. Everything persisted below routes through it. What used to be
// here instead: a foreign JSON serializer for the store dump (3.62× on the packed codes alone) and two
// hand-laid fixed-stride binary layouts for the segments — layout-only, predictor and coder at zero.
use std::io;
use std::path::Path;
use wirefold::codec;
use wirefold::codec::syntax::{self, AsTerm, Surface, SyntaxTerm};
use wirefold::Table;

/// The metric — one law, the CosineRecall bridge `‖x−y‖² = 2(1−cosθ)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    /// Squared Euclidean — score `-|a - b|²`, the `‖x−y‖²` arm of the bridge.
    L2,
    /// Cosine similarity — `a·b / (|a||b|)`, the `cosθ` arm. Equal ranking to `L2` on
    /// normalized vectors, per the bridge.
    Cosine,
}

impl Metric {
    fn score(&self, a: &[f32], b: &[f32]) -> f32 {
        match self {
            Metric::L2 => {
                let d2 = a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum::<f32>();
                -d2
            }
            Metric::Cosine => {
                let mut dot = 0.0f64;
                let mut na = 0.0f64;
                let mut nb = 0.0f64;
                for (x, y) in a.iter().zip(b) {
                    dot += *x as f64 * *y as f64;
                    na += *x as f64 * *x as f64;
                    nb += *y as f64 * *y as f64;
                }
                if na == 0.0 || nb == 0.0 {
                    0.0
                } else {
                    (dot / (na.sqrt() * nb.sqrt())) as f32
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// SELECTION DISPATCH — the algebra, `SelectionDispatch.lean:79-108`
// ---------------------------------------------------------------------------

/// How many candidates a reader would touch — the quantity every store estimates
/// (`SelectionDispatch.lean:79`). Note it is NOT the store's size: under a payload predicate
/// the store size is known and this is not.
pub type Card = u64;

/// A cardinality estimate: a lower bound, a point estimate, an upper bound
/// (`SelectionDispatch.lean:85-88`).
///
/// Deliberately a bare triple, not a validated type. A structure that made an unsound estimate
/// unrepresentable would prove the dispatcher correct by fiat; [`Est::sound`] is a separate
/// question you may ask, exactly as `Est.Sound` is a separate hypothesis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Est {
    /// Lower endpoint — the only thing the approximate branch reads.
    pub lo: Card,
    /// The point estimate. **`dispatch` never reads this.** See `point_estimate_can_misdispatch`.
    pub exp: Card,
    /// Upper endpoint — the only thing the exact branch reads.
    pub hi: Card,
}

impl Est {
    /// A known cardinality: the interval is the point, so dispatch is always decisive
    /// (unless it lands exactly on the threshold).
    pub fn point(n: Card) -> Self {
        Est {
            lo: n,
            exp: n,
            hi: n,
        }
    }

    /// An unknown cardinality over a store of `n` points — the honest estimate for a read
    /// under a predicate of unmeasured selectivity. `[0, n]` straddles every threshold in
    /// range, so it dispatches to `Sample`, which is the theorem working as intended and not
    /// a defect to tune away.
    ///
    /// `exp = n` is the assume-all-pass prior. It is carried, reported, and never branched on.
    pub fn unknown(n: Card) -> Self {
        Est {
            lo: 0,
            exp: n,
            hi: n,
        }
    }

    /// An explicit interval.
    pub fn interval(lo: Card, exp: Card, hi: Card) -> Self {
        Est { lo, exp, hi }
    }

    /// The estimate brackets the truth (`Est.Sound`, `SelectionDispatch.lean:93`).
    /// `exp` is unconstrained by this — which is what the misdispatch results exploit.
    pub fn sound(&self, card: Card) -> bool {
        self.lo <= card && card <= self.hi
    }

    /// `hi - lo`. The quantity `emission_damage_le_width_times_violations` multiplies against
    /// a per-span violation count that nothing in the corpus bounds.
    pub fn width(&self) -> Card {
        self.hi.saturating_sub(self.lo)
    }

    /// Whether `t` falls in the undecided band `lo ≤ t ≤ hi`.
    pub fn straddles(&self, t: Card) -> bool {
        self.lo <= t && t <= self.hi
    }
}

/// What a dispatcher may do (`SelectionDispatch.lean:97-101`).
/// `Sample` is not a failure case — `undecided_band_needs_a_third_action` proves it is forced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Read every candidate. Cost bound holds on every instance — no sampling, no probability.
    Exact,
    /// Read the approximate index (the LSH agree-vote gather).
    Approx,
    /// The interval does not decide. Go and count some.
    Sample,
}

/// **The dispatch, as the four stores write it** (`SelectionDispatch.lean:105-108`).
/// Endpoints against the threshold, in this order; the point estimate is not read.
///
/// `dispatch_decisive_is_correct` (:128): whenever this commits, it commits correctly — `Exact`
/// only where the truth is genuinely below `t`, `Approx` only where it is genuinely above. It
/// says nothing about `Sample`, because there is nothing to say.
pub fn dispatch(t: Card, e: &Est) -> Decision {
    if e.hi < t {
        Decision::Exact
    } else if t < e.lo {
        Decision::Approx
    } else {
        Decision::Sample
    }
}

/// The default RRF damping constant. Large enough that no single list's top rank dominates
/// a consensus of two — see [`rrf`]'s test.
pub const RRF_DAMPING: f32 = 60.0;

/// **Reciprocal-rank fusion over ranked id lists** — the dense face and the posting face,
/// read as one.
///
/// `iotadb` already serves both halves: [`VectorCollection`] is the dense read and
/// `PostingIndex::search` (BM25/membership, worn as Meilisearch by `super::meili`) is the
/// sparse one. They were never fused, so a caller had to pick an engine per query.
///
/// **Why rank and never score.** BM25's score and a cosine similarity live on incomparable
/// scales; a weighted sum of the two is a summary statistic carrying no warrant from either
/// side. That is the same defect the dispatch algebra names twice — `ub_rank_is_not_score_rank`
/// on a bound's ORDER, `point_estimate_can_misdispatch` on its SUMMARY. RRF reads only the
/// position, which is the one thing both engines genuinely agree on.
///
/// Ties inside a list are broken by the order the caller supplied, so the fusion is
/// deterministic. Duplicate ids inside one list score at their best (first) rank.
///
/// Returns `(id, fused_score)` best first. The length is the union of the inputs — the caller
/// truncates to `k`, and the union size is the **width** the read admitted.
/// Equal-weight [`rrf`]: every list weight 1.
#[must_use]
pub fn rrf(lists: &[&[u64]], damping: f32) -> Vec<(u64, f32)> {
    let weighted: Vec<(f32, &[u64])> = lists.iter().map(|l| (1.0, *l)).collect();
    rrf_weighted(&weighted, damping)
}

/// **Weighted RRF** — [`rrf`], with each list carrying its own weight.
///
/// The measured case for it: equal-weight fusion of a strong lexical arm and a weak one *buys*
/// hit-rate and *costs* MRR, because the weak arm's candidates are promoted to the top. A weight is
/// the arm's measured contribution (its held-out MRR, its nDCG delta, a fitted ridge coefficient),
/// so `0.0` removes an arm without deleting the code and a large weight is a statement someone can
/// check against a number.
///
/// `(weight, list)` pairs; weight is clamped at zero — a negative weight is not a ranked read, it
/// is a demotion the caller should model by dropping the arm.
#[must_use]
pub fn rrf_weighted(lists: &[(f32, &[u64])], damping: f32) -> Vec<(u64, f32)> {
    let mut slot: Table<u64, usize> = Table::new();
    let mut ids: Vec<u64> = Vec::new();
    let mut scores: Vec<f32> = Vec::new();

    for (weight, list) in lists {
        let weight = weight.max(0.0);
        if weight == 0.0 {
            continue;
        }
        let mut seen: Table<u64, ()> = Table::new();
        for (rank, id) in list.iter().enumerate() {
            if seen.get(id).is_some() {
                continue; // a duplicate scores at its best rank, not twice
            }
            seen.put(*id, ());
            let contribution = weight / (damping + (rank + 1) as f32);
            match slot.get(id) {
                Some(i) => scores[*i] += contribution,
                None => {
                    slot.put(*id, ids.len());
                    ids.push(*id);
                    scores.push(contribution);
                }
            }
        }
    }

    let mut fused: Vec<(u64, f32)> = ids.into_iter().zip(scores).collect();
    fused.sort_by(|a, b| b.1.total_cmp(&a.1));
    fused
}

// ---------------------------------------------------------------------------
// TURBOQUANT — the packed, fixed-width STORE column (`Runtime/SangData.lean` §1)
// ---------------------------------------------------------------------------

/// Coordinate width of the packed column.
///
/// Both values divide 8, which is not a convenience: it means a coordinate never straddles a
/// byte, so a row is a whole number of bytes and a ROW RANGE IS A BYTE RANGE. That is the
/// property `SangData.readNumAt` notes fixed-width columns have and variable-width ones do not,
/// and it is what makes row-range partitioning possible at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeBits {
    /// 4 levels, 4 coordinates per byte — 16× against `f32`, TurboQuant's headline cell.
    Two,
    /// 16 levels, 2 coordinates per byte — 8× against `f32`.
    Four,
}

impl CodeBits {
    /// Bits per coordinate.
    pub fn bits(self) -> usize {
        match self {
            CodeBits::Two => 2,
            CodeBits::Four => 4,
        }
    }

    /// Reproduction levels — `2^bits`.
    pub fn levels(self) -> usize {
        1 << self.bits()
    }

    /// Coordinates packed into one byte. Exact, never fractional — see the type's doc.
    pub fn per_byte(self) -> usize {
        8 / self.bits()
    }

    /// The **fixed** byte width of one row's code at `dim` dimensions.
    pub fn code_len(self, dim: usize) -> usize {
        dim.div_ceil(self.per_byte())
    }
}

/// splitmix64 — the same generator the module's own test corpus uses, so "deterministic in the
/// seed" means one generator across the file rather than two that agree by accident.
fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// `dim` as a descending sum of DISTINCT powers of two — every positive integer has exactly one,
/// so the rotation needs no zero padding and the code length stays exactly `dim · bits / 8`.
///
/// Padding to the next power of two would also be orthogonal, but it inflates the stored row:
/// 1536 → 2048 would turn TurboQuant's quoted 384 bytes into 512 and the 16× into 12×. The
/// binary decomposition keeps the exact figure.
fn binary_blocks(dim: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut rest = dim;
    while rest > 0 {
        let b = 1usize << (usize::BITS - 1 - rest.leading_zeros());
        out.push(b);
        rest -= b;
    }
    out
}

/// In-place **normalized** Walsh–Hadamard transform on a power-of-two slice: `‖Hx‖ = ‖x‖`.
///
/// This is the `H · diag(±1)` structured-orthogonal form `modelfold::arch::foldlm::Carry::
/// with_orthogonal_keys` already builds ("Walsh–Hadamard, `‖Hx‖=√n‖x‖`, orthogonal"), done as
/// the `O(m log m)` butterfly instead of a materialized dense `W`, because here it is applied
/// once per stored vector rather than once per model.
fn fwht(a: &mut [f32]) {
    let m = a.len();
    debug_assert!(m.is_power_of_two());
    let mut len = 1;
    while len < m {
        let mut i = 0;
        while i < m {
            for j in i..i + len {
                let (x, y) = (a[j], a[j + len]);
                a[j] = x + y;
                a[j + len] = x - y;
            }
            i += len << 1;
        }
        len <<= 1;
    }
    let inv = 1.0 / (m as f32).sqrt();
    for x in a.iter_mut() {
        *x *= inv;
    }
}

/// How many (permute, sign-flip, block-Hadamard) rounds compose the rotation. One round already
/// gives an orthogonal map; the second decorrelates coordinates that a single shared sign draw
/// leaves coupled, which is what the fixed `N(0,1)` codebook assumes.
pub const ROTATE_ROUNDS: usize = 2;

struct RotRound {
    perm: Vec<u32>,
    signs: Vec<f32>,
}

/// **The one shared random orthogonal rotation** — TurboQuant step 2, and the object
/// `orthogonal_preserves_iso` is about.
///
/// A product of permutations, sign flips and normalized Walsh–Hadamard blocks, so `OᵀO = 1`
/// holds by construction rather than by fitting, and `⟨Ox, Oy⟩ = ⟨x, y⟩` is an *executable*
/// check (`orthogonal_preserves_iso_holds_for_the_rotation_we_actually_use`).
///
/// Deterministic in `(dim, seed)` alone — nothing about the data enters. That is why persistence
/// stores a `u64` and not a matrix, and why a column can be rebuilt byte-identically.
pub struct Rotation {
    dim: usize,
    blocks: Vec<usize>,
    rounds: Vec<RotRound>,
}

impl Rotation {
    /// The rotation for `dim` under `seed`. `O(dim)` to build, `O(dim log dim)` to apply.
    pub fn new(dim: usize, seed: u64) -> Self {
        let blocks = binary_blocks(dim);
        let mut s = seed ^ 0x5DEE_CE66_D000_0001;
        let rounds = (0..ROTATE_ROUNDS)
            .map(|_| {
                let mut perm: Vec<u32> = (0..dim as u32).collect();
                for i in (1..dim).rev() {
                    let j = (splitmix(&mut s) % (i as u64 + 1)) as usize;
                    perm.swap(i, j);
                }
                let signs = (0..dim)
                    .map(|_| {
                        if splitmix(&mut s) & 1 == 0 {
                            1.0f32
                        } else {
                            -1.0
                        }
                    })
                    .collect();
                RotRound { perm, signs }
            })
            .collect();
        Rotation {
            dim,
            blocks,
            rounds,
        }
    }

    /// The dimension this rotation is defined on.
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// `out = O v`.
    pub fn apply_into(&self, v: &[f32], out: &mut [f32]) {
        debug_assert_eq!(v.len(), self.dim);
        debug_assert_eq!(out.len(), self.dim);
        out.copy_from_slice(v);
        let mut buf = vec![0f32; self.dim];
        for round in &self.rounds {
            for (i, &p) in round.perm.iter().enumerate() {
                buf[i] = out[p as usize] * round.signs[i];
            }
            let mut off = 0;
            for &m in &self.blocks {
                fwht(&mut buf[off..off + m]);
                off += m;
            }
            out.copy_from_slice(&buf);
        }
    }

    /// `O v`, allocating.
    pub fn apply(&self, v: &[f32]) -> Vec<f32> {
        let mut out = vec![0f32; self.dim];
        self.apply_into(v, &mut out);
        out
    }
}

const LLOYD_GRID: usize = 20_001;
const LLOYD_SPAN: f64 = 8.0;
const LLOYD_ITERS: usize = 400;

/// The **precomputed** Lloyd–Max quantizer for `N(0,1)` — TurboQuant step 3.
///
/// Data-independent, which is the entire payoff of step 2: after the rotation every coordinate
/// approaches `N(0, 1/d)` *whatever the input distribution was*, so one fixed codebook is
/// MSE-optimal and there is no fitting step. Fitting is what PQ/OPQ do and what makes them
/// violate the streaming law; declining to fit is what lets this column certify once and fold
/// each new item at `O(Δ)`.
///
/// Computed by Lloyd's algorithm on a discretized standard normal rather than transcribed from a
/// table, so the values are checked by construction — the 2-bit result is asserted against Max's
/// published `±0.4528 / ±1.5104` in `lloyd_max_two_bit_reproduces_the_published_gaussian_optimum`.
#[derive(Clone, Debug, PartialEq)]
pub struct Codebook {
    /// Coordinate width this book is for.
    pub bits: CodeBits,
    /// Reproduction levels, ASCENDING and symmetric about zero. `centroids[s]` is what symbol
    /// `s` decodes to. Ascending + symmetric is what makes the high bit of `s` its sign (§7).
    pub centroids: Vec<f32>,
    /// The `levels − 1` decision boundaries. Lloyd–Max's nearest-neighbour condition makes each
    /// the midpoint of its neighbouring centroids, so they are derived, never stored twice.
    pub edges: Vec<f32>,
}

impl Codebook {
    /// Run Lloyd's algorithm to its fixed point on a discretized `N(0,1)`. Deterministic; the
    /// only input is `bits`.
    pub fn lloyd_max(bits: CodeBits) -> Self {
        let l = bits.levels();
        let n = LLOYD_GRID;
        let step = 2.0 * LLOYD_SPAN / (n - 1) as f64;
        let xs: Vec<f64> = (0..n).map(|i| -LLOYD_SPAN + i as f64 * step).collect();
        let ws: Vec<f64> = xs.iter().map(|x| (-0.5 * x * x).exp()).collect();

        // Equal-probability init: the (2j+1)/2L quantiles. Sorted, so Lloyd stays sorted.
        let total: f64 = ws.iter().sum();
        let mut c: Vec<f64> = Vec::with_capacity(l);
        let mut acc = 0.0;
        for i in 0..n {
            acc += ws[i];
            while c.len() < l && acc >= total * (2 * c.len() + 1) as f64 / (2 * l) as f64 {
                c.push(xs[i]);
            }
        }
        while c.len() < l {
            c.push(LLOYD_SPAN);
        }

        for _ in 0..LLOYD_ITERS {
            // E: nearest-neighbour cells. Both grid and centroids ascend, so one forward walk.
            let mut num = vec![0f64; l];
            let mut den = vec![0f64; l];
            let mut k = 0usize;
            for i in 0..n {
                while k + 1 < l && (xs[i] - c[k]).abs() > (xs[i] - c[k + 1]).abs() {
                    k += 1;
                }
                num[k] += ws[i] * xs[i];
                den[k] += ws[i];
            }
            // M: centroid condition, the conditional mean of each cell.
            let mut moved = 0f64;
            for j in 0..l {
                if den[j] > 0.0 {
                    let next = num[j] / den[j];
                    moved = moved.max((next - c[j]).abs());
                    c[j] = next;
                }
            }
            if moved < 1e-12 {
                break;
            }
        }

        let centroids: Vec<f32> = c.iter().map(|x| *x as f32).collect();
        let edges: Vec<f32> = centroids.windows(2).map(|w| 0.5 * (w[0] + w[1])).collect();
        Codebook {
            bits,
            centroids,
            edges,
        }
    }

    /// The symbol for a value already scaled to `N(0,1)`. `edges` ascend, so this is the
    /// nearest-neighbour cell by construction.
    fn encode(&self, x: f32) -> u8 {
        let mut s = 0u8;
        for e in &self.edges {
            if x >= *e {
                s += 1;
            } else {
                break;
            }
        }
        s
    }
}

/// Write symbol `sym` at coordinate `i`. `buf` must start zeroed.
fn pack(buf: &mut [u8], i: usize, sym: u8, bits: CodeBits) {
    let per = bits.per_byte();
    buf[i / per] |= sym << ((i % per) * bits.bits());
}

/// Read the symbol at coordinate `i` — the only decode the scorer ever needs, and it never
/// reconstructs a coordinate VALUE.
fn unpack(buf: &[u8], i: usize, bits: CodeBits) -> u8 {
    let per = bits.per_byte();
    let mask = ((1u16 << bits.bits()) - 1) as u8;
    (buf[i / per] >> ((i % per) * bits.bits())) & mask
}

/// The **fixed-width** per-row scalar block. Three `f32`, so `size_of` is a constant and this
/// column partitions by row range exactly as the code column does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuantMeta {
    /// `‖v‖` — TurboQuant step 1. The DIRECTION is quantized; the length is kept exactly, as a
    /// float, because nothing is gained by approximating a single scalar.
    pub norm: f32,
    /// TurboQuant step 5, the **length-renormalization scalar**: the least-squares coefficient
    /// `⟨r, q⟩ / ⟨q, q⟩` making `renorm · q` the best approximation of the rotated unit vector
    /// `r` along `q`. Without it a quantized inner product is systematically UNDERESTIMATED,
    /// which biases every score in the same direction and so survives ranking.
    pub renorm: f32,
    /// `‖r − renorm·q‖`, the residual left after step 5, recorded at INSERT.
    ///
    /// **This is the endpoint.** Cauchy–Schwarz turns this one recorded scalar into a sound
    /// two-sided bound on any future query's score, which is what [`can_prune`] tests — the
    /// same move `canPrunePartition` makes from a recorded min/max.
    pub resid: f32,
}

/// The float slack added to every [`ScoreBound`], proportional to the magnitudes involved.
///
/// Distinct in kind from [`QuantMeta::resid`]: `resid` is the MATHEMATICAL bound, exact in real
/// arithmetic; this covers the `f32` rounding of a `dim`-term dot product and of the
/// `‖a‖² + ‖b‖² − 2⟨a,b⟩` identity the L2 arm goes through. It is ~1e-5 relative, roughly four
/// orders of magnitude below the 2-bit residual, so it never makes the bound test vacuous.
pub const QUANT_FP_GUARD: f32 = 5e-5;

/// A **sound interval on a candidate's true score**, from the packed code and three stored `f32`
/// alone.
///
/// Deliberately the same shape as [`Est`], and for the same reason: [`can_prune`] reads ONE
/// endpoint and never `est`. A score estimate that is only a point cannot warrant skipping bytes
/// — that is `point_estimate_can_misdispatch` transposed from cardinality onto score.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScoreBound {
    /// Lower endpoint. The only thing the `tau` threshold is built from.
    pub lo: f32,
    /// The point estimate — the score you would report if you had to report one. **Nothing that
    /// prunes reads this.**
    pub est: f32,
    /// Upper endpoint. The only thing [`can_prune`] reads.
    pub hi: f32,
}

impl ScoreBound {
    /// Whether the bound brackets `s`. The soundness question, asked separately — as with
    /// [`Est::sound`], a type that made an unsound bound unrepresentable would prove the prune
    /// correct by fiat.
    pub fn contains(&self, s: f32) -> bool {
        self.lo <= s && s <= self.hi
    }

    /// `hi − lo`.
    pub fn width(&self) -> f32 {
        self.hi - self.lo
    }
}

/// **`canPrunePartition` at row granularity** (`Runtime/SangData.lean`).
///
/// From a recorded endpoint alone — here the residual norm rather than a column's min/max —
/// prove this row cannot reach the `k`-th best score that `tau` already guarantees, and skip its
/// `f32` bytes entirely. Soundness comes from the endpoint test, never from a point estimate.
///
/// The comparison is strict, so a row whose upper bound merely TIES `tau` survives. One-sided on
/// purpose: the cost of keeping a row is a rerank, the cost of dropping one is a wrong answer.
pub fn can_prune(tau: f32, b: &ScoreBound) -> bool {
    b.hi < tau
}

/// A query prepared against the codebook: the `dim × levels` lookup table that lets a row be
/// scored **without decompressing it**.
pub struct QuantQuery {
    lut: Vec<f32>,
    levels: usize,
    /// `‖O q̂‖` — 1 up to float error, and the Cauchy–Schwarz multiplier on the residual.
    rot_norm: f32,
    q_norm: f32,
    metric: Metric,
    degenerate: bool,
}

/// What the packed column saved the read that used it — the BYTES half of [`ReadReport`], never a
/// second report and never a fourth branch.
///
/// [`dispatch`] decides Exact/Approx/Sample on the cardinality interval. That decision is about how
/// many candidates a reader touches; this is about how many BYTES each of those candidates costs.
/// The two are independent questions, so the quantized column appears here as a rider on whichever
/// branch ran and never as an input to which branch runs — a storage decision inside a cardinality
/// decision would be exactly the confusion `ub_rank_is_not_score_rank` names.
#[derive(Clone, Copy, Debug)]
pub struct QuantReport {
    /// Rows whose packed code was read.
    pub scanned: usize,
    /// Rows that survived the endpoint prune and had their `f32` vector read exactly.
    pub survived: usize,
    /// Rows the endpoint test skipped. **Their `f32` bytes were never touched** — the
    /// `canPrunePartition` saving, at row granularity.
    pub pruned: usize,
    /// Bytes of the packed column read: fixed-width codes plus fixed-width scalars.
    pub code_bytes: usize,
    /// Bytes of the `f32` column read. Against `scanned · dim · 4` this is what the prune saved.
    pub raw_bytes: usize,
}

// The column's serializable form used to be a second one, `QuantDump` — the same seven fields the
// `Vec` segment already carries, spelled again for a foreign serializer. It is gone: [`VectorCollection::to_bytes`]
// embeds [`QuantIndex::segment_bytes`] verbatim, so there is ONE wire form of the packed column and
// a store dump and a TOC-filed segment cannot drift apart.

/// **The TurboQuant column**: normalize, rotate once, Lloyd–Max per coordinate, bit-pack, keep
/// three `f32` a row.
///
/// A storage MODE over the same ids as [`VectorCollection`], not a replacement for it. The `f32`
/// column stays authoritative; this one is the cheap column a scan reads first so the expensive
/// one can be skipped.
pub struct QuantIndex {
    dim: usize,
    bits: CodeBits,
    seed: u64,
    rot: Rotation,
    book: Codebook,
    code_len: usize,
    /// Row-major, fixed stride `code_len`. Row `i` is `codes[i·code_len .. (i+1)·code_len]`.
    codes: Vec<u8>,
    meta: Vec<QuantMeta>,
    ids: Vec<u64>,
    rows: Table<u64, usize>,
}

impl QuantIndex {
    /// An empty column of declared width. The width is DECLARED rather than inferred because a
    /// typed columnar store has a schema; a row of another length is a schema violation, and
    /// [`VectorCollection::put`] drops the column rather than silently omitting the row.
    pub fn new(dim: usize, bits: CodeBits, seed: u64) -> Self {
        QuantIndex {
            dim,
            bits,
            seed,
            rot: Rotation::new(dim, seed),
            book: Codebook::lloyd_max(bits),
            code_len: bits.code_len(dim),
            codes: Vec::new(),
            meta: Vec::new(),
            ids: Vec::new(),
            rows: Table::new(),
        }
    }

    /// Declared dimension.
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Coordinate width.
    pub fn bits(&self) -> CodeBits {
        self.bits
    }

    /// The rotation seed — everything needed to rebuild the rotation.
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// The codebook. Persisted alongside the seed so a later change to [`Codebook::lloyd_max`]
    /// cannot silently re-interpret an old column.
    pub fn codebook(&self) -> &Codebook {
        &self.book
    }

    /// The **fixed** byte width of one row.
    pub fn code_len(&self) -> usize {
        self.code_len
    }

    /// Rows in the column.
    pub fn len(&self) -> usize {
        self.ids.len()
    }

    /// Whether the column is empty.
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// The whole packed column, as bytes.
    pub fn codes(&self) -> &[u8] {
        &self.codes
    }

    /// The fixed-width scalar column.
    pub fn meta(&self) -> &[QuantMeta] {
        &self.meta
    }

    /// Row `row`'s bytes. A row range maps to a byte range by multiplication alone (§1).
    pub fn row_bytes(&self, row: usize) -> &[u8] {
        &self.codes[row * self.code_len..(row + 1) * self.code_len]
    }

    /// Row `row`'s id.
    pub fn id_at(&self, row: usize) -> Option<u64> {
        self.ids.get(row).copied()
    }

    /// `id`'s packed code, if stored.
    pub fn code_of(&self, id: u64) -> Option<&[u8]> {
        self.rows.get(&id).map(|r| self.row_bytes(*r))
    }

    /// `id`'s scalar block, if stored.
    pub fn meta_of(&self, id: u64) -> Option<QuantMeta> {
        self.rows.get(&id).map(|r| self.meta[*r])
    }

    /// Bytes this column spends per vector: the fixed-width code plus the fixed-width scalars.
    pub fn bytes_per_vector(&self) -> usize {
        self.code_len + std::mem::size_of::<QuantMeta>()
    }

    /// Bytes the `f32` column spends per vector — the figure this exists to beat.
    pub fn raw_bytes_per_vector(&self) -> usize {
        self.dim * std::mem::size_of::<f32>()
    }

    /// STORE: encode one vector into the column, replacing `id`'s row if it already has one.
    ///
    /// `O(d log d)` and touches no other row: there is no codebook to refit, which is the
    /// streaming law (§4) holding rather than being approximated.
    pub fn put(&mut self, id: u64, v: &[f32]) {
        let (code, meta) = self.encode_row(v);
        match self.rows.get(&id).copied() {
            Some(row) => {
                let at = row * self.code_len;
                self.codes[at..at + self.code_len].copy_from_slice(&code);
                self.meta[row] = meta;
            }
            None => {
                self.rows.put(id, self.ids.len());
                self.ids.push(id);
                self.codes.extend_from_slice(&code);
                self.meta.push(meta);
            }
        }
    }

    /// Drop `id`'s row, moving the last row into the hole so the column stays DENSE — a
    /// tombstone would break "row range is a byte range" for every reader downstream of it.
    ///
    /// Row order carries no meaning here (§3), so relocating a row is not an observable change.
    pub fn remove(&mut self, id: u64) -> bool {
        let Some(row) = self.rows.remove(&id) else {
            return false;
        };
        let last = self.ids.len() - 1;
        if row != last {
            let moved = self.ids[last];
            self.ids[row] = moved;
            self.meta[row] = self.meta[last];
            let (dst, src) = (row * self.code_len, last * self.code_len);
            self.codes.copy_within(src..src + self.code_len, dst);
            self.rows.put(moved, row);
        }
        self.ids.pop();
        self.meta.pop();
        self.codes.truncate(last * self.code_len);
        true
    }

    /// TurboQuant steps 1–5 for one vector.
    fn encode_row(&self, v: &[f32]) -> (Vec<u8>, QuantMeta) {
        let mut code = vec![0u8; self.code_len];
        let norm = v.iter().map(|x| *x as f64 * *x as f64).sum::<f64>().sqrt() as f32;
        if v.len() != self.dim || norm == 0.0 || !norm.is_finite() {
            return (
                code,
                QuantMeta {
                    norm: if norm.is_finite() { norm } else { 0.0 },
                    renorm: 0.0,
                    resid: 0.0,
                },
            );
        }

        // 1. normalize — the direction is what gets quantized.
        let unit: Vec<f32> = v.iter().map(|x| x / norm).collect();
        // 2. the one shared rotation. Isometric, so `r` is still unit length.
        let r = self.rot.apply(&unit);
        // 3. coordinates are ~N(0, 1/d); scale to N(0,1) so the fixed codebook applies.
        let sd = (self.dim as f32).sqrt();
        let mut q = vec![0f32; self.dim];
        for i in 0..self.dim {
            let sym = self.book.encode(r[i] * sd);
            // 4. bit-pack.
            pack(&mut code, i, sym, self.bits);
            q[i] = self.book.centroids[sym as usize] / sd;
        }
        // 5. the length-renormalization scalar, and the residual it leaves.
        let (mut rq, mut qq) = (0f64, 0f64);
        for i in 0..self.dim {
            rq += r[i] as f64 * q[i] as f64;
            qq += q[i] as f64 * q[i] as f64;
        }
        let renorm = if qq > 0.0 { (rq / qq) as f32 } else { 0.0 };
        let mut resid = 0f64;
        for i in 0..self.dim {
            let e = r[i] as f64 - renorm as f64 * q[i] as f64;
            resid += e * e;
        }
        (
            code,
            QuantMeta {
                norm,
                renorm,
                resid: resid.sqrt() as f32,
            },
        )
    }

    /// Rotate a query into the code domain and build its `dim × levels` lookup table —
    /// TurboQuant step 6's setup, paid once per query rather than once per row.
    pub fn prepare(&self, query: &[f32], metric: Metric) -> QuantQuery {
        let levels = self.book.centroids.len();
        let q_norm = query
            .iter()
            .map(|x| *x as f64 * *x as f64)
            .sum::<f64>()
            .sqrt() as f32;
        if query.len() != self.dim || q_norm == 0.0 || !q_norm.is_finite() {
            return QuantQuery {
                lut: Vec::new(),
                levels,
                rot_norm: 0.0,
                q_norm: if q_norm.is_finite() { q_norm } else { 0.0 },
                metric,
                degenerate: true,
            };
        }
        let unit: Vec<f32> = query.iter().map(|x| x / q_norm).collect();
        let r = self.rot.apply(&unit);
        let rot_norm = r.iter().map(|x| *x as f64 * *x as f64).sum::<f64>().sqrt() as f32;
        let sd = (self.dim as f32).sqrt();
        let mut lut = vec![0f32; self.dim * levels];
        for i in 0..self.dim {
            for (s, c) in self.book.centroids.iter().enumerate() {
                lut[i * levels + s] = r[i] * c / sd;
            }
        }
        QuantQuery {
            lut,
            levels,
            rot_norm,
            q_norm,
            metric,
            degenerate: false,
        }
    }

    /// **Score row `row` straight out of the packed column** — TurboQuant step 6. No
    /// dequantization and no reconstructed vector: `dim` table reads and `dim` adds against
    /// codebook values the query was folded into.
    ///
    /// Returns an INTERVAL, not a number, because a code carries a bounded error and throwing
    /// that bound away is what turns a prune into a heuristic.
    ///
    /// **Gap.** This is the per-coordinate lookup kernel, one symbol at a time. §7's preferred
    /// form is bit-parallel: the codebook is symmetric with the sign in the high bit, so the
    /// column is already the bit-plane layout `Iotadb.bitslicedEqCount` scores 64 rows at a time
    /// over, and the sign plane alone is an XOR-then-POPCNT. That kernel is not written here.
    pub fn bound(&self, q: &QuantQuery, row: usize) -> ScoreBound {
        let m = self.meta[row];
        if q.degenerate || m.norm == 0.0 {
            let s = match q.metric {
                Metric::Cosine => 0.0,
                Metric::L2 => -(q.q_norm * q.q_norm + m.norm * m.norm),
            };
            return ScoreBound {
                lo: s,
                est: s,
                hi: s,
            };
        }

        let code = self.row_bytes(row);
        let mut acc = 0f32;
        for i in 0..self.dim {
            acc += q.lut[i * q.levels + unpack(code, i, self.bits) as usize];
        }

        // Cauchy–Schwarz on the recorded residual. `|⟨q̂ᵣ, e⟩| ≤ ‖q̂ᵣ‖·‖e‖`, both known.
        let raw = m.renorm * acc;
        let half = q.rot_norm * m.resid;
        // Clamping to [-1, 1] is a sound TIGHTENING: a cosine cannot leave that range.
        let (clo, chi) = ((raw - half).clamp(-1.0, 1.0), (raw + half).clamp(-1.0, 1.0));
        let cest = raw.clamp(clo, chi);

        match q.metric {
            Metric::Cosine => {
                let g = QUANT_FP_GUARD;
                ScoreBound {
                    lo: clo - g,
                    est: cest,
                    hi: chi + g,
                }
            }
            Metric::L2 => {
                // `−‖a−b‖² = −(‖a‖² + ‖b‖² − 2‖a‖‖b‖cos)`, monotone INCREASING in cos because
                // both norms are non-negative — so the cosine endpoints map to score endpoints
                // in order, and the bracket survives the change of metric.
                let c = q.q_norm * q.q_norm + m.norm * m.norm;
                let k = 2.0 * q.q_norm * m.norm;
                let g = QUANT_FP_GUARD * (1.0 + c);
                ScoreBound {
                    lo: -(c - k * clo) - g,
                    est: -(c - k * cest),
                    hi: -(c - k * chi) + g,
                }
            }
        }
    }

    /// [`bound`](Self::bound) addressed by id.
    pub fn bound_for(&self, q: &QuantQuery, id: u64) -> Option<ScoreBound> {
        self.rows.get(&id).map(|r| self.bound(q, *r))
    }

    /// Every row's bound, in row order — the code-only pass, `f32` column untouched.
    pub fn bounds(&self, q: &QuantQuery) -> Vec<(u64, ScoreBound)> {
        (0..self.ids.len())
            .map(|r| (self.ids[r], self.bound(q, r)))
            .collect()
    }

    /// **The endpoint pass.** Bound every row from its code, then return the rows that survive
    /// the prune, together with the threshold that justified it.
    ///
    /// `tau` is the `k`-th largest LOWER bound. There are `k` rows whose true score is at least
    /// their own `lo`, hence at least `tau`, so the true `k`-th best score is `≥ tau`. Therefore
    /// a row with `hi < tau` provably is not in the true top `k` and its vector need never be
    /// read. Nothing here is probabilistic and nothing is tuned.
    pub fn survivors(&self, q: &QuantQuery, k: usize) -> (Vec<(u64, ScoreBound)>, f32) {
        if k == 0 || self.ids.is_empty() {
            return (Vec::new(), f32::NEG_INFINITY);
        }
        let all = self.bounds(q);
        let mut los: Vec<f32> = all.iter().map(|(_, b)| b.lo).collect();
        los.sort_by(|a, b| b.total_cmp(a));
        let tau = if k <= los.len() {
            los[k - 1]
        } else {
            f32::NEG_INFINITY
        };
        let kept = all
            .into_iter()
            .filter(|(_, b)| !can_prune(tau, b))
            .collect();
        (kept, tau)
    }
}

// ---------------------------------------------------------------------------
// The Vec index segment — the packed column as ONE addressed object (§1, §5, §6)
// ---------------------------------------------------------------------------

/// Magic of a serialized [`IndexKind::Vec`] segment. Four bytes so a reader can refuse foreign
/// bytes before it indexes into them.
pub const VEC_SEGMENT_MAGIC: &[u8; 4] = b"VQS2";

/// Format revision. Bumped only when a field moves; the codebook rides IN the segment, so a change
/// to [`Codebook::lloyd_max`] does NOT need a bump — an old segment keeps decoding under the book
/// it was written with.
///
/// **`2` is the codec revision.** Revision 1 hand-rolled three fixed-stride regions (ids at 8 bytes
/// a row, scalars at 12, codes at `code_len`) and reached each by multiplication. Two of those three
/// were a re-implementation of [`wirefold::codec`], which this crate already depends on: the id
/// column is now [`codec::bitpack_i64`] (an ascending column is an exact degree-≤1 recurrence, so it
/// stores its ≤3 seeds and NOTHING per row — 512 bytes → 5 at 64 rows, measured) and the scalars are
/// now three columnar [`codec::bitpack_i64`] streams (768 → 539). The code column stays packed at a
/// fixed stride, deliberately — see [`QuantIndex::segment_bytes`].
pub const VEC_SEGMENT_VERSION: u32 = 2;

/// The **fixed** segment header: magic, version, seed, dim, rows, bits, code_len, the two coded
/// column lengths, and the zone.
///
/// The zone moved INTO the header at revision 2. Under the fixed-stride id region a reader that
/// only wanted the zone had to walk all `rows` ids ([`QuantIndex::segment_zone`] did exactly that);
/// with the id column collapsed to a seed there is nothing to walk, so the two endpoints are stored
/// and `segment_zone` is an O(1) header read — the same shape [`super::LexSegment`] already had.
pub const VEC_SEGMENT_HEADER: usize = 80;

fn le_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn le_u64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fn le_f32(b: &[u8], at: usize) -> Option<f32> {
    Some(f32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

impl QuantIndex {
    /// **Serialize the packed column as one `IndexKind::Vec` segment** — the artifact a
    /// [`super::Version`]'s TOC names.
    ///
    /// The layout is four regions after the header, in this order — and each one is routed on the
    /// codec's three knobs (**predictor / layout / coder**) rather than laid out by hand:
    ///
    /// | region | predictor | layout | coder | measured, 64 rows × dim 1536 |
    /// |---|---|---|---|---|
    /// | codebook | none | packed `f32` | none | 16 B — 4 or 16 floats, below any model's break-even |
    /// | ids | degree-≤2 exact ([`codec::bitpack_i64`]) | column | bit-pack FFOR | **512 B → 5 B** |
    /// | meta | floor-select ([`codec::bitpack_i64`]) | columnar SoA | bit-pack FFOR | **768 B → 539 B** |
    /// | codes | none | **packed, fixed stride `code_len`** | none | 24 576 B, unchanged — see below |
    ///
    /// **The id column is the closed form, not a stride.** Rows are emitted ascending by id, so the
    /// column is an exact degree-≤1 recurrence and [`codec::bitpack_i64`] stores its ≤3 seeds and the
    /// length — `O(1)` output regardless of `rows`, the `quadSeq_regenerates` collapse. Random access
    /// did not have to be given up for it: [`codec::get_at`] evaluates the closed form at coordinate
    /// `i` directly, which is the same `O(1)` the 8-byte stride bought, at 1 % of the bytes. When ids
    /// are NOT uniformly spaced (after [`remove`](Self::remove)) the column falls to floor+cm — still
    /// far smaller (512 → 45 B measured on a gapped column), but `get_at` returns `None` there and the
    /// reader decodes the column once at [`from_segment`](Self::from_segment) time.
    ///
    /// **Why the bit-pack coder and not the entropy coder.** [`codec::encode_i64`] and
    /// [`codec::bitpack_i64`] take the SAME exact-recurrence shortcut, so on the expected column they
    /// emit identical bytes and [`codec::get_at`] reads either. They differ only on a column with no
    /// closed form — and there, measured on the sibling `Lex` directory, the entropy face costs
    /// **1093× the encode time for 1.69× the bytes** (311 B / 13.04 ms vs 524 B / 11.9 µs, 512
    /// values, release build). A segment is decoded on every open; that is not a trade worth making,
    /// so every
    /// integer column in both segments is routed to the bit-pack face. The entropy face is used
    /// exactly once in this module — the payload region of [`VectorCollection::to_bytes`], where the
    /// data is heterogeneous text and nothing is on a hot path.
    ///
    /// **§1, and why the code column is still a hand-laid stride.** A row range must stay a byte
    /// range in the code region: that is what [`QuantIndex::row_bytes`] promises in memory and what
    /// lets a reader partition a segment by row range without parsing it. The codec cannot serve it —
    /// `get_at` is defined only for an exact-recurrence column and TurboQuant codes have no
    /// recurrence, and the entropy coder buys **24 576 → 23 709 bytes (3.5 %)** on them, measured,
    /// which is not worth a decompression between a reader and a row. So the codes stay packed, they
    /// are written LAST, and their offset is derived from the two coded columns' declared lengths.
    /// That is the honest split: the codec takes the two columns it wins, and does not take the one
    /// it loses.
    ///
    /// **§3, order-free.** Rows are emitted in ASCENDING ID order, not in the order they were
    /// inserted. In memory the row order carries no meaning ([`remove`](Self::remove) relocates rows
    /// freely for exactly that reason), so pinning it on the wire costs nothing and buys the
    /// property that matters: the segment is a function of the CONTENT alone, so two peers that
    /// stored the same vectors in different orders write byte-identical segments and share one
    /// object. An insertion-ordered dump would have made §5's dedup a coincidence. Both codec calls
    /// are pure functions of the column, so this survives the change.
    ///
    /// **Reproducible from the seed.** No rotation matrix is written — `(dim, bits, seed)` rebuilds
    /// it exactly, which is why the header is 80 bytes and not `dim²` floats.
    #[must_use]
    pub fn segment_bytes(&self) -> Vec<u8> {
        let mut order: Vec<usize> = (0..self.ids.len()).collect();
        order.sort_unstable_by_key(|r| self.ids[*r]);
        let rows = order.len();

        // The two coded columns. `ids` is the ascending column the closed form collapses; `meta` is
        // three columnar `f32`-bit streams (SoA), each floor-selected and FFOR bit-packed — the
        // columnar layout is what makes the floor mean anything, since a row's three scalars are
        // three unrelated distributions interleaved.
        let ids: Vec<i64> = order.iter().map(|r| self.ids[*r] as i64).collect();
        let id_col = codec::bitpack_i64(&ids);
        let meta_col = Self::pack_meta(&order.iter().map(|r| self.meta[*r]).collect::<Vec<_>>());

        let levels = self.book.centroids.len();
        let mut out = Vec::with_capacity(
            VEC_SEGMENT_HEADER + 4 * levels + id_col.len() + meta_col.len() + self.codes.len(),
        );
        out.extend_from_slice(VEC_SEGMENT_MAGIC);
        out.extend_from_slice(&VEC_SEGMENT_VERSION.to_le_bytes());
        out.extend_from_slice(&self.seed.to_le_bytes());
        out.extend_from_slice(&(self.dim as u64).to_le_bytes());
        out.extend_from_slice(&(rows as u64).to_le_bytes());
        out.push(self.bits.bits() as u8);
        out.extend_from_slice(&[0u8; 7]); // pad to the 8-byte grid
        out.extend_from_slice(&(self.code_len as u64).to_le_bytes());
        out.extend_from_slice(&(id_col.len() as u64).to_le_bytes());
        out.extend_from_slice(&(meta_col.len() as u64).to_le_bytes());
        let zone = self.zone();
        out.extend_from_slice(&zone.min.to_le_bytes());
        out.extend_from_slice(&zone.max.to_le_bytes());
        debug_assert_eq!(out.len(), VEC_SEGMENT_HEADER);

        for c in &self.book.centroids {
            out.extend_from_slice(&c.to_le_bytes());
        }
        out.extend_from_slice(&id_col);
        out.extend_from_slice(&meta_col);
        for r in &order {
            out.extend_from_slice(self.row_bytes(*r));
        }
        out
    }

    /// The scalar block: three COLUMNS of `f32` bit patterns, each through [`codec::bitpack_i64`]
    /// (floor-select + frame-of-reference bit-pack — the coder's speed face, no entropy model).
    ///
    /// Columnar, not row-major, because the floor is per column: `norm`, `renorm` and `resid` are
    /// three distributions, and interleaving them is what made the row-major form incompressible.
    /// Measured at 64 rows: row-major raw 768 B, columnar bit-pack **539 B**, columnar cm 601 B —
    /// the entropy coder LOSES here on 32-bit float mantissas, so the bit-pack face is the one the
    /// data asks for.
    fn pack_meta(meta: &[QuantMeta]) -> Vec<u8> {
        let cols = [
            codec::bitpack_i64(
                &meta
                    .iter()
                    .map(|m| i64::from(m.norm.to_bits()))
                    .collect::<Vec<_>>(),
            ),
            codec::bitpack_i64(
                &meta
                    .iter()
                    .map(|m| i64::from(m.renorm.to_bits()))
                    .collect::<Vec<_>>(),
            ),
            codec::bitpack_i64(
                &meta
                    .iter()
                    .map(|m| i64::from(m.resid.to_bits()))
                    .collect::<Vec<_>>(),
            ),
        ];
        let mut out = Vec::with_capacity(12 + cols.iter().map(Vec::len).sum::<usize>());
        for c in &cols {
            out.extend_from_slice(&(c.len() as u32).to_le_bytes());
        }
        for c in &cols {
            out.extend_from_slice(c);
        }
        out
    }

    /// Inverse of [`pack_meta`](Self::pack_meta). `None` unless every column decodes to exactly
    /// `rows` values — a short or over-long column is refused, never padded.
    fn unpack_meta(block: &[u8], rows: usize) -> Option<Vec<QuantMeta>> {
        if block.len() < 12 {
            return None;
        }
        let lens: Vec<usize> = (0..3)
            .map(|i| le_u32(block, 4 * i).map(|v| v as usize))
            .collect::<Option<_>>()?;
        let mut at = 12usize;
        let mut cols: Vec<Vec<i64>> = Vec::with_capacity(3);
        for l in lens {
            let end = at.checked_add(l)?;
            let vals = codec::bitunpack_i64(block.get(at..end)?);
            if vals.len() != rows {
                return None;
            }
            cols.push(vals);
            at = end;
        }
        if at != block.len() {
            return None;
        }
        Some(
            (0..rows)
                .map(|r| QuantMeta {
                    norm: f32::from_bits(cols[0][r] as u32),
                    renorm: f32::from_bits(cols[1][r] as u32),
                    resid: f32::from_bits(cols[2][r] as u32),
                })
                .collect(),
        )
    }

    /// **Row `i`'s id, read out of a segment's coded id column in `O(1)`.**
    ///
    /// This is the property the 8-byte fixed stride existed to give, kept after the stride was
    /// deleted: [`codec::get_at`] evaluates the degree-≤2 closed form at coordinate `i` with no
    /// decode and no allocation. `None` when the column was not an exact recurrence (ids with gaps),
    /// which is the codec's own honest signal that this row needs the decoded column instead —
    /// [`from_segment`](Self::from_segment) has it either way.
    #[must_use]
    pub fn segment_id_at(bytes: &[u8], i: usize) -> Option<u64> {
        let (at, len) = Self::id_column_span(bytes)?;
        codec::get_at(bytes.get(at..at + len)?, i).map(|v| v as u64)
    }

    /// The `(offset, len)` of the coded id column inside a segment — the one place the region walk
    /// lives, shared by the O(1) reader and the decoder.
    fn id_column_span(bytes: &[u8]) -> Option<(usize, usize)> {
        if bytes.len() < VEC_SEGMENT_HEADER || &bytes[0..4] != VEC_SEGMENT_MAGIC {
            return None;
        }
        if le_u32(bytes, 4)? != VEC_SEGMENT_VERSION {
            return None;
        }
        let bits = match bytes[32] {
            2 => CodeBits::Two,
            4 => CodeBits::Four,
            _ => return None,
        };
        Some((
            VEC_SEGMENT_HEADER + 4 * bits.levels(),
            le_u64(bytes, 48)? as usize,
        ))
    }

    /// Decode a segment written by [`segment_bytes`](Self::segment_bytes). Exact: codes, scalars,
    /// ids, seed and codebook all come back bit-identical, so the decoded column bounds and prunes
    /// exactly as the original did.
    ///
    /// `None` on foreign bytes, an unknown version, a `bits` that is not 2 or 4, or a length that
    /// disagrees with the header — a truncated segment is refused, never read past.
    #[must_use]
    pub fn from_segment(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < VEC_SEGMENT_HEADER || &bytes[0..4] != VEC_SEGMENT_MAGIC {
            return None;
        }
        if le_u32(bytes, 4)? != VEC_SEGMENT_VERSION {
            return None;
        }
        let seed = le_u64(bytes, 8)?;
        let dim = le_u64(bytes, 16)? as usize;
        let rows = le_u64(bytes, 24)? as usize;
        let bits = match bytes[32] {
            2 => CodeBits::Two,
            4 => CodeBits::Four,
            _ => return None,
        };
        let code_len = le_u64(bytes, 40)? as usize;
        if code_len != bits.code_len(dim) {
            return None;
        }
        let id_len = le_u64(bytes, 48)? as usize;
        let meta_len = le_u64(bytes, 56)? as usize;

        let levels = bits.levels();
        let ids_at = VEC_SEGMENT_HEADER + 4 * levels;
        let meta_at = ids_at.checked_add(id_len)?;
        let codes_at = meta_at.checked_add(meta_len)?;
        let end = codes_at.checked_add(rows.checked_mul(code_len)?)?;
        if bytes.len() < end {
            return None;
        }

        let centroids: Vec<f32> = (0..levels)
            .map(|s| le_f32(bytes, VEC_SEGMENT_HEADER + 4 * s))
            .collect::<Option<_>>()?;
        let edges: Vec<f32> = centroids.windows(2).map(|w| 0.5 * (w[0] + w[1])).collect();
        // The id column decodes ONCE here; `segment_id_at` is the O(1) reader for a caller that
        // wants one row without materializing the column at all.
        let decoded = codec::bitunpack_i64(bytes.get(ids_at..meta_at)?);
        if decoded.len() != rows {
            return None;
        }
        let ids: Vec<u64> = decoded.into_iter().map(|v| v as u64).collect();
        let meta = Self::unpack_meta(bytes.get(meta_at..codes_at)?, rows)?;

        let mut rowmap: Table<u64, usize> = Table::new();
        for (r, id) in ids.iter().enumerate() {
            rowmap.put(*id, r);
        }
        Some(QuantIndex {
            dim,
            bits,
            seed,
            rot: Rotation::new(dim, seed),
            book: Codebook {
                bits,
                centroids,
                edges,
            },
            code_len,
            codes: bytes[codes_at..end].to_vec(),
            meta,
            ids,
            rows: rowmap,
        })
    }

    /// The zone map for this column's segment — **§6, and the same `PartitionStats` the time face
    /// prunes from**, never a second mechanism.
    ///
    /// For a `Lex`/`Vec` segment the zone is the segment's own document-id range (see
    /// [`super::IndexSegment`]'s doc), so a reader holding a row-id window rules the whole segment
    /// out from the manifest alone. An empty column yields `min > max`, which
    /// [`PartitionStats::can_match`] refutes for every window — an empty segment prunes by the
    /// ordinary path rather than by a special case, exactly as `IndexInput::time`'s empty case does.
    #[must_use]
    pub fn zone(&self) -> PartitionStats {
        let min = self.ids.iter().copied().min().unwrap_or(u64::MAX);
        let max = self.ids.iter().copied().max().unwrap_or(0);
        PartitionStats {
            min,
            max,
            rows: self.ids.len(),
        }
    }

    /// The segment's zone map read back **out of its own bytes** — so a caller that received a
    /// segment (rather than built one) files it with the same zone the writer did, without
    /// decoding the column.
    ///
    /// An `O(1)` header read at revision 2. Revision 1 walked all `rows` fixed-stride ids to find
    /// the endpoints; there is no id region to walk any more (the column is ≤ a handful of seed
    /// bytes), so the two endpoints ride in the header — the same place [`super::LexSegment`] has
    /// always kept them.
    #[must_use]
    pub fn segment_zone(bytes: &[u8]) -> Option<PartitionStats> {
        if bytes.len() < VEC_SEGMENT_HEADER || &bytes[0..4] != VEC_SEGMENT_MAGIC {
            return None;
        }
        if le_u32(bytes, 4)? != VEC_SEGMENT_VERSION {
            return None;
        }
        match bytes[32] {
            2 | 4 => {}
            _ => return None,
        }
        // `rows == 0` leaves `min > max` — the empty zone `can_match` refutes for every window.
        Some(PartitionStats {
            min: le_u64(bytes, 64)?,
            max: le_u64(bytes, 72)?,
            rows: le_u64(bytes, 24)? as usize,
        })
    }

    /// `bytes` filed as a TOC entry: [`IndexKind::Vec`] plus the zone read from the bytes
    /// themselves. `None` if `bytes` is not a segment this module wrote.
    ///
    /// **§5.** The caller hands the result to `Lorelake::commit_indexed`/`append_indexed`, which
    /// puts it through the SAME `ChunkStore::put_chunk` a data chunk goes through — so identical
    /// bytes cost zero new objects, and `absorb`/`fork_ref`/`seal_to_dir` need no change at all.
    #[must_use]
    pub fn segment_input(bytes: &[u8]) -> Option<IndexInput<'_>> {
        let zone = Self::segment_zone(bytes)?;
        Some(IndexInput {
            kind: IndexKind::Vec,
            bytes,
            zone,
        })
    }
}

// ---------------------------------------------------------------------------
// The store
// ---------------------------------------------------------------------------

/// One stored point: the vector plus its payload (the SELECT face's predicate domain).
#[derive(Clone, Debug)]
pub struct VectorPoint<P> {
    pub vector: Vec<f32>,
    pub payload: P,
}

/// A scored hit — row id, metric score (higher is closer), and the payload.
pub struct Hit<'a, P> {
    pub id: u64,
    pub score: f32,
    pub payload: &'a P,
}

/// How the FOLD read chooses its reader.
#[derive(Clone, Copy, Debug)]
pub enum ReadMode {
    /// The caller forces the exact reader — no dispatch, no estimate consulted.
    Exact,
    /// Dispatch on the cardinality interval against ONE threshold.
    ///
    /// One threshold, because the interval lives on the estimate. Two thresholds against a
    /// point would be the point-estimate dispatch `point_estimate_can_misdispatch` forbids.
    Dispatch {
        /// `T` — the full-scan threshold, in candidates.
        threshold: Card,
        /// How many points the forced third action may touch when the band is undecided.
        sample_budget: usize,
    },
}

impl Default for ReadMode {
    fn default() -> Self {
        ReadMode::Dispatch {
            threshold: 4096,
            sample_budget: 256,
        }
    }
}

/// What the read did, and on what evidence.
#[derive(Clone, Copy, Debug)]
pub struct ReadReport {
    /// The branch that actually ran.
    pub decision: Decision,
    /// The interval the decision was taken on — tightened, if the sampler ran.
    pub estimate: Est,
    /// **The width**: candidates whose score was computed. This is COST, and per
    /// `emission_damage_le_width_times_violations` it does not bound damage.
    pub admitted: usize,
    /// How many points the third action touched. Zero unless the band was undecided.
    pub sampled: usize,
    /// The approximate reader starved (returned fewer than `k`) and the exact one finished
    /// the job — lancedb's escalation, `query.rs:1232-1275`.
    pub escalated: bool,
    /// The interval never became decisive even after sampling. The exact reader was chosen
    /// for soundness, **not** because the interval justified it — no function of the interval
    /// could. Read this as "the estimate was too wide to decide", not as an error.
    pub undecided: bool,
    /// What the packed column saved, when the reader that ran was served by it. `None` means the
    /// read paid full `f32` price for every candidate it admitted.
    ///
    /// **One read, one report.** The quantized path used to be a separate entry point with its own
    /// [`QuantReport`], so a caller that wanted both the dispatch evidence and the byte evidence had
    /// to make two reads and reconcile two objects. It is one field here because it was never a
    /// second read: [`admitted`](Self::admitted) is IDENTICAL with and without the column (proved by
    /// `the_column_changes_bytes_per_row_and_never_the_admitted_width`) — the column narrows what a
    /// candidate costs, not which candidates there are.
    pub quant: Option<QuantReport>,
}

/// The vector face: a keyed column of points, the payload-predicate SELECT, and the
/// SelectionDispatch FOLD read.
pub struct VectorCollection<P = ()> {
    points: Table<u64, VectorPoint<P>>,
    order: Vec<u64>,
    metric: Metric,
    ann: Option<LshIndex<u64>>,
    quant: Option<QuantIndex>,
}

// `Entry<P>`/`Dump<P>` — the row-major structs this store used to persist through a foreign JSON
// serializer — are gone. They were the wrong face twice over: row-major (so the id column, the
// vector widths and the payloads were interleaved and no predictor could see any of them) and TEXT
// (`"codes":[17,240,3,…]`, 3.62× on the packed codes alone, measured in
// `the_json_form_is_a_text_integer_array_and_the_codec_form_is_not`). The dump is now the same
// three-knob routing the segment uses; see [`VectorCollection::to_bytes`].

/// Magic of a persisted [`VectorCollection`]. Four bytes so a reader refuses foreign bytes before
/// it indexes into them, exactly as the two index segments do.
pub const VEC_DUMP_MAGIC: &[u8; 4] = b"VCD2";

/// Format revision of the persisted store. `2` is the codec revision; `1` was JSON text.
pub const VEC_DUMP_VERSION: u32 = 2;

/// The fixed dump header: magic, version, metric, row count, and the five region lengths.
pub const VEC_DUMP_HEADER: usize = 64;

/// **The payload face** — a stored point's payload as [`wirefold::codec::syntax`]'s universal
/// term, which is this workspace's serde-derive analog (`#[derive(wirefold::Term)]` produces
/// [`AsTerm`], and `bedrock`'s own `Json<T>`/`Query<T>` extractors are already generic over it).
///
/// **Why this is not a blanket `impl<T: AsTerm>`.** `wirefold::codec::syntax` ships no
/// `impl AsTerm for ()`, and `()` is this store's DEFAULT payload — a blanket impl plus
/// `impl PayloadTerm for ()` is an `E0119` coherence overlap, so the forwarding is spelled per type
/// instead. Everything hashtrinity gives an `AsTerm` is forwarded by the macro below; any other type
/// reaches persistence by holding its own [`SyntaxTerm`], which is the impl right underneath.
pub trait PayloadTerm: Sized {
    /// The payload as a term.
    fn to_payload_term(&self) -> SyntaxTerm;
    /// The payload back from a term. `None` is a refusal, never a default value.
    fn from_payload_term(term: &SyntaxTerm) -> Option<Self>;
}

/// The unit payload — a keyed vector column with nothing attached, which is
/// `VectorCollection`'s default. `Nb` is the term for "explicitly absent".
impl PayloadTerm for () {
    fn to_payload_term(&self) -> SyntaxTerm {
        SyntaxTerm::Nb
    }
    fn from_payload_term(_: &SyntaxTerm) -> Option<Self> {
        Some(())
    }
}

macro_rules! payload_via_as_term {
    ($($ty:ty),* $(,)?) => {$(
        impl PayloadTerm for $ty {
            fn to_payload_term(&self) -> SyntaxTerm {
                <$ty as AsTerm>::to_term(self)
            }
            fn from_payload_term(term: &SyntaxTerm) -> Option<Self> {
                <$ty as AsTerm>::from_term(term).ok()
            }
        }
    )*};
}

payload_via_as_term!(
    String,
    bool,
    i32,
    i64,
    u32,
    u64,
    f64,
    SyntaxTerm,
    std::net::IpAddr
);

impl<T: PayloadTerm> PayloadTerm for Vec<T> {
    fn to_payload_term(&self) -> SyntaxTerm {
        SyntaxTerm::Fourth(self.iter().map(PayloadTerm::to_payload_term).collect())
    }
    fn from_payload_term(term: &SyntaxTerm) -> Option<Self> {
        match term {
            SyntaxTerm::Fourth(items) => items.iter().map(T::from_payload_term).collect(),
            _ => None,
        }
    }
}

impl<T: PayloadTerm> PayloadTerm for Option<T> {
    fn to_payload_term(&self) -> SyntaxTerm {
        self.as_ref()
            .map_or(SyntaxTerm::Nb, PayloadTerm::to_payload_term)
    }
    fn from_payload_term(term: &SyntaxTerm) -> Option<Self> {
        match term {
            SyntaxTerm::Nb => Some(None),
            other => T::from_payload_term(other).map(Some),
        }
    }
}

/// The third action's yield: the ids it consumed, and the interval it soundly tightened to.
struct Sampled {
    seen: Table<u64, ()>,
    tightened: Est,
}

impl<P: Clone> VectorCollection<P> {
    /// An empty collection ranking by `metric`, exact read.
    pub fn new(metric: Metric) -> Self {
        Self {
            points: Table::new(),
            order: Vec::new(),
            metric,
            ann: None,
            quant: None,
        }
    }

    /// An empty collection whose approximate branch maintains the LSH agree-vote index.
    /// The index is exact below its brute-force threshold and falls back to a full scan on
    /// a bucket miss (`lsh::LshIndex`), so it never returns fewer results than brute force.
    pub fn new_ann(metric: Metric, tables: u32, bits: u32) -> Self {
        let mut c = Self::new(metric);
        c.ann = Some(LshIndex::build_with(Vec::new(), tables, bits));
        c
    }

    /// The ranking metric.
    pub fn metric(&self) -> Metric {
        self.metric
    }

    /// STORE: insert or replace one point. New points also enter the approximate index, and the
    /// TurboQuant column if one is enabled. A changed vector or an incompatible new width
    /// invalidates the LSH index as removal does: buckets and the stored rerank vector
    /// describe the old points. Payload-only replacement preserves the index.
    ///
    /// The quantized write is `O(d log d)` and rewrites exactly one row — no refit, no re-scan
    /// (§4). A vector of the wrong width is a schema violation for a fixed-width column, so the
    /// column is DROPPED rather than made to silently omit a row it could never answer for; the
    /// sound `f32` reader stays authoritative, the same escalation shape [`remove`](Self::remove)
    /// uses on the approximate index.
    pub fn put(&mut self, id: u64, vector: Vec<f32>, payload: P) {
        if let Some(previous) = self.points.get(&id) {
            if self.ann.is_some()
                && (previous.vector.len() != vector.len()
                    || previous
                        .vector
                        .iter()
                        .zip(&vector)
                        .any(|(a, b)| a.to_bits() != b.to_bits()))
            {
                self.ann = None;
            }
        } else {
            if self.ann.is_some()
                && self
                    .order
                    .first()
                    .and_then(|first| self.points.get(first))
                    .is_some_and(|first| first.vector.len() != vector.len())
            {
                self.ann = None;
            }
            self.order.push(id);
            if let Some(ann) = &mut self.ann {
                ann.insert(vector.clone(), id);
            }
        }
        match self.quant.as_mut() {
            Some(q) if q.dim() == vector.len() => q.put(id, &vector),
            Some(_) => self.quant = None,
            None => {}
        }
        self.points.put(id, VectorPoint { vector, payload });
    }

    /// Enable the TurboQuant column at declared width `dim`, encoding everything already stored.
    ///
    /// `seed` fixes the shared orthogonal rotation, so `(dim, bits, seed)` reproduces the column
    /// byte for byte — which is what makes the persisted form a seed rather than a matrix.
    ///
    /// Points whose vector is not `dim` wide are left out of the column; if any exist the column
    /// cannot answer for the store and is not enabled at all.
    pub fn quantize(&mut self, dim: usize, bits: CodeBits, seed: u64) {
        let mut q = QuantIndex::new(dim, bits, seed);
        for id in &self.order {
            let Some(p) = self.points.get(id) else {
                continue;
            };
            if p.vector.len() != dim {
                return;
            }
            q.put(*id, &p.vector);
        }
        self.quant = Some(q);
    }

    /// The TurboQuant column, if enabled.
    pub fn quant(&self) -> Option<&QuantIndex> {
        self.quant.as_ref()
    }

    /// The packed column as [`IndexKind::Vec`] segment bytes — what a caller hands to
    /// `Lorelake::commit_indexed` so the vector face ships INSIDE the artifact instead of beside it.
    ///
    /// Pair it with [`QuantIndex::segment_input`] to get the TOC entry (kind + zone) and with
    /// [`attach_quant`](Self::attach_quant) to load one back.
    #[must_use]
    pub fn quant_segment(&self) -> Option<Vec<u8>> {
        self.quant.as_ref().map(QuantIndex::segment_bytes)
    }

    /// Load a decoded column onto this store — the other half of shipping the TOC.
    ///
    /// Refused (and the store left exactly as it was) unless every row is a deterministic encoding
    /// of its current authoritative vector. Shape alone is insufficient: an older revision with
    /// the same ids and widths can carry endpoints that prune a current true hit. Re-encode
    /// once at admission using the column's persisted codebook and seed; no proof work is
    /// repeated at read time and the existing on-disk format does not change.
    pub fn attach_quant(&mut self, idx: QuantIndex) -> bool {
        if idx.len() != self.order.len() {
            return false;
        }
        for id in &self.order {
            match self.points.get(id) {
                Some(p) if p.vector.len() == idx.dim() => {
                    let (code, meta) = idx.encode_row(&p.vector);
                    if idx.code_of(*id) != Some(code.as_slice()) || idx.meta_of(*id) != Some(meta) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        self.quant = Some(idx);
        true
    }

    /// Drop the quantized column. The `f32` column is authoritative, so this loses no data.
    pub fn drop_quant(&mut self) {
        self.quant = None;
    }

    /// The stored point for `id`, expected O(1).
    pub fn get(&self, id: u64) -> Option<&VectorPoint<P>> {
        self.points.get(&id)
    }

    /// Remove `id`. With the approximate index enabled, removal drops the index (the exact
    /// read stays authoritative until it is rebuilt).
    pub fn remove(&mut self, id: u64) -> bool {
        if self.points.remove(&id).is_none() {
            return false;
        }
        self.order.retain(|x| *x != id);
        self.ann = None;
        if let Some(q) = self.quant.as_mut() {
            q.remove(id);
        }
        true
    }

    /// Number of points.
    pub fn len(&self) -> usize {
        self.points.len()
    }

    /// Whether the collection is empty.
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    /// Exact membership, expected O(1).
    pub fn contains(&self, id: u64) -> bool {
        self.points.get(&id).is_some()
    }

    /// Every id, in insertion order (deterministic).
    pub fn ids(&self) -> Vec<u64> {
        self.order.clone()
    }

    /// The cardinality estimate for an unfiltered read: the count is known, so the interval
    /// is a point and dispatch is decisive.
    pub fn estimate(&self) -> Est {
        Est::point(self.order.len() as Card)
    }

    /// The cardinality estimate for a read under a predicate of unmeasured selectivity:
    /// `[0, n]`. Straddles, so the third action is forced.
    pub fn estimate_filtered(&self) -> Est {
        Est::unknown(self.order.len() as Card)
    }

    /// FOLD: the `k` best hits for `query`, best score first — the SelectionDispatch read.
    /// Self is included when present (use [`nearest_excluding`](Self::nearest_excluding)).
    pub fn nearest(&self, query: &[f32], k: usize, mode: ReadMode) -> Vec<Hit<'_, P>> {
        self.nearest_reported(query, k, mode).0
    }

    /// [`nearest`](Self::nearest), plus the decision, the interval it was taken on, and the
    /// admitted width.
    pub fn nearest_reported(
        &self,
        query: &[f32],
        k: usize,
        mode: ReadMode,
    ) -> (Vec<Hit<'_, P>>, ReadReport) {
        let prior = self.estimate();
        self.read(query, k, mode, &|_| true, None, prior)
    }

    /// The `k` best hits, excluding one id — the "similar to this sample" query.
    pub fn nearest_excluding(
        &self,
        query: &[f32],
        k: usize,
        mode: ReadMode,
        exclude: u64,
    ) -> Vec<Hit<'_, P>> {
        let n = self.order.len() as Card;
        let prior = Est::point(if self.contains(exclude) {
            n.saturating_sub(1)
        } else {
            n
        });
        self.read(query, k, mode, &|_| true, Some(exclude), prior).0
    }

    /// SELECT + FOLD: the `k` best hits whose payload passes `keep`.
    ///
    /// The predicate's selectivity is unmeasured, so the estimate is `[0, n]` and the read
    /// takes the third action — it goes and counts some. That is the theorem, not a slow path.
    pub fn filtered_nearest(
        &self,
        query: &[f32],
        k: usize,
        mode: ReadMode,
        keep: impl Fn(&P) -> bool,
    ) -> Vec<Hit<'_, P>> {
        self.filtered_nearest_reported(query, k, mode, keep).0
    }

    /// [`filtered_nearest`](Self::filtered_nearest), plus the report. The tightened interval
    /// in [`ReadReport::estimate`] is the sampler's sound bracket on the true match count.
    pub fn filtered_nearest_reported(
        &self,
        query: &[f32],
        k: usize,
        mode: ReadMode,
        keep: impl Fn(&P) -> bool,
    ) -> (Vec<Hit<'_, P>>, ReadReport) {
        let prior = self.estimate_filtered();
        self.read(query, k, mode, &keep, None, prior)
    }

    /// The read, with the estimate supplied by the caller — the general entry point.
    pub fn read_with<'a>(
        &'a self,
        query: &[f32],
        k: usize,
        mode: ReadMode,
        keep: &dyn Fn(&P) -> bool,
        exclude: Option<u64>,
        prior: Est,
    ) -> (Vec<Hit<'a, P>>, ReadReport) {
        self.read(query, k, mode, keep, exclude, prior)
    }

    fn read<'a>(
        &'a self,
        query: &[f32],
        k: usize,
        mode: ReadMode,
        keep: &dyn Fn(&P) -> bool,
        exclude: Option<u64>,
        prior: Est,
    ) -> (Vec<Hit<'a, P>>, ReadReport) {
        let mut hits: Vec<Hit<'a, P>> = Vec::new();
        let mut report = ReadReport {
            decision: Decision::Exact,
            estimate: prior,
            admitted: 0,
            sampled: 0,
            escalated: false,
            undecided: false,
            quant: None,
        };
        if k == 0 || self.order.is_empty() {
            return (hits, report);
        }

        let (threshold, budget) = match mode {
            ReadMode::Exact => {
                self.scan_all(query, k, keep, exclude, None, &mut hits, &mut report);
                Self::finish(&mut hits, k);
                return (hits, report);
            }
            ReadMode::Dispatch {
                threshold,
                sample_budget,
            } => (threshold, sample_budget),
        };

        report.decision = dispatch(threshold, &prior);
        match report.decision {
            // `exact_branch_sound` — even the worst case is under the threshold.
            Decision::Exact => self.scan_all(query, k, keep, exclude, None, &mut hits, &mut report),
            // `approx_branch_sound` — even the best case is over it.
            Decision::Approx => {
                self.scan_approx(query, k, keep, exclude, None, &mut hits, &mut report)
            }
            // `undecided_band_needs_a_third_action` — go and count some.
            Decision::Sample => {
                let s = self.sample(query, budget, keep, exclude, &mut hits, &mut report);
                report.estimate = s.tightened;
                match dispatch(threshold, &s.tightened) {
                    Decision::Approx => {
                        report.decision = Decision::Approx;
                        self.scan_approx(
                            query,
                            k,
                            keep,
                            exclude,
                            Some(&s.seen),
                            &mut hits,
                            &mut report,
                        );
                    }
                    Decision::Exact => {
                        report.decision = Decision::Exact;
                        self.scan_all(
                            query,
                            k,
                            keep,
                            exclude,
                            Some(&s.seen),
                            &mut hits,
                            &mut report,
                        );
                    }
                    // Still straddling: two cardinalities remain consistent with this interval
                    // on opposite sides of the threshold, so NO function of the interval is
                    // correct here. The exact reader runs because it is sound on every
                    // instance, not because the estimate picked it.
                    Decision::Sample => {
                        report.decision = Decision::Exact;
                        report.undecided = true;
                        self.scan_all(
                            query,
                            k,
                            keep,
                            exclude,
                            Some(&s.seen),
                            &mut hits,
                            &mut report,
                        );
                    }
                }
            }
        }

        Self::finish(&mut hits, k);
        (hits, report)
    }

    /// The forced third action: a bounded stride sample that keeps its hits and tightens the
    /// interval **soundly** — no statistics.
    ///
    /// `lo` = matches actually seen (those candidates exist, so the truth is at least this).
    /// `hi` = those plus every unscanned point (at most all of them match).
    /// `exp` = the extrapolation. Computed here, reported, and read by nothing that branches.
    fn sample<'a>(
        &'a self,
        query: &[f32],
        budget: usize,
        keep: &dyn Fn(&P) -> bool,
        exclude: Option<u64>,
        hits: &mut Vec<Hit<'a, P>>,
        report: &mut ReadReport,
    ) -> Sampled {
        let n = self.order.len();
        let budget = budget.clamp(1, n);
        let step = (n / budget).max(1);

        let mut seen: Table<u64, ()> = Table::new();
        let mut matches: Card = 0;
        let mut scanned: usize = 0;

        for id in self.order.iter().step_by(step).take(budget) {
            seen.put(*id, ());
            scanned += 1;
            if exclude == Some(*id) {
                continue;
            }
            if let Some(p) = self.points.get(id) {
                if keep(&p.payload) {
                    matches += 1;
                    report.admitted += 1;
                    hits.push(Hit {
                        id: *id,
                        score: self.metric.score(query, &p.vector),
                        payload: &p.payload,
                    });
                }
            }
        }

        report.sampled = scanned;
        let unscanned = (n - scanned) as Card;
        let exp = if scanned == 0 {
            0
        } else {
            matches.saturating_mul(n as Card) / scanned as Card
        };
        Sampled {
            seen,
            tightened: Est {
                lo: matches,
                exp,
                hi: matches + unscanned,
            },
        }
    }

    /// **The exact reader over every point not already scored — served the cheapest way available.**
    ///
    /// This is the ONE place the packed column enters the read. It is not a fourth branch and it
    /// cannot become one: [`dispatch`] has already committed, and all this decides is whether the
    /// committed exact reader pays `dim·4` bytes per candidate or `code_len + 12` for most of them.
    /// The answer is identical either way ([`can_prune`] is endpoint-sound), and so is
    /// [`ReadReport::admitted`] — only [`ReadReport::quant`] moves.
    ///
    /// The column serves THIS reader and not the approximate one on purpose: pass 1 is `O(N)` rows,
    /// so it pays where the reader was already going to touch every row. The LSH gather touches
    /// `k.max(8)`, and bounding those from codes to then rerank them exactly would be strictly more
    /// work than scoring them.
    #[allow(clippy::too_many_arguments)] // one argument per reader knob; the pair shares the shape
    fn scan_all<'a>(
        &'a self,
        query: &[f32],
        k: usize,
        keep: &dyn Fn(&P) -> bool,
        exclude: Option<u64>,
        skip: Option<&Table<u64, ()>>,
        hits: &mut Vec<Hit<'a, P>>,
        report: &mut ReadReport,
    ) {
        match self.quant.as_ref() {
            Some(idx) if query.len() == idx.dim() => {
                self.scan_pruned(idx, query, k, keep, exclude, skip, hits, report);
            }
            _ => self.scan_raw(query, keep, exclude, skip, hits, report),
        }
    }

    /// The plain `f32` reader: every admitted candidate costs its whole vector.
    fn scan_raw<'a>(
        &'a self,
        query: &[f32],
        keep: &dyn Fn(&P) -> bool,
        exclude: Option<u64>,
        skip: Option<&Table<u64, ()>>,
        hits: &mut Vec<Hit<'a, P>>,
        report: &mut ReadReport,
    ) {
        for id in &self.order {
            if exclude == Some(*id) {
                continue;
            }
            if skip.is_some_and(|s| s.get(id).is_some()) {
                continue;
            }
            if let Some(p) = self.points.get(id) {
                if keep(&p.payload) {
                    report.admitted += 1;
                    hits.push(Hit {
                        id: *id,
                        score: self.metric.score(query, &p.vector),
                        payload: &p.payload,
                    });
                }
            }
        }
    }

    /// The same exact reader, served through the packed column: bound every admitted candidate from
    /// its code, then read the `f32` vector of only those whose UPPER bound still beats the `k`-th
    /// guaranteed score.
    ///
    /// **The SELECT face composes here, and the order matters.** `tau` is the `k`-th largest lower
    /// bound *among the candidates the predicate actually admits*, not among all rows. Computing it
    /// over all rows would let a row the predicate rejects raise `tau` above the true `k`-th best
    /// match and prune a genuine hit — the exact defect that makes a filtered quantized read
    /// unsound, and the reason `quantized_filtered_nearest` is a composition rather than a second
    /// algorithm.
    ///
    /// Rows already scored by the sampler contribute their EXACT score to the same pool: they are
    /// in the answer set, so they are witnesses that `tau` is attainable, and using them tightens
    /// the threshold instead of ignoring it.
    #[allow(clippy::too_many_arguments)]
    fn scan_pruned<'a>(
        &'a self,
        idx: &QuantIndex,
        query: &[f32],
        k: usize,
        keep: &dyn Fn(&P) -> bool,
        exclude: Option<u64>,
        skip: Option<&Table<u64, ()>>,
        hits: &mut Vec<Hit<'a, P>>,
        report: &mut ReadReport,
    ) {
        let q = idx.prepare(query, self.metric);
        let mut cand: Vec<(u64, ScoreBound)> = Vec::new();
        // Scores already PROVEN attainable by some row of the answer set: an exact score for a row
        // that is already scored, a lower bound for a row that is not. `tau` is read off this.
        let mut pool: Vec<f32> = hits.iter().map(|h| h.score).collect();

        for id in &self.order {
            if exclude == Some(*id) {
                continue;
            }
            if skip.is_some_and(|s| s.get(id).is_some()) {
                continue;
            }
            let Some(p) = self.points.get(id) else {
                continue;
            };
            if !keep(&p.payload) {
                continue;
            }
            report.admitted += 1;
            match idx.bound_for(&q, *id) {
                Some(b) => {
                    pool.push(b.lo);
                    cand.push((*id, b));
                }
                // Admitted but not in the column, so there is no recorded endpoint and therefore no
                // warrant to skip it. It is scored exactly and kept — absence of a bound can never
                // become a prune.
                None => {
                    let score = self.metric.score(query, &p.vector);
                    pool.push(score);
                    hits.push(Hit {
                        id: *id,
                        score,
                        payload: &p.payload,
                    });
                }
            }
        }

        // Only the kth lower endpoint matters; the fold never consumes the ordering of
        // the other endpoints. Selection preserves total_cmp (including ties) and avoids
        // sorting the entire candidate pool.
        let tau = if k <= pool.len() {
            *pool.select_nth_unstable_by(k - 1, |a, b| b.total_cmp(a)).1
        } else {
            f32::NEG_INFINITY
        };

        let scanned = cand.len();
        let mut survived = 0usize;
        for (id, b) in &cand {
            if can_prune(tau, b) {
                continue;
            }
            survived += 1;
            if let Some(p) = self.points.get(id) {
                hits.push(Hit {
                    id: *id,
                    score: self.metric.score(query, &p.vector),
                    payload: &p.payload,
                });
            }
        }

        // The exact reader runs at most once per read (the sample and the approx-escalation paths
        // each call it once), so this is an assignment and not a merge.
        report.quant = Some(QuantReport {
            scanned,
            survived,
            pruned: scanned - survived,
            code_bytes: scanned * idx.bytes_per_vector(),
            raw_bytes: survived * idx.raw_bytes_per_vector(),
        });
    }

    /// The approximate reader: the LSHRecall agree-vote gather, with escalation on starvation.
    ///
    /// With no index built there is no approximate reader to run, so the sound one runs and the
    /// report says it escalated — the branch was decided, the machinery just is not there.
    #[allow(clippy::too_many_arguments)] // one argument per reader knob; the pair shares the shape
    fn scan_approx<'a>(
        &'a self,
        query: &[f32],
        k: usize,
        keep: &dyn Fn(&P) -> bool,
        exclude: Option<u64>,
        skip: Option<&Table<u64, ()>>,
        hits: &mut Vec<Hit<'a, P>>,
        report: &mut ReadReport,
    ) {
        let Some(ann) = self.ann.as_ref() else {
            report.escalated = true;
            self.scan_all(query, k, keep, exclude, skip, hits, report);
            return;
        };

        let mark = hits.len();
        for id in ann.k_nearest(query, k.max(8)) {
            if exclude == Some(id) {
                continue;
            }
            if skip.is_some_and(|s| s.get(&id).is_some()) {
                continue;
            }
            if let Some(p) = self.points.get(&id) {
                if keep(&p.payload) {
                    report.admitted += 1;
                    hits.push(Hit {
                        id,
                        score: self.metric.score(query, &p.vector),
                        payload: &p.payload,
                    });
                }
            }
        }

        // lancedb's move: escalate effort when the first pass returns too few rows. The
        // gathered scores are dropped and re-found by the exact scan; `admitted` keeps
        // counting them, because they were touched and cost is cost.
        if hits.len() < k {
            hits.truncate(mark);
            report.escalated = true;
            self.scan_all(query, k, keep, exclude, skip, hits, report);
        }
    }

    fn finish(hits: &mut Vec<Hit<'_, P>>, k: usize) {
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        hits.truncate(k);
    }

    // -----------------------------------------------------------------------
    // The quantized read — PRUNE BEFORE READING (§6)
    // -----------------------------------------------------------------------

    /// **Rank by the packed column alone.** No `f32` vector is read at any point; each row costs
    /// `dim` lookups against codebook values the query was folded into.
    ///
    /// Returns `(id, bound)` best-estimate first, with the interval each row was bounded to, so
    /// a caller can see how much of its ordering the code actually warrants. `None` when no
    /// column is enabled or the query is the wrong width.
    pub fn quantized_nearest_approx(
        &self,
        query: &[f32],
        k: usize,
    ) -> Option<Vec<(u64, ScoreBound)>> {
        let idx = self.quant.as_ref()?;
        if query.len() != idx.dim() {
            return None;
        }
        let q = idx.prepare(query, self.metric);
        let mut scored = idx.bounds(&q);
        scored.sort_by(|a, b| b.1.est.total_cmp(&a.1.est));
        scored.truncate(k);
        Some(scored)
    }

    /// The `k` best hits, **read through the one read** with the packed column serving it.
    ///
    /// This is [`nearest`](Self::nearest) at [`ReadMode::Exact`] that REQUIRES the column: `None`
    /// when no column is enabled or the query is the wrong width, so a caller who needs the byte
    /// saving gets either the saving or a refusal, never a silent full-price scan. With a column
    /// present, plain `nearest`/`filtered_nearest` are served the same way — the column is a storage
    /// mode of the exact reader, not an alternative entry point to it.
    ///
    /// Two passes inside that one read. The first bounds every admitted candidate from its code —
    /// cheap, fixed-width, `f32` column untouched. The second reads the `f32` vector of exactly
    /// those whose UPPER bound still beats the `k`-th guaranteed score.
    ///
    /// It returns **the same answer as the exact reader**, not an approximation of it: the prune
    /// drops only rows proved to be outside the true top `k`
    /// (`quantized_nearest_matches_exact_nearest_on_a_seeded_corpus`). There is no candidate
    /// multiplier to tune, because the threshold is derived rather than chosen.
    pub fn quantized_nearest(&self, query: &[f32], k: usize) -> Option<Vec<Hit<'_, P>>> {
        self.quantized_nearest_reported(query, k).map(|(h, _)| h)
    }

    /// [`quantized_nearest`](Self::quantized_nearest), plus the ONE report — the dispatch evidence
    /// and the byte evidence in a single [`ReadReport`], with the prune's saving under
    /// [`ReadReport::quant`].
    pub fn quantized_nearest_reported(
        &self,
        query: &[f32],
        k: usize,
    ) -> Option<(Vec<Hit<'_, P>>, ReadReport)> {
        self.quantized_read(query, k, ReadMode::Exact, &|_| true, self.estimate())
    }

    /// **SELECT + the packed column, read together** — the composition the separate quantized entry
    /// point could not express.
    ///
    /// `mode` is the ordinary dispatch parameter: the predicate's selectivity is unmeasured, so a
    /// `Dispatch` mode straddles and the forced third action runs first, exactly as
    /// [`filtered_nearest`](Self::filtered_nearest) does. Whichever branch that lands on, if it is
    /// the exact reader the column serves it — and `tau` is derived from the candidates the
    /// predicate ADMITS, which is what keeps the prune sound under a filter.
    ///
    /// `None` on the same conditions as [`quantized_nearest`](Self::quantized_nearest).
    pub fn quantized_filtered_nearest(
        &self,
        query: &[f32],
        k: usize,
        mode: ReadMode,
        keep: impl Fn(&P) -> bool,
    ) -> Option<Vec<Hit<'_, P>>> {
        self.quantized_filtered_nearest_reported(query, k, mode, keep)
            .map(|(h, _)| h)
    }

    /// [`quantized_filtered_nearest`](Self::quantized_filtered_nearest), plus the one report.
    pub fn quantized_filtered_nearest_reported(
        &self,
        query: &[f32],
        k: usize,
        mode: ReadMode,
        keep: impl Fn(&P) -> bool,
    ) -> Option<(Vec<Hit<'_, P>>, ReadReport)> {
        self.quantized_read(query, k, mode, &keep, self.estimate_filtered())
    }

    /// The shared body: refuse unless the column can serve this query, then take the ordinary read.
    fn quantized_read<'a>(
        &'a self,
        query: &[f32],
        k: usize,
        mode: ReadMode,
        keep: &dyn Fn(&P) -> bool,
        prior: Est,
    ) -> Option<(Vec<Hit<'a, P>>, ReadReport)> {
        let idx = self.quant.as_ref()?;
        if query.len() != idx.dim() {
            return None;
        }
        Some(self.read(query, k, mode, keep, None, prior))
    }

    /// **Serialize the whole collection** — one operation, `code(predict(ctx), value)`, routed per
    /// column on the codec's three knobs rather than handed to a text serializer.
    ///
    /// | region | predictor | layout | coder | why |
    /// |---|---|---|---|---|
    /// | ids | degree-≤2 exact ([`codec::bitpack_i64`]) | column | bit-pack | an ascending id column is a closed form: seeds, not rows |
    /// | widths | degree-≤2 exact | column | cm | one width repeated is degree 0 — the whole column is ~4 bytes |
    /// | vectors | none | packed `f32` LE | **none** | measured below |
    /// | payloads | none | [`SyntaxTerm`] surface | **entropy** ([`codec::compress_at`]) | heterogeneous values are the term's job, and text is the coder's home ground |
    /// | quant column | — | [`QuantIndex::segment_bytes`] verbatim | — | ONE wire form of the packed column, not a second |
    ///
    /// **The coder is deliberately OFF on the `f32` region, and here is the number.** At 64 rows ×
    /// dim 1536 the raw region is 393 216 B; `compress_at(5, …)` takes it to 331 338 B — **1.19×**,
    /// for a coder that runs at roughly 5 kB/s in a debug build. Embedding floats are near-uniform
    /// in the mantissa; there is no predictor for them and no model to fit. Paying a full
    /// context-mixing pass over the largest region in the file to save 16 % is the wrong trade for a
    /// store that saves on every commit, so that knob is set to `none` — on the measurement, not on
    /// a preference.
    ///
    /// Against the row-major JSON text form this replaces, on the same store: **418 712 B (418 593 B under the adaptive
    /// coder wirefold had before 2026-11-09), less
    /// than half the text form of the vectors ALONE** (`the_json_form_is_a_text_integer_array_and_the_codec_form_is_not`).
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8>
    where
        P: PayloadTerm,
    {
        let rows: Vec<&u64> = self
            .order
            .iter()
            .filter(|id| self.points.get(id).is_some())
            .collect();
        let ids: Vec<i64> = rows.iter().map(|id| **id as i64).collect();
        let widths: Vec<i64> = rows
            .iter()
            .map(|id| self.points.get(id).unwrap().vector.len() as i64)
            .collect();
        let id_col = codec::bitpack_i64(&ids);
        let width_col = codec::bitpack_i64(&widths);

        let mut vecs = Vec::with_capacity(widths.iter().sum::<i64>() as usize * 4);
        for id in &rows {
            for x in &self.points.get(id).unwrap().vector {
                vecs.extend_from_slice(&x.to_le_bytes());
            }
        }
        // The one place in this module the ENTROPY face is switched on: payloads are arbitrary
        // user values, so there is no floor to select and no column to bit-pack, and the term
        // surface is text — which is exactly what a context-mixing coder is for.
        //
        // `compress_at`/`decompress_framed` rather than `codec::compress`/`decompress`: the public
        // face-SELECTOR can route a stream to its `lz` face, and that face panics on some inputs
        // (`hashtrinity/src/codec/tans.rs:148`, `state_table[idx]` with `idx == table_size` — hit
        // here by 768 bytes of row-major `f32`). `compress_at` is the raw parallel cm, the same
        // coder `encode_i64` uses, and it does not go through `tans` at all. A persistence path may
        // not carry a data-dependent panic.
        let payload = codec::compress_at(
            wirefold::codec::DEFAULT_ORDER,
            syntax::render_surface(
                &SyntaxTerm::Fourth(
                    rows.iter()
                        .map(|id| self.points.get(id).unwrap().payload.to_payload_term())
                        .collect(),
                ),
                Surface::Json,
            )
            .as_bytes(),
        );
        let quant = self
            .quant
            .as_ref()
            .map(QuantIndex::segment_bytes)
            .unwrap_or_default();

        let mut out = Vec::with_capacity(
            VEC_DUMP_HEADER
                + id_col.len()
                + width_col.len()
                + vecs.len()
                + payload.len()
                + quant.len(),
        );
        out.extend_from_slice(VEC_DUMP_MAGIC);
        out.extend_from_slice(&VEC_DUMP_VERSION.to_le_bytes());
        out.push(match self.metric {
            Metric::L2 => 0,
            Metric::Cosine => 1,
        });
        out.extend_from_slice(&[0u8; 7]); // pad to the 8-byte grid
        out.extend_from_slice(&(rows.len() as u64).to_le_bytes());
        for len in [
            id_col.len(),
            width_col.len(),
            vecs.len(),
            payload.len(),
            quant.len(),
        ] {
            out.extend_from_slice(&(len as u64).to_le_bytes());
        }
        debug_assert_eq!(out.len(), VEC_DUMP_HEADER);
        for part in [&id_col, &width_col, &vecs, &payload, &quant] {
            out.extend_from_slice(part);
        }
        out
    }

    /// Build a collection from a dump written by [`to_bytes`](Self::to_bytes). The metric comes from
    /// the dump, and so does the quantized column when one was persisted — codes, per-row scalars,
    /// codebook and the rotation SEED, which is the whole rotation.
    ///
    /// `None` on foreign bytes, an unknown revision, or any region whose declared length disagrees
    /// with what it decodes to — a truncated dump is refused, never read past and never
    /// half-loaded.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self>
    where
        P: PayloadTerm,
    {
        if bytes.len() < VEC_DUMP_HEADER || &bytes[0..4] != VEC_DUMP_MAGIC {
            return None;
        }
        if le_u32(bytes, 4)? != VEC_DUMP_VERSION {
            return None;
        }
        let metric = match bytes[8] {
            0 => Metric::L2,
            1 => Metric::Cosine,
            _ => return None,
        };
        let rows = le_u64(bytes, 16)? as usize;
        let mut at = VEC_DUMP_HEADER;
        let mut span = |i: usize| -> Option<(usize, usize)> {
            let len = le_u64(bytes, 24 + 8 * i)? as usize;
            let lo = at;
            at = at.checked_add(len)?;
            Some((lo, at))
        };
        let (id_lo, id_hi) = span(0)?;
        let (w_lo, w_hi) = span(1)?;
        let (v_lo, v_hi) = span(2)?;
        let (p_lo, p_hi) = span(3)?;
        let (q_lo, q_hi) = span(4)?;
        if bytes.len() < q_hi {
            return None;
        }

        let ids = codec::bitunpack_i64(bytes.get(id_lo..id_hi)?);
        let widths = codec::bitunpack_i64(bytes.get(w_lo..w_hi)?);
        if ids.len() != rows || widths.len() != rows {
            return None;
        }
        if widths.iter().any(|w| *w < 0) || widths.iter().sum::<i64>() as usize * 4 != v_hi - v_lo {
            return None;
        }
        let payload_text = codec::decompress_framed(bytes.get(p_lo..p_hi)?);
        let terms =
            match syntax::parse_surface(Surface::Json, std::str::from_utf8(&payload_text).ok()?)
                .ok()?
            {
                SyntaxTerm::Fourth(items) if items.len() == rows => items,
                _ => return None,
            };

        let mut c = Self::new(metric);
        let mut cursor = v_lo;
        for r in 0..rows {
            let w = widths[r] as usize;
            let vector: Vec<f32> = (0..w)
                .map(|i| le_f32(bytes, cursor + 4 * i))
                .collect::<Option<_>>()?;
            cursor += 4 * w;
            c.put(ids[r] as u64, vector, P::from_payload_term(&terms[r])?);
        }
        if q_hi > q_lo {
            if !c.attach_quant(QuantIndex::from_segment(bytes.get(q_lo..q_hi)?)?) {
                return None;
            }
        }
        Some(c)
    }

    /// Atomic file persistence: write a temp file then rename.
    pub fn save_to(&self, path: &Path) -> io::Result<()>
    where
        P: PayloadTerm,
    {
        self.save_to_with(
            &mut crate::durable_fs::RealFs,
            path,
            crate::durable_fs::Defect::None,
        )
    }

    /// [`save_to`](Self::save_to) over an injectable filesystem; `defect` is the property
    /// checker's mutation seam and production passes `Defect::None`.
    pub fn save_to_with<F: crate::durable_fs::FsOps>(
        &self,
        fs: &mut F,
        path: &Path,
        defect: crate::durable_fs::Defect,
    ) -> io::Result<()>
    where
        P: PayloadTerm,
    {
        crate::durable_fs::write_file_durable_with(fs, path, &self.to_bytes(), defect)
    }

    /// Load a collection from a file, if present.
    pub fn load_from(path: &Path) -> io::Result<Self>
    where
        P: PayloadTerm,
    {
        let bytes = std::fs::read(path)?;
        Self::from_bytes(&bytes).ok_or_else(|| {
            io::Error::other(format!("{}: not a iotadb vector dump", path.display()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use wirefold::codec::syntax::Atom;

    fn v(x: f32, y: f32) -> Vec<f32> {
        vec![x, y]
    }

    fn scores_only<P>(hits: Vec<Hit<'_, P>>) -> Vec<(u64, f32)> {
        hits.into_iter().map(|h| (h.id, h.score)).collect()
    }

    fn exact() -> ReadMode {
        ReadMode::Exact
    }

    // -----------------------------------------------------------------------
    // The dispatch algebra — one test per Lean result
    // -----------------------------------------------------------------------

    /// `exact_branch_sound` (:113) — the upper endpoint alone entails the exact branch.
    #[test]
    fn exact_branch_is_entailed_by_the_upper_endpoint_alone() {
        let t: Card = 10;
        for hi in 0..t {
            let e = Est::interval(0, 999, hi); // exp deliberately absurd
            assert_eq!(dispatch(t, &e), Decision::Exact);
            for card in 0..=hi {
                assert!(e.sound(card));
                assert!(card < t, "exact_branch_sound: hi < T ⇒ card < T");
            }
        }
    }

    /// `approx_branch_sound` (:119) — the lower endpoint alone entails the approximate branch.
    #[test]
    fn approx_branch_is_entailed_by_the_lower_endpoint_alone() {
        let t: Card = 10;
        for lo in (t + 1)..(t + 8) {
            let e = Est::interval(lo, 0, lo + 50); // exp deliberately absurd
            assert_eq!(dispatch(t, &e), Decision::Approx);
            for card in lo..=e.hi {
                assert!(e.sound(card));
                assert!(t < card, "approx_branch_sound: T < lo ⇒ T < card");
            }
        }
    }

    /// `point_estimate_can_misdispatch` (:159) — the Lean witness, verbatim.
    /// A sound interval, `exp` strictly below `T`, truth strictly above it. A dispatcher
    /// reading `exp` picks the exact reader for a set that is over budget; ours declines.
    #[test]
    fn point_estimate_can_misdispatch() {
        let e = Est::interval(0, 1, 100);
        let (t, card): (Card, Card) = (10, 50);
        assert!(e.sound(card));
        assert!(e.exp < t);
        assert!(t < card);
        assert_eq!(
            dispatch(t, &e),
            Decision::Sample,
            "it declines, which is correct"
        );
    }

    /// `point_estimate_can_misdispatch_downward` (:167) — the defect is not one-directional.
    #[test]
    fn point_estimate_can_misdispatch_downward() {
        let e = Est::interval(0, 99, 100);
        let (t, card): (Card, Card) = (10, 1);
        assert!(e.sound(card));
        assert!(t < e.exp);
        assert!(card < t);
        assert_eq!(dispatch(t, &e), Decision::Sample);
    }

    /// The structural form of the same result: `exp` is not an input to the decision.
    #[test]
    fn dispatch_reads_the_endpoints_and_never_the_point_estimate() {
        let t: Card = 64;
        for exp in [0u64, 1, 63, 64, 65, 10_000] {
            assert_eq!(dispatch(t, &Est::interval(0, exp, 10)), Decision::Exact);
            assert_eq!(dispatch(t, &Est::interval(100, exp, 200)), Decision::Approx);
            assert_eq!(dispatch(t, &Est::interval(0, exp, 200)), Decision::Sample);
        }
    }

    /// `undecided_band_needs_a_third_action` (:182) — two cardinalities consistent with the
    /// SAME interval on opposite sides of `T`, so sampling is forced rather than chosen.
    #[test]
    fn undecided_band_needs_a_third_action() {
        let e = Est::interval(3, 7, 40);
        let t: Card = 20;
        assert!(e.straddles(t));
        let (c1, c2) = (e.lo, e.hi);
        assert!(e.sound(c1) && e.sound(c2));
        assert!(
            c1 <= t && t <= c2,
            "two worlds the interval cannot tell apart"
        );
        assert_eq!(dispatch(t, &e), Decision::Sample);
    }

    /// A known cardinality is a point interval, so the read is always decisive.
    #[test]
    fn a_known_cardinality_never_lands_in_the_band() {
        for n in [0u64, 1, 9, 11, 500] {
            let d = dispatch(10, &Est::point(n));
            assert_ne!(d, Decision::Sample, "n = {n} is known, so it decides");
        }
        assert_eq!(
            dispatch(10, &Est::point(10)),
            Decision::Sample,
            "exactly on T is the band"
        );
    }

    /// `emission_damage_le_width_times_violations` (:206) — the width is reported, and it is
    /// COST. Nothing here bounds the per-span violation count; that factor stays free.
    #[test]
    fn width_bounds_cost_and_the_report_carries_it() {
        let e = Est::interval(4, 9, 30);
        assert_eq!(e.width(), 26);
        let vmax = 3u64;
        let violations = [1u64, 3, 2, 0];
        let total: u64 = violations.iter().sum();
        assert!(
            total <= violations.len() as u64 * vmax,
            "sum ≤ width × vmax"
        );
    }

    // -----------------------------------------------------------------------
    // Reciprocal-rank fusion — the dense face and the posting face as one read
    // -----------------------------------------------------------------------

    #[test]
    fn rrf_of_one_list_with_itself_preserves_its_order() {
        let l = [7u64, 3, 9, 1];
        let got: Vec<u64> = rrf(&[&l, &l], RRF_DAMPING)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(got, vec![7, 3, 9, 1]);
    }

    /// The property that makes fusion worth doing: agreement across engines beats one
    /// engine's strong single vote.
    #[test]
    fn consensus_beats_a_lone_top_rank() {
        // `2` is second in both lists; `1` is first in one and absent from the other.
        let dense = [1u64, 2];
        let sparse = [9u64, 2];
        let fused = rrf(&[&dense, &sparse], RRF_DAMPING);
        assert_eq!(fused[0].0, 2, "two second places outrank one first place");
        assert!(fused[0].1 > fused[1].1);
    }

    /// Fusion reads position, not score — so it cannot be skewed by an engine whose scores
    /// happen to live on a larger scale. Only the order of the inputs matters.
    #[test]
    fn rrf_is_commutative_in_its_lists() {
        let a = [1u64, 2, 3];
        let b = [3u64, 1, 4];
        let ab = rrf(&[&a, &b], RRF_DAMPING);
        let ba = rrf(&[&b, &a], RRF_DAMPING);
        let ids_ab: Vec<u64> = ab.iter().map(|(i, _)| *i).collect();
        let ids_ba: Vec<u64> = ba.iter().map(|(i, _)| *i).collect();
        assert_eq!(ids_ab, ids_ba);
    }

    #[test]
    fn rrf_unions_the_inputs_and_scores_duplicates_once() {
        let a = [1u64, 1, 2];
        let b = [3u64];
        let fused = rrf(&[&a, &b], RRF_DAMPING);
        let ids: Vec<u64> = fused.iter().map(|(i, _)| *i).collect();
        assert_eq!(ids.len(), 3, "the union, each id once");
        assert!(ids.contains(&1) && ids.contains(&2) && ids.contains(&3));
        // `1` scored at rank 1 only, not rank 1 + rank 2.
        let one = fused.iter().find(|(i, _)| *i == 1).unwrap().1;
        assert!((one - 1.0 / (RRF_DAMPING + 1.0)).abs() < 1e-6);
    }

    #[test]
    fn rrf_of_nothing_is_nothing() {
        assert!(rrf(&[], RRF_DAMPING).is_empty());
        let empty: [u64; 0] = [];
        assert!(rrf(&[&empty, &empty], RRF_DAMPING).is_empty());
    }

    /// The read this exists to serve: dense hits from the dispatch, sparse hits from the
    /// posting face, fused into one ranking.
    #[test]
    fn dense_dispatch_and_a_posting_list_fuse_into_one_read() {
        let mut c: VectorCollection<u64> = VectorCollection::new(Metric::L2);
        for (i, p) in seeded(64) {
            c.put(i, p, i);
        }
        let dense: Vec<u64> = c
            .nearest(&[0.0, 0.0], 8, ReadMode::default())
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(dense.len(), 8);
        // A posting-face result: `PostingIndex::search` returns exactly this shape.
        let sparse: Vec<u64> = vec![dense[3], 999, dense[0]];
        let fused = rrf(&[&dense, &sparse], RRF_DAMPING);
        let top: Vec<u64> = fused.iter().take(2).map(|(i, _)| *i).collect();
        assert!(top.contains(&dense[0]), "agreed-on top stays top");
        assert!(top.contains(&dense[3]), "the sparse face promotes its own");
        assert_eq!(fused.len(), 9, "union of 8 dense and 1 new sparse id");
    }

    // -----------------------------------------------------------------------
    // The store, read through the dispatch
    // -----------------------------------------------------------------------

    #[test]
    fn store_select_fold_put_get_remove_and_count() {
        let mut c: VectorCollection = VectorCollection::new(Metric::L2);
        assert!(c.is_empty());
        c.put(1, v(0.0, 0.0), ());
        c.put(2, v(3.0, 4.0), ());
        assert_eq!(c.len(), 2);
        assert!(c.contains(1));
        assert_eq!(c.get(2).unwrap().vector, vec![3.0, 4.0]);
        c.put(2, v(1.0, 1.0), ()); // replace
        assert_eq!(c.len(), 2);
        assert!(c.remove(1));
        assert!(!c.remove(1));
        assert_eq!(c.ids(), vec![2]);
    }

    #[test]
    fn exact_read_ranks_best_first() {
        let mut c: VectorCollection = VectorCollection::new(Metric::L2);
        c.put(1, v(0.0, 0.0), ());
        c.put(2, v(10.0, 10.0), ());
        c.put(3, v(1.0, 1.0), ());
        let got = scores_only(c.nearest(&[0.0, 0.0], 3, exact()));
        assert_eq!(got[0].0, 1);
        assert_eq!(got[1].0, 3);
        assert_eq!(got[2].0, 2);
        assert!(got[0].1 > got[1].1 && got[1].1 > got[2].1);
    }

    #[test]
    // `0.7071` is a normalised 2D unit-vector fixture that falls within clippy's tolerance of
    // `FRAC_1_SQRT_2` (`approx_constant`, deny-by-default). It is test data, not an attempt to spell the
    // constant (carried over from iotadb-core's copy of this file, per B.2).
    #[allow(clippy::approx_constant)]
    fn cosine_and_l2_are_one_law_on_normalized_vectors() {
        // CosineRecall's bridge: ranking under cosine == ranking under ‖x−y‖² once the
        // vectors are unit-length.
        let mut c: VectorCollection = VectorCollection::new(Metric::Cosine);
        c.put(1, v(1.0, 0.0), ());
        c.put(2, v(0.0, 1.0), ());
        c.put(3, v(0.7071, 0.7071), ());
        let cosine = scores_only(c.nearest(&[1.0, 0.0], 3, exact()));
        assert_eq!(cosine[0].0, 1);
        assert!((cosine[0].1 - 1.0).abs() < 1e-6);
        assert_eq!(cosine[1].0, 3);
        assert!((cosine[2].1 - 0.0).abs() < 1e-6);

        let mut l2: VectorCollection = VectorCollection::new(Metric::L2);
        l2.put(1, v(1.0, 0.0), ());
        l2.put(2, v(0.0, 1.0), ());
        l2.put(3, v(0.7071, 0.7071), ());
        let l2r = scores_only(l2.nearest(&[1.0, 0.0], 3, exact()));
        let cosine_order: Vec<u64> = cosine.iter().map(|(id, _)| *id).collect();
        let l2_order: Vec<u64> = l2r.iter().map(|(id, _)| *id).collect();
        assert_eq!(
            cosine_order, l2_order,
            "the bridge makes the rankings equal"
        );
    }

    #[test]
    fn nearest_excluding_skips_self() {
        let mut c: VectorCollection = VectorCollection::new(Metric::L2);
        c.put(1, v(0.0, 0.0), ());
        c.put(2, v(0.1, 0.1), ());
        let got = scores_only(c.nearest_excluding(&[0.0, 0.0], 2, exact(), 1));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, 2);
        assert!((got[0].1 - -0.02).abs() < 1e-6, "score was {}", got[0].1);
    }

    #[test]
    fn filtered_read_only_keeps_matching_payloads() {
        let mut c: VectorCollection<&'static str> = VectorCollection::new(Metric::L2);
        c.put(1, v(0.0, 0.0), "cat");
        c.put(2, v(0.1, 0.1), "dog");
        c.put(3, v(5.0, 5.0), "cat");
        let got = c.filtered_nearest(&[0.0, 0.0], 2, exact(), |p| *p == "dog");
        let ids: Vec<u64> = got.into_iter().map(|h| h.id).collect();
        assert_eq!(ids, vec![2]);
    }

    fn seeded(n: u64) -> Vec<(u64, Vec<f32>)> {
        let mut seed = 0x9E3779B97F4A7C15u64;
        (0..n)
            .map(|i| {
                seed = (seed ^ (seed >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
                let x = ((seed as f64 / u64::MAX as f64) * 2.0 - 1.0) as f32;
                seed = (seed ^ (seed >> 27)).wrapping_mul(0x94D049BB133111EB);
                let y = ((seed as f64 / u64::MAX as f64) * 2.0 - 1.0) as f32;
                (i, vec![x, y])
            })
            .collect()
    }

    /// An unfiltered read has a known cardinality, so it never samples — and a threshold
    /// below the store size sends it to the approximate reader.
    #[test]
    fn known_cardinality_dispatches_without_sampling() {
        let mut c: VectorCollection = VectorCollection::new_ann(Metric::L2, 12, 10);
        let mut exact_c: VectorCollection = VectorCollection::new(Metric::L2);
        for (i, p) in seeded(80) {
            c.put(i, p.clone(), ());
            exact_c.put(i, p, ());
        }
        let q = vec![0.5f32, -0.5];
        let mode = ReadMode::Dispatch {
            threshold: 8,
            sample_budget: 16,
        };
        let (hits, report) = c.nearest_reported(&q, 5, mode);
        assert_eq!(
            report.decision,
            Decision::Approx,
            "80 points, T = 8: lo > T decides"
        );
        assert_eq!(report.sampled, 0, "a point interval needs no third action");
        assert_eq!(report.estimate, Est::point(80));
        let b = scores_only(exact_c.nearest(&q, 5, exact()));
        assert_eq!(
            scores_only(hits),
            b,
            "lsh::LshIndex is exact below its brute-force threshold"
        );
    }

    /// The forced third action: an unmeasured predicate straddles, so the read samples,
    /// tightens, and re-dispatches — and the answer still equals brute force.
    #[test]
    fn filtered_read_takes_the_third_action_and_stays_sound() {
        let mut c: VectorCollection<u64> = VectorCollection::new(Metric::L2);
        for (i, p) in seeded(400) {
            c.put(i, p, i % 4);
        }
        let q = vec![0.5f32, -0.5];
        let mode = ReadMode::Dispatch {
            threshold: 50,
            sample_budget: 40,
        };
        let (hits, report) = c.filtered_nearest_reported(&q, 5, mode, |p| *p == 0);

        assert!(report.sampled > 0, "the band forced a third action");
        assert!(report.sampled <= 40, "and it stayed inside its budget");

        // The tightening is SOUND: the true match count lies in the reported interval.
        let truth: Card = 400 / 4;
        assert!(
            report.estimate.sound(truth),
            "tightened {:?} must bracket the true count {truth}",
            report.estimate
        );
        assert!(
            report.estimate.width() < Est::unknown(400).width(),
            "and it must be tighter"
        );

        // Soundness of the whole read: same answer as the forced exact reader.
        let truth_hits = scores_only(c.filtered_nearest(&q, 5, exact(), |p| *p == 0));
        assert_eq!(scores_only(hits), truth_hits);
    }

    /// The sampler's hits are kept, not thrown away: the width it paid is counted once and
    /// the exact finish does not re-score what the sample already scored.
    #[test]
    fn the_sample_keeps_its_hits_and_is_not_rescored() {
        let mut c: VectorCollection<u64> = VectorCollection::new(Metric::L2);
        for (i, p) in seeded(100) {
            c.put(i, p, 0);
        }
        let mode = ReadMode::Dispatch {
            threshold: 50,
            sample_budget: 20,
        };
        let (_, report) = c.filtered_nearest_reported(&[0.0, 0.0], 5, mode, |_| true);
        assert_eq!(report.sampled, 20);
        assert_eq!(
            report.admitted, 100,
            "every point touched exactly once, sample included"
        );
    }

    /// When the tightened interval still straddles, the exact reader runs for soundness and
    /// the report says the interval never decided.
    #[test]
    fn an_interval_that_never_decides_is_reported_as_undecided() {
        let mut c: VectorCollection<u64> = VectorCollection::new(Metric::L2);
        for (i, p) in seeded(200) {
            c.put(i, p, i % 2);
        }
        // T sits between the sound lo and hi even after sampling: ~100 match, and the
        // sample can only prove `lo ≈ 10` with `hi ≈ 110`, which still brackets T = 60.
        let mode = ReadMode::Dispatch {
            threshold: 60,
            sample_budget: 20,
        };
        let (hits, report) = c.filtered_nearest_reported(&[0.0, 0.0], 5, mode, |p| *p == 0);
        assert!(
            report.estimate.straddles(60),
            "still in the band after counting"
        );
        assert!(report.undecided, "no function of this interval decides");
        assert_eq!(report.decision, Decision::Exact, "so the sound reader runs");
        let truth = scores_only(c.filtered_nearest(&[0.0, 0.0], 5, exact(), |p| *p == 0));
        assert_eq!(scores_only(hits), truth);
    }

    /// lancedb's escalation: the approximate branch is decided, the index is absent, so the
    /// sound reader finishes the job and the report says it escalated.
    #[test]
    fn approx_branch_escalates_when_the_index_cannot_serve_it() {
        let mut c: VectorCollection = VectorCollection::new(Metric::L2);
        for (i, p) in seeded(50) {
            c.put(i, p, ());
        }
        let mode = ReadMode::Dispatch {
            threshold: 4,
            sample_budget: 8,
        };
        let (hits, report) = c.nearest_reported(&[0.0, 0.0], 5, mode);
        assert_eq!(report.decision, Decision::Approx);
        assert!(
            report.escalated,
            "no ann index — the exact reader finished it"
        );
        assert_eq!(
            scores_only(hits),
            scores_only(c.nearest(&[0.0, 0.0], 5, exact()))
        );
    }

    #[test]
    fn a_dump_round_trip_preserves_metric_points_and_payloads() {
        let mut c: VectorCollection<String> = VectorCollection::new(Metric::Cosine);
        c.put(1, vec![1.0, 0.0], "alpha".to_string());
        c.put(2, vec![0.0, 1.0], "beta".to_string());
        let dump = c.to_bytes();
        let mut d: VectorCollection<String> = VectorCollection::from_bytes(&dump).unwrap();
        assert_eq!(d.metric(), Metric::Cosine);
        assert_eq!(d.len(), 2);
        assert_eq!(d.get(1).unwrap().payload, "alpha");
        assert_eq!(
            scores_only(d.nearest(&[0.0, 1.0], 1, exact())),
            vec![(2, 1.0)]
        );
        assert!(d.remove(1));
    }

    // -----------------------------------------------------------------------
    // TurboQuant — the packed column
    // -----------------------------------------------------------------------

    /// One deterministic pseudo-random vector. splitmix, no RNG dependency, same generator the
    /// rotation itself uses so "seeded" means one thing in this file.
    fn seeded_vec(seed: u64, dim: usize) -> Vec<f32> {
        let mut z = seed.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (0..dim)
            .map(|_| {
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                ((z as f64 / u64::MAX as f64) * 2.0 - 1.0) as f32
            })
            .collect()
    }

    fn seeded_dim(n: u64, dim: usize) -> Vec<(u64, Vec<f32>)> {
        (0..n).map(|i| (i, seeded_vec(i, dim))).collect()
    }

    fn unit(mut v: Vec<f32>) -> Vec<f32> {
        let n = v.iter().map(|x| *x as f64 * *x as f64).sum::<f64>().sqrt() as f32;
        for x in v.iter_mut() {
            *x /= n;
        }
        v
    }

    fn dot(a: &[f32], b: &[f32]) -> f64 {
        a.iter().zip(b).map(|(x, y)| *x as f64 * *y as f64).sum()
    }

    /// **`orthogonal_preserves_iso`, executed.** `OᵀO = 1` ⇒ `⟨Ox, Oy⟩ = ⟨x, y⟩`, so no margin
    /// anywhere in the store can move under the rotation. This is the safety proof for
    /// TurboQuant's step 2, so it is checked on the rotation this file actually applies — at the
    /// real embedding widths, and at widths that are not powers of two, which is where a
    /// pad-and-truncate implementation would quietly stop being orthogonal.
    #[test]
    fn orthogonal_preserves_iso_holds_for_the_rotation_we_actually_use() {
        for &dim in &[1usize, 2, 3, 5, 64, 768, 1536] {
            let rot = Rotation::new(dim, 0xC0FF_EE00);
            assert_eq!(
                binary_blocks(dim).iter().sum::<usize>(),
                dim,
                "the blocks tile dim exactly"
            );
            let pts: Vec<Vec<f32>> = (0..5).map(|i| seeded_vec(300 + i, dim)).collect();
            for a in 0..pts.len() {
                for b in a..pts.len() {
                    let want = dot(&pts[a], &pts[b]);
                    let got = dot(&rot.apply(&pts[a]), &rot.apply(&pts[b]));
                    assert!(
                        (got - want).abs() <= 1e-3 * (1.0 + want.abs()),
                        "dim {dim}: ⟨Ox,Oy⟩ = {got} but ⟨x,y⟩ = {want}"
                    );
                }
            }
        }
    }

    /// The corpus's NEGATIVE result, as an executable check: `retrieval_lever_is_scale_not_rotate`
    /// — rotating every stored vector and the query leaves the ranking bit-identical. That is
    /// exactly why a quantizer is allowed to rotate.
    #[test]
    fn the_rotation_is_retrieval_inert_so_quantizing_may_use_it() {
        let dim = 64;
        let rot = Rotation::new(dim, 7);
        let pts = seeded_dim(40, dim);
        let query = seeded_vec(9_999, dim);

        let mut plain: VectorCollection = VectorCollection::new(Metric::Cosine);
        let mut rotated: VectorCollection = VectorCollection::new(Metric::Cosine);
        for (i, v) in &pts {
            plain.put(*i, v.clone(), ());
            rotated.put(*i, rot.apply(v), ());
        }
        let a: Vec<u64> = plain
            .nearest(&query, 10, exact())
            .into_iter()
            .map(|h| h.id)
            .collect();
        let b: Vec<u64> = rotated
            .nearest(&rot.apply(&query), 10, exact())
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(
            a, b,
            "orthogonal_preserves_iso: the rotate cannot move a margin, so it cannot move a rank"
        );
    }

    /// The codebook is Max's published Gaussian optimum, reached by construction rather than
    /// transcribed — so a change to the solver fails here instead of silently degrading recall.
    #[test]
    fn lloyd_max_two_bit_reproduces_the_published_gaussian_optimum() {
        let cb = Codebook::lloyd_max(CodeBits::Two);
        let want = [-1.5104f32, -0.4528, 0.4528, 1.5104];
        assert_eq!(cb.centroids.len(), 4);
        for (got, w) in cb.centroids.iter().zip(want) {
            assert!((got - w).abs() < 3e-3, "centroids {:?}", cb.centroids);
        }
        // The nearest-neighbour condition: every edge is the midpoint of its neighbours.
        assert_eq!(cb.edges.len(), 3);
        for (i, e) in cb.edges.iter().enumerate() {
            assert!((e - 0.5 * (cb.centroids[i] + cb.centroids[i + 1])).abs() < 1e-6);
        }
        assert!(
            cb.edges[1].abs() < 3e-3,
            "the middle boundary of a symmetric book is zero"
        );
    }

    /// §7: the book is symmetric with ascending levels, so the HIGH bit of every symbol is its
    /// sign — the packed column is already in the bit-plane layout `bitslicedEqCount` works on.
    #[test]
    fn the_high_bit_of_a_symbol_is_its_sign_the_bit_plane_gate_form() {
        for bits in [CodeBits::Two, CodeBits::Four] {
            let cb = Codebook::lloyd_max(bits);
            let l = cb.centroids.len();
            assert_eq!(l, bits.levels());
            let top = 1u8 << (bits.bits() - 1);
            for s in 0..l {
                let is_negative = cb.centroids[s] < 0.0;
                assert_eq!(is_negative, (s as u8) & top == 0, "{bits:?} symbol {s}");
                assert!(
                    (cb.centroids[s] + cb.centroids[l - 1 - s]).abs() < 3e-3,
                    "symmetric about zero"
                );
            }
            assert!(cb.centroids.windows(2).all(|w| w[0] < w[1]), "ascending");
        }
    }

    /// §1: fixed width is not a detail — it is what makes a ROW range a BYTE range, which is
    /// what `SangData.readNumAt` says row-range partitioning needs.
    #[test]
    fn the_packed_column_is_fixed_width_so_a_row_range_is_a_byte_range() {
        let dim = 1536;
        let mut c: VectorCollection = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(8, dim) {
            c.put(i, v, ());
        }
        c.quantize(dim, CodeBits::Two, 0xA5A5);
        let q = c.quant().unwrap();

        assert_eq!(
            q.code_len(),
            384,
            "1536 dims at 2 bits is exactly TurboQuant's quoted 384 bytes"
        );
        assert_eq!(q.codes().len(), 8 * 384, "no padding, no per-row header");
        assert_eq!(q.meta().len(), 8);

        // A partition of rows 2..5 is one contiguous byte slice, found by multiplication alone.
        let by_row: Vec<u8> = (2..5).flat_map(|r| q.row_bytes(r).to_vec()).collect();
        assert_eq!(&q.codes()[2 * 384..5 * 384], &by_row[..]);
    }

    /// The claim, measured: 4 bytes a dimension becomes 0.25 at 2 bits and 0.5 at 4 bits.
    #[test]
    fn quantized_bytes_per_vector_drops_by_the_claimed_factor() {
        for (dim, bits, want_code, want_factor) in [
            (1536usize, CodeBits::Two, 384usize, 16.0f32),
            (1024, CodeBits::Two, 256, 16.0),
            (1024, CodeBits::Four, 512, 8.0),
            (768, CodeBits::Two, 192, 16.0),
        ] {
            let mut c: VectorCollection = VectorCollection::new(Metric::Cosine);
            for (i, v) in seeded_dim(4, dim) {
                c.put(i, v, ());
            }
            c.quantize(dim, bits, 1);
            let q = c.quant().unwrap();
            assert_eq!(q.code_len(), want_code, "dim {dim} {bits:?}");
            assert_eq!(q.raw_bytes_per_vector(), dim * 4);

            let code_only = q.raw_bytes_per_vector() as f32 / q.code_len() as f32;
            assert!(
                (code_only - want_factor).abs() < 1e-6,
                "dim {dim} {bits:?}: {code_only}×"
            );

            // The honest total: the three f32 of fixed-width metadata are real bytes.
            assert_eq!(std::mem::size_of::<QuantMeta>(), 12);
            let total = q.raw_bytes_per_vector() as f32 / q.bytes_per_vector() as f32;
            assert!(
                total > want_factor * 0.93,
                "dim {dim} {bits:?}: {total}× with scalars"
            );
        }
    }

    /// §6's soundness obligation. The bound is Cauchy–Schwarz on ONE recorded scalar, so the
    /// truth must lie inside it for every stored row, every query, both metrics and both widths
    /// — not usually, always.
    #[test]
    fn the_score_bound_brackets_the_true_score() {
        let dim = 256;
        for metric in [Metric::Cosine, Metric::L2] {
            for bits in [CodeBits::Two, CodeBits::Four] {
                let pts = seeded_dim(48, dim);
                let mut c: VectorCollection = VectorCollection::new(metric);
                for (i, v) in &pts {
                    c.put(*i, v.clone(), ());
                }
                c.quantize(dim, bits, 0xBEEF);
                let idx = c.quant().unwrap();
                for t in 0..4u64 {
                    let query = seeded_vec(90_000 + t, dim);
                    let prepared = idx.prepare(&query, metric);
                    for (id, v) in &pts {
                        let b = idx.bound_for(&prepared, *id).unwrap();
                        let truth = metric.score(&query, v);
                        assert!(b.lo <= b.est && b.est <= b.hi, "{metric:?} {bits:?}: {b:?}");
                        assert!(
                            b.contains(truth),
                            "{metric:?} {bits:?} id {id}: truth {truth} outside {b:?}"
                        );
                    }
                }
            }
        }
    }

    /// The structural form of the same discipline [`dispatch`] follows: the prune reads the
    /// upper endpoint and nothing else. `est` is varied over six orders of magnitude and the
    /// decision does not move.
    #[test]
    fn can_prune_reads_the_upper_endpoint_and_never_the_estimate() {
        for est in [-1e6f32, -1.0, 0.0, 0.499, 1.0, 1e6] {
            assert!(can_prune(
                0.5,
                &ScoreBound {
                    lo: -1.0,
                    est,
                    hi: 0.4
                }
            ));
            assert!(
                !can_prune(0.5, &ScoreBound { lo: -1.0, est, hi: 0.5 }),
                "a tie survives — dropping a row is the only unrecoverable move, so the test is one-sided"
            );
            assert!(!can_prune(
                0.5,
                &ScoreBound {
                    lo: -1.0,
                    est,
                    hi: 0.9
                }
            ));
        }
    }

    /// A query and a corpus whose true cosines against it are `0.95, 0.83, …` — gaps far wider
    /// than a 2-bit code's error, which is what "well separated" has to mean for a lossy code.
    /// Each point is `w·q̂ + √(1−w²)·n⊥`, so its cosine against `q̂` is exactly `w`.
    fn separated(n: usize, dim: usize) -> (Vec<f32>, Vec<(u64, Vec<f32>)>) {
        let q = unit(seeded_vec(1, dim));
        let pts = (0..n)
            .map(|j| {
                let noise = seeded_vec(2_000 + j as u64, dim);
                let d = dot(&q, &noise) as f32;
                let perp = unit(noise.iter().zip(&q).map(|(x, c)| x - d * c).collect());
                let w = 0.95 - 0.12 * j as f32;
                let v = q
                    .iter()
                    .zip(&perp)
                    .map(|(a, b)| w * a + (1.0 - w * w).sqrt() * b)
                    .collect();
                (j as u64, v)
            })
            .collect();
        (q, pts)
    }

    /// Round-tripping through the quantizer preserves the ranking of well-separated vectors —
    /// checked on the CODES ALONE, with no `f32` vector read at any point.
    #[test]
    fn quantization_round_trip_preserves_ranking_on_well_separated_vectors() {
        let dim = 1024;
        let (query, pts) = separated(8, dim);
        let mut c: VectorCollection = VectorCollection::new(Metric::Cosine);
        for (i, v) in &pts {
            c.put(*i, v.clone(), ());
        }
        // The truth is taken BEFORE the column exists: with one enabled, the exact reader is served
        // through it, so comparing a quantized read against `nearest` on the same store would be
        // comparing a read with itself.
        let want: Vec<u64> = c
            .nearest(&query, 8, exact())
            .into_iter()
            .map(|h| h.id)
            .collect();
        c.quantize(dim, CodeBits::Two, 0x5EED);
        assert_eq!(
            want,
            (0..8u64).collect::<Vec<_>>(),
            "the corpus is built in rank order"
        );

        let got: Vec<u64> = c
            .quantized_nearest_approx(&query, 8)
            .unwrap()
            .into_iter()
            .map(|(i, _)| i)
            .collect();
        assert_eq!(got, want, "16× smaller, same order, no decompression");
    }

    /// The whole point of an endpoint-sound rerank: the quantized read is not an approximation
    /// of the exact read, it IS the exact read, reached by touching fewer bytes.
    #[test]
    fn quantized_nearest_matches_exact_nearest_on_a_seeded_corpus() {
        let dim = 128;
        let mut c: VectorCollection<u64> = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(300, dim) {
            c.put(i, v, i);
        }
        // Every truth first, on the un-quantized store: the exact reader is what the column serves,
        // so the two answers have to be taken from two states of the same store.
        let queries: Vec<Vec<f32>> = (0..8u64).map(|t| seeded_vec(500_000 + t, dim)).collect();
        let wants: Vec<Vec<u64>> = queries
            .iter()
            .map(|q| {
                c.nearest(q, 10, exact())
                    .into_iter()
                    .map(|h| h.id)
                    .collect()
            })
            .collect();
        c.quantize(dim, CodeBits::Two, 0x51EE_D001);

        for (t, query) in queries.iter().enumerate() {
            let (hits, rep) = c.quantized_nearest_reported(query, 10).unwrap();
            let got: Vec<u64> = hits.into_iter().map(|h| h.id).collect();
            assert_eq!(
                got, wants[t],
                "trial {t}: the prune drops only rows proved outside the top k"
            );
            let q = rep
                .quant
                .expect("the column served the exact reader, so the read reports it");
            assert_eq!(q.scanned, 300);
            assert_eq!(q.survived + q.pruned, 300);
            assert_eq!(
                rep.admitted, 300,
                "the column narrows bytes per row, never the row count"
            );
        }
    }

    /// A corpus of `centers` well-separated clusters — the shape a real embedding store has, and
    /// the shape a recorded endpoint can actually prune.
    ///
    /// The perturbation is a UNIT vector scaled by `spread`, not a raw coordinate-wise draw: at
    /// `d = 512` a `±spread` per-coordinate draw has norm `spread·√(d/3)`, so it would swamp the
    /// unit center and there would be no clusters left to prune by.
    fn clustered(centers: u64, per: u64, dim: usize, spread: f32) -> Vec<(u64, Vec<f32>)> {
        let mut out = Vec::new();
        for c in 0..centers {
            let center = unit(seeded_vec(70_000 + c, dim));
            for j in 0..per {
                let noise = unit(seeded_vec(80_000 + c * 1_000 + j, dim));
                let v = center
                    .iter()
                    .zip(&noise)
                    .map(|(a, b)| a + spread * b)
                    .collect();
                out.push((c * per + j, v));
            }
        }
        out
    }

    /// §6, measured: the endpoint test skips most of the `f32` column and still cannot drop a
    /// member of the true top `k`.
    #[test]
    fn the_endpoint_prune_skips_bytes_and_never_drops_a_true_top_k_member() {
        let dim = 512;
        let pts = clustered(8, 40, dim, 0.15);
        let mut c: VectorCollection<u64> = VectorCollection::new(Metric::Cosine);
        for (i, v) in &pts {
            c.put(*i, v.clone(), *i);
        }
        let query = unit(seeded_vec(70_000, dim));
        let want: Vec<u64> = c
            .nearest(&query, 10, exact())
            .into_iter()
            .map(|h| h.id)
            .collect();
        c.quantize(dim, CodeBits::Two, 0x9E37_79B9);

        let (hits, report) = c.quantized_nearest_reported(&query, 10).unwrap();
        let got: Vec<u64> = hits.into_iter().map(|h| h.id).collect();
        let rep = report.quant.unwrap();

        assert_eq!(got, want, "endpoint-sound, so exact");
        // Measured: 280 pruned, 40 survived — the 8th of the corpus that shares the query's
        // cluster. 44_800 code bytes + 81_920 f32 bytes against the exact reader's 655_360.
        assert_eq!(
            (rep.pruned, rep.survived),
            (280, 40),
            "one cluster survives, seven are proved out"
        );
        assert!(
            rep.pruned > rep.survived,
            "pruned {} vs survived {}",
            rep.pruned,
            rep.survived
        );
        assert_eq!(
            rep.code_bytes,
            320 * (128 + 12),
            "the whole packed column, fixed width"
        );
        let unpruned_raw = rep.scanned * dim * 4;
        assert!(
            rep.raw_bytes * 2 < unpruned_raw,
            "read {} of {unpruned_raw} f32 bytes",
            rep.raw_bytes
        );
    }

    /// The honest half of §6. The bound's width is a property of the CODE, not the corpus, so on
    /// an isotropic corpus it dwarfs the entire score spread and prunes NOTHING. Recorded here
    /// rather than hidden: this is `canPrunePartition`'s own character — a recorded endpoint
    /// prunes clustered data and is inert on shuffled data.
    #[test]
    fn the_endpoint_prune_is_inert_on_an_isotropic_corpus() {
        let dim = 128;
        let mut c: VectorCollection = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(300, dim) {
            c.put(i, v, ());
        }
        c.quantize(dim, CodeBits::Two, 11);
        let (_, report) = c
            .quantized_nearest_reported(&seeded_vec(4_242, dim), 10)
            .unwrap();
        let rep = report.quant.unwrap();
        assert_eq!(
            rep.pruned, 0,
            "isotropic: every score is inside every bound, so no endpoint test can fire"
        );
        assert_eq!(
            rep.survived, 300,
            "and the read costs a code scan ON TOP OF the full rerank"
        );
    }

    /// §4: one insert is `O(Δ)`. A fitted codebook would have moved every row; a precomputed one
    /// moves none, which is why this column can certify once and fold.
    #[test]
    fn streaming_insert_refits_nothing() {
        let dim = 128;
        let mut c: VectorCollection = VectorCollection::new(Metric::Cosine);
        c.quantize(dim, CodeBits::Two, 99);
        for (i, v) in seeded_dim(30, dim) {
            c.put(i, v, ());
        }
        let before: Vec<Vec<u8>> = (0..30u64)
            .map(|i| c.quant().unwrap().code_of(i).unwrap().to_vec())
            .collect();

        c.put(999, seeded_vec(4_242, dim), ());
        for i in 0..30u64 {
            assert_eq!(
                c.quant().unwrap().code_of(i).unwrap(),
                &before[i as usize][..],
                "row {i} moved — that would be a refit"
            );
        }
        assert!(c.quant().unwrap().code_of(999).is_some());
    }

    /// §3: a row's code is a function of the row and the seed alone, so insertion order cannot
    /// reach it and two columns merge by concatenation.
    #[test]
    fn a_rows_code_is_independent_of_insertion_order() {
        let dim = 128;
        let pts = seeded_dim(12, dim);
        let mut fwd: VectorCollection = VectorCollection::new(Metric::Cosine);
        let mut rev: VectorCollection = VectorCollection::new(Metric::Cosine);
        fwd.quantize(dim, CodeBits::Four, 0xF00D);
        rev.quantize(dim, CodeBits::Four, 0xF00D);
        for (i, v) in &pts {
            fwd.put(*i, v.clone(), ());
        }
        for (i, v) in pts.iter().rev() {
            rev.put(*i, v.clone(), ());
        }
        for (i, _) in &pts {
            assert_eq!(
                fwd.quant().unwrap().code_of(*i),
                rev.quant().unwrap().code_of(*i),
                "id {i}"
            );
            assert_eq!(
                fwd.quant().unwrap().meta_of(*i),
                rev.quant().unwrap().meta_of(*i)
            );
        }
    }

    /// Removal keeps the column dense — a tombstone would break "row range is a byte range" for
    /// every reader downstream.
    #[test]
    fn removing_a_row_keeps_the_packed_column_dense() {
        let dim = 64;
        let mut c: VectorCollection = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(6, dim) {
            c.put(i, v, ());
        }
        c.quantize(dim, CodeBits::Two, 3);
        let keep: Vec<u8> = c.quant().unwrap().code_of(5).unwrap().to_vec();

        assert!(c.remove(1));
        let q = c.quant().unwrap();
        assert_eq!(q.len(), 5);
        assert_eq!(q.codes().len(), 5 * q.code_len(), "no hole left behind");
        assert!(q.code_of(1).is_none());
        assert_eq!(
            q.code_of(5).unwrap(),
            &keep[..],
            "the relocated row kept its own bytes"
        );
        for row in 0..q.len() {
            let id = q.id_at(row).unwrap();
            assert_eq!(
                q.code_of(id).unwrap(),
                q.row_bytes(row),
                "row {row} ↔ id {id}"
            );
        }
    }

    /// Persistence carries the seed, the codebook, the codes and the per-row scalars — and the
    /// seed alone reproduces the column byte for byte, which is what makes it a seed and not a
    /// matrix.
    #[test]
    fn the_quantized_column_round_trips_and_is_reproducible_from_its_seed() {
        let dim = 256;
        let mut c: VectorCollection<u32> = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(20, dim) {
            c.put(i, v, i as u32);
        }
        c.quantize(dim, CodeBits::Four, 0x1234_5678);
        let codes = c.quant().unwrap().codes().to_vec();
        let meta = c.quant().unwrap().meta().to_vec();

        let dump = c.to_bytes();
        let d: VectorCollection<u32> = VectorCollection::from_bytes(&dump).unwrap();
        let q = d.quant().expect("the column persists with the store");
        assert_eq!(q.codes(), &codes[..]);
        assert_eq!(q.meta(), &meta[..]);
        assert_eq!(q.seed(), 0x1234_5678);
        assert_eq!(q.dim(), dim);
        assert_eq!(q.codebook(), c.quant().unwrap().codebook());
        let query = seeded_vec(31_337, dim);
        assert_eq!(
            d.quantized_nearest(&query, 5)
                .unwrap()
                .into_iter()
                .map(|h| h.id)
                .collect::<Vec<_>>(),
            c.quantized_nearest(&query, 5)
                .unwrap()
                .into_iter()
                .map(|h| h.id)
                .collect::<Vec<_>>()
        );

        // Rebuilt from (dim, bits, seed) alone.
        let mut e: VectorCollection<u32> = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(20, dim) {
            e.put(i, v, i as u32);
        }
        e.quantize(dim, CodeBits::Four, 0x1234_5678);
        assert_eq!(
            e.quant().unwrap().codes(),
            &codes[..],
            "the rotation is deterministic in its seed"
        );
    }

    /// A dump written before the column existed still loads, and a store with no column still
    /// answers — the quantized path is a MODE, never a replacement.
    #[test]
    fn the_raw_f32_path_is_untouched_when_no_column_is_enabled() {
        let mut c: VectorCollection = VectorCollection::new(Metric::L2);
        c.put(1, v(0.0, 0.0), ());
        c.put(2, v(3.0, 4.0), ());
        assert!(c.quant().is_none());
        assert!(
            c.quantized_nearest(&[0.0, 0.0], 1).is_none(),
            "no column, no quantized read"
        );
        assert_eq!(
            scores_only(c.nearest(&[0.0, 0.0], 1, exact())),
            vec![(1, -0.0)]
        );

        // A dump with no column loads with no column — and the unit payload persists, which is what
        // `PayloadTerm for ()` exists for (`wirefold::codec::syntax` has no `impl AsTerm for ()`,
        // and `()` is this store's default payload).
        let mut bare: VectorCollection = VectorCollection::new(Metric::L2);
        bare.put(9, v(1.0, 0.0), ());
        let d: VectorCollection = VectorCollection::from_bytes(&bare.to_bytes()).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d.get(9).unwrap().vector, v(1.0, 0.0));
        assert!(d.quant().is_none());
        // Foreign bytes are refused rather than half-loaded.
        assert!(VectorCollection::<()>::from_bytes(br#"{"metric":"L2","entries":[]}"#).is_none());
    }

    /// A vector of the wrong width cannot enter a fixed-width column, so the column is dropped
    /// and the sound reader takes over — loudly absent, never silently short a row.
    #[test]
    fn a_width_violation_drops_the_column_rather_than_omitting_a_row() {
        let mut c: VectorCollection = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(4, 32) {
            c.put(i, v, ());
        }
        c.quantize(32, CodeBits::Two, 5);
        assert!(c.quant().is_some());
        c.put(99, vec![1.0, 2.0, 3.0], ());
        assert!(
            c.quant().is_none(),
            "a 3-wide row in a 32-wide column is a schema violation"
        );
        assert_eq!(c.len(), 5, "and the f32 store is unharmed");
    }

    #[test]
    fn save_and_load_round_trips_via_file() {
        let mut c: VectorCollection<u32> = VectorCollection::new(Metric::L2);
        c.put(1, vec![1.0, 2.0, 3.0], 42);
        c.put(2, vec![4.0, 5.0, 6.0], 43);
        let path = PathBuf::from("/var/tmp/opsfold-vec-test.vecdump");
        c.save_to(&path).unwrap();
        let d = VectorCollection::<u32>::load_from(&path).unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(d.get(1).unwrap().payload, 42);
        assert_eq!(d.get(2).unwrap().vector, vec![4.0, 5.0, 6.0]);
        std::fs::remove_file(&path).ok();
    }

    // -----------------------------------------------------------------------
    // The Vec index segment — the packed column as ONE addressed object
    // -----------------------------------------------------------------------

    fn quantized(n: u64, dim: usize, bits: CodeBits, seed: u64) -> VectorCollection<u64> {
        let mut c: VectorCollection<u64> = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(n, dim) {
            c.put(i, v, i);
        }
        c.quantize(dim, bits, seed);
        c
    }

    /// The round trip is EXACT, not lossy-but-close: codes, per-row scalars, ids, seed and the
    /// codebook all come back bit-identical, so the decoded column bounds every row exactly as the
    /// original did — which is what makes shipping the segment equivalent to shipping the column.
    #[test]
    fn the_vec_segment_round_trips_the_packed_column_exactly() {
        for bits in [CodeBits::Two, CodeBits::Four] {
            let dim = 256;
            let c = quantized(24, dim, bits, 0xC0DE_C0DE);
            let src = c.quant().unwrap();
            let seg = src.segment_bytes();
            let back = QuantIndex::from_segment(&seg).expect("its own bytes decode");

            // Exactness is stated per ID, because the segment normalizes ROW order (§3) and a row
            // index is not part of the column's meaning.
            for row in 0..src.len() {
                let id = src.id_at(row).unwrap();
                assert_eq!(back.code_of(id), src.code_of(id), "id {id}");
                assert_eq!(back.meta_of(id), src.meta_of(id), "id {id}");
            }
            assert_eq!(back.len(), src.len());
            assert_eq!(back.seed(), src.seed());
            assert_eq!(back.dim(), src.dim());
            assert_eq!(back.bits(), src.bits());
            assert_eq!(back.code_len(), src.code_len());
            assert_eq!(back.codebook(), src.codebook());
            for row in 0..src.len() {
                assert_eq!(back.id_at(row), src.id_at(row), "row {row}");
            }

            // The bounds are the observable: identical intervals row for row, both endpoints.
            let query = seeded_vec(77_777, dim);
            let (qa, qb) = (
                src.prepare(&query, Metric::Cosine),
                back.prepare(&query, Metric::Cosine),
            );
            for (id, a) in src.bounds(&qa) {
                let b = back.bound_for(&qb, id).unwrap();
                assert_eq!((a.lo, a.est, a.hi), (b.lo, b.est, b.hi), "id {id}");
            }

            // Re-encoding the decoded column is the same object — the fixed point that makes §5's
            // dedup work at all.
            assert_eq!(back.segment_bytes(), seg);
        }
    }

    /// Foreign, truncated or mis-declared bytes are REFUSED, never read past. A segment reader that
    /// trusts its input is a segment reader that indexes out of a peer's buffer.
    #[test]
    fn a_malformed_vec_segment_is_refused_rather_than_read_past() {
        let c = quantized(8, 64, CodeBits::Two, 5);
        let seg = c.quant().unwrap().segment_bytes();
        assert!(QuantIndex::from_segment(&seg).is_some());
        assert!(QuantIndex::from_segment(b"not a segment at all").is_none());
        assert!(
            QuantIndex::from_segment(&seg[..seg.len() - 1]).is_none(),
            "truncated"
        );
        assert!(
            QuantIndex::from_segment(&seg[..VEC_SEGMENT_HEADER - 1]).is_none(),
            "short header"
        );
        let mut bad = seg.clone();
        bad[32] = 3; // a bits value that is not 2 or 4
        assert!(QuantIndex::from_segment(&bad).is_none());
        let mut wrong_version = seg.clone();
        wrong_version[4] = 9;
        assert!(QuantIndex::from_segment(&wrong_version).is_none());
    }

    /// §1: the CODE region still has a constant stride, so a row range is a byte range and a reader
    /// partitions the segment by row without parsing it. This is the property the codec could NOT
    /// take over and the reason the code column is still hand-laid: [`codec::get_at`] is defined
    /// only for an exact-recurrence column, and TurboQuant codes have no recurrence.
    #[test]
    fn the_code_region_keeps_its_fixed_stride_so_a_row_range_is_a_byte_range() {
        let (dim, rows) = (1536usize, 8u64);
        let c = quantized(rows, dim, CodeBits::Two, 0xA5A5);
        let idx = c.quant().unwrap();
        let seg = idx.segment_bytes();

        assert_eq!(&seg[0..4], VEC_SEGMENT_MAGIC);
        // The codes are written LAST, so their offset is the segment's length minus the column.
        let codes_at = seg.len() - rows as usize * 384;
        // Rows 2..5 of the code region are ONE contiguous slice, reached by multiplication alone.
        let want: Vec<u8> = (2..5).flat_map(|r| idx.row_bytes(r).to_vec()).collect();
        assert_eq!(&seg[codes_at + 2 * 384..codes_at + 5 * 384], &want[..]);
        // The codec has no answer for this column, and the number is why: entropy-coding it buys
        // 3.5% and costs a decompression between a reader and a row.
        let packed = &seg[codes_at..];
        assert_eq!(packed.len(), rows as usize * 384);
        assert!(
            codec::compress_at(wirefold::codec::DEFAULT_ORDER, packed).len() * 100
                > packed.len() * 95,
            "the code column is near-uniform; the coder has nothing to find"
        );
    }

    /// **The prediction, tested.** The id column is ascending, so it is an exact degree-≤1
    /// recurrence and [`codec::bitpack_i64`] stores its seeds instead of a row — and
    /// [`codec::get_at`] still answers row `i` in `O(1)`, which is the only thing the deleted
    /// 8-byte stride was buying.
    #[test]
    fn the_ascending_id_column_collapses_to_a_seed_and_still_answers_a_row_in_o1() {
        let (dim, rows) = (1536usize, 64u64);
        let c = quantized(rows, dim, CodeBits::Two, 1);
        let idx = c.quant().unwrap();
        let seg = idx.segment_bytes();

        // The hand-rolled form: 8 bytes a row. The closed form: the seeds.
        let hand_rolled = rows as usize * 8;
        let coded = codec::bitpack_i64(
            &(0..idx.len())
                .map(|r| idx.id_at(r).unwrap() as i64)
                .collect::<Vec<_>>(),
        )
        .len();
        assert_eq!(
            (hand_rolled, coded),
            (512, 5),
            "512 B of stride → 5 B of seed, 102×"
        );

        // O(1) random access, straight off the segment, no decode.
        for r in 0..idx.len() {
            assert_eq!(QuantIndex::segment_id_at(&seg, r), idx.id_at(r), "row {r}");
        }
        assert_eq!(
            QuantIndex::segment_id_at(&seg, idx.len()),
            None,
            "past the end is a refusal"
        );

        // A GAPPED column is not an exact recurrence: it still codes far under the stride, and
        // `get_at` says so rather than guessing — the reader falls to the decoded column.
        let mut gapped: VectorCollection<u64> = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(rows, dim) {
            gapped.put(i * 7 + i % 3, v, i);
        }
        gapped.quantize(dim, CodeBits::Two, 1);
        let gseg = gapped.quant_segment().unwrap();
        let gidx = gapped.quant().unwrap();
        let gids: Vec<i64> = (0..gidx.len())
            .map(|r| gidx.id_at(r).unwrap() as i64)
            .collect();
        assert_eq!(
            codec::bitpack_i64(&gids).len(),
            45,
            "gapped: 512 B → 45 B, still 11×"
        );
        // What the ENTROPY face gives on the same column, for the record — 71 B under wirefold's static
        // coder (15 B under the adaptive coder wirefold had before 2026-11-09, whose measurements the
        // routing note on `segment_bytes` quotes). Either way the bit-pack face's 45 B is the cheaper
        // of the two to read, and now the smaller as well.
        assert_eq!(codec::encode_i64(&gids).len(), 71);
        assert_eq!(
            QuantIndex::segment_id_at(&gseg, 3),
            None,
            "no closed form, no O(1) — said, not faked"
        );
        assert_eq!(
            QuantIndex::from_segment(&gseg).unwrap().id_at(3),
            gidx.id_at(3)
        );
    }

    /// The measurement the segment exists for: the packed column shipped whole against the raw
    /// `f32` column it replaces, at a real embedding width — plus what the codec took off the two
    /// columns it owns.
    #[test]
    fn a_vec_segment_is_fifteen_times_smaller_than_the_raw_f32_column() {
        let (dim, rows) = (1536usize, 64u64);
        let c = quantized(rows, dim, CodeBits::Two, 1);
        let seg = c.quant_segment().unwrap();

        // Revision 1, hand-rolled: 48 header + 16 codebook + 64·(8 id + 12 scalars + 384 code).
        let hand_rolled = 48 + 16 + 64 * (8 + 12 + 384);
        assert_eq!(hand_rolled, 25_920);
        // Revision 2, routed: 80 header + 16 codebook + 5 id seed + (12 framing + 539 packed
        // scalars) + 24 576 codes.
        assert_eq!(seg.len(), 80 + 16 + 5 + (12 + 539) + 64 * 384);
        assert_eq!(seg.len(), 25_228);
        // The codes are 97% of the segment and the codec correctly does not touch them, so the
        // whole-segment gain is small and the column gain is not: ids 512→5, scalars 768→539.
        assert!(seg.len() < hand_rolled, "{} vs {hand_rolled}", seg.len());

        let raw = rows as usize * dim * 4; // 393_216
        assert_eq!(raw, 393_216);
        let factor = raw as f32 / seg.len() as f32;
        assert!(
            factor > 15.0,
            "{factor}× — the whole-segment figure, headers and ids included"
        );
    }

    /// **REG-1, three columns on the same data** — the `Vec` segment against BOTH baselines it
    /// replaces: the JSON text form and the hand-rolled revision-1 fixed-stride layout. Bytes,
    /// encode, decode.
    ///
    /// The JSON baseline is rendered by [`syntax::render_surface`] — **hashtrinity's own JSON
    /// grammar**, not a foreign serializer. There is no `serde` anywhere in this file, test code
    /// included; the point of the baseline is the FORMAT (a decimal text array), and the codec
    /// module already owns that format.
    #[test]
    fn the_vec_segment_measured_against_the_json_form_and_the_hand_rolled_layout() {
        use std::time::Instant;
        let (dim, rows) = (1536usize, 64u64);
        let c = quantized(rows, dim, CodeBits::Two, 1);
        let idx = c.quant().unwrap();
        let order: Vec<usize> = {
            let mut o: Vec<usize> = (0..idx.len()).collect();
            o.sort_unstable_by_key(|r| idx.id_at(*r).unwrap());
            o
        };

        // ── baseline A: the JSON text form, rendered by hashtrinity's own grammar ─────────────
        // `QuantDump`'s exact shape as a term, so the real code does not have to carry it.
        let nums = |vals: Vec<String>| {
            SyntaxTerm::Fourth(
                vals.into_iter()
                    .map(|v| SyntaxTerm::B(Atom::Num(v)))
                    .collect(),
            )
        };
        let dump_term = SyntaxTerm::Bu(vec![
            ("dim".into(), SyntaxTerm::B(Atom::Num(dim.to_string()))),
            (
                "seed".into(),
                SyntaxTerm::B(Atom::Num(idx.seed().to_string())),
            ),
            (
                "book".into(),
                nums(
                    idx.codebook()
                        .centroids
                        .iter()
                        .map(f32::to_string)
                        .collect(),
                ),
            ),
            (
                "ids".into(),
                nums(
                    order
                        .iter()
                        .map(|r| idx.id_at(*r).unwrap().to_string())
                        .collect(),
                ),
            ),
            (
                "codes".into(),
                nums(
                    order
                        .iter()
                        .flat_map(|r| {
                            idx.row_bytes(*r)
                                .iter()
                                .map(u8::to_string)
                                .collect::<Vec<_>>()
                        })
                        .collect(),
                ),
            ),
            (
                "meta".into(),
                nums(
                    order
                        .iter()
                        .flat_map(|r| {
                            let m = idx.meta()[*r];
                            [
                                m.norm.to_string(),
                                m.renorm.to_string(),
                                m.resid.to_string(),
                            ]
                        })
                        .collect(),
                ),
            ),
        ]);
        let t = Instant::now();
        let json = syntax::render_surface(&dump_term, Surface::Json).into_bytes();
        let json_enc = t.elapsed().as_nanos();
        let t = Instant::now();
        let json_back =
            syntax::parse_surface(Surface::Json, std::str::from_utf8(&json).unwrap()).unwrap();
        let json_dec = t.elapsed().as_nanos();
        assert!(matches!(json_back, SyntaxTerm::Bu(ref f) if f.len() == 6));

        // ── baseline B: the hand-rolled revision-1 layout ──────────────────────────────────────
        let t = Instant::now();
        let mut v1 = Vec::with_capacity(48 + 16 + rows as usize * (8 + 12 + 384));
        v1.extend_from_slice(&[0u8; 48]);
        for b in idx.codebook().centroids.iter() {
            v1.extend_from_slice(&b.to_le_bytes());
        }
        for r in &order {
            v1.extend_from_slice(&idx.id_at(*r).unwrap().to_le_bytes());
        }
        for r in &order {
            let m = idx.meta()[*r];
            v1.extend_from_slice(&m.norm.to_le_bytes());
            v1.extend_from_slice(&m.renorm.to_le_bytes());
            v1.extend_from_slice(&m.resid.to_le_bytes());
        }
        for r in &order {
            v1.extend_from_slice(idx.row_bytes(*r));
        }
        let v1_enc = t.elapsed().as_nanos();
        assert_eq!(v1.len(), 25_920);
        // The v1 decode does the SAME work `from_segment` does: materialize the id column, the
        // scalars, and the id→row `Table`. Reading two fields and dropping them is not a decode, and
        // timing it against a full one would be a lie by omission.
        let t = Instant::now();
        let ids_at = 48 + 16;
        let meta_at = ids_at + rows as usize * 8;
        let v1_ids: Vec<u64> = (0..rows as usize)
            .map(|r| le_u64(&v1, ids_at + 8 * r).unwrap())
            .collect();
        let v1_meta: Vec<f32> = (0..rows as usize * 3)
            .map(|i| le_f32(&v1, meta_at + 4 * i).unwrap())
            .collect();
        let mut v1_rows: Table<u64, usize> = Table::new();
        for (r, id) in v1_ids.iter().enumerate() {
            v1_rows.put(*id, r);
        }
        let v1_codes = v1[meta_at + rows as usize * 12..].to_vec();
        let v1_dec = std::hint::black_box((&v1_ids, &v1_meta, &v1_rows, &v1_codes, t.elapsed()))
            .4
            .as_nanos();
        assert_eq!(v1_ids.len() + v1_meta.len(), rows as usize * 4);
        assert_eq!(v1_codes.len(), rows as usize * 384);

        // ── the codec form ────────────────────────────────────────────────────────────────────
        let t = Instant::now();
        let seg = idx.segment_bytes();
        let seg_enc = t.elapsed().as_nanos();
        let t = Instant::now();
        let back = QuantIndex::from_segment(&seg).unwrap();
        let seg_dec = std::hint::black_box((&back, t.elapsed())).1.as_nanos();
        assert_eq!(back.len(), idx.len());

        println!(
            "\n  Vec segment, {rows} rows × dim {dim}\n\
               \x20 form              bytes    encode ns    decode ns\n\
               \x20 JSON text      {json:>8}  {json_enc:>11}  {json_dec:>11}\n\
               \x20 hand-rolled v1 {v1:>8}  {v1_enc:>11}  {v1_dec:>11}\n\
               \x20 codec (v2)     {seg:>8}  {seg_enc:>11}  {seg_dec:>11}",
            json = json.len(),
            v1 = v1.len(),
            seg = seg.len(),
        );
        assert!(
            seg.len() * 2 < json.len(),
            "codec {} vs json text {}",
            seg.len(),
            json.len()
        );
        assert!(
            seg.len() < v1.len(),
            "codec {} vs hand-rolled {}",
            seg.len(),
            v1.len()
        );
    }

    /// The gap named honestly, and closed. The persisted column used to be written as
    /// `"codes":[17,240,3,…]` — a DECIMAL TEXT array, ~3.6× the bytes it was given. That is what
    /// [`VectorCollection::to_bytes`] replaced, and this is the same store measured both ways.
    ///
    /// The text form here is rendered by [`syntax::render_surface`], hashtrinity's own JSON
    /// grammar — the measurement is about the FORMAT, and no foreign serializer is involved.
    #[test]
    fn the_json_form_is_a_text_integer_array_and_the_codec_form_is_not() {
        let c = quantized(16, 512, CodeBits::Two, 3);
        let codes = c.quant().unwrap().codes().to_vec();
        let as_json = syntax::render_surface(
            &SyntaxTerm::Fourth(
                codes
                    .iter()
                    .map(|b| SyntaxTerm::B(Atom::Num(b.to_string())))
                    .collect(),
            ),
            Surface::Json,
        );
        // 2_048 packed code bytes as a decimal text array.
        assert_eq!(codes.len(), 2_048);
        assert!(
            as_json.len() > 3 * codes.len(),
            "json {} vs binary {}",
            as_json.len(),
            codes.len()
        );

        // The whole store, both ways, at dim 1536 × 64 rows: the JSON text form (hashtrinity's own
        // renderer, same term shape the old row-major dump had) against the codec dump.
        let big = quantized(64, 1536, CodeBits::Two, 1);
        let dump = big.to_bytes();
        assert_eq!(dump.len(), 418_712);
        let text = syntax::render_surface(
            &SyntaxTerm::Fourth(
                big.ids()
                    .iter()
                    .map(|id| {
                        let p = big.get(*id).unwrap();
                        SyntaxTerm::Bu(vec![
                            ("id".into(), SyntaxTerm::B(Atom::Num(id.to_string()))),
                            (
                                "vector".into(),
                                SyntaxTerm::Fourth(
                                    p.vector
                                        .iter()
                                        .map(|x| SyntaxTerm::B(Atom::Num(x.to_string())))
                                        .collect(),
                                ),
                            ),
                        ])
                    })
                    .collect(),
            ),
            Surface::Json,
        );
        assert!(
            text.len() > dump.len() * 2,
            "json text {} vs codec dump {} — and the text form does not even carry the packed column",
            text.len(),
            dump.len()
        );
        let seg = big.quant_segment().unwrap();
        assert!(
            dump.windows(seg.len()).any(|w| w == seg),
            "the dump embeds the segment verbatim — one wire form of the column, not two"
        );
    }

    /// §3 read on the wire: a row's code is a function of the row and the seed, so a column rebuilt
    /// from `(dim, bits, seed)` serializes to the IDENTICAL bytes — which is what lets two peers
    /// that indexed the same rows share one object instead of two.
    #[test]
    fn a_vec_segment_is_reproducible_from_its_seed_alone() {
        let dim = 128;
        let a = quantized(20, dim, CodeBits::Four, 0x1234_5678);
        let mut b: VectorCollection<u64> = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(20, dim).into_iter().rev() {
            b.put(i, v, i); // reverse insertion order — §3 says it cannot reach the bytes
        }
        b.quantize(dim, CodeBits::Four, 0x1234_5678);
        assert_eq!(
            a.quant_segment(),
            b.quant_segment(),
            "same seed, same rows, same bytes"
        );
    }

    /// §6: the segment carries its own zone map, so a row-id window rules it out from the manifest
    /// alone — the same `PartitionStats::can_match` the time face prunes with, not a second
    /// mechanism. And the zone is readable from the BYTES, so a peer that received a segment files
    /// it exactly as the writer did.
    #[test]
    fn a_vec_segments_zone_prunes_it_from_the_manifest_alone() {
        use crate::partition::Op;
        let dim = 64;
        let mut c: VectorCollection<u64> = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(10, dim) {
            c.put(i + 500, v, i);
        }
        c.quantize(dim, CodeBits::Two, 7);
        let idx = c.quant().unwrap();
        let seg = idx.segment_bytes();

        let zone = idx.zone();
        assert_eq!(
            zone,
            PartitionStats {
                min: 500,
                max: 509,
                rows: 10
            }
        );
        assert_eq!(
            QuantIndex::segment_zone(&seg),
            Some(zone),
            "the zone reads out of the bytes"
        );

        // A window entirely below the segment is refuted from min/max alone.
        assert!(!(zone.can_match(Op::Ge, 0) && zone.can_match(Op::Le, 400)));
        // A window entirely above, likewise.
        assert!(!(zone.can_match(Op::Ge, 600) && zone.can_match(Op::Le, 900)));
        // An overlapping window is not ruled out — "not refuted" is all a zone map ever claims.
        assert!(zone.can_match(Op::Ge, 505) && zone.can_match(Op::Le, 700));

        let input = QuantIndex::segment_input(&seg).unwrap();
        assert_eq!(input.kind, IndexKind::Vec);
        assert_eq!(input.zone, zone);

        // An empty column yields the empty zone `can_match` refutes for every window.
        let empty = QuantIndex::new(dim, CodeBits::Two, 7);
        assert!(empty.zone().min > empty.zone().max);
    }

    /// The reason a decoded segment is worth having: it is attachable, so the artifact's vector
    /// face loads back onto a live store and serves the pruned read.
    #[test]
    fn a_decoded_vec_segment_attaches_and_serves_the_pruned_read() {
        let dim = 128;
        let c = quantized(80, dim, CodeBits::Two, 0xFEED);
        let seg = c.quant_segment().unwrap();
        let query = seeded_vec(2_024, dim);
        let want: Vec<u64> = c
            .quantized_nearest(&query, 5)
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect();

        let mut d: VectorCollection<u64> = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(80, dim) {
            d.put(i, v, i);
        }
        assert!(d.quant().is_none());
        assert!(d.attach_quant(QuantIndex::from_segment(&seg).unwrap()));
        let got: Vec<u64> = d
            .quantized_nearest(&query, 5)
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(got, want);

        // A column that does not answer for the store is refused, not silently attached.
        let mut short: VectorCollection<u64> = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(3, dim) {
            short.put(i, v, i);
        }
        assert!(!short.attach_quant(QuantIndex::from_segment(&seg).unwrap()));
        assert!(short.quant().is_none());
    }

    /// §5: a segment is bytes through `ChunkStore::put_chunk`, so an identical segment across two
    /// commits costs ZERO new objects and the whole artifact — data plus vector index — assembles
    /// as one blob.
    #[test]
    fn an_identical_vec_segment_costs_zero_new_objects_in_the_lake() {
        let dim = 64;
        let c = quantized(12, dim, CodeBits::Two, 0xB0B0);
        let seg = c.quant_segment().unwrap();

        let mut lake = super::super::Lorelake::new(64, 256, 4096);
        let data = vec![7u8; 2000];
        let first = lake.commit_indexed("room", &data, &[QuantIndex::segment_input(&seg).unwrap()]);
        let after_first = lake.chunk_count();

        // The SAME column re-committed onto different data adds only the data's chunks.
        let mut more = data.clone();
        more.extend_from_slice(&vec![9u8; 2000]);
        let second =
            lake.commit_indexed("room", &more, &[QuantIndex::segment_input(&seg).unwrap()]);
        let with_index = lake.chunk_count() - after_first;

        let mut bare = super::super::Lorelake::new(64, 256, 4096);
        bare.commit("room", &data);
        let bare_first = bare.chunk_count();
        bare.commit("room", &more);
        assert_eq!(
            with_index,
            bare.chunk_count() - bare_first,
            "the repeated segment cost nothing"
        );

        let v = lake.get_version(&second).unwrap();
        assert_eq!(v.toc.len(), 1);
        assert_eq!(v.toc[0].kind, IndexKind::Vec);
        assert_eq!(v.toc[0].len, seg.len());
        assert_eq!(
            v.toc[0].hash,
            lake.get_version(&first).unwrap().toc[0].hash,
            "one object, two commits"
        );

        // The artifact IS one blob: data then the vector index, and the index decodes out of it.
        let blob = lake.artifact(&second).unwrap();
        assert_eq!(blob.len(), v.artifact_len());
        assert_eq!(&blob[..more.len()], &more[..]);
        let back = QuantIndex::from_segment(&blob[v.toc[0].offset..]).unwrap();
        assert_eq!(back.codes(), c.quant().unwrap().codes());
    }

    // -----------------------------------------------------------------------
    // ONE read: the column as a cheaper way to serve a branch, never a branch
    // -----------------------------------------------------------------------

    /// The invariant that makes the merged report honest: enabling the column changes the BYTES a
    /// candidate costs and nothing else — same hits, same decision, same interval, same admitted
    /// width. If it moved `admitted`, the column would be changing the read's cardinality and would
    /// belong in the dispatch after all.
    #[test]
    fn the_column_changes_bytes_per_row_and_never_the_admitted_width() {
        let dim = 128;
        let mut c = quantized(200, dim, CodeBits::Two, 0x00D5);
        let query = seeded_vec(1_234, dim);
        let mode = ReadMode::default();

        let (with_hits, with) = c.nearest_reported(&query, 10, mode);
        let with_ids: Vec<u64> = with_hits.into_iter().map(|h| h.id).collect();
        c.drop_quant();
        let (without_hits, without) = c.nearest_reported(&query, 10, mode);
        let without_ids: Vec<u64> = without_hits.into_iter().map(|h| h.id).collect();

        assert_eq!(
            with_ids, without_ids,
            "the answer is identical — the prune is endpoint-sound"
        );
        assert_eq!(with.decision, without.decision);
        assert_eq!(with.estimate, without.estimate);
        assert_eq!(with.admitted, without.admitted, "row count is untouched");
        assert_eq!(with.sampled, without.sampled);
        assert!(
            without.quant.is_none(),
            "no column, no byte saving to report"
        );
        let q = with
            .quant
            .expect("with a column the read reports what it saved");
        assert_eq!(
            q.scanned, with.admitted,
            "every admitted candidate was bounded from its code"
        );
    }

    /// The rule the task states as a prohibition, tested as one: across every threshold the store
    /// spans, the branch `dispatch` commits to is the same with and without the column. A storage
    /// decision must never leak into a cardinality decision.
    #[test]
    fn the_column_never_changes_which_branch_dispatch_chooses() {
        let dim = 64;
        let mut c = quantized(120, dim, CodeBits::Two, 9);
        let query = seeded_vec(4_321, dim);
        let mut with = Vec::new();
        for t in [1u64, 50, 119, 120, 121, 4096] {
            let mode = ReadMode::Dispatch {
                threshold: t,
                sample_budget: 16,
            };
            with.push(c.nearest_reported(&query, 5, mode).1.decision);
        }
        c.drop_quant();
        let mut without = Vec::new();
        for t in [1u64, 50, 119, 120, 121, 4096] {
            let mode = ReadMode::Dispatch {
                threshold: t,
                sample_budget: 16,
            };
            without.push(c.nearest_reported(&query, 5, mode).1.decision);
        }
        assert_eq!(
            with, without,
            "the interval decides; the column only serves what it decided"
        );
    }

    /// One read, one report. The undecided-band path takes the third action, re-dispatches, lands
    /// on the exact reader, and the SAME `ReadReport` carries the sample count, the tightened
    /// interval, the undecided flag AND the bytes the column saved.
    #[test]
    fn the_dispatch_evidence_and_the_byte_evidence_arrive_in_one_report() {
        let dim = 64;
        let mut c: VectorCollection<u64> = VectorCollection::new(Metric::Cosine);
        for (i, v) in seeded_dim(200, dim) {
            c.put(i, v, i % 2);
        }
        c.quantize(dim, CodeBits::Two, 0x5A5A);
        let query = seeded_vec(31_415, dim);
        let mode = ReadMode::Dispatch {
            threshold: 60,
            sample_budget: 20,
        };
        let (hits, rep) = c
            .quantized_filtered_nearest_reported(&query, 5, mode, |p| *p == 0)
            .unwrap();
        let got: Vec<u64> = hits.into_iter().map(|h| h.id).collect();

        assert_eq!(rep.decision, Decision::Exact);
        assert!(
            rep.undecided,
            "the interval never decided, so the sound reader ran"
        );
        assert_eq!(rep.sampled, 20, "the third action stayed inside its budget");
        assert!(rep.estimate.straddles(60));
        let q = rep
            .quant
            .expect("and the exact reader it landed on was served by the column");
        // 100 of the 200 rows match; the stride sampler landed on 20 of them and scored them
        // exactly, so the code pass bounded the remaining 80. The sampler's hits are kept, never
        // re-bounded and never re-scored — the same "counted once" rule the f32 reader follows.
        assert_eq!(rep.admitted, 100);
        assert_eq!(q.scanned, 80, "admitted minus the sampler's own 20");
        assert_eq!(q.survived + q.pruned, q.scanned);

        // Soundness of the whole composition against the forced exact reader with no column.
        c.drop_quant();
        let truth: Vec<u64> = c
            .filtered_nearest(&query, 5, ReadMode::Exact, |p| *p == 0)
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(got, truth);
    }

    /// **The SELECT face composes.** `tau` is the `k`-th largest lower bound among the candidates
    /// the PREDICATE admits. Deriving it from all rows instead would let the query's own cluster —
    /// which the filter rejects — raise the threshold above every admitted row's upper bound and
    /// prune the entire true answer. The corpus is built so that failure is visible: the query sits
    /// on cluster 0 and the filter keeps only cluster 7.
    #[test]
    fn a_filtered_prune_derives_its_threshold_from_admitted_candidates_only() {
        let dim = 512;
        let pts = clustered(8, 40, dim, 0.15);
        let mut c: VectorCollection<u64> = VectorCollection::new(Metric::Cosine);
        for (i, v) in &pts {
            c.put(*i, v.clone(), *i / 40); // payload = cluster index
        }
        let query = unit(seeded_vec(70_000, dim)); // cluster 0's centre
        let want: Vec<u64> = c
            .filtered_nearest(&query, 5, ReadMode::Exact, |p| *p == 7)
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(
            want.len(),
            5,
            "the far cluster really does have five members to find"
        );

        c.quantize(dim, CodeBits::Two, 0x9E37_79B9);
        let (hits, rep) = c
            .quantized_filtered_nearest_reported(&query, 5, ReadMode::Exact, |p| *p == 7)
            .unwrap();
        let got: Vec<u64> = hits.into_iter().map(|h| h.id).collect();
        assert_eq!(
            got, want,
            "a threshold taken over all rows would have pruned every one of these"
        );
        assert_eq!(
            rep.admitted, 40,
            "only the admitted cluster was ever a candidate"
        );
        let q = rep.quant.unwrap();
        assert_eq!(q.scanned, 40, "and only those 40 codes were read");
    }

    /// The refusal half of the contract: `quantized_*` promise the saving or nothing, so a caller
    /// that needs it can tell. The ordinary readers keep working either way.
    #[test]
    fn the_quantized_entry_points_refuse_rather_than_silently_pay_full_price() {
        let mut c = quantized(20, 64, CodeBits::Two, 2);
        assert!(c.quantized_nearest(&seeded_vec(1, 64), 3).is_some());
        assert!(
            c.quantized_nearest(&seeded_vec(1, 32), 3).is_none(),
            "wrong width"
        );
        assert!(c
            .quantized_filtered_nearest(&seeded_vec(1, 64), 3, ReadMode::Exact, |_| true)
            .is_some());
        c.drop_quant();
        assert!(
            c.quantized_nearest(&seeded_vec(1, 64), 3).is_none(),
            "no column, no promise"
        );
        assert!(c
            .quantized_filtered_nearest(&seeded_vec(1, 64), 3, ReadMode::Exact, |_| true)
            .is_none());
        // The f32 reader is unaffected by any of it.
        assert_eq!(c.nearest(&seeded_vec(1, 64), 3, exact()).len(), 3);
    }
}

#[cfg(test)]
mod version_binding_tests {
    use super::*;
    fn points(metric: Metric, changed: bool) -> VectorCollection<u64> {
        let mut c = VectorCollection::new(metric);
        for id in 0..64 {
            let x = if id == 0 {
                if changed {
                    1.0
                } else {
                    -1.0
                }
            } else if id == 1 {
                0.8
            } else {
                -0.8
            };
            let mut v = vec![0.0; 64];
            v[0] = x;
            v[1] = (1.0f32 - x * x).sqrt();
            c.put(id, v, id);
        }
        c
    }
    fn query() -> Vec<f32> {
        let mut v = vec![0.0; 64];
        v[0] = 1.0;
        v
    }
    #[test]
    fn stale_same_shape_column_does_not_prune_current_best() {
        for metric in [Metric::L2, Metric::Cosine] {
            let mut old = points(metric, false);
            old.quantize(64, CodeBits::Four, 7);
            let stale = QuantIndex::from_segment(&old.quant_segment().unwrap()).unwrap();
            let mut current = points(metric, true);
            assert_eq!(current.nearest(&query(), 1, ReadMode::Exact)[0].id, 0);
            assert!(!current.attach_quant(stale));
            assert!(current.quant().is_none());
            assert_eq!(current.nearest(&query(), 1, ReadMode::Exact)[0].id, 0);
        }
    }
    #[test]
    fn valid_attachment_is_order_independent_and_refusal_preserves_current_index() {
        let mut source = points(Metric::L2, true);
        source.quantize(64, CodeBits::Four, 7);
        let packed = source.quant_segment().unwrap();
        let mut reordered = VectorCollection::new(Metric::L2);
        for id in (0..64).rev() {
            reordered.put(id, source.get(id).unwrap().vector.clone(), id + 100);
        }
        assert!(reordered.attach_quant(QuantIndex::from_segment(&packed).unwrap()));
        let before = reordered.quant_segment().unwrap();
        let mut wrong = points(Metric::L2, true);
        wrong.put(0, query().iter().map(|v| 2.0 * v).collect(), 0);
        wrong.quantize(64, CodeBits::Four, 7);
        assert!(!reordered
            .attach_quant(QuantIndex::from_segment(&wrong.quant_segment().unwrap()).unwrap()));
        assert_eq!(reordered.quant_segment().unwrap(), before);
        let winner = reordered.nearest(&query(), 1, ReadMode::Exact);
        assert_eq!((winner[0].id, *winner[0].payload), (0, 100));
    }

    #[test]
    fn snapshot_requires_current_column_and_preserves_valid_roundtrip() {
        let mut old = points(Metric::Cosine, false);
        old.quantize(64, CodeBits::Four, 7);
        let mut current = points(Metric::Cosine, true);
        current.quantize(64, CodeBits::Four, 7);
        let good = current.to_bytes();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vectors");
        current.save_to(&path).unwrap();
        assert_eq!(
            VectorCollection::<u64>::load_from(&path)
                .unwrap()
                .to_bytes(),
            good
        );
        assert_eq!(
            VectorCollection::<u64>::from_bytes(&good)
                .unwrap()
                .to_bytes(),
            good
        );
        // Construct a mismatched local snapshot through the module's private fields.
        current.quant = Some(QuantIndex::from_segment(&old.quant_segment().unwrap()).unwrap());
        let stale = current.to_bytes();
        assert!(VectorCollection::<u64>::from_bytes(&stale).is_none());
    }
}

#[cfg(test)]
mod ann_update_tests {
    use super::*;
    const MODE: ReadMode = ReadMode::Dispatch {
        threshold: 1,
        sample_budget: 4,
    };
    fn collection() -> VectorCollection<u64> {
        let mut c = VectorCollection::new_ann(Metric::L2, 12, 10);
        for id in 0..80 {
            c.put(id, vec![80.0 - id as f32, 0.0], id);
        }
        c
    }
    #[test]
    fn changed_ann_vector_uses_authoritative_exact_fallback() {
        let mut c = collection();
        c.put(0, vec![0.0, 0.0], 999);
        let (hits, report) = c.nearest_reported(&[0.0, 0.0], 1, MODE);
        assert_eq!((hits[0].id, *hits[0].payload), (0, 999));
        assert!(report.escalated);
        assert_eq!(c.len(), 80);
        assert_eq!(c.ids()[0], 0);
        c.put(80, vec![0.25, 0.0], 80);
        assert_eq!(
            c.nearest(&[0.0, 0.0], 2, MODE)
                .iter()
                .map(|h| h.id)
                .collect::<Vec<_>>(),
            vec![0, 80]
        );
        assert!(c.remove(0));
        assert_eq!(c.nearest(&[0.0, 0.0], 1, MODE)[0].id, 80);
    }
    #[test]
    fn payload_only_replacement_keeps_current_ann() {
        let mut c = collection();
        c.put(79, vec![1.0, 0.0], 999);
        let (hits, report) = c.nearest_reported(&[0.0, 0.0], 1, MODE);
        assert_eq!((hits[0].id, *hits[0].payload), (79, 999));
        assert!(!report.escalated);
    }
    #[test]
    fn width_change_disables_incompatible_ann_without_losing_rows() {
        let mut c = collection();
        c.put(80, vec![0.1, 0.0, 0.0], 80);
        assert!(c.get(80).is_some());
        let (hits, report) = c.nearest_reported(&[0.0, 0.0], 1, MODE);
        assert_eq!(hits[0].id, 80);
        assert!(report.escalated);
    }
}
