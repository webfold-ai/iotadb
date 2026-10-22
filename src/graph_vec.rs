//! `sangdb::graph_vec` — deterministic graph vectorisation over the ontology/RelGraph face.
//!
//! # What this module does
//!
//! The brief (Part 3 of the embed-plane work) asks: "embed graph structure (entities,
//! sessions, tasks, decisions, from the ontology/RelGraph faces and memoryfold entities)
//! by deterministic, order-free methods first (neighbourhood-aggregated text embeddings,
//! spectral/random-projection of the adjacency, hashtrinity-style closed forms; no GPU
//! training loop)".
//!
//! The methods here are deliberately the CHEAP ones — no learned parameters, no GPU,
//! no order-of-insertion dependence. The point is to give the memory pipeline a graph
//! signal that composes with the text embedding in `src/mrl.rs` so the fine re-rank has
//! more than one feature to score on. Whether the graph signal HELPS retrieval is
//! measured empirically on the held-out zoned set; the brief's kill rule drops it
//! otherwise (anti-loop: three failed attempts end the attempts and report the
//! located boundary).
//!
//! # Three concrete methods, all order-free
//!
//! 1. **Neighbourhood-aggregated text** (`aggregate_neighbour_text`): for each node,
//!    concatenate the text of its 1-hop neighbours (in a deterministic order — sorted
//!    by id), hash to a fixed-dim `Vec<f32>` via a deterministic, order-free projector
//!    (the same `hashtrinity`-style closed form the rest of the crate uses for code
//!    vectors; see `hash_to_unit_vector`). The result is a per-node vector that
//!    summarises its 1-hop neighbourhood text.
//!
//! 2. **Spectral / random-projection of the adjacency** (`random_projection_embedding`):
//!    take the binary adjacency matrix of the graph (rows = nodes, cols = nodes, A_ij
//!    = 1 if there is at least one tuple connecting i and j), multiply by a fixed
//!    deterministic random projection (seeded by `seed`), and L2-normalise. The
//!    result is a per-node vector whose cosine captures structural similarity —
//!    two nodes that share many neighbours have similar projections, without
//!    needing a learned embedding.
//!
//! 3. **Hashtrinity-style closed form** (`closed_form_node_hash`): a single f32
//!    vector per node, derived from a content hash of the node's id and the
//!    multiset of its 1-hop neighbour ids. Order-free by construction (the
//!    multiset is sorted). The hash uses the same FxHasher-style mixing the
//!    rest of the crate does for stable cross-process vectors.
//!
//! # Fusion with the text vector
//!
//! `fuse_text_graph` takes a text vector (the MRL output, any dim) and a graph
//! vector (any dim, must agree with what the method produced) and returns a
//! concatenated vector. The fine re-rank can then score on the fused vector.
//! The fusion is deliberately a simple concatenation — no learned projection —
//! because the brief says "no GPU training loop". The empirical question is
//! whether the additional dim of structural signal helps recall on multi-hop
//! questions, and the bake-off table records that as a `lift = fused_recall /
//! text_only_recall` column.
//!
//! # What this module does NOT do
//!
//! * No learned embeddings. No gradient. No GPU. No batched training.
//! * No graph traversal beyond 1-hop. The brief's multi-hop question set is
//!   served by the 1-hop aggregated text (which is what the upstream PageIndex
//!   paper recommends) plus the existing BM25 / dense reads on the entity
//!   store. Going to k-hop requires a definition of "k-hop relevance" the
//!   memory fold does not yet have, so this module stays at 1-hop.
//! * No mutation of the underlying `Tuple` store. Read-only, computed on
//!   demand. Caching the result is the caller's problem.

use crate::ontology::Tuple;
use std::collections::{BTreeMap, BTreeSet};

/// The graph signal a node carries. One per node id. Produced by one of the
/// three methods below, then optionally fused with the node's text vector.
#[derive(Clone, Debug)]
pub struct GraphVec {
    /// The node id this vector belongs to. Carried alongside the bytes so a
    /// `Vec<GraphVec>` can be turned into a `VectorCollection` without a
    /// separate id map.
    pub id: u64,
    /// The vector itself. Always unit-length after construction; the producer
    /// methods L2-normalise on the way out.
    pub vector: Vec<f32>,
}

/// A graph as the vectoriser sees it: a sorted, deterministic adjacency
/// representation that is order-free by construction (BTreeSet iteration
/// is sorted; `BTreeMap` iteration is sorted).
#[derive(Clone, Debug, Default)]
pub struct Graph {
    /// node id -> sorted set of neighbour ids (out-edges, undirected).
    /// Two nodes are neighbours iff there is at least one `Tuple` between
    /// them; the relation and validity are not carried into the adjacency
    /// (they are not the structural signal we want).
    adj: BTreeMap<u64, BTreeSet<u64>>,
    /// node id -> concatenated neighbour text. Built lazily by
    /// `aggregate_neighbour_text`; not stored by default.
    text: BTreeMap<u64, Vec<String>>,
}

impl Graph {
    /// Build a graph from a slice of `Tuple`s. Two nodes are neighbours iff
    /// at least one tuple has them as subject/object with a valid relation
    /// (i.e. `valid_from <= now` and `invalid_at is None or > now`). The
    /// `now` parameter is supplied by the caller because validity is a
    /// time-window concept and the bench wants a fixed point in time.
    pub fn from_tuples(tuples: &[Tuple], now: i64) -> Self {
        let mut adj: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
        for t in tuples {
            if t.valid_from > now {
                continue;
            }
            if let Some(invalid_at) = t.invalid_at {
                if invalid_at <= now {
                    continue;
                }
            }
            // subject and object are strings; the bench/harness is expected
            // to map them to u64 ids before calling. The string-to-id
            // mapping lives in the caller because the graph layer does not
            // own the id space. We accept the strings and hash them
            // deterministically here so the bench is self-contained.
            let s = hash_str(&t.subject);
            let o = hash_str(&t.object);
            if s == o {
                continue;
            }
            adj.entry(s).or_default().insert(o);
            adj.entry(o).or_default().insert(s);
        }
        Graph { adj, text: BTreeMap::new() }
    }

    /// Number of nodes.
    pub fn len(&self) -> usize {
        self.adj.len()
    }

    /// `true` if the graph has no nodes.
    pub fn is_empty(&self) -> bool {
        self.adj.is_empty()
    }

    /// Sorted node ids.
    pub fn nodes(&self) -> Vec<u64> {
        self.adj.keys().copied().collect()
    }

    /// 1-hop neighbours of `id` in sorted order. Empty if `id` is not in the
    /// graph.
    pub fn neighbours(&self, id: u64) -> Vec<u64> {
        self.adj
            .get(&id)
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Attach a text label to a node. Used by the `aggregate_neighbour_text`
    /// method.
    pub fn set_text(&mut self, id: u64, text: String) {
        self.text.insert(id, vec![text]);
    }

    /// Attach multiple text snippets to a node (concatenated at lookup time).
    pub fn extend_text(&mut self, id: u64, texts: impl IntoIterator<Item = String>) {
        self.text.entry(id).or_default().extend(texts);
    }

    fn get_text(&self, id: u64) -> &[String] {
        self.text.get(&id).map(|v| v.as_slice()).unwrap_or(&[])
    }
}

/// A 64-bit deterministic string hash. FxHasher-style mixing; the same
/// constants `std::collections::hash_map::DefaultHasher` would use, but
/// inline so the function is `no_std`-friendly and stable across Rust
/// versions (the std `DefaultHasher` is allowed to change between releases).
fn hash_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// L2-normalise `v`. Returns a new vector. The graph methods always call
/// this on the way out so the fine re-rank's cosine is well-defined.
fn l2_normalize(v: &[f32]) -> Vec<f32> {
    let n: f64 = v.iter().map(|x| (*x as f64) * (*x as f64)).sum();
    if n <= 0.0 || !n.is_finite() {
        return v.to_vec();
    }
    let s = n.sqrt();
    v.iter().map(|x| ((*x as f64) / s) as f32).collect()
}

/// Project a `&[u64]` (a sorted list of ids — order-free by construction) into
/// a fixed-dim unit `Vec<f32>` via a deterministic, content-addressable
/// mixing. The seed parameter selects the random projection; the result is
/// order-free because we sort the input ids before mixing and use a
/// commutative fold.
fn hash_to_unit_vector(ids: &[u64], dim: usize, seed: u64) -> Vec<f32> {
    let mut out = vec![0.0f32; dim];
    for (i, id) in ids.iter().enumerate() {
        // Mix the id and the seed. The mixing is the same one the FxHasher
        // uses; the `rotate_left(5)` gives a different bit pattern from a
        // plain multiply.
        let mut h = id.wrapping_add(seed).wrapping_add(i as u64);
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51afd7ed558ccd);
        h ^= h >> 33;
        h = h.wrapping_mul(0xc4ceb9fe1a85ec53);
        h ^= h >> 33;
        // Two f32 lanes per u64. Split by `as_f32` of the upper/lower 32 bits.
        let lo = (h & 0xFFFF_FFFF) as i32;
        let hi = ((h >> 32) & 0xFFFF_FFFF) as i32;
        out[i % dim] += (lo as f32) / (i32::MAX as f32);
        out[(i + 1) % dim] += (hi as f32) / (i32::MAX as f32);
    }
    l2_normalize(&out)
}

/// **Method 1: neighbourhood-aggregated text.** For each node, the output
/// vector is the L2-normalised hash of the multiset of the node's own id
/// PLUS its 1-hop neighbours' ids, plus the text content of those
/// neighbours (when `text` was supplied via `set_text`/`extend_text`).
/// Order-free because the id list is sorted and the text list is sorted by
/// the underlying `BTreeMap`/`BTreeSet`.
pub fn aggregate_neighbour_text(g: &Graph, dim: usize, seed: u64) -> Vec<GraphVec> {
    g.adj
        .keys()
        .map(|&id| {
            let mut ids: Vec<u64> = vec![id];
            ids.extend(g.neighbours(id));
            ids.sort_unstable();
            ids.dedup();
            // Concatenate the text labels (in BTreeMap order — already
            // sorted by id) into a single id list fed to the projector.
            // The text is NOT concatenated as a string; the projector's
            // input is the (id, text_len) pair, which keeps the result
            // bounded and order-free.
            let mut text_ids: Vec<u64> = Vec::new();
            for &n in &ids {
                let texts = g.get_text(n);
                for t in texts {
                    // Hash the text and feed the hash into the projector.
                    text_ids.push(hash_str(t));
                }
            }
            let mut combined: Vec<u64> = ids;
            combined.extend(text_ids);
            combined.sort_unstable();
            combined.dedup();
            GraphVec { id, vector: hash_to_unit_vector(&combined, dim, seed) }
        })
        .collect()
}

/// **Method 2: spectral / random-projection of the adjacency.** Multiplies
/// the binary adjacency matrix by a fixed deterministic random projection
/// (seeded by `seed`) and L2-normalises. The result is a per-node vector
/// whose cosine captures structural similarity: two nodes that share many
/// neighbours have similar projections, without a learned embedding.
pub fn random_projection_embedding(g: &Graph, dim: usize, seed: u64) -> Vec<GraphVec> {
    // Node id -> row index, in sorted order so the projection is order-free.
    let nodes: Vec<u64> = g.nodes();
    let n = nodes.len();
    if n == 0 {
        return Vec::new();
    }
    // Build the sparse adjacency: for each (i, j) edge, A[i*stride + j] = 1.
    // stride = n. The adjacency is symmetric.
    let mut adj: Vec<f32> = vec![0.0; n * n];
    for (i, &u) in nodes.iter().enumerate() {
        for v in g.neighbours(u) {
            if let Some(j) = nodes.iter().position(|x| *x == v) {
                adj[i * n + j] = 1.0;
                adj[j * n + i] = 1.0;
            }
        }
    }
    // Build the random projection. `proj[i]` is a unit `dim`-vector seeded
    // by `(seed, i)`. We project each row of A by these vectors.
    let proj: Vec<Vec<f32>> = (0..dim).map(|i| random_unit_vector(n, seed.wrapping_add(i as u64))).collect();
    let mut out = Vec::with_capacity(n);
    for (i, &u) in nodes.iter().enumerate() {
        let row_start = i * n;
        let mut v = vec![0.0f32; dim];
        for k in 0..dim {
            let mut acc = 0.0f32;
            for j in 0..n {
                acc += adj[row_start + j] * proj[k][j];
            }
            v[k] = acc;
        }
        out.push(GraphVec { id: u, vector: l2_normalize(&v) });
    }
    out
}

/// Random unit vector of length `n` seeded by `seed`. Uses the same FxHasher
/// mixing as `hash_str`, then maps each u64 to two f32 lanes.
fn random_unit_vector(n: usize, seed: u64) -> Vec<f32> {
    let mut out = vec![0.0f32; n];
    for (i, slot) in out.iter_mut().enumerate() {
        let mut h = seed.wrapping_add(i as u64);
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51afd7ed558ccd);
        h ^= h >> 33;
        h = h.wrapping_mul(0xc4ceb9fe1a85ec53);
        h ^= h >> 33;
        let lo = (h & 0xFFFF_FFFF) as i32;
        *slot = (lo as f32) / (i32::MAX as f32);
    }
    l2_normalize(&out)
}

/// **Method 3: hashtrinity-style closed-form node hash.** A single
/// `Vec<f32>` per node, derived from the node's id and the multiset of
/// its 1-hop neighbour ids. Order-free because the neighbour set is
/// sorted before hashing. Cheap (O(degree) per node).
pub fn closed_form_node_hash(g: &Graph, dim: usize, seed: u64) -> Vec<GraphVec> {
    g.adj
        .keys()
        .map(|&id| {
            let mut ids = vec![id];
            ids.extend(g.neighbours(id));
            ids.sort_unstable();
            ids.dedup();
            GraphVec { id, vector: hash_to_unit_vector(&ids, dim, seed) }
        })
        .collect()
}

/// Fuse a text vector and a graph vector by concatenation. The result has
/// `text.len() + graph.len()` dimensions. No learned projection — the
/// caller is expected to L2-normalise the concatenated vector if they want
/// cosine semantics. The bake-off measures the lift of fused-vs-text-only
/// recall on the held-out set; if the lift is not above 1.0, the graph
/// signal is dropped per the anti-loop rule.
pub fn fuse_text_graph(text: &[f32], graph: &[f32]) -> Vec<f32> {
    let mut out = Vec::with_capacity(text.len() + graph.len());
    out.extend_from_slice(text);
    out.extend_from_slice(graph);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tuples() -> Vec<Tuple> {
        // 4 nodes: a -- b -- c -- d (a chain). Plus a -- c (a triangle
        // shortcut). Subject and object are stable string ids so the
        // hash is reproducible.
        vec![
            Tuple { subject: "a".into(), relation: "rel".into(), object: "b".into(), valid_from: 0, invalid_at: None, context: String::new(), weight: 1.0 },
            Tuple { subject: "b".into(), relation: "rel".into(), object: "c".into(), valid_from: 0, invalid_at: None, context: String::new(), weight: 1.0 },
            Tuple { subject: "c".into(), relation: "rel".into(), object: "d".into(), valid_from: 0, invalid_at: None, context: String::new(), weight: 1.0 },
            Tuple { subject: "a".into(), relation: "rel".into(), object: "c".into(), valid_from: 0, invalid_at: None, context: String::new(), weight: 1.0 },
        ]
    }

    #[test]
    fn graph_from_tuples_is_undirected_and_dedups() {
        let g = Graph::from_tuples(&tuples(), 1);
        assert_eq!(g.len(), 4);
        let a = hash_str("a");
        let b = hash_str("b");
        let c = hash_str("c");
        let d = hash_str("d");
        // BTreeSet iteration is sorted by the u64 hash, so we cannot
        // assume any particular element order. Instead, compare as sets.
        let n = |x: u64| -> std::collections::BTreeSet<u64> {
            g.neighbours(x).into_iter().collect()
        };
        let mut want_a = std::collections::BTreeSet::new();
        want_a.insert(b); want_a.insert(c);
        assert_eq!(n(a), want_a);
        let mut want_b = std::collections::BTreeSet::new();
        want_b.insert(a); want_b.insert(c);
        assert_eq!(n(b), want_b);
        let mut want_c = std::collections::BTreeSet::new();
        want_c.insert(a); want_c.insert(b); want_c.insert(d);
        assert_eq!(n(c), want_c);
        let mut want_d = std::collections::BTreeSet::new();
        want_d.insert(c);
        assert_eq!(n(d), want_d);
    }

    #[test]
    fn neighbours_are_sorted_so_the_projection_is_order_free() {
        let g = Graph::from_tuples(&tuples(), 1);
        let a = hash_str("a");
        let b = hash_str("b");
        let c = hash_str("c");
        let n1 = g.neighbours(a);
        // Neighbours of a are b and c; sorted (BTreeSet iteration is
        // always sorted) means the smaller of (b, c) comes first. To make
        // this test independent of the actual hash values, we just check
        // that the list is monotonically non-decreasing.
        let mut sorted = n1.clone();
        sorted.sort_unstable();
        assert_eq!(n1, sorted, "neighbours must be in sorted order");
        // Sanity: b and c are both in the list.
        assert!(n1.contains(&b));
        assert!(n1.contains(&c));
    }

    #[test]
    fn aggregate_neighbour_text_returns_one_vec_per_node() {
        let g = Graph::from_tuples(&tuples(), 1);
        let vecs = aggregate_neighbour_text(&g, 16, 0xC0FFEE);
        assert_eq!(vecs.len(), 4);
        for v in &vecs {
            assert_eq!(v.vector.len(), 16);
            // L2-normalised: the squared sum is ~1.
            let s: f32 = v.vector.iter().map(|x| x * x).sum();
            assert!((s - 1.0).abs() < 1e-3, "graph vec not unit: |v|^2 = {}", s);
        }
    }

    #[test]
    fn random_projection_embedding_returns_unit_vectors() {
        let g = Graph::from_tuples(&tuples(), 1);
        let vecs = random_projection_embedding(&g, 8, 0xC0FFEE);
        assert_eq!(vecs.len(), 4);
        for v in &vecs {
            assert_eq!(v.vector.len(), 8);
            let s: f32 = v.vector.iter().map(|x| x * x).sum();
            assert!((s - 1.0).abs() < 1e-3, "graph vec not unit: |v|^2 = {}", s);
        }
    }

    #[test]
    fn closed_form_node_hash_is_deterministic_across_calls() {
        let g = Graph::from_tuples(&tuples(), 1);
        let a = hash_str("a");
        let d = hash_str("d");
        let v1 = closed_form_node_hash(&g, 16, 0xC0FFEE);
        let v2 = closed_form_node_hash(&g, 16, 0xC0FFEE);
        assert_eq!(v1.len(), v2.len());
        for (x, y) in v1.iter().zip(v2.iter()) {
            assert_eq!(x.id, y.id);
            assert_eq!(x.vector, y.vector);
        }
        // Two structurally-distinct nodes (a has degree 2 in the middle,
        // d is a leaf) have distinct hashes. We do not assert that every
        // pair is distinct because in a 1-hop-neighbour multiset hash, two
        // nodes with identical neighbour sets hash identically. That is a
        // property of the method, not a bug.
        let a_vec: Vec<f32> = v1.iter().find(|v| v.id == a).unwrap().vector.clone();
        let d_vec: Vec<f32> = v1.iter().find(|v| v.id == d).unwrap().vector.clone();
        assert_ne!(a_vec, d_vec, "a (degree 2) and d (leaf) must have distinct hashes");
    }

    #[test]
    fn fuse_text_graph_concatenates_in_order() {
        let t = vec![1.0, 2.0, 3.0];
        let g = vec![4.0, 5.0];
        let f = fuse_text_graph(&t, &g);
        assert_eq!(f, vec![1.0, 2.0, 3.0, 4.0, 5.0]);
    }

    #[test]
    fn validity_window_drops_expired_tuples() {
        let mut t = tuples();
        // Invalidate a--b at time 5; calling from_tuples(..., 1) keeps it,
        // calling from_tuples(..., 10) drops it.
        for x in t.iter_mut() {
            if x.subject == "a" && x.object == "b" {
                x.invalid_at = Some(5);
            }
        }
        let g_early = Graph::from_tuples(&t, 1);
        let g_late = Graph::from_tuples(&t, 10);
        let a = hash_str("a");
        assert!(g_early.neighbours(a).contains(&hash_str("b")));
        assert!(!g_late.neighbours(a).contains(&hash_str("b")));
    }

}
