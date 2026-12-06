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
    `active` means the conversation is active. There is no enable switch,
    mode or grant: the per-Session sandbox workspace is the boundary. Only
    assigned workers may use tools. -/
def authorized (worker active : Bool) : Bool := worker && active

/-- Each active Session has one writable workspace root: its project folder,
    or else a directory reserved for that Session under the host's general
    root. Moving a Session changes the root and fences earlier handles. -/
inductive Binding where
  | folder (path : String)
  | general
  deriving DecidableEq

def workspace (generalRoot : String) (core : Nat) : Binding → String
  | .folder path => path
  | .general => generalRoot ++ "/workspace-" ++ toString core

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

/-- Cursors are independent of consumption and are never changed by reading.
    Report the discarded prefix separately; a future cursor is invalid. -/
def readWindow (oldest endIndex cursor limit : Nat) : Option (Nat × Nat × Nat) :=
  if cursor > endIndex then none else
    let start := max oldest cursor
    some (start, min endIndex (start + limit), start - cursor)

structure Output where
  oldest : Nat
  endIndex : Nat

def observe (output : Output) (cursor limit : Nat) :=
  (readWindow output.oldest output.endIndex cursor limit, output)

/-- Model results retain the latest bounded suffix of unread output even at exit. -/
def modelWindow (output : Output) (cursor limit : Nat) : Nat × Nat × Nat :=
  let start := max (max output.oldest cursor) (output.endIndex - limit)
  (start, output.endIndex, start - cursor)

def launchArgs (command : String) : List String := ["--dl-command-bundle", command]

def brokerChildArgs (command : String) : List String := ["--dl-command-pty-child", command]

def commandPathArgs (hostReads : Bool) (args : List String) : List String :=
  args ++ if hostReads then ["--dl-host-path"] else []

/-- The device daemon's separately configured profile does not inherit the
    interactive Session's host-read policy. -/
def launchPolicy (device : Bool) (grants : List Sandbox.Grant) : Sandbox.Policy :=
  { grants, exclusions := [], readOnly := device, hostReads := !device }

theorem sessionReadDoesNotNeedGrant (grants path) :
    Sandbox.permits (launchPolicy false grants).hostReads
      (Sandbox.effective (launchPolicy false grants)) .read path = true := by
  apply Sandbox.hostReadsUnrestricted

/- Implementation boundary: only the trusted host supplies the installed
   image, pre-audited runtime read paths and the general root. A launch's
   writable grant is its Session's canonical `workspace`, plus the launching
   Worker's own reviewed sandbox scopes (AgentPermission.launchScopes); the
   bundle and runtime paths cannot be written; other ordinary files are
   readable and executable subject to OS permissions. Native network
   restrictions are unchanged.
   The staged bundle is a read-only dependency; cwd is canonical and under
   that workspace. Existing application data may not overlap the workspace
   or runtime grants. For host-read launches the shell prepends its own bundle
   to the forwarded PATH in native search order. Scoped device launches still
   use only the bundle initially. Source is a single operand, never an option.
   No plain or alternate executable launch is tried.

   Each successful Issue is allowed one dispatch, outside the single writer.
   Output is a bounded byte tail, with stdout/stderr in observed order; result
   text is lossy UTF-8. A yield deadline is not exit. A supervisor exit gets
   a bounded drain interval, with incompleteness recorded, and never asserts
   that all descendants exited. Cancellation requests stop, not success.
   The reserved basename/argv entry carries only an opaque command operand;
   it sets the initial PATH before the requested source runs. A
   spawned process with a lost receipt is not evidence of failure to start.

   Limits: 16 terminal calls per actor request, 16 owned handles globally,
   64 KiB per output tail and 16 KiB of output per model result. Ended handles
   may be evicted for capacity; old IDs are never rebound. Suspend, changes
   to the admitted conversation and cancellation of any job in the launch's
   ancestry fence the handle and request stop. Missing owner jobs fail closed.
   Ordinary pipe launches have closed stdin; PTY launches require native
   terminal transport under the same sandbox and never downgrade. Empty input
   polls without writing. Nonempty input is bounded (8 KiB) and submitted
   at most once, serialized per process, and a write is not a new spawn.
   A busy interaction is refused. A per-process writer accepts at most one
   outstanding submission, which can remain pending after the call yields;
   a failed write can be partial and must not be retried by the executor.
   Model observations consume their own cursor, with truncation, independently
   of the live owner's output snapshots. On exit only the observed exit status
   is returned, not a continuation ID, including when it is still draining.
   Report incomplete output at a deadline during drain. The wait deadline
   never stops a process. Retain capacity for native I/O not yet retired.
   The host may inspect a bounded output snapshot for a currently authorized
   conversation independently of model calls, including after a process exits.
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

/-- Host-read launches resolve and execute a host PATH entry through both
    native transports, including a nested shell and external pipeline. This
    crosses environment forwarding, Rubash lookup and native process launch;
    the PATH entry does not grant writes. -/
structure HostCommandAssumption where
  observed : Bool → Prop
  hostCommandRuns : ∀ tty, observed tty

theorem verified (port : Sandbox.NativePort) (sandbox : Sandbox.FeatureSpec port)
    (commands : CommandRuntime.FeatureSpec) : FeatureSpec port := by
  refine ⟨sandbox.noPlainLaunch port, sandbox.noFallback port, ?_, sandbox.isolate,
    fun s o => sandbox.stopNotExit .cancel o (by decide) s, ?_, fun _ => rfl, rfl,
    ?_, fun _ => rfl, fun _ => rfl, ?_, ?_, ?_, rfl, ?_, ?_,
    exitIsObservation, failedSubmissionIsError⟩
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
