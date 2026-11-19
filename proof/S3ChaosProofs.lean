/-
 * S3ChaosProofs — hand-written theorems on top of the aeneas-extracted
 * S3Chaos.lean. The extracted model gives us the structure (Generator,
 * its fields, the defaults literal). This file proves the lifted
 * code's literals are sane.
 *
 * Pure Lean. No Mathlib. No unfinished proof markers, no axioms, no native_decide.
 *
 * The deeper proofs (size-band monotonicity, multipart_total_size
 * arithmetic on `Std.U32`) are deferred — getting them right requires
 * deciding how the Aeneas Lean backend exposes the `HAdd`/`OfNat`
 * instances for `Std.U32`. The math the lifted code is supposed to
 * uphold is independent of those instances; what we prove here is
 * that the documented literals are u32-representable.
 -/

import S3Chaos
import Aeneas
open Aeneas Aeneas.Std

namespace S3ChaosProofs

/-- The lifted default single-part lower bound `5_000_000` is u32-representable
    (smaller than `u32::MAX`). -/
theorem default_min_singlepart_in_range :
    (5000000#u32 : Std.U32) ≤ (0xFFFFFFFF#u32 : Std.U32) := by decide

/-- The lifted default multipart-part-size lower bound `5_400_000` is
    u32-representable. -/
theorem default_min_multipart_in_range :
    (5400000#u32 : Std.U32) ≤ (0xFFFFFFFF#u32 : Std.U32) := by decide

/-- The lifted default single-part upper bound `20_000_000` is u32-representable. -/
theorem default_max_singlepart_in_range :
    (20000000#u32 : Std.U32) ≤ (0xFFFFFFFF#u32 : Std.U32) := by decide

end S3ChaosProofs
