/-
The journal fold, modelled.

This is the **model** of `iotadb-log`'s frame format and of the rule that a recovery scan stops
at the first frame it cannot trust. It is stated over plain lists of bytes and natural numbers,
because that is what the format is — and because `iotadb-log` is itself integer-only (`no
f32/f64`, no `unsafe`, no closures in the pure core), so the real Rust can be extracted into
this shape.

Two things are modelled here, and they are deliberately kept apart:

* **the framing** — a record is a length, a CRC and a payload; a file is a list of records; a
  crash can leave a file with some whole records and a torn tail. The theorems say what a scan
  of such a file returns: a **prefix** of the whole records, and never a partial one.
* **the fold** — the operations the records carry, and the state machine they are applied to.
  The theorem is the journal fold itself: applying a list of operations to a model is the same
  as applying them one at a time, so `apply m (xs ++ ys) = apply (apply m xs) ys`.

The model uses Lean's core only: no Mathlib, no Aeneas, no extraction. The refinement to the
executed Rust — "the real `decode_at` returns what this model says" — is a separate file
(`Iotadb/Refinement.lean`), written against the names Aeneas generates, and it is what binds
these theorems to the code the server actually runs.
-/
namespace Iotadb.Journal

/-- The largest record the format accepts (`iotadb-log`'s `MAX_LEN`). -/
def MAX_LEN : Nat := 16 * 1024 * 1024

/-- The header is a length and a CRC, four bytes each. -/
def HEADER_LEN : Nat := 8

/-- A record: the length its header claims, the CRC it carries, and the payload. -/
structure Frame where
  /-- The length the header claims. -/
  len : Nat
  /-- The CRC the header carries. -/
  crc : Nat
  /-- The payload bytes. -/
  payload : List Nat
  deriving DecidableEq

/-- Is this record well formed? A record is well formed when the length it claims is the
length it has, the length is within the limit, and the CRC matches the payload's.

It is a boolean, not a proposition, because the scan branches on it and the facts have to be
recoverable from the branch. -/
def Frame.wellFormedB (crcOf : List Nat → Nat) (f : Frame) : Bool :=
  decide (f.len ≤ MAX_LEN) && decide (f.len = f.payload.length) && decide (f.crc = crcOf f.payload)

/-- The three facts a well-formed record gives. -/
theorem wellFormedB_facts {crcOf : List Nat → Nat} {f : Frame}
    (h : Frame.wellFormedB crcOf f = true) :
    (f.len ≤ MAX_LEN ∧ f.len = f.payload.length) ∧ f.crc = crcOf f.payload := by
  simp [Frame.wellFormedB] at h
  exact h

/-- The whole records of a file, up to the first one that is not trustworthy. -/
def scanWhole (crcOf : List Nat → Nat) : List Frame → List Frame
  | [] => []
  | f :: fs => if Frame.wellFormedB crcOf f then f :: scanWhole crcOf fs else []

/-- The payloads the scan returns. -/
def scan (crcOf : List Nat → Nat) (fs : List Frame) : List (List Nat) :=
  (scanWhole crcOf fs).map Frame.payload

/-- A file as a crash can leave it: some whole records and, possibly, a torn tail — the bytes
of a record that was cut short. -/
structure TornFile where
  /-- The whole records. -/
  whole : List Frame
  /-- The bytes of the torn tail (empty when the file ends cleanly). -/
  tail : List Nat

/-- The scan of a file a crash left behind. The torn tail contributes nothing: it is not a
record, and a scan never invents one. -/
def scanTorn (crcOf : List Nat → Nat) (f : TornFile) : List (List Nat) :=
  scan crcOf f.whole

/-- **A scan of a well-formed file returns exactly that file's payloads.** -/
theorem scan_wellFormed {crcOf : List Nat → Nat} {fs : List Frame}
    (h : ∀ f ∈ fs, Frame.wellFormedB crcOf f = true) :
    scan crcOf fs = fs.map Frame.payload := by
  induction fs with
  | nil => rfl
  | cons f fs ih =>
      have hwf : Frame.wellFormedB crcOf f = true := h f (by simp)
      have hrest : ∀ g ∈ fs, Frame.wellFormedB crcOf g = true := by
        intro g hg
        exact h g (by simp [hg])
      have hscan : scanWhole crcOf (f :: fs) = f :: scanWhole crcOf fs := by
        simp [scanWhole, hwf]
      have hstep : scan crcOf (f :: fs) = f.payload :: scan crcOf fs := by
        rw [scan, hscan]
        rfl
      rw [hstep, ih hrest]
      rfl

/-- **The scan stops at the first record it cannot trust**, so the records it keeps are a prefix
of the file's records — never a gap and never a reordering. -/
theorem scanWhole_is_prefix {crcOf : List Nat → Nat} (fs : List Frame) :
    ∃ k, scanWhole crcOf fs = fs.take k := by
  induction fs with
  | nil => exact ⟨0, rfl⟩
  | cons f fs ih =>
      by_cases hgood : Frame.wellFormedB crcOf f = true
      · obtain ⟨k, hk⟩ := ih
        refine ⟨k + 1, ?_⟩
        simp [scanWhole, hgood, hk, List.take_succ_cons]
      · refine ⟨0, ?_⟩
        simp [scanWhole, hgood]

/-- **The scan returns a prefix of the file's records.** -/
theorem scan_is_prefix {crcOf : List Nat → Nat} (fs : List Frame) :
    ∃ k, scan crcOf fs = (fs.take k).map Frame.payload := by
  obtain ⟨k, hk⟩ := scanWhole_is_prefix (fs := fs)
  refine ⟨k, ?_⟩
  rw [scan, hk]

/-- **Every record the scan keeps is well formed.** -/
theorem scanWhole_wellFormed {crcOf : List Nat → Nat} (fs : List Frame) :
    ∀ f ∈ scanWhole crcOf fs, Frame.wellFormedB crcOf f = true := by
  induction fs with
  | nil => intro f hf; simp [scanWhole] at hf
  | cons g fs ih =>
      by_cases hgood : Frame.wellFormedB crcOf g = true
      · have hscan : scanWhole crcOf (g :: fs) = g :: scanWhole crcOf fs := by
          simp [scanWhole, hgood]
        intro f hf
        have hmem : f = g ∨ f ∈ scanWhole crcOf fs := by
          rw [hscan] at hf
          exact List.mem_cons.mp hf
        rcases hmem with rfl | hf
        · exact hgood
        · exact ih f hf
      · have hscan : scanWhole crcOf (g :: fs) = [] := by
          simp [scanWhole, hgood]
        intro f hf
        rw [hscan] at hf
        simp at hf

/-- **A torn tail is never returned as a record.** -/
theorem scanTorn_ignores_the_tail {crcOf : List Nat → Nat} (whole : List Frame) (tail : List Nat) :
    scanTorn crcOf ⟨whole, tail⟩ = scan crcOf whole := rfl

/-- **No returned record is partial.** Every payload the scan returns is a whole record: the
length in its header is the length of the payload, and the CRC matched. -/
theorem scan_never_partial {crcOf : List Nat → Nat} (fs : List Frame) :
    ∀ p ∈ scan crcOf fs, ∃ f ∈ scanWhole crcOf fs, p = f.payload ∧ f.len = p.length ∧
      f.crc = crcOf p := by
  intro p hp
  have hmem : p ∈ scan crcOf fs ↔ ∃ f ∈ scanWhole crcOf fs, Frame.payload f = p := by
    simp [scan, List.mem_map]
  obtain ⟨f, hmem2⟩ := hmem.mp hp
  obtain ⟨hfin, hfp⟩ := hmem2
  have hw := wellFormedB_facts (scanWhole_wellFormed fs f hfin)
  have hlen : f.len = p.length := by
    have h := hw.1.2
    rw [hfp] at h
    exact h
  have hcrc : f.crc = crcOf p := by
    have h := hw.2
    rw [hfp] at h
    exact h
  exact ⟨f, hfin, hfp.symm, hlen, hcrc⟩

/-- One operation on the modelled store. -/
inductive Op where
  /-- Set a key. -/
  | set (key value : String)
  /-- Delete a key. -/
  | del (key : String)
  deriving DecidableEq

/-- The state machine: a list of key/value pairs, last write wins. -/
abbrev Model := List (String × String)

/-- Set a key: the newest binding first, the older ones for that key dropped. -/
def Model.set (m : Model) (key value : String) : Model :=
  (key, value) :: m.filter (fun p => p.1 != key)

/-- Delete a key. -/
def Model.del (m : Model) (key : String) : Model :=
  m.filter (fun p => p.1 != key)

/-- Apply one operation. -/
def Model.step (m : Model) (op : Op) : Model :=
  match op with
  | Op.set key value => Model.set m key value
  | Op.del key => Model.del m key

/-- Apply a list of operations, in order. -/
def Model.apply (m : Model) (ops : List Op) : Model :=
  ops.foldl Model.step m

/-- **The fold law: applying a list of operations is applying them one at a time.** -/
theorem apply_append (m : Model) (xs ys : List Op) :
    Model.apply m (xs ++ ys) = Model.apply (Model.apply m xs) ys := by
  simp [Model.apply, List.foldl_append]

/-- **Replaying a log is applying its operations.** The records of a log, in order, are the
operations the state machine is advanced by. -/
def replay (ops : List Op) (m : Model) : Model := Model.apply m ops

/-- **The journal fold: `replay (append s ops) = apply s ops`.**

A log that holds `s` and then `ops` replays to the same state as applying `s` and then `ops` —
which is the statement the deterministic simulation checks at run time, stated as a theorem. -/
theorem replay_append (m : Model) (s ops : List Op) :
    replay (s ++ ops) m = Model.apply (replay s m) ops := by
  simp [replay, apply_append]

end Iotadb.Journal
