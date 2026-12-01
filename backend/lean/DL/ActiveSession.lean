import DL.Sessions
import DL.Routing

namespace DL.Runtime.ActiveSession

/-- The session directory is already ordered by increasing Core id. -/
def available (s : State) := (sessions s).filter (fun row => row.status == .active)

/-- Obtaining a Core is a read, except when one ordinary creation is needed. -/
def obtainCore (s : State) : Actor × Option Event :=
  match (available s).head? with
  | some row => (row.core, none)
  | none => let a := Actor.mk (nextSessionId s); (a, some (.newSession a .unbound))

structure Contract (d : Device) : Prop where
  reuse : ∀ s row rows, available s = row :: rows → obtainCore s = (row.core, none) ∧ row.status = .active
  create : ∀ s, Reach (model d) s → online s → available s = [] →
    let a := Actor.mk (nextSessionId s)
    let e := Event.newSession a .unbound
    obtainCore s = (a, some e) ∧ Guard d s e ∧
      session (e :: s) a = some ⟨a, "Session " ++ toString a.id, .unbound, .active⟩

theorem freshStatus {d s} (rs : Reach (model d) s) (a : Actor) (fresh : highest s < a.id) :
    sessionStatus s a = .active := by
  induction rs with
  | init eq => cases eq; rfl
  | @next s e t _ step ih =>
    obtain ⟨g,rfl⟩ := step
    have old : highest s < a.id := by cases e <;> simp_all [highest] <;> omega
    specialize ih old
    cases e <;> try exact ih
    case archiveSession b =>
      have existsB : sessionExists s b := by
        cases h : sessionExists s b <;> simp_all [Guard,session]
      have ne : b ≠ a := by rintro rfl; exact (Nat.not_lt_of_ge (maxCore existsB)) old
      simpa [sessionStatus,ne] using ih
    case restoreSession b =>
      by_cases same : b = a
      · simp [sessionStatus,same]
      · simpa [sessionStatus,same] using ih

theorem verified (d : Device) : Contract d := by
  constructor
  · intro s row rows h
    have mem : row ∈ available s := by simp [h]
    exact ⟨by simp [obtainCore,h], by simpa using (List.mem_filter.mp mem).2⟩
  · intro s rs up empty
    exact ⟨by simp [obtainCore,empty], ⟨up,Nat.lt_succ_self _,trivial⟩,
      (SessionModel.verified.created ..).trans (by rw [freshStatus rs ⟨nextSessionId s⟩ (Nat.lt_succ_self _)])⟩

end DL.Runtime.ActiveSession
