namespace DL.Sandbox

-- Absolute, canonical, host-local names. The first component is the volume
-- identity; equality of components uses the host's filesystem semantics.
abbrev Path := List String

inductive Kind where | file | directory
  deriving DecidableEq
inductive Access where | read | write
  deriving DecidableEq
inductive Host where | linux | windows | macos | unsupported
  deriving DecidableEq
inductive Engine where | namespace | securityEnvironment | seatbelt
  deriving DecidableEq

structure Object where
  path : Path
  kind : Kind
  deriving DecidableEq

structure Grant where
  object : Object
  mode : Access
  deriving DecidableEq

/-- Filesystem scopes only: confinement restricts direct host filesystem
    effects, never network reachability. -/
structure Policy where
  grants : List Grant
  exclusions : List Object
  readOnly : Bool
  hostReads : Bool := false

structure Invocation where
  image : Object
  directory : Object
  args : List String

def isPrefix (parent child : Path) : Bool := child.take parent.length == parent

def covers (root : Object) (path : Path) : Bool :=
  match root.kind with
  | .file => root.path == path
  | .directory => isPrefix root.path path

def overlap (a b : Object) : Bool := covers a b.path || covers b a.path

/-- The Session terminal admits reads and execution of ordinary host files
    under OS permissions. Host reads do not add writable paths. -/
def permits (hostReads : Bool) (grants : List Grant) (mode : Access) (path : Path) : Bool :=
  (hostReads && mode == .read) ||
    grants.any fun g => covers g.object path && (g.mode == .write || mode == .read)

theorem hostReadsUnrestricted (grants path) : permits true grants .read path = true := by
  simp [permits]

theorem hostReadsKeepWrites (grants path) :
    permits true grants .write path = permits false grants .write path := by
  simp [permits]

/-- Namespace loader aliases introduce no bind sources and are only made for
    targets under an existing read-only directory grant. -/
def runtimeAlias (grants : List Grant) (target : Path) : Bool :=
  grants.any fun g => (g.mode == .read && g.object.kind == .directory) && covers g.object target

theorem runtimeAliasReadGranted {grants target} (h : runtimeAlias grants target = true) :
    permits false grants .read target = true := by
  obtain ⟨g, member, covered⟩ := List.any_eq_true.mp h
  exact List.any_eq_true.mpr ⟨g, member, by simpa using (Bool.and_eq_true_iff.mp covered).2⟩

def effective (p : Policy) : List Grant :=
  p.grants.map fun g => if p.readOnly then { g with mode := .read } else g

def disjoint : List Grant → Bool
  | [] => true
  | first :: rest => !rest.any (overlap first.object ·.object) && disjoint rest

def excludes (p : Policy) : Bool :=
  !(effective p).any fun g => p.exclusions.any (overlap g.object)

def engineFor : Host → Option Engine
  | .linux => some .namespace
  | .windows => some .securityEnvironment
  | .macos => some .seatbelt
  | .unsupported => none

def validInvocation (hostReads : Bool) (grants : List Grant) (cmd : Invocation) : Bool :=
  cmd.image.kind == .file && cmd.directory.kind == .directory &&
  permits hostReads grants .read cmd.image.path && permits hostReads grants .read cmd.directory.path &&
  !(cmd.args.any (fun arg => arg.toList.contains '\x00'))

inductive Refusal where | unsupported | invalidInvocation | intersectingScopes | intersectsExclusion
  deriving DecidableEq

structure Plan where
  engine : Engine
  grants : List Grant
  exclusions : List Object
  invocation : Invocation
  hostReads : Bool

inductive Rule where
  | grant (scope : Grant)
  | deny (object : Object)
  deriving DecidableEq

/-- The mount namespace starts empty, so disjoint exclusions do not need a
    mount. Host profile engines receive explicit negative rules as well. -/
def rules (plan : Plan) : List Rule :=
  plan.grants.map Rule.grant ++
    (if plan.engine == .namespace then [] else plan.exclusions.map Rule.deny)

theorem ruleGrantExact (plan : Plan) (g : Grant) :
    Rule.grant g ∈ rules plan ↔ g ∈ plan.grants := by
  cases h : plan.engine <;> simp [rules, h]

theorem ruleDenyExact (plan : Plan) (obj : Object) :
    Rule.deny obj ∈ rules plan ↔ plan.engine ≠ .namespace ∧ obj ∈ plan.exclusions := by
  cases h : plan.engine <;> simp [rules, h]

/-- Only host-read launches receive the caller's command lookup and ordinary
    system/profile locations. This is data for the child, not a path grant. -/
def commandEnv (host : Host) (hostReads : Bool) : List String :=
  if !hostReads then [] else
  match host with
  | .windows => ["PATH", "PATHEXT", "HOME", "SystemRoot", "WINDIR", "COMSPEC", "USERPROFILE",
      "HOMEDRIVE", "HOMEPATH", "APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "TEMP", "TMP"]
  | _ => ["PATH", "HOME"]

theorem scopedCommandEnv (host : Host) : commandEnv host false = [] := by rfl

theorem hostPathIncluded (host : Host) : "PATH" ∈ commandEnv host true := by cases host <;> decide

/- Outside this pure compiler, host materialization resolves existing local
    non-volume-root files/directories; unrepresentable inputs are rejected.
    Launch uses that canonical image and directory without a shell, no second
     launch on error. Default transport closes stdin and separates stdout/stderr.
     An explicit terminal transport can expose a writer and a merged PTY reader;
     a trusted terminal broker may use three pipes. This does not change grants.
     On Windows
     the native SDK may construct the OS account's default environment for a
     scoped launch. In host-read mode only commandEnv is forwarded from the
     caller. Arbitrary overrides are excluded.
    The contract does not prescribe a desktop or UI policy. Windows may use
    Win32k, with the SDK's isolated desktop and other UI defaults.
     Host-read mode gives a read-only host filesystem view before writable
     overlays. Only ordinary local files are in scope: kernel/device views
     must remain isolated; IPC is not authorized by a path grant. Scoped Linux
     launches may still synthesize loader aliases subject to `runtimeAlias`.
     Unix PTYs allocate both
     endpoints close-on-exec; only the intended slave standard streams
     cross the exec boundary. -/

/-- No blanket environment inheritance or full-disk write grant. Host-read mode does
     not support read exclusions; refuse rather than silently ignoring them.
     The adapter rejects unrepresentable host objects or invocations. -/
def compile (host : Host) (p : Policy) (cmd : Invocation) : Except Refusal Plan :=
  match engineFor host with
  | none => .error .unsupported
  | some engine =>
    let grants := effective p
    if !disjoint grants then .error .intersectingScopes
    else if !excludes p || (p.hostReads && !p.exclusions.isEmpty) then .error .intersectsExclusion
    else if !validInvocation p.hostReads grants cmd then .error .invalidInvocation
    else .ok ⟨engine, grants, p.exclusions, cmd, p.hostReads⟩

inductive Exit where | code (value : Int) | signal (value : Int)
  deriving DecidableEq
inductive State where | owned | stopping | terminal (status : Exit)
  deriving DecidableEq
inductive Action where | poll | cancel | release
  deriving DecidableEq
inductive Effect where | none | observe | stop
  deriving DecidableEq
inductive Observation where | pending | exited (status : Exit) | acknowledged | fault

def effect : State → Action → Effect
  | .terminal _, _ => .none
  | _, .poll => .observe
  | .owned, .cancel => .stop
  | .stopping, .cancel => .none
  | _, .release => .stop

def advance (s : State) (a : Action) (o : Observation) : State :=
  match effect s a, o with
  | .observe, .exited code => .terminal code
  | .stop, .acknowledged => .stopping
  | _, _ => s

/-- The native handle observes the supervisor, not a proof of successful exec.
    `release` consumes ownership and requests best-effort cleanup. A stop
    acknowledgement does not imply a process tree has stopped. -/
structure NativePort where
  admitted : Plan → Nat → Prop
  workload : Nat → Nat → Prop
  childOf : Nat → Nat → Prop
  confined : Plan → Nat → Prop
  effectOnHost : Nat → Access → Path → Prop
  nativeReadBaseline : Engine → Path → Prop
  /-- Access that the ordinary host filesystem and OS would allow. -/
  hostAllows : Access → Path → Prop
  canAccess : Nat → Access → Path → Prop
  /-- Network destinations the ordinary host can reach. -/
  hostReachable : String → Prop
  /-- Network destinations reachable by a confined process. -/
  canReach : Nat → String → Prop

/-- Direct filesystem effects concern ordinary local files and directories,
    not sandbox-private objects, IPC, network, or pre-opened handles. The caller
    keeps input bindings stable during materialization and supplies audited
    scopes: no alternate mount, hard-link or other alias may expose a protected
    object under a granted spelling. A read baseline must be fixed by the
    selected engine and may not cover an explicit exclusion. Confinement
    preserves host network reachability. -/
structure PlatformAssumptions (port : NativePort) : Prop where
  attachBeforeExec : ∀ plan handle proc, port.admitted plan handle → port.workload handle proc →
    port.confined plan proc
  inheritConfinement : ∀ plan parent proc, port.confined plan parent → port.childOf proc parent →
    port.confined plan proc
  enforceScopes : ∀ plan proc a path, port.confined plan proc → port.effectOnHost proc a path →
    permits plan.hostReads plan.grants a path = true ∨ (a = .read ∧ port.nativeReadBaseline plan.engine path)
  enforceExclusions : ∀ plan proc a path, port.confined plan proc →
    plan.exclusions.any (covers · path) = true → ¬ port.effectOnHost proc a path
  hostReadsAvailable : ∀ plan proc path, port.confined plan proc → plan.hostReads = true →
    port.hostAllows .read path → port.canAccess proc .read path
  networkUnrestricted : ∀ plan proc target, port.confined plan proc →
    port.hostReachable target → port.canReach proc target

def Open (port : NativePort) (host : Host) (p : Policy) (cmd : Invocation) (handle : Nat) :=
  ∃ plan, compile host p cmd = .ok plan ∧ port.admitted plan handle

inductive Stream where | stdout | stderr
  deriving DecidableEq

/-- The two output slots are independent and transfer ownership once. If the
    native port has no pipe, no reader is synthesized. -/
def takePipe (slots : Stream → Option Nat) (selected : Stream) : Option Nat × (Stream → Option Nat) :=
  (slots selected, fun stream => if stream = selected then none else slots stream)

inductive Work (port : NativePort) (handle : Nat) : Nat → Prop where
  | direct : port.workload handle proc → Work port handle proc
  | child : Work port handle parent → port.childOf proc parent → Work port handle proc

structure PolicyFeatures : Prop where
  noPlainLaunch : ∀ port host p cmd handle, Open port host p cmd handle → ∃ e, engineFor host = some e
  rejectBeforeLaunch : ∀ port host p cmd handle r, compile host p cmd = .error r → ¬ Open port host p cmd handle
  noFallback : ∀ port host p cmd plan handle, compile host p cmd = .ok plan →
    ¬ port.admitted plan handle → ¬ Open port host p cmd handle
  grantsDoNotGrow : ∀ host p cmd plan, compile host p cmd = .ok plan → plan.grants = effective p
  exclusionsPreserved : ∀ host p cmd plan, compile host p cmd = .ok plan → plan.exclusions = p.exclusions
  readOnlyPlan : ∀ p path, p.readOnly = true → permits p.hostReads (effective p) .write path = false
  preflight : ∀ host p cmd plan, compile host p cmd = .ok plan →
    disjoint plan.grants = true ∧ excludes p = true ∧ validInvocation plan.hostReads plan.grants cmd = true

structure LifecycleFeatures : Prop where
  terminalStable : ∀ code a o, advance (.terminal code) a o = .terminal code
  stopNotExit : ∀ a o, a ≠ .poll → ∀ s, advance s a o = s ∨ advance s a o = .stopping
  cleanup : ∀ s, (∀ code, s ≠ .terminal code) → effect s .release = .stop
  failedObservationKeepsState : ∀ s a, advance s a .fault = s
  noSecondTake : ∀ slots stream, (takePipe (takePipe slots stream).2 stream).1 = none
  otherPipeUnchanged : ∀ slots selected other, other ≠ selected → (takePipe slots selected).2 other = slots other

structure IsolationFeatures (port : NativePort) : Prop where
  readOnly : ∀ host p cmd handle proc path, p.readOnly = true → Open port host p cmd handle →
    Work port handle proc → ¬ port.effectOnHost proc .write path
  excluded : ∀ host p cmd handle proc a path, p.exclusions.any (covers · path) = true →
    Open port host p cmd handle → Work port handle proc → ¬ port.effectOnHost proc a path
  confinement : ∀ host p cmd handle proc a path, Open port host p cmd handle → Work port handle proc →
    port.effectOnHost proc a path → permits p.hostReads (effective p) a path = true ∨
      (a = .read ∧ ∃ engine, engineFor host = some engine ∧ port.nativeReadBaseline engine path)
  availableReads : ∀ host p cmd handle proc path, p.hostReads = true →
    Open port host p cmd handle → Work port handle proc →
    port.hostAllows .read path → port.canAccess proc .read path
  networkAvailable : ∀ host p cmd handle proc target,
    Open port host p cmd handle → Work port handle proc →
    port.hostReachable target → port.canReach proc target

structure FeatureSpec (port : NativePort) : Prop extends PolicyFeatures, LifecycleFeatures where
  isolate : PlatformAssumptions port → IsolationFeatures port

private theorem compiled {host p cmd plan} (h : compile host p cmd = .ok plan) :
    engineFor host = some plan.engine ∧ plan.grants = effective p ∧ plan.exclusions = p.exclusions ∧
    plan.hostReads = p.hostReads ∧
    (disjoint plan.grants = true ∧ excludes p = true ∧ validInvocation plan.hostReads plan.grants cmd = true) := by
  cases selected : engineFor host with
  | none => simp [compile, selected] at h
  | some e =>
    by_cases scopes : disjoint (effective p) = true <;>
      by_cases absent : excludes p = true <;>
      by_cases nonempty : (p.hostReads && !p.exclusions.isEmpty) = true <;>
      by_cases cmdOK : validInvocation p.hostReads (effective p) cmd = true <;>
      simp_all [compile]
    subst plan
    simp [scopes, cmdOK]

/-- Invocation operands are checked against the policy, never used to derive it. -/
theorem samePolicy {host p first second a b}
    (ha : compile host p first = .ok a) (hb : compile host p second = .ok b) :
    a.grants = b.grants ∧ a.exclusions = b.exclusions ∧ a.hostReads = b.hostReads :=
  ⟨(compiled ha).2.1.trans (compiled hb).2.1.symm,
   (compiled ha).2.2.1.trans (compiled hb).2.2.1.symm,
   (compiled ha).2.2.2.1.trans (compiled hb).2.2.2.1.symm⟩

theorem policyFeatures : PolicyFeatures := by
  constructor
  · rintro port host p cmd handle ⟨plan, h, _⟩
    exact ⟨_, (compiled h).1⟩
  · rintro port host p cmd handle r bad ⟨plan, h, _⟩
    rw [bad] at h
    contradiction
  · rintro port host p cmd plan handle compiledPlan refused ⟨other, h, admitted⟩
    rw [compiledPlan] at h
    cases Except.ok.inj h
    exact refused admitted
  · intros; apply (compiled ‹_›).2.1
  · intros; apply (compiled ‹_›).2.2.1
  · intro p path ro
    simp [effective, ro, permits, List.any_map, Function.comp_def]
  · intros; apply (compiled ‹_›).2.2.2.2

theorem lifecycleFeatures : LifecycleFeatures := by
  constructor
  · intros; rfl
  · intro a o different s
    cases a <;> cases s <;> cases o <;> simp_all [advance, effect]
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

theorem isolationFeatures {port : NativePort} (platform : PlatformAssumptions port) : IsolationFeatures port := by
  have inside {plan handle proc} (h : port.admitted plan handle) (w : Work port handle proc) :
      port.confined plan proc := by
    induction w with
    | direct began => exact platform.attachBeforeExec _ _ _ h began
    | child _ child ih => exact platform.inheritConfinement _ _ _ ih child
  refine ⟨?_, ?_, ?_, ?_, ?_⟩
  · rintro host p cmd handle proc path readOnly ⟨plan, h, admitted⟩ work attempted
    have scope := platform.enforceScopes _ _ _ _ (inside admitted work) attempted
    rw [(compiled h).2.1, (compiled h).2.2.2.1, policyFeatures.readOnlyPlan p path readOnly] at scope
    simp at scope
  · rintro host p cmd handle proc a path excluded ⟨plan, h, admitted⟩ work
    apply platform.enforceExclusions _ _ _ _ (inside admitted work)
    simpa only [(compiled h).2.2.1] using excluded
  · rintro host p cmd handle proc a path ⟨plan, h, admitted⟩ work attempted
    rcases platform.enforceScopes _ _ _ _ (inside admitted work) attempted with ok | ⟨read, baseline⟩
    · exact Or.inl ((compiled h).2.2.2.1 ▸ (compiled h).2.1 ▸ ok)
    · exact Or.inr ⟨read, _, (compiled h).1, baseline⟩
  · rintro host p cmd handle proc path readable ⟨plan, h, admitted⟩ work allowed
    exact platform.hostReadsAvailable _ _ _ (inside admitted work) ((compiled h).2.2.2.1.trans readable) allowed
  · rintro host p cmd handle proc target ⟨plan, h, admitted⟩ work allowed
    exact platform.networkUnrestricted _ _ _ (inside admitted work) allowed

theorem verified (port : NativePort) : FeatureSpec port :=
  ⟨policyFeatures, lifecycleFeatures, isolationFeatures⟩

end DL.Sandbox
