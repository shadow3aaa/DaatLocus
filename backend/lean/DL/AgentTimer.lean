import DL.AgentRouting
import Std.Data.String.ToNat

namespace DL.AgentTimer

open AgentRouting

def batchLimit : Nat := 32
def pollMs : Nat := 1000
def minIntervalMs : Nat := 60000
def maxContentBytes : Nat := 4096

structure Schedule where
  core : Actor
  id : Nat
  next : Option Nat
  interval : Option Nat
  text : String
  paused : Bool := false
  manuallyPaused : Bool := false

def valid (first : Nat) (interval : Option Nat) (text : String) : Bool :=
  first > 0 && first ≤ Thread.maxId && interval.all (fun ms => minIntervalMs ≤ ms && ms ≤ Thread.maxId) &&
    Thread.fits maxContentBytes text

/-- IDs are allocated by the writer and never reused. An occurrence uses the
    scheduled UTC millisecond, not the time at which a poll sees it. -/
def trigger (s : Schedule) (atMs : Nat) : Trigger :=
  ⟨.timer s.id, toString atMs, s.core, none, .conversation, s.text, [], false⟩

def policy (p : Policy) : Policy := { p with rule := fun e => some ((p.rule e).getD true) }

def due (s : Schedule) (active : Bool) (now : Nat) : Option Nat :=
  if active && !s.paused && !s.manuallyPaused then s.next.filter (· ≤ now) else none

def following (s : Schedule) (atMs : Nat) : Option Nat := do
  let ms ← s.interval
  if ms = 0 || atMs + ms > Thread.maxId then none else some (atMs + ms)

def cancel (s : Schedule) : Schedule := { s with next := none }
def setPaused (s : Schedule) (paused : Bool) : Schedule := { s with paused }
def setManualPause (s : Schedule) (paused : Bool) : Schedule := { s with manuallyPaused := paused }

def edit (s : Schedule) (core : Actor) (first : Nat) (interval : Option Nat) (text : String)
    (active : Bool) : Option Schedule :=
  if s.next.isSome && active && valid first interval text then
    some {s with core, next := some first, interval, text}
  else none

theorem editPreservesPause {s core first interval text active edited}
    (h : edit s core first interval text active = some edited) :
    edited.id = s.id ∧ edited.manuallyPaused = s.manuallyPaused := by
  unfold edit at h
  split at h <;> simp_all <;> grind

/-- One sampled head per schedule and at most 32 heads per writer pulse.
    The writer selects unpaused heads in (due time, stable schedule ID) order;
    the entire page rolls back if any ingress or cursor write fails. -/
def page (rows : List (Nat × Nat)) : List (Nat × Nat) :=
  (rows.mergeSort (fun a b => a.1 < b.1 || (a.1 == b.1 && a.2 ≤ b.2))).take batchLimit

def commit (p : Policy) (r : Router) (s : Schedule) (active : Bool)
    (now : Nat) (writable committed : Bool) : Schedule × Router × Dispatch :=
  if writable && committed && s.core == r.core then
    match due s active now with
    | some atMs =>
      let (next, delivery) := ingest (policy p) r (trigger s atMs) (fun _ => false)
      ({ s with next := following s atMs }, next, delivery)
    | none => (s, r, .ignored)
  else (s, r, .ignored)

/-- Clock accuracy is not a safety premise. Due means relative to the host's
    observed UTC; clock regressions cannot roll back a durable cursor. -/
def recover (s : Schedule) : Schedule := s

structure Contract : Prop where
  identity : ∀ s t a b, key (trigger s a) = key (trigger t b) ↔
    s.core = t.core ∧ s.id = t.id ∧ a = b
  bounded : ∀ rows, (page rows).length ≤ batchLimit
  notBeforeDue : ∀ s a now atMs, due s a now = some atMs → s.next = some atMs ∧ atMs ≤ now
  inactiveQuiet : ∀ s now, due s false now = none
  pausedQuiet : ∀ s a now, due (setPaused s true) a now = none
  manuallyPausedQuiet : ∀ s a now, due (setManualPause s true) a now = none
  restoreKeepsManualPause : ∀ s, (setPaused s false).manuallyPaused = s.manuallyPaused
  cancelledQuiet : ∀ s a now, due (cancel s) a now = none
  cursorStrict : ∀ s atMs next, following s atMs = some next → atMs < next
  cursorNoReplay : ∀ (s : Schedule) atMs now, now ≤ atMs →
    due (recover ({s with next := following s atMs} : Schedule)) true now = none
  noFailedCommit : ∀ p r s a now writer, commit p r s a now writer false = (s,r,.ignored)
  installedTogether : ∀ p r s a now atMs, s.core = r.core → due s a now = some atMs →
    commit p r s a now true true =
      (({ s with next := following s atMs } : Schedule), ingest (policy p) r (trigger s atMs) (fun _ => false))
  seenQuiet : ∀ p r s atMs, key (trigger s atMs) ∈ r.seen →
    ingest (policy p) r (trigger s atMs) (fun _ => false) = (r,.ignored)
  timerGate : ∀ p s atMs, gate (policy p) (trigger s atMs) (fun _ => false) =
    (if accepted p (trigger s atMs) && (p.rule (trigger s atMs)).getD true then .router else .ignore)
  noPreemption : ∀ s atMs, priority (trigger s atMs) = false

theorem verified : Contract := by
  constructor
  · intro s t a b
    simp [key,trigger,Nat.repr_inj]
  · intro rows; simp [page, List.length_take]; omega
  · intro s a now atMs h
    unfold due at h
    split at h <;> try contradiction
    cases nxt : s.next <;> simp_all [Option.filter]
    omega
  · intros; rfl
  · intros; simp [due,setPaused]
  · intros; simp [due,setManualPause]
  · intros; rfl
  · intros; simp [due,cancel]
  · intro s atMs next h
    cases interval : s.interval with
    | none => simp [following,interval] at h
    | some ms =>
      simp [following,interval] at h
      omega
  · intro s atMs now le
    cases h : following s atMs with
    | none => simp [due,recover]
    | some nxt =>
      have gt : atMs < nxt := by
        cases interval : s.interval with
        | none => simp [following,interval] at h
        | some ms =>
          simp [following,interval] at h
          omega
      have notDue : ¬ nxt ≤ now := by omega
      simp [due,recover,Option.filter,notDue]
  · intros; simp [commit]
  · intros; simp_all [commit]
  · intros; simp_all [ingest]
  · intro p s atMs
    have rule : (policy p).rule (trigger s atMs) = some ((p.rule (trigger s atMs)).getD true) := rfl
    have same : accepted (policy p) (trigger s atMs) = accepted p (trigger s atMs) := rfl
    have choice : choose (trigger s atMs) (fun _ => false) = .router := rfl
    cases admitted : accepted p (trigger s atMs) <;>
      cases h : (p.rule (trigger s atMs)).getD true <;>
      simp [gate, same, admitted, rule, show priority (trigger s atMs) = false from rfl,
        show (trigger s atMs).changesGoal = false from rfl, choice,h]
  · intros; rfl

end DL.AgentTimer
