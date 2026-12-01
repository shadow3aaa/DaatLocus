import DL.Runtime

namespace DL.Runtime

theorem preserved {s e r j} (old : job s r = some j) : job (e::s) r = some j := by
  simp only [job, directory]; split
  · rename_i p a b _
    by_cases eq : r = p
    · subst p; simp [insert, show (directory s).job r = _ from old]
    · unfold insert; split <;> simp [eq, show (directory s).job r = _ from old]
  · exact old

theorem priorTail (s : State) (e : Event) (w : Actor) : (directory s).tail w ≤ (directory (e::s)).tail w := by
  simp only [directory]; split
  · unfold insert; split <;> simp <;> split <;> simp_all
  · cases e <;> simp <;> split <;> omega

theorem service_le {d s} (rs : Reach (model d) s) (w : Actor) : served s w ≤ (directory s).tail w := by
  induction rs with
  | init h => cases h; exact Nat.zero_le _
  | @next s e t rs step ih =>
    obtain ⟨g,rfl⟩ := step
    by_cases eq : e = .tick w
    · subst e; change online s ∧ _ at g
      simpa [served, directory, birth] using Nat.succ_le_of_lt g.2.1
    · simpa [served,List.count_cons,eq] using Nat.le_trans ih (priorTail s e w)

theorem phase_has_job {s r p} (h : phase s r = some p) : ∃ j, job s r = some j := by
  cases hj : job s r with
  | none => simp [phase,hj] at h
  | some j => exact ⟨j,rfl⟩

theorem empty_marks {d s r} (rs : Reach (model d) s) (noneYet : job s r = none) :
    s.findSome? (fun e => phaseChange e r) = none := by
  induction rs with
  | init h => cases h; rfl
  | @next s e t _ step ih =>
    obtain ⟨g,rfl⟩ := step
    have old : job s r = none := by
      cases hj : job s r with
      | none => rfl
      | some j => exact absurd ((preserved hj).symm.trans noneYet) (by simp)
    have dead : ¬ live s r := by rintro ⟨p,hp,_⟩; simp [phase,old] at hp
    have hmark : phaseChange e r = none := by
      cases e <;> simp [phaseChange] <;> try (intro eq; subst_vars; simp [Guard,dead,phase,old] at g)
      case publish p dest n src => cases n <;> simp; intro eq; subst_vars; exact dead g.2.1
    simp [hmark, ih old]

theorem existingPhase {s e r j} (old : job s r = some j) (nomark : phaseChange e r = none)
    (notTick : e ≠ .tick j.actor) : phase (e::s) r = phase s r := by
  simp [phase, preserved (e := e) old, old, nomark, served,List.count_cons, notTick]; rfl

theorem newJob {s e r w b} (hb : birth e = some (r,w,b)) (fresh : job s r = none) :
    job (e::s) r = some ⟨b,w,(directory s).tail w⟩ := by
  simp [job,directory,hb,insert,show (directory s).job r = none from fresh]

theorem newPhase {d s e r w b} (rs : Reach (model d) s) (hb : birth e = some (r,w,b))
    (fresh : job s r = none) : phase (e::s) r = some .queued := by
  have notTick : e ≠ .tick w := by rintro rfl; contradiction
  have noMark : phaseChange e r = none := by cases e <;> simp_all [birth,phaseChange]
  simpa [phase,newJob hb fresh,noMark,empty_marks rs fresh,served,List.count_cons,notTick] using service_le rs w

theorem maxCore {s a} (m : sessionExists s a) : a.id ≤ highest s := by
  induction s with
  | nil => contradiction
  | cons e s ih =>
    rcases (by simpa [sessionExists] using m : createdCore e = some a ∨ sessionExists s a) with eq | old
    · cases e <;> simp_all [createdCore,highest,Nat.le_max_left]
    · specialize ih old; cases e <;> simp [highest] <;> omega

theorem maxWorker {s a w} (m : Event.spawn a w ∈ s) : w.id ≤ highest s := by
  induction s with
  | nil => contradiction
  | cons e s ih =>
    rcases List.mem_cons.mp m with eq | old
    · subst e; exact Nat.le_max_left ..
    · specialize ih old; cases e <;> simp [highest] <;> omega

theorem rootActor {s a k j} (h : job s (.root a k) = some j) {d} (rs : Reach (model d) s) : j.actor = a := by
  induction rs with
  | init hs => cases hs; contradiction
  | @next s e t _ step ih =>
    obtain ⟨g,rfl⟩ := step
    cases old : job s (.root a k) with
    | some prev => cases Option.some.inj ((preserved old).symm.trans h); exact ih old
    | none =>
      cases e <;> simp_all [job,directory,birth,insert,Guard] <;>
        repeat' (first | split at h | cases h) <;> simp_all <;> grind

theorem admission (d : Device) : AdmissionSpec (model d) := by
  constructor
  · let a : Actor := ⟨1⟩
    have rs : Reach (model d) [] := .init rfl
    exact ⟨[.newSession a .unbound],a,.next (e := .newSession a .unbound) rs ⟨⟨rfl,by decide,trivial⟩,rfl⟩,rfl,rfl,fun _ => rfl⟩
  · intro s a k b _ ha up valid; exact enabled ⟨rfl,up,ha,valid⟩
  · intro s a k b r t rs step
    obtain ⟨⟨rfl,up,core,valid⟩,rfl⟩ := step
    let e := Event.accept a k b (.root a k)
    cases old : job s (.root a k) with
    | none =>
      have hj := newJob (e := e) rfl old
      exact ⟨core,rfl,congrArg (Option.map Job.input) hj, congrArg (Option.map Job.actor) hj,
        fun _ => newPhase rs (e := e) rfl old, fun _ hh => by simp [model,original,old] at hh⟩
    | some j =>
      have hb : j.input = b := by simpa [admissible, original,old] using valid
      have hnew := preserved (e := e) old
      dsimp only [e] at hnew
      exact ⟨core,rfl,by simpa [model,original,hnew] using hb, by simpa [model,assigned,hnew] using rootActor old rs,
        fun hh => by simp [model,original,old] at hh,
        fun oldb hh => ⟨by simpa [model,original,old,hb] using hh.symm, existingPhase old rfl (by simp)⟩⟩
  · intro s e t r b _ step h
    obtain ⟨_,rfl⟩ := step
    obtain ⟨j,old,rfl⟩ := Option.map_eq_some_iff.mp h
    simp [model,original,assigned,old,preserved (e := e) old]

theorem taggedCons (f : Turn → Event) (e : Event) (s : State) :
    (∃ src, f src ∈ e::s) ↔ (∃ src, f src ∈ s) ∨ ∃ src, e = f src := by simp only [List.mem_cons]; grind

theorem collaboration (d : Device) : CollaborationSpec (model d) := by
  constructor
  · intro s a k b src _ up live run; exact enabled ⟨up,live,run,a,k,rfl⟩
  · rintro s e t r b _ ⟨_,rfl⟩; exact taggedCons _ _ _
  · intro s a _ up core; let w : Actor := ⟨highest s + 1⟩
    exact ⟨w,fun h => Nat.not_succ_le_self _ (maxWorker h),enabled ⟨up,core,Nat.lt_succ_self _⟩⟩
  · rintro s a w t _ ⟨⟨_,core,gt⟩,rfl⟩; exact ⟨fun eq => by subst w; exact (Nat.not_lt_of_ge (maxCore core)) gt,List.Mem.head _⟩
  · intro s p k w b src _ up live run worker fresh; exact enabled ⟨up,live,run,⟨k,rfl⟩,worker,fresh⟩
  · rintro s p r w b src t rs ⟨⟨_,_,_,hk,hw,hf⟩,rfl⟩
    have empty : job s r = none := by simpa [original] using hf
    have hj := newJob (e := .delegate p r w b src) rfl empty
    refine ⟨hk,hw,congrArg (Option.map Job.actor) hj,congrArg (Option.map Job.input) hj,
      Or.inr ⟨congrArg (Option.map Job.actor) hj,congrArg (Option.map Job.input) hj⟩,newPhase rs rfl empty⟩
  · rintro s a t r _ ⟨_,rfl⟩ _; simp [model,phase,job,directory,birth,phaseChange,served]; rfl
  · intro s r w b _ up live assigned; exact enabled ⟨up,live,assigned⟩
  · rintro s r w b t _ ⟨⟨_,_,ass⟩,rfl⟩; refine ⟨ass,.inl (.head _),?_⟩
    intro w' r' b' now old
    change inbox _ _ _ _ at now; change ¬ inbox _ _ _ _ at old
    simp [inbox,List.mem_cons,assigned,original,job,directory,birth] at now old
    grind
  · intro s r dest n src _ up live run hd; exact enabled ⟨up,live,run,hd⟩
  · rintro s r dest n src t _ ⟨g,_⟩; exact g.2.2.2
  · rintro s e t r dest n _ ⟨_,rfl⟩; exact taggedCons _ _ _

end DL.Runtime
