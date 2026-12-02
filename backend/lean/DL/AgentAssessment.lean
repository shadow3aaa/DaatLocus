import DL.AgentRouting

namespace DL.AgentAssessment

open AgentRouting

/-- Policy is scoped to a session and source, not to a message revision. -/
inductive Scope where
  | human (id : Nat) | chat (id : Nat) | mail (id : Nat) | calendar (id : Nat)
  | github (connection instanceId repository : Nat) | timer (id : Nat) | worker (actor : Actor)
  deriving DecidableEq

def Scope.ofSource : Source → Scope
  | .human id => .human id
  | .chat id => .chat id
  | .mail id => .mail id
  | .calendar id => .calendar id
  | .github (connection, pull, _, _, _) => .github connection pull.instanceId pull.repositoryId
  | .timer id => .timer id
  | .worker id => .worker id

structure Rule where
  enabled : Bool := true
  whitelisted : Bool := true
  decision : Option Bool := none

abbrev Rules := Actor → Scope → Option Rule

/-- Only previously admitted pending events use this policy. Authentication
    is the evidence of original trusted ingress, not a Provider verdict.
    Absent an override, those events retain their original undecided policy. -/
def policy (rules : Rules) : Policy :=
  let get := fun e : Trigger => (rules e.core (Scope.ofSource e.origin)).getD {}
  -- Use the event-specific predicate for the conjunction of trusted policy checks.
  ⟨fun e => (get e).enabled && (get e).whitelisted, fun _ => true, fun _ _ => true,
    fun e => (get e).decision⟩

structure Lease where
  core : Actor
  event : EventId
  generation : Nat
  nonce : Nat
  deriving DecidableEq

structure Ticket extends Lease where
  expiresAt : Nat

def lifetimeMs : Nat := 25000
def networkTimeoutMs : Nat := 20000

structure Receipt where
  lease : Lease
  verdict : Assessment
  queued : Bool

structure State where
  router : Router
  claim : EventId → Option Lease := fun _ => none
  next : Nat := 1
  receipts : List Receipt := []

def pending (s : State) (id : EventId) : Option AgentRouting.Event :=
  s.router.pendingAssessment.find? fun e => e.id == id

def begin (s : State) (d : Thread.Directory) (online configured : Bool)
    (rules : Rules) (subs : Thread.Id → Bool) (generation now : Nat) (id : EventId) :
    Option (State × Ticket × Option AgentRouting.Event) := do
  if !Thread.mayWrite d s.router.core || !online || !configured || (s.claim id).isSome || s.next > Thread.maxId then none else
  let e ← pending s id
  let lease := ⟨s.router.core, id, generation, s.next⟩
  let input := if gate (policy rules) e.cause subs == .assess then some e else none
  pure ({ s with claim := Thread.put s.claim id (some lease), next := s.next + 1 }, ⟨lease, now + lifetimeMs⟩, input)

def current (s : State) (foreground : Bool) (generation : Nat) (t : Ticket) : Bool :=
  foreground && t.core == s.router.core && t.generation == generation && s.claim t.event == some t.toLease

def effective (now : Nat) (t : Ticket) (verdict : Assessment) : Assessment :=
  if now ≥ t.expiresAt then .timeout else verdict

/-- From the current writer snapshot, read policy and subscription anew.
    Provider failure or malformed response is invalid; a deadline normalizes
    even a positive verdict to timeout. Offline/archived events cannot enqueue. -/
def stage (s : State) (d : Thread.Directory) (online : Bool) (rules : Rules)
    (subs : Thread.Id → Bool) (generation now : Nat) (t : Ticket) (verdict : Assessment) : Option State := do
  if !current s d.foreground generation t then none else
  let e ← pending s t.event
  let final := effective now t verdict
  let queued := Thread.mayWrite d t.core && online && afterAssessment (policy rules) e.cause subs final == .router
  pure { s with
    router := { s.router with
      backlog := if queued then s.router.backlog ++ [e] else s.router.backlog
      pendingAssessment := s.router.pendingAssessment.filter (fun e => e.id != t.event) }
    claim := Thread.put s.claim t.event none
    receipts := ⟨t.toLease, final, queued⟩ :: s.receipts }

/-- SQLite assumption: the single-writer transaction publishes all staged
    assessment rows and the queue append together, or none of them. Restart
    clears only outstanding claims, not the unassessed events or receipts.
    Timeout uses a monotonic process clock; its instants do not survive restart. -/
def publish {α : Type} (old : α) (next : Option α) (ok : Bool) : α :=
  if ok then next.getD old else old

def recover (s : State) : State := { s with claim := fun _ => none }

/-- The local clock is sampled before claim and again at settlement. A clock
    identity is process-local; durable tickets never depend on it after reopen. -/
structure ClockPort where
  sample : Nat → Nat

structure ClockAssumptions (clock : ClockPort) : Prop where
  monotonic : ∀ i j, i ≤ j → clock.sample i ≤ clock.sample j

structure Contract : Prop where
  claimBound : ∀ s d up configured rules subs gen now id out t input,
    begin s d up configured rules subs gen now id = some (out, t, input) →
    s.claim id = none ∧ out.claim id = some t.toLease ∧ out.next = s.next + 1 ∧
    t.core = s.router.core ∧ t.event = id ∧ t.generation = gen ∧ t.expiresAt = now + lifetimeMs ∧
    (∀ e, input = some e → pending s id = some e ∧ gate (policy rules) e.cause subs = .assess)
  stale : ∀ s d up rules subs gen now t verdict,
    (d.foreground = false ∨ t.core ≠ s.router.core ∨ t.generation ≠ gen ∨ s.claim t.event ≠ some t.toLease) →
    stage s d up rules subs gen now t verdict = none
  restartFences : ∀ s d up rules subs gen now t verdict,
    stage (recover s) d up rules subs gen now t verdict = none
  settled : ∀ s d up rules subs gen now t verdict out,
    stage s d up rules subs gen now t verdict = some out →
    publish s (some out) false = s ∧ publish s (some out) true = out ∧ out.claim t.event = none ∧
    ∃ e queued, pending s t.event = some e ∧ out.receipts = ⟨t.toLease, effective now t verdict, queued⟩ :: s.receipts ∧
      out.router.pendingAssessment = s.router.pendingAssessment.filter (fun e => e.id != t.event) ∧
      out.router.backlog = (if queued then s.router.backlog ++ [e] else s.router.backlog) ∧
      (queued = true → now < t.expiresAt ∧ verdict = .relevant ∧ Thread.mayWrite d t.core = true ∧
        up = true ∧ gate (policy rules) e.cause subs = .assess)
  noLatePromotion : ∀ clock, ClockAssumptions clock → ∀ i j t verdict,
    i ≤ j → clock.sample i ≥ t.expiresAt → effective (clock.sample j) t verdict = .timeout

theorem verified (routing : AgentRouting.Contract) : AgentAssessment.Contract := by
  constructor
  · intro s d up configured rules subs gen now id out t input h
    unfold begin at h
    split at h <;> try contradiction
    rename_i allowed
    cases claim : s.claim id <;> simp [claim] at allowed
    cases event : pending s id with
    | none => simp [event] at h
    | some e =>
      simp [event] at h
      obtain ⟨rfl, rfl, rfl⟩ := h
      refine ⟨rfl, by simp [Thread.put], rfl, rfl, rfl, rfl, rfl, ?_⟩
      intro x sent
      by_cases go : gate (policy rules) e.cause subs = .assess
      · simp [go] at sent; subst x; exact ⟨rfl, go⟩
      · simp [go] at sent
  · intro s d up rules subs gen now t v no
    rcases no with no | no | no | no <;> simp [stage, current, no]
  · intro s d up rules subs gen now t v; simp [stage, current, recover]
  · intro s d up rules subs gen now t v out h
    unfold stage at h
    split at h <;> try contradiction
    cases event : pending s t.event with
    | none => simp [event] at h
    | some e =>
      simp [event] at h
      subst out
      refine ⟨rfl, rfl, by simp [Thread.put], e, _, rfl, rfl, rfl, by simp [Bool.and_eq_true], ?_⟩
      intro queued
      simp only [Bool.and_eq_true, beq_iff_eq] at queued
      obtain ⟨gateYes, relevant⟩ := routing.assessmentBound _ _ _ _ queued.2
      by_cases expired : now ≥ t.expiresAt
      · simp [effective, expired] at relevant
      · exact ⟨Nat.lt_of_not_ge expired, by simpa [effective, expired] using relevant,
          queued.1.1, queued.1.2, gateYes⟩
  · intro clock laws i j t v later expired
    simp [effective, Nat.le_trans expired (laws.monotonic i j later)]

end DL.AgentAssessment
