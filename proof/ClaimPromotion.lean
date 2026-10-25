/-!
# Claim promotion: an agent's conclusion never raises a claim, and "established" needs source, then run, then replication

Core Lean only (no Mathlib). Models `promote` in `src/claims.rs`: four statuses, and evidence that moves a claim at most one
step. The Rust enum `Evidence` carries booleans (`in_context`, `baseline`, `controls`); here they are collapsed into the
cases that matter: an in-context source, a source that is not in context, a run with a baseline and controls, a run
without both, a replication, a contradiction, and an agent's own conclusion.

* `agent_noop`: an agent's conclusion never changes a status.
* `step_le_one`: no single piece of evidence moves a claim more than one place.
* `established_needs_chain`: if a sequence of evidence starting from `suggested` ends at `established`, then an in-context source,
  a controlled run and a replication occur in that order inside it (as a sublist). Contradictions, weak evidence and
  agent conclusions can be interleaved anywhere; they cannot supply any of the three.

What this does NOT prove: that the Rust `promote` equals this one (the Rust tests check every evidence sequence up to length 6
instead), that a claim record's `claim.status` metadata was only written through `promote` (that is a property of the writers),
or anything about whether the evidence is true.
-/

set_option linter.unusedSimpArgs false

namespace ClaimPromotion

inductive Status | suggested | supported | tested | established
  deriving DecidableEq

inductive Ev | agent | srcIn | srcOut | runFull | runPart | repl | contra
  deriving DecidableEq

def Status.rank : Status → Nat
  | .suggested => 0 | .supported => 1 | .tested => 2 | .established => 3

def down : Status → Status
  | .suggested => .suggested | .supported => .suggested | .tested => .supported | .established => .tested

def promote : Status → Ev → Status
  | .suggested, .srcIn => .supported
  | .supported, .runFull => .tested
  | .tested, .repl => .established
  | s, .contra => down s
  | s, _ => s

def run (s : Status) (es : List Ev) : Status := es.foldl promote s

theorem agent_noop (s : Status) : promote s .agent = s := by
  cases s <;> rfl

theorem step_le_one (s : Status) (e : Ev) :
    (promote s e).rank ≤ s.rank + 1 ∧ s.rank ≤ (promote s e).rank + 1 := by
  cases s <;> cases e <;> simp [promote, down, Status.rank]

/-- What it takes to finish at `established` from each status. -/
def Chain : Status → List Ev → Prop
  | .suggested, es => [Ev.srcIn, Ev.runFull, Ev.repl].Sublist es
  | .supported, es => [Ev.runFull, Ev.repl].Sublist es
  | .tested, es => [Ev.repl].Sublist es
  | .established, _ => True

theorem chain_mono_down (s : Status) (es : List Ev) : Chain (down s) es → Chain s es := by
  cases s
  · exact fun h => h
  · exact fun h => (List.Sublist.cons Ev.srcIn (List.Sublist.refl _)).trans h
  · exact fun h => (List.Sublist.cons Ev.runFull (List.Sublist.refl _)).trans h
  · exact fun _ => trivial

theorem chain_step (s : Status) (e : Ev) (es : List Ev) : Chain (promote s e) es → Chain s (e :: es) := by
  cases s <;> cases e <;> simp only [promote, down, Chain]
  all_goals first
    | exact fun h => h.cons _
    | exact fun h => List.Sublist.cons_cons _ h
    | exact fun _ => List.Sublist.cons_cons _ (List.nil_sublist _)
    | exact fun h => ((List.Sublist.cons _ (List.Sublist.refl _)).trans h).cons _
    | exact fun _ => trivial
    | trivial

theorem established_needs_chain (s : Status) (es : List Ev) : run s es = .established → Chain s es := by
  induction es generalizing s with
  | nil =>
    intro h
    simp only [run, List.foldl_nil] at h
    subst h; trivial
  | cons e es ih =>
    intro h
    exact chain_step s e es (ih (promote s e) (by simpa [run] using h))

end ClaimPromotion
