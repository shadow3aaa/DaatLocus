import DL.AgentNativeNote

namespace DL.AgentNativeDelegate

open AgentNativeNote (Ticket Correlation validId)
open AgentTool.NativeInput (items target)

def alias : String := "delegate"
def maxGoals : Nat := 8
def validGoal (goal : String) : Bool := !goal.isEmpty

/-- Historical validation: persisted legacy rows may predate the fan-out cap. -/
def validGoals (goals : List String) : Bool :=
  !goals.isEmpty && goals.all validGoal

/-- New delegation calls admit at most `maxGoals` fresh task-scoped Workers. -/
def admittedGoals (goals : List String) : Bool :=
  validGoals goals && goals.length ≤ maxGoals

structure Brief where
  title : Option String
  goal : String
  deriving DecidableEq

def maxTitleBytes : Nat := 96
def maxTitleChars : Nat := 32

def validTitle (title : String) : Bool :=
  Thread.fits maxTitleBytes title && title.length ≤ maxTitleChars &&
    title.toList.all (fun c => c.toNat ≥ 32 && (c.toNat < 127 || c.toNat ≥ 160) &&
      c.toNat ≠ 0x2028 && c.toNat ≠ 0x2029) && title.toList.any (· != ' ')

def readTitle : Option AgentTool.Value → Option String
  | some (.text title) => if validTitle title then some title else none
  | _ => none

/-- Delegation reads only the fields it understands, without weakening the
    duplicate-key check or the closed input rules of other tools. -/
def dispatchObject := AgentTool.NativeInput.object

def readBrief : AgentTool.Value → Option Brief
  | .text goal => some ⟨none,goal⟩
  | arg => do
    let fields ← dispatchObject arg
    match fields.lookup "goal", fields.lookup "goals" with
    | some (.text goal), none => some ⟨readTitle (fields.lookup "title"),goal⟩
    | _, _ => none

def briefs : List AgentTool.Value → Option (List Brief)
  | [] => some []
  | value :: rest => return (← readBrief value) :: (← briefs rest)

def normalize (args : AgentTool.Value) : Option (List Brief) := do
  let fields ← dispatchObject args
  let value ← target fields
  let tasks ← briefs (items value)
  pure (match tasks with
  | [task] => [{task with title := task.title.orElse (fun _ => readTitle (fields.lookup "title"))}]
  | _ => tasks)

def decode (name expected : String) (valid : List String → Bool) (args : AgentTool.Value)
    (id : String) : Option (List Brief) := do
  let tasks ← normalize args
  if name == expected && valid (tasks.map Brief.goal) && validId id then some tasks else none

theorem scalarEquivalent (goal : String) (title : AgentTool.Value) :
    normalize (.object [("goal", .text goal), ("title", title)]) =
    normalize (.object [("goal", .array [.text goal]), ("title", title)]) := rfl

theorem outerTitleDoesNotGate (values : AgentTool.Value) (title : AgentTool.Value) :
    (normalize (.object [("goal", values), ("title", title)])).map (List.map Brief.goal) =
    (normalize (.object [("goal", values)])).map (List.map Brief.goal) := by
  change (Option.map (List.map Brief.goal) (do
    let tasks ← briefs (items values)
    pure (match tasks with
    | [task] => [{task with title := task.title.orElse (fun _ => readTitle (some title))}]
    | _ => tasks))) = (Option.map (List.map Brief.goal) (do
    let tasks ← briefs (items values)
    pure (match tasks with
    | [task] => [{task with title := task.title.orElse (fun _ => readTitle none)}]
    | _ => tasks)))
  cases h : briefs (items values) with
  | none => rfl
  | some tasks =>
    cases tasks with
    | nil => rfl
    | cons task tail => cases tail <;> rfl

theorem conflictingTargets (goal goals : AgentTool.Value) :
    normalize (.object [("goal", goal), ("goals", goals)]) = none := rfl

theorem conflictingBriefTargets (goal : String) (goals : AgentTool.Value) :
    readBrief (.object [("goal", .text goal), ("goals", goals)]) = none := rfl

theorem duplicateKeysRefused (fields : List (String × AgentTool.Value))
    (duplicate : AgentTool.unique (fields.map Prod.fst) = false) :
    dispatchObject (.object fields) = none := by simp [dispatchObject, AgentTool.NativeInput.object, duplicate]

/-- Once keys are unique, extra fields cannot change either the target or title. -/
def SameDispatchFields (left right : List (String × AgentTool.Value)) : Prop :=
  AgentTool.unique (left.map Prod.fst) = true ∧ AgentTool.unique (right.map Prod.fst) = true ∧
  left.lookup "goal" = right.lookup "goal" ∧ left.lookup "goals" = right.lookup "goals" ∧
  left.lookup "title" = right.lookup "title"

theorem extraBriefFieldsDoNotGate {left right} (same : SameDispatchFields left right) :
    readBrief (.object left) = readBrief (.object right) := by
  obtain ⟨lu, ru, goal, goals, title⟩ := same
  simp [readBrief, dispatchObject, AgentTool.NativeInput.object, lu, ru, goal, goals, title]

theorem extraFieldsDoNotGate {left right} (same : SameDispatchFields left right) :
    normalize (.object left) = normalize (.object right) := by
  obtain ⟨lu, ru, goal, goals, title⟩ := same
  simp [normalize, dispatchObject, AgentTool.NativeInput.object, lu, ru, target, goal, goals, title]

theorem decodeBound {name expected valid args id tasks} (h : decode name expected valid args id = some tasks) :
    name = expected ∧ valid (tasks.map Brief.goal) = true ∧ validId id = true := by
  cases norm : normalize args with
  | none => simp [decode, norm] at h
  | some values =>
    simp [decode, norm, Bool.and_eq_true, beq_iff_eq] at h
    obtain ⟨⟨⟨name, bounds⟩, cid⟩, rfl⟩ := h
    exact ⟨name,bounds,cid⟩

/-- Title rows are presentation metadata, installed alongside exactly the
    children created by the dispatch. They never replace the goal in facts. -/
def titlePairs (children : List Request) (titles : List (Option String)) : List (Request × String) :=
  (children.zip titles).filterMap fun (child, title) => (readTitle (title.map AgentTool.Value.text)).map (child, ·)

def titleRows (children : List Request) (titles : List (Option String)) (committed : Bool) : List (Request × String) :=
  if committed && children.length == titles.length then titlePairs children titles else []

def eligible (t : Ticket) (generation : Nat) (owned background duplicate : Bool) : Bool :=
  generation == t.generation && owned && !background && !duplicate &&
    AgentMcp.WorkerNative.child t.request

def facts (t : Ticket) (worker : Actor) (key : Nat) (body : Body) (goal : String) : List DL.Event :=
   [.spawn t.request.core worker, .delegate t.request (.child t.request key) worker (body.forChild goal) t.turn,
   .waitFor t.request "child" t.turn, .endTurn t.turn]

structure Row where
  parent : Request
  source : Turn
  child : Request
  goal : String
  correlation : Correlation

def duplicate (row : Row) (t : Ticket) (correlation : Correlation) : Bool :=
  row.parent == t.request &&
    (row.source.epoch == t.turn.epoch || (row.source.actor == t.turn.actor && row.correlation == correlation))

inductive Commit (dev : Runtime.Device) (h : Runtime.State) (t : Ticket) (goal : String)
    (correlation : Correlation) (allowed committed : Bool) : Runtime.State → Option Row → Prop where
  | inert : Commit dev h t goal correlation allowed committed h none
  | dispatched : allowed = true → committed = true → Runtime.job h t.request = some job →
      AgentIdleDispatch.Guarded dev h (facts t worker key job.input goal) after →
      Commit dev h t goal correlation allowed committed after (some ⟨t.request,t.turn,.child t.request key,goal,correlation⟩)

inductive Result where
  | finished (o : Outcome) | cancelled
  deriving DecidableEq

def receipt (row : Row) (r : Request) (w : Actor) (child : Request) (phase : Phase) : Option (Correlation × Result) :=
  if row.parent == r && row.source.actor == w && row.child == child then
    match phase with
    | .finished o => some (row.correlation,.finished o)
    | .cancelled => some (row.correlation,.cancelled)
    | _ => none
  else none

structure Contract : Prop where
  normalizedInput : ∀ name expected valid args id tasks, decode name expected valid args id = some tasks →
    name = expected ∧ valid (tasks.map Brief.goal) = true ∧ validId id = true
  extraFieldsIgnored : ∀ left right, SameDispatchFields left right →
    normalize (.object left) = normalize (.object right) ∧
    readBrief (.object left) = readBrief (.object right)
  duplicateKeysRejected : ∀ fields, AgentTool.unique (fields.map Prod.fst) = false →
    dispatchObject (.object fields) = none
  noUncommittedTitles : ∀ children titles, titleRows children titles false = []
  exactTitles : ∀ children titles, children.length = titles.length →
    titleRows children titles true = titlePairs children titles
  noPartialTitles : ∀ children titles, children.length ≠ titles.length → titleRows children titles true = []
  currentOnly : ∀ t generation owned bg dup, eligible t generation owned bg dup = true →
    generation = t.generation ∧ owned = true ∧ bg = false ∧ dup = false ∧
    AgentMcp.WorkerNative.child t.request = true
  atomic : ∀ dev h t goal correlation allowed ok after row,
    Commit dev h t goal correlation allowed ok after (some row) → allowed = true ∧ ok = true ∧
      ∃ worker key job, row = ⟨t.request,t.turn,.child t.request key,goal,correlation⟩ ∧
        Runtime.job h t.request = some job ∧ AgentIdleDispatch.Guarded dev h (facts t worker key job.input goal) after
  onlyCoordination : ∀ t worker key body goal call, .issue call ∉ facts t worker key body goal
  persistedPreventsReplay : ∀ t r correlation g owns bg,
    r.parent = t.request → r.source.epoch = t.turn.epoch ∨
      (r.source.actor = t.turn.actor ∧ r.correlation = correlation) →
      eligible t g owns bg (duplicate r t correlation) = false
  sameSession : ∀ dev h t goal correlation allowed ok after row,
    Commit dev h t goal correlation allowed ok after (some row) → row.child.core = t.request.core
  ownResult : ∀ row r w child phase correlation result, receipt row r w child phase = some (correlation,result) →
    row.parent = r ∧ row.source.actor = w ∧ row.child = child ∧ row.correlation = correlation ∧
    phase = (match result with | .finished o => .finished o | .cancelled => .cancelled)

theorem verified : Contract := by
  constructor
  · intro name expected valid args id tasks h
    exact decodeBound h
  · intro left right same
    exact ⟨extraFieldsDoNotGate same, extraBriefFieldsDoNotGate same⟩
  · exact duplicateKeysRefused
  · intros; rfl
  · intro children titles count
    simp [titleRows, count]
  · intro children titles count
    simp [titleRows, count]
  · intro t generation owned bg dup h
    simpa [eligible, Bool.and_eq_true, beq_iff_eq, and_assoc] using h
  · intro dev h t goal correlation allowed ok after row step
    cases step with
    | dispatched a b job guarded => exact ⟨a,b,_,_,_,rfl,job,guarded⟩
  · intros; simp [facts]
  · intro t r correlation g owns bg parent seen
    rcases seen with epoch | ⟨worker, id⟩ <;> simp [eligible, duplicate, *]
  · intro dev h t goal correlation allowed ok after row step
    cases step
    rfl
  · intro row r w child phase correlation result h
    unfold receipt at h
    split at h
    · rename_i scope
      simp only [Bool.and_eq_true, beq_iff_eq] at scope
      cases phase <;> simp_all
      all_goals rcases h with ⟨rfl,rfl⟩ <;> rfl
    · contradiction

end DL.AgentNativeDelegate
