import DL.AgentReadOutbox

namespace DL.AgentDispatchOutbox

open AgentRouting

inductive Result where
  | delegated (child : Request)
  | rejected
  deriving DecidableEq

structure State where
  inbox : AgentReadOutbox.State
  history : Runtime.State
  results : ActionKey → Option Result

def claim (s : State) (core : Actor) : Option ActionRow := do
  let row ← AgentReadOutbox.head s.inbox core
  match row.decision with
  | .delegate .. => some row
  | _ => none

inductive Dispatch where
  | wait | reject | apply (fact : DL.Event)

/-- A live parent without an owning turn can regain it after restart or a
    wait. Do not consume that row. A wrong session, duplicate child, missing
    or dead parent, or invalid Worker/goal has no such continuation. -/
noncomputable def inspect (dev : Runtime.Device) (d : Thread.Directory) (history : Runtime.State)
    (core : Actor) (child : Request) (worker : Actor) (goal : String) : Dispatch := by
  classical
  exact if child.core != core || !Thread.belongs d core worker || goal.isEmpty || (Runtime.job history child).isSome then .reject
    else match child with
    | .root .. => .reject
    | .child parent _ =>
      if Runtime.assigned history parent ≠ some core || ¬ Runtime.live history parent then .reject
      else match delegation history child worker goal with
      | none => .wait
      | some fact => if Runtime.Guard dev history fact then .apply fact else .wait

def mark (s : State) (key : ActionKey) (result : Result) (history : Runtime.State) : State :=
  ⟨{ s.inbox with rows := s.inbox.rows.map (fun row =>
      if row.key = key then {row with state := .settled} else row) },
    history, Thread.put s.results key (some result)⟩

noncomputable def stage (dev : Runtime.Device) (d : Thread.Directory) (s : State)
    (generation captured : Nat) (key : ActionKey) : Option State := do
  if !Thread.mayWrite d key.core || generation != captured || !Runtime.online s.history then none else
  let row ← claim s key.core
  if row.key != key then none else
  match row.decision with
  | .delegate child worker goal =>
    match inspect dev d s.history key.core child worker goal with
    | .wait => none
    | .reject => some (mark s key .rejected s.history)
    | .apply fact => some (mark s key (.delegated child) (fact :: s.history))
  | _ => none

/-- Only publish the staged fact/feed, action and receipt image on success
    of the single-writer SQLite transaction. No remote issue is involved. -/
def install (s : State) (next : Option State) (committed : Bool) : State :=
  if committed then next.getD s else s

/-- Observations of a single SQLite writer, with no intervening writer after
    the transaction. The staged image covers Actor facts and their feed
    references, the outbox stage, and the result ledger. -/
structure SQLitePort where
  observed : State → State → Bool → State → Prop

structure SQLiteAssumptions (p : SQLitePort) : Prop where
  atomicVisibility : ∀ before staged committed visible,
    p.observed before staged committed visible → visible = install before (some staged) committed

structure Contract : Prop where
  ordered : ∀ s core row, claim s core = some row →
    ∃ pre post, s.inbox.rows = pre ++ row :: post ∧ row.key.core = core ∧ row.state = .pending ∧
      ∀ prior ∈ pre, AgentReadOutbox.pendingFor core prior = false
  stale : ∀ dev d s generation captured key, generation ≠ captured → stage dev d s generation captured key = none
  atomic : ∀ dev d s gen captured key out, stage dev d s gen captured key = some out →
    install s (some out) false = s ∧ install s (some out) true = out ∧
    (∀ row ∈ out.inbox.rows, row.key = key → row.state = .settled) ∧
    (∀ other, other ≠ key → out.results other = s.results other) ∧
    ( (out.results key = some .rejected ∧ out.history = s.history) ∨
      ∃ parent child worker goal body src,
        out.results key = some (.delegated child) ∧ child.core = key.core ∧
        Thread.belongs d key.core worker = true ∧
        (∃ row, claim s key.core = some row ∧ row.key = key ∧ row.decision = .delegate child worker goal) ∧
        delegation s.history child worker goal = some (.delegate parent child worker body src) ∧
        Runtime.Guard dev s.history (.delegate parent child worker body src) ∧
        out.history = .delegate parent child worker body src :: s.history )

private theorem inspection {dev d history core child worker goal fact}
    (h : inspect dev d history core child worker goal = .apply fact) :
    child.core = core ∧ Thread.belongs d core worker = true ∧
    delegation history child worker goal = some fact ∧ Runtime.Guard dev history fact := by
  classical
  unfold inspect at h
  split at h <;> try contradiction
  rename_i permit
  have same : child.core = core := by by_cases eq : child.core = core <;> simp_all
  have belongs : Thread.belongs d core worker = true := by
    cases b : Thread.belongs d core worker <;> simp_all
  cases child with
  | root => cases h
  | child p i =>
    change (if Runtime.assigned history p ≠ some core || ¬ Runtime.live history p then Dispatch.reject
      else match delegation history (.child p i) worker goal with
      | none => Dispatch.wait
      | some event => if Runtime.Guard dev history event then Dispatch.apply event else Dispatch.wait) = Dispatch.apply fact at h
    split at h <;> try contradiction
    cases found : delegation history (.child p i) worker goal with
    | none => simp [found] at h
    | some event =>
      by_cases guard : Runtime.Guard dev history event
      · simp [found, guard] at h
        subst fact
        exact ⟨same, belongs, rfl, guard⟩
      · simp [found, guard] at h

private theorem delegateShape {history child worker goal fact}
    (h : delegation history child worker goal = some fact) :
    ∃ parent body src, fact = .delegate parent child worker body src := by
  cases child with
  | root => simp [delegation] at h
  | child p i =>
    cases job : Runtime.job history p <;> cases turn : Runtime.owningTurn history p <;>
      simp [delegation, job, turn] at h
    exact ⟨p, _, _, h.2.symm⟩

private theorem markFacts (s : State) (key : ActionKey) (r : Result) (h : Runtime.State) :
    let out := mark s key r h
    (∀ row ∈ out.inbox.rows, row.key = key → row.state = .settled) ∧
    (∀ other, other ≠ key → out.results other = s.results other) ∧ out.results key = some r := by
  refine ⟨?_, by intro other ne; simp [mark, Thread.put, ne], by simp [mark, Thread.put]⟩
  intro row mem same
  obtain ⟨before, _, rfl⟩ := List.mem_map.mp mem
  by_cases eq : before.key = key <;> simp_all

theorem verified : Contract := by
  constructor
  · intro s core row h
    cases head : AgentReadOutbox.head s.inbox core with
    | none => simp [claim, head] at h
    | some found =>
      cases decision : found.decision <;> simp [claim, head, decision] at h
      subst row
      obtain ⟨pre, post, ordered, yes, prior⟩ := AgentReadOutbox.first (AgentReadOutbox.pendingFor core) head
      simp [AgentReadOutbox.pendingFor, Bool.and_eq_true] at yes
      exact ⟨pre, post, ordered, yes.1, yes.2, prior⟩
  · intro dev d s gen capture key no; simp [stage, no]
  · intro dev d s gen capture key out h
    unfold stage at h
    split at h <;> try contradiction
    cases selected : claim s key.core with
    | none => simp [selected] at h
    | some row =>
      by_cases same : row.key = key
      · cases decision : row.decision <;> simp [selected, same, decision] at h
        rename_i child worker goal
        cases checked : inspect dev d s.history key.core child worker goal with
        | wait => simp [checked] at h
        | reject =>
          simp [checked] at h; subst out
          obtain ⟨rows, other, result⟩ := markFacts s key .rejected s.history
          exact ⟨rfl, rfl, rows, other, .inl ⟨result, rfl⟩⟩
        | apply fact =>
          simp [checked] at h; subst out
          obtain ⟨scope, workerScope, build, guard⟩ := inspection checked
          obtain ⟨parent, body, src, rfl⟩ := delegateShape build
          obtain ⟨rows, other, result⟩ := markFacts s key (.delegated child) _
          exact ⟨rfl, rfl, rows, other, .inr ⟨parent, child, worker, goal, body, src,
            result, scope, workerScope, ⟨row, rfl, same, decision⟩, build, guard, rfl⟩⟩
      · simp [selected, same] at h

theorem visibleSettlement {p : SQLitePort} (laws : SQLiteAssumptions p)
    {dev d s gen captured key out ok shown}
    (staged : stage dev d s gen captured key = some out) (seen : p.observed s out ok shown) :
    (ok = false → shown = s) ∧ (ok = true → shown = out) := by
  have visible := laws.atomicVisibility s out ok shown seen
  obtain ⟨rollback, commit, _⟩ := verified.atomic _ _ _ _ _ _ _ staged
  constructor <;> intro status <;> simpa [status, rollback, commit] using visible

end DL.AgentDispatchOutbox
