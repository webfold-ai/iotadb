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

namespace xet_bounds
abbrev Bytes := Slice Std.U8

def Matches (orig buf : Bytes) (start stop dist : Nat) : Prop :=
  buf.length = orig.length ∧
  (∀ j : Nat, j < start ∨ stop ≤ j → buf.val[j]? = orig.val[j]?) ∧
  (∀ j : Nat, start ≤ j → j < stop → buf.val[j]? = buf.val[j-dist]?)

theorem matchExact (o : Bytes) (p e d : Std.Usize)
    (hd : 0 < d.val) (hp : d.val ≤ p.val) (he : p.val ≤ e.val) (hl : e.val ≤ o.length) :
    copy_match o p e d ⦃ y => Matches o y p.val e.val d.val ⦄ := by
  unfold copy_match copy_match_loop
  apply loop.spec_decr_nat (fun s => e.val - s.2.val)
    (fun s => p.val ≤ s.2.val ∧ s.2.val ≤ e.val ∧ Matches o s.1 p.val s.2.val d.val)
  · rintro ⟨a,i⟩ ⟨lo,hi,sz,untouched,copied⟩
    dsimp only at *
    unfold copy_match_loop.body
    split
    · rename_i lt
      have l : i.val < e.val := by scalar_tac
      step*
      subst_vars
      simp only [Matches, Slice.set_val_eq, Slice.length, List.length_set, List.getElem?_set]
      refine ⟨by omega, by omega, ⟨by simpa [Slice.length] using sz, ?_, ?_⟩, by omega⟩
      · intro j hj
        split_ifs <;> first | omega | exact untouched j (by omega)
      · intro j hj hj'
        have hh : j < a.val.length := by change e.val ≤ o.val.length at hl; change a.val.length = o.val.length at sz; omega
        split_ifs <;> try omega
        all_goals try exact copied j hj (by omega)
        rw [show j - d.val = i.val by omega, List.getElem?_eq_getElem (by omega)]
    · have eq : e.val = i.val := by scalar_tac
      simp only [WP.spec_ok, eq, Matches]
      exact ⟨sz,untouched,copied⟩
  · exact ⟨Nat.le_refl _,he,rfl,fun _ _ => rfl,fun j h k => (Nat.not_lt_of_le h k).elim⟩
#print axioms matchExact

def Regrouped (a b : Bytes) (stop : Nat) : Prop :=
  b.length = a.length ∧ ∀ j : Nat, j < stop → b.val[j]? = a.val[source j a.length]?

theorem regroupExact (a o : Bytes) (hl : o.length = a.length) (hn : a.length ≤ 131072) :
    regroup a o 0#usize ⦃ y => Regrouped a y a.length ⦄ := by
  unfold regroup regroup_loop
  apply loop.spec_decr_nat (fun s => a.length - s.2.val)
    (fun s => s.2.val ≤ a.length ∧ Regrouped a s.1 s.2.val)
  · rintro ⟨b,k⟩ ⟨hi,sz,prior⟩
    dsimp only at *
    unfold regroup_loop.body
    dsimp only
    split
    · have l : k.val < a.length := by scalar_tac
      obtain ⟨j,eqj,hj,bound⟩ := WP.spec_imp_exists (laneExact k a.len l hn)
      simp only [eqj, bind_tc_ok]
      step*
      subst_vars
      refine ⟨by omega, ⟨by simpa [Slice.length] using sz, ?_⟩, by omega⟩
      intro m hm
      have hk : k.val < b.val.length := by change k.val < b.length; omega
      simp only [Slice.set_val_eq,List.getElem?_set]
      by_cases h : k.val = m
      · subst m
        rw [if_pos rfl, if_pos hk, show source k.val a.length = j.val from hj.symm, List.getElem?_eq_getElem bound]
        rfl
      · rw [if_neg h]; exact prior m (by omega)
    · have eq : a.length = k.val := by scalar_tac
      simp only [WP.spec_ok, eq]
      exact ⟨sz,prior⟩
  · simp [Regrouped,hl]
#print axioms regroupExact
end xet_bounds
namespace xet_bounds
def Literal (a orig buf : Bytes) (start stop off : Nat) : Prop :=
  buf.length = orig.length ∧
  (∀ j : Nat, j < start ∨ stop ≤ j → buf.val[j]? = orig.val[j]?) ∧
  (∀ j : Nat, start ≤ j → j < stop → buf.val[j]? = a.val[off+(j-start)]?)

theorem literalExact (a o : Bytes) (p e off : Std.Usize)
    (ha : off.val + (e.val-p.val) ≤ a.length) (he : p.val ≤ e.val) (hl : e.val ≤ o.length) :
    copy_literal a o p e off ⦃ y => Literal a o y p.val e.val off.val ⦄ := by
  unfold copy_literal copy_literal_loop
  apply loop.spec_decr_nat (fun s => e.val - s.2.1.val)
    (fun s => p.val ≤ s.2.1.val ∧ s.2.1.val ≤ e.val ∧ s.2.2.val = off.val + (s.2.1.val-p.val) ∧
        Literal a o s.1 p.val s.2.1.val off.val)
  · rintro ⟨b,k,t⟩ ⟨lo,hi,src,sz,untouched,copied⟩
    dsimp only at *
    unfold copy_literal_loop.body
    split
    · have l : k.val < e.val := by scalar_tac
      have ht : t.val < a.length := by omega
      have hk : k.val < b.val.length := by change k.val < b.length; omega
      step*
      subst_vars
      refine ⟨by omega,by omega,by omega,⟨by simpa [Slice.length] using sz,?_,?_⟩,by omega⟩
      · intro j hj
        simp only [Slice.set_val_eq,List.getElem?_set]
        rw [if_neg (show k.val ≠ j by omega)]
        exact untouched j (by omega)
      · intro j hj hj'
        simp only [Slice.set_val_eq,List.getElem?_set]
        by_cases h : k.val = j
        · subst j
          rw [if_pos rfl,if_pos hk,←src,List.getElem?_eq_getElem ht]
        · rw [if_neg h]; exact copied j hj (by omega)
    · have eq : e.val = k.val := by scalar_tac
      simp only [WP.spec_ok,eq]
      exact ⟨sz,untouched,copied⟩
  · dsimp only
    exact ⟨Nat.le_refl _,he,by omega,rfl,fun _ _ => rfl,fun j h k => (Nat.not_lt_of_le h k).elim⟩
#print axioms literalExact

abbrev Runs := Slice (Std.Usize × Std.Usize × Std.Usize)
inductive Expansion (a initial : Bytes) (runs : Runs) : Nat → Nat → Bytes → Prop where
  | start : Expansion a initial runs 0 0 initial
  | literal {i pos old new} {off d e : Std.Usize} :
    Expansion a initial runs i pos old →
    runs.val[i]? = some (off,d,e) → d.val = 0 → pos < e.val →
    off.val + (e.val-pos) ≤ a.length →
    Literal a old new pos e.val off.val →
    Expansion a initial runs (i+1) e.val new
  | backref {i pos old new} {off d e : Std.Usize} :
    Expansion a initial runs i pos old →
    runs.val[i]? = some (off,d,e) → 0 < d.val → d.val ≤ pos → pos < e.val →
    Matches old new pos e.val d.val →
    Expansion a initial runs (i+1) e.val new

attribute [local step] literalExact matchExact
theorem replayExact (a o : Bytes) (runs : Runs) :
    replay a o runs ⦃ y => y.2.length = o.length ∧
      (y.1 = true → Expansion a o runs runs.length o.length y.2) ⦄ := by
  unfold replay replay_loop
  apply loop.spec_decr_nat (fun s => runs.length - s.2.1.val)
    (fun s => s.2.1.val ≤ runs.length ∧ s.1.length = o.length ∧
      Expansion a o runs s.2.1.val s.2.2.val s.1)
  · rintro ⟨b,k,p⟩ ⟨hi,sz,hist⟩
    dsimp only at *
    unfold replay_loop.body
    dsimp only
    split
    · have hk : k.val < runs.length := by scalar_tac
      obtain ⟨t,eq,ht⟩ := WP.spec_imp_exists (Slice.index_usize_spec runs k hk)
      rcases t with ⟨off,d,e⟩
      have row : runs.val[k.val]? = some (off,d,e) := by rw [List.getElem?_eq_getElem hk,ht]
      simp only [eq,bind_tc_ok]
      step*
      · rw [i7_post]
        exact ⟨by omega, out1_post.1.trans sz, .literal hist row (by scalar_tac) (by scalar_tac) (by scalar_tac) out1_post,by omega⟩
      · rw [i3_post]
        exact ⟨by omega, out1_post.1.trans sz, .backref hist row (by scalar_tac) (by scalar_tac) (by scalar_tac) out1_post,by omega⟩
    · simp only [WP.spec_ok]
      refine ⟨sz,?_⟩
      intro h
      have hk : runs.length = k.val := by scalar_tac
      have hp : o.length = p.val := by scalar_tac
      rw [hk,hp]
      exact hist
  · exact ⟨Nat.zero_le _,rfl,.start⟩
#print axioms replayExact
end xet_bounds
