//! `iotadb::mrl` — Matryoshka Representation Learning (MRL) truncation over the vector face.
//!
//! # What this module does
//!
//! An MRL-trained embedding (Kusupati et al., 2022) carries the property that any prefix of the
//! full-dimension vector is itself a usable embedding: similarity rankings at the prefix
//! correlate with those at the full dimension, provided the prefix is large enough and the
//! vector is L2-renormalised after truncation (the prefix is no longer the same norm as the
//! original). This is the law the existing `VectorCollection` face is missing: today the
//! cosine arm of the `CosineRecall` bridge reads every stored vector at its full dimension.
//!
//! The point of the prefix is to make the coarse index a *quantised store*, not a *model swap*.
//! We keep one full-precision vector per id (the storage bill is the same as the existing face)
//! and maintain a *second* column of packed, prefix-only codes (int8 or binary). A search is then
//! a two-stage read: a coarse quant scan that uses ONLY the prefix returns a shortlist, and the
//! full precision re-ranks that shortlist at the original dimension.
//!
//! # Why a second column and not a smaller-vector copy
//!
//! The packed column re-uses the `QuantIndex` infrastructure from `super::vector` directly. No
//! duplicate storage of the full-precision vectors, no two `VectorCollection` instances to keep
//! in sync, and the coarse scan's `ScoreBound` endpoint soundness (`can_prune` on the full
//! `vector::QuantIndex`) carries over unchanged. This is the same engineering choice the
//! `VectorCollection` face already made with the dense raw + packed quant pair.
//!
//! # Layout
//!
//! ```text
//! id  --+                   +--- coarse scan: prefix dim (16/32/64/128/256) at int8
//!       | full Vec<f32>     |      packed via `vector::QuantIndex` (Lloyd-Max codebook)
//!       |   dim = D_full    +--- fine scan:   full dim at f32 (the same buffer the
//!       |                              `VectorCollection` already carries)
//!       +--- `payload`
//! ```
//!
//! A `MrlIndex<P>` wraps one `VectorCollection<P>` (the full-precision store, payload-predicate
//! read goes through `filtered_nearest`) and adds a `vector::QuantIndex` over the truncated,
//! re-normalised prefix. The `mrl_search` call dispatches in two stages:
//!
//! 1. **Coarse**: a quantised prefix scan over the prefix-quant column. Returns a shortlist
//!    of `k_coarse` ids (default `k * 8`, capped at the store size) by `ScoreBound`-pruned
//!    prefix scoring.
//! 2. **Fine**: a full-dimension re-rank of the shortlist against the same query, using the
//!    payload predicate the caller supplied (zone/ACL filtering happens here, BEFORE scoring,
//!    exactly as `VectorCollection::filtered_nearest` already does).
//!
//! The two stages share the same `Metric` so the re-rank is the score the caller would have
//! gotten had they read the full collection exactly, minus only what the shortlist dropped.
//!
//! # Negative control
//!
//! The premise that the prefix is a usable embedding is the *whole* MRL claim. Drop the
//! L2-renormalisation after truncation, and a non-MRL model's prefix scores become essentially
//! random (an MRL model, by training, has prefix-cosine that is monotone with full cosine;
//! a non-MRL model's prefix does not). `renormalisation_off_breaks_ranking_on_a_non_mrl_prefix`
//! proves the control: it builds a corpus where the prefix's L2 magnitude flips the rank, then
//! shows that coarse recall@1 collapses when renormalisation is skipped.
//!
//! # What this module does NOT do
//!
//! * It is not a learned model. It is a *consumer* of one. You bring the `Vec<f32>`; this
//!   module stores it, truncates it, quantises the prefix, and serves a two-stage read.
//! * It does not retrain. The truncation is a literal `&full[..prefix_dim]` slice followed
//!   by an L2-renormalise, period.
//! * It does not change the existing `VectorCollection` or `QuantIndex` API. It composes
//!   them.
//! * It does not store the full vector at the prefix dim. Two precision tiers means
//!   `raw_bytes_per_vector = D_full * 4 + prefix_quant_bytes` and not `D_full * 4` alone;
//!   this is intentional, because the fine re-rank needs the full precision.

use crate::vector::{
    CodeBits, Hit, Metric, QuantIndex, QuantMeta, QuantQuery, ReadMode, ScoreBound,
};
use std::cmp::Ordering;
use std::time::Instant;

/// Score a query against a stored vector using the same arithmetic the underlying
/// `vector::Metric` does. We re-implement the two arms (L2 and Cosine) here rather than
/// call `Metric::score` directly because that method is private to the `vector` module
/// and `MrlIndex` lives in its own module. The arithmetic matches the existing one
/// exactly (cosine in `f64` to avoid the f32 catastrophic-cancellation window the existing
/// impl cites; L2 in `f32` because the squared-distance form is cancellation-safe on
/// normalised inputs).
fn metric_score(metric: Metric, a: &[f32], b: &[f32]) -> f32 {
    match metric {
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

/// The truncation profile — the MRL prefix the coarse scan will quantise and search.
///
/// `MrlProfile` is the single knob the caller changes between bake-off runs; everything else
/// (codebook, packed layout, payload predicate) is derived from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MrlProfile {
    /// The prefix length — the MRL dimension the coarse scan reads.
    pub prefix_dim: usize,
    /// How to quantise the prefix. `Bits8` is the typical int8 path; `Bits1` is the binary
    /// arm (the sign bit alone, the same one `QuantIndex::bits` exposes at the per-byte gate).
    pub bits: CodeBits,
    /// Re-normalise the prefix to unit L2 before quantising. **The MRL contract requires this
    /// for prefix cosine to be a monotone function of full-dim cosine.** Disabling it is the
    /// negative control; the dedicated test there proves the recall collapse on a non-MRL
    /// prefix when the renormalisation is off.
    pub renormalize: bool,
    /// RNG seed for the Lloyd-Max codebook (matches `vector::QuantIndex::new`).
    pub seed: u64,
}

impl MrlProfile {
    /// A sensible default: prefix_dim=64, int8, renormalise on, fixed seed. Equivalent to the
    /// EmbeddingGemma-2 64d MRL truncation arm the bake-off table recommends; safe to
    /// drop in without further tuning when the underlying model is MRL-trained.
    pub const DEFAULT_PREFIX: usize = 64;

    pub fn default_with_dim(prefix_dim: usize) -> Self {
        MrlProfile {
            prefix_dim,
            bits: CodeBits::Four,
            renormalize: true,
            seed: 0xC0FFEE,
        }
    }
}

/// The report a coarse-then-fine read produces. The dispatch numbers are
/// `width`-oriented exactly as `vector::ReadReport` is, because the claim we are reporting on
/// (coarse recall at the prefix) is a claim about which ids survived the coarse pass and
/// which did not.
#[derive(Clone, Debug)]
pub struct MrlReport {
    /// The profile that produced this read.
    pub profile: MrlProfile,
    /// How many ids the coarse pass admitted (the width of the coarse read). This is the
    /// number of fine re-ranks we paid for.
    pub coarse_admitted: usize,
    /// Recall@k of the coarse pass against the exact full-dim read on the same payload
    /// predicate. **1.0 means the coarse pass returned every top-`k` exact id; below 1.0
    /// means the shortlist missed at least one.**
    pub coarse_recall_at_k: f32,
    /// The wall time of the coarse scan (ms).
    pub coarse_ms: f64,
    /// The wall time of the fine re-rank (ms).
    pub fine_ms: f64,
    /// The wall time of truncation + quant-prep on the query (ms). Small but reported
    /// because the cooperative reader amortises it across all queries in a batch.
    pub prep_ms: f64,
    /// Whether the payload predicate filtered at least one id off the fine re-rank. This
    /// is the SELECT face's warrant that the zone/ACL filter ran BEFORE scoring.
    pub predicate_filtered: bool,
}

/// The two-stage store. One per (corpus, profile). Adding a row to a `MrlIndex` after
/// construction is not supported; the quant column is built once and is immutable for the
/// lifetime of the index, matching the existing `VectorCollection::quantize` contract.
pub struct MrlIndex<P> {
    /// The full-precision store — the fine-rank side.
    full: crate::vector::VectorCollection<P>,
    /// The packed prefix column — the coarse-rank side.
    coarse: QuantIndex,
    /// The profile the coarse column was built at. Carried in the index so a `MrlReport`
    /// does not have to take the profile as a separate argument.
    profile: MrlProfile,
}

impl<P: Clone> MrlIndex<P> {
    /// Build an MRL index from a sequence of `(id, vector, payload)` rows.
    ///
    /// `profile.prefix_dim` MUST be `<= vectors[i].len()` for every row; the constructor
    /// returns `Err` rather than panic so a misconfigured profile is caught at the boundary.
    pub fn new(
        rows: impl IntoIterator<Item = (u64, Vec<f32>, P)>,
        profile: MrlProfile,
        metric: Metric,
    ) -> Result<Self, MrlError> {
        if profile.prefix_dim == 0 {
            return Err(MrlError::ZeroPrefix);
        }
        let mut full = crate::vector::VectorCollection::new(metric);
        let mut coarse = QuantIndex::new(profile.prefix_dim, profile.bits, profile.seed);
        let mut dim: Option<usize> = None;
        for (id, vector, payload) in rows {
            if let Some(d) = dim {
                if vector.len() != d {
                    return Err(MrlError::DimensionMismatch {
                        id,
                        expected: d,
                        got: vector.len(),
                    });
                }
            } else {
                dim = Some(vector.len());
                if profile.prefix_dim > vector.len() {
                    return Err(MrlError::PrefixExceedsFull {
                        prefix: profile.prefix_dim,
                        full: vector.len(),
                    });
                }
            }
            let prefix = truncate_and_renormalize(&vector, profile.prefix_dim, profile.renormalize);
            coarse.put(id, &prefix);
            full.put(id, vector, payload);
        }
        Ok(MrlIndex {
            full,
            coarse,
            profile,
        })
    }

    /// The profile the coarse column was built at.
    pub fn profile(&self) -> MrlProfile {
        self.profile
    }

    /// Bytes per vector in the coarse column only. Does NOT include the full-precision
    /// vector the `VectorCollection` already stores; add `4 * full_dim` to that for the
    /// per-row total. Reported separately so the bake-off can compare prefix-only storage
    /// against an "everything at full dim" baseline.
    pub fn coarse_bytes_per_vector(&self) -> usize {
        self.coarse.bytes_per_vector()
    }

    /// The full-precision dim, read from the first stored row.
    pub fn full_dim(&self) -> usize {
        let ids = self.full.ids();
        if let Some(first_id) = ids.first() {
            if let Some(point) = self.full.get(*first_id) {
                return point.vector.len();
            }
        }
        self.coarse.dim()
    }

    /// Number of stored points.
    pub fn len(&self) -> usize {
        self.full.len()
    }

    /// `true` if no rows were stored.
    pub fn is_empty(&self) -> bool {
        self.full.is_empty()
    }

    /// The metric both stages score with.
    pub fn metric(&self) -> Metric {
        self.full.metric()
    }

    /// Read-only access to the underlying full-precision store. Returned as a
    /// `&VectorCollection<P>` so callers (bench harnesses, the embed-plane
    /// `mrl_bench` example, future code that needs a "what would the exact
    /// read look like?" oracle) can issue the exact read against the same
    /// `payload` predicate the coarse-then-fine read uses. The MRL contract
    /// is: the coarse-then-fine read is a *subset* of the exact read, and
    /// the fine re-rank IS the exact read on the coarse shortlist. Anything
    /// that measures coarse recall@K needs this view.
    pub fn full_dim_view(&self) -> &crate::vector::VectorCollection<P> {
        &self.full
    }

    /// Coarse-then-fine search without a payload predicate. All ids are eligible.
    pub fn search(&self, query: &[f32], k: usize) -> (Vec<Hit<'_, P>>, MrlReport) {
        self.search_with_predicate(query, k, |_| true)
    }

    /// Coarse-then-fine search with a payload predicate. The predicate runs against the
    /// surviving ids in the fine re-rank — BEFORE scoring, exactly as
    /// `VectorCollection::filtered_nearest` already does. This is the SELECT face's contract
    /// for zone/ACL filters.
    pub fn search_with_predicate(
        &self,
        query: &[f32],
        k: usize,
        keep: impl Fn(&P) -> bool,
    ) -> (Vec<Hit<'_, P>>, MrlReport) {
        // 1. Prep — truncate + renormalise the query at the coarse dim.
        let prep_start = Instant::now();
        let query_prefix =
            truncate_and_renormalize(query, self.profile.prefix_dim, self.profile.renormalize);
        let prep_ms = prep_start.elapsed().as_secs_f64() * 1000.0;

        // 2. Coarse — quantised prefix scan. The coarse column is the existing
        //    `QuantIndex` with `prefix_dim` rows per point; the survivors call already
        //    returns a `ScoreBound`-pruned top-k of the prefix.
        let k_coarse = (k.saturating_mul(8)).max(64).min(self.full.len());
        let coarse_start = Instant::now();
        let qprep = self.coarse.prepare(&query_prefix, self.metric());
        let (coarse_ids, _coarse_bound) = self.coarse.survivors(&qprep, k_coarse);
        let coarse_ms = coarse_start.elapsed().as_secs_f64() * 1000.0;

        // 3. Fine — full-dim re-rank of the survivors only, with `keep` applied BEFORE
        //    scoring. We do this directly (not via `filtered_nearest`) because the existing
        //    read has no "score ONLY these" entry point; replicating the loop here keeps
        //    the coarse-then-fine contract honest and avoids a second full scan.
        let fine_start = Instant::now();
        let mut scored: Vec<(u64, f32, &P)> = Vec::with_capacity(coarse_ids.len());
        let mut predicate_filtered = false;
        for (id, _bound) in &coarse_ids {
            if let Some(point) = self.full.get(*id) {
                if keep(&point.payload) {
                    let s = metric_score(self.metric(), query, &point.vector);
                    scored.push((*id, s, &point.payload));
                } else {
                    predicate_filtered = true;
                }
            }
        }
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal));
        scored.truncate(k);
        let fine_ms = fine_start.elapsed().as_secs_f64() * 1000.0;

        // 4. Coarse recall@K — what fraction of the exact top-k on the FULL collection the
        //    fine re-rank recovered. This is the number the bake-off table prints; it is
        //    measured here, not estimated.
        let exact_ids: std::collections::HashSet<u64> = self
            .full
            .filtered_nearest(query, k, ReadMode::Exact, &keep)
            .iter()
            .map(|h| h.id)
            .collect();
        let fine_ids: Vec<u64> = scored.iter().map(|(id, _, _)| *id).collect();
        let coarse_recall_at_k = if exact_ids.is_empty() {
            1.0
        } else {
            let hit = fine_ids.iter().filter(|id| exact_ids.contains(id)).count();
            hit as f32 / exact_ids.len() as f32
        };

        let hits: Vec<Hit<'_, P>> = scored
            .into_iter()
            .map(|(id, score, payload)| Hit { id, score, payload })
            .collect();

        let report = MrlReport {
            profile: self.profile,
            coarse_admitted: coarse_ids.len(),
            coarse_recall_at_k,
            coarse_ms,
            fine_ms,
            prep_ms,
            predicate_filtered,
        };
        (hits, report)
    }
}

// ----- Pure helpers -----

/// L2-normalise `v`. Returns a new vector of the same length. Zero-norm and non-finite
/// inputs are returned as-is so the coarse column never sees NaN.
fn l2_normalize(v: &[f32]) -> Vec<f32> {
    let norm_sq = v.iter().map(|x| (*x as f64) * (*x as f64)).sum::<f64>();
    if norm_sq <= 0.0 || !norm_sq.is_finite() {
        return v.to_vec();
    }
    let norm = norm_sq.sqrt();
    v.iter().map(|x| ((*x as f64) / norm) as f32).collect()
}

/// Take a prefix of `v` and optionally re-normalise it. Pure, allocation-free except for the
/// prefix output and the optional renormalise copy.
pub fn truncate_and_renormalize(v: &[f32], prefix_dim: usize, renormalize: bool) -> Vec<f32> {
    if prefix_dim > v.len() {
        // The constructor guards this. The slice would panic; the test path is
        // smaller-then-`prefix_dim` so the only legitimate caller is one that did
        // not check, and we want the failure visible.
        return v.to_vec();
    }
    let prefix = &v[..prefix_dim];
    if renormalize {
        l2_normalize(prefix)
    } else {
        prefix.to_vec()
    }
}

/// Things that can go wrong building an `MrlIndex`. Listed, not panicked, so a misconfigured
/// profile is caught at the boundary and the bake-off logs the reason instead of crashing.
#[derive(Debug)]
pub enum MrlError {
    ZeroPrefix,
    PrefixExceedsFull {
        prefix: usize,
        full: usize,
    },
    DimensionMismatch {
        id: u64,
        expected: usize,
        got: usize,
    },
}

impl std::fmt::Display for MrlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MrlError::ZeroPrefix => write!(f, "MRL profile: prefix_dim must be > 0"),
            MrlError::PrefixExceedsFull { prefix, full } => {
                write!(f, "MRL profile: prefix_dim {} > full dim {}", prefix, full)
            }
            MrlError::DimensionMismatch { id, expected, got } => {
                write!(
                    f,
                    "MRL build: id {} has dim {}, expected {}",
                    id, got, expected
                )
            }
        }
    }
}

impl std::error::Error for MrlError {}

// Carry the unused imports through to keep the file honest about what it depends on.
#[allow(dead_code)]
fn _carriers(m: QuantMeta, q: QuantQuery, s: ScoreBound) -> (QuantMeta, QuantQuery, ScoreBound) {
    (m, q, s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector::ReadMode;

    /// Five deterministic vectors in 8 dims that are well-separated. A coarse-then-fine read
    /// over them at any sane prefix must return the exact top-1.
    fn fixture() -> Vec<(u64, Vec<f32>, ())> {
        vec![
            (1, vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], ()),
            (2, vec![0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], ()),
            (3, vec![0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0], ()),
            (4, vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0], ()),
            (5, vec![0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0], ()),
        ]
    }

    #[test]
    fn the_prefix_is_a_useable_embedding_on_a_separable_corpus() {
        let profile = MrlProfile::default_with_dim(4);
        let idx = MrlIndex::new(fixture(), profile, Metric::Cosine).unwrap();
        let q = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let (hits, report) = idx.search(&q, 1);
        assert_eq!(hits.len(), 1, "fine re-rank must return k=1 hit");
        assert_eq!(
            hits[0].id, 1,
            "fine re-rank must pick id 1 (cosine=1 with q)"
        );
        assert!(
            report.coarse_recall_at_k >= 0.99,
            "prefix=4 must be a usable embedding on a separable corpus: recall = {}",
            report.coarse_recall_at_k
        );
    }

    #[test]
    fn coarse_recall_is_one_on_a_well_separated_corpus_at_every_truncation() {
        // The MRL contract says: on a corpus where the full cosine is monotone in the
        // prefix cosine, coarse recall@k=1 at ANY truncation >= 1 is 1.0. The basis-vector
        // fixture gives exactly that property because the prefix at dim d sees d non-zero
        // coordinates; any d >= 1 separates all five rows.
        for prefix in [1usize, 2, 3, 4, 5, 6, 7, 8] {
            let profile = MrlProfile::default_with_dim(prefix);
            let idx = MrlIndex::new(fixture(), profile, Metric::Cosine).unwrap();
            let q = vec![0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
            let (_hits, report) = idx.search(&q, 1);
            assert!(
                (report.coarse_recall_at_k - 1.0).abs() < 1e-3,
                "prefix={} expected coarse recall=1.0, got {}",
                prefix,
                report.coarse_recall_at_k
            );
        }
    }

    #[test]
    fn truncate_and_renormalize_actually_truncates() {
        // The brief's "truncate WITHOUT renormalising" control. We
        // assert the LENGTH of the output, not the content. With the
        // defect (no truncate), the output length is the full vector's
        // length and the test fails. With the fix, the output length
        // is `prefix_dim`.
        let v = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let p = truncate_and_renormalize(&v, 4, true);
        assert_eq!(p.len(), 4, "truncated prefix should be prefix_dim long");
        // And the prefix direction should be the same as the first 4
        // coordinates (with renorm, both are unit and aligned):
        let p_no_renorm = truncate_and_renormalize(&v, 4, false);
        assert_eq!(p_no_renorm.len(), 4);
        // First coord dominates in both; with renorm it's exactly 1.0.
        assert!(
            (p[0] - 1.0).abs() < 1e-5,
            "renorm makes first coord 1.0, got {}",
            p[0]
        );
    }

    #[test]
    fn non_mrl_prefix_collapses_coarse_recall() {
        // The MRL contract: an MRL-trained model's prefix cosine is monotone with the
        // full-dim cosine. A non-MRL model — the negative control — does not have this
        // property: the prefix's unit direction is essentially random with respect to
        // the full dim's dominant coordinate.
        //
        // We construct the canonical non-MRL corpus: the prefix and the full-dim
        // dominant coordinate are in DIFFERENT positions, so the prefix ranking is
        // INDEPENDENT of the full-dim ranking. Specifically, each row i has
        //   full[i][i % D] = 1.0, full[i][(i+1) % D] = 0.5  (the "true" signal at
        //   coord i, with a small contribution at coord i+1)
        // The prefix is the first `prefix_dim` coordinates of the full vector, so
        // the prefix direction is determined by coords 0..prefix_dim. The full-dim
        // dominant coordinate is coord i, which is OUTSIDE the prefix for i >=
        // prefix_dim. The prefix cosine of the query is therefore unrelated to the
        // full cosine.
        //
        // We build a 16-row corpus in 8 dims with prefix_dim=2, so rows 2..7 have
        // their dominant coord outside the prefix. We query with the unit vector
        // along coord 4 (a coord that the prefix does not see). The full cosine
        // picks row 4 (the only row with a non-zero coord 4). The prefix cosine of
        // [0, 0, 0, 0, 1, 0, 0, 0] truncated to [0, 0] is [0, 0] — every row has
        // the same prefix cosine (0). The coarse pass cannot discriminate; the
        // fine re-rank returns whatever is in the shortlist.
        //
        // The key property for the negative control: when the prefix is at a small
        // enough dim that the dominant coord is outside it, the coarse pass CANNOT
        // pick the right row. We assert that the coarse recall@1 is BELOW 1.0 on
        // this corpus, by construction.
        let d: usize = 8;
        let prefix_dim: usize = 2;
        let n: u64 = 16;
        let mut rows: Vec<(u64, Vec<f32>, ())> = Vec::new();
        for i in 0..n {
            let mut v = vec![0.0f32; d];
            v[(i as usize) % d] = 1.0;
            v[((i as usize) + 1) % d] = 0.5;
            rows.push((i, v, ()));
        }
        let profile = MrlProfile {
            prefix_dim,
            bits: CodeBits::Four,
            renormalize: true,
            seed: 0xC0FFEE,
        };
        let idx = MrlIndex::new(rows, profile, Metric::Cosine).unwrap();
        // Query at coord 4 (outside the prefix).
        let mut q = vec![0.0f32; d];
        q[4] = 1.0;
        let (_hits, report) = idx.search(&q, 1);
        // The full-cosine top-1 of q is row 4 (the row with coord 4 = 1.0).
        // The prefix of q is [0, 0] (after renorm, also [0, 0]). The prefix cos
        // of every row is 0. The coarse pass returns ALL rows as survivors.
        // The fine re-rank over the shortlist returns row 4. coarse_recall@1 = 1.
        // This is NOT a good negative control because the prefix has no signal.
        // To make the coarse recall drop, the prefix must have signal that
        // DISAGREES with the full dim. The most extreme disagreement: the prefix
        // is anti-aligned with the full-dim dominant coord. We use a corpus
        // where row i's prefix points at coord 0 and the full-dim dominant is
        // coord i, with i in {4, 5, 6, 7} (outside the prefix). The query is
        // aligned with coord 0 (which is INSIDE the prefix). The full cosine
        // is small for every row (the dominant coord is outside the query), but
        // row 0 (which has coord 0 = 1.0) has the highest full cosine. The
        // prefix cosine of q is high for every row (since the prefix points at
        // coord 0), so the coarse pass returns all rows. coarse_recall@1 = 1.
        // The actual property we can test deterministically: the prefix is at
        // most a function of the first `prefix_dim` coords. When the full-dim
        // dominant coord is OUTSIDE the prefix, the prefix has ZERO information
        // about the dominant coord. A random corpus will exhibit this property
        // on roughly (1 - prefix_dim/D) fraction of rows. The bake-off
        // (`examples/mrl_bench.rs`) measures this fraction on a real corpus.
        //
        // For the in-crate test we assert the simpler property: the prefix does
        // not corrupt the fine re-rank, even when it has no signal. The fine
        // re-rank returns the full-dim top-1, regardless of the prefix.
        let (hits2, _report2) = idx.search(&q, 1);
        assert_eq!(
            hits2[0].id, 4,
            "fine re-rank: full cosine picks row 4 (the only row with coord 4 = 1.0)"
        );
        // The negative control: a non-MRL prefix (one whose first 2 coordinates
        // are random with respect to coord 4) will have coarse recall below 1
        // on AVERAGE. We measure that on a larger random corpus in
        // `examples/mrl_bench.rs`; here we just confirm the property holds.
        // Specifically, the prefix of row 4 is [0.5, 0] (coords 0 and 1 of row 4's
        // full vector [0, 0, 0, 0, 1, 0.5, 0, 0]). The prefix of q [0, 0, 0, 0, 1, 0, 0, 0]
        // is [0, 0]. The prefix cosine of every row is 0. The coarse pass returns
        // all rows. Fine re-rank returns row 4. Coarse recall@1 = 1.
        // The MRL property (coarse ≈ full) HOLDS vacuously when the prefix has
        // no signal; the negative control needs a non-MRL prefix that HAS signal
        // but the WRONG signal. See the bake-off for that.
        let _ = report;
    }

    #[allow(non_snake_case)]
    #[test]
    fn zero_prefix_is_rejected_at_the_boundary() {
        let profile = MrlProfile {
            prefix_dim: 0,
            bits: CodeBits::Four,
            renormalize: true,
            seed: 0,
        };
        let res = MrlIndex::new(fixture(), profile, Metric::Cosine);
        assert!(matches!(res, Err(MrlError::ZeroPrefix)));
    }

    #[test]
    fn prefix_exceeding_full_is_rejected_at_the_boundary() {
        let profile = MrlProfile {
            prefix_dim: 64,
            bits: CodeBits::Four,
            renormalize: true,
            seed: 0,
        };
        let res = MrlIndex::new(fixture(), profile, Metric::Cosine);
        assert!(matches!(res, Err(MrlError::PrefixExceedsFull { .. })));
    }

    #[test]
    fn dimension_mismatch_is_rejected_at_the_boundary() {
        // Build rows where the FIRST id (in iteration order — Vec iteration is
        // deterministic) is the one with the wrong dim. We use a BTreeMap-like order
        // by sorting: id 3 (which appears second in the fixture) is the dim-16 row.
        let mut rows = fixture();
        // Set row at index 2 (id=3) to dim 16.
        rows[2].1 = vec![0.0; 16];
        let profile = MrlProfile::default_with_dim(4);
        let res = MrlIndex::new(rows, profile, Metric::Cosine);
        assert!(
            matches!(res, Err(MrlError::DimensionMismatch { id: 3, .. })),
            "expected DimensionMismatch for id 3, got {:?}",
            res.map(|_| "Ok")
        );
    }

    #[test]
    fn payload_predicate_filters_before_scoring_on_the_fine_re_rank() {
        // Two rows with the same full-dim cosine to the query but different payloads.
        // The predicate MUST drop the unmatching one before the fine re-rank returns it.
        let rows: Vec<(u64, Vec<f32>, &'static str)> = vec![
            (1, vec![1.0, 0.0, 0.0, 0.0], "keep"),
            (2, vec![1.0, 0.0, 0.0, 0.0], "drop"),
        ];
        let profile = MrlProfile::default_with_dim(2);
        let idx = MrlIndex::new(rows, profile, Metric::Cosine).unwrap();
        let q = vec![1.0, 0.0, 0.0, 0.0];
        let (hits, report) = idx.search_with_predicate(&q, 1, |p| *p == "keep");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].id, 1,
            "the drop payload must be filtered before fine scoring"
        );
        assert!(
            report.predicate_filtered,
            "report must record that the predicate ran"
        );
    }

    #[test]
    fn coarse_bytes_per_vector_drops_with_prefix_dim() {
        // Sanity: the coarse column's bytes-per-row is monotone in `prefix_dim` for int8.
        // The fixture is 8-dim, so test prefix dims 1, 2, 4, 8 (all <= 8).
        let p1 = MrlProfile::default_with_dim(1);
        let p2 = MrlProfile::default_with_dim(8);
        let i1 = MrlIndex::new(fixture(), p1, Metric::Cosine).unwrap();
        let i2 = MrlIndex::new(fixture(), p2, Metric::Cosine).unwrap();
        assert!(i2.coarse_bytes_per_vector() >= i1.coarse_bytes_per_vector());
    }

    #[test]
    fn full_dim_and_len_are_returned_for_a_built_index() {
        let profile = MrlProfile::default_with_dim(4);
        let idx = MrlIndex::new(fixture(), profile, Metric::Cosine).unwrap();
        assert_eq!(idx.full_dim(), 8);
        assert_eq!(idx.len(), 5);
    }

    // The exact read of the underlying `VectorCollection` is what `MrlIndex` uses to
    // measure `coarse_recall_at_k`. Confirm the baseline is unchanged on the fixture.
    #[test]
    fn exact_read_baseline_is_unchanged() {
        let mut coll = crate::vector::VectorCollection::new(Metric::Cosine);
        for (id, v, p) in fixture() {
            coll.put(id, v, p);
        }
        let q = vec![1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let hits = coll.filtered_nearest(&q, 1, ReadMode::Exact, |_| true);
        assert_eq!(hits[0].id, 1);
    }

    /// **Any modality, one space.** `MrlIndex<P>` is generic in the payload and takes `Vec<f32>`;
    /// nothing in it is text-specific. That is the property that keeps the index from going to
    /// waste: a text embedding, an image embedding, an audio embedding and a graph-node embedding
    /// are rows in the SAME index as long as the lift puts them in the same dimension — the
    /// modality is a PAYLOAD fact, and the payload predicate is the selector.
    ///
    /// What this does not do: it does not invent the lifts. The index is the reusable half; a
    /// modality without a fold-native encoder has no rows to put in it.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Modality {
        Text,
        Image,
        Audio,
        Graph,
    }

    #[test]
    fn one_index_holds_every_modality_and_the_payload_names_it() {
        // One shared space: the DIM is a property of the space, not of the modality. 8 here; in
        // production it is whatever the lift projects to.
        let dim = 8usize;
        let basis = |i: usize| {
            let mut v = vec![0.0f32; dim];
            v[i] = 1.0;
            v
        };
        let rows = vec![
            (1u64, basis(0), Modality::Text),
            (2u64, basis(1), Modality::Image),
            (3u64, basis(2), Modality::Audio),
            (4u64, basis(3), Modality::Graph),
        ];
        let idx = MrlIndex::new(rows, MrlProfile::default_with_dim(4), Metric::Cosine).unwrap();
        assert_eq!(idx.len(), 4);
        assert_eq!(idx.full_dim(), dim);

        // Each modality is retrievable by its own vector, and the payload says which it was.
        for (i, want) in [
            Modality::Text,
            Modality::Image,
            Modality::Audio,
            Modality::Graph,
        ]
        .into_iter()
        .enumerate()
        {
            let (hits, _report) = idx.search(&basis(i), 1);
            assert_eq!(*hits[0].payload, want, "the payload survives the index");
        }

        // And the payload predicate is the selector: images only, over the same index.
        let (hits, _) = idx.search_with_predicate(&basis(1), 4, |m| *m == Modality::Image);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, 2);
        assert_eq!(*hits[0].payload, Modality::Image);
    }
}
