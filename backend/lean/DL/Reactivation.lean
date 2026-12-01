import DL.Execution

namespace DL.Runtime

theorem runReach {d} (x : Run (model d)) (n : Nat) : Reach (model d) (x.state n) := by
  induction n with
  | zero => exact x.first
  | succ n ih => exact .next ih (x.moves n)

/-- A wake occupies a new FIFO position; the job/authority identity never changes.
    Selection uses exactly the same host fairness premise as a first admission. -/
theorem wakeFair {d} (x : Run (model d)) {n r w slot ticket cause}
    (wake : x.event n = .wake r w slot ticket cause) (fair : Fair x) (settle : TurnsSettle x)
    (up : ∀ u ≥ n+1, online (x.state u) = true) :
    phase (x.state (n+1)) r = some (.resumable ticket) ∧
    ∃ k ≥ n+1, x.event k = .tick w ∧ served (x.state k) w = ticket ∧
      active (x.state (k+1)) w = some ⟨w,slot,(x.state k).length⟩ := by
  have move := x.moves n; rw [wake] at move
  obtain ⟨g,next⟩ := move
  obtain ⟨_,_,ticketOf,rfl,_⟩ := g
  obtain ⟨j,hj,parts⟩ := Option.map_eq_some_iff.mp ticketOf
  have actor := congrArg Prod.fst parts
  change j.actor = w at actor
  let t := (directory (x.state n)).tail w
  have le : served (x.state (n+1)) w ≤ t := by rw [next]; simpa [served] using service_le (runReach x n) w
  have lt : t < (directory (x.state (n+1))).tail w := by simp [next,directory,birth,t]
  have fixed (k) (nk : n+1 ≤ k) : t < (directory (x.state k)).tail w ∧ dispatchSlot (x.state k) w t = slot := by
    induction nk with
    | refl => exact ⟨lt,by simp [next,dispatchSlot,t]⟩
    | @step u _ ih =>
      obtain ⟨valid,atNext⟩ := x.moves u
      rw [atNext]; refine ⟨Nat.lt_of_lt_of_le ih.1 (priorTail ..),?_⟩
      cases he : x.event u <;> simp [dispatchSlot,ih.2]
      case wake p a orig pos c =>
        intro eq same; subst a; rw [he] at valid
        have := valid.2.2.2.1; have := ih.1; omega
  obtain ⟨k,nk,selected,atSlot⟩ := fairTicket (j := ⟨j.input,w,t⟩) x le lt fair settle up
  constructor
  · rw [next]; simp [phase,preserved (e := .wake ..) hj,actor,phaseChange,resolvePhase,served]
    exact service_le (runReach x n) w
  · exact ⟨k,nk,selected,atSlot,by rw [(x.moves k).2,selected]; simp [active,atSlot,(fixed k nk).2]⟩

theorem resumeStatus {d s t r w j k} (hj : job s r = some j) (actor : j.actor = w)
    (pending : phase s r = some (.resumable k)) (slot : served s w = k)
    (dispatch : (model d).step s (.tick w) t) : phase t r = some .running := by
  have mark : s.findSome? (fun e => phaseChange e r) = some (.resumable k) := by
    cases hm : s.findSome? (fun e => phaseChange e r) with
    | none => simp [phase,hj,hm] at pending; split at pending <;> contradiction
    | some p => cases p <;> simp_all [phase,resolvePhase] <;> split at pending <;> simp_all
  rw [dispatch.2]; simp [phase,preserved (e := .tick w) hj,show phaseChange (.tick w) r = none from rfl,
    mark,resolvePhase,actor,←slot,served]

def Terminal (p : Phase) := p = .cancelled ∨ ∃ o, p = .finished o

/-- Between wake and service, either this exact wake is still pending or the
    request ended. A replayed signal cannot move it to the back of the queue. -/
theorem wakeRunsOrEnded {d} (x : Run (model d)) {n r w slot ticket cause}
    (wake : x.event n = .wake r w slot ticket cause) (fair : Fair x) (settle : TurnsSettle x)
    (up : ∀ u ≥ n+1, online (x.state u) = true) :
    ∃ k ≥ n+1, x.event k = .tick w ∧ active (x.state (k+1)) w = some ⟨w,slot,(x.state k).length⟩ ∧
      (phase (x.state (k+1)) r = some .running ∨ ∃ p, phase (x.state (k+1)) r = some p ∧ Terminal p) := by
  obtain ⟨_,k,nk,tick,atTicket,held⟩ := wakeFair x wake fair settle up
  obtain ⟨guard,afterWake⟩ := x.moves n
  rw [wake] at guard afterWake
  obtain ⟨j,found,pair⟩ := Option.map_eq_some_iff.mp guard.2.2.1
  have actor : j.actor = w := congrArg Prod.fst pair
  let mark (s : State) := s.findSome? (fun e => phaseChange e r)
  let ok (s : State) := mark s = some (.resumable ticket) ∨ ∃ p, mark s = some p ∧ Terminal p
  have inv (u) (nu : n+1 ≤ u) (uk : u ≤ k) : ok (x.state u) := by
    induction nu with
    | refl => left; simp [mark,afterWake,phaseChange]
    | @step v nv ih =>
      have prior := ih (by omega)
      obtain ⟨g,next⟩ := x.moves v
      have hv := jobLater x (Nat.le_trans (Nat.le_succ n) nv) found
      have le : served (x.state v) w ≤ ticket := atTicket ▸ servedLater x w (by omega : v ≤ k)
      have allowed : phase (x.state v) r = some (.resumable ticket) ∨
          ∃ p, phase (x.state v) r = some p ∧ Terminal p := by
        rcases prior with hm | ⟨p,hm,term⟩ <;> dsimp [mark] at hm
        · exact Or.inl (by simp [phase,hv,hm,actor,resolvePhase,Nat.not_lt_of_ge le])
        · refine Or.inr ⟨p,?_,term⟩; rcases term with rfl | ⟨o,rfl⟩ <;> simp [phase,hv,hm,resolvePhase]
      rw [next]; change ok (x.event v :: x.state v)
      cases h : phaseChange (x.event v) r with
      | none => simpa [ok,mark,h] using prior
      | some p =>
        have terminal : Terminal p := by
          cases he : x.event v <;> rw [he] at g h <;> simp [phaseChange] at h
          case cancel => grind [Terminal]
          case publish p dest notice src => cases notice <;> simp at h; grind [Terminal]
          case waitFor => obtain ⟨rfl,rfl⟩ := h; have := g.2.1; grind [Terminal]
          case wake r' a orig pos c =>
            obtain ⟨rfl,rfl⟩ := h; have permit := g.2.2.2.2
            cases c <;> simp [wakeAllowed] at permit <;> grind [Terminal]
        exact Or.inr ⟨_,by simp [mark,h],terminal⟩
  have valid := inv k nk (Nat.le_refl _)
  refine ⟨k,nk,tick,held,?_⟩
  have hjob := jobLater x (by omega : n ≤ k+1) found
  have next := (x.moves k).2; rw [tick] at next
  rcases valid with hm | ⟨p,hm,term⟩ <;> dsimp [mark] at hm
  · left; rw [next] at hjob ⊢; simp [phase,hjob,show phaseChange (.tick w) r = none from rfl,
      hm,actor,resolvePhase,←atTicket,served]
  · right; rw [next] at hjob ⊢; refine ⟨p,?_,term⟩; rcases term with rfl | ⟨o,rfl⟩ <;>
      simp [phase,hjob,show phaseChange (.tick w) r = none from rfl,hm,resolvePhase]

structure ReactivationSpec (d : Device) : Prop where
  enqueue : ∀ s r j cause, online s → job s r = some j → wakeAllowed d s r cause →
    Enabled (model d) s (.wake r j.actor j.slot ((directory s).tail j.actor) cause)
  authentic : ∀ s t r w k ticket src why,
    (model d).step s (.wake r w k ticket (.signal src why)) t →
    lastWait s r = some (src,why) ∧ d.satisfied r src why
  fair : ∀ (x : Run (model d)) n r w k ticket cause, x.event n = .wake r w k ticket cause →
    Fair x → TurnsSettle x → (∀ u ≥ n+1, online (x.state u) = true) →
    phase (x.state (n+1)) r = some (.resumable ticket) ∧
    ∃ u ≥ n+1, x.event u = .tick w ∧ served (x.state u) w = ticket ∧
      active (x.state (u+1)) w = some ⟨w,k,(x.state u).length⟩
  card : ∀ s t r w j k, job s r = some j → j.actor = w → phase s r = some (.resumable k) →
    served s w = k → (model d).step s (.tick w) t → phase t r = some .running
  eventualCard : ∀ (x : Run (model d)) n r w slot ticket cause, x.event n = .wake r w slot ticket cause →
    Fair x → TurnsSettle x → (∀ u ≥ n+1, online (x.state u) = true) →
    ∃ k ≥ n+1, x.event k = .tick w ∧ active (x.state (k+1)) w = some ⟨w,slot,(x.state k).length⟩ ∧
      (phase (x.state (k+1)) r = some .running ∨ ∃ p, phase (x.state (k+1)) r = some p ∧ Terminal p)

theorem reactivation (d : Device) : ReactivationSpec d := by
  constructor
  · intro s r j cause up hj allowed
    refine enabled ⟨up,?_,by simp [hj],rfl,allowed⟩
    cases cause with
    | interrupted => exact ⟨_,allowed.1,True.intro⟩
    | signal src why => exact ⟨_,allowed.1,True.intro⟩
  · intro s t r w k ticket src why step; exact step.1.2.2.2.2.2
  · intros; apply wakeFair <;> assumption
  · intros; apply resumeStatus <;> assumption
  · intros; apply wakeRunsOrEnded <;> assumption

end DL.Runtime
