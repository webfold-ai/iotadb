set_option maxHeartbeats 4000000
namespace xet_bounds
abbrev W := Std.U32
abbrev Ix := Std.Usize
def octet (a : Bytes) (j : Nat) := a.val[j]?.getD 0#u8
def widen (b : Std.U8) : W := UScalar.cast .U32 b
def little (a : Bytes) (j : Nat) : W :=
  ⟨(widen (octet a j)).bv ||| ((widen (octet a (j+1))).bv <<< 8) |||
   ((widen (octet a (j+2))).bv <<< 16) ||| ((widen (octet a (j+3))).bv <<< 24)⟩
@[step] theorem littleExact (a : Bytes) (p : Ix) (h : p.val+4 ≤ a.length) :
    le a p ⦃ w => w = little a p.val ⦄ := by
  unfold le
  step*
  apply (UScalar.eq_equiv_bv_eq _ _).mpr
  change i11.bv ||| i15.bv = _
  simp only [U32.bv] at *
  erw [i11_post1,i15_post1,i6_post1,i10_post1,i5_post1,i1_post,i4_post,i9_post,i14_post,i_post,i3_post,i8_post,i13_post]
  simp only [i2_post,i7_post,i12_post]
  unfold little octet
  simp only [List.getElem?_eq_getElem (show p.val < a.length by omega),List.getElem?_eq_getElem (show p.val+1 < a.length by omega),List.getElem?_eq_getElem (show p.val+2 < a.length by omega),List.getElem?_eq_getElem (show p.val+3 < a.length by omega)]
  rfl
def finishHash (h : W) : W :=
  let x := (h.bv ^^^ (h.bv >>> 15)) * 2246822519
  let y := (x ^^^ (x >>> 13)) * 3266489917
  ⟨y ^^^ (y >>> 16)⟩
@[step] theorem avalancheExact (h : W) : avalanche h ⦃ w => w = finishHash h ⦄ := by
  unfold avalanche
  step*
  apply (UScalar.eq_equiv_bv_eq _ _).mpr
  change h2.bv ^^^ i4.bv = _
  simp only [U32.bv] at *
  erw [i4_post1,h2_post]
  simp only [core.num.U32.wrapping_mul,UScalar.wrapping_mul_bv_eq,i3_post1,i2_post1,h1_post,i1_post1,i_post1]
  rfl

-- Folding a total byte function over complete strides only.
def foldAt {α : Type} (f : Nat → α → α) (s d : Nat) (init : α) : Nat → α
  | 0 => init
  | n+1 => f (s+n*d) (foldAt f s d init n)
def munch (a : Bytes) (j : Nat) (h : W) : W :=
  ⟨(h.bv + (widen (octet a j)).bv * 374761393).rotateLeft 11 * 2654435761⟩
def gulp (a : Bytes) (j : Nat) (h : W) : W :=
  ⟨(h.bv + (little a j).bv * 3266489917).rotateLeft 17 * 668265263⟩

@[step] theorem bytesExact (a : Bytes) (p e : Ix) (h : W) (hp : p.val ≤ e.val) (he : e.val ≤ a.length) :
    tail_loop1 a p e h ⦃ w => w = foldAt (munch a) p.val 1 h (e.val-p.val) ⦄ := by
  unfold tail_loop1
  apply loop.spec_decr_nat (fun s => e.val - s.1.val)
    (fun s => s.1.val ≤ e.val ∧ ∃ n, s.1.val = p.val+n ∧ s.2 = foldAt (munch a) p.val 1 h n)
  · rintro ⟨j,v⟩ ⟨jl,n,jn,hv⟩
    dsimp only at *
    unfold tail_loop1.body
    step*
    · refine ⟨by scalar_tac,⟨n+1,by scalar_tac,?_⟩,by scalar_tac⟩
      rw [foldAt,Nat.mul_one,←jn,h1_post,i4_post,i3_post,i2_post,i1_post,i_post,hv]
      unfold munch octet
      rw [List.getElem?_eq_getElem (show j.val < a.length by scalar_tac)]
      rfl
  · exact ⟨hp,0,rfl,rfl⟩

@[step] theorem wordsExact (a : Bytes) (p e : Ix) (h : W) (hp : p.val ≤ e.val) (he : e.val ≤ a.length)
    (cap : a.length ≤ 132096) :
    tail_loop0 a p e h ⦃ y => y.1.val ≤ e.val ∧ y.1.val = p.val+(e.val-p.val)/4*4 ∧
      y.2 = foldAt (gulp a) p.val 4 h ((e.val-p.val)/4) ⦄ := by
  unfold tail_loop0
  apply loop.spec_decr_nat (fun s => e.val - s.1.val)
    (fun s => s.1.val ≤ e.val ∧ ∃ n, s.1.val = p.val+n*4 ∧ s.2 = foldAt (gulp a) p.val 4 h n)
  · rintro ⟨j,v⟩ ⟨jl,n,jn,hv⟩
    dsimp only at *
    unfold tail_loop0.body
    step*
    · refine ⟨by scalar_tac,⟨n+1,by scalar_tac,?_⟩,by scalar_tac⟩
      rw [foldAt,←jn,h1_post,i4_post,i3_post,i2_post,i1_post,hv]
      rfl
  · exact ⟨hp,0,rfl,rfl⟩

def tailSpec (a : Bytes) (p e : Nat) (h : W) :=
  let n := (e-p)/4
  let j := p+n*4
  finishHash (foldAt (munch a) j 1 (foldAt (gulp a) p 4 h n) (e-j))
@[step] theorem tailExact (a : Bytes) (p e : Ix) (h : W) (hp : p.val ≤ e.val) (he : e.val ≤ a.length)
    (cap : a.length ≤ 132096) : tail a p e h ⦃ w => w = tailSpec a p.val e.val h ⦄ := by
  unfold tail
  step*
  all_goals simp_all [tailSpec]

abbrev Four := W × W × W × W
def mix (x y : W) : W := ⟨(x.bv + y.bv * 2246822519).rotateLeft 13 * 2654435761⟩
@[step] theorem roundExact (v w : W) : round v w ⦃ y => y = mix v w ⦄ := by
  unfold round
  step*
  rw [i2_post,i1_post,i_post]
  rfl
def stripe (a : Bytes) (j : Nat) (t : Four) : Four :=
  (mix t.1 (little a j),mix t.2.1 (little a (j+4)),mix t.2.2.1 (little a (j+8)),mix t.2.2.2 (little a (j+12)))
@[step] theorem stripesExact (a : Bytes) (p e : Ix) (x y z w : W)
    (hp : p.val ≤ e.val) (he : e.val ≤ a.length) (cap : a.length ≤ 132096) :
    xxh_loop a p e x y z w ⦃ s => s.1.val ≤ e.val ∧ s.1.val = p.val+(e.val-p.val)/16*16 ∧
      s.2 = foldAt (stripe a) p.val 16 (x,y,z,w) ((e.val-p.val)/16) ⦄ := by
  unfold xxh_loop
  apply loop.spec_decr_nat (fun s => e.val - s.1.val)
    (fun s => s.1.val ≤ e.val ∧ ∃ n, s.1.val = p.val+n*16 ∧ s.2 = foldAt (stripe a) p.val 16 (x,y,z,w) n)
  · rintro ⟨j,u,v,r,t⟩ ⟨jl,n,jn,hv⟩
    dsimp only at *
    unfold xxh_loop.body
    step*
    refine ⟨by scalar_tac,⟨n+1,by scalar_tac,?_⟩,by scalar_tac⟩
    rw [foldAt,←jn,←hv,v11_post,v21_post,v31_post,v41_post,i1_post,i3_post,i5_post,i7_post,i2_post,i4_post,i6_post]
    rfl
  · exact ⟨hp,0,rfl,rfl⟩

def mergeLanes (t : Four) : W :=
  ⟨t.1.bv.rotateLeft 1 + t.2.1.bv.rotateLeft 7 + t.2.2.1.bv.rotateLeft 12 + t.2.2.2.bv.rotateLeft 18⟩
def digest (a : Bytes) (p e : Nat) : W :=
  let n := (e-p)/16
  let seed := if 16 ≤ e-p then mergeLanes (foldAt (stripe a) p 16
      (606290984#u32,2246822519#u32,0#u32,1640531535#u32) n) else 374761393#u32
  tailSpec a (p+n*16) e ⟨seed.bv + BitVec.ofNat 32 (e-p)⟩
@[step] theorem digestExact (a : Bytes) (p e : Ix) (hp : p.val ≤ e.val) (he : e.val ≤ a.length)
    (cap : a.length ≤ 132096) : xxh a p e ⦃ h => h = digest a p.val e.val ⦄ := by
  unfold xxh
  step*
  all_goals
    have lv : len.val = e.val-p.val := by rw [len_post]; scalar_tac
    have lb : len.bv = BitVec.ofNat 32 (e.val-p.val) := by rw [←lv]; change len.bv = BitVec.ofNat 32 len.bv.toNat; simp
    unfold digest
    dsimp only
  · rw [if_pos (show 16 ≤ e.val-p.val by scalar_tac),←p1_post2,h_post,p1_post1,i7_post]
    rw [←lb]
    subst_vars
    rfl
  · rw [if_neg (show ¬16 ≤ e.val-p.val by scalar_tac),show (e.val-p.val)/16=0 by scalar_tac,h_post,i1_post]
    rw [←lb]
    rfl
#print axioms digestExact
end xet_bounds

namespace xet_bounds

def BlockOK (a : Bytes) (p e c b v : Nat) :=
  (octet a 5 = 64#u8 → e-p ≤ 65536 ∧ v ≤ b+65536) ∧
  (c ≠ 0 → digest a p e = little a e)

@[step] theorem blockExact (a : Bytes) (p e c b v : Ix)
    (ha : 6 ≤ a.length) (cap : a.length ≤ 132096) (hp : p.val ≤ e.val)
    (he : e.val ≤ a.length) (hc : c.val ≠ 0 → e.val+4 ≤ a.length) (hb : b.val ≤ 131072) :
    valid_block a p e c b v ⦃ y => y = true ↔ BlockOK a p.val e.val c.val b.val v.val ⦄ := by
  have hi : 5 < a.length := by omega
  have h5 : a.val[5] = octet a 5 := by simp [octet,List.getElem?_eq_getElem hi]
  unfold valid_block
  step*
  all_goals simp_all [BlockOK] <;> scalar_tac
#print axioms blockExact
end xet_bounds

namespace xet_bounds
def BD (d : Std.U8) := d = 64#u8 ∨ d = 80#u8 ∨ d = 96#u8 ∨ d = 112#u8
@[step] theorem supportedExact (d : Std.U8) : supported d ⦃ b => b = true ↔ BD d ⦄ := by
  unfold supported BD
  split_ifs <;> simp_all
def headerByte (w : W) : Std.U8 := UScalar.cast .U8 (⟨w.bv >>> 8⟩ : W)
def Envelope (a o : Bytes) :=
  let f := (octet a 4).val
  let h := if f/8%2 = 1 then 14 else 6
  BD (octet a 5) ∧ headerByte (digest a 4 h) = octet a h ∧
    (h = 14 → (little a 6).val = o.length ∧ (little a 10).val = 0) ∧
    (f/4%2 ≠ 0 → digest o 0 o.length = little a (a.length-4))
theorem octetAt (a : Bytes) (k : Nat) (h : k < a.length) :
    a.val[k] = octet a k := by simp [octet,List.getElem?_eq_getElem h]
attribute [local step] completeExact
theorem envelopeSound (a o : Bytes) (cap : a.length ≤ 132096) :
    envelope a o ⦃ b => b = true → Envelope a o ⦄ := by
  unfold envelope
  step*
  all_goals try simp
  have bd := b_post.mp (by assumption)
  rw [i2_post,octetAt] at bd
  have fv : flags.val = (octet a 4).val := by rw [flags_post,U8.cast_Usize_val_eq,i3_post,octetAt]
  have sel : i5.val = (octet a 4).val/8%2 := by rw [i5_post,i4_post,fv]
  split <;> simp only [bind_tc_ok] <;> step*
  all_goals try simp
  all_goals
    try intro eq
    have eqh : i10 = i11 := by scalar_tac
    have sh : i9 = (⟨i8.bv >>> 8⟩ : W) := by apply (UScalar.eq_equiv_bv_eq _ _).mpr; exact i9_post1
    rw [i10_post,sh,i8_post,i11_post,octetAt] at eqh
    unfold Envelope
    dsimp only
    first | rw [if_pos (show (octet a 4).val/8%2 = 1 by scalar_tac)]
          | rw [if_neg (show ¬ (octet a 4).val/8%2 = 1 by scalar_tac)]
    refine ⟨bd,eqh,?_,?_⟩
    · intro hh
      first | contradiction | (have hv := b1_post.mp (by assumption); rw [i13_post,i16_post,U32.cast_Usize_val_eq,U32.cast_Usize_val_eq,i12_post,i15_post] at hv; exact hv)
    · intro h
      scalar_tac
#print axioms envelopeSound
theorem envelopeComplete (a o : Bytes) (cap : a.length ≤ 132096) (sz : o.length ≤ 131072)
    (fit : (if (octet a 4).val/8%2 = 1 then 14 else 6) + 5 ≤ a.length)
    (valid : Envelope a o) : envelope a o ⦃ b => b = true ⦄ := by
  have ha : 11 ≤ a.length := by split at fit <;> omega
  obtain ⟨bd,hdr,decl,tr⟩ := valid
  unfold envelope
  step*
  all_goals rw [i2_post,octetAt] at b_post
  all_goals try solve | exact False.elim (by have := b_post.mpr bd; contradiction)
  have fv : flags.val = (octet a 4).val := by rw [flags_post,U8.cast_Usize_val_eq,i3_post,octetAt]
  have sel : i5.val = (octet a 4).val/8%2 := by rw [i5_post,i4_post,fv]
  split
  all_goals
    first | rw [if_pos (show (octet a 4).val/8%2 = 1 by scalar_tac)] at fit hdr decl
          | rw [if_neg (show ¬ (octet a 4).val/8%2 = 1 by scalar_tac)] at fit hdr decl
    simp only [bind_tc_ok]
    step*
  all_goals try solve | scalar_tac
  all_goals
    have sh : i9 = (⟨i8.bv >>> 8⟩ : W) := by apply (UScalar.eq_equiv_bv_eq _ _).mpr; exact i9_post1
    rw [sh,i8_post] at i10_post
    rw [octetAt] at i11_post
    have h : i10 = i11 := i10_post.trans (hdr.trans i11_post.symm)
  all_goals try solve | scalar_tac
#print axioms envelopeComplete
end xet_bounds
