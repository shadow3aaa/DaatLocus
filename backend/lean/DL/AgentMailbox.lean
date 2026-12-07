import DL.Thread

namespace DL.AgentMailbox

structure Target where
  core : Actor
  worker : Actor
  thread : Thread.Id
  message : Thread.MessageId
  deriving DecidableEq

def Target.sub (t : Target) : Thread.Subscription := ((t.core, t.thread), t.worker)

def deliverable (d : Thread.Directory) (ts : Thread.State) (t : Target) : Bool :=
  Thread.mayRead d ts (t.core, t.thread) (.worker t.worker) && ts.pending (t.sub, t.message) &&
  ((ts.messages (t.core, t.message)).map Thread.Row.thread == some t.thread)

/-- The (Core, Worker, message) index spans all of this Worker's subscribed
    Threads. The immutable message and subscription are joined by full keys. -/
def Head (d : Thread.Directory) (ts : Thread.State) (t : Target) : Prop :=
  deliverable d ts t = true ∧ ∀ other, other.core = t.core → other.worker = t.worker →
    other.message < t.message → deliverable d ts other = false

structure Lease where
  target : Target
  generation : Nat
  nonce : Nat
  deriving DecidableEq

structure Ticket extends Lease where
  expires : Nat

def lifetimeMs : Nat := 25000
def retryMs : Nat := 5000

inductive Result where
  | ignored
  | contribution (summary : String)
  deriving DecidableEq

def Result.valid : Result → Bool
  | .ignored => true
  | .contribution s => Thread.fits 16384 s

abbrev Slot := Actor × Actor

structure State where
  threads : Thread.State
  claims : Slot → Option Lease := fun _ => none
  receipts : Target → Option Result := fun _ => none
  next : Nat := 1

def Target.slot (t : Target) : Slot := (t.core, t.worker)

/-- The host Scheduler supplies Actor readiness, not the model. Once held,
    the slot excludes ordinary Actor ticks for this Worker until released. -/
def mayTick (s : State) (slot : Slot) : Bool := (s.claims slot).isNone

noncomputable def claim (d : Thread.Directory) (s : State) (t : Target)
    (generation now : Nat) (online configured actorReady : Bool) : Option (State × Ticket × Thread.Row) := by
  classical
  exact do
    if !(Thread.mayWrite d t.core && online && configured && !actorReady && mayTick s t.slot) ||
        s.next > Thread.maxId || ¬ Head d s.threads t then none else
    let row ← s.threads.messages (t.core, t.message)
    let lease := ⟨t, generation, s.next⟩
    some ({ s with claims := Thread.put s.claims t.slot (some lease), next := s.next + 1 },
      ⟨lease, now + lifetimeMs⟩, row)

def current (s : State) (foreground : Bool) (generation : Nat) (ticket : Ticket) : Bool :=
  foreground && ticket.generation == generation && s.claims ticket.target.slot == some ticket.toLease

/-- Only a valid timely response for the exact head can commit. Neither
    Provider failures, malformed output nor an unsubscribe acknowledge it.
    A contribution is a durable Worker receipt, not a human or Thread send. -/
noncomputable def stage (d : Thread.Directory) (s : State) (generation now : Nat)
    (online : Bool) (ticket : Ticket) (value : Option Result) : Option State := by
  classical
  exact do
    let t := ticket.target
    let r ← value
    if !current s d.foreground generation ticket || !(Thread.mayWrite d t.core && online && r.valid) ||
        now ≥ ticket.expires || ¬ Head d s.threads t then none else
    pure {s with
      threads := {s.threads with pending := Thread.put s.threads.pending (t.sub, t.message) false}
      claims := Thread.put s.claims t.slot none
      receipts := Thread.put s.receipts t (some r) }

def release (s : State) (fg : Bool) (generation : Nat) (ticket : Ticket) : State :=
  if current s fg generation ticket then {s with claims := Thread.put s.claims ticket.target.slot none} else s

def restart (s : State) : State := {s with claims := fun _ => none}

/-- The writer stages a SQLite image before commit. A failed transaction
    leaves that image invisible; a successful transaction publishes both the
    acknowledgement and its receipt (or the capture and reservation). -/
def publish (old : State) (next : Option State) (committed : Bool) : State :=
  if committed then next.getD old else old

structure Contract : Prop where
  scopedHead : ∀ d s t g now up configured busy out ticket row,
    claim d s t g now up configured busy = some (out, ticket, row) →
    ticket.target = t ∧ ticket.generation = g ∧ ticket.expires = now + lifetimeMs ∧
    Thread.mayRead d s.threads (t.core,t.thread) (.worker t.worker) = true ∧
    d.workerCore t.worker = some t.core ∧ Head d s.threads t ∧
    s.threads.messages (t.core,t.message) = some row ∧ out.threads = s.threads ∧ mayTick out t.slot = false
  stale : ∀ d s g now up ticket value, (ticket.generation ≠ g ∨ s.claims ticket.target.slot ≠ some ticket.toLease) →
    stage d s g now up ticket value = none
  expired : ∀ d s g now up ticket value, now ≥ ticket.expires → stage d s g now up ticket value = none
  atomic : ∀ d s g now up t r out, stage d s g now up t (some r) = some out →
    publish s (some out) false = s ∧ publish s (some out) true = out ∧
    out.threads.pending (t.target.sub,t.target.message) = false ∧
    out.receipts t.target = some r ∧ out.threads.messages = s.threads.messages ∧ mayTick out t.target.slot = true ∧
    (∀ other, other ≠ t.target → out.receipts other = s.receipts other) ∧
    (∀ key, key ≠ (t.target.sub,t.target.message) → out.threads.pending key = s.threads.pending key)
  retryPreserves : ∀ s fg g t, (release s fg g t).threads = s.threads ∧ (release s fg g t).receipts = s.receipts
  restartPreserves : ∀ s, (restart s).threads = s.threads ∧ (restart s).receipts = s.receipts
  restartRejects : ∀ d s g now up t r, stage d (restart s) g now up t r = none

theorem verified : Contract := by
  constructor
  · intro d s t g now up cfg busy out ticket row h
    classical
    unfold claim at h
    split at h <;> try contradiction
    rename_i ok
    have atHead : Head d s.threads t := by
      by_cases yes : Head d s.threads t
      · exact yes
      · simp [yes] at ok
    cases seen : s.threads.messages (t.core,t.message) with
    | none => simp [seen] at h
    | some stored =>
      simp [seen] at h
      obtain ⟨rfl, rfl, rfl⟩ := h
      have scope : Thread.mayRead d s.threads (t.core,t.thread) (.worker t.worker) = true :=
        (Bool.and_eq_true_iff.mp atHead.1).1 |> fun x => (Bool.and_eq_true_iff.mp x).1
      have owner : d.workerCore t.worker = some t.core := by
        simp [Thread.mayRead, Thread.belongs, Bool.and_eq_true] at scope
        exact scope.2.1
      exact ⟨rfl, rfl, rfl, scope, owner, atHead, rfl, rfl, by simp [mayTick, Thread.put]⟩
  · intro d s g now up t value no
    cases value <;> rcases no with no | no <;> simp [stage, current, no]
  · intro d s g now up t value late; cases value <;> simp [stage, late]
  · intro d s g now up t r out h
    classical
    dsimp [stage] at h
    split at h <;> try contradiction
    cases h
    refine ⟨rfl, rfl, by simp [Thread.put], by simp [Thread.put], rfl, by simp [mayTick, Thread.put], ?_, ?_⟩
    · intro other ne; simp [Thread.put, ne]
    · intro key ne; simp [Thread.put, ne]
  · intros; unfold release; split <;> simp
  · intros; exact ⟨rfl, rfl⟩
  · intro d s g now up t value; cases value <;> simp [stage, current, restart]

namespace Batch

def limit : Nat := 32

/-- The writer scans the `(core, worker, message)` index in ascending ID order.
    The cutoff and the entire list are fixed by the claim, not by the model. -/
def page (d : Thread.Directory) (ts : Thread.State) (slot : Slot) (through : Nat)
    (index : List Target) : List Target :=
  (index.filter fun t => t.slot == slot && t.message ≤ through && deliverable d ts t).take limit

def exactPage (d : Thread.Directory) (ts : Thread.State) (slot : Slot) (through : Nat)
    (index captured : List Target) : Bool :=
  !captured.isEmpty && page d ts slot through index == captured

inductive Purpose where
  | detached | task (r : Request)

inductive Receipt where
  | detached (value : Result) | inTask (r : Request)

/-- Tasks use their own model and record a scoped context receipt. A malformed
    or failed response never confirms a page. Only the detached lease expires
    on a mailbox timer; a task attempt is fenced by its existing owned turn. -/
def receipt (purpose : Purpose) (current owned timely success : Bool) (value : Option Result) : Option Receipt :=
  if !current || !success then none else match purpose with
  | .task r => if owned then some (.inTask r) else none
  | .detached => if timely then (value.filter Result.valid).map .detached else none

/-- Do not automatically copy summaries of channel mail to the Router, even
    when the same page also contains connector mail. -/
def mayRelay (ts : Thread.State) (targets : List Target) : Bool :=
  targets.all fun t => !Thread.isChannel ts (t.core,t.thread)

def mayUseContext (d : Thread.Directory) (ts : Thread.State) (r : Request) (t : Target)
    (source : Request) : Bool :=
  r == source && r.core == t.core && Thread.mayRead d ts (t.core,t.thread) (.worker t.worker)

def acknowledge (ts : Thread.State) (targets : List Target) (key : Thread.Subscription × Thread.MessageId) : Bool :=
  if targets.any (fun t => (t.sub,t.message) == key) then false else ts.pending key

/-- Transaction publication of receipt and exact pending-row removal. -/
def commit (s : Thread.State) (old : Target → Option Receipt) (targets : List Target)
    (value : Receipt) (exact success : Bool) : Thread.State × (Target → Option Receipt) :=
  if exact && success then
    ({s with pending := acknowledge s targets}, fun t => if targets.contains t then some value else old t)
  else (s, old)

structure Contract : Prop where
  orderedPage : ∀ d ts slot through index,
    index.Pairwise (fun a b => a.message < b.message) →
    (page d ts slot through index).Pairwise (fun a b => a.message < b.message) ∧
    (page d ts slot through index).length ≤ limit
  scopedPage : ∀ d ts slot through index t, t ∈ page d ts slot through index →
    t.slot = slot ∧ t.message ≤ through ∧ deliverable d ts t = true
  newTail : ∀ d ts slot through index tail, (∀ t ∈ tail, through < t.message) →
    page d ts slot through (index ++ tail) = page d ts slot through index
  changedPage : ∀ d ts slot through index captured, page d ts slot through index ≠ captured →
    exactPage d ts slot through index captured = false
  rollback : ∀ s old targets value exact, commit s old targets value exact false = (s, old)
  noStaleCommit : ∀ s old targets value, commit s old targets value false true = (s, old)
  ackAll : ∀ s old targets value t, t ∈ targets →
    (commit s old targets value true true).1.pending (t.sub,t.message) = false ∧
    (commit s old targets value true true).2 t = some value
  preservesOther : ∀ s old targets value key, (∀ t ∈ targets, (t.sub,t.message) ≠ key) →
    (commit s old targets value true true).1.pending key = s.pending key
  failedModel : ∀ purpose curr owned timely value, receipt purpose curr owned timely false value = none
  taskFence : ∀ r curr timely value, receipt (.task r) curr false timely true value = none
  noPrivateRelay : ∀ ts targets t, t ∈ targets → Thread.isChannel ts (t.core,t.thread) = true →
    mayRelay ts targets = false
  contextScoped : ∀ d ts r t source, mayUseContext d ts r t source = true →
    r = source ∧ r.core = t.core ∧ Thread.mayRead d ts (t.core,t.thread) (.worker t.worker) = true

theorem verified : Contract := by
  constructor
  · intro d ts slot through index sorted
    exact ⟨(sorted.filter _).take, by simp [page, Nat.min_le_left]⟩
  · intro d ts slot through index t present
    have h := (List.mem_filter.mp (List.mem_of_mem_take present)).2
    simpa [beq_iff_eq, and_assoc] using h
  · intro d ts slot through index tail later
    have empty : tail.filter (fun t : Target => t.slot == slot && t.message ≤ through && deliverable d ts t) = [] := by
      apply List.filter_eq_nil_iff.mpr
      intro t mem
      simp [Nat.not_le.mpr (later t mem)]
    simp [page, List.filter_append, empty]
  · intro d ts slot through index captured ne; simp [exactPage, ne]
  · intros; simp [commit]
  · intros; rfl
  · intro s old targets value t present
    have hit : targets.any (fun u => (u.sub,u.message) == (t.sub,t.message)) = true :=
      List.any_eq_true.mpr ⟨t, present, by simp⟩
    simp [commit, acknowledge, hit, present]
  · intro s old targets value key other
    have miss : targets.any (fun t => (t.sub,t.message) == key) = false := by
      simpa [List.any_eq_false, beq_iff_eq] using other
    simp [commit, acknowledge, miss]
  · intros; simp [receipt]
  · intro r curr timely value; cases curr <;> rfl
  · intro ts targets t mem isChannel
    cases h : mayRelay ts targets
    · rfl
    · have h' := (List.all_eq_true.mp h) t mem
      simp [isChannel] at h'
  · intro d ts r t source h
    simpa [mayUseContext, beq_iff_eq, and_assoc] using h

end Batch

end DL.AgentMailbox
