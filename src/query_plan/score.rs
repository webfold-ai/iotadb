//! A score is a cell, and the cell is exact.
//!
//! The planner's per-document accumulator is a [`Cell<i64>`] on the **hyperbolic** face of
//! `R[x]/(x^2 - sigma)`. That face has two independent channels (`Cell::upper = a + b`,
//! `Cell::lower = a - b`), and cell addition is componentwise, so each channel sums on its own:
//!
//! - the **lower** channel is the exact score so far, the sum of the contributions scored;
//! - the **upper** channel is that plus a bound on every contribution not scored yet.
//!
//! A scored contribution `s` is the cell `(s, 0)`: upper and lower are both `s`. A contribution we
//! have only a bound `u` for is the cell `(u/2, u/2)`: upper `u`, lower `0`. The bound is rounded
//! up to even so the half is exact; `i64` has no halves and that is the honest limit
//! (`Halve` is not implemented for it).
//!
//! Pruning is the algebra's **discard**. `apeiron::map::keystore` says every lossy operation a
//! table performs, "culling by interest" included, is a hyperbolic operation, and that the
//! hyperbolic face is the only one with a projection that keeps one lane and destroys the other. A
//! candidate whose upper channel cannot reach the k-th score is discarded; one whose channels meet
//! is exact.
//!
//! Scores are fixed-point integers (`2^-SCALE_BITS` units) and not `f32` because of the merge:
//! `apeiron::map::merge` classes an `f32` sum as an `OrderedMonoid`, species `Ordered`, which cannot
//! be split across threads or shards and recombined. Integer addition is a `Monoid`, species `Free`,
//! and cell addition inherits that. Order-free is what lets shards merge, and what makes a result
//! independent of the order the query terms arrive in.

use apeiron::{Cell, Sigma};

/// The face scores live on. Hyperbolic: two channels, and a discard.
pub(super) const FACE: Sigma = Sigma::Hyperbolic;

/// Fixed-point scale: a score of `1.0` is `1 << SCALE_BITS`.
pub const SCALE_BITS: u32 = 20;

/// `1.0` in fixed point.
pub const ONE: i64 = 1 << SCALE_BITS;

/// A bound for a term whose bound is not finite: huge, even, and small enough that a handful of them sum
/// without overflow.
pub(super) const UNBOUNDED: i64 = 1 << 58;

/// A BM25 contribution, rounded to the nearest fixed-point unit. A non-finite score is `0`, as the
/// f32 scorer treats it.
#[must_use]
pub fn quantize(score: f32) -> i64 {
    if !score.is_finite() {
        return 0;
    }
    let scaled = f64::from(score) * ONE as f64;
    scaled
        .round()
        .clamp(i64::MIN as f64 / 4.0, i64::MAX as f64 / 4.0) as i64
}

/// A bound that no [`quantize`]d score of an `f32` score `<= bound` can exceed, rounded up to even.
///
/// `quantize(s) <= s * ONE + 0.5`, so `ceil(bound * ONE) + 1` covers it; the next even number keeps
/// the half in [`pending`] exact. An infinite or non-finite bound stays unbounded.
#[must_use]
pub fn bound_q(bound: f32) -> i64 {
    if !bound.is_finite() {
        return UNBOUNDED;
    }
    let up = (f64::from(bound) * ONE as f64)
        .ceil()
        .clamp(0.0, UNBOUNDED as f64) as i64
        + 1;
    up + (up & 1)
}

/// A scored contribution: upper and lower channel both `q`.
#[must_use]
pub fn exact(q: i64) -> Cell<i64> {
    Cell::new(q, 0)
}

/// A contribution known only to be at most `bound_even`: upper `bound_even`, lower `0`.
///
/// # Panics
///
/// In debug builds, if `bound_even` is odd (the half would not be exact).
#[must_use]
pub fn pending(bound_even: i64) -> Cell<i64> {
    debug_assert!(
        bound_even % 2 == 0,
        "a bound must be even to split into two channels"
    );
    Cell::new(bound_even / 2, bound_even / 2)
}

/// The exact score so far: the lower channel.
#[must_use]
pub fn lower(c: Cell<i64>) -> i64 {
    c.lower(FACE).unwrap_or(0)
}

/// The most the score can still be: the upper channel.
#[must_use]
pub fn upper(c: Cell<i64>) -> i64 {
    c.upper(FACE).unwrap_or(i64::MAX)
}

/// A fixed-point score as the float a client reads.
#[must_use]
pub fn to_f64(q: i64) -> f64 {
    q as f64 / ONE as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use apeiron::cell::fold;

    #[test]
    fn exact_and_pending_cells_carry_the_two_channels() {
        let e = exact(700);
        assert_eq!((lower(e), upper(e)), (700, 700));
        let p = pending(1000);
        assert_eq!((lower(p), upper(p)), (0, 1000));
        let s = e.add(p);
        assert_eq!(
            (lower(s), upper(s)),
            (700, 1700),
            "channels sum independently"
        );
    }

    /// Addition of cells is order-free: every ordering of the same contributions gives the same
    /// cell. (`f32` sums fail this, which is why the planner does not use them.)
    #[test]
    fn accumulation_is_order_free() {
        let parts = [exact(5), pending(8), exact(-3), pending(2), exact(40)];
        let sum = |order: &[usize]| {
            order
                .iter()
                .fold(Cell::<i64>::zero(), |a, &i| a.add(parts[i]))
        };
        let want = sum(&[0, 1, 2, 3, 4]);
        let mut p = [0usize, 1, 2, 3, 4];
        // All 120 permutations.
        fn permute(a: &mut [usize], k: usize, f: &mut impl FnMut(&[usize])) {
            if k == a.len() {
                f(a);
                return;
            }
            for i in k..a.len() {
                a.swap(k, i);
                permute(a, k + 1, f);
                a.swap(k, i);
            }
        }
        let mut n = 0;
        permute(&mut p, 0, &mut |o| {
            assert_eq!(sum(o), want);
            n += 1;
        });
        assert_eq!(n, 120);
        // The algebra's own fold agrees on the multiplicative side, on the dial this module uses.
        let cells: [Cell<i64>; 3] = [Cell::of(2, 1), Cell::of(3, 0), Cell::of(1, 4)];
        assert_eq!(
            fold(FACE, &cells),
            fold(FACE, &[cells[2], cells[0], cells[1]])
        );
    }

    #[test]
    fn a_bound_covers_every_quantised_score_under_it() {
        for s in [0.0_f32, 1e-6, 0.37, 1.0, 2.5, 7.123_456, 33.3] {
            assert!(bound_q(s) >= quantize(s), "{s}");
            assert_eq!(bound_q(s) % 2, 0, "{s}");
        }
        assert_eq!(quantize(f32::NAN), 0);
        assert!(bound_q(f32::INFINITY) > quantize(1e6));
    }
}
