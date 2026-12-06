import DL.AgentNativeNote
import DL.AgentPermission

namespace DL.AgentNativePermission

open AgentNativeNote (Ticket Correlation validId)
open AgentPermission (State Application Scope Grant)
open AgentTool (Owner)
open AgentMcp.WorkerNative (ProviderBinding)

def alias : String := "request_write_access"

structure Input where
  path : String
  sessionId : Option String
  reason : String
  deriving DecidableEq

def scope (i : Input) : Option Scope :=
  match i.sessionId with
  | none => if i.path.isEmpty then none else some ⟨.path i.path⟩
  | some _ => none

structure Row where
  request : Request
  worker : Actor
  application : Nat
  arguments : Input
  correlation : Correlation

/-- A committed application and its correlation share the same writer commit.
    The only accepted scope is the one decoded from the original arguments. -/
noncomputable def stage (fg : Bool) (g : Nat) (conflict quiet committed : Bool)
    (live : Owner → Bool) (ceiling : Grant → Bool) (s : State)
    (t : Ticket) (i : Input) (c : Correlation) : Option (State × Row) := do
  if conflict || quiet || !committed || !validId c.callId then none else
  let derived ← scope i
  let (out,a) ← AgentPermission.requestFromTurn fg g t.generation live ceiling s t.request t.turn derived i.reason
  some (out,⟨t.request,t.turn.actor,a.id,i,c⟩)

structure Receipt where
  correlation : Correlation
  arguments : Input
  application : Nat
  deriving DecidableEq

/-- The receipt attests only submission, not a verdict. Review state is not
    an input. A changed Provider binding receives no acknowledgement call. -/
def receipt (r : Request) (w : Actor) (binding : ProviderBinding) (row : Row) : Option Receipt :=
  if row.request == r && row.worker == w && AgentMcp.WorkerNative.nativeHistory row.correlation.binding binding then
    some ⟨row.correlation,row.arguments,row.application⟩ else none

def waitReason : String := "permission-review"

def waitFacts (r : Request) (t : Turn) : List Event := [.waitFor r waitReason t, .endTurn t]

inductive ReviewContinuation where
  | wait | resume (approved : Bool)
  deriving DecidableEq

/-- Review is keyed to the exact application of this request and Worker.
    A verdict resumes inference; it never schedules the requested command. -/
def afterReview (exactApplication : Bool) (verdict : Option Bool) : ReviewContinuation :=
  if exactApplication then verdict.elim .wait .resume else .wait

/-- Distinct scopes may be requested on a later owned turn. Only the newest
    application's verdict can resume the current wait; earlier verdicts are
    receipts for inference, not a signal to release a newer review. -/
def latestReview (chronological : List (Option Bool)) : ReviewContinuation :=
  afterReview true (chronological.getLast?.join)

structure Contract : Prop where
  installed : ∀ fg g conflict quiet ok live cap s t i c out row,
    stage fg g conflict quiet ok live cap s t i c = some (out,row) →
    ok = true ∧ g = t.generation ∧ Runtime.owns s.history t.turn t.request ∧
    row.request = t.request ∧ row.worker = t.turn.actor ∧ row.correlation = c ∧ row.arguments = i ∧
    out.history = s.history ∧ out.granted = s.granted ∧
    ∃ a derived, scope i = some derived ∧ row.application = a.id ∧
      a.grant = AgentPermission.grant ⟨t.request.core,t.turn.actor⟩ derived ∧
      a.reason = i.reason ∧ out.pending = a :: s.pending
  noConflict : ∀ fg g quiet ok live cap s t i c, stage fg g true quiet ok live cap s t i c = none
  correlated : ∀ r w b row got, receipt r w b row = some got →
    row.request = r ∧ row.worker = w ∧ row.correlation.binding = b ∧
    got = ⟨row.correlation,row.arguments,row.application⟩
  reviewOnly : ∀ exactApplication verdict approved, afterReview exactApplication verdict = .resume approved →
    exactApplication = true ∧ verdict = some approved
  noDispatch : ∀ r t call, .issue call ∉ waitFacts r t
  olderVerdictCannotWake : ∀ rows, latestReview (rows ++ [none]) = .wait

theorem verified : Contract := by
  constructor
  · intro fg g conflict quiet ok live cap s t i c out row h
    unfold stage at h
    split at h <;> try contradiction
    rename_i admitted
    cases derived : scope i with
    | none => simp [derived] at h
    | some derivedScope =>
      cases reg : AgentPermission.requestFromTurn fg g t.generation live cap s t.request t.turn derivedScope i.reason with
      | none => simp [derived, reg, bind, Option.bind] at h
      | some pair =>
        obtain ⟨next,a⟩ := pair
        simp [derived,reg,bind,Option.bind] at h
        obtain ⟨rfl,rfl⟩ := h
        have bound := AgentPermission.requestTurnBound reg
        have ok' : ok = true := by cases ok <;> simp_all
        refine ⟨ok',bound.1,bound.2.1,rfl,rfl,rfl,rfl,?_⟩
        have reg' : AgentPermission.request live cap s ⟨t.request.core,t.turn.actor⟩ derivedScope i.reason = some (next,a) := by
          unfold AgentPermission.requestFromTurn at reg
          split at reg <;> try contradiction
          cases eq : t.request <;> simp [eq] at reg
          exact reg.2
        have exactScope := AgentPermission.verified.requestExact _ _ _ _ _ _ _ _ reg'
        refine ⟨exactScope.2.2.2.1,exactScope.2.2.2.2,a,derivedScope,rfl,rfl,exactScope.1,exactScope.2.1,?_⟩
        dsimp [AgentPermission.request] at reg'
        split at reg' <;> simp at reg'
        rw [← reg'.1, ← reg'.2]
  · intros; simp [stage]
  · intro r w b row got h
    simp [receipt, AgentMcp.WorkerNative.nativeHistory, Bool.and_eq_true, beq_iff_eq] at h
    exact ⟨h.1.1.1,h.1.1.2,h.1.2.2,h.2.symm⟩
  · intro exactApplication verdict approved h
    cases exactApplication <;> cases verdict <;> simp_all [afterReview]
  · intros; simp [waitFacts]
  · intros; simp [latestReview, afterReview]

end DL.AgentNativePermission
