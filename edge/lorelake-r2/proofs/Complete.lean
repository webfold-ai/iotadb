set_option maxHeartbeats 5500000
namespace xet_bounds
theorem lengthComplete (a : Bytes) (p l n : U) (q m : Nat)
    (hl : l.val ≤ a.length) (hq : q ≤ l.val) (hm : m ≤ 131072)
    (code : SizeCode a p.val n.val q m) :
    length a p l n ⦃ r => ∃ i j, r = some (i,j) ∧ i.val = q ∧ j.val = m ⦄ := by
  unfold length
  rcases code with ⟨lt,rfl,rfl⟩ | ⟨eq,pq,hprev,hlast,rfl⟩
  · rw [if_neg (show n ≠ 15#usize by scalar_tac)]
    exact ⟨p,n,rfl,rfl,rfl⟩
  rw [if_pos (show n = 15#usize by scalar_tac)]
  unfold length_loop
  apply loop.spec_decr_nat (fun s => q - s.1.val)
    (fun s => p.val ≤ s.1.val ∧ s.1.val < q ∧ s.2.val = 15 + 255*(s.1.val-p.val))
  · rintro ⟨k,v⟩ ⟨lo,hi,vv⟩
    dsimp only at *
    unfold length_loop.body
    rw [if_neg (show ¬k ≥ l by scalar_tac)]
    step*
    all_goals
      have bv : b.val = byte a k.val := by rw [b_post,U8.cast_Usize_val_eq,i_post,atByte]
      have hk : k.val = q-1 ∨ k.val+1 < q := by omega
      rcases hk with h|h
      · rw [h] at bv
        first | solve | scalar_tac | exact ⟨p1,n1,rfl,by omega,by omega⟩
      · have := hprev k.val lo h
        scalar_tac
  · dsimp only
    exact ⟨le_rfl,pq,by omega⟩
#print axioms lengthComplete
end xet_bounds

namespace xet_bounds

theorem tokenComplete (a : Bytes) (p l b z : U) (s : Sequence) (hp : p.val < l.val)
    (hl : l.val ≤ a.length) (cap : a.length ≤ 132096)
    (hb : b.val ≤ z.val) (hz : z.val ≤ 131072)
    (tok : Token a p.val l.val b.val z.val s) :
    sequence a p l b z ⦃ r => r = some s ⦄ := by
  obtain ⟨inc,le,sc,mid,fin,lit,rest⟩ := tok
  dsimp only at rest
  have ll : s.literal.val ≤ l.val := by rcases rest with h|h <;> omega
  unfold sequence
  step; step; step; step
  have tagv : tag.val = byte a p.val := by rw [tag_post,U8.cast_Usize_val_eq,i_post,atByte]
  obtain ⟨_,eq,u,m,rfl,hu,hm⟩ := WP.spec_imp_exists
    (lengthComplete a i1 l i2 _ _ hl ll (show s.middle.val-z.val ≤ 131072 by omega)
      (by rw [i1_post,i2_post,tagv]; exact lit))
  simp only [eq,bind_tc_ok]
  step; step
  rw [if_neg (show ¬middle > 131072#usize by scalar_tac)]
  split
  · simp only [WP.spec_ok]
    cases s; simp only [Option.some.injEq,Sequence.mk.injEq]; dsimp only at *; scalar_tac
  rcases rest with h|⟨bound,dst,nz,base,four,nl,extra⟩
  · scalar_tac
  step
  rw [if_neg (show ¬i3 > l by scalar_tac)]
  step; step; step; step; step; step; step
  have dist : distance.val = byte a r.val + 256 * byte a (r.val+1) := by
    rw [distance_post,i9_post,i5_post,i8_post,U8.cast_Usize_val_eq,U8.cast_Usize_val_eq,i4_post,i7_post,atByte,atByte,i6_post]
  have ha : r.val = s.literal.val + (s.middle.val-z.val) := by omega
  rw [←ha] at dst extra
  have de : distance.val = s.distance.val := dist.trans dst.symm
  rw [if_neg (show distance ≠ 0#usize by scalar_tac)]
  step
  rw [if_neg (show ¬i10 > middle by scalar_tac)]
  step
  obtain ⟨_,eq1,nn,ex,rfl,hn,hex⟩ := WP.spec_imp_exists
    (lengthComplete a i3 l i11 _ _ hl le (show s.finish.val - (s.middle.val+4) ≤ 131072 by omega)
      (by rw [i3_post,i11_post,tagv]; exact extra))
  simp only [eq1,bind_tc_ok]
  step*
  all_goals try solve | scalar_tac
  cases s; simp only [Option.some.injEq,Sequence.mk.injEq]; dsimp only at *; scalar_tac
#print axioms tokenComplete
end xet_bounds

namespace xet_bounds
-- Suffix grammar uses the same Token relation as the soundness theorem.
inductive TokensLeft (a : Bytes) (l base stop : U) (out : List Op) :
    U → U → List Op → Prop where
  | endBlock : TokensLeft a l base stop out l stop out
  | next {p z : U} {rs} (s : Sequence) :
    p.val < l.val → Token a p.val l.val base.val z.val s →
    TokensLeft a l base stop out s.next s.finish (emit rs z s) →
    TokensLeft a l base stop out p z rs

theorem compressedComplete (a : Bytes) (p l b z t : U) (rs : Ops) (out : List Op)
    (hp : p.val ≤ l.val) (hl : l.val ≤ a.length) (cap : a.length ≤ 132096)
    (hb : b.val ≤ z.val) (hz : z.val ≤ 131072) (hr : rs.val.length ≤ 2*p.val)
    (spec : TokensLeft a l b t out p z rs.val) :
    compressed a p l b z rs ⦃ r => r.1 = some t ∧ r.2.val = out ∧
        t.val ≤ 131072 ∧ out.length ≤ 2*l.val ⦄ := by
  unfold compressed compressed_loop
  apply loop.spec_decr_nat (fun s => l.val - s.1.val)
    (fun s => s.1.val ≤ l.val ∧ b.val ≤ s.2.1.val ∧ s.2.1.val ≤ 131072 ∧
     s.2.2.val.length ≤ 2*s.1.val ∧ TokensLeft a l b t out s.1 s.2.1 s.2.2.val)
  · rintro ⟨j,v,ops⟩ ⟨jl,bv,vc,oc,hist⟩
    dsimp only at *
    unfold compressed_loop.body
    cases hist with
    | endBlock => simp [vc,oc]
    | next s lt tok more =>
      obtain ⟨_,eq,rfl⟩ := WP.spec_imp_exists (tokenComplete a j l b v s lt hl cap bv vc tok)
      obtain ⟨inc,le,sc,mid,fin,_⟩ := tok
      rw [if_pos (show j < l by scalar_tac)]
      simp only [eq,bind_tc_ok]
      split <;> step*
      all_goals simp_all [emit] <;> scalar_tac
  · exact ⟨hp,hb,hz,hr,spec⟩
#print axioms compressedComplete
end xet_bounds

namespace xet_bounds
theorem verifiedSound (a o : Bytes) (cap : a.length ≤ 132096) :
    verified_frame a o ⦃ y => y.2.length = o.length ∧
      (y.1 = true → Envelope a y.2 ∧
        ∃ rs : Runs, Wire a rs.val ∧ Expansion a o rs rs.length o.length y.2) ⦄ := by
  unfold verified_frame
  obtain ⟨⟨b,t⟩,eq,sz,ok⟩ := WP.spec_imp_exists (frameSound a o)
  cases b with
  | false => simp [eq,sz]
  | true =>
    obtain ⟨r,hr,hv⟩ := WP.spec_imp_exists (envelopeSound a t cap)
    simp [eq,hr,sz,ok]
    exact hv
#print axioms verifiedSound

theorem descriptorComplete (a : Bytes) (p f : U) (h : Header a p.val f.val) :
    descriptor a ⦃ r => r = some (p,f) ⦄ := by
  obtain ⟨hp,m0,m1,m2,m3,hf,v,r,s⟩ := h
  have h7 : 7 ≤ a.length := by split at s <;> omega
  rw [←atByte a 0 (by omega)] at m0
  rw [←atByte a 1 (by omega)] at m1
  rw [←atByte a 2 (by omega)] at m2
  rw [←atByte a 3 (by omega)] at m3
  rw [←atByte a 4 (by omega)] at hf
  unfold descriptor
  step*
  all_goals try solve | scalar_tac
  split <;> simp only [bind_tc_ok] <;> split <;> simp <;> split_ifs at * <;> scalar_tac
#print axioms descriptorComplete
end xet_bounds
set_option maxHeartbeats 5500000
namespace xet_bounds

-- Right-associated wire derivations. Cursors are witnesses for byte positions,
-- and every length must fit the same bounded Xet profile as the decoder.
inductive Left (a : Bytes) (f : Nat) (out : List Op) : Nat → U → List Op → Prop where
  | stop {p v} : word a p = 0 → byte a (p+3) < 128 →
      a.length = p+4+(if f/4%2 = 1 then 4 else 0) → Left a f out p v out
  | raw {p : Nat} {v : U} {rs} (i w : U) :
      i.val = p+4 → 0 < word a p → 128 ≤ byte a (p+3) →
      w.val = v.val + word a p → w.val ≤ 131072 →
      p+4+word a p+checkBytes f ≤ a.length →
      BlockOK a (p+4) (p+4+word a p) (checkBytes f) v.val w.val →
      Left a f out (p+4+word a p+checkBytes f) w (rs ++ [(i,0#usize,w)]) →
      Left a f out p v rs
  | packed {p : Nat} {v n : U} {rs next} (i l : U) :
      i.val = p+4 → 0 < word a p → byte a (p+3) < 128 →
      l.val = p+4+word a p → p+4+word a p+checkBytes f ≤ a.length →
      BlockOK a (p+4) (p+4+word a p) (checkBytes f) v.val n.val →
      TokensLeft a l (dictStart f v) n next i v rs →
      Left a f out (p+4+word a p+checkBytes f) n next →
      Left a f out p v rs

attribute [local step] terminalExact blockFits
theorem blocksComplete (a : Bytes) (p f c : U) (out : List Op)
    (cap : a.length ≤ 132096) (hd : Header a p.val f.val) (hc : c.val = checkBytes f.val)
    (hl : Left a f.val out p.val 0#usize []) :
    parse_loop a p f c (alloc.vec.Vec.new Op) 0#usize ⦃ y => ∃ r, y = some r ∧ r.val = out ⦄ := by
  unfold parse_loop
  have ha : 6 ≤ a.length := by have := hd.1; have := hd.2.2.2.2.2.2.2.2; split_ifs at * <;> omega
  have cc : c.val = 0 ∨ c.val = 4 := by rw [hc]; unfold checkBytes; split <;> simp
  apply loop.spec_decr_nat (fun s => a.length - s.1.val)
    (fun s => s.2.2.val ≤ 131072 ∧ s.2.1.val.length ≤ 2*s.1.val ∧
      Left a f.val out s.1.val s.2.2 s.2.1.val)
  · rintro ⟨j,ops,v⟩ ⟨vc,oc,hist⟩
    dsimp only at *
    unfold parse_loop.body
    generalize hpos : j.val = k at hist
    generalize hop : ops.val = rs at hist
    cases hist with
    | stop zero small last =>
      subst k
      have lj : j.val+4 ≤ a.length := by omega
      step*
      all_goals try solve | scalar_tac
    | raw idx w hi sz raw hw bound fit chk more =>
      subst k rs
      have lj : j.val+4 ≤ a.length := by omega
      step*
      all_goals try solve | scalar_tac
      rw [runs1_post,List.length_append,List.length_singleton]
      refine ⟨by omega,by omega,?_,by omega⟩
      rw [p1_post,limit_post,i_post,size_post,hc,show i=idx by scalar_tac,show pos1=w by scalar_tac]
      exact more
    | packed idx l hi sz raw hlim fit chk toks more =>
      subst k rs
      have lj : j.val+4 ≤ a.length := by omega
      step*
      all_goals try solve | scalar_tac
      have ds : (if i5 = 1#usize then ok v else ok 0#usize) = ok (dictStart f.val v) := by
        unfold dictStart
        split_ifs <;> first | rfl | scalar_tac
      have hv : (dictStart f.val v).val ≤ v.val := by unfold dictStart; split <;> scalar_tac
      rw [ds,show i=idx by scalar_tac,show limit=l by scalar_tac]
      simp only [bind_tc_ok]
      obtain ⟨⟨o,w⟩,he,ho,hw,hb,hs⟩ := WP.spec_imp_exists
        (compressedComplete a idx l (dictStart f.val v) v _ ops _ (by omega) (by omega) cap hv vc (by omega) toks)
      dsimp only at ho hw
      simp only [he,ho,bind_tc_ok]
      step*
      all_goals try solve | scalar_tac
  · exact ⟨by scalar_tac,Nat.zero_le _,hl⟩
#print axioms blocksComplete

def BoundedWire (a : Bytes) (out : List Op) :=
  a.length ≤ 132096 ∧ ∃ p f : U, Header a p.val f.val ∧ Left a f.val out p.val 0#usize []

theorem parseComplete (a : Bytes) (out : List Op) (spec : BoundedWire a out) :
    parse a ⦃ y => ∃ r, y = some r ∧ r.val = out ⦄ := by
  obtain ⟨cap,p,f,h,left⟩ := spec
  obtain ⟨_,eq,rfl⟩ := WP.spec_imp_exists (descriptorComplete a p f h)
  unfold parse
  rw [if_neg (show ¬Slice.len a > 132096#usize by scalar_tac)]
  simp only [eq,bind_tc_ok]
  step*
  split <;> simp only [bind_tc_ok] <;> apply blocksComplete _ _ _ _ _ cap h _ left <;>
    unfold checkBytes <;> split <;> scalar_tac
#print axioms parseComplete

theorem prependTokens {a : Bytes} {l b i v : U} {rs : List Op}
    {j z : U} {mid : List Op} (h : Compressed a l b i v rs j z mid)
    {n : U} {out : List Op} (s : TokensLeft a l b n out j z mid) :
    TokensLeft a l b n out i v rs := by
  induction h with
  | beginBlock => exact s
  | appendToken t _ lt tok ih => exact ih (.next t lt tok s)

theorem prependBlocks {a : Bytes} {f p : Nat} {v : U} {rs out : List Op}
    (h : Blocks a f p v rs) (fit : p ≤ a.length) (s : Left a f out p v rs)
    (cap : a.length ≤ 132096) : BoundedWire a out := by
  induction h with
  | first q g eq hd =>
    subst f
    exact ⟨cap,q,g,hd,s⟩
  | raw i w _ hi sz raw hw bound chk ih =>
    exact ih (by omega) (.raw i w hi sz raw hw bound fit chk s)
  | packed i l _ hi sz small hlim tok chk ih =>
    exact ih (by omega) (.packed i l hi sz small hlim fit chk (prependTokens tok .endBlock) s)

theorem parseIff (a : Bytes) (out : List Op) :
    (∃ r : Ops, parse a = ok (some r) ∧ r.val = out) ↔ BoundedWire a out := by
  constructor
  · rintro ⟨r,eq,rfl⟩
    have cap : a.length ≤ 132096 := by
      by_contra bad
      unfold parse at eq
      rw [if_pos (show Slice.len a > 132096#usize by scalar_tac)] at eq
      simp at eq
    obtain ⟨y,hy,h⟩ := WP.spec_imp_exists (parseSound a)
    rw [eq] at hy
    have eqY := Result.ok_injective hy
    subst y
    obtain ⟨f,p,v,hist,zero,small,last⟩ := h r rfl
    exact prependBlocks hist (by omega) (.stop zero small last) cap
  · intro spec
    obtain ⟨_,eq,r,rfl,h⟩ := WP.spec_imp_exists (parseComplete a out spec)
    exact ⟨r,eq,h⟩
#print axioms parseIff
end xet_bounds
