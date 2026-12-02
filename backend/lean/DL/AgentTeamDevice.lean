import DL.AgentTeam
import DL.AgentDeviceDaemon

namespace DL.AgentTeamDevice

open AgentDeviceDaemon
open AgentDeviceDaemon.Scheduling (Grant Journal Resume)
open AgentDeployment.RemoteAuthority (State)

structure Slot where
  scope : AgentTeam.Scope
  member : Nat
  grant : Grant
  deriving DecidableEq

/-- The parent selects an ordinal, not a device or arguments. The captured
    grant already belongs to this parent request and Worker. -/
def select (scope : AgentTeam.Scope) (count member : Nat) (offered : Option Grant) : Option Slot := do
  let grant ← offered
  if 0 < member && member ≤ count && grant.task.request == scope.request && grant.worker == scope.source.actor then
    some ⟨scope, member, grant⟩ else none

/-- The source turn is the *waiting* turn of the Team, not an owning turn
    resurrected for a member. Only this member gets the empty-argument tool. -/
def permits (slot : Slot) (scope : AgentTeam.Scope) (member : Nat)
    (generation captured : Nat) (waiting pending registered : Bool) (approval : Option Grant) : Bool :=
  waiting && pending && !registered && scope == slot.scope && member == slot.member &&
    generation == captured && approval == some slot.grant

def install (s : State) (j : Journal) (slot : Slot) (scope : AgentTeam.Scope) (member generation captured : Nat)
    (waiting pending linked committed : Bool) (selected : Grant) : Journal :=
  if permits slot scope member generation captured waiting pending linked j.approval && committed &&
    selected == slot.grant && selected.authority == s.installed.authority &&
    selected.task.request == scope.request && selected.worker == scope.source.actor && j.row.isNone then
    ⟨none, register s none selected.task, some ⟨selected, scope.source⟩, none⟩ else j

/-- The first tool-enabled profile returns the durable device disposition as
    its member result, without another model call or a synthetic receipt. -/
def outcome (j : Journal) (slot : Slot) (scope : AgentTeam.Scope) (member : Nat) (linked : Bool) : Option Resume :=
  if linked && scope == slot.scope && member == slot.member then
    AgentDeviceDaemon.Scheduling.ready j scope.request scope.source else none

structure Contract : Prop where
  exactParent : ∀ scope count member offered slot, select scope count member offered = some slot →
    0 < member ∧ member ≤ count ∧ offered = some slot.grant ∧ slot.member = member ∧ slot.scope = scope ∧
    slot.grant.task.request = scope.request ∧ slot.grant.worker = scope.source.actor
  settledOrWrongMemberDenied : ∀ slot s m g c w p linked approval,
    (m ≠ slot.member ∨ p = false ∨ linked = true) → permits slot s m g c w p linked approval = false
  atomic : ∀ s j slot scope m g c w p linked ok grant,
    install s j slot scope m g c w p linked ok grant ≠ j →
    permits slot scope m g c w p linked j.approval = true ∧ ok = true ∧ grant = slot.grant ∧
    grant.authority = s.installed.authority ∧ grant.task.request = scope.request ∧ grant.worker = scope.source.actor ∧
    install s j slot scope m g c w p linked ok grant =
      ⟨none, some ⟨grant.task, grant.authority, .registered⟩, some ⟨grant,scope.source⟩, none⟩
  failureInert : ∀ s j slot scope m g c w p linked grant, install s j slot scope m g c w p linked false grant = j
  onlyDurableOutcome : ∀ j slot scope m linked result, outcome j slot scope m linked = some result →
    linked = true ∧ scope = slot.scope ∧ m = slot.member ∧
    AgentDeviceDaemon.Scheduling.ready j scope.request scope.source = some result
  unknownNoIssue : ∀ s row d a ok n now, row.phase = .unknown → issue s d a ok row n now = none

theorem verified : Contract := by
  constructor
  · intro scope count member offered slot h
    cases offered with
    | none => simp [select] at h
    | some grant =>
      simp [select, bind, Option.bind, beq_iff_eq] at h
      obtain ⟨⟨⟨positive, bound⟩, request⟩, worker⟩ := h.1
      rw [← h.2]
      exact ⟨positive,bound,rfl,rfl,rfl,request,worker⟩
  · intro slot s m g c w p linked approval bad
    rcases bad with bad | bad | bad <;> simp [permits, beq_iff_eq,bad]
  · intro s j slot scope m g c w p linked ok grant changed
    unfold install at changed ⊢
    split at changed <;> try contradiction
    rename_i yes
    simp only [yes, ite_true]
    simp only [Bool.and_eq_true, beq_iff_eq] at yes
    obtain ⟨⟨⟨⟨⟨⟨permission,commit⟩, exactGrant⟩,authority⟩,request⟩,worker⟩,_⟩ := yes
    exact ⟨permission,commit,exactGrant,authority,request,worker,by simp [register,authority]⟩
  · intros; simp [install]
  · intro j slot scope m linked result h
    unfold outcome at h
    split at h <;> try contradiction
    rename_i guard
    simp only [Bool.and_eq_true, beq_iff_eq] at guard
    exact ⟨guard.1.1,guard.1.2,guard.2,h⟩
  · intros; simp_all [issue,eligible]

end DL.AgentTeamDevice
