import DL.CommandRuntime

namespace DL.Terminal

inductive HostPlatform where | linux | windows | macos | android | wasm
  deriving DecidableEq

/-- Forwarded caller environment variables for direct command lookup and profile
    locations. -/
def commandEnv : HostPlatform → List String
  | .windows => ["PATH", "PATHEXT", "HOME", "SystemRoot", "WINDIR", "COMSPEC", "USERPROFILE",
      "HOMEDRIVE", "HOMEPATH", "APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "TEMP", "TMP"]
  | _ => ["PATH", "HOME"]

theorem hostPathIncluded (host : HostPlatform) : "PATH" ∈ commandEnv host := by
  cases host <;> decide

inductive Exit where | code (value : Int) | signal (value : Int)
  deriving DecidableEq

inductive ProcessState where | owned | stopping | terminal (status : Exit)
  deriving DecidableEq

inductive ProcessAction where | poll | cancel | release
  deriving DecidableEq

inductive ProcessEffect where | none | observe | stop
  deriving DecidableEq

inductive ProcessObservation where | pending | exited (status : Exit) | acknowledged | fault

def processEffect : ProcessState → ProcessAction → ProcessEffect
  | .terminal _, _ => .none
  | _, .poll => .observe
  | .owned, .cancel => .stop
  | .stopping, .cancel => .none
  | _, .release => .stop

def advanceProcess (s : ProcessState) (a : ProcessAction) (o : ProcessObservation) : ProcessState :=
  match processEffect s a, o with
  | .observe, .exited code => .terminal code
  | .stop, .acknowledged => .stopping
  | _, _ => s

inductive Stream where | stdout | stderr
  deriving DecidableEq

/-- The two output slots are independent and transfer ownership once. If the
    native port has no pipe, no reader is synthesized. -/
def takePipe (slots : Stream → Option Nat) (selected : Stream) : Option Nat × (Stream → Option Nat) :=
  (slots selected, fun stream => if stream = selected then none else slots stream)

structure LifecycleFeatures : Prop where
  terminalStable : ∀ code a o, advanceProcess (.terminal code) a o = .terminal code
  stopNotExit : ∀ a o, a ≠ .poll → ∀ s, advanceProcess s a o = s ∨ advanceProcess s a o = .stopping
  cleanup : ∀ s, (∀ code, s ≠ .terminal code) → processEffect s .release = .stop
  failedObservationKeepsState : ∀ s a, advanceProcess s a .fault = s
  noSecondTake : ∀ slots stream, (takePipe (takePipe slots stream).2 stream).1 = none
  otherPipeUnchanged : ∀ slots selected other, other ≠ selected → (takePipe slots selected).2 other = slots other

theorem lifecycleVerified : LifecycleFeatures := by
  constructor
  · intros; rfl
  · intro a o different s
    cases a <;> cases s <;> cases o <;> simp_all [advanceProcess, processEffect]
  · intro s h
    cases s with
    | owned | stopping => rfl
    | terminal code => exact False.elim (h code rfl)
  · intro s a
    cases s <;> cases a <;> rfl
  · intro slots stream
    simp [takePipe]
  · intro slots selected other h
    simp [takePipe, h]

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

/-- Direct terminal execution modes without OS filesystem write sandboxing:
    `automatic` auto-reviews unmemorized commands and rejects risky calls directly;
    `confirm` auto-reviews unmemorized commands and asks the Owner on risky calls;
    `fullAccess` executes immediately without command review. -/
inductive Mode where | automatic | confirm | fullAccess
  deriving DecidableEq

def defaultMode : Mode := .automatic

def effectiveMode (saved : Option Mode) : Mode :=
  saved.getD defaultMode

def terminalReady (runtime : Bool) : Bool := runtime

def needsCommandReview : Mode → Bool
  | .automatic | .confirm => true
  | .fullAccess => false

def asksOwnerOnRisk : Mode → Bool
  | .confirm => true
  | .automatic | .fullAccess => false

def settingAllowed (localOwner runtime : Bool) : Bool :=
  localOwner && terminalReady runtime

/-- Android's bundled Linux userspace runtime permits direct launch when its
    startup probe succeeds; a broken runtime offers no terminal tool. -/
def guestLaunch (probeSucceeded : Bool) : Bool :=
  terminalReady probeSucceeded

theorem guestLaunchReady (probeSucceeded : Bool) :
    guestLaunch probeSucceeded = probeSucceeded := rfl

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

/-- Web/WASM client runs an embedded in-browser WASM Linux VM inside a dedicated
    Web Worker with a mounted `/workspace` tree and PTY serial/virtio console. -/
def wasmWorkspaceMount : String := "/workspace"

def wasmGuestArch : String := "x86_64"
def wasmGuestCpuCores : Nat := 2
/-- 32-bit `wasm32` QEMU (`HOST_LONG_BITS == 32`) enforces a strict `< 2048 MiB`
    simulated RAM ceiling (`2047 MiB` max). -/
def wasmGuestMemoryMiB : Nat := 2047
def wasmGuestMinMemoryMiB : Nat := 512
def wasmGuestSwapMiB : Nat := 2048
def wasmGuestZramEnabled : Bool := false
def wasmGuestDiskGiB : Nat := 32
def wasmGuestDiskChunkMiB : Nat := 2
def wasmTrimMinWrittenMiB : Nat := 64
def wasmTrimIdleSecs : Nat := 30
def wasmTrimCooldownSecs : Nat := 60

def wasmAutoTrimDue (booted : Bool) (activeHandles writtenMiB idleSecs sinceLastTrimSecs : Nat) : Bool :=
  booted && activeHandles == 0 &&
  writtenMiB >= wasmTrimMinWrittenMiB &&
  idleSecs >= wasmTrimIdleSecs &&
  sinceLastTrimSecs >= wasmTrimCooldownSecs

theorem wasmMemoryBounds : wasmGuestMinMemoryMiB ≤ wasmGuestMemoryMiB := by
  decide

theorem wasmNoZram : wasmGuestZramEnabled = false := rfl

theorem wasmAutoTrimRequiresBoot (a w i s : Nat) :
    wasmAutoTrimDue false a w i s = false := rfl

theorem wasmAutoTrimIdleOnly (b : Bool) (a w i s : Nat) (h : a ≠ 0) :
    wasmAutoTrimDue b a w i s = false := by
  simp [wasmAutoTrimDue, h]

theorem wasmAutoTrimRequiresWrites (b : Bool) (a w i s : Nat) (h : w < wasmTrimMinWrittenMiB) :
    wasmAutoTrimDue b a w i s = false := by
  simp [wasmAutoTrimDue, Nat.not_le.mpr h]

def wasmIsolationReady (crossOriginIsolated : Bool) : Bool :=
  crossOriginIsolated

def wasmGuestLaunch (crossOriginIsolated workerBooted : Bool) : Bool :=
  terminalReady (wasmIsolationReady crossOriginIsolated && workerBooted)

theorem wasmGuestLaunchReady (workerBooted : Bool) :
    wasmGuestLaunch true workerBooted = workerBooted := by
  simp [wasmGuestLaunch, wasmIsolationReady, terminalReady]

theorem wasmIsolationRequired (workerBooted : Bool) :
    wasmGuestLaunch false workerBooted = false := rfl

inductive WasmBootStage where
  | preparingStorage
  | downloadingAssets
  | decompressingImage
  | startingVm
  | bootingKernel
  | verifyingRuntime
  deriving DecidableEq

def wasmBootStageRange : WasmBootStage → Nat × Nat
  | .preparingStorage => (2, 10)
  | .downloadingAssets => (10, 55)
  | .decompressingImage => (55, 65)
  | .startingVm => (65, 75)
  | .bootingKernel => (75, 90)
  | .verifyingRuntime => (90, 99)

def wasmBootPercent (stage : WasmBootStage) (done total : Nat) : Nat :=
  let (lo, hi) := wasmBootStageRange stage
  if total = 0 then lo
  else lo + ((min done total) * (hi - lo)) / total

def wasmMemoryFallbackTier (currentMiB : Nat) : Option Nat :=
  if currentMiB > 1024 then some 1024
  else if currentMiB > wasmGuestMinMemoryMiB then some wasmGuestMinMemoryMiB
  else none

theorem wasmBootPercentInRange (stage : WasmBootStage) (done total : Nat) :
    (wasmBootStageRange stage).1 ≤ wasmBootPercent stage done total ∧
    wasmBootPercent stage done total ≤ (wasmBootStageRange stage).2 := by
  unfold wasmBootPercent
  by_cases h : total = 0
  · simp [h]
    cases stage <;> simp [wasmBootStageRange]
  · simp only [h, ↓reduceIte]
    have hmul : min done total * ((wasmBootStageRange stage).2 - (wasmBootStageRange stage).1) ≤
        total * ((wasmBootStageRange stage).2 - (wasmBootStageRange stage).1) :=
      Nat.mul_le_mul_right _ (Nat.min_le_right done total)
    have hdiv : (min done total * ((wasmBootStageRange stage).2 - (wasmBootStageRange stage).1)) / total ≤
        (wasmBootStageRange stage).2 - (wasmBootStageRange stage).1 :=
      Nat.div_le_of_le_mul hmul
    cases stage <;> simp [wasmBootStageRange] at hdiv ⊢ <;> omega

theorem wasmBootPercentBelowComplete (stage : WasmBootStage) (done total : Nat) :
    wasmBootPercent stage done total < 100 := by
  have h := (wasmBootPercentInRange stage done total).2
  cases stage <;> simp [wasmBootStageRange] at h <;> omega

theorem wasmMemoryFallbackDecreases (cur next : Nat) (h : wasmMemoryFallbackTier cur = some next) :
    wasmGuestMinMemoryMiB ≤ next ∧ next < cur := by
  unfold wasmMemoryFallbackTier at h
  split at h
  · simp only [Option.some.injEq] at h
    subst h
    refine ⟨by decide, by omega⟩
  · split at h
    · simp only [Option.some.injEq] at h
      subst h
      exact ⟨Nat.le_refl _, by omega⟩
    · cases h

theorem wasmMemoryFallbackStopsAtFloor : wasmMemoryFallbackTier wasmGuestMinMemoryMiB = none := by
  decide

def selectWasmNetworkRelay (enabled : Bool) (customRelay defaultRelay : Option String) :
    Option String :=
  if !enabled then none
  else match customRelay with
    | some url => if url.isEmpty then defaultRelay else some url
    | none => defaultRelay

theorem disabledNoWasmRelay (customRelay defaultRelay : Option String) :
    selectWasmNetworkRelay false customRelay defaultRelay = none := rfl

theorem customOverridesDefaultWasmRelay (url : String) (defaultRelay : Option String)
    (nonEmpty : url.isEmpty = false) :
    selectWasmNetworkRelay true (some url) defaultRelay = some url := by
  simp [selectWasmNetworkRelay, nonEmpty]

theorem enabledUsesDefaultWasmRelay (defaultRelay : Option String) :
    selectWasmNetworkRelay true none defaultRelay = defaultRelay := rfl

/-- Explicit platform assumptions for the in-browser 64-bit x86_64 WASM Linux VM:
    Cross-Origin Isolation enables `SharedArrayBuffer` pthreads, cold boot reaches
    a responsive `x86_64` shell prompt, `/workspace` reflects and persists the
    Session workspace files across commands, PTY/serial I/O preserves ordered byte
    delivery and exit status framing, a 32 GiB chunked sparse `ext4` virtual SSD
    plus 2 GiB SSD swap (without `zram`) are backed by OPFS
    `FileSystemSyncAccessHandle` in a Dedicated Worker, and `FITRIM` discards
    reclaim freed 2 MiB OPFS chunks. -/
structure WasmGuestAssumptions (isolated booted : Bool)
    (arch64 workspaceMounted shellResponsive exitFramed ssdMounted trimReclaims : Prop) : Prop where
  isolationWitness : booted = true → isolated = true
  bootWitness : booted = true →
    arch64 ∧ workspaceMounted ∧ shellResponsive ∧ exitFramed ∧ ssdMounted ∧ trimReclaims

structure ModeFeatures : Prop where
  defaultAutomatic : effectiveMode none = .automatic
  unavailableDisables : terminalReady false = false
  fullNeverReviews : needsCommandReview .fullAccess = false
  reviewModesGate : needsCommandReview .automatic = true ∧ needsCommandReview .confirm = true
  automaticNeverAsksOwner : asksOwnerOnRisk .automatic = false
  confirmAsksOwner : asksOwnerOnRisk .confirm = true
  onlyLocalCanSelect : ∀ runtime, settingAllowed false runtime = false

theorem modesVerified : ModeFeatures :=
  ⟨rfl, rfl, rfl, ⟨rfl, rfl⟩, rfl, rfl, fun _ => rfl⟩

/-- Each active Session has one default workspace directory: its project folder,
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
  "Optional launch directory. Defaults to the Session workspace; relative paths resolve from it. Choose an existing directory."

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

def commandPathArgs (args : List String) : List String :=
  args ++ ["--dl-host-path"]

structure FeatureSpec : Prop where
  modes : ModeFeatures
  lifecycle : LifecycleFeatures
  embeddedShell : ∀ host, CommandRuntime.dispatch host (CommandRuntime.filename host "bash") =
    some (.shell false)
  stopIsNotExit : ∀ s observation, advanceProcess s .cancel observation = s ∨
    advanceProcess s .cancel observation = .stopping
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
  wasmIsolationGate : ∀ booted, wasmGuestLaunch false booted = false
  wasmRelayDisabled : ∀ custom fallback, selectWasmNetworkRelay false custom fallback = none
  wasmMemoryFloor : wasmGuestMinMemoryMiB ≤ wasmGuestMemoryMiB
  wasmNoZramEnabled : wasmGuestZramEnabled = false
  wasmAutoTrimGated : ∀ a w i s, wasmAutoTrimDue false a w i s = false
  wasmAutoTrimRequiresIdle : ∀ b a w i s, a ≠ 0 → wasmAutoTrimDue b a w i s = false
  wasmBootProgressRange : ∀ stage done total,
    (wasmBootStageRange stage).1 ≤ wasmBootPercent stage done total ∧
    wasmBootPercent stage done total ≤ (wasmBootStageRange stage).2
  wasmBootProgressBelowComplete : ∀ stage done total, wasmBootPercent stage done total < 100
  wasmMemoryFallbackBounded : ∀ cur next, wasmMemoryFallbackTier cur = some next →
    wasmGuestMinMemoryMiB ≤ next ∧ next < cur
  wasmMemoryFallbackFloor : wasmMemoryFallbackTier wasmGuestMinMemoryMiB = none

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
  reportedExit : Nat → Exit → Prop
  shellExit : Nat → Exit → Prop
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
    reachable by a child process through an inherited descriptor. -/
structure ArchivePort where
  childCanOpen : Nat → Prop
  hostPrivate : Nat → Prop

structure ArchiveAssumptions (port : ArchivePort) : Prop where
  noChildAccess : ∀ archive, port.hostPrivate archive → ¬ port.childCanOpen archive

/-- Direct launches resolve and execute a host PATH entry through both native
    transports, including a nested shell and external pipeline. -/
structure HostCommandAssumption where
  observed : Bool → Prop
  hostCommandRuns : ∀ tty, observed tty

theorem verified (commands : CommandRuntime.FeatureSpec) : FeatureSpec := by
  refine ⟨modesVerified, lifecycleVerified, ?_,
    fun s o => lifecycleVerified.stopNotExit .cancel o (by decide) s,
    ?_, fun _ => rfl, rfl, ?_, fun _ => rfl, fun _ => rfl, ?_, ?_, ?_, rfl, ?_, ?_,
    exitIsObservation, failedSubmissionIsError,
    fun _ _ => rfl, fun _ _ _ _ => rfl, assignedWorkspaceStable,
    fun _ _ _ => archiveReadScoped, fun _ _ _ _ => ownerReadScoped,
    fun _ _ => archivePageNoSkip, explicitReadNeverWrites,
    wasmIsolationRequired, disabledNoWasmRelay,
    wasmMemoryBounds, wasmNoZram, wasmAutoTrimRequiresBoot, wasmAutoTrimIdleOnly,
    wasmBootPercentInRange, wasmBootPercentBelowComplete,
    wasmMemoryFallbackDecreases, wasmMemoryFallbackStopsAtFloor⟩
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
