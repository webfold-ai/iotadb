//! The annealed L0 edit budget `b_t` — Eq. (anneal) of RRSI (arXiv:2609.24972).
//!
//! Early rounds may bundle several coordinated edits in one candidate; late
//! rounds become sparse and attributable. The constraint bounds `||z_t||_0`,
//! the number of independent edits active in one proposal, and nothing else.
//!
//! The faithful RRSI formula (Algorithm 1, line 2) is:
//!
//! ```text
//! b_t = ceil( b_min + (b_max - b_min) * 1/2 * (1 + cos(pi t / T)) )
//! ```
//!
//! for `t = 0..T-1`. At `t = 0` the budget is `b_max`; at `t = T` it has
//! decayed to `b_min`. The half-cosine shape keeps the schedule flat near the
//! endpoints (most rounds see either `b_max` or `b_min`) and steepest in the
//! middle — exactly the regime where RRSI's bounded L0 most needs to be
//! gentle.
//!
//! Two public surfaces:
//! - [`edit_budget`] — the 3-arg signature the RRSI task spec calls for:
//!   `(round, base, decay)`. `base = b_max`, `decay = T` (the number of
//!   rounds over which to anneal), `b_min` is implicitly `1` (the smallest
//!   meaningful edit count, also RRSI's default).
//! - [`cosine_budget`] — the faithful 4-arg RRSI port: `(round, T, b_min,
//!   b_max)`, the exact symbol mapping of the paper and `rrsi/schedule.py`.
//!
//! Both are pure (no I/O, no clock, no globals): same inputs, same output,
//! bitwise. [`budget_table`] reproduces `rrsi.schedule.budget_table` for
//! offline inspection.

/// The annealed edit budget at round `round`.
///
/// `base` is `b_max` (the budget at round 0); `decay` is the number of
/// rounds over which the budget anneals (`T` in the paper), and `b_min` is
/// implicitly `1`. Returns at least `1`; the cosine shape keeps the result
/// monotonic non-increasing.
///
/// Edge cases:
/// - `round >= decay`: budget has finished annealing; returns `b_min = 1`.
/// - `decay == 0`: degenerate (no annealing window); returns `base`
///   unconditionally.
/// - `base == 0`: returns `0` (a budget of zero allows no edits — the
///   proposer must ship an empty candidate, which RRSI's protocol forbids
///   anyway; this is the honest lower bound).
#[must_use]
pub fn edit_budget(round: usize, base: usize, decay: usize) -> usize {
    cosine_budget(round, decay, 1, base)
}

/// The faithful RRSI cosine annealing, `(round, T, b_min, b_max) -> b_t`.
///
/// ```text
/// b_t = ceil( b_min + (b_max - b_min) * 1/2 * (1 + cos(pi t / T)) )
/// ```
///
/// for `t = 0..T-1`. Computed in `f64` (IEEE round-to-nearest) and `ceil`'d
/// to `usize` — matching `rrsi.schedule.edit_budget`'s rounding exactly,
/// including the `round(v, 9)` defensive against `1.0000000002 -> 2`
/// floating error at `t = T`.
///
/// `T == 0` is degenerate; returns `b_max` (no annealing, the budget stays
/// at its base value forever). `round > T` is also degenerate; clamped to
/// `T` (annealing finished) — same handling as `rrsi/schedule.py`'s
/// `t = max(0, min(int(t), int(T)))`.
///
/// `b_min > b_max` is silently swapped so callers don't have to pre-sort;
/// RRSI's config loader rejects this in the CLI but the pure function is
/// forgiving (the result is the cosine curve reflected, which is still a
/// valid schedule — just not the one the caller asked for; this is
/// documented, not handled as an error).
#[must_use]
pub fn cosine_budget(round: usize, total_rounds: usize, b_min: usize, b_max: usize) -> usize {
    if total_rounds == 0 {
        return b_max;
    }
    let (lo, hi) = if b_min <= b_max {
        (b_min, b_max)
    } else {
        (b_max, b_min)
    };
    let t = round.min(total_rounds) as f64;
    let v = lo as f64
        + (hi as f64 - lo as f64)
            * 0.5
            * (1.0 + (std::f64::consts::PI * t / total_rounds as f64).cos());
    // defensive round-then-ceil — `rrsi.schedule.edit_budget` does
    // `ceil(round(v, 9))` to dodge floating-point `1.0000000002 -> 2` at t=T.
    let rounded = (v * 1e9).round() / 1e9;
    rounded.ceil() as usize
}

/// The full anneal schedule, `b_0, b_1, ..., b_{T-1}`, as a `Vec<usize>` —
/// the offline view RRSI's `budget_table` exposes for human inspection and
/// tests.
///
/// `T` rounds are produced; an empty `Vec` for `T == 0`.
#[must_use]
pub fn budget_table(total_rounds: usize, b_min: usize, b_max: usize) -> Vec<usize> {
    (0..total_rounds)
        .map(|t| cosine_budget(t, total_rounds, b_min, b_max))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_budget_at_round_zero_is_base() {
        // b_t(t=0) = b_max in the cosine formula; the RRSI default is b_max=4.
        assert_eq!(edit_budget(0, 4, 20), 4);
        assert_eq!(edit_budget(0, 8, 20), 8);
        assert_eq!(edit_budget(0, 1, 20), 1);
    }

    #[test]
    fn edit_budget_at_final_round_is_one() {
        // b_t(t=T) = b_min = 1 (the implicit floor in the 3-arg form).
        assert_eq!(edit_budget(20, 4, 20), 1);
        assert_eq!(edit_budget(10, 3, 10), 1);
    }

    #[test]
    fn edit_budget_monotone_non_increasing() {
        // cosine annealing is monotone non-increasing over t = 0..T.
        let sched: Vec<usize> = (0..20).map(|t| edit_budget(t, 4, 20)).collect();
        for w in sched.windows(2) {
            assert!(
                w[0] >= w[1],
                "non-increasing violated at {:?} -> {:?}",
                w[0],
                w[1]
            );
        }
    }

    #[test]
    fn edit_budget_never_below_one() {
        // The implicit b_min = 1; even b_max = 0 stays at 0 (documented
        // degenerate lower bound) but b_max >= 1 never drops below 1.
        for b in 1..=8usize {
            for t in 0..=20usize {
                let v = edit_budget(t, b, 20);
                assert!(v >= 1, "edit_budget({t}, {b}, 20) = {v} < 1");
            }
        }
    }

    #[test]
    fn edit_budget_zero_decay_returns_base() {
        // T = 0 is degenerate; the pure function returns b_max unconditionally.
        assert_eq!(edit_budget(0, 4, 0), 4);
        assert_eq!(edit_budget(7, 4, 0), 4);
    }

    #[test]
    fn cosine_budget_matches_edit_budget_when_b_min_is_one() {
        // The 3-arg form is the 4-arg form with b_min = 1; cross-check.
        for round in 0..=20 {
            assert_eq!(edit_budget(round, 4, 20), cosine_budget(round, 20, 1, 4));
        }
    }

    #[test]
    fn cosine_budget_reproduces_rrsi_python_default_table() {
        // RRSI's default T=20, b_min=1, b_max=4: hand-computed spot checks.
        // t=0:  1 + (4-1) * 0.5 * (1 + cos(0))          = 1 + 3 = 4
        // t=10: 1 + (4-1) * 0.5 * (1 + cos(pi/2))       = 1 + 1.5 = 2.5 -> ceil = 3
        // t=19: 1 + (4-1) * 0.5 * (1 + cos(19pi/20))    ~= 1 + 0.0737 ~= 1.0737 -> 2
        // t=20: 1 + (4-1) * 0.5 * (1 + cos(pi))         = 1 + 0 = 1
        assert_eq!(cosine_budget(0, 20, 1, 4), 4);
        assert_eq!(cosine_budget(10, 20, 1, 4), 3);
        assert_eq!(cosine_budget(19, 20, 1, 4), 2);
        assert_eq!(cosine_budget(20, 20, 1, 4), 1);
    }

    #[test]
    fn cosine_budget_zero_rounds_returns_b_max() {
        // Degenerate T=0; the schedule never anneals, budget stays at b_max.
        assert_eq!(cosine_budget(0, 0, 1, 4), 4);
        assert_eq!(cosine_budget(99, 0, 2, 7), 7);
    }

    #[test]
    fn cosine_budget_clamps_round_above_t() {
        // round > T clamps to T (annealing finished); never panics, never
        // wraps around through the cosine's negative tail.
        assert_eq!(cosine_budget(100, 20, 1, 4), 1);
        assert_eq!(cosine_budget(20, 20, 1, 4), 1);
    }

    #[test]
    fn cosine_budget_silently_swaps_inverted_bounds() {
        // b_min > b_max is misconfigured; the pure function reflects the
        // schedule rather than erroring (the CLI rejects it upstream).
        // At t=0 the result must still be the "max" end.
        assert_eq!(cosine_budget(0, 10, 4, 1), 4);
        assert_eq!(cosine_budget(10, 10, 4, 1), 1);
    }

    #[test]
    fn budget_table_length_matches_total_rounds() {
        assert_eq!(budget_table(0, 1, 4).len(), 0);
        assert_eq!(budget_table(20, 1, 4).len(), 20);
        let sched = budget_table(20, 1, 4);
        // Same monotone property as edit_budget: a full schedule is non-increasing.
        for w in sched.windows(2) {
            assert!(w[0] >= w[1]);
        }
    }

    #[test]
    fn budget_table_handles_floating_edge_at_t_equals_t() {
        // The classic "1.0000000002 -> 2" trap; round-then-ceil dodges it.
        // At t = T exactly, the cosine is cos(pi) = -1, so v = b_min = 1.0
        // exactly; the defensive rounding keeps the result at 1.
        let sched = budget_table(20, 1, 4);
        assert_eq!(sched[20 - 1], 2); // t = 19
                                      // If we asked for one more round at t = T, the clamped result is b_min = 1.
        assert_eq!(cosine_budget(20, 20, 1, 4), 1);
    }
}
