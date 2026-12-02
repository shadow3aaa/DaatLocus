import DL.AgentNativeNote

namespace DL.AgentNativeDelegate

open AgentNativeNote (Ticket Correlation validId)

def alias : String := "dl_delegate"
def maxGoalBytes : Nat := 16384
def maxPerRequest : Nat := 8

def decode (name : String) (args : AgentTool.Value) (id : String) : Option String :=
  match args with
  | .object [("goal", .text goal)] =>
    if name == alias && Thread.fits maxGoalBytes goal && validId id then some goal else none
  | _ => none

def eligible (t : Ticket) (generation used : Nat) (owned background duplicate : Bool) : Bool :=
  generation == t.generation && owned && !background && !duplicate && used < maxPerRequest &&
    AgentMcp.WorkerNative.child t.request

def facts (t : Ticket) (worker : Actor) (key : Nat) (body : Body) (goal : String) : List DL.Event :=
  [.spawn t.request.core worker, .delegate t.request (.child t.request key) worker {body with text := goal} t.turn,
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
  closedInput : ∀ name args id goal, decode name args id = some goal →
    name = alias ∧ args = .object [("goal", .text goal)] ∧ Thread.fits maxGoalBytes goal = true ∧ validId id = true
  currentOnly : ∀ t generation used owned bg dup, eligible t generation used owned bg dup = true →
    generation = t.generation ∧ owned = true ∧ bg = false ∧ dup = false ∧ used < maxPerRequest ∧
    AgentMcp.WorkerNative.child t.request = true
  atomic : ∀ dev h t goal correlation allowed ok after row,
    Commit dev h t goal correlation allowed ok after (some row) → allowed = true ∧ ok = true ∧
      ∃ worker key job, row = ⟨t.request,t.turn,.child t.request key,goal,correlation⟩ ∧
        Runtime.job h t.request = some job ∧ AgentIdleDispatch.Guarded dev h (facts t worker key job.input goal) after
  onlyCoordination : ∀ t worker key body goal call, .issue call ∉ facts t worker key body goal
  persistedPreventsReplay : ∀ t r correlation g n owns bg,
    r.parent = t.request → r.source.epoch = t.turn.epoch ∨
      (r.source.actor = t.turn.actor ∧ r.correlation = correlation) →
      eligible t g n owns bg (duplicate r t correlation) = false
  sameSession : ∀ dev h t goal correlation allowed ok after row,
    Commit dev h t goal correlation allowed ok after (some row) → row.child.core = t.request.core
  ownResult : ∀ row r w child phase correlation result, receipt row r w child phase = some (correlation,result) →
    row.parent = r ∧ row.source.actor = w ∧ row.child = child ∧ row.correlation = correlation ∧
    phase = (match result with | .finished o => .finished o | .cancelled => .cancelled)

theorem verified : Contract := by
  constructor
  · intro name args id goal h
    unfold decode at h
    split at h
    · simp [Bool.and_eq_true,beq_iff_eq] at h
      obtain ⟨⟨⟨name, text⟩, id⟩, rfl⟩ := h
      exact ⟨name,rfl,text,id⟩
    · contradiction
  · intro t generation used owned bg dup h
    simpa [eligible, Bool.and_eq_true, beq_iff_eq, and_assoc] using h
  · intro dev h t goal correlation allowed ok after row step
    cases step with
    | dispatched a b job guarded => exact ⟨a,b,_,_,_,rfl,job,guarded⟩
  · intros; simp [facts]
  · intro t r correlation g n owns bg parent seen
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
