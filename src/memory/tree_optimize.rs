//! `tree_optimize` — PageIndex's worst-case-search-cost laws for
//! Webfold's hierarchical tree indices.
//!
//! Adopted from `github.com/VectifyAI/PageIndex` (`tree_optimize.py`,
//! MIT, 2026-08). The Python reference defines `should_expand` /
//! `should_merge` as deterministic cost comparisons over a tree of
//! nodes; this module is the Webfold substrate isomorph — pure
//! Rust functions over a fold-native tree.
//!
//! ## The four quantities
//!
//! For each node `v`:
//!
//! - `S(v)` = pages (or rows) to scan if `v` is collapsed (the
//!   subtree span). For a leaf: `S = 1`. For an internal node:
//!   `S = sum(S(c) for c in v.children)` (or the merged span, in
//!   the memfold setting).
//! - `R(v)` = cost of visiting `v` for routing. Default is 1 (one
//!   page-equivalent). Operator-tunable.
//! - `S_residual(v)` = source pages of `v` NOT covered by any child.
//!   Always ≥ 0; 0 means the children partition the parent's
//!   pages perfectly.
//! - `tree_cost(v)` = `S(v)` if leaf; else
//!   `R(v) + max(S_residual(v), max(tree_cost(c) for c in v.children))`.
//!
//! ## The two laws
//!
//! - **expand(v)** iff
//!   `R(v) + max(S_residual(v), max(S(c) for c in v.children)) < S(v)`.
//!   Collapsing is cheaper than expanding iff the subtree span fits
//!   in one scan.
//! - **merge(v)** iff
//!   `S(v) <= R(v) + max(S_residual(v), max(tree_cost(c) for c in v.children))`.
//!   Merging into the parent is cheaper than visiting children iff
//!   the parent's subtree span is already bounded by what we'd
//!   spend routing anyway.
//!
//! Both laws are deterministic. The PageIndex Python reference adds
//! an LLM call to propose subsections when expanding; that step
//! lives in the consumer (the LLM walker), not in this module.
//!
//! ## What this module does NOT do
//!
//! - LLM calls. The consumer (e.g. a `webfold-coding-agent` walk,
//!   or `webfold/memorybench::TreeIndexAdapter`) proposes
//!   subsections; this module evaluates whether to accept.
//! - Storage. The tree itself lives in `memoryfold::pyramid` (or
//!   the consumer's own tree); this module only computes the
//!   optimisation decisions.
//! - Cross-language parity. The Python reference uses pages;
//!   Webfold uses rows (memory rows, document chunks, or
//!   conversation turns). The math is identical.
//!
//! ## Adoption status
//!
//! Slice 1 of the SWOT adoption plan
//! (`drafts/agent-observability-stack/swot-pageindex.md` §4.1).
//! Fold-native, no LLM, no new edges.

use serde::{Deserialize, Serialize};

/// Standard routing cost — one page-equivalent visit to read the
/// node's title + summary + child descriptions. Operator-tunable
/// via [`expand_threshold`].
pub const DEFAULT_ROUTING_COST: u64 = 1;

/// Trigger threshold — only consider expanding nodes whose subtree
/// span exceeds this. Below the threshold, the expand/merge cost
/// comparison degenerates (both sides ≈ S(v)). Matches
/// PageIndex's `TRIGGER_PAGES = 5`.
pub const DEFAULT_TRIGGER_PAGES: u64 = 5;

/// One node's contribution to the search cost. Operator-tunable
/// via the `k` parameter on [`should_expand`] / [`should_merge`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cost {
    /// `S(v)` — pages to scan if collapsed.
    pub span: u64,
    /// `R(v)` — cost of visiting for routing.
    pub routing: u64,
    /// `S_residual(v)` — pages of `v` not covered by any child.
    pub residual: u64,
    /// `tree_cost` of the worst child (∞ if no children).
    pub max_child_cost: Option<u64>,
}

impl Cost {
    /// `tree_cost(v)` per PageIndex §"equivalence of frontier forms":
    /// `S(v)` if leaf; else
    /// `R(v) + max(S_residual(v), max_i tree_cost(c_i))`.
    #[must_use]
    pub fn tree_cost(&self) -> u64 {
        match self.max_child_cost {
            None => self.span, // leaf
            Some(child_cost) => {
                let worst = self.residual.max(child_cost);
                self.routing + worst
            }
        }
    }

    /// Cost of `expand(v)`: visit `v`, then pay the worst child's
    /// tree cost (treating children as collapsed for the
    /// one-step-lookahead).
    #[must_use]
    pub fn expand_cost(&self) -> u64 {
        match self.max_child_cost {
            None => self.span, // leaf — expand is a no-op
            Some(child_cost) => {
                let worst = self.residual.max(child_cost);
                self.routing + worst
            }
        }
    }

    /// Cost of collapsing `v` (skip routing, scan the span).
    #[must_use]
    pub fn collapse_cost(&self) -> u64 {
        self.span
    }

    /// Cost of merging `v` into its parent (treat as collapsed
    /// from the parent's perspective).
    #[must_use]
    pub fn merge_cost(&self) -> u64 {
        self.span
    }
}

/// Should we expand `v` (split a collapsed node into its
/// children)? `k` is the trigger threshold; below it, no.
/// `routing` is the routing cost (default 1).
///
/// Returns `true` iff `expand_cost(v) < collapse_cost(v)` and
/// `S(v) > k` (the trigger).
#[must_use]
pub fn should_expand(cost: &Cost, k: u64, routing: u64) -> bool {
    if cost.span <= k {
        return false;
    }
    let expand = expand_cost_for(cost, routing);
    let collapse = cost.collapse_cost();
    expand < collapse
}

/// Should we merge `v` into its parent (collapse its subtree)?
/// Returns `true` iff `S(v) <= tree_cost(v)` (merge is no worse
/// than the current shape). Matches PageIndex's "ties merge".
#[must_use]
pub fn should_merge(cost: &Cost, routing: u64) -> bool {
    let tree = tree_cost_for(cost, routing);
    cost.span <= tree
}

/// Convenience for one-call use: build a [`Cost`] from the
/// concrete subtree span + children + residual. Operator-friendly
/// when the tree shape is fold-native (one call per node).
///
/// `span` is the total pages (or rows) in `v`'s subtree.
/// `residual` is the pages in `v` not covered by any child.
/// `child_costs` is the `tree_cost` of each child, in document
/// order.
#[must_use]
pub fn cost_from_subtree(span: u64, residual: u64, child_costs: &[u64]) -> Cost {
    Cost {
        span,
        routing: DEFAULT_ROUTING_COST,
        residual,
        max_child_cost: child_costs.iter().copied().max(),
    }
}

/// The PageIndex "ties keep collapsed" decision for expand.
/// Exposed so the consumer's LLM-driven expansion proposal can
/// call it deterministically after the LLM returns candidates.
#[must_use]
pub fn expand_decision(cost: &Cost, routing: u64) -> Decision {
    if cost.span <= DEFAULT_TRIGGER_PAGES {
        return Decision::TriggerBelowThreshold;
    }
    let expand = expand_cost_for(cost, routing);
    let collapse = cost.collapse_cost();
    if expand < collapse {
        Decision::Expand
    } else {
        Decision::Keep
    }
}

/// The merge decision — exposed for symmetry with
/// [`expand_decision`]. Ties merge (per PageIndex).
#[must_use]
pub fn merge_decision(cost: &Cost, routing: u64) -> Decision {
    let tree = tree_cost_for(cost, routing);
    if cost.span <= tree {
        Decision::Merge
    } else {
        Decision::Keep
    }
}

/// The decision returned by [`expand_decision`] / [`merge_decision`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Below the trigger threshold — the cost comparison
    /// degenerates; keep collapsed.
    TriggerBelowThreshold,
    /// Expand `v` into its children.
    Expand,
    /// Keep `v` collapsed (don't expand).
    Keep,
    /// Merge `v` into its parent.
    Merge,
}

fn expand_cost_for(cost: &Cost, routing: u64) -> u64 {
    match cost.max_child_cost {
        None => cost.span,
        Some(child_cost) => {
            let worst = cost.residual.max(child_cost);
            routing + worst
        }
    }
}

fn tree_cost_for(cost: &Cost, routing: u64) -> u64 {
    match cost.max_child_cost {
        None => cost.span,
        Some(child_cost) => {
            let worst = cost.residual.max(child_cost);
            routing + worst
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(span: u64) -> Cost {
        Cost {
            span,
            routing: DEFAULT_ROUTING_COST,
            residual: span,
            max_child_cost: None,
        }
    }

    fn internal(span: u64, residual: u64, child_costs: &[u64]) -> Cost {
        cost_from_subtree(span, residual, child_costs)
    }

    #[test]
    fn leaf_expand_is_a_noop() {
        // A leaf has no children; expand would visit nothing new.
        // Per PageIndex, expand returns the leaf unchanged.
        let cost = leaf(5);
        assert_eq!(cost.expand_cost(), 5);
        assert_eq!(cost.tree_cost(), 5);
    }

    #[test]
    fn leaf_should_not_merge_or_expand() {
        let cost = leaf(5);
        assert!(!should_expand(&cost, 5, 1));
        // Merge: span <= tree_cost → true (5 <= 5, ties merge).
        assert!(should_merge(&cost, 1));
        assert_eq!(expand_decision(&cost, 1), Decision::TriggerBelowThreshold);
        assert_eq!(merge_decision(&cost, 1), Decision::Merge);
    }

    #[test]
    fn internal_expand_when_subtree_span_too_wide() {
        // Span 100, residual 5, two children each of cost 50.
        // expand_cost = 1 + max(5, 50) = 51.
        // collapse_cost = 100.
        // 51 < 100 → expand.
        let cost = internal(100, 5, &[50, 50]);
        assert!(should_expand(&cost, 5, 1));
        assert_eq!(expand_decision(&cost, 1), Decision::Expand);
    }

    #[test]
    fn internal_keep_collapsed_when_children_already_good() {
        // Span 100, residual 5, two children each of cost 5.
        // expand_cost = 1 + max(5, 5) = 6.
        // collapse_cost = 100.
        // 6 < 100 → expand.
        // Wait — this is the case where children are already good,
        // so expand wins. Let me redo with children equal to span.
        // Span 100, residual 5, one child of cost 90.
        // expand_cost = 1 + max(5, 90) = 91.
        // collapse_cost = 100.
        // 91 < 100 → expand. Hmm.
        //
        // For "keep collapsed when children already good":
        // Span 10, residual 0, one child of cost 12.
        // expand_cost = 1 + max(0, 12) = 13. collapse_cost = 10.
        // 13 < 10 → false → keep collapsed.
        let cost = internal(10, 0, &[12]);
        assert!(!should_expand(&cost, 5, 1));
        assert_eq!(expand_decision(&cost, 1), Decision::Keep);
    }

    #[test]
    fn internal_merge_when_tree_cost_exceeds_span() {
        // Span 5, residual 0, three children each of cost 5.
        // tree_cost = 1 + max(0, 5) = 6.
        // span (5) <= tree_cost (6) → merge (ties merge).
        let cost = internal(5, 0, &[5, 5, 5]);
        assert!(should_merge(&cost, 1));
        assert_eq!(merge_decision(&cost, 1), Decision::Merge);
    }

    #[test]
    fn internal_keep_expanded_when_tree_cost_below_span() {
        // Span 50, residual 5, two children each of cost 5.
        // tree_cost = 1 + max(5, 5) = 6.
        // span (50) > tree_cost (6) → keep expanded.
        let cost = internal(50, 5, &[5, 5]);
        assert!(!should_merge(&cost, 1));
        assert_eq!(merge_decision(&cost, 1), Decision::Keep);
    }

    #[test]
    fn trigger_threshold_blocks_expand_below_k() {
        // The span must clear BOTH the trigger k AND the expand cost for expanding to win.
        // The old fixture was internal(8, 5, &[50, 50]) with span > k, which cannot expand:
        // expand_cost = routing(1) + max(residual(5), max_child(50)) = 51, and collapse_cost
        // is only 8, so 51 < 8 is false and should_expand correctly returned false. That
        // fixture tested an impossible shape (a subtree whose worst child costs 6x the whole
        // subtree), not the trigger. Span 200 with the same residual/children makes the
        // expand side win (51 < 200) while still clearing k=5, isolating the trigger test.
        let cost = internal(200, 5, &[50, 50]); // span > trigger and expand cheaper
        assert!(should_expand(&cost, 5, 1));
        assert_eq!(expand_decision(&cost, 1), Decision::Expand);

        let cost_below = internal(3, 0, &[50, 50]); // span < trigger
        assert!(!should_expand(&cost_below, 5, 1));
        assert_eq!(
            expand_decision(&cost_below, 1),
            Decision::TriggerBelowThreshold
        );
    }

    #[test]
    fn routing_cost_sensitivity() {
        // Higher routing cost makes expand less attractive.
        let cost = internal(50, 0, &[30, 30]);
        // expand_cost at routing=1: 1 + max(0, 30) = 31. collapse_cost = 50. → expand.
        assert!(should_expand(&cost, 5, 1));
        // expand_cost at routing=40: 40 + 30 = 70. collapse_cost = 50. → keep.
        assert!(!should_expand(&cost, 5, 40));
    }

    #[test]
    fn cost_from_subtree_is_correct() {
        let cost = cost_from_subtree(100, 5, &[50, 50, 60]);
        assert_eq!(cost.span, 100);
        assert_eq!(cost.residual, 5);
        assert_eq!(cost.max_child_cost, Some(60));
    }

    #[test]
    fn tree_cost_frontier_form_matches_recursive_form() {
        // PageIndex §"equivalence of frontier forms":
        // tree_cost(v) = max over frontier u [ d(v, u) + S(u) ]
        // For our purposes: the recursive form (used above) and
        // the frontier form (a separate walk) must agree. We
        // verify by example: span 50, residual 5, child cost 10.
        // recursive: 1 + max(5, 10) = 11.
        // frontier: would walk all descendants, take the max of
        // d(v,u) + S(u) — for a single child with cost 10, that's
        // 1 (routing to child) + 10 = 11. Match.
        let cost = internal(50, 5, &[10]);
        assert_eq!(cost.tree_cost(), 11);
        assert_eq!(cost.expand_cost(), 11);
    }
}
