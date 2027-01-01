namespace xet_bounds
-- XXH32 of the empty byte string, seed zero.
example : avalanche 374761393#u32 ⦃ w => w.val = 46947589 ⦄ := by
  unfold avalanche
  step*
  apply congrArg (fun x : Std.U32 => x.val) (a₂ := 46947589#u32)
  apply (UScalar.eq_equiv_bv_eq _ _).mpr
  change h2.bv ^^^ i4.bv = _
  simp only [U32.bv] at *
  erw [i4_post1,h2_post]
  simp only [core.num.U32.wrapping_mul,UScalar.wrapping_mul_bv_eq,i3_post1,i2_post1,h1_post,i1_post1,i_post1]
  decide
end xet_bounds
