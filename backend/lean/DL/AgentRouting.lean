import DL.AgentConnectors
import DL.Runtime

namespace DL.AgentRouting

abbrev EventId := Nat

inductive Source where
  | human (channel : Nat) | chat (connection : Nat) | mail (connection : Nat)
  | calendar (connection : Nat) | github (key : AgentGithub.EventKey)
  | timer (schedule : Nat) | worker (actor : Actor)
  deriving DecidableEq

inductive Channel where | conversation | im | email | pullComment
  deriving DecidableEq

inductive Notice where | progress | ready | decision | blocked
  deriving DecidableEq

structure Trigger where
  origin : Source
  sourceId : String
  core : Actor
  thread : Option Thread.Id
  channel : Channel
  content : String
  links : List Thread.Link
  changesGoal : Bool -- determined by the trusted ingress, not by arbitrary payload fields

def priority (e : Trigger) : Bool := e.origin matches .human _

structure Policy where
  authenticated : Trigger → Bool
  enabled : Actor → Bool
  whitelisted : Actor → Source → Bool
  rule : Trigger → Option Bool -- none requires semantic assessment

structure TriggerPort where
  presented : Trigger → Prop
  genuine : Trigger → Prop

structure PlatformAssumptions (p : TriggerPort) (policy : Policy) : Prop where
  originVerified : ∀ e, p.presented e → policy.authenticated e = true → p.genuine e

inductive Route where | ignore | assess | router | thread (id : Thread.Id)
  deriving DecidableEq

def accepted (p : Policy) (e : Trigger) : Bool :=
  p.authenticated e && p.enabled e.core && p.whitelisted e.core e.origin

def choose (e : Trigger) (subscribed : Thread.Id → Bool) : Route :=
  if priority e || e.changesGoal then .router else
  match e.thread with
  | some t => if subscribed t then .thread t else .router
  | none => .router

def gate (p : Policy) (e : Trigger) (subscribed : Thread.Id → Bool) : Route :=
  if !accepted p e then .ignore
  else if priority e then .router
  else if e.changesGoal then .router
  else match p.rule e with
  | some false => .ignore
  | decision =>
    match choose e subscribed with
    | .thread t => .thread t
    | _ => if decision == some true then .router else .assess

/-- Host ingress obtains one eligibility bit from the session's indexed Thread
    subscriptions and current Worker directory. No Provider is consulted to
    determine this bit. The same transaction sees the eligibility and writes
    the ingress record and any direct deliveries. -/
def eligibleSubscriber (d : Thread.Directory) (ts : Thread.State) (core : Actor)
    (thread : Thread.Id) (worker : Actor) : Bool :=
  Thread.mayRead d ts (core, thread) (.worker worker)

inductive Assessment where | irrelevant | relevant | timeout | invalid
  deriving DecidableEq

def afterAssessment (p : Policy) (e : Trigger) (subscribed : Thread.Id → Bool) (v : Assessment) : Route :=
  if gate p e subscribed == .assess && v == .relevant then .router else .ignore

structure Event where
  id : EventId
  cause : Trigger

abbrev EventKey := Actor × Source × String
def key (e : Trigger) : EventKey := (e.core, e.origin, e.sourceId)

structure Batch where
  epoch : Nat
  events : List Event

inductive Decision where
  | delegate (request : Request) (worker : Actor) (goal : String)
  | idleDispatch (event : EventId) (goal : String)
  | read (link : Thread.Link)
  | tell (kind : Notice) (channel : Channel) (text : String)
  deriving DecidableEq

structure ActionKey where
  core : Actor
  batch : Nat
  index : Nat
  deriving DecidableEq

inductive ActionState where | pending | issued | unknown | settled
  deriving DecidableEq

structure ActionRow where
  key : ActionKey
  decision : Decision
  state : ActionState := .pending
  issuedAt : Option Nat := none
  noticeResult : Option Bool := none
  deriving DecidableEq

def actionRows (core : Actor) (epoch : Nat) (decisions : List Decision) : List ActionRow :=
  decisions.zipIdx.map fun (decision, index) => ⟨⟨core, epoch, index⟩, decision, .pending, none, none⟩

/-- Session-local router queue. A snapshot of the batch remains durable
    until commit; a preemption puts it before existing backlog and the new
    user event. State and emitted route must commit together. -/
structure Router where
  core : Actor
  nextId : Nat := 1
  epoch : Nat := 0
  seen : List EventKey := []
  pendingAssessment : List Event := []
  backlog : List Event := []
  active : Option Batch := none
  committed : List (Nat × List EventId) := []
  outbox : List ActionRow := []

def activeEvents (s : Router) : List Event := s.active.toList.flatMap Batch.events

def interrupt (s : Router) (e : Event) : Router :=
  { s with epoch := s.epoch + 1, active := none, backlog := activeEvents s ++ s.backlog ++ [e] }

inductive Dispatch where
  | ignored | assess (event : Event) | queued | deliver (thread : Thread.Id) (event : Event)

def ingest (p : Policy) (s : Router) (e : Trigger) (subscribed : Thread.Id → Bool) : Router × Dispatch :=
  if e.core != s.core || e.sourceId.isEmpty || !(accepted p e) || s.seen.contains (key e) then
    (s, .ignored)
  else
    let ev := ⟨s.nextId, e⟩
    let next := { s with nextId := s.nextId + 1, seen := key e :: s.seen }
    match gate p e subscribed with
    | .ignore => (next, .ignored)
    | .assess => ({ next with pendingAssessment := next.pendingAssessment ++ [ev] }, .assess ev)
    | .router => if priority e then (interrupt next ev, .queued)
      else ({ next with backlog := next.backlog ++ [ev] }, .queued)
    | .thread t => (next, .deliver t ev)

/-- The direct route is a Thread append, not a Provider call. Its source
    key is the durable ingress sequence, encoded as decimal in this session.
    A bad/missing target rolls back the ingress decision instead of silently
    consuming its identity. `subscribed` means at least one eligible Worker. -/
def commitIngress (p : Policy) (d : Thread.Directory) (s : Router) (ts : Thread.State)
    (e : Trigger) (subscribed : Thread.Id → Bool) : Option (Router × Thread.State × Dispatch) :=
  let (next, dispatch) := ingest p s e subscribed
  match dispatch with
  | .deliver thread ev =>
    let msg : Thread.Message := ⟨.router, "trigger/" ++ toString ev.id, ev.cause.content, ev.cause.links⟩
    match Thread.append d ts (s.core, thread) msg with
    | .ok (_, threads) => some (next, threads, dispatch)
    | .error _ => none
  | _ => some (next, ts, dispatch)

/-- Only the local session writer admits ingress. Router epochs and event IDs
    stored in SQLite must fit a signed positive row key. Exhaustion refuses the
    transaction, never wraps. Event identifiers are scoped by Core. -/
def indexable (s : Router) : Bool := s.nextId ≤ Thread.maxId + 1 && s.epoch ≤ Thread.maxId

def localIngress (p : Policy) (d : Thread.Directory) (s : Router) (ts : Thread.State)
    (e : Trigger) (subscribed : Thread.Id → Bool) : Option (Router × Thread.State × Dispatch) := do
  if !Thread.mayWrite d s.core then none else
  let (out, threads, dispatch) ← commitIngress p d s ts e subscribed
  if indexable out then some (out, threads, dispatch) else none

/-- Source slot zero is reserved for the in-process Owner command port. The
    fact position is assigned before writing the fact, not taken from text or
    supplied by a Provider. Retries of failed commits reuse no visible key. -/
def ownerTrigger (position : Nat) (fact : DL.Event) : Option Trigger :=
  let mk (core : Actor) (b : Body) :=
    ⟨.human 0, toString position, core, none, .conversation, b.text, [], true⟩
  match fact with
  | .accept core _ b _ => some (mk core b)
  | .follow r _ b => some (mk r.core b)
  | _ => none

def ownerPolicy : Policy := ⟨fun _ => true, fun _ => true, fun _ _ => true, fun _ => none⟩

/-- Host-only cutoff for an in-flight conversation callback. Ordinary events
    and batch captures do not move it. `seen` is ordered newest first. -/
def ownerHead (s : Router) : Option String :=
  (s.seen.find? (fun k => k.1 == s.core && k.2.1 == .human 0)).map (fun k => k.2.2)

/-- The synchronous transport may finish after preemption. The writer either
    applies a current callback or discards it and captures again for the same
    live Core turn. Worker callbacks continue under their own captured turn. -/
def callbackCurrent (s : Router) (capture : Option (Option String)) : Bool :=
  match capture with
  | none => true
  | some owner => owner == ownerHead s

/-- Owner ingress is the same local gate with no external authentication
    claim. Only the authenticated host command path calls it. This stage
    computes new state; it has no independently committable effect. -/
def stageOwnerIngress (d : Thread.Directory) (s : Router) (ts : Thread.State)
    (history : Runtime.State) (fact : DL.Event) : Option Router := do
  let event ← ownerTrigger history.length fact
  let (out, _, route) ← localIngress ownerPolicy d s ts event (fun _ => false)
  match route with
  | .queued => some out
  | _ => none

/-- SQLite commits the accepted Actor fact (and feed ref) together with its
    Trigger, queue row, and epoch update. In a larger batch these are staged
    per fact on the preceding prefix, not committed separately. -/
inductive OwnerCommit (dev : Runtime.Device) (d : Thread.Directory) (ts : Thread.State)
    (history : Runtime.State) (s : Router) (fact : DL.Event) (committed : Bool) :
    Runtime.State → Router → Prop where
  | unchanged : committed = false → OwnerCommit dev d ts history s fact committed history s
  | committed : committed = true → Runtime.Guard dev history fact →
    stageOwnerIngress d s ts history fact = some out →
    OwnerCommit dev d ts history s fact committed (fact :: history) out

def settleAssessment (p : Policy) (s : Router) (id : EventId) (subscribed : Thread.Id → Bool)
    (verdict : Assessment) : Router :=
  match s.pendingAssessment.find? (fun e => e.id == id) with
  | none => s
  | some e =>
    let backlog := if afterAssessment p e.cause subscribed verdict == .router then s.backlog ++ [e] else s.backlog
    { s with pendingAssessment := s.pendingAssessment.filter (fun v => v.id != id), backlog }

def batchLimit : Nat := 32

def begin (s : Router) : Option (Router × Batch) :=
  if s.active.isSome || s.backlog.isEmpty || s.epoch ≥ Thread.maxId then none
  else
    let batch := ⟨s.epoch + 1, s.backlog.take batchLimit⟩
    some ({ s with epoch := batch.epoch, backlog := s.backlog.drop batchLimit, active := some batch }, batch)

def proactive (n : Notice) : Bool := n != .progress

def Channel.deliverable : Channel → Bool
  | .conversation | .pullComment => true
  | .im | .email => false

def allowedDecision (d : Thread.Directory) (ts : Thread.State) (core : Actor) (reactive : Bool) : Decision → Bool
  | .delegate request w goal => request.core == core && Thread.belongs d core w && !goal.isEmpty
  | .idleDispatch event goal => event > 0 && Thread.fits 16384 goal
  | .read link => !Thread.isChannelLink ts core link && Thread.resolves d ts core .router link
  | .tell n ch text => ch.deliverable && !text.isEmpty && (reactive || proactive n)

def commit (d : Thread.Directory) (ts : Thread.State) (s : Router) (epoch : Nat) (actions : List Decision) :
    Option (Router × List Decision) :=
  match s.active with
  | none => none
  | some b =>
    if epoch == s.epoch && epoch == b.epoch && actions.length ≤ batchLimit &&
      actions.all (allowedDecision d ts s.core (b.events.any (fun e => priority e.cause))) then
      some ({ s with
        active := none
        committed := (epoch, b.events.map Event.id) :: s.committed
        outbox := s.outbox ++ actionRows s.core epoch actions }, actions)
    else none

/-- Claim the first pending action in the same durable writer transaction.
    The dispatcher may cross the external boundary only after that commit.
    Local delegation and read use `settleLocal` instead. -/
def headAction (s : Router) : Option ActionRow :=
  s.outbox.find? (fun row => row.state == .pending)

def updateAction (s : Router) (key : ActionKey) (f : ActionRow → ActionRow) : Router :=
  { s with outbox := s.outbox.map (fun row => if row.key == key then f row else row) }

def external : Decision → Bool
  | .tell _ _ _ => true
  | _ => false

def claimExternal (s : Router) (key : ActionKey) (fence : Nat) : Option (Router × Decision) := do
  let row ← headAction s
  if row.key == key && row.issuedAt.isNone && external row.decision then
    some (updateAction s key (fun r => { r with state := .issued, issuedAt := some fence }), row.decision)
  else none

/-- Local effects and their settlement commit in one transaction. No remote
    write can use this transition, including channel notifications. -/
def settleLocal (s : Router) (key : ActionKey) : Option (Router × Decision) := do
  let row ← headAction s
  if row.key == key && !external row.decision then
    some (updateAction s key (fun r => { r with state := .settled }), row.decision)
  else none

/-- The local dispatcher supplies the owning turn of the parent and preserves
    the parent's attachments and constraints. It cannot substitute a different
    child, Worker, or goal for the pending row. A read observes one scoped link
    (including its possible absence) without mutating the Actor kernel. -/
def delegation (history : Runtime.State) (child : Request) (w : Actor) (goal : String) : Option DL.Event := do
  match child with
  | .root _ _ => none
  | .child parent _ =>
    let job ← Runtime.job history parent
    let turn ← Runtime.owningTurn history parent
    if turn.actor != child.core then none else
    pure (.delegate parent child w (job.input.forChild goal) turn)

inductive ReadResult where
  | thread (id : Thread.Id) (topic : Thread.Topic)
  | message (id : Thread.MessageId) (row : Thread.Row)
  | worker (actor : Actor)
  | task (request : Request) (actor : Actor) (phase : Phase)
  deriving DecidableEq

def observeLink (d : Thread.Directory) (ts : Thread.State) (history : Runtime.State)
    (core : Actor) (link : Thread.Link) : Option ReadResult := do
  if !Thread.resolves d ts core .router link then none else
  match link with
  | .thread id => return .thread id (← ts.threads (core, id))
  | .message id => return .message id (← ts.messages (core, id))
  | .worker w => return .worker w
  | .task r => return .task r (← d.assigned r) (← Runtime.phase history r)

inductive LocalResult where
  | delegated (request : Request)
  | read (observation : Option ReadResult)
  deriving DecidableEq

/-- The result is part of the same commit as the outbox row settlement and
    Actor fact, if any. Looking it up by action key is not another execution. -/
inductive LocalCommit (device : Runtime.Device) (d : Thread.Directory)
    (ts : Thread.State) (before : Runtime.State) (s : Router) (key : ActionKey) :
    Runtime.State → Router → LocalResult → Prop where
  | delegated (p : Request) (r : Request) (w : Actor) (goal : String) (b : Body) (src : Turn) :
    Thread.mayWrite d s.core = true → r.core = s.core →
    settleLocal s key = some (out, .delegate r w goal) →
    delegation before r w goal = some (.delegate p r w b src) →
    Runtime.Guard device before (.delegate p r w b src) →
    LocalCommit device d ts before s key (.delegate p r w b src :: before) out (.delegated r)
  | observed (link : Thread.Link) : Thread.mayWrite d s.core = true →
    settleLocal s key = some (out, .read link) →
    LocalCommit device d ts before s key before out (.read (observeLink d ts before s.core link))

structure NoticeReceipt where
  key : ActionKey
  issueFence : Nat
  success : Bool

def settleExternal (s : Router) (receipt : NoticeReceipt) (authentic : NoticeReceipt → Bool) : Option Router := do
  let row ← s.outbox.find? (fun row => row.key == receipt.key)
  if (row.state == .issued || row.state == .unknown) && row.issuedAt == some receipt.issueFence &&
    external row.decision && authentic receipt then
    some (updateAction s receipt.key (fun r => { r with state := .settled, noticeResult := some receipt.success }))
  else none

def recoverAction (row : ActionRow) : ActionRow :=
  if row.state == .issued then { row with state := .unknown } else row

def recover (s : Router) : Router :=
  { s with
    epoch := s.epoch + 1, active := none, backlog := activeEvents s ++ s.backlog
    outbox := s.outbox.map recoverAction }

/-- Stop is an authenticated user command, not a model decision. Worker
    contributions have no output edge to a human. `team` is scoped to the
    parent Worker; using another registered Worker requires its own grant. -/
inductive WorkerOutput where | status (kind : Notice) (text : String) | teamResult (text : String)

def reportTo (parent : Actor) (_ : WorkerOutput) : Destination := .actor parent

def teamOwner (parent : AgentTool.Owner) (_member : Nat) : AgentTool.Owner := parent

inductive TeamPhase where | running | finished (result : Outcome)
  deriving DecidableEq

structure Member where
  id : Nat
  goal : String
  phase : TeamPhase := .running
  deriving DecidableEq

structure Team where
  parent : AgentTool.Owner
  task : Request
  nextMember : Nat := 1
  members : List Member := []

def addMember (s : Team) (goal : String) : Option (Team × Nat) :=
  if goal.isEmpty then none else
    some ({ s with nextMember := s.nextMember + 1, members := ⟨s.nextMember, goal, .running⟩ :: s.members }, s.nextMember)

def finishMember (s : Team) (member : Nat) (result : Outcome) : Team :=
  { s with members := s.members.map (fun m => if m.id == member && m.phase == .running then
      { m with phase := .finished result } else m) }

/-- A team member is an internal continuation, not a newly authorized Actor.
    The parent turn owns tool calls, so the same ledger and policy still bind. -/
def teamCall (s : Team) (member : Nat) (c : AgentTool.Call) : Option AgentTool.Call :=
  if s.members.any (fun m => m.id == member && m.phase == .running) &&
    c.request == s.task && c.request.core == s.parent.session && c.actor == s.parent.worker then some c
  else none

def stopAllowed (p : Policy) (e : Trigger) (target : Request) : Bool :=
  priority e && accepted p e && e.core == target.core

inductive Style where | concise | conversational | technical
  deriving DecidableEq

def style : Channel → Style
  | .im => .concise
  | .pullComment => .technical
  | _ => .conversational

/-- Optimistic conflict check only for resources with a trustworthy revision
    guard. For resources without one, coordination uses Thread messages and
    cannot be promoted to an atomic external write guarantee. -/
def versionAllows (expected current : Option String) : Bool :=
  match expected, current with
  | some a, some b => a == b
  | none, none => true
  | _, _ => false

structure Contract : Prop where
  scopedThread : Thread.Contract
  workerDoesNotSpeak : ∀ parent output, reportTo parent output = .actor parent
  teamNoInheritance : ∀ owner member, teamOwner owner member = owner
  teamCallBound : ∀ s member c out, teamCall s member c = some out →
    out = c ∧ c.request = s.task ∧ c.request.core = s.parent.session ∧ c.actor = s.parent.worker
  teamReportsStable : ∀ s member result m, m ∈ s.members → m.phase ≠ .running →
    m ∈ (finishMember s member result).members
  staleWriteConflict : ∀ a b, a ≠ b → versionAllows (some a) (some b) = false
  gateBeforeRoute : ∀ p e subs, gate p e subs ≠ .ignore → accepted p e = true
  decisiveNotAssessed : ∀ p e subs, (p.rule e).isSome = true → gate p e subs ≠ .assess
  assessmentBound : ∀ p e subs v, afterAssessment p e subs v = .router → gate p e subs = .assess ∧ v = .relevant
  directPath : ∀ p s e subs t event out, ingest p s e subs = (out, .deliver t event) →
    accepted p e = true ∧ e.thread = some t ∧ subs t = true ∧ out.backlog = s.backlog
  directCommitsThread : ∀ p d s ts e subs out threads t ev,
    commitIngress p d s ts e subs = some (out, threads, .deliver t ev) →
    ∃ id, Thread.append d ts (s.core, t)
      ⟨.router, "trigger/" ++ toString ev.id, ev.cause.content, ev.cause.links⟩ = .ok (id, threads)
  localIngressBounded : ∀ p d s ts e subs out threads action,
    localIngress p d s ts e subs = some (out, threads, action) →
    Thread.mayWrite d s.core = true ∧ indexable out = true ∧
    commitIngress p d s ts e subs = some (out, threads, action)
  duplicateStable : ∀ p s e subs, s.seen.contains (key e) = true → ingest p s e subs = (s, .ignored)
  boundedBatch : ∀ s out b, begin s = some (out, b) →
    b.events.length ≤ batchLimit ∧ b.events ++ out.backlog = s.backlog
  userPreempts : ∀ p s e subs, e.core = s.core → e.sourceId.isEmpty = false →
    accepted p e = true → (s.seen.contains (key e)) = false → priority e = true →
    (ingest p s e subs).1.active = none ∧ (ingest p s e subs).1.epoch = s.epoch + 1 ∧
    (ingest p s e subs).1.backlog = activeEvents s ++ s.backlog ++ [⟨s.nextId, e⟩] ∧
    (ingest p s e subs).1.committed = s.committed
  staleNoDecisions : ∀ d ts s epoch actions, epoch ≠ s.epoch → commit d ts s epoch actions = none
  commitPreservesBacklog : ∀ d ts s epoch actions out sent, commit d ts s epoch actions = some (out, sent) →
    out.backlog = s.backlog ∧ out.active = none ∧ sent = actions
  commitPersistsActions : ∀ d ts s epoch actions out sent,
    commit d ts s epoch actions = some (out, sent) →
    out.outbox = s.outbox ++ actionRows s.core epoch sent
  preemptionPreservesActions : ∀ s ev, (interrupt s ev).outbox = s.outbox
  ownerAtomic : ∀ dev dir ts history s fact success after out,
    OwnerCommit dev dir ts history s fact success after out →
    if success then
      after = fact :: history ∧ Runtime.Guard dev history fact ∧
        ∃ event, ownerTrigger history.length fact = some event ∧ event.core = s.core ∧
          priority event = true ∧ out.active = none ∧ out.epoch = s.epoch + 1 ∧
          out.backlog = activeEvents s ++ s.backlog ++ [⟨s.nextId, event⟩] ∧
          out.committed = s.committed ∧ out.outbox = s.outbox ∧
          callbackCurrent out (some (ownerHead s)) = false
    else after = history ∧ out = s
  workerCallbackIndependent : ∀ s, callbackCurrent s none = true
  recoveryPreservesUnsent : ∀ s row, row ∈ s.outbox → row.state = .pending → row ∈ (recover s).outbox
  recoveryFencesIssued : ∀ s row, row ∈ s.outbox → row.state = .issued →
    { row with state := .unknown } ∈ (recover s).outbox
  onlyPendingCanSend : ∀ s key fence out act, claimExternal s key fence = some (out, act) →
    ∃ row, headAction s = some row ∧ row.state = .pending ∧ row.issuedAt = none ∧
      row.key = key ∧ row.decision = act ∧ external act = true
  externalReceiptBound : ∀ s receipt authentic out, settleExternal s receipt authentic = some out →
    (∃ row ∈ s.outbox, row.key = receipt.key ∧ row.issuedAt = some receipt.issueFence ∧ authentic receipt = true) ∧
    ∀ row ∈ out.outbox, row.key = receipt.key → row.state = .settled ∧ row.noticeResult = some receipt.success
  localDelegationGuard : ∀ dev d ts history s key next out result,
    LocalCommit dev d ts history s key next out result →
    next = history ∨ ∃ p r w b sr, next = .delegate p r w b sr :: history ∧
      r.core = s.core ∧ Runtime.Guard dev history (.delegate p r w b sr)
  localReadScoped : ∀ d ts history core link row, observeLink d ts history core link = some row →
    Thread.resolves d ts core .router link = true
  quietProgress : ∀ d ts core channel text, allowedDecision d ts core false (.tell .progress channel text) = false
  stopSameSession : ∀ p e target, stopAllowed p e target = true → priority e = true ∧ e.core = target.core

end DL.AgentRouting
