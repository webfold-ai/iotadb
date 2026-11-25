# S1 — the bm25 definition, written before anything is extracted

**Status:** specification, 2026-11-24. No Lean has been compiled and nothing has been extracted; the point of this
file is that the *definition and the statements exist in the repo*, so extraction has something to be checked
against.

Target: `iotadb/bm25/src/lib.rs` — `Params { k1, b }`, `idf`, `tf_norm`, `term`, generic over `f32`/`f64`, with a
fixed operation order. 152 lines, no `async`, no I/O, no trait objects: the whole module is inside the subset aeneas
translates.

## The definition

```lean
/-- The two numbers the Rust `Params` carries. -/
structure BM25Params where
  k1 : Float
  b  : Float
deriving Repr, DecidableEq

/-- One term's statistics, as the Rust takes them. -/
structure TermStat where
  tf    : Float   -- occurrences of the term in this document
  dl    : Float   -- document length
  avgdl : Float   -- average document length in the corpus
  n     : Nat     -- documents in the corpus
  df    : Nat     -- documents containing the term

/-- `ln (1 + (n - df + 0.5) / (df + 0.5))`, the idf the crate computes. -/
def idf (n df : Nat) : Float :=
  Float.log (1 + ((n : Float) - (df : Float) + 0.5) / ((df : Float) + 0.5))

/-- `tf * (k1 + 1) / (tf + k1 * (1 - b + b * dl / avgdl))`, in the crate's operation order. -/
def tfNorm (s : TermStat) (p : BM25Params) : Float :=
  s.tf * (p.k1 + 1) /
    (s.tf + p.k1 * (1 - p.b + p.b * s.dl / s.avgdl))

/-- The contribution of one term. -/
def term (s : TermStat) (p : BM25Params) : Float := idf s.n s.df * tfNorm s p

/-- The score is the fold of the term contributions. -/
def score (p : BM25Params) (ts : List TermStat) : Float :=
  ts.foldl (fun acc s => acc + term s p) 0
```

## The four statements, in the order they will be proved

```lean
/-- 1. A term weight is never negative for a well-formed corpus. -/
theorem idf_nonneg (n df : Nat) (hpos : 0 < df) (hle : df ≤ n) : 0 ≤ idf n df

/-- 2. More occurrences never rank a document lower, at fixed document statistics. -/
theorem term_mono_tf (p : BM25Params) (dl avgdl : Float) (n df : Nat)
    (hk1 : 0 < p.k1) (hb : 0 ≤ p.b) (hb1 : p.b ≤ 1) (hdl : 0 ≤ dl)
    {tf₁ tf₂ : Float} (h : tf₁ ≤ tf₂) :
    term ⟨tf₁, dl, avgdl, n, df⟩ p ≤ term ⟨tf₂, dl, avgdl, n, df⟩ p

/-- 3. The score over a concatenation is the combination of the partial scores:
       the ranking is a monoid fold, which is what licenses merging shard statistics. -/
theorem score_is_fold (p : BM25Params) (xs ys : List TermStat) :
    score p (xs ++ ys) = score p xs + score p ys

/-- 4. The score does not depend on the order of the term list. -/
theorem score_perm (p : BM25Params) {xs ys : List TermStat} (h : xs.Perm ys) :
    score p xs = score p ys
```

`score_is_fold` is the one that matters outside ranking: it is the statement that `score` is an additive fold, and
therefore that a corpus can be indexed in shards and merged by summing partial scores. Without it, "merge the shards"
is a hope.

## The float decision this forces

`bm25` is generic over `f32` and `f64`; aeneas models floating point opaquely, so a refinement cannot say anything
about rounding. Two options, one of which must be chosen and recorded here before the extraction runs:

**Option A — model over `Float`, list the float axioms.** The Lean definition above uses Lean's `Float`; the
refinement asserts the extracted `term` is this `term` *under the same operation order*, and the float behaviour is
declared in `proof/boundary-axioms.txt` (associativity/commutativity of the particular sums, monotonicity of
`Float.log` on the positive range). Cost: the axioms are strong, and the audit's value drops exactly there.

**Option B — refine the `f64` instantiation only, over `Nat`/`Rat` where possible.** `idf` and `tfNorm` are rational
functions of their inputs; the *structure* (non-negativity, monotonicity in `tf`, fold, permutation) is provable over
`Rat` with no float axioms at all, and the refinement then claims only "the f64 code implements these rational
expressions, up to the rounding aeneas does not model". Cost: the refinement is honest but narrower; the theorems
above are proved over `Rat` and transferred.

**Recommendation: B, then A.** B gives four theorems that are unconditionally true and a refinement statement that is
not overstated; A can be added later for the exact-bit claim if a bit-exact consumer ever needs it. The decision is
recorded by editing this section, not in a chat.

## What the extraction and the gate look like

```sh
# pinned toolchain from apeiron's bootstrap (verifies every digest)
proof/bootstrap.sh

# charon: Rust -> LLBC, aeneas: LLBC -> Lean, for this crate only
charon cargo --preset=aeneas --dest target/llbc -- --package iotadb-bm25
aeneas -backend lean target/llbc/iotadb_bm25.llbc -dest target/model

# gates
lake build                      # the four theorems
#print axioms idf_nonneg        # only the declared boundary, no sorryAx
```

No mathlib is required for this step: the definitions use `Float`/`Nat`/`Rat` and `List` only. That matters because
the build box currently has **11 GB free**, and mathlib alone would not fit.

## The anti-vacuity check

A proof over an inconsistent axiom set is worthless, so S1 ships a model instance: one concrete `BM25Params`
(`k1 = 1.2`, `b = 0.75`), one six-term document set, `#eval score` on the Lean side and the same numbers printed by
the Rust `bm25` on the same inputs. Equal values are the evidence that the boundary has a model and the extraction is
alive. A mismatch is the finding, not a rounding excuse.

## Why the file exists before the toolchain

The definitions and the four statements are the part that has to be right; proving them is mechanical once the
toolchain runs. Writing them now also fixes the float decision while it is still cheap to change.
