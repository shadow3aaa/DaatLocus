import DL.Terminal
import DL.Thread

namespace DL.AgentTool

inductive Value where
  | null | bool (v : Bool) | integer (v : Int) | text (v : String)
  | array (items : List Value) | object (fields : List (String × Value))

/-- A closed schema profile. Discovery refuses unsupported schema keywords;
    it does not interpret them as `any`. The wire codec rejects duplicate keys. -/
inductive Schema where
  | null | bool | integer (lo hi : Int) | text (utf8Max : Nat)
  | array (maxItems : Nat) (items : Schema)
  | object (fields : List (String × Bool × Schema))

def unique [BEq α] : List α → Bool
  | [] => true
  | x :: xs => !xs.contains x && unique xs

/-- Project an input to the declared fields before canonical validation. Opaque
    payloads are not projected. Discovery, results, and non-model wire data
    retain their existing checks. The JSON codec rejects duplicate keys even
    inside dropped fields before this projection is applied. -/
def projectInput : Nat → Schema → Value → Value
  | fuel+1, .array _ item, .array xs => .array (xs.map (projectInput fuel item))
  | fuel+1, .object spec, .object fields => .object (fields.filterMap fun (key, value) =>
      (spec.find? fun field => field.1 == key).map fun field =>
        (key, projectInput fuel field.2.2 value))
  | _, _, value => value

theorem projectedFieldDeclared {fuel} {spec : List (String × Bool × Schema)}
    {fields : List (String × Value)} {key value}
    (h : (key, value) ∈ (fields.filterMap fun (k, v) =>
      (spec.find? fun field : String × Bool × Schema => field.1 == k).map fun field =>
        (k, projectInput fuel field.2.2 v))) :
    ∃ field ∈ spec, (field : String × Bool × Schema).1 = key := by
  obtain ⟨⟨k, v⟩, _, projected⟩ := List.mem_filterMap.mp h
  cases found : spec.find? (fun field => field.1 == k) with
  | none => simp [found] at projected
  | some field =>
    simp [found] at projected
    have same := List.find?_some (p := fun f : String × Bool × Schema => f.1 == k) found
    exact ⟨field, List.mem_of_find?_eq_some found, (beq_iff_eq.mp same).trans projected.1⟩

namespace NativeInput

/-- Presentation only: place the batch branch first in the Provider-facing
    `anyOf`. Some tool generators are order-sensitive; admission is unchanged. -/
def arrayBranch (max : Option Nat) (item : Value) : Value :=
  .object ([("type", .text "array"), ("minItems", .integer 1), ("items", item)] ++
    (max.map (fun n => [("maxItems", .integer (Int.ofNat n))])).getD [])

def arrayFirst (max : Option Nat) (item : Value) (single : List Value) : Value :=
  .object [("anyOf", .array (arrayBranch max item :: single))]

/-- The model renders one value or an ordered list of values. The canonical
    executor input does not retain that presentation choice. -/
def items : Value → List Value
  | .array xs => xs
  | v => [v]

theorem scalarText (text : String) : items (.text text) = items (.array [.text text]) := rfl

/-- Field synonyms do not introduce precedence or silently shadow goals. -/
def target (fields : List (String × Value)) : Option Value :=
  match fields.lookup "goal", fields.lookup "goals" with
  | some v, none | none, some v => some v
  | _, _ => none

theorem conflict {fields a b} (ha : fields.lookup "goal" = some a)
    (hb : fields.lookup "goals" = some b) : target fields = none := by simp [target, ha, hb]

def object : Value → Option (List (String × Value))
  | .object fields =>
    if unique (fields.map Prod.fst) then some fields else none
  | _ => none

/-- Keep fields known to the tool when selecting a variant, even if they are
    incompatible with that variant. Unknown fields do not affect admission. -/
def selectFields (known : List String) (fields : List (String × Value)) :=
  fields.filter fun field => known.contains field.1

theorem unknownFieldIgnored {known : List String} {key : String} (value : Value) (fields)
    (unknown : known.contains key = false) :
    selectFields known ((key, value) :: fields) = selectFields known fields := by
  simp only [selectFields, List.filter_cons, unknown, Bool.false_eq_true, ite_false]

def field (name : String) (args : Value) : Option Value := do
  (← object args).lookup name

end NativeInput

def validates : Nat → Schema → Value → Bool
  | 0, _, _ => false
  | _+1, .null, .null => true
  | _+1, .bool, .bool _ => true
  | _+1, .integer lo hi, .integer n => lo ≤ n && n ≤ hi
  | _+1, .text cap, .text s => s.utf8ByteSize ≤ cap
  | fuel+1, .array cap item, .array xs => xs.length ≤ cap && xs.all (validates fuel item)
  | fuel+1, .object spec, .object fields =>
    unique (spec.map Prod.fst) && unique (fields.map Prod.fst) &&
    spec.all (fun (name, required, shape) =>
      match fields.lookup name with | none => !required | some v => validates fuel shape v) &&
    fields.all (fun (name, _) => spec.any (fun f => f.1 == name))
  | _, _, _ => false

theorem nestedInputProjection (given metadata : Value) :
    projectInput 32 (.object [("items", true, .array 8 (.object [("id", true, .integer 1 8)]))])
      (.object [("items", .array [.object [("id", given), ("label", metadata)]]), ("extra", metadata)]) =
    .object [("items", .array [.object [("id", given)]])] := rfl

theorem extraDoesNotSupplyRequired (extra : Value) :
    validates 32 (.object [("id", true, .integer 1 8)])
      (projectInput 32 (.object [("id", true, .integer 1 8)]) (.object [("extra", extra)])) = false := rfl

theorem extraDoesNotCoerceKnown (text : String) (extra : Value) :
    validates 32 (.object [("id", true, .integer 1 8)])
      (projectInput 32 (.object [("id", true, .integer 1 8)])
        (.object [("id", .text text), ("extra", extra)])) = false := rfl

inductive Origin where
  | core | terminal | github (connection : Nat) | mcp (server : Nat)
  deriving DecidableEq

structure ToolId where
  origin : Origin
  name : String
  revision : Nat -- allocated by the trusted registry, not a provider string
  deriving DecidableEq

inductive Role where | router | worker
  deriving DecidableEq
inductive Effect where | coordination | observation | preparation | publication
  deriving DecidableEq
inductive Location where | controller | device (id : Nat)
  deriving DecidableEq
inductive DurationKind where | immediate | background (stoppable : Bool)
  deriving DecidableEq
inductive Operation where | read | write | publish
  deriving DecidableEq

structure Definition where
  id : ToolId
  description : String
  role : Role
  input : Schema
  output : Schema
  effect : Effect
  location : Location
  duration : DurationKind

structure Scope where
  resource : String -- adapter namespace plus canonical resource identity
  components : List String
  descendants : Bool
  operation : Operation
  deriving DecidableEq

def covers (allowed needed : Scope) : Bool :=
  allowed.resource == needed.resource && allowed.operation == needed.operation &&
  if allowed.descendants then needed.components.take allowed.components.length == allowed.components
  else !needed.descendants && needed.components == allowed.components

structure Owner where
  session : Actor
  worker : Actor
  deriving DecidableEq

structure Grant where
  owner : Owner
  tool : ToolId
  scope : Scope
  deriving DecidableEq

def permits (grants : List Grant) (owner : Owner) (tool : ToolId) (needed : Scope) : Bool :=
  grants.any (fun g => g.owner == owner && g.tool == tool && covers g.scope needed)

def deleteWorker (owner : Owner) (grants : List Grant) : List Grant :=
  grants.filter (fun g => g.owner != owner)

structure Application where
  id : Nat
  requested : Grant
  reason : String
  deriving DecidableEq

inductive Verdict where | approve | deny | invalid | timeout
  deriving DecidableEq

/-- Only the matching, pending application is considered. The reviewer sends a
    verdict and ID, never supplies an alternative grant or launches a tool. -/
def approve (hostAllows : Grant → Bool) (live : Owner → Bool) (asked : Application)
    (replyId : Nat) (v : Verdict) (grants : List Grant) : List Grant :=
  if replyId == asked.id && v == .approve && !asked.reason.isEmpty &&
    live asked.requested.owner && hostAllows asked.requested then asked.requested :: grants
  else grants

structure Reviews where
  next : Nat := 0
  pending : List Application := []
  decisions : List (Nat × Verdict) := []
  grants : List Grant := []

def submitReview (hostAllows : Grant → Bool) (live : Owner → Bool)
    (s : Reviews) (g : Grant) (reason : String) : Option (Nat × Reviews) :=
  if hostAllows g && live g.owner && !reason.isEmpty then
    some (s.next, { s with next := s.next + 1, pending := ⟨s.next, g, reason⟩ :: s.pending })
  else none

def settleReview (hostAllows : Grant → Bool) (live : Owner → Bool)
    (s : Reviews) (id : Nat) (v : Verdict) : Reviews :=
  match s.pending.find? (fun a => a.id == id) with
  | none => s
  | some a =>
    let grants := approve hostAllows live a id v s.grants
    let recorded := if v == .approve && !(live a.requested.owner && hostAllows a.requested) then .deny else v
    { s with
      pending := s.pending.filter (fun p => p.id != id)
      decisions := (id, recorded) :: s.decisions
      grants := grants }

def removeWorker (s : Reviews) (owner : Owner) : Reviews :=
  { s with
    grants := deleteWorker owner s.grants
    pending := s.pending.filter (fun a => a.requested.owner != owner) }

def visible (role : Role) (d : Definition) : Bool :=
  d.role == role && match role with
  | .router => d.id.origin == .core && (d.effect == .coordination || d.effect == .observation)
  | .worker => d.id.origin != .core || d.effect == .coordination || d.effect == .observation

namespace Bash

/-- Bound each scheduler visit, not frame size or the number of steps in a
    launch. A command applet reads its correlated receipt until the launch
    closes, with no fixed duration. A running shell can yield independently. -/
def framesPerPump : Nat := 32

def waitForReceipt (portPresent receiptAvailable : Bool) := portPresent && !receiptAvailable

def keepPort (running pending fullVisit : Bool) : Bool := running || pending || fullVisit

/-- An exited launch with unread data or unsettled connector calls gets
    another visit before releasing its captured Worker turn. A running
    background command does not, by itself, block the next inference. -/
def awaitPortBeforeInference (running pending fullVisit : Bool) : Bool :=
  !running && (pending || fullVisit)

/-- Native call IDs use at most 128 allowed ASCII bytes. Preserve the whole
    parent ID with a length prefix in a distinct stage namespace; the host's
    internal connector ID need not fit the Provider's wire format. -/
def stageId (parent : String) (stage : Nat) : String :=
  "bash-" ++ toString parent.utf8ByteSize ++ "-" ++ parent ++ "-" ++ toString stage

theorem fullVisitKeepsPort (running pending : Bool) : keepPort running pending true = true := by
  simp [keepPort]

theorem exitedFullVisitBlocksInference (pending : Bool) :
    awaitPortBeforeInference false pending true = true := by
  simp [awaitPortBeforeInference]

inductive Surface where | direct | command
  deriving DecidableEq

def surface : Origin → Surface
  | .github _ | .mcp _ => .command
  | _ => .direct

def providerVisible (origin : Origin) : Bool := surface origin == .direct

def providerOffers (role : Role) (d : Definition) : Bool :=
  providerVisible d.id.origin && visible role d

structure Launch where
  request : Request
  actor : Actor
  generation : Nat
  serial : Nat
  deriving DecidableEq

/-- The launch port is internal. Its identity is bound by the host at launch,
    not reconstructed from command arguments, stdout, or environment claims. -/
structure Platform (Port : Type) (launchOf : Port → Launch) (canWrite : Launch → Port → Prop)
    (stageIO : Prop) : Prop where
  isolated : ∀ caller port, canWrite caller port → launchOf port = caller
  stageStreams : stageIO

def admits (issued current : Launch) (live exactCatalog validArgs : Bool) : Bool :=
  issued == current && live && exactCatalog && validArgs

theorem commandNotTopLevel (origin : Origin) (h : surface origin = .command) :
    providerVisible origin = false := by simp [providerVisible, h]

theorem commandNotOffered (role : Role) (d : Definition)
    (h : surface d.id.origin = .command) : providerOffers role d = false := by
  simp [providerOffers, commandNotTopLevel _ h]

theorem exactLaunch (issued current : Launch) (live catalog valid : Bool)
    (h : admits issued current live catalog valid = true) : issued = current := by
  simp [admits] at h
  exact h.1.1.1

structure Contract : Prop where
  hidden : ∀ origin, surface origin = .command → providerVisible origin = false
  notOffered : ∀ role d, surface d.id.origin = .command → providerOffers role d = false
  bound : ∀ issued current live catalog valid,
    admits issued current live catalog valid = true → issued = current

theorem verified : Contract := ⟨commandNotTopLevel, commandNotOffered, exactLaunch⟩

end Bash

/-- Preparation is allowed only for tools classified by trusted policy. A
    general shell with writable scope is not automatically preparation-only. -/
def modeAllows (speculative : Bool) (effect : Effect) : Bool :=
  !speculative || effect == .observation || effect == .preparation

structure Call where
  id : Nat
  request : Request
  actor : Actor
  tool : ToolId
  arguments : Value
  speculative : Bool

structure Directory where
  assigned : Request → Option Actor
  live : Request → Bool
  workerCore : Actor → Option Actor
  turnCurrent : Request → Actor → Bool
  activeTool : ToolId → Bool
  available : Location → Bool
  -- Trusted effect extraction; `none` means permission cannot be determined.
  required : ToolId → Value → Option (List Scope)

def identified (dir : Directory) (role : Role) (c : Call) : Bool :=
  dir.assigned c.request == some c.actor && dir.live c.request &&
  match role with
  | .router => c.actor == c.request.core
  | .worker => dir.workerCore c.actor == some c.request.core

def allowed (dir : Directory) (grants : List Grant) (role : Role) (d : Definition) (c : Call) : Bool :=
  identified dir role c && dir.activeTool d.id && c.tool == d.id && visible role d &&
  modeAllows c.speculative d.effect && validates 32 d.input c.arguments &&
  match dir.required d.id c.arguments with
  | none => false
  | some scopes => scopes.all (permits grants ⟨c.request.core, c.actor⟩ d.id)

inductive Phase where | proposed | registered | issued | stopping | unknown | settled
  deriving DecidableEq
inductive ReceiptKind where | completed | failed | stopped
  deriving DecidableEq

structure Receipt where
  invocation : Nat
  issuerFence : Nat
  tool : ToolId
  kind : ReceiptKind
  payload : Value

structure Entry where
  call : Call
  definition : Definition
  role : Role
  phase : Phase := .proposed
  issuedAt : Option Nat := none
  receipt : Option Receipt := none

def propose (dir : Directory) (role : Role) (d : Definition) (c : Call) : Option Entry :=
  if identified dir role c && dir.turnCurrent c.request c.actor && c.tool == d.id then
    some ⟨c, d, role, .proposed, none, none⟩ else none

def register (dir : Directory) (grants : List Grant) (e : Entry) : Option Entry :=
  if e.phase == .proposed && allowed dir grants e.role e.definition e.call then
    some { e with phase := .registered } else none

def issue (dir : Directory) (grants : List Grant) (fence : Nat) (e : Entry) : Option Entry :=
  if e.phase == .registered && e.issuedAt.isNone && dir.available e.definition.location &&
    allowed dir grants e.role e.definition e.call then
    some { e with phase := .issued, issuedAt := some fence } else none

def requestStop (e : Entry) : Entry :=
  if e.phase == .issued && (e.definition.duration matches .background true) then
    { e with phase := .stopping } else e

def loseContinuation (e : Entry) : Entry :=
  if e.phase == .settled then e else { e with phase := .unknown }

structure ReceiptPort where
  authentic : Receipt → Bool

def receive (port : ReceiptPort) (e : Entry) (r : Receipt) : Option Entry :=
  if e.phase != .settled && e.issuedAt == some r.issuerFence && e.call.id == r.invocation &&
    e.definition.id == r.tool && port.authentic r &&
    (r.kind != .completed || validates 32 e.definition.output r.payload) then
    some { e with phase := .settled, receipt := some r } else none

/-- Commit register/issue before invoking a handler; only the successful issue
    transition emits a send permit. Invocation IDs are unique in the ledger.
    A Provider adapter maps wire aliases to the exact offered definition and
    normalizes responses before `propose`; no instruction text creates a permit. -/
structure ProviderPort where
  encode : List Definition → Value
  decode : Value → Option (Nat × Value)
  advertised : Value → Nat → ToolId → Prop
  nativeCall : Value → Nat → Value → Prop

structure ProviderAssumptions (p : ProviderPort) : Prop where
  offerExact : ∀ offered alias tool, p.advertised (p.encode offered) alias tool ↔
    ∃ d, offered[alias]? = some d ∧ d.id = tool
  callNotAssistantText : ∀ wire alias args, p.decode wire = some (alias, args) → p.nativeCall wire alias args

def resolveCall (p : ProviderPort) (offered : List Definition) (wire : Value) : Option (Definition × Value) := do
  let (alias, args) ← p.decode wire
  let d ← offered[alias]?
  pure (d, args)

def maxWord : Int := 18446744073709551615

/-- The existing terminal port takes these two closed input objects. The same
    shapes produce the provider schema and gate canonical execution. The
    native sandbox still performs its own path and command checks. -/
def terminalInput (tool : Terminal.Tool) : Schema :=
  match tool with
  | .exec => .object [("cmd", true, .text 8192), ("workdir", false, .text 16384),
      ("tty", false, .bool), ("yield_time_ms", false, .integer 0 maxWord)]
  | .writeStdin => .object [("session_id", false, .text 41), ("chars", false, .text 8192),
      ("yield_time_ms", false, .integer 0 maxWord), ("output_id", false, .text 36),
      ("output_cursor", false, .integer 0 maxWord)]

def terminalOffer (tool : Terminal.Tool) : ToolId := ⟨.terminal, Terminal.name tool, 1⟩

/-- Bash accepts either spelling, but only identical strings can coexist. -/
def bashCommand (cmd command : Option Value) : Option Value :=
  match cmd, command with
  | some v, none | none, some v => some v
  | some (.text a), some (.text b) => if a == b then some (.text a) else none
  | _, _ => none

theorem bashCommandSame (cmd : String) :
    bashCommand (some (.text cmd)) (some (.text cmd)) = some (.text cmd) := by
  simp [bashCommand]

theorem bashCommandConflict {a b : String} (ne : a ≠ b) :
    bashCommand (some (.text a)) (some (.text b)) = none := by
  simp [bashCommand, ne]

def normalizeTerminalArgs (tool : Terminal.Tool) (args : Value) : Option Value :=
  match tool, args with
  | .writeStdin, .object fields =>
    let has := fun name => (fields.lookup name).isSome
    if (has "output_id" && has "output_cursor" && !(has "session_id" || has "chars" || has "yield_time_ms")) ||
       (has "session_id" && has "chars" && !(has "output_id" || has "output_cursor")) then
       if unique (fields.map Prod.fst) then some (projectInput 32 (terminalInput tool) args) else none
     else none
  | .writeStdin, _ => none
  | .exec, .object fields => do
    if !unique (fields.map Prod.fst) then none else
      let cmd ← bashCommand (fields.lookup "cmd") (fields.lookup "command")
      pure (projectInput 32 (terminalInput tool)
         (.object (("cmd", cmd) :: fields.filter (fun f => f.1 != "cmd" && f.1 != "command"))))
  | .exec, _ => none

def terminalArgs (offered : List Terminal.Tool) (alias : Nat) (args : Value) : Option (Terminal.Tool × Value) := do
  let tool ← offered[alias]?
  let canonical ← normalizeTerminalArgs tool args
  if validates 32 (terminalInput tool) canonical then some (tool, canonical) else none

/-- Calls generated through the native offer retain the revision when written
    to the existing terminal ledger. Old rows without a revision belong to
    revision 1 and are read only for receipt reconciliation. -/
def terminalDispatchable (tool : Terminal.Tool) (revision : Nat) (args : Value) : Bool :=
  revision == (terminalOffer tool).revision && validates 32 (terminalInput tool) args

theorem unknownWorkdirUsesDefault (cmd : String) (extra : Value) :
    normalizeTerminalArgs .exec (.object [("cmd", .text cmd), ("work_dir", extra)]) =
    some (.object [("cmd", .text cmd)]) := rfl

structure Contract : Prop where
  routerTools : ∀ d, visible .router d = true → d.id.origin = .core ∧
    (d.effect = .coordination ∨ d.effect = .observation)
  schemaChecked : ∀ dir gs role d c, allowed dir gs role d c = true → validates 32 d.input c.arguments = true
  speculativeNoPublish : ∀ dir gs role d c, c.speculative = true → d.effect = .publication →
    allowed dir gs role d c = false
  ownerAndRevision : ∀ gs owner tool scope, permits gs owner tool scope = true →
    ∃ g ∈ gs, g.owner = owner ∧ g.tool = tool ∧ covers g.scope scope = true
  deletedGrantGone : ∀ gs owner g, g ∈ deleteWorker owner gs → g.owner ≠ owner
  unaffectedGrantKept : ∀ gs owner g, g ∈ gs → g.owner ≠ owner → g ∈ deleteWorker owner gs
  approvalExact : ∀ host live asked id verdict gs, approve host live asked id verdict gs ≠ gs →
    id = asked.id ∧ verdict = .approve ∧ live asked.requested.owner = true ∧
    host asked.requested = true ∧ approve host live asked id verdict gs = asked.requested :: gs
  dispatchBound : ∀ dir gs epoch e out, issue dir gs epoch e = some out →
    allowed dir gs e.role e.definition e.call = true ∧ out.call.id = e.call.id ∧
    out.definition.id = e.definition.id ∧ out.issuedAt = some epoch ∧ out.phase = .issued
  noRepeatIssue : ∀ dir gs epoch e, e.issuedAt.isSome = true → issue dir gs epoch e = none
  noRecoveryIssue : ∀ dir gs epoch e, issue dir gs epoch (loseContinuation e) = none
  stopNotReceipt : ∀ e, (requestStop e).receipt = e.receipt ∧ (requestStop e).issuedAt = e.issuedAt
  receiptBound : ∀ port e r out, receive port e r = some out →
    e.issuedAt = some r.issuerFence ∧ e.call.id = r.invocation ∧ e.definition.id = r.tool ∧
    port.authentic r = true ∧ out.phase = .settled
  providerBound : ∀ p, ProviderAssumptions p → ∀ defs wire d args,
    resolveCall p defs wire = some (d, args) →
    ∃ alias, p.nativeCall wire alias args ∧ p.advertised (p.encode defs) alias d.id
  terminalArgsBound : ∀ offered alias args tool canonical, terminalArgs offered alias args = some (tool, canonical) →
    offered[alias]? = some tool ∧ normalizeTerminalArgs tool args = some canonical ∧
    validates 32 (terminalInput tool) canonical = true
  terminalRevisionBound : ∀ tool revision args, terminalDispatchable tool revision args = true →
    revision = (terminalOffer tool).revision

end DL.AgentTool
