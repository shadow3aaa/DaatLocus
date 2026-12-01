import DL.Scenarios

namespace DL.Runtime

theorem neutralPhase {s e r} (birthless : birth e = none) (noMark : phaseChange e r = none)
    (notTick : ∀ a, e ≠ .tick a) : phase (e::s) r = phase s r := by
  cases hj : job s r with
  | some j => exact existingPhase hj noMark (notTick _)
  | none => have same : job (e::s) r = none := by simpa only [job,directory,birthless,bump] using hj
            simp [phase,hj,same]

theorem sticky {d s e t r} (step : (model d).step s e t) (old : phase s r = some .cancelled) :
    phase t r = some .cancelled := by
  obtain ⟨g,rfl⟩ := step
  obtain ⟨j,hj⟩ := phase_has_job old
  have dead : ¬ live s r := by rintro ⟨ph,hp,live⟩; rw [old] at hp; cases hp; exact live
  have marks : s.findSome? (fun e => phaseChange e r) = some .cancelled := by
    cases hm : s.findSome? (fun e => phaseChange e r) with
    | none => simp [phase,hj,hm] at old; split at old <;> contradiction
    | some p => simp [phase,hj,hm] at old; exact congrArg some old
  have noMark : phaseChange e r = none := by
    cases e <;> simp [phaseChange] <;> try (intro eq; subst_vars; simp [Guard,dead,old] at g)
    case publish p dest n src => cases n <;> simp; intro eq; subst_vars; exact dead g.2.1
  simp [phase,preserved (e := e) hj,noMark,marks]

theorem execution (d : Device) : ExecutionSpec (model d) := by
  constructor
  case queuedReady => exact fun _ _ _ h => h
  case runnable => exact fun _ _ _ h => runnable h
  case dispatchable => exact fun _ _ _ _ up idle ready ha => canTick up idle ready ha
  case overlap => exact Scenario.overlap d
  case starts => exact fun _ _ _ _ _ ready ticket step => dispatchHead ready ticket step
  case progress => exact fairExit
  case status => intros; rfl
  case intent => exact fun _ _ _ h => enabled h
  case intentOnly =>
    rintro s r t _ ⟨_,rfl⟩
    exact ⟨by simp [model,intent],neutralPhase rfl rfl (by simp)⟩
  case cancel => exact fun _ _ _ hl hi up => enabled ⟨up,hl,hi⟩
  case commitGate => rintro s r t _ ⟨⟨up,_,i⟩,_⟩; exact ⟨up,i⟩
  case ack => exact fun _ _ _ h => enabled h
  case ackTruth => exact fun _ _ _ _ h => h.1
  case cancelled =>
    rintro s r t _ ⟨⟨_,⟨ph,hp,_⟩,_⟩,rfl⟩
    obtain ⟨j,hj⟩ := phase_has_job hp
    refine ⟨?_,fun q hq => neutralPhase rfl (by simp [phaseChange,hq]) (by simp)⟩
    simp [model,phase,preserved (e := .cancel r) hj,show phaseChange (.cancel r) r = some .cancelled by simp [phaseChange]]
  case staysCancelled => exact fun _ _ _ _ _ => sticky
  case register => intro s c w _ ha hw hl prop reg up auth; exact enabled ⟨up,hl,⟨w,ha,hw⟩,prop,reg,auth⟩
  case registerOnce => rintro s c t _ ⟨g,rfl⟩; exact ⟨g.2.2.2.2.1,.head _,by simp [model,permit]⟩
  case execute => intro s c w _ ha hw hl prop send ni av auth; exact enabled ⟨hl,⟨w,ha,hw⟩,prop,send,ni,av,auth⟩
  case permitted => rintro s c t _ ⟨⟨hl,access,prop,_,ni,_,auth⟩,_⟩; exact ⟨hl,prop,auth,ni,access⟩
  case noImplicitGrant => rintro s e t c _ ⟨_,rfl⟩ ne; simp [model,ne]
  case proposal => rintro s e t c _ ⟨_,rfl⟩; exact taggedCons _ _ _
  case canPropose => exact fun _ _ _ _ up hl run => enabled ⟨up,hl,run⟩
  case canRecord => exact fun _ _ _ _ up sent receipt fresh => enabled ⟨up,sent,receipt,fresh⟩
  case dedup => exact fun _ _ _ _ old => ⟨enabled old,fun ⟨_,g,_⟩ => g.2.2.2 old⟩
  case evidence => exact fun _ _ _ _ _ step => ⟨step.1.2.1,step.1.2.2.1⟩
  case issues => rintro s e t c _ ⟨_,rfl⟩; change _ ∈ _ :: _ ↔ _ ∈ _ ∨ _; rw [List.mem_cons]; grind
  case outcomes => rintro s e t c o _ ⟨_,rfl⟩; change _ ∈ _ :: _ ↔ _ ∈ _ ∨ _; rw [List.mem_cons]; grind
  case cleanLedger => rintro s h c; cases h; simp [model]
  case restart => exact fun _ _ => enabled True.intro
  case recover =>
    rintro s t _ ⟨_,rfl⟩ r
    exact ⟨rfl,rfl,neutralPhase rfl rfl (by simp),fun w b => by simp [model,inbox] ; rfl⟩

/-- Observable uncertainty depends only on the durable register and receipt. An
    actual send and a crash before send are deliberately indistinguishable here. -/
def Unknown (s : State) (c : Call) := .registerCall c ∈ s ∧ ∀ o, .receive c o ∉ s

theorem crashWindow {d s c} (pending : Unknown s c) :
    Unknown (.restart::s) c ∧ ¬ Enabled (model d) (.restart::s) (.issue c) ∧
    ¬ Enabled (model d) (.restart::s) (.registerCall c) ∧
    (Event.issue c ∈ s → online s → ∀ o, d.receipt c = some o → ∃ t,
      (model d).step (.restart::s) (.deviceReply c o) t ∧ Enabled (model d) t (.receive c o)) := by
  refine ⟨⟨.tail _ pending.1,fun o => by simpa using pending.2 o⟩,?_,?_,?_⟩
  · rintro ⟨_,⟨_,_,_,send,_⟩,_⟩; contradiction
  · rintro ⟨_,⟨_,_,_,_,fresh,_⟩,_⟩; exact fresh (.tail _ pending.1)
  · intro sent up o receipt
    exact ⟨_,⟨⟨.tail _ sent,receipt⟩,rfl⟩,enabled ⟨up,.tail _ (.tail _ sent),by simp [arrived],by simpa using pending.2 o⟩⟩

theorem sameSlot {s src r q} (hr : (job s r).map (fun j => (j.actor,j.slot)) = some (src : Turn).actorSlot)
    (hq : (job s q).map (fun j => (j.actor,j.slot)) = some src.actorSlot) : r = q := by
  obtain ⟨j,hj,jk⟩ := Option.map_eq_some_iff.mp hr
  obtain ⟨k,hk,kk⟩ := Option.map_eq_some_iff.mp hq
  have eq := jk.trans kk.symm
  exact serialTicket hj hk (congrArg Prod.fst eq) (congrArg Prod.snd eq)

theorem turns (d : Device) : TurnSpec (model d) := by
  constructor
  · rintro s w src busy ⟨_,g,_⟩; cases busy.symm.trans g.2.2
  · intro s src r q hr hq; exact sameSlot (src := src) hr.2 hq.2
  · rintro s e t src r ⟨g,_⟩ hb
    cases e <;> simp [Event.callback] at hb <;> obtain ⟨rfl,rfl⟩ := hb
    case reply => exact g.2.2.1
    case delegate => exact g.2.2.1
    case waitFor => exact g.2.2
    case publish => exact g.2.2.1
    case propose => exact g.2.2
  · intro s src held; exact enabled held

theorem features (d : Device) : FeatureSpec (model d) := ⟨admission d,collaboration d,execution d,turns d⟩

end DL.Runtime
