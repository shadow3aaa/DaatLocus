import DL.AgentDeployment
import DL.AgentIdleDispatch

namespace DL.AgentWatchdog.Recovery

open AgentWatchdog.Production (Scope permitted minStallMs)

def budget : Nat := 1

structure Observation where
  view : AgentWatchdog.Production.View
  turn : Option Turn
  deriving DecidableEq

/-- Volatile evidence captured at dispatch to the Provider transport, cleared
    when the call returns. A queued completion is not a stalled inference. -/
structure Attempt where
  generation : Nat
  turn : Turn
  startedAt : Nat

def age (attempt : Option Attempt) (generation : Nat) (turn : Turn) (now : Nat) : Nat :=
  match attempt with
  | some a => if a.generation == generation && a.turn == turn then now - a.startedAt else 0
  | none => 0

def pureTask (backgroundRoot : Bool) (r : Request) : Bool :=
  match r with
  | .child (.root ..) 0 => backgroundRoot
  | _ => false

inductive Recorded where | none | remind | escalate | requeued
  deriving DecidableEq

/-- An alert-only observer must not spend a recovery capability's budget.
    A prior escalation for this observation can be upgraded, but not repeated. -/
def recordRecovery (previous : Recorded) : Option Recorded :=
  match previous with
  | .none | .escalate => some .requeued
  | _ => none

structure Checks where
  authenticated : Bool
  optedIn : Bool
  available : Bool
  pureWorker : Bool
  unresolved : Bool
  cancelling : Bool
  ageMs : Nat

def eligible (current supplied : Scope) (now expected : Observation) (checks : Checks)
    (used : Nat) (turn : Turn) : Bool :=
  permitted current supplied checks.authenticated && checks.optedIn && checks.available &&
    now == expected && now.view.activity == .running && now.turn == some turn &&
    checks.pureWorker && !checks.unresolved && !checks.cancelling &&
    minStallMs ≤ checks.ageMs && used < budget

/-- Checks and these two facts are inside the same authority transaction.
    Wake preserves the original task and queues it with a new FIFO ticket.
    It does not invoke the Provider or create a tool permit. The existing
    scheduler owns the subsequent Tick. -/
def facts (h : Runtime.State) (r : Request) (t : Turn) : List DL.Event :=
  [.endTurn t, .wake r t.actor t.slot (Runtime.directory h |>.tail t.actor) .interrupted]

structure Journal where
  history : Runtime.State
  used : Nat
  disposition : Recorded

inductive Commit (dev : Runtime.Device) (j : Journal) (current supplied : Scope)
    (now expected : Observation) (checks : Checks) (turn : Turn) (ok : Bool) : Journal → Prop where
  | inert : Commit dev j current supplied now expected checks turn ok j
  | requeue : ok = true → eligible current supplied now expected checks j.used turn = true →
      Runtime.owns j.history turn current.request →
      recordRecovery j.disposition = some .requeued →
      AgentIdleDispatch.Guarded dev j.history (facts j.history current.request turn) out →
      Commit dev j current supplied now expected checks turn ok ⟨out, j.used + 1, .requeued⟩

structure Contract : Prop where
  safety : ∀ current supplied now expected checks used turn,
    eligible current supplied now expected checks used turn = true →
    current = supplied ∧ checks.authenticated = true ∧ checks.optedIn = true ∧ checks.available = true ∧ now = expected ∧
    now.turn = some turn ∧ checks.pureWorker = true ∧ checks.unresolved = false ∧ checks.cancelling = false ∧
    minStallMs ≤ checks.ageMs ∧ used < budget
  inertFailure : ∀ dev j cur supplied now expected checks turn out,
    Commit dev j cur supplied now expected checks turn false out → out = j
  atomic : ∀ dev j cur supplied now expected checks turn ok out,
    Commit dev j cur supplied now expected checks turn ok out → out = j ∨
      ok = true ∧ out.used = j.used + 1 ∧ out.used ≤ budget ∧ out.disposition = .requeued ∧
      AgentIdleDispatch.Guarded dev j.history (facts j.history cur.request turn) out.history
  oldTurnFenced : ∀ dev j cur supplied now expected checks turn ok out,
    Commit dev j cur supplied now expected checks turn ok out → out.used ≠ j.used →
      Runtime.active out.history turn.actor = none
  noIssue : ∀ h r t c, .issue c ∉ facts h r t
  spentAcrossRestart : ∀ current supplied now expected checks turn,
    eligible current supplied now expected checks budget turn = false
  noAttemptNoAge : ∀ g t now, age none g t now = 0
  staleAttemptNoAge : ∀ a g t now, a.generation ≠ g ∨ a.turn ≠ t → age (some a) g t now = 0
  onlyDirectBackgroundChild : ∀ background r, pureTask background r = true →
    background = true ∧ ∃ core key, r = .child (.root core key) 0

theorem verified : Contract := by
  have safe {c s n e x u t} (h : eligible c s n e x u t = true) :
      c = s ∧ x.authenticated = true ∧ x.optedIn = true ∧ x.available = true ∧ n = e ∧
      n.turn = some t ∧ x.pureWorker = true ∧ x.unresolved = false ∧ x.cancelling = false ∧
      minStallMs ≤ x.ageMs ∧ u < budget := by
    simp [eligible, permitted, Bool.and_eq_true, beq_iff_eq, and_assoc] at h
    obtain ⟨auth, same, opt, up, view, _, turn, pure, clear, cancel, age, budget⟩ := h
    exact ⟨same,auth,opt,up,view,turn,pure,clear,cancel,age,budget⟩
  constructor
  · intros; exact safe (by assumption)
  · intro dev j cur supplied now expected checks turn out h
    cases h <;> simp_all
  · intro dev j cur supplied now expected checks turn ok out h
    cases h with
    | inert => exact .inl rfl
    | requeue committed allowed _ _ steps =>
      have left := (safe allowed).2.2.2.2.2.2.2.2.2.2
      exact .inr ⟨committed,rfl,by change j.used + 1 ≤ budget; omega,rfl,steps⟩
  · intro dev j cur supplied now expected checks turn ok out h changed
    cases h with
    | inert => exact False.elim (changed rfl)
    | requeue _ _ _ _ steps =>
      change AgentIdleDispatch.Guarded dev j.history [_,_] _ at steps
      cases steps with
      | next _ rest =>
        cases rest with
        | next _ last =>
          cases last
          simp [Runtime.active]
  · intros; simp [facts]
  · intros; simp [eligible]
  · intros; rfl
  · intro a g t now h
    rcases h with h | h <;> simp [age, beq_iff_eq, h]
  · intro background r h
    cases r with
    | root => contradiction
    | child parent key =>
      cases parent <;> cases key <;> simp_all [pureTask]

end DL.AgentWatchdog.Recovery
