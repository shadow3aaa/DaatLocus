import DL.AgentNativeDelegate

namespace DL.AgentNativeParallel

open AgentNativeNote (Ticket Correlation validId)
open AgentNativeDelegate (maxGoalBytes)

def alias : String := "dl_delegate_parallel"
def minGoals : Nat := 2
def maxGoals : Nat := 8

def valid (goals : List String) : Bool :=
  minGoals ≤ goals.length && goals.length ≤ maxGoals && goals.all (Thread.fits maxGoalBytes)

def texts : List AgentTool.Value → Option (List String)
  | [] => some []
  | .text goal :: rest => (texts rest).map (goal :: ·)
  | _ => none

def decode (name : String) (args : AgentTool.Value) (id : String) : Option (List String) := do
  match args with
  | .object [("goals", .array items)] =>
    let goals ← texts items
    if name == alias && valid goals && validId id then some goals else none
  | _ => none

structure Assignment where
  worker : Actor
  key : Nat
  goal : String

def children (parent : Request) (plan : List Assignment) : List Request :=
  plan.map fun a => .child parent a.key

def facts (t : Ticket) (body : Body) (plan : List Assignment) : List DL.Event :=
  plan.flatMap (fun a => [.spawn t.request.core a.worker,
    .delegate t.request (.child t.request a.key) a.worker {body with text := a.goal} t.turn]) ++
    [.waitFor t.request "child" t.turn, .endTurn t.turn]

structure Row where
  parent : Request
  source : Turn
  children : List Request
  goals : List String
  correlation : Correlation

inductive Commit (dev : Runtime.Device) (h : Runtime.State) (t : Ticket) (goals : List String)
    (correlation : Correlation) (allowed committed : Bool) : Runtime.State → Option Row → Prop where
  | inert : Commit dev h t goals correlation allowed committed h none
  | installed : allowed = true → committed = true → valid goals = true →
      plan.map Assignment.goal = goals → Runtime.job h t.request = some job →
      AgentIdleDispatch.Guarded dev h (facts t job.input plan) after →
      Commit dev h t goals correlation allowed committed after
        (some ⟨t.request,t.turn,children t.request plan,goals,correlation⟩)

def terminal : Option Phase → Option AgentNativeDelegate.Result
  | some (.finished o) => some (.finished o)
  | some .cancelled => some .cancelled
  | _ => none

def join (phase : Request → Option Phase) : List Request → Option (List (Request × AgentNativeDelegate.Result))
  | [] => some []
  | child :: rest => do
    let result ← terminal (phase child)
    let others ← join phase rest
    some ((child,result) :: others)

def receipt (row : Row) (parent : Request) (worker : Actor) (phase : Request → Option Phase) :
    Option (Correlation × List (Request × AgentNativeDelegate.Result)) :=
  if row.parent == parent && row.source.actor == worker then
    (join phase row.children).map (row.correlation, ·) else none

structure Contract : Prop where
  boundedInput : ∀ name args id goals, decode name args id = some goals →
    name = alias ∧ validId id = true ∧ minGoals ≤ goals.length ∧ goals.length ≤ maxGoals ∧
    ∀ goal ∈ goals, Thread.fits maxGoalBytes goal = true
  atomic : ∀ dev h t goals correlation allowed ok after row,
    Commit dev h t goals correlation allowed ok after (some row) →
    allowed = true ∧ ok = true ∧ valid goals = true ∧
    ∃ plan job, row = ⟨t.request,t.turn,children t.request plan,goals,correlation⟩ ∧
      plan.map Assignment.goal = goals ∧ Runtime.job h t.request = some job ∧
      AgentIdleDispatch.Guarded dev h (facts t job.input plan) after
  sameParent : ∀ parent plan child, child ∈ children parent plan → ∃ key, child = .child parent key
  noIssue : ∀ t body plan call, .issue call ∉ facts t body plan
  ownJoined : ∀ row parent worker phase correlation rows, receipt row parent worker phase = some (correlation,rows) →
    row.parent = parent ∧ row.source.actor = worker ∧ correlation = row.correlation ∧
    rows.map Prod.fst = row.children ∧ ∀ child result, (child,result) ∈ rows → terminal (phase child) = some result
  noPartial : ∀ row parent worker phase child, child ∈ row.children → terminal (phase child) = none →
    receipt row parent worker phase = none

private theorem joined {phase ids rows} (h : join phase ids = some rows) :
    rows.map Prod.fst = ids ∧ ∀ child result, (child,result) ∈ rows → terminal (phase child) = some result := by
  induction ids generalizing rows with
  | nil => simp [join] at h; subst rows; simp
  | cons child rest ih =>
    cases t : terminal (phase child) with
    | none => simp [join,t] at h
    | some result =>
      cases tail : join phase rest with
      | none => simp [join,t,tail] at h
      | some values =>
        simp [join,t,tail] at h
        subst rows
        obtain ⟨ordered, settled⟩ := ih tail
        refine ⟨by simp [ordered], ?_⟩
        intro c r mem
        rcases List.mem_cons.mp mem with eq | old
        · cases eq; exact t
        · exact settled c r old

theorem verified : Contract := by
  constructor
  · intro name args id goals h
    unfold decode at h
    split at h
    · rename_i items
      cases txt : texts items with
      | none => simp [txt] at h
      | some decoded =>
        simp [txt, Bool.and_eq_true,beq_iff_eq] at h
        obtain ⟨⟨⟨name, bounds⟩, id⟩, rfl⟩ := h
        simp [valid, Bool.and_eq_true, List.all_eq_true] at bounds
        exact ⟨name,id,bounds.1.1,bounds.1.2,bounds.2⟩
    · contradiction
  · intro dev h t goals correlation allowed ok after row step
    cases step with
    | installed a b valid goal job guarded => exact ⟨a,b,valid,_,_,rfl,goal,job,guarded⟩
  · intro parent plan child h
    obtain ⟨a,_,rfl⟩ := List.mem_map.mp h
    exact ⟨a.key,rfl⟩
  · intros; simp [facts]
  · intro row parent worker phase correlation rows h
    unfold receipt at h
    split at h <;> try contradiction
    rename_i scope
    simp only [Bool.and_eq_true,beq_iff_eq] at scope
    cases j : join phase row.children with
    | none => simp [j] at h
    | some values =>
      simp [j] at h
      obtain ⟨corr,rfl⟩ := h
      exact ⟨scope.1,scope.2,corr.symm,joined j⟩
  · intro row parent worker phase child member running
    cases out : receipt row parent worker phase with
    | none => rfl
    | some pair =>
      exfalso
      have h := out
      unfold receipt at h
      split at h <;> try contradiction
      cases j : join phase row.children with
      | none => simp [j] at h
      | some values =>
        obtain ⟨ordered, settled⟩ := joined j
        rw [← ordered] at member
        obtain ⟨⟨c,result⟩, inside, eq⟩ := List.mem_map.mp member
        change c = child at eq
        subst c
        have done := settled child result inside
        simp [running] at done

end DL.AgentNativeParallel
