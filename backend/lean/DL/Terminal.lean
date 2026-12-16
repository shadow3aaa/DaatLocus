import DL.Sandbox
import DL.CommandRuntime

namespace DL.Terminal

inductive Tool where | exec | writeStdin
  deriving DecidableEq

def name : Tool → String
  | .exec => "bash"
  | .writeStdin => "write_stdin"

structure Owner where
  generation : Nat
  core : Nat
  actor : Nat
  deriving DecidableEq

structure Handle where
  owner : Owner
  serial : Nat
  deriving DecidableEq

def usable (who : Owner) (h : Handle) : Bool := who == h.owner

inductive Effect where | start | observe | input | refuse
  deriving DecidableEq

def effect (tool : Tool) (empty tty : Bool) : Effect :=
  match tool with
  | .exec => .start
  | .writeStdin => if empty then .observe else if tty then .input else .refuse

def modelSession (exited : Bool) (handle : Handle) : Option Handle :=
  if exited then none else some handle

def canInteract (busy owned : Bool) : Bool := owned && !busy

def defaultWaitMillis : Nat := 1000
def maxWaitMillis : Nat := 5000
def waitMillis (requested : Option Nat) : Nat := min maxWaitMillis (requested.getD defaultWaitMillis)

def waitDescription : String :=
  s!"yield_time_ms controls how long this call waits before returning (default {defaultWaitMillis} ms, capped at {maxWaitMillis} ms); it is not a process timeout."

inductive Phase where | starting | running | draining | ended | failed
  deriving DecidableEq

/-- Observing a process is independent of its exit code or signal. A failed
    input submission belongs to the submitting call, not later observations. -/
def resultFailed (phase : Phase) (submittedInput inputFailed : Bool) : Bool :=
  phase == .failed || (submittedInput && inputFailed)

theorem exitIsObservation (phase : Phase) (inputFailed : Bool) (healthy : phase ≠ .failed) :
    resultFailed phase false inputFailed = false := by
  cases phase <;> simp_all [resultFailed]

theorem failedSubmissionIsError (phase : Phase) : resultFailed phase true true = true := by
  simp [resultFailed]

def continuation (phase : Phase) (handle : Handle) : Option Handle :=
  if phase == .starting || phase == .running then some handle else none

def replyReady (phase : Phase) (deadline poll hasOutput inputSettled : Bool) : Bool :=
  phase == .ended || phase == .failed || deadline ||
    (phase == .running && poll && hasOutput && inputSettled)

def canWrite (phase : Phase) (tty outstanding : Bool) : Bool :=
  tty && !outstanding && (phase == .starting || phase == .running)

/-- Captured `owner` is supplied by the local executor, never by model text.
    Only assigned workers in an active Session may use tools. -/
def authorized (worker active : Bool) : Bool := worker && active

inductive Mode where | automatic | manual | fullAccess
  deriving DecidableEq

inductive Launch where | sandboxed | direct
  deriving DecidableEq

/-- Probe only fixed, application-owned temporary objects. The outside
    marker must be writable by the host and readable by the workload, which
    must write the inside marker, reject the outside write and exit normally.
    The host also verifies both marker contents after exit. -/
def sandboxAvailable (hostWrite outsideRead insideWrite outsideDenied unchanged exited : Bool) : Bool :=
  hostWrite && outsideRead && insideWrite && outsideDenied && unchanged && exited

/-- All three modes use the same Session preference. Confirmed absence of a
    usable sandbox overrides the effective mode, not the saved preference.
    An inconclusive probe is not confirmed unavailability. -/
def effectiveMode (confirmedUnavailable : Bool) (saved : Option Mode) : Mode :=
  if confirmedUnavailable then .fullAccess else saved.getD .automatic

def launchMode (runtime sandboxReady : Bool) (mode : Mode) : Option Launch :=
  if !runtime then none else
  match mode with
  | .fullAccess => some .direct
  | .automatic | .manual => if sandboxReady then some .sandboxed else none

/-- A Linux userspace loader is a runtime, not a filesystem sandbox. A
    successful probe permits direct launch only; a broken runtime offers no tool. -/
def guestLaunch (probeSucceeded : Bool) : Option Launch :=
  launchMode probeSucceeded false (effectiveMode true none)

theorem guestLaunchDirect (probeSucceeded : Bool) :
    guestLaunch probeSucceeded = (if probeSucceeded then some .direct else none) := by
  cases probeSucceeded <;> rfl

/-- The guest home is app-owned independently of the bundled rootfs version. -/
def guestHome : String := "/root"

/-- Guest identity is virtual; it does not change the Android process identity. -/
def guestRootId : Nat := 0

/-- Android's APK entrypoint and Linux ELF loading must work together on the
    device. A marker written through the workspace alias must also be readable
    through the home binding when the workspace is a subdirectory of it. The
    guest must report the virtual root UID/GID and launch its package manager
    through PATH; this does not assert repository access or installation. -/
structure GuestAssumptions (probe : Bool)
    (reexec mappedWorkspace mappedHome : Prop) (uid gid : Nat)
    (packageManagerStarts inheritedTerminal : Prop) : Prop where
  probeWitness : probe = true →
    reexec ∧ mappedWorkspace ∧ mappedHome ∧ uid = guestRootId ∧ gid = guestRootId ∧ packageManagerStarts
  terminalRelay : inheritedTerminal

def permissionReview (runtime sandboxReady : Bool) (mode : Mode) : Bool :=
  launchMode runtime sandboxReady mode == some .sandboxed

def automaticReview (runtime sandboxReady : Bool) (mode : Mode) : Bool :=
  permissionReview runtime sandboxReady mode && mode == .automatic

def settingAllowed (localOwner runtime sandboxReady : Bool) (mode : Mode) : Bool :=
  localOwner && (launchMode runtime sandboxReady mode).isSome

/-- Recheck the offered launch kind before issue. A native error never changes
    the dispatch for this call. A potentially systemic startup error triggers
    a fresh fixed sandbox probe, not a replay; revoke affected live handles
    on a launch-kind change (or confirmed sandbox failure). Archived reads are
    still scoped to the same owner and do not dispatch a process. Pending extra
    write reviews stop without a grant when their sandbox is disabled. -/
def offeredLaunch (offered current : Option Launch) : Option Launch :=
  if offered == current then current else none

structure ModeFeatures : Prop where
  sandboxEvidence : ∀ host read inside denied unchanged exited,
    sandboxAvailable host read inside denied unchanged exited = true → denied = true ∧ unchanged = true
  directRequiresModeOrConfirmed : ∀ saved runtime ready,
    launchMode runtime ready (effectiveMode false saved) = some .direct → saved = some .fullAccess
  noUnverifiedFallback : ∀ mode runtime,
    mode ≠ .fullAccess → launchMode runtime false mode = none
  defaultAutomatic : effectiveMode false none = .automatic
  allSessionsWithoutSandbox : ∀ saved, effectiveMode true saved = .fullAccess
  fullNeverReviews : ∀ runtime ready, permissionReview runtime ready .fullAccess = false
  onlyLocalCanSelect : ∀ runtime ready mode, settingAllowed false runtime ready mode = false
  changedOfferRefuses : ∀ offered current, offered ≠ current → offeredLaunch offered current = none

theorem modesVerified : ModeFeatures := by
  constructor
  · intro host read inside denied unchanged exited ok
    cases denied <;> cases unchanged <;> simp_all [sandboxAvailable]
  · intro saved runtime ready
    cases saved with
    | none => cases runtime <;> cases ready <;> decide
    | some mode => cases mode <;> cases runtime <;> cases ready <;> decide
  · intro mode runtime restricted
    cases mode <;> cases runtime <;> simp_all [launchMode]
  · rfl
  · intro saved; rfl
  · intro runtime ready
    cases runtime <;> rfl
  · intros; rfl
  · intro offered current changed
    simp [offeredLaunch, changed]

/-- Each active Session has one writable workspace root: its project folder,
    or else a directory reserved for that Session under the host's general
    root. Moving a Session changes the root and fences earlier handles. -/
inductive Binding where
  | folder (path : String)
  | general
  deriving DecidableEq

/-- Opaque UUIDv4 allocated by the host. It is never derived from a Core ID. -/
abbrev WorkspaceId := Fin (2 ^ 128)
abbrev WorkspaceBindings := Nat → Option WorkspaceId

def workspace (generalRoot : String) (uuidName : WorkspaceId → String)
    (assigned : Option WorkspaceId) : Binding → Option String
  | .folder path => some path
  | .general => assigned.map (fun id => generalRoot ++ "/workspace-" ++ uuidName id)

/-- Allocated on first use, with an atomic exclusive directory creation before
    storing the identifier in the local database. A collision is never adopted.
    Database failure does not make an unbound directory a valid workspace.
    On reopen use the stored identifier; a fresh database (including each new
    in-memory backend) begins with no bindings. Portable exports omit them.
    An existing binding must still resolve to its own canonical directory. -/
def assignWorkspace (rows : WorkspaceBindings) (core : Nat) (candidate : WorkspaceId)
    (created committed : Bool) : WorkspaceBindings :=
  if created && committed && (rows core).isNone then
    fun key => if key = core then some candidate else rows key
  else rows

theorem assignedWorkspaceStable (rows : WorkspaceBindings) (core : Nat) (old candidate : WorkspaceId)
    (created committed : Bool) (bound : rows core = some old) :
    assignWorkspace rows core candidate created committed = rows := by
  simp [assignWorkspace, bound]

inductive Workdir where
  | absolute (path : String)
  | relative (path : String)
  | ambiguous -- e.g. a Windows drive-relative or root-relative path

def selectWorkdir (root : String) (join : String → String → String) : Option Workdir → Option String
  | none => some root
  | some (.absolute path) => some path
  | some (.relative path) => some (join root path)
  | some .ambiguous => none

def workdirDescription : String :=
  "Optional launch directory. Defaults to the Session workspace; relative paths resolve from it. Choose an existing directory. This does not change write permissions."

def withinLiveLineage (cancelled : List Bool) : Bool := !cancelled.any id

theorem cancelledLineageRefuses {cancelled : List Bool} (h : true ∈ cancelled) :
    withinLiveLineage cancelled = false := by
  have any : cancelled.any id = true := List.any_eq_true.mpr ⟨true, h, rfl⟩
  simp [withinLiveLineage, any]

def readyToIssue (allowed registered issued : Bool) : Bool := allowed && registered && !issued

inductive Recovery where | consultModel | unknown
  deriving DecidableEq

/-- Registered terminal calls without a receipt end as unknown after loss of
    their live continuation. No re-enqueue, even if Issue never committed. -/
def recover (registered receipt : Bool) : Recovery :=
  if registered && !receipt then .unknown else .consultModel

/-- Read the next contiguous byte window, never a suffix that skips the cursor.
    For new host archives the oldest offset is zero. -/
def readWindow (oldest endIndex cursor limit : Nat) : Option (Nat × Nat × Nat) :=
  if cursor > endIndex then none else
    let start := max oldest cursor
    some (start, min endIndex (start + limit), start - cursor)

structure Output where
  oldest : Nat
  endIndex : Nat

def observe (output : Output) (cursor limit : Nat) :=
  (readWindow output.oldest output.endIndex cursor limit, output)

def pageBytes : Nat := 16 * 1024

def archiveRead (requester owner : Owner) (interactive : Bool) : Bool :=
  interactive && requester == owner

def ownerRead (core : Nat) (owner : Owner) (foreground active : Bool) : Bool :=
  foreground && active && core == owner.core

/-- The archive branch requires the output ID and cursor and forbids all
    live-session interaction fields. -/
def explicitRead (id : Bool) (cursor : Option Nat) (hasInteraction : Bool) : Bool :=
  id && cursor.isSome && !hasInteraction

theorem archiveReadScoped {requester owner interactive}
    (h : archiveRead requester owner interactive = true) : requester = owner :=
  beq_iff_eq.mp (Bool.and_eq_true_iff.mp h).2

theorem ownerReadScoped {core owner foreground active}
    (h : ownerRead core owner foreground active = true) : core = owner.core :=
  beq_iff_eq.mp (Bool.and_eq_true_iff.mp h).2

theorem explicitReadNeverWrites (id : Bool) (cursor : Option Nat) : explicitRead id cursor true = false := by
  simp [explicitRead]

theorem archivePageNoSkip {last cursor} (h : cursor ≤ last) :
    readWindow 0 last cursor pageBytes = some (cursor, min last (cursor + pageBytes), 0) := by
  simp [readWindow, Nat.not_lt.mpr h]

/-- Text display may leave an incomplete UTF-8 prefix for the next page.
    Advance only through the bytes actually converted, not through lookahead. -/
def nextTextCursor (start stop pendingUtf8 : Nat) : Nat := start + (stop - start - pendingUtf8)

theorem textCursorBound {start stop pending} (h : start ≤ stop) :
    start ≤ nextTextCursor start stop pending ∧ nextTextCursor start stop pending ≤ stop := by
  unfold nextTextCursor
  omega

/-- The file transport reports the number of bytes accepted. On failure retain
    only the verified contiguous prefix, and count later observed bytes as lost. -/
def captured (stored missing accepted observed : Nat) : Nat × Nat :=
  if missing = 0 then (stored + min accepted observed, observed - accepted)
  else (stored, missing + observed)

theorem gapNeverExtendsPrefix {stored missing accepted observed}
    (gap : missing ≠ 0) : (captured stored missing accepted observed).1 = stored := by
  simp [captured, gap]

def launchArgs (command : String) : List String := ["--dl-command-bundle", command]

def brokerChildArgs (command : String) : List String := ["--dl-command-pty-child", command]

def commandPathArgs (hostReads : Bool) (args : List String) : List String :=
  args ++ if hostReads then ["--dl-host-path"] else []

def launchPolicy (grants : List Sandbox.Grant) : Sandbox.Policy :=
  { grants, exclusions := [], readOnly := false, hostReads := true }

theorem sessionReadDoesNotNeedGrant (grants path) :
    Sandbox.permits (launchPolicy grants).hostReads
      (Sandbox.effective (launchPolicy grants)) .read path = true := by
  apply Sandbox.hostReadsUnrestricted

/- Implementation boundary: only the trusted host supplies the installed
   image, pre-audited runtime read paths and the general root. A launch's
   writable grant is its Session's canonical `workspace`, plus the launching
   Worker's own reviewed sandbox scopes (AgentPermission.launchScopes); the
   bundle and runtime paths cannot be written; other ordinary files are
   readable and executable subject to OS permissions. The sandbox restricts
   filesystem writes only; network access is not restricted.
    The staged bundle is a read-only dependency. Revalidate the canonical
    workspace binding, resolve the selected workdir to an existing canonical
    directory without shell expansion, then admit it under the same sandbox
    policy. The launch directory never contributes a grant. Existing application
     data may not overlap the workspace or runtime grants. The shell prepends its
     own bundle to the forwarded PATH in native search order. Source is a
     single operand, never an option.
    Only the effective full-access mode launches the same bundle as the app's
     OS user, without changing connector privileges or inheriting
    additional environment variables. A failed sandbox launch is never retried
    as a direct launch. Full access is not a security boundary.

   Each successful Issue is allowed one dispatch, outside the single writer.
    Output is written as bytes in observed stdout/stderr order, in a private
    temporary host archive scoped to the backend lifetime, with a separate
    opaque ID not usable for input. No terminal/child inherits the file handle
    or receives a writable grant for it. Text pages replace invalid UTF-8 but
    do not split valid UTF-8; exports stream the exact stored bytes. An I/O gap
    is explicit. A yield deadline is not exit. A supervisor exit gets
   a bounded drain interval, with incompleteness recorded, and never asserts
   that all descendants exited. Cancellation requests stop, not success.
   The reserved basename/argv entry carries only an opaque command operand;
   it sets the initial PATH before the requested source runs. A
   spawned process with a lost receipt is not evidence of failure to start.

     No cumulative call quota. Limits: 16 owned process handles globally and
    16 KiB per output page, not a total log size. Ended handles may be evicted
     without revoking archive reads. Old IDs are never rebound. Suspend, changes
   to the admitted conversation and cancellation of any job in the launch's
   ancestry fence the handle and request stop. Missing owner jobs fail closed.
    Ordinary pipe launches have closed stdin; PTY launches require native
    terminal transport under the selected launch mode and never downgrade. Empty input
   polls without writing. Nonempty input is bounded (8 KiB) and submitted
   at most once, serialized per process, and a write is not a new spawn.
   A busy interaction is refused. A per-process writer accepts at most one
   outstanding submission, which can remain pending after the call yields;
   a failed write can be partial and must not be retried by the executor.
    Implicit model observations advance only through bytes returned. Explicit
    reads at a byte cursor do not advance the live cursor, and bypass process
    lease and workspace admission because they never touch the process. On
    exit or during drain, output IDs remain available but input IDs do not.
   Report incomplete output at a deadline during drain. The wait deadline
   never stops a process. Retain capacity for native I/O not yet retired.
    The host may inspect a bounded output page for an active conversation
    independently of model calls, including after a process exits.
   A Windows PTY is attached by the confined broker with non-inherited pipe
   handles. Its separate diagnostics pipe carries startup and child-exit
   observations that the PTY output cannot supply. Exit of the broker without
   a child-exit observation is a transport failure, not a shell exit code.
   Only an explicit completed relay plus host EOF certifies complete output.
   The broker's reserved child entry binds only the attached console and
   checks native terminal status on all three standard descriptors before
   evaluating any model-provided source.
   No replay of a registered call. -/

structure FeatureSpec (port : Sandbox.NativePort) : Prop where
  modes : ModeFeatures
  isolatedLaunch : ∀ host p cmd handle, Sandbox.Open port host p cmd handle →
    ∃ e, Sandbox.engineFor host = some e
  nativeFailureStops : ∀ host p cmd plan handle, Sandbox.compile host p cmd = .ok plan →
    ¬ port.admitted plan handle → ¬ Sandbox.Open port host p cmd handle
  embeddedShell : ∀ host, CommandRuntime.dispatch host (CommandRuntime.filename host "bash") =
    some (.shell false)
  scopedEffects : Sandbox.PlatformAssumptions port → Sandbox.IsolationFeatures port
  stopIsNotExit : ∀ s observation, Sandbox.advance s .cancel observation = s ∨
    Sandbox.advance s .cancel observation = .stopping
  distinctOwner : ∀ who h, usable who h = true → who = h.owner
  pollOnlyObserves : ∀ tty, effect .writeStdin true tty = .observe
  pipeInputClosed : effect .writeStdin false false = .refuse
  serialInteraction : ∀ owned, canInteract true owned = false
  noExitedSession : ∀ h, modelSession true h = none
  drainingHasNoContinuation : ∀ h, continuation .draining h = none
  deadlineCanReply : ∀ phase poll output settled, replyReady phase true poll output settled = true
  outstandingDoesNotWrite : ∀ phase tty, canWrite phase tty true = false
  singleIssue : ∀ allowed registered, readyToIssue allowed registered true = false
  unrecoveredIsNotReplay : recover true false = .unknown
  independentRead : ∀ output cursor limit, (observe output cursor limit).2 = output
  outOfRange : ∀ oldest endIndex cursor limit, endIndex < cursor →
    readWindow oldest endIndex cursor limit = none
  processObservationNotError : ∀ phase inputFailed, phase ≠ .failed →
    resultFailed phase false inputFailed = false
  inputSubmissionError : ∀ phase, resultFailed phase true true = true
  workdirKeepsPolicy : ∀ host p (cmd : Sandbox.Invocation) directory a b,
    Sandbox.compile host p cmd = .ok a →
    Sandbox.compile host p { cmd with directory := directory } = .ok b →
    a.grants = b.grants ∧ a.exclusions = b.exclusions ∧ a.hostReads = b.hostReads
  workspaceRequiresBinding : ∀ root uuidName, workspace root uuidName none .general = none
  workspaceNeverAdopts : ∀ rows core candidate committed,
    assignWorkspace rows core candidate false committed = rows
  workspaceBindingStable : ∀ rows core old candidate created committed, rows core = some old →
    assignWorkspace rows core candidate created committed = rows
  archiveScoped : ∀ requester owner interactive, archiveRead requester owner interactive = true → requester = owner
  ownerArchiveScoped : ∀ core owner foreground active, ownerRead core owner foreground active = true → core = owner.core
  sequentialArchivePage : ∀ last cursor, cursor ≤ last →
    readWindow 0 last cursor pageBytes = some (cursor, min last (cursor + pageBytes), 0)
  cursorReadOnly : ∀ id cursor, explicitRead id cursor true = false

/-- A real transport must start the embedded binary under the selected
    platform sandbox, with a usable runtime and the bundle visible to nested
    commands. Process stdout/stderr drains must observe pipe EOF or report a
    gap. Neither property follows from either library in isolation. -/
inductive Stdio where | closed | pipe | terminal
  deriving DecidableEq

structure NativeIo where
  attached : Nat → Bool → Prop
  seesStdio : Nat → Stdio → Stdio → Stdio → Prop
  reachesBundle : Nat → Prop
  inputAccepted : Nat → List UInt8 → Prop
  cookedInput : Nat → List UInt8 → List UInt8
  readsToCompletion : Nat → Prop
  inputReceived : Nat → List UInt8 → Prop
  reportedExit : Nat → Sandbox.Exit → Prop
  shellExit : Nat → Sandbox.Exit → Prop
  drainClaimsComplete : Nat → Prop
  hostEof : Nat → Prop
  wasRelayed : Nat → Prop
  emitsBeforeInput : Nat → Prop
  flowedBeforeInput : Nat → Prop

structure PlatformAssumptions (io : NativeIo) : Prop where
  bundleVisible : ∀ handle tty, io.attached handle tty → io.reachesBundle handle
  drainTruthful : ∀ handle, io.drainClaimsComplete handle → io.hostEof handle ∧ io.wasRelayed handle
  nativePipes : ∀ handle, io.attached handle false → io.seesStdio handle .closed .pipe .pipe
  nativeTty : ∀ handle, io.attached handle true → io.seesStdio handle .terminal .terminal .terminal
  liveRelay : ∀ handle, io.attached handle true → io.emitsBeforeInput handle →
    io.flowedBeforeInput handle
  inputRelay : ∀ handle bytes, io.attached handle true → io.inputAccepted handle bytes →
    io.readsToCompletion handle → io.inputReceived handle (io.cookedInput handle bytes)
  exitTruthful : ∀ handle tty exit, io.attached handle tty →
    io.reportedExit handle exit → io.shellExit handle exit

/-- The anonymous/unshareable archive is held by the host only. It is not
    reachable by a sandboxed child through a pathname or inherited descriptor. -/
structure ArchivePort where
  childCanOpen : Nat → Prop
  hostPrivate : Nat → Prop

structure ArchiveAssumptions (port : ArchivePort) : Prop where
  noChildAccess : ∀ archive, port.hostPrivate archive → ¬ port.childCanOpen archive

/-- Host-read launches resolve and execute a host PATH entry through both
    native transports, including a nested shell and external pipeline. This
    crosses environment forwarding, Rubash lookup and native process launch;
    the PATH entry does not grant writes. -/
structure HostCommandAssumption where
  observed : Bool → Prop
  hostCommandRuns : ∀ tty, observed tty

/-- Selecting a readable directory outside the writable workspace works at
    native launch, even on systems that restrict subsequent `chdir`. Relative
    I/O resolves there, including in an inheriting nested shell, without
    gaining writes there or losing the original workspace write grant. -/
structure HostWorkdirAssumption where
  observed : Bool → Prop
  readOnlyStartup : ∀ tty, observed tty

/-- Native host probes can distinguish a working write boundary from a shell
    that runs but can also modify a host-writable sibling marker. Direct mode
    uses the same bundled shell and terminal transport with no sandbox policy. -/
structure ModePort where
  probePassed : Prop
  fixedWriteBoundary : Prop
  directObserved : Bool → Prop

structure ModePortAssumptions (port : ModePort) : Prop where
  fixedProbeDistinguishesWrites : port.probePassed ↔ port.fixedWriteBoundary
  directBundleAndTransport : ∀ tty, port.directObserved tty

theorem verified (port : Sandbox.NativePort) (sandbox : Sandbox.FeatureSpec port)
    (commands : CommandRuntime.FeatureSpec) : FeatureSpec port := by
  refine ⟨modesVerified, sandbox.noPlainLaunch port, sandbox.noFallback port, ?_, sandbox.isolate,
    fun s o => sandbox.stopNotExit .cancel o (by decide) s, ?_, fun _ => rfl, rfl,
    ?_, fun _ => rfl, fun _ => rfl, ?_, ?_, ?_, rfl, ?_, ?_,
    exitIsObservation, failedSubmissionIsError, fun _ _ _ _ _ _ => Sandbox.samePolicy,
    fun _ _ => rfl, fun _ _ _ _ => rfl, assignedWorkspaceStable,
    fun _ _ _ => archiveReadScoped, fun _ _ _ _ => ownerReadScoped,
    fun _ _ => archivePageNoSkip, explicitReadNeverWrites⟩
  · intro host
    exact commands.publishedDispatch host ("bash", .shell false) (by simp [CommandRuntime.catalog])
  · intro who h yes
    exact beq_iff_eq.mp yes
  · intros; simp [canInteract]
  · intros; simp [replyReady]
  · intros; simp [canWrite]
  · intros; simp [readyToIssue]
  · intros; rfl
  · intro oldest last cursor limit beyond
    simp [readWindow, beyond]

end DL.Terminal
