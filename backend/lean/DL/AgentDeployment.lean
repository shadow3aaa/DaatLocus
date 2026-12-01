import DL.AgentRouting

namespace DL.AgentDeployment

inductive Controller where | local (device : Nat) | cloud (account : Nat)
  deriving DecidableEq

structure Lease where
  core : Actor
  controller : Controller
  epoch : Nat
  deriving DecidableEq

inductive Wait where
  | runnable | children | assessment | approval | tool (invocation : Nat)
  | device (id : Nat) | reconcile (invocation : Nat) | done
  deriving DecidableEq

structure Task where
  request : Request
  actor : Actor
  waiting : Wait
  workerIncarnation : Nat

structure Record where
  call : AgentTool.Entry
  device : Option Nat

/-- This is persisted independently of compute or device memory. The MCP
    connection, Provider request, credentials, PTY, and filesystem are not
    checkpoint members. Tool records contain effect history, not process IDs. -/
structure Checkpoint where
  router : AgentRouting.Router
  threads : Thread.State
  reviews : AgentTool.Reviews
  tasks : List Task
  calls : List Record

structure State where
  lease : Lease
  checkpoint : Checkpoint
  online : Nat → Bool

def current (s : State) (token : Lease) : Bool := token == s.lease

def holder (s : State) (core : Actor) (controller : Controller) (epoch : Nat) : Bool :=
  current s ⟨core, controller, epoch⟩

def available (s : State) : AgentTool.Location → Bool
  | .controller => true
  | .device id => s.online id

def reportOnline (s : State) (device : Nat) (on : Bool) : State :=
  { s with online := Thread.put s.online device on }

def pauseForDevice (s : State) (device : Nat) (task : Task) : Task :=
  if s.online device then task else { task with waiting := .device device }

def stillUnsettled (entry : AgentTool.Entry) : Bool :=
  entry.issuedAt.isSome && entry.phase != .settled

def lookupCall (cp : Checkpoint) (id : Nat) : Option Record :=
  cp.calls.find? (fun r => r.call.call.id == id)

def replaceCall (cp : Checkpoint) (id : Nat) (record : Record) : Checkpoint :=
  { cp with calls := cp.calls.map (fun r => if r.call.call.id == id then record else r) }

def executionDevice : AgentTool.Location → Option Nat
  | .controller => none
  | .device id => some id

/-- The trusted backend allocates the invocation ID and supplies the actor from
    its turn. The write-once record is retained even after settling. -/
def stageCall (s : State) (token : Lease) (dir : AgentTool.Directory) (role : AgentTool.Role)
    (definition : AgentTool.Definition) (call : AgentTool.Call) : Option State := do
  if !(current s token && call.request.core == s.lease.core && (lookupCall s.checkpoint call.id).isNone) then none else
  let entry ← AgentTool.propose dir role definition call
  let record : Record := ⟨entry, executionDevice definition.location⟩
  pure { s with checkpoint := { s.checkpoint with calls := record :: s.checkpoint.calls } }

def registerCall (s : State) (token : Lease) (dir : AgentTool.Directory) (id : Nat) : Option State := do
  if !current s token then none else
  let record ← lookupCall s.checkpoint id
  let entry ← AgentTool.register dir s.checkpoint.reviews.grants record.call
  pure { s with checkpoint := replaceCall s.checkpoint id { record with call := entry } }

/-- The output is a send permit, not a dispatch by itself. The updated
    checkpoint must commit under `token` before forwarding this permit. -/
def issueCall (s : State) (token : Lease) (dir : AgentTool.Directory) (id : Nat) : Option (State × Record) := do
  if !current s token then none else
  let record ← lookupCall s.checkpoint id
  let entry ← AgentTool.issue { dir with available := available s }
    s.checkpoint.reviews.grants token.epoch record.call
  let sent := { record with call := entry }
  pure ({ s with checkpoint := replaceCall s.checkpoint id sent }, sent)

/-- The controller submitting the receipt must be current. The receipt itself
    carries the original issue epoch, which may predate a handoff. -/
def settleCall (s : State) (token : Lease) (port : AgentTool.ReceiptPort) (receipt : AgentTool.Receipt) : Option State := do
  if !current s token then none else
  let record ← lookupCall s.checkpoint receipt.invocation
  let entry ← AgentTool.receive port record.call receipt
  pure { s with checkpoint := replaceCall s.checkpoint receipt.invocation { record with call := entry } }

def releaseRouterBatch (s : State) (token : Lease) (dir : Thread.Directory) (epoch : Nat)
    (decisions : List AgentRouting.Decision) : Option State := do
  if !current s token then none else
  let (router, _) ← AgentRouting.commit dir s.checkpoint.threads s.checkpoint.router epoch decisions
  pure { s with checkpoint := { s.checkpoint with router } }

def claimRouterNotice (s : State) (token : Lease) (key : AgentRouting.ActionKey) :
    Option (State × AgentRouting.Decision) := do
  if !current s token then none else
  let (router, decision) ← AgentRouting.claimExternal s.checkpoint.router key token.epoch
  pure ({ s with checkpoint := { s.checkpoint with router } }, decision)

def settleRouterNotice (s : State) (token : Lease) (receipt : AgentRouting.NoticeReceipt)
    (authentic : AgentRouting.NoticeReceipt → Bool) : Option State := do
  if !current s token then none else
  let router ← AgentRouting.settleExternal s.checkpoint.router receipt authentic
  pure { s with checkpoint := { s.checkpoint with router } }

/-- The returned local action must be applied in the transaction that commits
    the updated checkpoint, not as a second durable write. -/
def settleRouterLocal (s : State) (token : Lease) (key : AgentRouting.ActionKey) :
    Option (State × AgentRouting.Decision) := do
  if !current s token then none else
  let (router, decision) ← AgentRouting.settleLocal s.checkpoint.router key
  pure ({ s with checkpoint := { s.checkpoint with router } }, decision)

def observed (entries : List Record) (id : Nat) : Bool :=
  entries.any fun r => r.call.call.id == id && r.call.phase == .settled

def resumeDevice (s : State) (device : Nat) (unknown : Option Nat) (task : Task) : Task :=
  if s.online device && task.waiting == .device device then
    match unknown with
    | some id => if observed s.checkpoint.calls id then { task with waiting := .runnable }
        else { task with waiting := .reconcile id }
    | none => { task with waiting := .runnable }
  else task

def fenceRecord (r : Record) : Record :=
  { r with call := AgentTool.loseContinuation r.call }

def fenceTask (task : Task) : Task :=
  match task.waiting with
  | .tool id => { task with waiting := .reconcile id }
  | _ => task

def recoverCompute (cp : Checkpoint) : Checkpoint :=
  { cp with
    router := AgentRouting.recover cp.router, calls := cp.calls.map fenceRecord, tasks := cp.tasks.map fenceTask }

def restart (s : State) (token : Lease) : Option State :=
  if current s token then
    some { s with
      lease := { s.lease with epoch := s.lease.epoch + 1 }
      checkpoint := recoverCompute s.checkpoint }
  else none

inductive Transfer where | attach (cloudAccount : Nat) | detach (device : Nat)

def target : Controller → Transfer → Option Controller
  | .local _, .attach account => some (.cloud account)
  | .cloud _, .detach device => some (.local device)
  | _, _ => none

structure Handoff where
  state : State
  stopRequests : List Nat -- invocations for which stop may be requested

def stoppable (r : Record) : Bool :=
  stillUnsettled r.call && (r.call.definition.duration matches .background true)

/-- Fencing is a compare-and-commit at the durable authority store. Stopping
    happens after fencing. It is an advisory effect, not proof of termination.
    Target credentials and environment must be supplied separately. -/
def transfer (s : State) (old : Lease) (direction : Transfer) : Option Handoff := do
  if !current s old then none else
  let next ← target s.lease.controller direction
  let t := { s with
    lease := ⟨s.lease.core, next, s.lease.epoch + 1⟩
    checkpoint := recoverCompute s.checkpoint }
  pure ⟨t, (s.checkpoint.calls.filter stoppable).map (fun r => r.call.call.id)⟩

structure AuthorityPort where
  accepted : Lease → Nat → Prop
  committedLease : Nat → Lease
  daemonAccepted : Nat → Lease → Nat → Prop
  durableIssue : Nat → Lease → Prop

structure PlatformAssumptions (p : AuthorityPort) : Prop where
  conditionalCommit : ∀ token revision, p.accepted token revision → p.committedLease revision = token
  runnerFenced : ∀ device token revision, p.daemonAccepted device token revision →
    p.accepted token revision ∧ p.durableIssue device token

structure Contract : Prop where
  singleAdvancer : ∀ s a b, current s a = true → current s b = true → a = b
  localDoesNotRequireCloud : ∀ s device, s.lease.controller = .local device →
    available s .controller = true
  offlineWaits : ∀ s id task, s.online id = false → (pauseForDevice s id task).waiting = .device id
  unresolvedWaits : ∀ s dev id task, s.online dev = true → task.waiting = .device dev →
    observed s.checkpoint.calls id = false → (resumeDevice s dev (some id) task).waiting = .reconcile id
  restartKeepsState : ∀ s token out, restart s token = some out →
    out.checkpoint.threads = s.checkpoint.threads ∧ out.checkpoint.reviews = s.checkpoint.reviews ∧
    out.checkpoint.router.committed = s.checkpoint.router.committed ∧
    out.checkpoint.router.backlog = AgentRouting.activeEvents s.checkpoint.router ++ s.checkpoint.router.backlog
  handoffFences : ∀ s old direction out, transfer s old direction = some out →
    current out.state old = false ∧ out.state.lease.epoch = s.lease.epoch + 1 ∧
    out.state.lease.core = s.lease.core
  handoffPreservesProgress : ∀ s old direction out, transfer s old direction = some out →
    out.state.checkpoint.threads = s.checkpoint.threads ∧ out.state.checkpoint.reviews = s.checkpoint.reviews ∧
    out.state.checkpoint.tasks = s.checkpoint.tasks.map fenceTask ∧
    out.state.checkpoint.calls = s.checkpoint.calls.map fenceRecord ∧
    out.state.checkpoint.router.outbox = s.checkpoint.router.outbox.map AgentRouting.recoverAction
  noReplayAfterHandoff : ∀ s old direction out record dir gs epoch,
    transfer s old direction = some out → record ∈ out.state.checkpoint.calls →
    AgentTool.issue dir gs epoch record.call = none
  duplicateIdRefused : ∀ s token dir role defn call row, lookupCall s.checkpoint call.id = some row →
    stageCall s token dir role defn call = none
  oldControllerCannotAdvance : ∀ s old direction out dir threadDir id port receipt actions epoch key notice authentic,
    transfer s old direction = some out →
    registerCall out.state old dir id = none ∧ issueCall out.state old dir id = none ∧
    settleCall out.state old port receipt = none ∧ releaseRouterBatch out.state old threadDir epoch actions = none ∧
    claimRouterNotice out.state old key = none ∧ settleRouterNotice out.state old notice authentic = none ∧
    settleRouterLocal out.state old key = none
  forwardedOnlyWithIssue : ∀ p, PlatformAssumptions p → ∀ device token revision,
    p.daemonAccepted device token revision → p.committedLease revision = token ∧ p.durableIssue device token

end DL.AgentDeployment

namespace DL.AgentWatchdog
open AgentDeployment (Task Record Wait)

inductive Infra where | healthy | unavailable | timedOut | failedRecovery
  deriving DecidableEq
inductive Semantic where | progressed | idle | drifted | indeterminate
  deriving DecidableEq
inductive Action where
  | none | retryInfrastructure (after : Nat) | assess | remind | restartWorker | escalate
  deriving DecidableEq

structure Config where
  supervisor : Actor
  target : Actor
  interval : Nat
  stallWindow : Nat
  maxInfraRetries : Nat
  maxWorkerRestarts : Nat

structure Check where
  timer : Nat
  now : Nat
  lastProgress : Nat
  infra : Infra
  safeToRetry : Bool -- derives from the adapter outcome, not model instructions
  unresolvedCalls : Bool

structure State where
  lastTimer : Option Nat := none
  nextDue : Nat := 0
  infraAttempts : Nat := 0
  workerRestarts : Nat := 0
  assessment : Option Nat := none

def due (cfg : Config) (s : State) (check : Check) : Bool :=
  cfg.supervisor != cfg.target && cfg.interval > 0 && s.nextDue ≤ check.now &&
  (match s.lastTimer with | none => true | some id => id < check.timer)

def recovery (cfg : Config) (s : State) (check : Check) : Action :=
  if !check.safeToRetry || check.unresolvedCalls || s.infraAttempts ≥ cfg.maxInfraRetries then .escalate
  else .retryInfrastructure (check.now + cfg.interval * (s.infraAttempts + 1))

def tick (cfg : Config) (s : State) (check : Check) : State × Action :=
  if !due cfg s check then (s, .none)
  else
    let next := { s with lastTimer := some check.timer, nextDue := check.now + cfg.interval, assessment := none }
    if check.infra != .healthy then
      match recovery cfg s check with
      | .retryInfrastructure atTime =>
        ({ next with infraAttempts := next.infraAttempts + 1, nextDue := atTime }, .retryInfrastructure atTime)
      | _ => (next, .escalate)
    else if check.lastProgress + cfg.stallWindow ≤ check.now then
      ({ next with infraAttempts := 0, assessment := some check.timer }, .assess)
    else ({ next with infraAttempts := 0 }, .none)

def decide (cfg : Config) (s : State) (timer : Nat) (v : Semantic) (unresolved : Bool) : State × Action :=
  if s.assessment != some timer then (s, .none)
  else
    let next := { s with assessment := none }
    match v with
    | .progressed => ({ next with workerRestarts := 0 }, .none)
    | .indeterminate => (next, .escalate)
    | .idle => (next, .remind)
    | .drifted =>
      if unresolved || s.workerRestarts ≥ cfg.maxWorkerRestarts then (next, .escalate)
      else ({ next with workerRestarts := next.workerRestarts + 1 }, .restartWorker)

def restartWorker (t : Task) : Task :=
  { (AgentDeployment.fenceTask t) with workerIncarnation := t.workerIncarnation + 1 }

structure Contract : Prop where
  externalSupervisor : ∀ cfg s check, cfg.supervisor = cfg.target → tick cfg s check = (s, .none)
  retrySafe : ∀ cfg s check n, recovery cfg s check = .retryInfrastructure n →
    check.safeToRetry = true ∧ check.unresolvedCalls = false ∧ s.infraAttempts < cfg.maxInfraRetries
  duplicateTimerQuiet : ∀ cfg s check, s.lastTimer = some check.timer → tick cfg s check = (s, .none)
  staleAssessmentQuiet : ∀ cfg s id v flag, s.assessment ≠ some id → decide cfg s id v flag = (s, .none)
  semanticRestartSafe : ∀ cfg s id v unresolved out, decide cfg s id v unresolved = (out, .restartWorker) →
    unresolved = false ∧ v = .drifted ∧ s.workerRestarts < cfg.maxWorkerRestarts
  restartKeepsIdentity : ∀ t, (restartWorker t).actor = t.actor ∧ (restartWorker t).request = t.request ∧
    (restartWorker t).workerIncarnation = t.workerIncarnation + 1

end DL.AgentWatchdog
