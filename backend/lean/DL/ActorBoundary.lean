import DL.AgentPump
import DL.AgentMailbox

namespace DL.ActorBoundary

inductive Edge where
  | idle | modelReturned | receiptStored | busy
  deriving DecidableEq

inductive Next where
  | keep | reconsider | rotate
  deriving DecidableEq

/-- A full Router page can rotate into the committed context ledger, but only
    at a successful model boundary. Rotation commits no model action. A short
    page is restored in front of later arrivals and captured again. -/
def next (edge : Edge) (pending : Bool) (size : Nat) : Next :=
  if !pending then .keep else match edge with
  | .busy => .keep
  | .modelReturned => if size ≥ AgentRouting.batchLimit then .rotate else .reconsider
  | .idle | .receiptStored => .reconsider

def ready (router : Bool) (why : String) (mail joined : Bool) : Bool :=
  if router && why == AgentPump.mailboxWait then mail
  else if why == "child" then joined else false

def page (xs : List α) := xs.take AgentRouting.batchLimit

/-- Owner follow-ups and direct child results are bound to their root. A
    session-wide connector event can be handled by either kind of Router. -/
def routedTo (r : Option Request) (destination : Option Request) : Bool :=
  destination.isNone || r == destination

def captureFor (r : Option Request) (mail : List (Option Request × Nat)) :=
  page (mail.filter fun (destination, _) => routedTo r destination)

def discardFor (r : Request) (mail : List (Option Request × Nat)) :=
  mail.filter fun (destination, _) => destination != some r

/-- Owner content comes from the effective (possibly edited) inputs, not the
    Trigger's copy of the original text. Ordinal zero is the root input. -/
def visibleFollowUps (firstUncaptured : Option Nat) (inputs : List α) : List α :=
  match firstUncaptured with
  | none => inputs
  | some n => inputs.take (n - 1)

/-- Immutable ascending inbox prefix, with a cutoff fixed at reservation.
    Success acknowledges the prefix, even if a later suffix has since arrived. -/
def acknowledge (ok : Bool) (page rest : List α) : List α :=
  if ok then rest else page ++ rest

/-- A released native batch has no additional action authority. Issued calls
    are in an independent receipt ledger and are not in `unsent`. -/
def unsentAfter (mail : Bool) (unsent : List α) : List α :=
  if mail then [] else unsent

/-- Posting in a subscribed channel can notify the Router of the author's
    live interactive root. The notification does not extend channel access. -/
def notifyRouter (worker routerSubscribed interactive : Bool) : Bool :=
  worker && routerSubscribed && interactive

def workerMayClaim (turnIdle atBoundary waitingForChild : Bool) : Bool :=
  turnIdle || (atBoundary && !waitingForChild)

def stopTargets (core : Actor) (jobs : List (Request × Bool)) : List (Request × Bool) :=
  jobs.filter fun (r, live) => r.core == core && live

inductive TranscriptItem where
  | input (key : Nat) | follow (key : Nat) | reply (key : Nat)
  deriving DecidableEq

def transcriptItem (core : Actor) : DL.Event → Option TranscriptItem
  | .accept a key _ _ => if a == core then some (.input key) else none
  | .follow (.root a key) _ _ => if a == core then some (.follow key) else none
  | .reply (.root a key) _ _ => if a == core then some (.reply key) else none
  | _ => none

def transcriptOrder (core : Actor) (s : Runtime.State) : List TranscriptItem :=
  s.reverse.filterMap (transcriptItem core)

inductive ToolMark where
  | pending | issued | settled
  deriving DecidableEq

def settle : ToolMark → ToolMark
  | .issued => .settled
  | other => other

def canIssue (mark : ToolMark) (edge : Edge) (pending : Bool) : Bool :=
  mark == .pending && next edge pending 0 == .keep

theorem workerMailYields (d : Thread.Directory) (ts : Thread.State) (slot : AgentMailbox.Slot)
    (through : Nat) (index : List AgentMailbox.Target)
    (mail : (AgentMailbox.Batch.page d ts slot through index).isEmpty = false) :
    let pending := !(AgentMailbox.Batch.page d ts slot through index).isEmpty
    next .busy pending 0 = .keep ∧
    next .modelReturned pending 0 = .reconsider ∧
    canIssue .pending .receiptStored pending = false ∧
    ready false "child" pending false = false := by
  simp [mail, next, canIssue, ready, AgentRouting.batchLimit]

theorem channelPostReachesWorkerBoundary {d s scope m id out worker}
    (fresh : s.source (scope,m.author,m.sourceKey) = none)
    (posted : Thread.append d s scope m = .ok (id,out))
    (member : Thread.mayRead d s scope (.worker worker) = true)
    (peer : m.author ≠ .worker worker) :
    let target : AgentMailbox.Target := ⟨scope.1,worker,scope.2,id⟩
    AgentMailbox.Batch.page d out target.slot id [target] = [target] ∧
    next .busy true 0 = .keep ∧
    next .modelReturned true 0 = .reconsider ∧
    canIssue .pending .receiptStored true = false := by
  obtain ⟨read, inbox, message⟩ := Thread.Channel.channelPostDelivers fresh posted member peer
  refine ⟨?_, rfl, rfl, rfl⟩
  simp [AgentMailbox.Batch.page, AgentMailbox.Batch.limit, AgentMailbox.deliverable,
    AgentMailbox.Target.sub, read, inbox, message]

structure Contract : Prop where
  busyOnlyQueues : ∀ has size, next .busy has size = .keep
  idleWakes : ∀ size, next .idle true size = .reconsider
  shortReplyYields : ∀ size, size < AgentRouting.batchLimit → next .modelReturned true size = .reconsider
  fullReplyRotates : ∀ size, AgentRouting.batchLimit ≤ size → next .modelReturned true size = .rotate
  afterReceiptYields : ∀ size, next .receiptStored true size = .reconsider
  routerDoesNotJoin : ∀ mail joined, ready true AgentPump.mailboxWait mail joined = mail
  workerJoins : ∀ mail joined, ready false "child" mail joined = joined
  backgroundJoins : ∀ mail joined, ready true "child" mail joined = joined
  boundedFifo : ∀ (xs : List Nat), (page xs).length ≤ AgentRouting.batchLimit ∧
    page xs ++ xs.drop AgentRouting.batchLimit = xs
  atomic : ∀ (page rest arrivals : List Nat),
    acknowledge false page (rest ++ arrivals) = page ++ rest ++ arrivals ∧
    acknowledge true page (rest ++ arrivals) = rest ++ arrivals
  stopScoped : ∀ core jobs r live, (r, live) ∈ stopTargets core jobs → r.core = core ∧ live = true
  workerClaimDuringTask : ∀ wait, workerMayClaim false true wait = !wait
  noOtherRoot : ∀ r mail dst id, (some dst, id) ∈ captureFor r mail → r = some dst
  cancelKeepsOtherMail : ∀ r mail dst id, dst ≠ some r → (dst, id) ∈ mail → (dst, id) ∈ discardFor r mail
  oldSuffixNeverIssues : ∀ (actions : List Nat), unsentAfter true actions = []
  channelScoped : ∀ worker subscribed live, notifyRouter worker subscribed live = true →
    worker = true ∧ subscribed = true ∧ live = true
  noFutureFollowUp : ∀ (xs : List Body) n, (visibleFollowUps (some n) xs).length ≤ n - 1
  workerPages : AgentMailbox.Batch.Contract

theorem verified : Contract := by
  constructor
  · intro has size; cases has <;> rfl
  · intro; rfl
  · intro size short; simp [next, Nat.not_le.mpr short]
  · intro size full; simp [next, full]
  · intro; rfl
  · intros; simp [ready]
  · intros; simp [ready]
  · intros; simp [ready, AgentPump.mailboxWait]
  · intro xs; exact ⟨by simp [page, Nat.min_le_left], List.take_append_drop ..⟩
  · intros; simp [acknowledge, List.append_assoc]
  · intro core jobs r live h
    simpa [stopTargets] using (List.mem_filter.mp h).2
  · intro; rfl
  · intro r mail dst id seen
    have h := (List.mem_filter.mp (List.mem_of_mem_take seen)).2
    simpa [routedTo] using h
  · intro r mail dst id ne seen
    exact List.mem_filter.mpr ⟨seen, by simp [ne]⟩
  · intro; rfl
  · intro worker subscribed live h
    simpa [notifyRouter, Bool.and_eq_true, and_assoc] using h
  · intros; simp [visibleFollowUps, Nat.min_le_left]
  · exact AgentMailbox.Batch.verified

/-- Neither of two separate follow-ups depends on the single live Worker. -/
theorem twoFollowUps (a b : Nat) :
    let first := page [a]
    let rest := acknowledge true first [b]
    ready true AgentPump.mailboxWait (!first.isEmpty) false = true ∧
    ready true AgentPump.mailboxWait (!(page rest).isEmpty) false = true ∧
    ready false "child" true false = false ∧ acknowledge true (page rest) [] = [] := by
  exact ⟨rfl, rfl, rfl, rfl⟩

/-- A message can arrive during the first issue. It cannot mutate that issue;
    the receipt advances it once, and the unsettled suffix has no send authority. -/
theorem firstReceiptBeforeMail :
    canIssue .pending .idle false = true ∧
    next .busy true 0 = .keep ∧
    settle .issued = .settled ∧ settle (settle .issued) = settle .issued ∧
    canIssue (settle .issued) .receiptStored false = false ∧
    canIssue .pending .receiptStored true = false := by
  decide

theorem noWorkerTranscript (a w : Actor) (key n : Nat) (body : Body) (src : Turn) :
    transcriptItem a (.delegate (.root a key) (.child (.root a key) n) w body src) = none ∧
    transcriptItem a (.waitFor (.root a key) AgentPump.mailboxWait src) = none := by
  exact ⟨rfl, rfl⟩

end DL.ActorBoundary
