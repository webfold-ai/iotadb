namespace xet_bounds
abbrev U := Std.Usize
def byte (a : Bytes) (j : Nat) := (a.val[j]?.getD 0#u8).val

def SizeCode (a : Bytes) (start nib stop n : Nat) : Prop :=
  (nib < 15 ∧ stop = start ∧ n = nib) ∨
  (nib = 15 ∧ start < stop ∧
    (∀ i, start ≤ i → i+1 < stop → byte a i = 255) ∧ byte a (stop-1) < 255 ∧
    n = 15 + 255 * (stop-1-start) + byte a (stop-1))

@[step] theorem lengthSound (a : Bytes) (p l n : U) (hp : p.val ≤ l.val)
    (hl : l.val ≤ a.length) (hn : n.val ≤ 15) :
    length a p l n ⦃ r => ∀ q m, r = some (q,m) →
      p.val ≤ q.val ∧ q.val ≤ l.val ∧ m.val ≤ 131072 ∧ SizeCode a p.val n.val q.val m.val ⦄ := by
  unfold length
  split
  · have hh : n.val = 15 := by scalar_tac
    unfold length_loop
    apply loop.spec_decr_nat (fun s => l.val - s.1.val)
      (fun s => p.val ≤ s.1.val ∧ s.1.val ≤ l.val ∧ s.2.val ≤ 131072 ∧
        s.2.val = 15 + 255 * (s.1.val-p.val) ∧
        ∀ i, p.val ≤ i → i < s.1.val → byte a i = 255)
    · rintro ⟨j,v⟩ ⟨lo,hi,bound,hv,prev⟩
      dsimp only at *
      unfold length_loop.body
      step*
      all_goals try simp
      all_goals
        have lt : j.val < l.val := by scalar_tac
        have bv : b.val = byte a j.val := by
          rw [b_post,U8.cast_Usize_val_eq,i_post]
          simp [byte,List.getElem?_eq_getElem (show j.val < a.length by omega)]
        have cap : b.val ≤ 255 := by scalar_tac
      · refine ⟨lo.trans (by omega),by omega,by scalar_tac,Or.inr ⟨hh,by omega,?_,?_,?_⟩⟩
        · intro k h1 h2; exact prev k h1 (by omega)
        · rw [show p1.val-1 = j.val by omega,←bv]; scalar_tac
        · rw [show p1.val-1 = j.val by omega,←bv]; omega
      · have hb : b.val = 255 := by scalar_tac
        refine ⟨by omega,by omega,by scalar_tac,by omega,?_,by omega⟩
        intro k h1 h2
        by_cases h : k = j.val
        · rw [h,←bv,hb]
        exact prev k h1 (by omega)
    · dsimp only
      exact ⟨by omega,hp,by omega,by omega,fun i _ _ => by omega⟩
  · simp only [WP.spec_ok]
    rintro q m h
    cases h
    exact ⟨le_rfl,hp,by omega,Or.inl ⟨by scalar_tac,rfl,rfl⟩⟩
#print axioms lengthSound
theorem atByte (a : Bytes) (k : Nat) (h : k < a.length) :
    a.val[k].val = byte a k := by simp [byte,List.getElem?_eq_getElem h]
def Token (a : Bytes) (p l base pos : Nat) (s : Sequence) :=
  p < s.next.val ∧ s.next.val ≤ l ∧ s.finish.val ≤ 131072 ∧ pos ≤ s.middle.val ∧
  s.middle.val ≤ s.finish.val ∧
  SizeCode a (p+1) (byte a p / 16) s.literal.val (s.middle.val-pos) ∧
  (let last := s.literal.val + (s.middle.val-pos)
   (last = l ∧ s.distance.val = 0 ∧ s.finish.val = s.middle.val ∧ s.next.val = l) ∨
   (last+2 ≤ l ∧ s.distance.val = byte a last + 256 * byte a (last+1) ∧
    0 < s.distance.val ∧ base+s.distance.val ≤ s.middle.val ∧
    s.middle.val + 4 ≤ s.finish.val ∧ s.next.val < l ∧
    SizeCode a (last+2) (byte a p % 16) s.next.val (s.finish.val - (s.middle.val+4))))

@[step] theorem tokenSound (a : Bytes) (p l b z : U) (hp : p.val < l.val)
    (hl : l.val ≤ a.length) (cap : a.length ≤ 132096)
    (hb : b.val ≤ z.val) (hz : z.val ≤ 131072) :
    sequence a p l b z ⦃ r => ∀ s, r = some s → Token a p.val l.val b.val z.val s ⦄ := by
  unfold sequence
  step*
  all_goals try simp
  rcases pair with ⟨q,m⟩
  obtain ⟨hq,ql,cm,sc⟩ := o_post q m (by assumption)
  have tagv : tag.val = byte a p.val := by rw [tag_post,U8.cast_Usize_val_eq,i_post,atByte]
  rw [i1_post,i2_post,tagv] at sc
  step*
  all_goals try simp
  · have eq : after.val = l.val := by scalar_tac
    unfold Token
    dsimp only
    rw [show middle.val - z.val = m.val by omega]
    exact ⟨hp,le_rfl,by omega,by omega,le_rfl,sc,Or.inl ⟨by omega,rfl,rfl,rfl⟩⟩
  · rcases pair1 with ⟨next,extra⟩
    obtain ⟨hs,_,ce,se⟩ := o1_post next extra (by assumption)
    rw [i3_post,i11_post,tagv] at se
    have dist : distance.val = byte a after.val + 256 * byte a (after.val+1) := by
      rw [distance_post,i9_post,i5_post,i8_post,U8.cast_Usize_val_eq,U8.cast_Usize_val_eq,i4_post,i7_post,atByte,atByte,i6_post]
    have nz : 0 < distance.val := by scalar_tac
    step*
    all_goals try simp
    unfold Token
    dsimp only
    rw [show middle.val - z.val = m.val by omega, ←after_post]
    refine ⟨by omega,by omega,by omega,by omega,by omega,sc,Or.inr ⟨by omega,dist,nz,by omega,by omega,by omega,?_⟩⟩
    rw [show finish.val - (middle.val+4) = extra.val by omega]
    exact se
#print axioms tokenSound
end xet_bounds
namespace xet_bounds
def Header (a : Bytes) (p f : Nat) :=
  p ≤ a.length ∧ byte a 0 = 4 ∧ byte a 1 = 34 ∧ byte a 2 = 77 ∧ byte a 3 = 24 ∧
  f = byte a 4 ∧ f / 64 = 1 ∧ f % 4 = 0 ∧ p = (if f / 8 % 2 = 1 then 15 else 7)

@[step] theorem descriptorSound (a : Bytes) :
    descriptor a ⦃ r => ∀ p f, r = some (p,f) → Header a p.val f.val ⦄ := by
  unfold descriptor
  step*
  all_goals try simp
  split <;> simp only [bind_tc_ok] <;> split <;> simp [Header] <;>
    simp_all [atByte]

def word (a : Bytes) (p : Nat) :=
  byte a p + 256*byte a (p+1) + 65536*byte a (p+2) + 16777216*(byte a (p+3)%128)
@[step] theorem wordExact (a : Bytes) (p : U) (h : p.val + 4 ≤ a.length) :
    block_word a p ⦃ r => r.1.val = word a p.val ∧ (r.2 = true ↔ 128 ≤ byte a (p.val+3)) ⦄ := by
  unfold block_word
  step*
  simp_all only [word,U8.cast_Usize_val_eq,atByte]
  simp [atByte]
#print axioms descriptorSound
#print axioms wordExact
end xet_bounds

namespace xet_bounds
abbrev Op := Std.Usize × Std.Usize × Std.Usize
abbrev Ops := alloc.vec.Vec Op
def emit (rs : List Op) (pos : U) (s : Sequence) : List Op :=
  let r := if s.middle != pos then rs ++ [(s.literal,0#usize,s.middle)] else rs
  if s.distance != 0#usize then r ++ [(0#usize,s.distance,s.finish)] else r

inductive Compressed (a : Bytes) (l base start initial : U) (rs : List Op) :
    U → U → List Op → Prop where
  | beginBlock : Compressed a l base start initial rs start initial rs
  | appendToken {p z prev} (s : Sequence) :
    Compressed a l base start initial rs p z prev →
    p.val < l.val → Token a p.val l.val base.val z.val s →
    Compressed a l base start initial rs s.next s.finish (emit prev z s)

@[step] theorem compressedSound (a : Bytes) (p l b z : U) (rs : Ops)
    (hp : p.val ≤ l.val) (hl : l.val ≤ a.length) (cap : a.length ≤ 132096)
    (hb : b.val ≤ z.val) (hz : z.val ≤ 131072) (hr : rs.val.length ≤ 2*p.val) :
    compressed a p l b z rs ⦃ r => ∀ t, r.1 = some t →
      t.val ≤ 131072 ∧ r.2.val.length ≤ 2*l.val ∧ Compressed a l b p z rs.val l t r.2.val ⦄ := by
  unfold compressed compressed_loop
  apply loop.spec_decr_nat (fun s => l.val - s.1.val)
    (fun s => s.1.val ≤ l.val ∧ b.val ≤ s.2.1.val ∧ s.2.1.val ≤ 131072 ∧
     s.2.2.val.length ≤ 2*s.1.val ∧ Compressed a l b p z rs.val s.1 s.2.1 s.2.2.val)
  · rintro ⟨j,v,ops⟩ ⟨jl,bv,vc,oc,hist⟩
    dsimp only at *
    unfold compressed_loop.body
    split
    · have lt : j.val < l.val := by scalar_tac
      obtain ⟨o,eq,post⟩ := WP.spec_imp_exists (tokenSound a j l b v lt hl cap bv vc)
      cases o with
      | none => simp [eq]
      | some s =>
        have tok := post s rfl
        have more := Compressed.appendToken s hist lt tok
        obtain ⟨inc,le,sc,mid,fin,_⟩ := tok
        simp only [eq,bind_tc_ok]
        split <;> step*
        all_goals simp_all [emit] <;> scalar_tac
    · have h : j = l := by scalar_tac
      subst j
      simp [vc,oc,hist]
  · exact ⟨hp,hb,hz,hr,.beginBlock⟩
#print axioms compressedSound
end xet_bounds

namespace xet_bounds
def checkBytes (f : Nat) := if f / 16 % 2 = 1 then 4 else 0
def dictStart (f : Nat) (v : U) := if f / 32 % 2 = 1 then v else 0#usize

inductive Blocks (a : Bytes) (f : Nat) : Nat → U → List Op → Prop where
  | first (q g : U) : g.val = f → Header a q.val f → Blocks a f q.val 0#usize []
  | raw {p v rs} (i w : U) :
      Blocks a f p v rs → i.val = p+4 → 0 < word a p → 128 ≤ byte a (p+3) →
      w.val = v.val + word a p → w.val ≤ 131072 →
      BlockOK a (p+4) (p+4+word a p) (checkBytes f) v.val w.val →
      Blocks a f (p+4+word a p+checkBytes f) w (rs ++ [(i,0#usize,w)])
  | packed {p v rs n out} (i l : U) :
      Blocks a f p v rs → i.val = p+4 → 0 < word a p → byte a (p+3) < 128 →
      l.val = p+4+word a p →
      Compressed a l (dictStart f v) i v rs l n out →
      BlockOK a (p+4) (p+4+word a p) (checkBytes f) v.val n.val →
      Blocks a f (p+4+word a p+checkBytes f) n out

def Wire (a : Bytes) (rs : List Op) :=
  ∃ f p v, Blocks a f p v rs ∧ word a p = 0 ∧ byte a (p+3) < 128 ∧
    a.length = p + 4 + (if f / 4 % 2 = 1 then 4 else 0)

attribute [local step] terminalExact blockFits
theorem blocksSound (a : Bytes) (p f c : U) (cap : a.length ≤ 132096)
    (hd : Header a p.val f.val) (hc : c.val = checkBytes f.val) :
    parse_loop a p f c (alloc.vec.Vec.new Op) 0#usize ⦃ y =>
      ∀ r, y = some r → Wire a r.val ⦄ := by
  unfold parse_loop
  have ha : 6 ≤ a.length := by have := hd.1; have := hd.2.2.2.2.2.2.2.2; split_ifs at * <;> omega
  have cc : c.val = 0 ∨ c.val = 4 := by rw [hc]; unfold checkBytes; split <;> simp
  apply loop.spec_decr_nat (fun s => a.length - s.1.val)
    (fun s => s.1.val ≤ a.length ∧ s.2.2.val ≤ 131072 ∧ s.2.1.val.length ≤ 2*s.1.val ∧
      Blocks a f.val s.1.val s.2.2 s.2.1.val)
  · rintro ⟨j,ops,v⟩ ⟨jl,vc,oc,hist⟩
    dsimp only at *
    unfold parse_loop.body
    step*
    all_goals try simp
    all_goals try solve | (obtain ⟨sz,fit⟩ := b_post.mp (by assumption); simp only [Slice.len_val,Slice.length] at i3_post i3_post1; omega)
    · have term := b_post.mp (by assumption)
      have zero : size.val = 0 := by scalar_tac
      refine ⟨f.val,j.val,v,hist,by omega,Nat.lt_of_not_ge (fun h => (show ¬raw = true by assumption) (size_post1.mpr h)),?_⟩
      simp only [Slice.len_val] at i3_post i3_post1
      have ht : i3.val = (if f.val / 4 % 2 = 1 then 4 else 0) := by
        rw [term]
        split_ifs <;> first | rfl | scalar_tac
      omega
    · obtain ⟨sz,fit⟩ := b_post.mp (by assumption)
      simp only [Slice.len_val] at i3_post i3_post1
      simp only [Slice.length] at i3_post i3_post1
      rw [runs1_post,List.length_append,List.length_singleton]
      refine ⟨by omega,by scalar_tac,by omega,?_,by omega⟩
      rw [p1_post,limit_post,i_post,size_post,hc]
      have okb := b1_post.mp (by assumption)
      rw [limit_post,i_post,size_post,hc] at okb
      exact .raw i pos1 hist i_post (by omega) (size_post1.mp (by assumption)) (by omega) (by scalar_tac) okb
    · obtain ⟨sz,fit⟩ := b_post.mp (by assumption)
      simp only [Slice.len_val] at i3_post i3_post1
      have ds : (if i5 = 1#usize then ok v else ok 0#usize) = ok (dictStart f.val v) := by
        unfold dictStart
        split_ifs <;> first | rfl | scalar_tac
      have hv : (dictStart f.val v).val ≤ v.val := by unfold dictStart; split <;> scalar_tac
      rw [ds]
      simp only [bind_tc_ok]
      obtain ⟨⟨o,w⟩,he,hp⟩ := WP.spec_imp_exists
        (compressedSound a i limit (dictStart f.val v) v ops (by omega) (by omega) cap hv vc (by omega))
      cases o with
      | none => simp [he]
      | some n =>
        obtain ⟨nb,wb,valid⟩ := hp n rfl
        dsimp only at nb wb valid
        simp only [Slice.length] at i3_post i3_post1
        simp only [he,bind_tc_ok]
        step*
        · simp only [Slice.length]; omega
        refine ⟨by omega,nb,by omega,?_,by omega⟩
        rw [p1_post,limit_post,i_post,size_post,hc]
        have okb := b1_post.mp (by assumption)
        rw [limit_post,i_post,size_post,hc] at okb
        exact .packed i limit hist i_post (by omega) (Nat.lt_of_not_ge (fun h => (show ¬raw = true by assumption) (size_post1.mpr h))) (by omega) valid okb
  · exact ⟨hd.1,by scalar_tac, Nat.zero_le _, .first p f rfl hd⟩

@[step] theorem parseSound (a : Bytes) :
    parse a ⦃ y => ∀ r, y = some r → Wire a r.val ⦄ := by
  unfold parse
  step*
  all_goals try simp
  rcases pair with ⟨p,f⟩
  have hd := o_post p f (by assumption)
  step*
  split <;> simp only [bind_tc_ok] <;> apply blocksSound _ _ _ _ (by scalar_tac) hd <;> unfold checkBytes <;> split <;> scalar_tac
#print axioms blocksSound
#print axioms parseSound

theorem frameSound (a o : Bytes) :
    frame a o ⦃ y => y.2.length = o.length ∧
      (y.1 = true → ∃ rs : Runs, Wire a rs.val ∧ Expansion a o rs rs.length o.length y.2) ⦄ := by
  unfold frame
  obtain ⟨t,eq,post⟩ := WP.spec_imp_exists (parseSound a)
  cases t with
  | none => simp [eq]
  | some v =>
    simp only [eq,bind_tc_ok]
    obtain ⟨r,hr,hsize,hex⟩ := WP.spec_imp_exists (replayExact a o (alloc.vec.Vec.deref v))
    simp only [hr, WP.spec_ok]
    exact ⟨hsize,fun h => ⟨alloc.vec.Vec.deref v, by simpa [alloc.vec.Vec.deref] using post v rfl, hex h⟩⟩
#print axioms frameSound
end xet_bounds
