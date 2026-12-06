import DL.AgentPump
import DL.AgentNativeParallel

namespace DL.AgentRouterNative

open AgentRouting (Router Batch interrupt)
open AgentPump (Ticket Plan Pending CommitPlan ApplyPlan ownsCore current stage)
open AgentNativeNote (Correlation validId)
open AgentNativeDelegate (Brief)

def alias : String := "route_workers"

/-- The fan-out part of the conversation Router's catalog. The
    Provider supplies goals, not a Session, Actor, request, or batch field. -/
def catalog : List String := [alias]

def decode (name : String) (args : AgentTool.Value) (id : String) : Option (List Brief) :=
  AgentNativeDelegate.decode name alias (fun goals => (Plan.fanOut goals).valid) args id

structure Decision where
  goals : List String
  correlation : Correlation

structure Installed where
  item : Pending
  correlation : Correlation

inductive Commit (dir : Thread.Directory) (h : Runtime.State) (s : Router) (queue : List Pending)
    (generation : Nat) (t : Ticket) (decision : Decision) : Bool → Router → List Pending → Option Installed → Prop where
  | aborted : Commit dir h s queue generation t decision false s queue none
  | installed : ownsCore dir h t.request t.source →
    CommitPlan dir h s queue generation t (.fanOut decision.goals) true out pending →
    Commit dir h s queue generation t decision true out pending
      (some ⟨⟨t.request,t.epoch,.fanOut decision.goals⟩,decision.correlation⟩)

/-- Each settled native dispatch is presented as a native pair, with linked
    children read from the committed dispatch in goal order.
    No native-linked outcome is also included as ordinary child context. -/
def ordinaryChildren (native children : List Request) : List Request :=
  children.filter (!native.contains ·)

theorem nativeChildNotOrdinary {native children : List Request} {child : Request}
    (linked : child ∈ native) : child ∉ ordinaryChildren native children := by
  simp [ordinaryChildren, linked]

structure Report where
  request : Request
  correlation : Correlation
  children : List Request

def receipt (row : Report) (request : Request) (phase : Request → Option Phase) :=
  if row.request == request then (AgentNativeParallel.join phase row.children).map (row.correlation, ·)
  else none

def receipts (rows : List Report) (request : Request) (phase : Request → Option Phase) :=
  rows.filterMap fun row => receipt row request phase

theorem includesSettled {rows r phase row result} (known : row ∈ rows)
    (settled : receipt row r phase = some result) : result ∈ receipts rows r phase := by
  exact List.mem_filterMap.mpr ⟨row, known, settled⟩

structure Contract : Prop where
  closedPlan : ∀ name args id tasks, decode name args id = some tasks →
    name ∈ catalog ∧ (Plan.fanOut (tasks.map Brief.goal)).valid = true ∧ validId id = true
  stale : ∀ dir h s q g t d out pending row,
    (t.epoch ≠ s.epoch ∨ t.generation ≠ g) → ¬ Commit dir h s q g t d true out pending row
  preempted : ∀ dir h s q g t d event out pending row,
    t.epoch = s.epoch → ¬ Commit dir h (interrupt s event) q g t d true out pending row
  atomic : ∀ dir h s q g t d ok out pending row,
    Commit dir h s q g t d ok out pending row →
    if ok then ownsCore dir h t.request t.source ∧ current s g t = true ∧
      pending = q ++ [⟨t.request,t.epoch,.fanOut d.goals⟩] ∧
      row = some ⟨⟨t.request,t.epoch,.fanOut d.goals⟩,d.correlation⟩ ∧
      ∃ b, s.active = some b ∧ out = { s with
        active := none
        committed := (b.epoch, b.events.map AgentRouting.Event.id) :: s.committed }
    else out = s ∧ pending = q ∧ row = none
  localOnly : ∀ dev dir g c h queue out pending, Reach (Runtime.model dev) h →
    ApplyPlan dev dir g c h queue true out pending → ∀ e ∈ out, e ∉ h → ∀ call, e ≠ .issue call
  scopedReceipt : ∀ row r phase correlation results, receipt row r phase = some (correlation,results) →
    r = row.request ∧ correlation = row.correlation ∧ AgentNativeParallel.join phase row.children = some results
  allSettled : ∀ rows r phase row result, row ∈ rows → receipt row r phase = some result →
    result ∈ receipts rows r phase

theorem verified : Contract := by
  constructor
  · intro name args id goals h
    obtain ⟨name, valid, id⟩ := AgentNativeDelegate.decodeBound h
    exact ⟨by simp [catalog,name],valid,id⟩
  · intro dir h s q g t d out pending row bad step
    cases step with
    | installed _ commit =>
      cases commit with
      | aborted badCommit => contradiction
      | installed _ _ _ staged => rw [AgentPump.verified.stale _ _ _ _ bad] at staged; contradiction
  · intro dir h s q g t d event out pending row old step
    cases step with
    | installed _ commit =>
      cases commit with
      | aborted badCommit => contradiction
      | installed _ _ _ staged => rw [AgentPump.verified.preempted _ _ _ _ _ old] at staged; contradiction
  · intro dir h s q g t d ok out pending row step
    cases step with
    | aborted => simp
    | installed own commit =>
      have hplan := AgentPump.verified.atomicPlan _ _ _ _ _ _ _ _ _ _ commit
      simp only [ite_true] at hplan ⊢
      exact ⟨own,hplan.1,hplan.2.1,True.intro,hplan.2.2⟩
  · intro dev dir g c h queue out pending reach applied
    have hstep := AgentPump.verified.atomicApply _ _ _ _ _ _ _ _ _ reach applied
    simp only [ite_true] at hstep
    exact hstep.2.2.1
  · intro row r phase correlation results h
    unfold receipt at h
    split at h <;> try contradiction
    rename_i same
    cases joined : AgentNativeParallel.join phase row.children with
    | none => simp [joined] at h
    | some vals =>
      simp [joined] at h
      obtain ⟨rfl,rfl⟩ := h
      exact ⟨(beq_iff_eq.mp same).symm,rfl,rfl⟩
  · intros; apply includesSettled <;> assumption

end DL.AgentRouterNative
