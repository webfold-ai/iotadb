namespace xet_bounds

theorem arithmeticFits : 128 * 1024 + 1024 < (2^32 : Nat) := by decide

theorem frameExact (s e d : Nat) :
    frame_allowed s e d = true ↔
    0 < d ∧ d ≤ 131072 ∧ e ≤ 132096 ∧
    ((s = 0 ∧ e = d) ∨ s = 1 ∨ s = 2) := by
  simp [id, Std.Usize, Std.U32, Result, Id, frame_allowed, MAX, ok, bind]
  repeat' split
  all_goals try simp_all
  all_goals omega

theorem chunkBound (p l : Nat) (e : Bool) (hp : p ≤ l) :
    Id.run (chunk_len p l e) ≤ l := by
  simp [id, Std.Usize, Result, Id, chunk_len, MAX, ok, bind, Id.run]
  repeat' split
  all_goals omega

theorem deferExact (p l : Nat) (e : Bool) (hl : 0 < l) :
    chunk_len p l e = 0 ↔ p < 8192 ∧ l ≠ 131072 ∧ e = false := by
  simp [id, Std.Usize, Result, Id, chunk_len, MAX, ok, bind]
  repeat' split
  all_goals try simp_all
  all_goals omega

theorem fullChunk (p l : Nat) :
    Id.run (chunk_len p l false) = 0 ∨ 8192 ≤ Id.run (chunk_len p l false) := by
  simp [id, Std.Usize, Result, Id, chunk_len, MAX, ok, bind, Id.run]
  repeat' split
  all_goals omega

#print axioms fullChunk
#print axioms arithmeticFits
#print axioms frameExact
#print axioms chunkBound
#print axioms deferExact
end xet_bounds
