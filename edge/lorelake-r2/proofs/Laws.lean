namespace xet_bounds
theorem max_ok : MAX = ok 131072#usize := by
  unfold MAX
  obtain ⟨z,h,hz⟩ := WP.spec_imp_exists (UScalar.mul_spec (x:=128#usize) (y:=1024#usize) (by scalar_tac))
  rw [h]
  congr 1
  apply UScalar.eq_of_val_eq
  scalar_tac
theorem add_ok : (131072#usize + 1024#usize : Result Std.Usize) = ok 132096#usize := by
  obtain ⟨z,h,hz⟩ := WP.spec_imp_exists (UScalar.add_spec (x:=131072#usize) (y:=1024#usize) (by scalar_tac))
  rw [h]
  congr 1
  apply UScalar.eq_of_val_eq
  scalar_tac
theorem frameExact (s : Std.U32) (e d : Std.Usize) :
    frame_allowed s e d ⦃ b => b = true ↔
    0 < d.val ∧ d.val ≤ 131072 ∧ e.val ≤ 132096 ∧
    ((s.val = 0 ∧ e.val = d.val) ∨ s.val = 1 ∨ s.val = 2) ⦄ := by
  unfold frame_allowed
  simp only [max_ok, add_ok, bind_tc_ok]
  split_ifs <;> simp_all <;> scalar_tac

theorem chunkBound (p l : Std.Usize) (e : Bool) (hp : p.val ≤ l.val) :
    chunk_len p l e ⦃ n => n.val ≤ l.val ⦄ := by
  unfold chunk_len
  simp only [max_ok, bind_tc_ok]
  split_ifs <;> simp_all
theorem fullChunk (p l : Std.Usize) :
    chunk_len p l false ⦃ n => n.val = 0 ∨ 8192 ≤ n.val ⦄ := by
  unfold chunk_len
  simp only [max_ok, bind_tc_ok]
  split_ifs <;> simp_all

theorem deferExact (p l : Std.Usize) (e : Bool) (hl : 0 < l.val) :
    chunk_len p l e ⦃ n => n.val = 0 ↔ p.val < 8192 ∧ l.val ≠ 131072 ∧ e = false ⦄ := by
  unfold chunk_len
  simp only [max_ok, bind_tc_ok]
  split_ifs <;> simp_all <;> scalar_tac

theorem completeExact (p l t : Std.Usize) :
    complete p l t ⦃ b => b = true ↔ p.val = l.val ∧ t.val = 0 ⦄ := by
  unfold complete
  split_ifs <;> simp_all <;> scalar_tac

def source (i n : Nat) :=
  i/4 + (if i%4 = 0 then 0 else (n+3)/4) +
    (if i%4 < 2 then 0 else (n+2)/4) + (if i%4 < 3 then 0 else (n+1)/4)

theorem laneExact (i n : Std.Usize) (hi : i.val < n.val) (hn : n.val ≤ 131072) :
    lane_source i n ⦃ j => j.val = source i.val n.val ∧ j.val < n.val ⦄ := by
  unfold lane_source
  step* <;> simp_all [source] <;> (try split_ifs) <;> scalar_tac

def ungroup (j n : Nat) :=
  let a := (n+3)/4
  let b := a+(n+2)/4
  let c := b+(n+1)/4
  if j < a then 4*j else if j < b then 4*(j-a)+1
  else if j < c then 4*(j-b)+2 else 4*(j-c)+3

theorem laneInverse (i n : Nat) (hi : i < n) : ungroup (source i n) n = i := by
  unfold source ungroup
  dsimp
  split_ifs <;> omega

theorem laneInjective (i j n : Nat) (hi : i < n) (hj : j < n)
    (h : source i n = source j n) : i = j := by
  calc
    i = ungroup (source i n) n := (laneInverse i n hi).symm
    _ = ungroup (source j n) n := by rw [h]
    _ = j := laneInverse j n hj

#print axioms frameExact
theorem blockFits (l p c : Std.Usize) :
    block_fits l p c ⦃ b => b = true ↔ 0 < p.val ∧ p.val + c.val ≤ l.val ⦄ := by
  unfold block_fits
  split_ifs <;> step* <;> simp_all <;> scalar_tac

theorem terminalExact (l : Std.Usize) (c : Bool) :
    terminal l c ⦃ b => b = true ↔ l.val = if c then 4 else 0 ⦄ := by
  unfold terminal
  split_ifs <;> simp_all <;> scalar_tac

#print axioms blockFits
#print axioms terminalExact
#print axioms chunkBound
#print axioms fullChunk
#print axioms deferExact
#print axioms completeExact
#print axioms laneExact
#print axioms laneInverse
#print axioms laneInjective
end xet_bounds
