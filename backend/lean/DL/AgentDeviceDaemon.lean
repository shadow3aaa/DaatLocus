import DL.AgentDeployment

namespace DL.AgentDeviceDaemon

open AgentDeployment.WorkspaceHandoff (Authority)
open AgentDeployment.RemoteAuthority (State)

abbrev Device := Nat
abbrev Claim := String

structure Task where
  id : Nat
  request : Request
  device : Device
  profile : String
  revision : Nat
  deriving DecidableEq

structure Issue where
  lease : Authority
  device : Device
  nonce : Claim
  deadline : Nat
  deriving DecidableEq

inductive Phase where
  | registered | issued (issue : Issue) | unknown | settled (result : String)
  deriving DecidableEq

structure Row where
  task : Task
  lease : Authority
  phase : Phase := .registered
  deriving DecidableEq

def eligible (s : State) (device : Device) (row : Row) : Bool :=
  row.lease == s.installed.authority && row.task.device == device && row.phase == .registered

def issue (s : State) (device : Device) (authenticated committed : Bool)
    (row : Row) (nonce : Claim) (now : Nat) : Option (Row × Task × Issue) :=
  if authenticated && committed && eligible s device row && !nonce.isEmpty then
    let ticket := ⟨s.installed.authority, device, nonce, now + 120000⟩
    some ({row with phase := .issued ticket}, row.task, ticket)
  else none

def currentIssue (s : State) (device : Device) (row : Row) (ticket : Issue) (now : Nat) : Bool :=
  row.phase == .issued ticket && ticket.lease == s.installed.authority && row.lease == ticket.lease &&
    ticket.device == device && row.task.device == device && now < ticket.deadline

def settle (s : State) (device : Device) (authenticated committed : Bool)
    (row : Row) (ticket : Issue) (now : Nat) (result : String) : Row :=
  if authenticated && committed && currentIssue s device row ticket now && Thread.fits 8192 result then
    {row with phase := .settled result} else row

def retire (row : Row) : Row :=
  match row.phase with
  | .issued _ | .registered => {row with phase := .unknown}
  | _ => row

/-- This slice admits one device dispatch per durable request, not one per
    lease. An exact repeated registration can return the original ID, but an
    issued/unknown row never becomes a new registration after migration. -/
def register (s : State) (existing : Option Row) (task : Task) : Option Row :=
  match existing with
  | none => some ⟨task, s.installed.authority, .registered⟩
  | some row => if row.task == task then some row else none

def bootRecover (row : Row) : Row :=
  match row.phase with
  | .issued _ => { row with phase := .unknown }
  | _ => row

def expired (row : Row) (now : Nat) : Bool :=
  match row.phase with
  | .issued issue => issue.deadline ≤ now
  | _ => false

def retireExpired (row : Row) (now : Nat) : Row :=
  if expired row now then { row with phase := .unknown } else row

def localRunBudgetMs : Nat := 60000
def heartbeatMs : Nat := 2000
def shutdownBudgetMs : Nat := 2000
def outputTailBytes : Nat := 1024

inductive DaemonAction where | wait | requestStop
  deriving DecidableEq

/-- Loss of current authority never manufactures a result. The sandbox
    supervisor receives a stop request and gets a bounded cleanup window;
    expiration of that window is not proof of process termination. -/
def supervise (current : Bool) (elapsed : Nat) : DaemonAction :=
  if !current || elapsed ≥ localRunBudgetMs then .requestStop else .wait

/-- The daemon has an independent host opt-in for an exact versioned named
    profile. The wire carries no command, path, process handle, or credentials.
    No received ticket may be persisted or replayed by a replacement daemon. -/
def locallyAllowed (task : Task) (device : Device) (profile : String) (revision : Nat) : Bool :=
  task.device == device && task.profile == profile && task.revision == revision

structure Port where
  returnedBy : Device → Task → Claim → String → Prop
  observedExecution : Device → Task → Claim → String → Prop

structure DeviceAssumptions (p : Port) : Prop where
  trustedDaemon : ∀ device task nonce result, p.returnedBy device task nonce result →
    p.observedExecution device task nonce result

structure Contract : Prop where
  registeredOnly : ∀ s d a c row n now out task t,
    issue s d a c row n now = some (out, task, t) →
    a = true ∧ c = true ∧ eligible s d row = true ∧ task = row.task ∧ out.phase = .issued t ∧
    t.lease = s.installed.authority ∧ t.device = d ∧ t.nonce = n ∧ t.deadline = now + 120000
  retiredNoReplay : ∀ s d a c row n now, issue s d a c (retire row) n now = none
  staleCannotSettle : ∀ s d a c row t now result,
    t.lease ≠ s.installed.authority → settle s d a c row t now result = row
  wrongIssueCannotSettle : ∀ s d a c row t now result,
    row.phase ≠ .issued t → settle s d a c row t now result = row
  settlementBound : ∀ s d a c row t now result,
    settle s d a c row t now result ≠ row →
    a = true ∧ c = true ∧ currentIssue s d row t now = true
  localScope : ∀ task d profile revision, locallyAllowed task d profile revision = true →
    task.device = d ∧ task.profile = profile ∧ task.revision = revision
  registerDoesNotReplace : ∀ s row task out, register s (some row) task = some out → out = row
  bootDoesNotReplay : ∀ s d a c row t n now, row.phase = .issued t →
    issue s d a c (bootRecover row) n now = none
  expiredDoesNotReplay : ∀ s d a c row n now, expired row now = true →
    issue s d a c (retireExpired row now) n now = none
  oldDeviceRequestsStop : ∀ elapsed, supervise false elapsed = .requestStop

theorem verified : Contract := by
  constructor
  · intro s d a c row n now out task t h
    unfold issue at h
    split at h <;> try contradiction
    rename_i guard
    cases h
    simp only [Bool.and_eq_true] at guard
    exact ⟨guard.1.1.1, guard.1.1.2, guard.1.2, rfl,rfl,rfl,rfl,rfl,rfl⟩
  · intro s d a c row n now
    cases phase : row.phase <;> simp [issue, eligible, retire, phase]
  · intros; simp_all [settle, currentIssue]
  · intros; simp_all [settle, currentIssue]
  · intro s d a c row t now result h
    unfold settle at h
    split at h <;> try contradiction
    rename_i guard
    simp only [Bool.and_eq_true] at guard
    exact ⟨guard.1.1.1, guard.1.1.2, guard.1.2⟩
  · intros; simp_all [locallyAllowed, Bool.and_eq_true, beq_iff_eq, and_assoc]
  · intro s row task out h
    unfold register at h
    split at h <;> simp_all
  · intros; simp_all [issue, eligible, bootRecover]
  · intros; simp_all [issue, eligible, retireExpired]
  · intro elapsed; simp [supervise]

namespace Scheduling

structure Grant where
  authority : Authority
  task : Task
  worker : Actor
  deriving DecidableEq

structure Link where
  grant : Grant
  turn : Turn
  deriving DecidableEq

structure Journal where
  approval : Option Grant
  row : Option Row
  waiting : Option Link
  active : Option Turn
  deriving DecidableEq

def waitReason : String := "device-profile"
def toolName : String := "dl_run_device_profile"
def expiryBatch : Nat := 32
def childPageSize : Nat := 32

/-- A remote Advance cannot start a Worker head first delegated by that
    Advance. The controller can inspect the committed delegation and grant
    the exact task before the next Advance, without interrupting inference. -/
def visibleWorker (capturedHeads : List Request) (request : Request) : Bool :=
  capturedHeads.contains request

def authorize (s : State) (j : Journal) (grant : Grant) (request : Request)
    (owner : Option Actor) (online enrolled : Bool) : Journal :=
  if online && enrolled && grant.authority == s.installed.authority &&
      grant.task.request == request && owner == some grant.worker && j.approval.isNone && j.row.isNone then
    { j with approval := some grant }
  else j

/-- `captured` comes from the host's offer, not tool arguments (which must be
    empty). `owner` is the current guarded Worker assignment for this request,
    absent for a Router, a dead Worker, or an inactive/superseded request.
    Enrollment is checked again inside the same writer transaction. -/
def schedule (s : State) (j : Journal) (captured : Grant) (request : Request)
    (owner : Option Actor) (turn : Turn) (online enrolled committed : Bool) : Journal :=
  if online && enrolled && committed && j.approval == some captured &&
      captured.authority == s.installed.authority && captured.task.request == request &&
      owner == some captured.worker && turn.actor == captured.worker && j.active == some turn &&
      j.waiting.isNone && j.row.isNone then
    ⟨none, register s none captured.task, some ⟨captured, turn⟩, none⟩
  else j

inductive Resume where
  | receipt (result : String) | unknown
  deriving DecidableEq

/-- A durable terminal row is necessary. A clock reading alone is not a
    receipt or a signal; expiry must first persist the unknown disposition. -/
def ready (j : Journal) (request : Request) (turn : Turn) : Option Resume := do
  let link ← j.waiting
  let row ← j.row
  if link.turn != turn || link.grant.task.request != request ||
      row.task != link.grant.task || row.lease != link.grant.authority then none else
  match row.phase with
  | .registered | .issued _ => none
  | .unknown => some .unknown
  | .settled result => some (.receipt result)

def wake (j : Journal) (request : Request) (turn : Turn) (online committed : Bool) : Option Resume :=
  if online && committed then ready j request turn else none

def applyReceipt (s : State) (j : Journal) (device : Device) (authenticated committed : Bool)
    (task : Task) (ticket : Issue) (now : Nat) (result : String) : Journal :=
  match j.row with
  | some row => if row.task == task then
      { j with row := some (settle s device authenticated committed row ticket now result) } else j
  | none => j

/-- The writer may enqueue the matching online Worker as part of settlement.
    If enqueue is unavailable, the scheduler can use the same durable row
    later. If the combined transaction aborts, neither change is published. -/
def settleAndWake (s : State) (j : Journal) (device : Device) (authenticated committed online : Bool)
    (task : Task) (ticket : Issue) (now : Nat) (result : String) (turn : Turn) : Journal × Option Resume :=
  let next := applyReceipt s j device authenticated committed task ticket now result
  if next == j then (j, none) else (next, wake next task.request turn online committed)

structure Contract : Prop where
  lateDelegationDeferred : ∀ heads r, r ∉ heads → visibleWorker heads r = false
  authorizationInert : ∀ s j grant r owner online enrolled,
    let out := authorize s j grant r owner online enrolled
    out.row = j.row ∧ out.waiting = j.waiting ∧ out.active = j.active
  registrationAtomic : ∀ s j grant r owner t online enrolled committed,
    schedule s j grant r owner t online enrolled committed ≠ j →
    online = true ∧ enrolled = true ∧ committed = true ∧ j.approval = some grant ∧
    grant.authority = s.installed.authority ∧ grant.task.request = r ∧
    owner = some grant.worker ∧ t.actor = grant.worker ∧ j.active = some t ∧
    schedule s j grant r owner t online enrolled committed =
      ⟨none, some ⟨grant.task, grant.authority, .registered⟩, some ⟨grant,t⟩, none⟩
  failureInert : ∀ s j grant r owner t online enrolled,
    schedule s j grant r owner t online enrolled false = j
  offlineWait : ∀ j r t committed, wake j r t false committed = none
  noEarlyWake : ∀ j row r t online committed,
    j.row = some row → (row.phase = .registered ∨ ∃ ticket, row.phase = .issued ticket) →
    wake j r t online committed = none
  exactWake : ∀ j r t online committed resume,
    wake j r t online committed = some resume →
    online = true ∧ committed = true ∧ ∃ link row,
      j.waiting = some link ∧ j.row = some row ∧ link.turn = t ∧ link.grant.task.request = r ∧
      row.task = link.grant.task ∧ row.lease = link.grant.authority ∧
      row.phase = (match resume with | .receipt body => .settled body | .unknown => .unknown)
  receiptAtomic : ∀ s j device auth committed task issue now result,
    applyReceipt s j device auth committed task issue now result ≠ j →
    auth = true ∧ committed = true ∧ ∃ row, j.row = some row ∧ row.task = task ∧
      currentIssue s device row issue now = true
  failedSettlementInert : ∀ s j device auth online task ticket now result turn,
    settleAndWake s j device auth false online task ticket now result turn = (j, none)
  combinedWakeExact : ∀ s j device auth ok online task ticket now result turn next resume,
    settleAndWake s j device auth ok online task ticket now result turn = (next, some resume) →
    ok = true ∧ next ≠ j ∧ wake next task.request turn online ok = some resume
  matchedReceiptWakes : ∀ s j link row d ticket now result,
    j.waiting = some link → j.row = some row → row.task = link.grant.task →
    row.lease = link.grant.authority → currentIssue s d row ticket now = true →
    Thread.fits 8192 result = true →
    wake (applyReceipt s j d true true row.task ticket now result) link.grant.task.request link.turn true true =
      some (.receipt result)
  unknownRefusesLateReceipt : ∀ s j row d a c task ticket now result,
    j.row = some row → row.phase = .unknown → applyReceipt s j d a c task ticket now result = j
  unknownNoResend : ∀ s j row grant r owner t online enrolled committed d a n now,
    j.row = some row → row.phase = .unknown →
    schedule s j grant r owner t online enrolled committed = j ∧ issue s d a committed row n now = none

theorem verified : Contract := by
  constructor
  · intro heads r absent
    simpa [visibleWorker, List.contains_iff_mem] using absent
  · intro s j g r owner online enrolled
    dsimp only
    unfold authorize
    split <;> simp
  · intro s j g r owner t online enrolled committed changed
    unfold schedule at changed ⊢
    split at changed <;> try contradiction
    rename_i guard
    simp only [guard, ite_true]
    simp only [Bool.and_eq_true, beq_iff_eq] at guard
    obtain ⟨⟨⟨⟨⟨⟨⟨⟨⟨⟨on, en⟩, ok⟩, approval⟩, authority⟩, request⟩, worker⟩, actor⟩, active⟩, _⟩, _⟩ := guard
    exact ⟨on,en,ok,approval,authority,request,worker,actor,active, by simp [register, authority]⟩
  · intros; simp [schedule]
  · intros; rfl
  · intro j row r t online committed present phase
    cases h : j.waiting <;> rcases phase with p | ⟨ticket,p⟩ <;>
      simp [wake, ready, h, present, p]
  · intro j r t on ok resume h
    cases on <;> cases ok <;> simp [wake] at h
    unfold ready at h
    cases link : j.waiting with
    | none => simp [link] at h
    | some l =>
      cases row : j.row with
      | none => simp [link, row] at h
      | some x =>
        simp only [link, row, bind, Option.bind] at h
        split at h <;> try contradiction
        rename_i guard
        have exactScope : l.turn = t ∧ l.grant.task.request = r ∧ x.task = l.grant.task ∧ x.lease = l.grant.authority := by
          simpa [Bool.or_eq_true, beq_iff_eq, and_assoc] using guard
        refine ⟨rfl,rfl,l,x,rfl,rfl,exactScope.1,exactScope.2.1,exactScope.2.2.1,exactScope.2.2.2,?_⟩
        cases phase : x.phase <;> simp [phase] at h ⊢ <;> subst resume <;> rfl
  · intro s j d a c task ticket now result changed
    unfold applyReceipt at changed
    cases stored : j.row with
    | none => simp [stored] at changed
    | some row =>
      simp only [stored] at changed
      split at changed <;> try contradiction
      rename_i same
      have diff : settle s d a c row ticket now result ≠ row := by
        intro h
        cases j
        simp_all
      obtain ⟨auth, commit, exactIssue⟩ := AgentDeviceDaemon.verified.settlementBound _ _ _ _ _ _ _ _ diff
      exact ⟨auth,commit,row,rfl,beq_iff_eq.mp same,exactIssue⟩
  · intro s j d a online task ticket now result turn
    have same : applyReceipt s j d a false task ticket now result = j := by
      cases j
      rename_i approval row waiting active
      cases row <;> simp [applyReceipt, settle]
    simp [settleAndWake, same]
  · intro s j d a ok online task ticket now result turn next resume h
    unfold settleAndWake at h
    dsimp only at h
    split at h
    · have impossible := (Prod.mk.inj h).2
      contradiction
    · rename_i changed
      obtain ⟨rfl, signal⟩ := Prod.mk.inj h
      refine ⟨?_, by simpa only [beq_iff_eq] using changed, signal⟩
      cases ok
      · simp [wake] at signal
      · rfl
  · intro s j link row d ticket now result waiting present task lease current fits
    simp [wake, applyReceipt, waiting, present, settle, current, fits, ready, task, lease]
  · intro s j row d a c task ticket now result present unknown
    have wrong : row.phase ≠ .issued ticket := by simp [unknown]
    have unchanged := AgentDeviceDaemon.verified.wrongIssueCannotSettle s d a c row ticket now result wrong
    cases j
    simp_all [applyReceipt]
  · intros; simp_all [schedule, issue, eligible]

end Scheduling

end DL.AgentDeviceDaemon
