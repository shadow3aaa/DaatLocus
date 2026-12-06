namespace DL

structure Actor where
  id : Nat
  deriving DecidableEq

/-- Root identity is scoped to the session Core. A child is scoped to its parent. -/
inductive Request where
  | root (core : Actor) (submission : Nat)
  | child (parent : Request) (delegation : Nat)
  deriving DecidableEq

def Request.core : Request → Actor
  | .root a _ => a
  | .child p _ => p.core

def Request.rootKey : Request → Nat
  | .root _ k => k
  | .child p _ => p.rootKey

inductive Thread.Link where
  | thread (id : Nat)
  | message (id : Nat)
  | worker (actor : Actor)
  | task (request : Request)
  deriving DecidableEq

structure Body where
  text : String
  attachments : List Nat
  constraints : List String
  threadRefs : List Thread.Link := [] -- explicit references attached by the host to this request
  deriving DecidableEq

def Body.forChild (body : Body) (goal : String) : Body :=
  {body with text := goal, threadRefs := []}

@[simp] theorem Body.childText (body : Body) (goal : String) : (body.forChild goal).text = goal := rfl

theorem Body.childHasNoImplicitRefs (body : Body) (goal : String) :
    (body.forChild goal).threadRefs = [] := rfl

structure Call where
  request : Request
  serial : Nat
  resource : Nat
  action : String
  deriving DecidableEq

inductive Outcome where
  | success (output : Body)
  | failure (reason : String)
  deriving DecidableEq

inductive Phase where
  | queued | running | waiting (reason : String) | resumable (ticket : Nat) | finished (result : Outcome) | cancelled
  deriving DecidableEq

def Phase.live : Phase → Prop
  | .queued | .running | .waiting _ | .resumable _ => True
  | _ => False

inductive SessionStatus where
  | active | archived
  deriving DecidableEq

inductive SessionBinding where
  | unbound | folder (project : Nat)
  deriving DecidableEq

structure Session where
  core : Actor
  title : String
  binding : SessionBinding
  status : SessionStatus
  deriving DecidableEq

structure Project where
  id : Nat
  name : String
  folder : String
  deriving DecidableEq

inductive Notice where
  | progress (text : String) | result (outcome : Outcome)
  deriving DecidableEq

inductive Destination where
  | owner (core : Actor) | actor (worker : Actor)
  deriving DecidableEq

def Request.destination (assigned : Request → Option Actor) : Request → Option Destination
  | .root a _ => some (.owner a)
  | .child p _ => (assigned p).map .actor

/-- Trusted runner metadata captured at invocation, never read from the model's output. -/
structure Turn where
  actor : Actor
  slot : Nat
  epoch : Nat
  deriving DecidableEq

def Turn.actorSlot (src : Turn) := (src.actor,src.slot)

inductive WakeCause where
  | signal (source : Turn) (reason : String)
  | interrupted
  deriving DecidableEq

inductive Event where
  | newSession (core : Actor) (binding : SessionBinding)
  | renameSession (core : Actor) (title : String)
  | moveSession (core : Actor) (binding : SessionBinding)
  | archiveSession (core : Actor) | restoreSession (core : Actor)
  | createProject (id : Nat) (name folder : String)
  | renameProject (id : Nat) (name : String)
  | storeConnection (online : Bool)
  | cancelIntent (r : Request) | cancelAck (r : Request)
  | registerCall (c : Call) | waitFor (r : Request) (reason : String) (source : Turn)
  | deviceReply (c : Call) (o : Outcome) -- volatile transport delivery, before receipt commit
  | commitInput (core : Actor) (key : Nat) (body : Body) -- durable insert, no client acknowledgement
  | accept (core : Actor) (key : Nat) (body : Body) (id : Request)
  | reply (r : Request) (body : Body) (source : Turn)
  | spawn (core worker : Actor)
  | delegate (parent child : Request) (worker : Actor) (body : Body) (source : Turn)
  | follow (r : Request) (toActor : Actor) (body : Body)
  | publish (r : Request) (toDest : Destination) (notice : Notice) (source : Turn)
  | tick (worker : Actor) | startWork (r : Request) | endTurn (source : Turn)
  | wake (r : Request) (worker : Actor) (jobSlot fifoTicket : Nat) (cause : WakeCause)
  | receiptAck (c : Call) (o : Outcome)
  | cancel (r : Request) | issue (c : Call) | receive (c : Call) (o : Outcome)
  | propose (c : Call) (source : Turn)
  | authorityUpdate  -- authenticated external policy change, never an Actor message
  | restart
  | reviseMessage (core : Actor) (key ordinal : Nat) (text : String)
  | redoFrom (core : Actor) (cut ordinal fresh : Nat) (text : String)
  deriving DecidableEq

/-- Only resource-side observations. A receipt means a response from the execution
    boundary, not a string produced by an Actor. None of these asserts DL behaves. -/
structure Resources (S : Type) where
  storeOnline : S → Prop
  available : S → Call → Prop
  authorized : S → Call → Prop
  receipt : S → Call → Outcome → Prop

structure Model (S : Type) where
  initial : S → Prop
  step : S → Event → S → Prop
  env : Resources S
  isCore : S → Actor → Prop
  workerOf : S → Actor → Actor → Prop  -- worker, session Core
  assigned : S → Request → Option Actor
  original : S → Request → Option Body
  phase : S → Request → Option Phase
  visiblePhase : S → Request → Option Phase
  ready : S → Request → Prop  -- scheduler input: runnable, not selected
  answered : S → Request → Body → Prop
  inbox : S → Actor → Request → Body → Prop
  delivered : S → Destination → Request → Notice → Prop
  issued : S → Call → Prop
  confirmed : S → Call → Outcome → Prop
  proposed : S → Call → Prop
  cancelPending : S → Request → Prop := fun _ _ => False
  registered : S → Call → Prop := fun _ _ => False
  sendPermit : S → Call → Prop := fun _ _ => False
  ticket : S → Request → Option (Actor × Nat) := fun _ _ => none
  served : S → Actor → Nat := fun _ _ => 0
  active : S → Actor → Option Turn := fun _ _ => none

inductive Reach {S : Type} (m : Model S) : S → Prop where
  | init {s} : m.initial s → Reach m s
  | next {s e t} : Reach m s → m.step s e t → Reach m t

def Enabled {S} (m : Model S) (s : S) (e : Event) := ∃ t, m.step s e t

structure Run {S} (m : Model S) where
  state : Nat → S
  event : Nat → Event
  first : Reach m (state 0)
  moves : ∀ n, m.step (state n) (event n) (state (n+1))

/-- Fairness concerns dispatch of Actors, not completion (or even dispatch) of requests. -/
def Fair {S} {m : Model S} (x : Run m) : Prop :=
  ∀ a n, (∀ k ≥ n, Enabled m (x.state k) (.tick a)) → ∃ k ≥ n, x.event k = .tick a

def TurnsSettle {S} {m : Model S} (x : Run m) : Prop :=
  ∀ a n, ∃ k ≥ n, m.active (x.state k) a = none

end DL
