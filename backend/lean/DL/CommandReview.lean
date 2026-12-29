import DL.CommandMemory
import DL.Terminal
import DL.AgentTool

namespace DL.CommandReview

open AgentTool (Owner)

abbrev Key := Actor × Nat

inductive Verdict where
  | approveRemember (rule : CommandMemory.Rule)
  | approveOnce
  | risk (reason : String)
  deriving DecidableEq

inductive OwnerDecision where
  | approveOnce
  | approveRemember
  | deny
  deriving DecidableEq

inductive Phase where
  | pendingAuto
  | pendingOwner (reason : String)
  | approved
  | dispatched
  | rejected (reason : String)
  deriving DecidableEq

structure Row where
  id : Nat
  owner : Owner
  request : Request
  turn : Turn
  callId : String
  invocation : String
  cmd : String
  workdir : Option String
  phase : Phase
  deriving DecidableEq

def Row.key (r : Row) : Key := (r.owner.session, r.id)

structure Lease where
  reviewKey : Key
  originalCmd : String
  generation : Nat
  nonce : Nat
  deriving DecidableEq

structure Ticket extends Lease where
  deadline : Nat

structure State where
  memory : CommandMemory.State := []
  modes : Actor → Option Terminal.Mode := fun _ => none
  rows : List Row := []
  claims : Key → Option Lease := fun _ => none
  nextId : Nat := 1
  nextNonce : Nat := 1

def waitReason : String := "command-review"
def lifetimeMs : Nat := 25000
def requestTimeoutMs : Nat := 20000

def defaultRiskReason : String := "Command blocked by automatic risk review."
def timeoutRiskReason : String := "Command auto-review did not complete in time."
def deniedByOwnerReason : String := "Command denied by user."
def modeChangedReason : String := "Terminal mode changed before review completed."

def normalizeReason (fallback raw : String) : String :=
  let trimmed := raw.trimAscii.toString
  if trimmed.isEmpty then fallback else trimmed

def sessionMode (s : State) (core : Actor) : Terminal.Mode :=
  Terminal.effectiveMode (s.modes core)

def ready (phase : Phase) : Bool :=
  match phase with
  | .approved | .rejected _ => true
  | .pendingAuto | .pendingOwner _ | .dispatched => false

def isUndispatchedPending (phase : Phase) : Bool :=
  match phase with
  | .pendingAuto | .pendingOwner _ | .approved => true
  | .dispatched | .rejected _ => false

def isPendingOwner : Phase → Bool
  | .pendingOwner _ => true
  | _ => false

inductive GateOutcome where
  | executeNow
  | stageReview (next : State) (row : Row)

def evaluateGate (s : State) (binding : SessionBinding) (owner : Owner)
    (request : Request) (turn : Turn) (callId invocation cmd : String)
    (workdir : Option String) : GateOutcome :=
  let mode := sessionMode s owner.session
  if !Terminal.needsCommandReview mode then
    .executeNow
  else
    let scope := CommandMemory.scopeOfBinding owner.session binding
    if CommandMemory.matchesScope s.memory scope cmd then
      .executeNow
    else
      let row : Row := ⟨s.nextId, owner, request, turn, callId, invocation, cmd, workdir, .pendingAuto⟩
      .stageReview { s with rows := row :: s.rows, nextId := s.nextId + 1 } row

def findPendingAuto (s : State) (key : Key) : Option Row :=
  s.rows.find? fun r => r.key == key && r.phase == .pendingAuto

def claimAuto (s : State) (foreground online active configured : Bool)
    (generation now : Nat) (key : Key) : Option (State × Ticket) := do
  let row ← findPendingAuto s key
  if foreground && online && active && configured &&
      Terminal.needsCommandReview (sessionMode s key.1) &&
      (s.claims key).isNone && s.nextNonce ≤ Thread.maxId then
    let lease : Lease := ⟨key, row.cmd, generation, s.nextNonce⟩
    some ({ s with
      claims := Thread.put s.claims key (some lease),
      nextNonce := s.nextNonce + 1 }, ⟨lease, now + lifetimeMs⟩)
  else none

def currentAuto (s : State) (foreground : Bool) (generation : Nat) (t : Ticket) : Bool :=
  foreground && t.generation == generation &&
    s.claims t.reviewKey == some t.toLease &&
    match findPendingAuto s t.reviewKey with
    | some r => r.cmd == t.originalCmd
    | none => false

private def updateRowPhase (rows : List Row) (key : Key) (expected : Phase → Bool)
    (nextPhase : Phase) : List Row :=
  rows.map fun r => if r.key == key && expected r.phase then { r with phase := nextPhase } else r

def settleAuto (s : State) (foreground online active : Bool) (binding : SessionBinding)
    (generation now : Nat) (live : Owner → Bool) (t : Ticket) (verdict : Verdict) : Option State :=
  if !currentAuto s foreground generation t then none else
  let key := t.reviewKey
  let cleared := { s with claims := Thread.put s.claims key none }
  match findPendingAuto s key with
  | none => none
  | some row =>
    let effectiveVerdict :=
      if online && active && live row.owner && decide (now < t.deadline) then verdict
      else .risk timeoutRiskReason
    let mode := sessionMode s key.1
    match effectiveVerdict with
    | .approveRemember rule =>
      if Terminal.needsCommandReview mode then
        let scope := CommandMemory.scopeOfBinding key.1 binding
        let mem :=
          if CommandMemory.validRule (CommandMemory.normalizeRule rule) &&
              CommandMemory.matchesCommand [CommandMemory.normalizeRule rule] row.cmd then
            CommandMemory.remember cleared.memory scope rule
          else cleared.memory
        some { cleared with
          memory := mem,
          rows := updateRowPhase cleared.rows key (· == .pendingAuto) .approved }
      else
        some { cleared with
          rows := updateRowPhase cleared.rows key (· == .pendingAuto) (.rejected modeChangedReason) }
    | .approveOnce =>
      if Terminal.needsCommandReview mode then
        some { cleared with
          rows := updateRowPhase cleared.rows key (· == .pendingAuto) .approved }
      else
        some { cleared with
          rows := updateRowPhase cleared.rows key (· == .pendingAuto) (.rejected modeChangedReason) }
    | .risk raw =>
      let reason := normalizeReason defaultRiskReason raw
      let targetPhase :=
        match mode with
        | .confirm => .pendingOwner reason
        | .automatic => .rejected reason
        | .fullAccess => .rejected modeChangedReason
      some { cleared with
        rows := updateRowPhase cleared.rows key (· == .pendingAuto) targetPhase }

def findPendingOwner (s : State) (key : Key) : Option Row :=
  s.rows.find? fun r => r.key == key && isPendingOwner r.phase

/-- Owner confirmation mutates only the command-review and memory ledger; it
    never issues or executes a process directly on the UI caller. -/
def settleOwner (s : State) (foreground online active : Bool) (binding : SessionBinding)
    (live : Owner → Bool) (key : Key) (decision : OwnerDecision) : Option State := do
  if !foreground || !online || !active then none else
  let row ← findPendingOwner s key
  if !live row.owner then none else
  let cleared := { s with claims := Thread.put s.claims key none }
  match decision with
  | .deny =>
    some { cleared with
      rows := updateRowPhase cleared.rows key isPendingOwner (.rejected deniedByOwnerReason) }
  | .approveOnce =>
    some { cleared with
      rows := updateRowPhase cleared.rows key isPendingOwner .approved }
  | .approveRemember =>
    let scope := CommandMemory.scopeOfBinding key.1 binding
    let mem :=
      match CommandMemory.deriveOwnerRule row.cmd with
      | some rule => CommandMemory.remember cleared.memory scope rule
      | none => cleared.memory
    some { cleared with
      memory := mem,
      rows := updateRowPhase cleared.rows key isPendingOwner .approved }

/-- One-way consumption of an `approved` review right inside the atomic
    `IssueCommit` transaction on the woken Worker turn. -/
def dispatchApproved (s : State) (key : Key) : Option State :=
  if s.rows.any (fun r => r.key == key && r.phase == .approved) then
    some { s with
      claims := Thread.put s.claims key none,
      rows := updateRowPhase s.rows key (· == .approved) .dispatched }
  else none

def setMode (s : State) (core : Actor) (mode : Terminal.Mode) : State :=
  let clearedClaims : Key → Option Lease :=
    fun k => if k.1 == core then none else s.claims k
  let updatedRows := s.rows.map fun r =>
    if r.owner.session != core then r else
    match mode, r.phase with
    | .automatic, .pendingOwner reason => { r with phase := .rejected reason }
    | .fullAccess, .pendingAuto => { r with phase := .rejected modeChangedReason }
    | .fullAccess, .pendingOwner _ => { r with phase := .rejected modeChangedReason }
    | _, _ => r
  { s with
    modes := fun c => if c == core then some mode else s.modes c,
    claims := clearedClaims,
    rows := updatedRows }

/-- Retiring a Worker cancels its undispatched command reviews and clears its
    auto-review leases while preserving Session/Project CommandMemory. -/
def removeWorker (s : State) (o : Owner) : State :=
  let dropRow := fun (r : Row) => r.owner == o && isUndispatchedPending r.phase
  { s with
    rows := s.rows.filter (fun r => !dropRow r),
    claims := fun k =>
      match s.claims k with
      | some l =>
        if s.rows.any (fun r => r.key == l.reviewKey && r.owner == o) then none else some l
      | none => none }

def recover (s : State) : State :=
  { s with claims := fun _ => none }

structure ProviderPort where
  payload : Type
  sent : Ticket → Prop
  receivedFor : Ticket → payload → Prop
  fromExchange : Ticket → payload → Prop

structure ProviderAssumptions (p : ProviderPort) : Prop where
  correlation : ∀ t body, p.receivedFor t body → p.sent t ∧ p.fromExchange t body

def commit (s : State) (staged : Option State) (committed : Bool) : State :=
  if committed then staged.getD s else s

structure SQLitePort where
  observed : State → State → Bool → State → Prop

structure SQLiteAssumptions (j : SQLitePort) : Prop where
  visibility : ∀ old staged ok visible,
    j.observed old staged ok visible → visible = commit old (some staged) ok

private theorem updateNeverCreatesPendingOwner {rows : List Row} {key : Key}
    {expected : Phase → Bool} {nextPhase : Phase}
    (hNext : isPendingOwner nextPhase = false)
    (hPrior : ∀ r ∈ rows, r.key = key → isPendingOwner r.phase = false) :
    ∀ r ∈ updateRowPhase rows key expected nextPhase,
      r.key = key → isPendingOwner r.phase = false := by
  intro r hMem hKey
  simp only [updateRowPhase, List.mem_map] at hMem
  obtain ⟨orig, hOrigMem, hEq⟩ := hMem
  by_cases hCond : (orig.key == key && expected orig.phase) = true
  · simp only [hCond, ↓reduceIte] at hEq
    subst hEq
    exact hNext
  · simp only [hCond, Bool.false_eq_true, ↓reduceIte] at hEq
    subst hEq
    exact hPrior orig hOrigMem hKey

private theorem updateClearsApproved {rows : List Row} {key : Key} :
    (updateRowPhase rows key (· == .approved) .dispatched).any
      (fun r => r.key == key && r.phase == .approved) = false := by
  induction rows with
  | nil => rfl
  | cons hd tl ih =>
    unfold updateRowPhase
    rw [List.map_cons, List.any_cons]
    by_cases hMatch : (hd.key == key && (hd.phase == .approved)) = true
    · simp only [hMatch, ↓reduceIte]
      have hHead : (({ hd with phase := Phase.dispatched } : Row).key == key &&
          (({ hd with phase := Phase.dispatched } : Row).phase == Phase.approved)) = false := by
        simp
      rw [hHead, Bool.false_or]
      exact ih
    · have hHead : (hd.key == key && (hd.phase == .approved)) = false :=
        Bool.eq_false_iff.mpr hMatch
      simp only [hHead, Bool.false_eq_true, ↓reduceIte, Bool.false_or]
      exact ih

structure Contract : Prop where
  fullAccessBypassesGate : ∀ s binding owner req turn cid inv cmd wd,
    sessionMode s owner.session = .fullAccess →
    evaluateGate s binding owner req turn cid inv cmd wd = .executeNow
  memorizedBypassesGate : ∀ s binding owner req turn cid inv cmd wd,
    CommandMemory.matchesScope s.memory (CommandMemory.scopeOfBinding owner.session binding) cmd = true →
    evaluateGate s binding owner req turn cid inv cmd wd = .executeNow
  staleAutoRejected : ∀ s fg up active bind gen now live t verdict,
    currentAuto s fg gen t = false →
    settleAuto s fg up active bind gen now live t verdict = none
  restartedAutoFenced : ∀ s fg up active bind gen now live t verdict,
    settleAuto (recover s) fg up active bind gen now live t verdict = none
  automaticNeverCreatesPendingOwner : ∀ s fg up active bind gen now live t verdict out,
    sessionMode s t.reviewKey.1 = .automatic →
    (∀ orig ∈ s.rows, orig.key = t.reviewKey → isPendingOwner orig.phase = false) →
    settleAuto s fg up active bind gen now live t verdict = some out →
    ∀ r ∈ out.rows, r.key = t.reviewKey → isPendingOwner r.phase = false
  dispatchRequiresApproved : ∀ s key,
    (∀ r ∈ s.rows, r.key = key → r.phase ≠ .approved) →
    dispatchApproved s key = none
  dispatchAtMostOnce : ∀ s key out,
    dispatchApproved s key = some out →
    dispatchApproved out key = none
  modeFullAccessClearsPending : ∀ s core r,
    r ∈ (setMode s core .fullAccess).rows →
    r.owner.session = core →
    r.phase ≠ .pendingAuto ∧ isPendingOwner r.phase = false
  workerRemovalPreservesMemory : ∀ s o,
    (removeWorker s o).memory = s.memory
  workerRemovalClearsPending : ∀ s o r,
    r ∈ (removeWorker s o).rows → r.owner = o → isUndispatchedPending r.phase = false

theorem verified : Contract := by
  constructor
  · intro s binding owner req turn cid inv cmd wd hFull
    simp [evaluateGate, hFull, Terminal.needsCommandReview]
  · intro s binding owner req turn cid inv cmd wd hMatch
    simp only [evaluateGate]
    by_cases hNeed : Terminal.needsCommandReview (sessionMode s owner.session) = true
    · simp [hNeed, hMatch]
    · simp [hNeed]
  · intro s fg up active bind gen now live t verdict hStale
    simp [settleAuto, hStale]
  · intro s fg up active bind gen now live t verdict
    have hNotCurrent : currentAuto (recover s) fg gen t = false := by
      simp [currentAuto, recover]
    simp [settleAuto, hNotCurrent]
  · intro s fg up active bind gen now live t verdict out hMode hPrior hSettle r hMem hKey
    by_cases hCur : currentAuto s fg gen t = true
    · simp only [settleAuto, hCur, Bool.not_true, Bool.false_eq_true, ↓reduceIte] at hSettle
      cases hFind : findPendingAuto s t.reviewKey with
      | none => simp [hFind] at hSettle
      | some row =>
        simp only [hFind, hMode, Terminal.needsCommandReview] at hSettle
        cases hEff : (if (up && active && live row.owner && decide (now < t.deadline)) = true
            then verdict else Verdict.risk timeoutRiskReason) with
        | approveRemember rule =>
          simp only [hEff, ↓reduceIte, Option.some.injEq] at hSettle
          subst hSettle
          dsimp only at hMem
          exact updateNeverCreatesPendingOwner rfl hPrior r hMem hKey
        | approveOnce =>
          simp only [hEff, ↓reduceIte, Option.some.injEq] at hSettle
          subst hSettle
          dsimp only at hMem
          exact updateNeverCreatesPendingOwner rfl hPrior r hMem hKey
        | risk raw =>
          simp only [hEff, Option.some.injEq] at hSettle
          subst hSettle
          dsimp only at hMem
          exact updateNeverCreatesPendingOwner rfl hPrior r hMem hKey
    · simp [settleAuto, hCur] at hSettle
  · intro s key hNone
    have hAny : s.rows.any (fun r => r.key == key && r.phase == .approved) = false := by
      cases ha : s.rows.any (fun r => r.key == key && r.phase == .approved) with
      | false => rfl
      | true =>
        obtain ⟨r, hrMem, hrEq⟩ := List.any_eq_true.mp ha
        simp only [Bool.and_eq_true, beq_iff_eq] at hrEq
        exact False.elim (hNone r hrMem hrEq.1 hrEq.2)
    simp [dispatchApproved, hAny]
  · intro s key out hFirst
    by_cases hAny : s.rows.any (fun r => r.key == key && r.phase == .approved) = true
    · simp only [dispatchApproved, hAny, ↓reduceIte, Option.some.injEq] at hFirst
      subst hFirst
      simp [dispatchApproved, updateClearsApproved]
    · simp [dispatchApproved, hAny] at hFirst
  · intro s core r hMem hSess
    simp only [setMode, List.mem_map] at hMem
    obtain ⟨orig, _, hEq⟩ := hMem
    have hNotNe : (orig.owner.session != core) = false := by
      have : orig.owner.session = core := by
        by_cases hDiff : (orig.owner.session != core) = true
        · simp only [hDiff, ↓reduceIte] at hEq
          subst hEq
          simp [bne, hSess] at hDiff
        · simpa [bne] using hDiff
      simp [bne, this]
    simp only [hNotNe, Bool.false_eq_true, ↓reduceIte] at hEq
    subst hEq
    cases hp : orig.phase <;> simp [hp, isPendingOwner]
  · intros; rfl
  · intro s o r hMem hOwn
    simp only [removeWorker, List.mem_filter, Bool.not_eq_true'] at hMem
    have hBad := hMem.2
    subst hOwn
    cases hPend : isUndispatchedPending r.phase with
    | false => rfl
    | true => simp [hPend] at hBad

end DL.CommandReview
