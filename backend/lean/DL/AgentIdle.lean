import DL.AgentRouting

namespace DL.AgentIdle

open AgentRouting

structure Ticket where
  core : Actor
  generation : Nat
  epoch : Nat

/-- Single-writer inputs. `conversationReady` means a Core turn is held, has
    queued work, or can wake. It does not depend on running Worker Actors. -/
def eligible (d : Thread.Directory) (s : Router) (online providerReady conversationReady : Bool) : Bool :=
  Thread.mayWrite d s.core && online && providerReady && !conversationReady

/-- Owner records remain in the Actor input history. The idle page does not
    send their contents (which can include cancelled requests) to a Provider. -/
def externalEvents (b : Batch) : List AgentRouting.Event :=
  b.events.filter fun e => e.cause.origin != .human 0

def retryDelayMs : Nat := 5000
def deadline (now : Nat) : Nat := now + retryDelayMs

/-- `begin` reserves one nonempty FIFO page. Its epoch is persisted as an idle
    marker, distinct from both the conversation capture and manual port.
    A page with no external events commits an empty decision without inference. -/
def capture (d : Thread.Directory) (s : Router) (generation : Nat)
    (online providerReady conversationReady : Bool) (now retryAt : Nat) : Option (Router × Batch × Ticket) := do
  if !(eligible d s online providerReady conversationReady) || now < retryAt then none else
  let (out, b) ← AgentRouting.begin s
  pure (out, b, ⟨s.core, generation, b.epoch⟩)

def current (s : Router) (generation : Nat) (marker : Option Nat) (t : Ticket) : Bool :=
  t.core == s.core && t.generation == generation && t.epoch == s.epoch &&
    s.active.map Batch.epoch == some t.epoch && marker == some t.epoch

inductive NoticeKind where | ready | decision | blocked

def NoticeKind.kind : NoticeKind → AgentRouting.Notice
  | .ready => .ready
  | .decision => .decision
  | .blocked => .blocked

inductive NoticeChannel where | conversation | im | email

def NoticeChannel.channel : NoticeChannel → Channel
  | .conversation => .conversation
  | .im => .im
  | .email => .email

structure RoutesReady where
  im : Bool
  email : Bool

inductive Answer where
  | ignore
  | read (links : List Thread.Link)
  | tell (kind : NoticeKind) (channel : NoticeChannel) (text : String)
  | dispatch (event : EventId) (goal : String)

def Answer.actions : Answer → List Decision
  | .ignore => []
  | .read links => links.map Decision.read
  | .tell kind ch text => [.tell kind.kind ch.channel text]
  | .dispatch event goal => [.idleDispatch event goal]

def channelReady (routes : RoutesReady) : NoticeChannel → Bool
  | .conversation => true
  | .im => routes.im
  | .email => routes.email

def noticeAllowed (s : Router) (imConfigured : RoutesReady) (ch : NoticeChannel) (text : String) : Bool :=
  (s.active.any fun b => (externalEvents b).any fun e => e.cause.core == s.core) &&
    channelReady imConfigured ch && Thread.fits 4096 text

def admissible (s : Router) (imConfigured : RoutesReady) : Answer → Bool
  | .tell _ ch text => noticeAllowed s imConfigured ch text
  | .dispatch event goal => Thread.fits 16384 goal &&
      (s.active.any fun b => (externalEvents b).any fun e => e.cause.core == s.core && e.id == event)
  | _ => true

/-- Idle inference only plans. It cannot supply any tool, Actor callback,
    action key, recipient or network destination. The host supplies whether
    this session has an IM or email binding; the outbox checks it again at
    issue. Even a mixed page containing Owner input never allows progress. -/
def stage (d : Thread.Directory) (ts : Thread.State) (s : Router) (online : Bool)
    (generation : Nat) (marker : Option Nat) (t : Ticket) (imConfigured : RoutesReady) (answer : Answer) : Option Router := do
  if !Thread.mayWrite d s.core || !online || !current s generation marker t ||
      !admissible s imConfigured answer then none else
  let (out, _) ← AgentRouting.commit d ts s t.epoch answer.actions
  pure out

/-- Only the owning writer may abandon. Releasing a current failed capture
    restores FIFO; it neither records a completed batch nor emits a decision.
    The process-local retry deadline does not alter durable state after restart. -/
def abandon (foreground : Bool) (s : Router) (generation : Nat) (marker : Option Nat) (t : Ticket) : Router :=
  if foreground && current s generation marker t then
    { s with active := none, backlog := activeEvents s ++ s.backlog }
  else s

/-- The Boolean is the SQLite commit result for the Router projection: in the
    existing single-writer workspace, a failed transaction exposes the old
    image and a successful transaction exposes the full staged image.
    Publish only after this result, not after updating individual rows. -/
def publish {α : Type} (old : α) (next : Option α) (ok : Bool) : α :=
  if ok then next.getD old else old

def install (d : Thread.Directory) (ts : Thread.State) (s : Router) (online : Bool)
    (generation : Nat) (marker : Option Nat) (ticket : Ticket) (imConfigured : RoutesReady) (answer : Answer)
    (ok : Bool) : Router × Option Nat :=
  publish (s, marker) ((stage d ts s online generation marker ticket imConfigured answer).map
    (fun out => (out, none))) ok

structure Contract : Prop where
  independent : ∀ d s generation now retryAt, eligible d s true true false = true →
    retryAt ≤ now → s.active = none → s.backlog ≠ [] → s.epoch < Thread.maxId →
    ∃ out b t, capture d s generation true true false now retryAt = some (out, b, t)
  boundedAndScoped : ∀ d s g up provider busy now retry out b t,
    capture d s g up provider busy now retry = some (out, b, t) →
    b.events.length ≤ 32 ∧ b.events ++ out.backlog = s.backlog ∧
    (∀ e ∈ externalEvents b, e.cause.origin ≠ .human 0) ∧ t = ⟨s.core, g, b.epoch⟩
  stale : ∀ d ts s up g marker t im answer, (t.epoch ≠ s.epoch ∨ t.generation ≠ g ∨ marker ≠ some t.epoch) →
    stage d ts s up g marker t im answer = none
  preempted : ∀ d ts s e up g marker t im answer, t.epoch = s.epoch →
    stage d ts (interrupt s e) up g marker t im answer = none
  commit : ∀ d ts s up g marker t im answer out, stage d ts s up g marker t im answer = some out →
    current s g marker t = true ∧ out.active = none ∧ out.backlog = s.backlog ∧
    out.outbox = s.outbox ++ actionRows s.core t.epoch answer.actions ∧
    answer.actions.length ≤ 32 ∧ ∀ l, .read l ∈ answer.actions → Thread.resolves d ts s.core .router l = true
  noticeScoped : ∀ d ts s up g marker t im kind ch text out,
    stage d ts s up g marker t im (.tell kind ch text) = some out →
    t.core = s.core ∧ proactive kind.kind = true ∧ Thread.fits 4096 text = true ∧
    (ch.channel = .conversation ∨ (ch.channel = .im ∧ im.im = true) ∨ (ch.channel = .email ∧ im.email = true)) ∧
    (∃ b e, s.active = some b ∧ e ∈ externalEvents b ∧ e.cause.core = s.core) ∧
    out.outbox = s.outbox ++ [⟨⟨s.core, t.epoch, 0⟩, .tell kind.kind ch.channel text, .pending, none, none⟩]
  failedCommit : ∀ (old : Router) proposed, publish old proposed false = old
  installAtomic : ∀ d ts s up gen marker t im answer ok,
    install d ts s up gen marker t im answer ok =
      match ok, stage d ts s up gen marker t im answer with
      | true, some out => (out, none)
      | _, _ => (s, marker)
  staleAbandon : ∀ fg s g marker t, current s g marker t = false → abandon fg s g marker t = s
  abandonedPage : ∀ s g marker t, current s g marker t = true →
    (abandon true s g marker t).backlog = activeEvents s ++ s.backlog ∧
    (abandon true s g marker t).outbox = s.outbox
  restarted : ∀ d ts s up g t im answer, stage d ts (recover s) up (g+1) none t im answer = none

private theorem staleCurrent {s g marker t} (bad : t.epoch ≠ s.epoch ∨ t.generation ≠ g ∨ marker ≠ some t.epoch) :
    current s g marker t = false := by
  rcases bad with bad | bad | bad <;> simp [current, bad]

private theorem stageCommit {d ts s up g marker t im answer out}
    (h : stage d ts s up g marker t im answer = some out) :
    current s g marker t = true ∧ admissible s im answer = true ∧ out.active = none ∧ out.backlog = s.backlog ∧
    out.outbox = s.outbox ++ actionRows s.core t.epoch answer.actions ∧
    answer.actions.length ≤ 32 ∧ ∀ l, .read l ∈ answer.actions → Thread.resolves d ts s.core .router l = true := by
  unfold stage at h
  split at h <;> try contradiction
  rename_i allowed
  have cur : current s g marker t = true := by
    cases c : current s g marker t <;> simp_all
  have valid : admissible s im answer = true := by
    cases ad : admissible s im answer <;> simp_all
  cases batch : s.active with
  | none => simp [AgentRouting.commit, batch] at h
  | some b =>
    simp only [AgentRouting.commit, batch] at h
    split at h <;> try contradiction
    rename_i guard
    cases h
    simp only [Bool.and_eq_true, decide_eq_true_eq] at guard
    obtain ⟨⟨⟨_, _⟩, bound⟩, scope⟩ := guard
    exact ⟨cur, valid, rfl, rfl, rfl, bound, fun l mem => (List.all_eq_true.mp scope) _ mem⟩

theorem verified : AgentIdle.Contract := by
  constructor
  · intro d s g now retry ready due idle pending range
    have notEmpty : s.backlog.isEmpty = false := by
      cases hb : s.backlog <;> simp_all
    simp [capture, ready, Nat.not_lt_of_ge due, AgentRouting.begin, idle, notEmpty, Nat.not_le_of_lt range]
  · intro d s g up provider busy now retry out b t h
    unfold capture at h
    split at h <;> try contradiction
    unfold AgentRouting.begin at h
    split at h <;> try contradiction
    simp at h
    obtain ⟨rfl, rfl, rfl⟩ := h
    exact ⟨by simp [batchLimit, Nat.min_le_left], List.take_append_drop ..,
      fun e mem => by simpa using (List.mem_filter.mp mem).2, rfl⟩
  · intro d ts s up g marker t im answer bad
    simp [stage, staleCurrent bad]
  · intro d ts s e up g marker t im answer eq
    have bad : t.epoch ≠ (interrupt s e).epoch := by simp [interrupt, eq]
    simp [stage, staleCurrent (.inl bad)]
  · intro d ts s up g marker t im answer out h
    have good := stageCommit h
    exact ⟨good.1, good.2.2⟩
  · intro d ts s up g marker t im kind ch text out h
    obtain ⟨cur, valid, _, _, rows, _, _⟩ := stageCommit h
    have owner : t.core = s.core := by
      simp only [current, Bool.and_eq_true, beq_iff_eq] at cur
      exact cur.1.1.1.1
    simp only [admissible, noticeAllowed, Bool.and_eq_true] at valid
    refine ⟨owner, by cases kind <;> decide, valid.2, ?_, ?_, ?_⟩
    · cases ch <;> simp_all [channelReady, NoticeChannel.channel]
    · cases seen : s.active with
      | none => simp [seen] at valid
      | some b =>
        have events := valid.1.1
        simp only [seen, Option.any_some, List.any_eq_true, beq_iff_eq] at events
        obtain ⟨e, mem, same⟩ := events
        exact ⟨b, e, rfl, mem, same⟩
    · exact rows
  · intros; rfl
  · intro d ts s up gen marker t im answer ok
    cases ok <;> cases r : stage d ts s up gen marker t im answer <;> simp [install, publish, r]
  · intro fg s g marker t no; simp [abandon, no]
  · intro s g marker t yes; simp [abandon, yes]
  · intro d ts s up g t im answer; simp [stage, current]

end DL.AgentIdle
