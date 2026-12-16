import DL.ActorBoundary

namespace DL.AgentCompletion

open AgentRouting

/-- The durable source key for one direct-child completion at a fact position. -/
def childResultSource (position : Nat) : String :=
  "child-result/" ++ toString position

/-- Only a direct child of a root request reports back to the root mailbox. -/
def directParent : Request → Option Request
  | .child (.root core key) _ => some (.root core key)
  | _ => none

def phaseLive : Option Phase → Bool
  | some .queued => true
  | some .running => true
  | some (.waiting _) => true
  | some (.resumable _) => true
  | _ => false

def parentLive (history : Runtime.State) (parent : Request) : Bool :=
  phaseLive (Runtime.phase history parent)

/-- A result from a live direct child of an interactive root is routed back to
    that root. Background idle tasks join through their own `"child"` wait. -/
def eligibleParent (history : Runtime.State) (background : Bool)
    (request : Request) : Option Request :=
  match directParent request with
  | none => none
  | some parent =>
    if background || !parentLive history parent then none else some parent

/-- Completion notification is a Worker trigger in the root Router mailbox.
    `changesGoal` makes the local gate route it to the Router queue. -/
def completionTrigger (parent : Request) (actor : Actor) (position : Nat)
    (content : String) : Trigger :=
  { origin := .worker actor
    sourceId := childResultSource position
    core := parent.core
    thread := none
    channel := .conversation
    content := content
    links := []
    changesGoal := true }

structure State where
  router : Router
  /-- Pending Router mailbox rows are scoped to their target root request. -/
  pending : List (Option Request × AgentRouting.Event)

def mailFor (pending : List (Option Request × AgentRouting.Event)) (request : Request) : Bool :=
  pending.any fun (target, _) => target.isNone || target == some request

/-- Stage one direct-child completion as pending Router mail. Duplicate source
    keys are ignored through `AgentRouting.ingest`; the state is unchanged. -/
def notify (history : Runtime.State) (background : Bool) (request : Request)
    (actor : Actor) (position : Nat) (content : String) (s : State) : State :=
  match eligibleParent history background request with
  | none => s
  | some parent =>
    let trigger := completionTrigger parent actor position content
    let (out, route) := ingest ownerPolicy s.router trigger (fun _ => false)
    match route with
    | .queued =>
      let event : AgentRouting.Event := { id := s.router.nextId, cause := trigger }
      { router := out, pending := s.pending ++ [(some parent, event)] }
    | _ => s

/-- Cancelling a root drops its scoped pending mailbox rows. -/
def cancelRoot (request : Request) (s : State) : State :=
  { s with pending := s.pending.filter fun (target, _) => target != some request }

/-- Jobs of archived Sessions are not scheduled, including their Workers. -/
def schedulable (active : Actor → Bool) (r : Request) : Bool :=
  active r.core

/-- Queue scheduling follows the owning Session, not the Worker actor ID. -/
def actorActive (active : Actor → Bool) (workerOf : Actor → Option Actor)
    (actor : Actor) : Bool :=
  match workerOf actor with
  | some core => active core
  | none => active actor

structure Contract : Prop where
  directChild : ∀ request parent, directParent request = some parent →
    ∃ delegation, request = .child parent delegation ∧ parent.core = request.core
  notificationShape : ∀ parent actor position content,
    let trigger := completionTrigger parent actor position content
    trigger.origin = .worker actor ∧ trigger.sourceId = childResultSource position ∧
      trigger.core = parent.core ∧ trigger.changesGoal = true ∧
      trigger.thread = none ∧ trigger.channel = .conversation ∧ trigger.links = []
  ineligibleUnchanged : ∀ history background request actor position content s,
    eligibleParent history background request = none →
    notify history background request actor position content s = s
  freshQueues : ∀ history background request actor position content s parent,
    eligibleParent history background request = some parent →
    parent.core = s.router.core →
    s.router.seen.contains (key (completionTrigger parent actor position content)) = false →
    let out := notify history background request actor position content s
    out.router.nextId = s.router.nextId + 1 ∧
      out.router.seen = key (completionTrigger parent actor position content) :: s.router.seen ∧
      out.router.backlog = s.router.backlog ++
        [{ id := s.router.nextId, cause := completionTrigger parent actor position content }] ∧
      out.router.active = s.router.active ∧
      out.router.epoch = s.router.epoch ∧
      out.router.committed = s.router.committed ∧
      out.router.outbox = s.router.outbox ∧
      out.pending = s.pending ++ [(some parent,
        { id := s.router.nextId, cause := completionTrigger parent actor position content })] ∧
      mailFor out.pending parent = true
  duplicateIgnored : ∀ history background request actor position content s parent,
    eligibleParent history background request = some parent →
    s.router.seen.contains (key (completionTrigger parent actor position content)) = true →
    notify history background request actor position content s = s
  mailboxReady : ∀ parent pending,
    ActorBoundary.ready true AgentPump.mailboxWait (mailFor pending parent) false =
      mailFor pending parent
  cancelClearsRoot : ∀ request s target event,
    (target, event) ∈ (cancelRoot request s).pending → target ≠ some request
  cancelKeepsOther : ∀ request s target event,
    target ≠ some request → (target, event) ∈ s.pending →
    (target, event) ∈ (cancelRoot request s).pending
  schedulableActive : ∀ active r, schedulable active r = true → active r.core = true
  archivedNotScheduled : ∀ active r, active r.core = false → schedulable active r = false
  actorFollowsSession : ∀ active workerOf actor,
    actorActive active workerOf actor = true →
      match workerOf actor with
      | some core => active core = true
      | none => active actor = true

private theorem ingest_router (s : Router) (trigger : Trigger)
    (hcore : trigger.core = s.core) (hsrc : trigger.sourceId.isEmpty = false)
    (hnot : s.seen.contains (key trigger) = false)
    (hgoal : trigger.changesGoal = true) :
    ingest ownerPolicy s trigger (fun _ => false) =
      ({ s with
          nextId := s.nextId + 1
          seen := key trigger :: s.seen
          backlog := s.backlog ++ [{ id := s.nextId, cause := trigger }] }, .queued) := by
  unfold ingest
  have hacc : accepted ownerPolicy trigger = true := by simp [ownerPolicy, accepted]
  have hcoreNe : (trigger.core != s.core) = false := by simp [hcore]
  have haccFalse : (!(accepted ownerPolicy trigger)) = false := by simp [hacc]
  have hcond : (trigger.core != s.core || trigger.sourceId.isEmpty ||
      !(accepted ownerPolicy trigger) || s.seen.contains (key trigger)) = false := by
    simp only [hcoreNe, hsrc, haccFalse, hnot, Bool.false_or]
  have hgate : gate ownerPolicy trigger (fun _ => false) = .router := by
    simp [gate, ownerPolicy, accepted, priority, hgoal]
  rw [hcond]
  simp [hgate]

private theorem ingest_silent (s : Router) (trigger : Trigger)
    (hseen : s.seen.contains (key trigger) = true) :
    ingest ownerPolicy s trigger (fun _ => false) = (s, .ignored) := by
  unfold ingest
  have hcond : (trigger.core != s.core || trigger.sourceId.isEmpty ||
      !(accepted ownerPolicy trigger) || s.seen.contains (key trigger)) = true := by
    simp only [hseen, Bool.or_true]
  rw [hcond]
  simp

theorem verified : Contract := by
  constructor
  · intro request parent h
    cases request with
    | root _ _ => simp [directParent] at h
    | child p d =>
      cases p with
      | root core key =>
        simp [directParent] at h
        subst h
        exact ⟨d, rfl, rfl⟩
      | child _ _ => simp [directParent] at h
  · intro parent actor position content
    dsimp only
    simp [completionTrigger, childResultSource]
  · intros; simp [notify, *]
  · intro history background request actor position content s parent hparent hcore hfresh
    dsimp only [notify]
    rw [hparent]
    dsimp only
    have hcore' : (completionTrigger parent actor position content).core = s.router.core := by
      simpa [completionTrigger] using hcore
    have hsrc : (completionTrigger parent actor position content).sourceId.isEmpty = false := by
      simp [completionTrigger, childResultSource]
    have hgoal : (completionTrigger parent actor position content).changesGoal = true := rfl
    have hqueue := ingest_router s.router (completionTrigger parent actor position content)
      hcore' hsrc hfresh hgoal
    rw [hqueue]
    simp [mailFor]
  · intro history background request actor position content s parent hparent hseen
    dsimp only [notify]
    rw [hparent]
    dsimp only
    have hqueue := ingest_silent s.router (completionTrigger parent actor position content) hseen
    rw [hqueue]
  · intros; simp [ActorBoundary.ready, AgentPump.mailboxWait]
  · intro request s target event h
    have hp := (List.mem_filter.mp h).2
    intro eq
    subst eq
    simp at hp
  · intros; simp [cancelRoot, *]
  · intro active r h; simpa [schedulable] using h
  · intro active r h; simpa [schedulable] using h
  · intro active workerOf actor h
    cases hw : workerOf actor <;> simp [actorActive, hw] at h ⊢
    · exact h
    · exact h

/-- A fresh direct-child completion publishes mailbox mail that makes the root's
    `router-mailbox` wait ready, so the root can be woken to consume it. -/
theorem freshCompletionReady (history : Runtime.State) (background : Bool)
    (request : Request) (actor : Actor) (position : Nat) (content : String)
    (s : State) (parent : Request)
    (hparent : eligibleParent history background request = some parent)
    (hcore : parent.core = s.router.core)
    (hfresh : s.router.seen.contains (key (completionTrigger parent actor position content)) = false) :
    ActorBoundary.ready true AgentPump.mailboxWait
      (mailFor (notify history background request actor position content s).pending parent) false = true := by
  have queued := verified.freshQueues history background request actor position content s parent
    hparent hcore hfresh
  obtain ⟨_, _, _, _, _, _, _, _, hmail⟩ := queued
  simpa [hmail] using verified.mailboxReady parent
    (notify history background request actor position content s).pending

end DL.AgentCompletion
