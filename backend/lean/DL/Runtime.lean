import DL.Kernel

namespace DL.Runtime

/-- The semantic trace includes environment/volatile events; the Owner feed is
    a projection, never this entire trace. A replay cannot recreate a send permit. -/
abbrev State := List Event

structure Device where
  available : Call → Bool
  authorized : Nat → Call → Bool -- authenticated policy revision
  receipt : Call → Option Outcome -- authentic device response, if delivered
  satisfied : Request → Turn → String → Bool := fun _ _ _ => false

structure Job where
  input : Body
  actor : Actor
  slot : Nat
  deriving DecidableEq

def birth : Event → Option (Request × Actor × Body)
  | .commitInput a k b | .accept a k b _ => some (.root a k, a, b)
  | .delegate _ r w b _ => some (r,w,b)
  | _ => none

/-- Actor-local FIFO ticket allocation, exactly once for each request. -/
structure Directory where
  job : Request → Option Job := fun _ => none
  tail : Actor → Nat := fun _ => 0

def insert (d : Directory) (r : Request) (w : Actor) (b : Body) : Directory :=
  if (d.job r).isSome then d else
    ⟨fun q => if q = r then some ⟨b,w,d.tail w⟩ else d.job q,
     fun a => if a = w then d.tail w + 1 else d.tail a⟩

@[simp] def bump (e : Event) (d : Directory) : Directory := { d with tail := fun a => match e with
  | .wake _ w _ _ _ => if a = w then d.tail a + 1 else d.tail a
  | _ => d.tail a }

def directory : State → Directory
  | [] => {}
  | e :: s => match birth e with
    | some (r,w,b) => insert (directory s) r w b
    | none => bump e (directory s)

def job (s : State) := (directory s).job
def assigned (s : State) (r : Request) := (job s r).map Job.actor
def original (s : State) (r : Request) := (job s r).map Job.input
def served (s : State) (a : Actor) := s.count (.tick a)
def online : State → Bool
  | [] => true
  | .storeConnection b :: _ => b
  | _ :: s => online s

def phaseChange : Event → Request → Option Phase
  | .cancel p, r => if r = p then some .cancelled else none
  | .wake p _ _ k _, r => if r = p then some (.resumable k) else none
  | .waitFor p why _, r => if r = p then some (.waiting why) else none
  | .publish p _ (.result o) _, r => if r = p then some (.finished o) else none
  | _, _ => none

def resolvePhase (count : Nat) : Phase → Phase
  | .resumable k => if k < count then .running else .resumable k
  | p => p

@[simp] theorem resolveQueued {n p} : resolvePhase n p = .queued ↔ p = .queued := by
  cases p <;> simp [resolvePhase] <;> split <;> simp

@[simp] theorem resolveCancelled {n p} : resolvePhase n p = .cancelled ↔ p = .cancelled := by
  cases p <;> simp [resolvePhase] <;> split <;> simp

def phase (s : State) (r : Request) : Option Phase := do
  let j ← job s r
  return resolvePhase (served s j.actor) ((s.findSome? (fun e => phaseChange e r)).getD
    (if j.slot < served s j.actor then .running else .queued))

def live (s : State) (r : Request) := ∃ p, phase s r = some p ∧ p.live
def intent : State → Request → Bool
  | [], _ => false
  | .cancelIntent p :: s, r => r == p || intent s r
  | .restart :: _, _ => false
  | _ :: s, r => intent s r

def permit : State → Call → Bool
  | [], _ => false
  | .restart :: _, _ => false
  | .registerCall x :: s, c => x == c || permit s c
  | .issue x :: s, c => x != c && permit s c
  | _ :: s, c => permit s c

def arrived : State → Call → Outcome → Bool
  | [], _, _ => false
  | .restart :: _, _, _ => false
  | .deviceReply x v :: s, c, o => (x == c && v == o) || arrived s c o
  | _ :: s, c, o => arrived s c o

def highest : State → Nat
  | [] => 0
  | .newSession a _ :: s | .spawn _ a :: s => max a.id (highest s)
  | _ :: s => highest s

def nextSessionId (s : State) : Nat := highest s + 1

def projectExists (s : State) (id : Nat) : Prop := ∃ name folder, .createProject id name folder ∈ s
def createdCore : Event → Option Actor
  | .newSession a _ => some a
  | _ => none

def sessionExists (s : State) (a : Actor) : Bool := s.any (fun e => createdCore e == some a)

def validBinding (s : State) : SessionBinding → Prop
  | .unbound => True
  | .folder id => projectExists s id
def highestProject : State → Nat
  | [] => 0
  | .createProject id _ _ :: s => max id (highestProject s)
  | _ :: s => highestProject s

def nextProjectId (s : State) : Nat := highestProject s + 1

def sessionStatus (s : State) (a : Actor) : SessionStatus :=
  (s.findSome? fun e => match e with
    | .archiveSession core => if core = a then some .archived else none
    | .restoreSession core => if core = a then some .active else none
    | _ => none).getD .active

def sessionTitle (s : State) (a : Actor) : String :=
  (s.findSome? fun e => match e with
    | .renameSession core title => if core = a then some title else none
    | .newSession core _ => if core = a then some ("Session " ++ toString a.id) else none
    | _ => none).getD ("Session " ++ toString a.id)

def sessionBinding (s : State) (a : Actor) : SessionBinding :=
  (s.findSome? fun e => match e with
    | .newSession core binding | .moveSession core binding => if core = a then some binding else none
    | _ => none).getD .unbound

def session (s : State) (a : Actor) : Option Session :=
  if sessionExists s a then some ⟨a, sessionTitle s a, sessionBinding s a, sessionStatus s a⟩ else none

def sessionIds (s : State) : List Actor :=
  (s.filterMap createdCore).eraseDups.mergeSort
    (fun a b => a.id ≤ b.id)

def sessions (s : State) : List Session := (sessionIds s).filterMap (session s)

def projectName (s : State) (id : Nat) : Option String :=
  s.findSome? fun e => match e with
    | .renameProject project name => if project = id then some name else none
    | .createProject project name _ => if project = id then some name else none
    | _ => none

def projectFolder (s : State) (id : Nat) : Option String :=
  s.findSome? fun e => match e with
    | .createProject project _ folder => if project = id then some folder else none
    | _ => none

def projects (s : State) : List Project :=
  (((s.filterMap fun e => match e with
    | .createProject id _ _ => some id
    | _ => none).eraseDups).mergeSort (· ≤ ·)).filterMap fun id =>
      do return ⟨id, ← projectName s id, ← projectFolder s id⟩

def sessionFolder (s : State) (a : Actor) : Option String :=
  match sessionBinding s a with
  | .unbound => none
  | .folder id => projectFolder s id

def access (s : State) (c : Call) := ∃ w, assigned s c.request = some w ∧ .spawn c.request.core w ∈ s
def admissible (s : State) (a : Actor) (k : Nat) (b : Body) :=
  online s = true ∧ sessionExists s a ∧ (original s (.root a k) = none ∨ original s (.root a k) = some b)

def dispatchSlot : State → Actor → Nat → Nat
  | [], _, k => k
  | .wake _ w original ticket _ :: s, a, k => if w = a ∧ ticket = k then original else dispatchSlot s a k
  | _ :: s, a, k => dispatchSlot s a k

def active : State → Actor → Option Turn
  | [], _ | .restart :: _, _ => none
  | .tick w :: s, a => if a = w then some ⟨w,dispatchSlot s w (served s w),s.length⟩ else active s a
  | .endTurn src :: s, a => if a = src.actor then none else active s a
  | _ :: s, a => active s a

def owns (s : State) (src : Turn) (r : Request) := active s src.actor = some src ∧
  (job s r).map (fun j => (j.actor,j.slot)) = some (src.actor,src.slot)

def lastWait (s : State) (r : Request) := s.findSome? fun e => match e with
  | .waitFor p why src => if p = r then some (src,why) else none
  | _ => none

def wakeAllowed (d : Device) (s : State) (r : Request) : WakeCause → Prop
  | .signal src why => phase s r = some (.waiting why) ∧ lastWait s r = some (src,why) ∧ d.satisfied r src why
  | .interrupted => phase s r = some .running ∧ ¬ ∃ src, owns s src r

/-- A redo replaces a suffix of the active conversation, not the durable facts. -/
def inCut (a : Actor) (cut fresh : Nat) (r : Request) : Prop :=
  r.core = a ∧ cut ≤ r.rootKey ∧ r.rootKey < fresh

def superseded (s : State) (r : Request) : Prop :=
  ∃ a cut n fresh text, .redoFrom a cut n fresh text ∈ s ∧ inCut a cut fresh r

def followBodies (s : State) (r : Request) : List Body :=
  s.reverse.filterMap fun e => match e with
  | .follow p _ b => if p = r then some b else none
  | _ => none

def bodyAt (s : State) (r : Request) : Nat → Option Body
  | 0 => original s r
  | n+1 => (followBodies s r)[n]?

def revisedText (s : State) (a : Actor) (k n : Nat) : Option String :=
  s.findSome? fun e => match e with
  | .reviseMessage c key i text => if (a,k,n) = (c,key,i) then some text else none
  | _ => none

def effective (s : State) (r : Request) (n : Nat) (b : Body) : Body :=
  match r with
  | .root a k => { b with text := (revisedText s a k n).getD b.text }
  | .child .. => b

def editable (s : State) (a : Actor) (k n : Nat) (text : String) : Prop :=
  sessionExists s a ∧ ¬ superseded s (.root a k) ∧
    ∃ b, bodyAt s (.root a k) n = some b ∧
      text ≠ (effective s (.root a k) n b).text ∧ (text ≠ "" ∨ b.attachments ≠ [])

def settledCut (s : State) (a : Actor) (cut fresh : Nat) : Prop :=
  (∀ r, inCut a cut fresh r → ¬ live s r ∧ ∀ t, ¬ owns s t r) ∧
  (∀ c, inCut a cut fresh c.request → .registerCall c ∈ s → ∃ o, .receive c o ∈ s)

def owningTurn (s : State) (r : Request) : Option Turn := do
  let j ← job s r
  let t ← active s j.actor
  if t.actorSlot = (j.actor,j.slot) then some t else none

def Guard (d : Device) (s : State) : Event → Prop
  | .newSession a binding => online s ∧ highest s < a.id ∧ validBinding s binding
  | .renameSession a title => online s ∧ (session s a).isSome ∧ title ≠ ""
  | .moveSession a binding => online s ∧ (session s a).isSome ∧ validBinding s binding
  | .archiveSession a | .restoreSession a => online s ∧ (session s a).isSome
  | .createProject id name folder => online s ∧ highestProject s < id ∧ name ≠ "" ∧ folder ≠ ""
  | .renameProject id name => online s ∧ projectExists s id ∧ name ≠ ""
  | .commitInput a k b => admissible s a k b
  | .accept a k b r => r = .root a k ∧ admissible s a k b
  | .spawn a w => online s ∧ sessionExists s a ∧ highest s < w.id
  | .delegate p r w _ src => online s ∧ live s p ∧ owns s src p ∧ (∃ k, r = .child p k) ∧ .spawn p.core w ∈ s ∧ original s r = none
  | .reply r _ src => online s ∧ live s r ∧ owns s src r ∧ (∃ a k, r = .root a k)
  | .follow r w _ => online s ∧ live s r ∧ assigned s r = some w
  | .publish r dest _ src => online s ∧ live s r ∧ owns s src r ∧ r.destination (assigned s) = some dest
  | .waitFor r _ src => online s ∧ phase s r = some .running ∧ owns s src r
  | .cancelIntent r => live s r
  | .cancel r => online s ∧ live s r ∧ intent s r
  | .cancelAck r => phase s r = some .cancelled
  | .propose c src => online s ∧ live s c.request ∧ owns s src c.request
  | .registerCall c => online s ∧ live s c.request ∧ access s c ∧ (∃ src, .propose c src ∈ s) ∧
      .registerCall c ∉ s ∧ d.authorized (s.count .authorityUpdate) c
  | .issue c => live s c.request ∧ access s c ∧ (∃ src, .propose c src ∈ s) ∧ permit s c ∧ .issue c ∉ s ∧
      d.available c ∧ d.authorized (s.count .authorityUpdate) c
  | .deviceReply c o => .issue c ∈ s ∧ d.receipt c = some o
  | .receive c o => online s ∧ .issue c ∈ s ∧ arrived s c o ∧ .receive c o ∉ s
  | .receiptAck c o => .receive c o ∈ s
  | .tick a => online s ∧ served s a < (directory s).tail a ∧ active s a = none
  | .wake r a k ticket cause => online s ∧ live s r ∧ (job s r).map (fun j => (j.actor,j.slot)) = some (a,k) ∧
      ticket = (directory s).tail a ∧ wakeAllowed d s r cause
  | .endTurn src => active s src.actor = some src
  | .reviseMessage a k n text => online s ∧ editable s a k n text
  | .redoFrom a cut n fresh text => online s ∧ editable s a cut n text ∧
      cut < fresh ∧ fresh = s.length + 1 ∧ original s (.root a fresh) = none ∧ settledCut s a cut fresh
  | .restart | .storeConnection _ | .authorityUpdate => True
  | .startWork _ => False -- FIFO dispatch is the tick that crosses the request's ticket

def inbox (s : State) (w : Actor) (r : Request) (b : Body) :=
  .follow r w b ∈ s ∨ (assigned s r = some w ∧ original s r = some b)

def model (d : Device) : Model State where
  initial s := s = []
  step s e t := Guard d s e ∧ t = e :: s
  env := ⟨fun s => online s, fun _ c => d.available c, fun s c => d.authorized (s.count .authorityUpdate) c,
    fun s c o => arrived s c o⟩
  isCore s a := sessionExists s a
  workerOf s w a := .spawn a w ∈ s
  assigned := assigned
  original := original
  phase := phase
  visiblePhase := phase
  ready s r := phase s r = some .queued
  answered s r b := ∃ src, .reply r b src ∈ s
  inbox := inbox
  delivered s d r n := ∃ src, .publish r d n src ∈ s
  issued s c := .issue c ∈ s
  confirmed s c o := .receive c o ∈ s
  proposed s c := ∃ src, .propose c src ∈ s
  cancelPending s r := intent s r
  registered s c := .registerCall c ∈ s
  sendPermit s c := permit s c
  ticket s r := (job s r).map fun j => (j.actor,j.slot)
  served := served
  active := active

theorem enabled {d s e} (g : Guard d s e) : Enabled (model d) s e := ⟨_, g, rfl⟩

end DL.Runtime
