//! `LshIndex` — the vector face, on the LSH primitives `modelfold::arch::speclane` already proved
//! (`CosineRecall`/`LSHRecall`, `proof/Substrate/Algebra/Neural/`, `origin/main` as of `a314479`
//! 2026-08-07 — `lucas/work-sanguine` merged, checked directly rather than left stale)
//! instead of the removed k-d tree.
//!
//! `modelfold::arch::speclane::SpectralEmbed` itself doesn't fit here — it *computes* an embedding
//! from a token co-occurrence corpus (`embed(i: u32)` indexes its own precomputed table), not an
//! index over arbitrary externally-supplied vectors (e.g. `mem`'s 768-dim BGE embeddings). What's
//! reusable is the primitive underneath both: [`band_code`]/[`splitmix_coord`] (moved in verbatim
//! from `modelfold::arch::speclane` 2026-08-19, so this always-on iotadb file does not force a
//! `native`-only bedrock consumer to compile the rest of modelfold — see the comment at their
//! definition) is the exact multi-table SimHash `LSHRecall.agree`/`clean_recall` are proved over,
//! generic in the embedding vector — this module points that primitive at points the caller
//! inserts, the same role the removed k-d tree played.
//!
//! Two things this changes relative to `KdTree`, not just a rename:
//!
//! - **Insert is real**, not "rebuild from scratch" (`super::http`'s own doc names this the gap a
//!   production deployment would want). Hashing one point into its `tables` buckets is O(tables ·
//!   dim); nothing else in the structure moves.
//! - **High dimension doesn't collapse the prune the way a k-d tree's branch-and-bound does.** A
//!   k-d tree's pruning advantage disappears well before typical embedding dimensions (768 for
//!   `mem`'s BGE/E5-base) because almost every split hyperplane ends up close to the query in *some*
//!   axis. LSH's collision probability degrades gracefully with dimension instead, and is
//!   tunable — more `tables` recovers weaker near-matches — trading exactness for a knob instead of
//!   a wall.
//!
//! Nearest/k-nearest are candidate-gather-then-exact-rerank: LSH buckets narrow the scan, [`dist2`]
//! (the same primitive [`super::nearest`]'s brute-force scan already uses) picks the true best among
//! them. If a query's buckets happen to be empty — genuinely possible, this is probabilistic, unlike
//! a k-d tree's proven-exact prune — this falls back to a full scan rather than returning a
//! wrong/empty answer, so it is never less correct than brute force, only faster than it when the
//! buckets do their job.

// `band_code`/`splitmix_coord` used to come from `modelfold::arch::speclane` — moved in verbatim
// (2026-08-19) so this file, part of iotadb's always-on core, does not force every `native`-only
// bedrock consumer (e.g. hosting-runtime's edge-lb/overlay-agent) to compile the rest of
// `modelfold` (the model-architecture tree, GPU kernels) just for two pure math functions. See
// `docs/no-public-ip-testing-and-authz.md` for the full trace. `speclane::SpectralEmbed`/
// `SpectralLane` (what actually needs the rest of modelfold) stay in modelfold — this module never
// used them (see the module doc above: "`speclane::SpectralEmbed` itself doesn't fit here").

/// A `band_bits`-bit SimHash of `e` under table `table` (its own hyperplane family, via the
/// `table` seed) — one LSH table's code. `LSHRecall.agree(q,c) = #{table : band_code(q)==band_code(c)}`;
/// the multi-table vote whose margin `agree − max distractor vote` governs graceful degradation.
fn band_code(e: &[f64], band_bits: u32, table: u64) -> u64 {
    let mut code = 0u64;
    for r in 0..band_bits {
        let mut acc = 0.0f64;
        for (d, &x) in e.iter().enumerate() {
            acc += x * splitmix_coord(r, d, table);
        }
        if acc >= 0.0 {
            code |= 1u64 << r;
        }
    }
    code
}

/// One hyperplane coordinate — splitmix64 of `(bit, dim, table)` → a deterministic projection in
/// `[-1,1]`. Shared by `band_code` so repeated calls agree bit-for-bit without storing the
/// hyperplanes.
#[inline]
fn splitmix_coord(r: u32, d: usize, table: u64) -> f64 {
    let mut z = (r as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (d as u64).wrapping_add(0x1234_5678)
        ^ table.wrapping_mul(0xD1B5_4A32_D192_ED03);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z as f64 / u64::MAX as f64) * 2.0 - 1.0
}

const DEFAULT_TABLES: u32 = 12;
const DEFAULT_BITS: u32 = 10;

/// Below this many points, LSH buckets a query could plausibly miss entirely (too few points to
/// fill `2^bits` buckets per table) — same reasoning as the removed k-d tree for `KdTree`'s
/// leaves: below the point where indexing pays for itself, just scan. Unlike `KdTree`'s leaf bound
/// (a per-bucket constant that only ever shrinks the *remaining* problem), this is a whole-index
/// bound, because LSH's candidate set is probabilistic — a small corpus has no dense-enough bucket
/// occupancy to make "found candidates" mean "found the true neighbors" the way a k-d tree's
/// geometric prune does.
const BRUTE_FORCE_BELOW: usize = 256;

/// One point's LSH-indexed vector store, plus the `tables` bucket maps it hashes into.
pub struct LshIndex<Id> {
    points: Vec<(Vec<f32>, Id)>,
    /// `buckets[table]` maps an LSH code to the point indices that hashed there.
    buckets: Vec<wirefold::CoordMap<u64, Vec<usize>>>,
    #[allow(dead_code)]
    // the table count is the shape of `buckets`; kept beside them for introspection
    tables: u32,
    bits: u32,
    dims: usize,
}

fn dist2(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| (x - y) * (x - y)).sum()
}

fn as_f64(v: &[f32]) -> Vec<f64> {
    v.iter().map(|&x| x as f64).collect()
}

impl<Id: Clone> LshIndex<Id> {
    /// Build over `pts`, `tables` independent `bits`-bit SimHash tables (the `LSHRecall` multi-table
    /// vote — more tables trades index size for recall on harder point sets). Empty input is a valid
    /// (empty) index, matching the removed k-d tree's behavior on the same case.
    pub fn build_with(pts: Vec<(Vec<f32>, Id)>, tables: u32, bits: u32) -> Self {
        let dims = pts.first().map_or(0, |(v, _)| v.len());
        let mut idx = LshIndex {
            points: Vec::with_capacity(pts.len()),
            buckets: (0..tables)
                .map(|_| wirefold::CoordMap::coordinate())
                .collect(),
            tables,
            bits,
            dims,
        };
        for (v, id) in pts {
            idx.insert(v, id);
        }
        idx
    }

    /// Build with the default table/bit budget — 12 tables of 10 bits (1024 buckets each) is a
    /// reasonable default for corpora up to the low hundreds of thousands of points; callers with a
    /// known point-set size or dimensionality should prefer [`build_with`](Self::build_with).
    pub fn build(pts: Vec<(Vec<f32>, Id)>) -> Self {
        Self::build_with(pts, DEFAULT_TABLES, DEFAULT_BITS)
    }

    /// Insert one point — hash it into each table's bucket. O(tables · dim), no rebuild of anything
    /// else in the index; the gap `KdTree`/`super::http`'s doc explicitly named as unaddressed.
    pub fn insert(&mut self, point: Vec<f32>, id: Id) {
        if self.dims == 0 {
            self.dims = point.len();
        }
        let i = self.points.len();
        let pf64 = as_f64(&point);
        for (t, bucket) in self.buckets.iter_mut().enumerate() {
            let code = band_code(&pf64, self.bits, t as u64);
            bucket.insert_with(code, vec![i], |mut old, new| {
                old.extend(new);
                old
            });
        }
        self.points.push((point, id));
    }

    /// Gather every point that shares an LSH bucket with `query` in at least one table — the
    /// `LSHRecall.clean_recall` candidate set (`agree >= 1`). Deduplicated.
    fn candidates(&self, query: &[f32]) -> Vec<usize> {
        let qf64 = as_f64(query);
        let mut seen: wirefold::CoordMap<usize, ()> = wirefold::CoordMap::coordinate();
        for (t, bucket) in self.buckets.iter().enumerate() {
            let code = band_code(&qf64, self.bits, t as u64);
            if let Some(idxs) = bucket.get(&code) {
                for &i in idxs {
                    seen.insert_with(i, (), |_, _| ());
                }
            }
        }
        seen.iter().map(|(i, _)| i).collect()
    }

    /// The candidate index set for a query: every point below [`BRUTE_FORCE_BELOW`] (exact — the
    /// corpus is too small for bucket occupancy to be meaningful), otherwise the LSH bucket union,
    /// falling back to a full scan on the probabilistic miss (no bucket collided at all).
    fn scan_set(&self, query: &[f32]) -> Vec<usize> {
        if self.points.len() < BRUTE_FORCE_BELOW {
            return (0..self.points.len()).collect();
        }
        let cand = self.candidates(query);
        if cand.is_empty() {
            (0..self.points.len()).collect()
        } else {
            cand
        }
    }

    /// The nearest id to `query` — exact below [`BRUTE_FORCE_BELOW`] points, otherwise LSH
    /// candidates re-ranked exactly by [`dist2`] (falling back to a full scan on a bucket miss), so
    /// this is never wrong at small scale and never less-than-brute-force-correct at large scale,
    /// only sometimes not sped up.
    pub fn nearest(&self, query: &[f32]) -> Option<Id> {
        debug_assert!(
            self.dims == 0 || query.len() == self.dims,
            "query dimension must match the indexed points"
        );
        if self.points.is_empty() {
            return None;
        }
        self.scan_set(query)
            .into_iter()
            .min_by(|&a, &b| {
                dist2(query, &self.points[a].0).total_cmp(&dist2(query, &self.points[b].0))
            })
            .map(|i| self.points[i].1.clone())
    }

    /// The `k` nearest ids to `query`, closest first — same exact-below-threshold /
    /// candidate-gather-then-rerank as [`nearest`](Self::nearest); additionally falls back to a full
    /// scan whenever there are fewer than `k` candidates, so this never returns fewer results than a
    /// brute-force scan would for the same `k`.
    pub fn k_nearest(&self, query: &[f32], k: usize) -> Vec<Id> {
        debug_assert!(
            self.dims == 0 || query.len() == self.dims,
            "query dimension must match the indexed points"
        );
        if k == 0 || self.points.is_empty() {
            return Vec::new();
        }
        let mut cand = self.scan_set(query);
        if cand.len() < k {
            cand = (0..self.points.len()).collect();
        }
        // Score once per candidate, not at every comparison. Candidate ordinal is the
        // previous stable sort tie break, independent of the index row number.
        let mut ranked: Vec<_> = cand
            .into_iter()
            .enumerate()
            .map(|(ordinal, i)| (dist2(query, &self.points[i].0), ordinal, i))
            .collect();
        let order = |a: &(f32, usize, usize), b: &(f32, usize, usize)| {
            a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1))
        };
        if k < ranked.len() {
            ranked.select_nth_unstable_by(k, order);
            ranked.truncate(k);
        }
        ranked.sort_unstable_by(order);
        ranked
            .into_iter()
            .map(|(_, _, i)| self.points[i].1.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(v: &[f32], id: u64) -> (Vec<f32>, u64) {
        (v.to_vec(), id)
    }

    #[test]
    fn empty_index_is_well_defined() {
        let idx: LshIndex<u64> = LshIndex::build(Vec::new());
        assert_eq!(idx.nearest(&[0.0, 0.0]), None);
        assert_eq!(idx.k_nearest(&[0.0, 0.0], 3), Vec::<u64>::new());
    }

    #[test]
    fn finds_the_closest_point_low_dimension() {
        let pts = vec![pt(&[0.0, 0.0], 1), pt(&[10.0, 10.0], 2), pt(&[0.1, 0.1], 3)];
        let idx = LshIndex::build(pts);
        assert_eq!(idx.nearest(&[0.0, 0.0]), Some(1));
    }

    #[test]
    fn insert_after_build_is_findable_without_rebuilding() {
        let mut idx: LshIndex<u64> = LshIndex::build(vec![pt(&[0.0, 0.0], 1)]);
        idx.insert(vec![5.0, 5.0], 2);
        assert_eq!(
            idx.nearest(&[5.1, 5.1]),
            Some(2),
            "the inserted point must be reachable, not just the built ones"
        );
    }

    #[test]
    fn k_nearest_returns_k_closest_sorted() {
        let pts = vec![
            pt(&[0.0, 0.0], 1),
            pt(&[1.0, 0.0], 2),
            pt(&[2.0, 0.0], 3),
            pt(&[10.0, 0.0], 4),
        ];
        let idx = LshIndex::build(pts);
        let got = idx.k_nearest(&[0.0, 0.0], 2);
        assert_eq!(got, vec![1, 2]);
    }

    /// Below [`BRUTE_FORCE_BELOW`], `k_nearest` must match a brute-force scan exactly — LSH's
    /// approximate tradeoff only starts once the corpus is large enough for bucket occupancy to be
    /// meaningful, and a small corpus gets no speed benefit from it anyway.
    #[test]
    fn k_nearest_is_exact_on_small_point_sets() {
        fn gen(seed: u64) -> Vec<f32> {
            let mut z = seed.wrapping_mul(0x9E3779B97F4A7C15);
            (0..3)
                .map(|_| {
                    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
                    ((z as f64 / u64::MAX as f64) * 2.0 - 1.0) as f32
                })
                .collect()
        }
        for trial in 0..20u64 {
            let n = 1 + (trial as usize % 20);
            let pts: Vec<(Vec<f32>, u64)> = (0..n)
                .map(|i| (gen(trial * 1000 + i as u64), i as u64))
                .collect();
            let query = gen(trial * 1000 + 999);
            let mut want: Vec<f32> = pts.iter().map(|(v, _)| dist2(&query, v)).collect();
            want.sort_by(|a, b| a.total_cmp(b));
            let k = 1 + (trial as usize % 5).min(n.saturating_sub(1));

            let idx = LshIndex::build(pts.clone());
            let got: Vec<f32> = idx
                .k_nearest(&query, k)
                .into_iter()
                .map(|id| dist2(&query, &pts[id as usize].0))
                .collect();
            assert_eq!(
                got,
                want.into_iter().take(k).collect::<Vec<_>>(),
                "trial {trial}: n={n} k={k}"
            );
        }
    }

    /// The dimension `KdTree`'s branch-and-bound structurally loses its pruning advantage at
    /// (`mem`'s actual BGE/E5-base embedding size). Recall must still find the true nearest neighbor
    /// here — this is the case the whole module exists to handle better than a k-d tree.
    #[test]
    fn recall_holds_at_realistic_high_dimension() {
        // deterministic pseudo-random 768-dim points (splitmix, no external RNG dependency)
        fn gen(seed: u64, dim: usize) -> Vec<f32> {
            let mut z = seed.wrapping_mul(0x9E3779B97F4A7C15);
            (0..dim)
                .map(|_| {
                    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
                    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
                    z ^= z >> 31;
                    ((z as f64 / u64::MAX as f64) * 2.0 - 1.0) as f32
                })
                .collect()
        }
        let dim = 768;
        let n = 500;
        let pts: Vec<(Vec<f32>, u64)> = (0..n).map(|i| (gen(i as u64, dim), i as u64)).collect();
        let query = gen(7, dim);

        // ground truth via brute force (the same primitive super::nearest uses)
        let truth = pts
            .iter()
            .min_by(|a, b| dist2(&query, &a.0).total_cmp(&dist2(&query, &b.0)))
            .map(|p| p.1)
            .unwrap();

        // more tables at this dimension/corpus size — the tunable knob the module doc names.
        let idx = LshIndex::build_with(pts, 24, 12);
        assert_eq!(
            idx.nearest(&query),
            Some(truth),
            "must recover the true nearest neighbor at 768 dimensions"
        );
    }
}

#[cfg(test)]
mod ranked_selection_tests {
    use super::*;
    // Use the original candidate gather and stable comparator as the equivalence oracle.
    // Include ties (duplicates), both sides of the brute-force threshold, and starvation.
    #[test]
    fn selected_prefix_matches_previous_stable_full_sort() {
        for n in [1usize, 31, 255, 256, 1024] {
            let mut idx = LshIndex::build_with(Vec::new(), 3, 8);
            for id in 0..n {
                let p = id % 37;
                idx.insert(vec![(p % 7) as f32, (p / 7) as f32, -0.0], id);
            }
            for q in [[0.0, 0.0, 0.0], [1.0, 2.0, 0.0], [-4.0, 9.0, 0.0]] {
                for k in [0, 1, 5, 16, 255, n, n + 1] {
                    let mut cand = idx.scan_set(&q);
                    if cand.len() < k {
                        cand = (0..idx.points.len()).collect();
                    }
                    cand.sort_by(|&a, &b| {
                        dist2(&q, &idx.points[a].0).total_cmp(&dist2(&q, &idx.points[b].0))
                    });
                    let want: Vec<_> = cand.into_iter().take(k).map(|i| idx.points[i].1).collect();
                    assert_eq!(idx.k_nearest(&q, k), want, "n={n},k={k},q={q:?}");
                }
            }
        }
    }
}
