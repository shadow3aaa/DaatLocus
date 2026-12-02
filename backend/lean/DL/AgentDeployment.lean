import DL.AgentNoticeOutbox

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
inductive SettleRouterLocal (dev : Runtime.Device) (dir : Thread.Directory) (s : State)
    (token : Lease) (key : AgentRouting.ActionKey) (before : Runtime.State) :
    State → Runtime.State → AgentRouting.LocalResult → Prop where
  | commit : current s token = true → key.core = s.lease.core →
    AgentRouting.LocalCommit dev dir s.checkpoint.threads before s.checkpoint.router key after router result →
    SettleRouterLocal dev dir s token key before { s with checkpoint := { s.checkpoint with router } }
      after result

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
    claimRouterNotice out.state old key = none ∧ settleRouterNotice out.state old notice authentic = none
  oldControllerCannotApply : ∀ s old direction out dev dir key before next after result,
    transfer s old direction = some out →
    ¬ SettleRouterLocal dev dir out.state old key before next after result
  forwardedOnlyWithIssue : ∀ p, PlatformAssumptions p → ∀ device token revision,
    p.daemonAccepted device token revision → p.committedLease revision = token ∧ p.durableIssue device token

namespace WorkspaceHandoff

/-- The native SQLite adapter has one writer for the whole event log. Its
    lease consequently fences the whole workspace, not individual Actors.
    The authority stores a verifier, not the bearer capability. -/
structure Authority where
  controller : Controller
  epoch : Nat
  verifier : Option String
  deriving DecidableEq

def initial : Authority := ⟨.local 0, 0, none⟩

def mayOpen (durable : Authority) (supplied : Option Authority) : Bool :=
  match supplied with
  | none => durable == initial
  | some token => durable.verifier.isSome && durable == token

structure Installation where
  authority : Authority
  checkpoint : Checkpoint

def validTarget : Controller → Bool
  | .local id | .cloud id => id > 0 && id ≤ Thread.maxId

structure Prepared where
  workspace : String
  epoch : Nat
  controller : Controller
  verifier : String

/-- The target can keep the prepared capability before the commit. The old
    process need not survive the commit in order to deliver its successor. -/
def usesPreparation (workspace : String) (s : Authority) (direction : Transfer) (p : Prepared) : Bool :=
  p.workspace == workspace && p.epoch == s.epoch + 1 && target s.controller direction == some p.controller

def stage (s : Installation) (captured : Authority) (direction : Transfer) (verifier : String) : Option Installation :=
  if s.authority != captured || captured.epoch ≥ Thread.maxId || verifier.isEmpty then none else
  match target captured.controller direction with
  | none => none
  | some next => if validTarget next then
      some ⟨⟨next, captured.epoch + 1, some verifier⟩, recoverCompute s.checkpoint⟩ else none

structure PostCommit where
  lease : Authority
  requestStop : Bool

/-- Lease rotation and recovery commit together. Only the successful writer
    may request a stop, which is not an acknowledgement of termination. -/
def publish (s : Installation) (staged : Option Installation) (committed : Bool) : Installation × Option PostCommit :=
  if committed then staged.map (fun n => (n, some ⟨n.authority, true⟩)) |>.getD (s, none) else (s, none)

structure Volatile where
  processes : List Nat := []
  workspace : Option String := none
  credentials : List String := []

def reopen (s : Installation) (token : Authority) : Option (Checkpoint × Volatile) :=
  if mayOpen s.authority (some token) then some (s.checkpoint, {}) else none

/-- Standard SQLite exclusivity on a supported local filesystem. This is not
    a claim about a database copied to another authority or a network volume. -/
structure SQLitePort where
  held : Nat → Prop
  committed : Authority → Installation → Prop

structure SQLiteAssumptions (p : SQLitePort) : Prop where
  exclusiveHandle : ∀ a b, p.held a → p.held b → a = b
  conditionalCommit : ∀ captured staged, p.committed captured staged → p.held captured.epoch

structure Contract : Prop where
  exactOpen : ∀ durable token, mayOpen durable (some token) = true → durable = token
  preparedScope : ∀ workspace s direction p, usesPreparation workspace s direction p = true →
    p.workspace = workspace ∧ p.epoch = s.epoch + 1 ∧ target s.controller direction = some p.controller
  unmanagedOnly : ∀ durable, mayOpen durable none = true → durable = initial
  noStaleCommit : ∀ s captured direction verifier, s.authority ≠ captured → stage s captured direction verifier = none
  fenceBeforeStop : ∀ s cap dir verifier ok out cmd,
    publish s (stage s cap dir verifier) ok = (out, some cmd) →
    ok = true ∧ cmd.requestStop = true ∧ cmd.lease = out.authority ∧
    mayOpen out.authority (some cap) = false ∧ mayOpen out.authority none = false ∧
    out.authority.epoch = cap.epoch + 1 ∧ out.checkpoint = recoverCompute s.checkpoint
  failureInert : ∀ s n, publish s n false = (s, none)
  stateOnly : ∀ s token cp memory, reopen s token = some (cp, memory) →
    cp = s.checkpoint ∧ memory.processes = [] ∧ memory.workspace = none ∧ memory.credentials = []

private theorem staged {s cap dir verifier out} (h : stage s cap dir verifier = some out) :
    ∃ ctrl, out = ⟨⟨ctrl, cap.epoch + 1, some verifier⟩, recoverCompute s.checkpoint⟩ := by
  unfold stage at h
  split at h <;> try contradiction
  cases pick : target cap.controller dir with
  | none => simp [pick] at h
  | some ctrl =>
    simp only [pick] at h
    split at h <;> try contradiction
    exact ⟨ctrl, (Option.some.inj h).symm⟩

theorem verified : Contract := by
  constructor
  · intro s token h; simp [mayOpen, Bool.and_eq_true] at h; exact h.2
  · intro workspace s direction p h
    simpa [usesPreparation, Bool.and_eq_true, beq_iff_eq, and_assoc] using h
  · intro s h; simpa [mayOpen] using h
  · intro s cap dir v stale; simp [stage, stale]
  · intro s cap dir verifier ok out cmd h
    cases ok <;> simp [publish] at h
    cases yes : stage s cap dir verifier with
    | none => simp [yes] at h
    | some res =>
      simp [yes] at h
      obtain ⟨rfl,rfl⟩ := h
      obtain ⟨ctrl,rfl⟩ := staged yes
      have noOld : (⟨ctrl, cap.epoch + 1, some verifier⟩ : Authority) ≠ cap := by
        intro same
        have epoch := congrArg Authority.epoch same
        simp at epoch
      have noDefault : (⟨ctrl, cap.epoch + 1, some verifier⟩ : Authority) ≠ initial := by
        intro same
        have secret := congrArg Authority.verifier same
        simp [initial] at secret
      exact ⟨rfl, rfl, rfl, by simp [mayOpen, noOld], by simp [mayOpen, noDefault], rfl, rfl⟩
  · intros; rfl
  · intro s token cp memory h
    unfold reopen at h
    split at h <;> try contradiction
    cases Option.some.inj h
    exact ⟨rfl,rfl,rfl,rfl⟩

end WorkspaceHandoff

namespace RemoteAuthority

open WorkspaceHandoff (Authority Installation Prepared Volatile mayOpen)

inductive Operation where
  | status | sessions | newSession | submit | cancelTask | advance | task | prepare | handoff
  | configureGithub | pollGithub | githubPollStatus | setGithubReadGrant
  | activate | workerPermissionReviews | reviewWorkerPermission | setWorkerAutoReview | deleteWorker
  | githubCommentHead | approveGithubComment | startGithubComment | advanceGithubComment | githubCommentStatus
  | conversationNotices
  deriving DecidableEq

def maxRequestBytes : Nat := 65536
def maxTextBytes : Nat := 16384
def maxSessions : Nat := 32

def serveExisting (authority : Authority) : Bool :=
  authority.epoch != 0 && authority.verifier.isSome

def provisioned (authority : Authority) (localProvision : Option Authority) : Bool :=
  localProvision.any (fun token => mayOpen authority (some token))

def mayRelay (clientHTTPS serverLoopback : Bool) : Bool := clientHTTPS && serverLoopback

/-- The configured reverse proxy terminates authenticated TLS and forwards
    requests over private loopback. Only the trusted service host can open the
    database. Bearer confidentiality, not application checks, is external. -/
structure TransportPort where
  delivered : Nat → Prop
  receivedOverPrivateRoute : Nat → Prop

structure TransportAssumptions (port : TransportPort) : Prop where
  privateRoute : ∀ id, port.delivered id → port.receivedOverPrivateRoute id

/-- A host may select a private CA for its authority endpoint. It replaces
    public trust for this client only; failure never falls back to public CAs. -/
def acceptsPeer (privateCA : Bool) (hostname publicChain privateChain : Bool) : Bool :=
  hostname && (if privateCA then privateChain else publicChain)

/-- The authenticated controller can request scheduling and explicitly
    provision a host connector. Configuration credentials are not part of an
    execution plan or checkpoint. The wire never supplies facts or outcomes. -/
inductive WriteKind where | ordinary | settlement

structure State where
  installed : Installation
  generation : Nat

structure RequestScope where
  lease : Authority
  generation : Nat

def accepts (s : State) (scope : RequestScope) : Bool :=
  mayOpen s.installed.authority (some scope.lease) && s.generation == scope.generation

/-- `next` is a plan produced by the existing guarded execution writer, not
    decoded from the request. The transaction checks the captured verifier
    with the durable authority for every state write; no advance or receipt
    can use a request context minted under a superseded lease. -/
def commit (s : State) (scope : RequestScope) (_ : WriteKind)
    (next : Checkpoint) (committed : Bool) : State :=
  if committed && accepts s scope then
    {s with installed := {s.installed with checkpoint := next}} else s

def rotate (s : State) (scope : RequestScope) (workspace : String) (prepared : Prepared)
    (direction : Transfer) (committed : Bool) : Option State := do
  if !accepts s scope || !WorkspaceHandoff.usesPreparation workspace s.installed.authority direction prepared ||
      !committed || s.generation ≥ Thread.maxId then none else
  let next ← WorkspaceHandoff.stage s.installed scope.lease direction prepared.verifier
  some ⟨next, s.generation + 1⟩

def advanceEnabled (providerConfigured : Bool) : Bool := providerConfigured

/-- A stop is a trusted Owner command in one active Session. It does not
    require a configured Provider. The acknowledgement is for the logical
    cancellation only; it is not evidence that a native process has exited. -/
def acceptsStop (scopeCurrent active : Bool) (core : Actor) (r : Request) : Bool :=
  scopeCurrent && active && core == r.core

def ownerNeedsWriter : Operation → Bool
  | .reviewWorkerPermission | .setWorkerAutoReview | .deleteWorker
  | .approveGithubComment | .startGithubComment | .advanceGithubComment => true
  | _ => false

/-- These controls never activate the writer implicitly. An explicit lease
    command can activate it even without a Provider. In particular reading or
    reviewing an application cannot append Restart or advance any task. -/
def ownerControlAllowed (op : Operation) (current active foreground : Bool)
    (session targetSession : Actor) : Bool :=
  current && active && session == targetSession && (!ownerNeedsWriter op || foreground)

def reviewPageLimit : Nat := 8

/-- Route credentials enter only through the host's startup provision, not
    through an Operation. Registration requires a current lease and an active
    Session, but does not activate the execution writer. -/
def noticeProvisionAllowed (authority : Authority) (localProvision : Option Authority)
    (active : Bool) : Bool :=
  provisioned authority localProvision && active

structure ConversationNotice where
  key : AgentRouting.ActionKey
  kind : AgentRouting.Notice
  text : String

def noticePageLimit : Nat := 32

def noticeCursorAllowed (core : Actor) (after : Option AgentRouting.ActionKey) : Bool :=
  after.all fun key => key.core == core && key.batch ≤ Thread.maxId

def noticeAfter (after : Option AgentRouting.ActionKey) (key : AgentRouting.ActionKey) : Bool :=
  after.all fun old => old.batch < key.batch || (old.batch == key.batch && old.index < key.index)

/-- Inbox contains committed local deliveries, ordered by (batch, index)
    within each Session. Read returns data only, not a successor state or a
    permit. Neither foreground execution nor a configured Provider is needed. -/
def conversationNotices (s : State) (scope : RequestScope) (active : Bool) (core : Actor)
    (after : Option AgentRouting.ActionKey) (limit : Nat) (inbox : List AgentNoticeOutbox.Permit) :
    Option (List ConversationNotice) := do
  if !(ownerControlAllowed .conversationNotices (accepts s scope) active false core core &&
      noticeCursorAllowed core after) then none else
    let rows := inbox.filterMap fun p =>
      if p.key.core == core && p.target == .conversation core && noticeAfter after p.key then
        some (⟨p.key,p.kind,p.text⟩ : ConversationNotice) else none
    some (rows.take (min limit noticePageLimit))

def maxResponseBytes : Nat := 1048576
def emptyNoticeReplyBytes : Nat := "{\"kind\":\"conversation_notices\",\"rows\":[]}".utf8ByteSize

/-- `jsonBytes` counts the actual compact encoding of one complete row, not
    the source text. Charge each row a comma, crediting the first comma once. -/
def noticeRowBudget : Nat := maxResponseBytes - emptyNoticeReplyBytes + 1
def noticeCost (jsonBytes : ConversationNotice → Nat) (row : ConversationNotice) : Nat :=
  jsonBytes row + 1

def noticePrefix (jsonBytes : ConversationNotice → Nat) (budget : Nat) :
    List ConversationNotice → List ConversationNotice
  | [] => []
  | n :: ns =>
    if noticeCost jsonBytes n ≤ budget then
      n :: noticePrefix jsonBytes (budget - noticeCost jsonBytes n) ns
    else []

def noticeCosts (jsonBytes : ConversationNotice → Nat) (page : List ConversationNotice) : Nat :=
  (page.map (noticeCost jsonBytes)).sum

def noticeReplyBytes (jsonBytes : ConversationNotice → Nat) (page : List ConversationNotice) : Nat :=
  emptyNoticeReplyBytes + (noticeCosts jsonBytes page - 1)

inductive NoticeReply where
  | rows (page : List ConversationNotice)
  | tooLarge (key : AgentRouting.ActionKey)

/-- A shortened page does not consume or skip a record. Only a first row that
    cannot fit on its own returns its key instead of a page. -/
def boundedNoticeReply (jsonBytes : ConversationNotice → Nat) (candidates : List ConversationNotice) : NoticeReply :=
  match candidates with
  | [] => .rows []
  | n :: _ => if noticeRowBudget < noticeCost jsonBytes n then .tooLarge n.key
    else .rows (noticePrefix jsonBytes noticeRowBudget candidates)

def conversationNoticeReply (s : State) (scope : RequestScope) (active : Bool) (core : Actor)
    (after : Option AgentRouting.ActionKey) (limit : Nat) (inbox : List AgentNoticeOutbox.Permit)
    (jsonBytes : ConversationNotice → Nat) : Option NoticeReply :=
  (conversationNotices s scope active core after limit inbox).map (boundedNoticeReply jsonBytes)

private theorem noticePrefix_bound (size : ConversationNotice → Nat) (budget : Nat)
    (input : List ConversationNotice) :
    let page := noticePrefix size budget input
    ∃ rest, input = page ++ rest ∧ noticeCosts size page ≤ budget ∧
      ∀ n tail, rest = n :: tail → budget < noticeCosts size page + noticeCost size n := by
  induction input generalizing budget with
  | nil => exact ⟨[], rfl, Nat.zero_le _, by simp⟩
  | cons n ns ih =>
    by_cases fits : noticeCost size n ≤ budget
    · obtain ⟨rest, decomp, small, next⟩ := ih (budget - noticeCost size n)
      refine ⟨rest, ?_, ?_, ?_⟩
      · simp only [noticePrefix, ite_eq_left fits, List.cons_append, List.cons.injEq, true_and]
        exact decomp
      · simp only [noticePrefix, ite_eq_left fits, noticeCosts, List.map_cons, List.sum_cons]
        unfold noticeCosts at small
        omega
      · intro row tail same
        have no := next row tail same
        simp only [noticePrefix, ite_eq_left fits, noticeCosts, List.map_cons, List.sum_cons]
        unfold noticeCosts at no
        omega
    · refine ⟨n :: ns, by simp [noticePrefix, fits], by simp [noticePrefix, fits, noticeCosts], ?_⟩
      intro row tail same
      cases same
      simpa [noticePrefix, fits, noticeCosts] using Nat.lt_of_not_ge fits

def commentHead (row : AgentRouting.ActionRow) :
    Option (AgentRouting.ActionKey × AgentRouting.Notice × String) :=
  match row.decision with
  | .tell kind .pullComment text =>
    if row.state == .pending && row.issuedAt.isNone && AgentRouting.proactive kind && Thread.fits 4096 text then
      some (row.key, kind, text) else none
  | _ => none

/-- Durable status is an observation of the exact key and channel, not a
    receipt supplied by the controller or inferred from volatile progress. -/
def commentStatusVisible (key : AgentRouting.ActionKey) (row : AgentRouting.ActionRow) : Bool :=
  key == row.key && (match row.decision with | .tell _ .pullComment _ => true | _ => false)

inductive CommentProgress where | preflight | notIssued | sending | finished
  deriving DecidableEq

def mayAdvanceComment : Option CommentProgress → Bool
  | some .preflight | some .sending => true
  | _ => false

structure Contract : Prop where
  peerBound : ∀ configured h pub priv, acceptsPeer configured h pub priv = true →
    h = true ∧ (if configured then priv = true else pub = true)
  staleCannotWrite : ∀ s scope k next ok,
    (scope.lease ≠ s.installed.authority ∨ scope.generation ≠ s.generation) → commit s scope k next ok = s
  failedWriteInert : ∀ s scope k next, commit s scope k next false = s
  reserveNothing : ∀ s scope ws p d, rotate s scope ws p d false = none
  rotationFences : ∀ s scope ws p d ok out,
    rotate s scope ws p d ok = some out →
    ok = true ∧ out.generation = s.generation + 1 ∧ accepts out scope = false ∧
    mayOpen out.installed.authority (some scope.lease) = false ∧
    out.installed.checkpoint = recoverCompute s.installed.checkpoint ∧
    ∀ k next durable, commit out scope k next durable = out
  missingProviderWaits : advanceEnabled false = false
  staleProvisionDenied : ∀ s scope ws p d ok out,
    rotate s scope ws p d ok = some out →
    provisioned out.installed.authority (some scope.lease) = false
  stopScoped : ∀ current active core r, acceptsStop current active core r = true →
    current = true ∧ active = true ∧ core = r.core ∧
      AgentRouting.stopAllowed AgentRouting.ownerPolicy
        ⟨.human 0, "", core, none, .conversation, "", [], false⟩ r = true
  ownerControlScoped : ∀ op current active foreground core target,
    ownerControlAllowed op current active foreground core target = true →
    current = true ∧ active = true ∧ core = target ∧ (ownerNeedsWriter op = true → foreground = true)
  commentHeadExact : ∀ row k kind text, commentHead row = some (k, kind, text) →
    row.key = k ∧ row.decision = .tell kind .pullComment text ∧ row.state = .pending ∧
    row.issuedAt = none ∧ AgentRouting.proactive kind = true ∧ Thread.fits 4096 text = true
  commentStatusExact : ∀ k row, commentStatusVisible k row = true →
    k = row.key ∧ ∃ kind text, row.decision = .tell kind .pullComment text
  noAdvanceFinishedComment : mayAdvanceComment none = false ∧
    mayAdvanceComment (some .notIssued) = false ∧ mayAdvanceComment (some .finished) = false
  noticeProvisionScoped : ∀ a host active, noticeProvisionAllowed a host active = true →
    active = true ∧ ∃ lease, host = some lease ∧ mayOpen a (some lease) = true
  noticePageScoped : ∀ s scope active core cursor limit inbox page,
    conversationNotices s scope active core cursor limit inbox = some page →
    accepts s scope = true ∧ active = true ∧ noticeCursorAllowed core cursor = true ∧
    page.length ≤ min limit noticePageLimit ∧ ∀ n ∈ page, ∃ p ∈ inbox,
      p.key.core = core ∧ p.target = .conversation core ∧ noticeAfter cursor p.key = true ∧
      n = ⟨p.key,p.kind,p.text⟩
  noticeReplyIsBoundedPrefix : ∀ size candidates page, boundedNoticeReply size candidates = .rows page →
    noticeReplyBytes size page ≤ maxResponseBytes ∧
    ∃ rest, candidates = page ++ rest ∧ (page = [] → candidates = []) ∧
      ∀ n tail, rest = n :: tail → maxResponseBytes < noticeReplyBytes size (page ++ [n])
  oversizedNoticeIsFirst : ∀ size candidates key, boundedNoticeReply size candidates = .tooLarge key →
    ∃ n tail, candidates = n :: tail ∧ key = n.key ∧ maxResponseBytes < noticeReplyBytes size [n]

/-- A host connector can commit an authenticated and scoped observation
    without a Provider or a controller bearer on the webhook. Its writer
    authority is checked in the observation transaction. -/
def ingressAllowed (current authenticated inScope : Bool) : Bool :=
  current && authenticated && inScope

theorem ingress_fenced {current authenticated inScope : Bool}
    (h : ingressAllowed current authenticated inScope = true) :
    current = true ∧ authenticated = true ∧ inScope = true := by
  simpa [ingressAllowed, Bool.and_eq_true, and_assoc] using h

theorem verified : Contract := by
  have deny (s : State) (scope : RequestScope) (bad : scope.lease ≠ s.installed.authority ∨ scope.generation ≠ s.generation) :
      accepts s scope = false := by
    rcases bad with bad | bad
    · have h : s.installed.authority ≠ scope.lease := Ne.symm bad
      simp [accepts, mayOpen, h]
    · have h : s.generation ≠ scope.generation := Ne.symm bad
      simp [accepts, h]
  constructor
  · intro configured h pub priv accepted
    cases configured <;> simpa [acceptsPeer, Bool.and_eq_true] using accepted
  · intro s scope k next ok bad; simp [commit, deny s scope bad]
  · intros; rfl
  · intros; simp [rotate]
  · intro s scope ws p d ok out h
    unfold rotate at h
    split at h <;> try contradiction
    rename_i guard
    cases staged : WorkspaceHandoff.stage s.installed scope.lease d p.verifier with
    | none => simp [staged] at h
    | some res =>
      simp [staged] at h
      subst out
      have current : accepts s scope = true := by cases check : accepts s scope <;> simp_all
      have eq : scope.generation = s.generation := by
        simp only [accepts, Bool.and_eq_true, beq_iff_eq] at current
        exact current.2.symm
      have stale : scope.generation ≠ s.generation + 1 := by omega
      have old := deny (⟨res,s.generation + 1⟩ : State) scope (.inr stale)
      have rotate := WorkspaceHandoff.verified.fenceBeforeStop s.installed scope.lease d p.verifier true res
        ⟨res.authority,true⟩ (by simp [WorkspaceHandoff.publish, staged])
      exact ⟨by cases ok <;> simp_all, rfl, old, rotate.2.2.2.1, rotate.2.2.2.2.2.2, by intros; simp [commit, old]⟩
  · rfl
  · intro s scope ws p d ok out h
    simp only [provisioned, Option.any_some]
    unfold rotate at h
    split at h <;> try contradiction
    cases staged : WorkspaceHandoff.stage s.installed scope.lease d p.verifier with
    | none => simp [staged] at h
    | some res =>
      simp [staged] at h
      subst out
      exact (WorkspaceHandoff.verified.fenceBeforeStop s.installed scope.lease d p.verifier true res
        ⟨res.authority,true⟩ (by simp [WorkspaceHandoff.publish, staged])).2.2.2.1
  · intro current active core r h
    simp only [acceptsStop, Bool.and_eq_true, beq_iff_eq] at h
    exact ⟨h.1.1, h.1.2, h.2, by
      simp [AgentRouting.stopAllowed, AgentRouting.ownerPolicy, AgentRouting.priority,
        AgentRouting.accepted, h.2]⟩
  · intro op curr active fg core target h
    simp only [ownerControlAllowed, Bool.and_eq_true, beq_iff_eq] at h
    exact ⟨h.1.1.1, h.1.1.2, h.1.2, fun writer => by simpa [writer] using h.2⟩
  · intro row k kind text h
    unfold commentHead at h
    split at h <;> try contradiction
    rename_i actualKind actualText eq
    split at h <;> try contradiction
    rename_i guard
    simp only [Bool.and_eq_true, beq_iff_eq, Option.isNone_iff_eq_none] at guard
    cases h
    exact ⟨rfl, eq, guard.1.1.1, guard.1.1.2, guard.1.2, guard.2⟩
  · intro k row h
    simp only [commentStatusVisible, Bool.and_eq_true, beq_iff_eq] at h
    refine ⟨h.1, ?_⟩
    split at h <;> simp_all
  · exact ⟨rfl, rfl, rfl⟩
  · intro a host active h
    cases host <;> simp_all [noticeProvisionAllowed, provisioned, Bool.and_eq_true, and_comm]
  · intro s scope active core cursor limit inbox page h
    unfold conversationNotices at h
    split at h <;> try contradiction
    rename_i guard
    have ok : accepts s scope = true ∧ active = true ∧ noticeCursorAllowed core cursor = true := by
      simpa [ownerControlAllowed, ownerNeedsWriter, Bool.and_eq_true, and_assoc] using guard
    cases h
    refine ⟨ok.1, ok.2.1, ok.2.2, by simpa only [List.length_take] using Nat.min_le_left _ _, ?_⟩
    intro n member
    obtain ⟨p, present, decoded⟩ := List.mem_filterMap.mp (List.mem_of_mem_take member)
    split at decoded <;> try contradiction
    rename_i bound
    simp only [Bool.and_eq_true, beq_iff_eq] at bound
    cases decoded
    exact ⟨p, present, bound.1.1, bound.1.2, bound.2, rfl⟩
  · intro size candidates page h
    cases candidates with
    | nil =>
      cases h
      have envelope : emptyNoticeReplyBytes ≤ maxResponseBytes := by decide
      exact ⟨by simpa [noticeReplyBytes, noticeCosts] using envelope, [], rfl, fun _ => rfl, by simp⟩
    | cons n ns =>
      have eq : noticeRowBudget = maxResponseBytes - emptyNoticeReplyBytes + 1 := rfl
      have envelope : emptyNoticeReplyBytes ≤ maxResponseBytes := by decide
      by_cases fits : noticeRowBudget < noticeCost size n
      · simp [boundedNoticeReply, fits] at h
      simp only [boundedNoticeReply, fits, ite_false] at h
      have yes := Nat.le_of_not_gt fits
      cases h
      obtain ⟨rest, decomp, small, next⟩ := noticePrefix_bound size noticeRowBudget (n :: ns)
      refine ⟨?_, rest, decomp, ?_, ?_⟩
      · unfold noticeReplyBytes
        omega
      · simp [noticePrefix, yes]
      · intro row tail same
        have no := next row tail same
        simp only [noticeReplyBytes, noticeCosts, List.map_append, List.map_cons, List.map_nil,
          List.sum_append, List.sum_cons, List.sum_nil, Nat.add_zero]
        unfold noticeCosts at no
        omega
  · intro size candidates key h
    cases candidates with
    | nil => contradiction
    | cons n ns =>
      by_cases large : noticeRowBudget < noticeCost size n
      · simp only [boundedNoticeReply, large, ite_true] at h
        cases h
        refine ⟨n, ns, rfl, rfl, ?_⟩
        simp only [noticeReplyBytes, noticeCosts, List.map_cons, List.map_nil, List.sum_cons, List.sum_nil, Nat.add_zero]
        unfold noticeRowBudget at large
        omega
      · simp [boundedNoticeReply, large] at h

end RemoteAuthority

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

namespace DL.AgentWatchdog.Production

open AgentWatchdog

def intervalMs : Nat := 5000
def minStallMs : Nat := 30000
def maxStallMs : Nat := 86400000

inductive Activity where
  | finished | expectedWait | queued | running
  deriving DecidableEq

-- No global feed position, token streaming, or model-generated progress text.
structure Progress where
  answers : Nat
  receipts : Nat
  deriving DecidableEq

structure View where
  generation : Nat
  activity : Activity
  progress : Progress
  deriving DecidableEq

def assess (activity : Activity) : Option Semantic :=
  match activity with
  | .queued => some .idle
  | .running => some .indeterminate
  | _ => none

/-- Only consecutive observations of an available writer can establish a
    semantic stall. A transport outage discards the timing baseline. -/
def stalled (old current : View) (since now window : Nat) : Bool :=
  old == current && (assess current.activity).isSome && since + window ≤ now

structure Scope where
  authority : AgentDeployment.WorkspaceHandoff.Authority
  request : Request
  deriving DecidableEq

def permitted (current supplied : Scope) (authenticated : Bool) : Bool :=
  authenticated && current == supplied

/-- The observer is not the worker or controller. The writer derives the
    action from its current view, not from a requested action or timestamp.
    Infrastructure errors are local escalations, never recovery permits. -/
def disposition (activity : Activity) : Action :=
  match assess activity with
  | some .idle => .remind
  | some _ => .escalate
  | none => .none

def record (current supplied : Scope) (authorityReady authenticated committed duplicate : Bool)
    (view expected : View) : Action :=
  if authorityReady && permitted current supplied authenticated && committed && !duplicate && view == expected then
    disposition view.activity else .none

structure Contract : Prop where
  staleLeaseQuiet : ∀ current supplied ready a ok duplicate view expected,
    current.authority ≠ supplied.authority → record current supplied ready a ok duplicate view expected = .none
  changedViewQuiet : ∀ current supplied ready a ok duplicate view expected,
    view ≠ expected → record current supplied ready a ok duplicate view expected = .none
  abortedOrDuplicateQuiet : ∀ current supplied ready a ok duplicate view expected,
    ok = false ∨ duplicate = true → record current supplied ready a ok duplicate view expected = .none
  expectedWaitQuiet : ∀ old current since now window, current.activity = .expectedWait →
    stalled old current since now window = false
  safeAction : ∀ current supplied ready a ok duplicate view expected,
    record current supplied ready a ok duplicate view expected = .none ∨
    record current supplied ready a ok duplicate view expected = .remind ∨
    record current supplied ready a ok duplicate view expected = .escalate

theorem verified : Contract := by
  constructor
  · intro current supplied ready a ok duplicate view expected stale
    have neq : current ≠ supplied := fun eq => stale (congrArg Scope.authority eq)
    simp [record, permitted, neq]
  · intros; simp_all [record]
  · intro current supplied ready a ok duplicate view expected h
    rcases h with h | h <;> simp [record,h]
  · intros; simp_all [stalled, assess]
  · intro current supplied ready a ok duplicate view expected
    unfold record
    split
    · rename_i h
      cases view.activity <;> simp [disposition, assess]
    · simp

end DL.AgentWatchdog.Production

namespace DL.AgentDeployment.PortableExecution

open WorkspaceHandoff (Authority Installation Volatile validTarget)

structure Offer where
  controller : Controller
  verifier : String
  deriving DecidableEq

structure Sealed where
  successor : Installation
  offer : Offer

inductive Source where
  | live (installation : Installation)
  | sealed (image : Sealed)

def permits (s : Source) (lease : Authority) : Bool :=
  match s with
  | .live i => WorkspaceHandoff.mayOpen i.authority (some lease)
  | .sealed _ => false

def sealSource (i : Installation) (captured : Authority) (direction : Transfer) (offer : Offer)
    (committed : Bool) : Source :=
  if committed && target captured.controller direction == some offer.controller then
    match WorkspaceHandoff.stage i captured direction offer.verifier with
    | some next => .sealed ⟨next, offer⟩
    | none => .live i
  else .live i

def exportImage : Source → Option Sealed
  | .live _ => none
  | .sealed image => some image

/-- A destination slot is created locally, separately from the transfer
    image. It publishes only into an empty installation. The slot's private
    credential is not an image member; ordinary open rejects a sealed image. -/
def install (image : Sealed) (localOffer : Offer) (empty committed : Bool) :
    Option (Installation × Volatile) :=
  if empty && committed && image.offer == localOffer &&
      image.successor.authority.controller == localOffer.controller &&
      image.successor.authority.verifier == some localOffer.verifier then
    some (image.successor, {}) else none

/-- The operator conveys the image over an authenticated private channel.
    A host protects its private slot and installed files against copying,
    rollback and out-of-band modification. This is not a distributed lock
    across arbitrary snapshots controlled by storage administrators. -/
structure HostPort where
  acceptedImage : Nat → Prop
  exportedImage : Nat → Prop
  activated : Nat → Nat → Prop

structure HostAssumptions (p : HostPort) : Prop where
  authenticTransfer : ∀ id, p.acceptedImage id → p.exportedImage id
  privateSlot : ∀ id a b, p.activated id a → p.activated id b → a = b

/-- The implementation projects application tables into a sealed image; it
    doesn't transport host files. The execution store keeps queues, waiting
    points and confirmed receipts, but no runtime process or live tool port. -/
def discardedTables : List String :=
  ["opencode_sessions", "frontend_settings", "user_profile", "device_enrollments",
   "device_worker_grants", "watchdog_enrollments"]

/-- Source sealing appends Restart to the same committed Actor log. The
    target folds that log, keeping durable queue positions and wait sources,
    but never owns the source turn or inherits its send permit. -/
def recoverTrace (history : Runtime.State) : Runtime.State := .restart :: history

structure Contract : Prop where
  beforeCommit : ∀ i captured direction offer, exportImage (sealSource i captured direction offer false) = none
  sourceFenced : ∀ i captured direction offer ok image,
    exportImage (sealSource i captured direction offer ok) = some image →
    ok = true ∧ (∀ lease, permits (sealSource i captured direction offer ok) lease = false) ∧
    image.successor.authority.epoch = captured.epoch + 1 ∧
    image.successor.checkpoint = recoverCompute i.checkpoint
  exactTarget : ∀ image offer empty ok next memory,
    install image offer empty ok = some (next, memory) →
    empty = true ∧ ok = true ∧ image.offer = offer ∧ next = image.successor ∧ memory = {}
  recoveredCannotIssue : ∀ i captured direction offer ok image record dir gs epoch,
    exportImage (sealSource i captured direction offer ok) = some image →
    record ∈ image.successor.checkpoint.calls → AgentTool.issue dir gs epoch record.call = none
  queueAndWaitPreserved : ∀ history actor request,
    (Runtime.directory (recoverTrace history)).tail actor = (Runtime.directory history).tail actor ∧
    Runtime.served (recoverTrace history) actor = Runtime.served history actor ∧
    Runtime.phase (recoverTrace history) request = Runtime.phase history request ∧
    Runtime.lastWait (recoverTrace history) request = Runtime.lastWait history request
  turnAndPermitLost : ∀ history actor call,
    Runtime.active (recoverTrace history) actor = none ∧ Runtime.permit (recoverTrace history) call = false

private theorem fromSeal {i captured direction offer ok image}
    (h : exportImage (sealSource i captured direction offer ok) = some image) :
    ok = true ∧ sealSource i captured direction offer ok = .sealed image ∧
    WorkspaceHandoff.stage i captured direction offer.verifier = some image.successor := by
  unfold sealSource at h ⊢
  split at h
  · rename_i yes
    simp only [yes, ite_true]
    cases staged : WorkspaceHandoff.stage i captured direction offer.verifier with
    | none => simp [staged, exportImage] at h
    | some next =>
      simp [staged, exportImage] at h
      subst image
      simp only [Bool.and_eq_true] at yes
      exact ⟨yes.1,rfl,rfl⟩
  · simp [exportImage] at h

theorem verified (tools : AgentTool.Contract) : Contract := by
  constructor
  · intros; rfl
  · intro i cap dir offer ok image h
    obtain ⟨ok, sealed, staged⟩ := fromSeal h
    have fence := WorkspaceHandoff.verified.fenceBeforeStop i cap dir offer.verifier true image.successor
      ⟨image.successor.authority,true⟩ (by simp [WorkspaceHandoff.publish, staged])
    exact ⟨ok, by intro lease; simp [sealed, permits], fence.2.2.2.2.2⟩
  · intro image offer empty ok next memory h
    unfold install at h
    split at h <;> try contradiction
    rename_i yes
    cases h
    simp only [Bool.and_eq_true, beq_iff_eq] at yes
    exact ⟨yes.1.1.1.1,yes.1.1.1.2,yes.1.1.2,rfl,rfl⟩
  · intro i cap dir offer ok image record d grants epoch h member
    have staged := (fromSeal h).2.2
    have fence := WorkspaceHandoff.verified.fenceBeforeStop i cap dir offer.verifier true image.successor
      ⟨image.successor.authority,true⟩ (by simp [WorkspaceHandoff.publish, staged])
    rw [fence.2.2.2.2.2.2] at member
    obtain ⟨old, _, rfl⟩ := List.mem_map.mp member
    exact tools.noRecoveryIssue _ _ _ _
  · intro history actor request
    have count : Runtime.served (recoverTrace history) actor = Runtime.served history actor := by
      simp [Runtime.served, recoverTrace]
    have dir : Runtime.directory (recoverTrace history) = Runtime.directory history := by
      rfl
    exact ⟨by rw [dir], count, by simp only [Runtime.phase, Runtime.job, dir]; rfl, rfl⟩
  · intros; exact ⟨rfl,rfl⟩

end DL.AgentDeployment.PortableExecution
