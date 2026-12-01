import DL.AgentTool

namespace DL.AgentMcp
open AgentTool (Value Schema ToolId)

inductive Transport where
  | stdio (installedProgram : Nat)
  | streamableHttp (configuredEndpoint : Nat)
  deriving DecidableEq
inductive Phase where | offline | initializing | initialized | ready
  deriving DecidableEq
abbrev Version := String
def supported : Version := "2025-06-18"

structure ServerTool where
  name : String
  description : String
  input : Schema
  output : Schema

structure Pending where
  requestId : Nat
  invocation : Nat
  tool : ToolId
  cancelling : Bool := false

structure Connection where
  server : Nat
  transport : Transport
  epoch : Nat := 0
  phase : Phase := .offline
  sessionHeader : Option String := none
  nextRpc : Nat := 1
  catalogRevision : Nat := 0
  catalog : List ServerTool := []
  staged : List ServerTool := []
  cursor : Option String := none
  seenCursors : List String := []
  discovery : Option Nat := none
  pending : List Pending := []
  sent : List Nat := [] -- persisted across reconnect; attempts are not retried

inductive Send where
  | initialize (rpc : Nat) (version : Version)
  | initialized
  | listTools (rpc : Nat) (cursor : Option String)
  | callTool (rpc : Nat) (name : String) (arguments : Value)
  | cancel (rpc : Nat)

def connect (s : Connection) : Option (Connection × Send) :=
  if s.phase == .offline then some ({ s with epoch := s.epoch + 1, phase := .initializing, nextRpc := 2 },
    .initialize 1 supported) else none

def headerAllowed (t : Transport) (header : Option String) : Bool :=
  match t with | .stdio _ => header.isNone | .streamableHttp _ => true

def handshake (s : Connection) (epoch rpc : Nat) (version : Version) (tools : Bool)
    (header : Option String) : Option (Connection × Send) :=
  if s.phase == .initializing && epoch == s.epoch && rpc == 1 && version == supported &&
    tools && headerAllowed s.transport header then
    some ({ s with phase := .initialized, sessionHeader := header }, .initialized)
  else none

def beginList (s : Connection) : Option (Connection × Send) :=
  if (s.phase == .initialized || s.phase == .ready) && s.discovery.isNone then
    some ({ s with discovery := some s.nextRpc, nextRpc := s.nextRpc + 1 }, .listTools s.nextRpc s.cursor)
  else none

def ingestPage (s : Connection) (epoch rpc : Nat) (items : List ServerTool) (next : Option String) : Option Connection :=
  let all := s.staged ++ items
  if epoch == s.epoch && s.discovery == some rpc && all.length ≤ 512 &&
    all.all (fun t => !t.name.isEmpty) && AgentTool.unique (all.map ServerTool.name) then
    match next with
    | some token =>
      if token.isEmpty || s.seenCursors.contains token || s.seenCursors.length ≥ 64 then none
      else some { s with
        discovery := none, staged := all, cursor := some token, seenCursors := token :: s.seenCursors }
    | none => some { s with
      phase := .ready, catalog := all, catalogRevision := s.catalogRevision + 1
      discovery := none, staged := [], cursor := none, seenCursors := [] }
  else none

def invalidateCatalog (s : Connection) : Connection :=
  { s with catalog := [], staged := [], cursor := none, seenCursors := [], discovery := none }

def listChanged (s : Connection) (epoch : Nat) : Connection :=
  if epoch == s.epoch && (s.phase == .ready || s.phase == .initialized) then
    { (invalidateCatalog s) with phase := .initialized } else s

def toolId (s : Connection) (name : String) : ToolId := ⟨.mcp s.server, name, s.catalogRevision⟩

/-- A trusted persisted issue supplies the definition. An MCP listing never
    chooses effect class, placement or permission scope. -/
def invoke (s : Connection) (entry : AgentTool.Entry) : Option (Connection × Send) :=
  let id := entry.definition.id
  if s.phase == .ready && entry.phase == .issued && entry.issuedAt.isSome &&
    id == toolId s id.name && s.catalog.any (fun t => t.name == id.name) &&
    !(s.sent.contains entry.call.id) then
    let pending := ⟨s.nextRpc, entry.call.id, id, false⟩
    some ({ s with
      nextRpc := s.nextRpc + 1, pending := pending :: s.pending, sent := entry.call.id :: s.sent },
      .callTool s.nextRpc id.name entry.call.arguments)
  else none

def cancel (s : Connection) (invocation : Nat) : Option (Connection × Send) :=
  match s.pending.find? (fun p => p.invocation == invocation && !p.cancelling) with
  | none => none
  | some p => some ({ s with pending := s.pending.map (fun x =>
      if x.requestId == p.requestId then { x with cancelling := true } else x) }, .cancel p.requestId)

def correlate (s : Connection) (epoch rpc : Nat) : Option Pending :=
  if epoch == s.epoch then s.pending.find? (fun p => p.requestId == rpc) else none

def complete (s : Connection) (epoch rpc : Nat) (result : Except Value Value) :
    Option (Pending × Except Value Value × Connection) := do
  let p ← correlate s epoch rpc
  pure (p, result, { s with pending := s.pending.filter (fun x => x.requestId != rpc) })

/-- Disconnect (including HTTP session expiry) retires requests as unknown.
    Only discovery is reconstructed on reconnect; no tool call is replayed.
    `Mcp-Session-Id` is scoped to the current HTTP connection and used with
    `MCP-Protocol-Version` on subsequent requests. No non-tool capabilities
    (including sampling, roots or elicitation) are granted to a server. -/
def disconnect (s : Connection) : Connection × List Nat :=
  ({ (invalidateCatalog s) with phase := .offline, sessionHeader := none, pending := [] },
    s.pending.map Pending.invocation)

structure NativePort where
  delivered : Transport → Nat → Nat → Prop
  fromPeer : Transport → Nat → Nat → Prop
  schemaDecoded : Value → Schema → Prop
  supportedProfile : Value → Prop

structure PlatformAssumptions (p : NativePort) : Prop where
  stdioFramed : ∀ program epoch rpc, p.delivered (.stdio program) epoch rpc → p.fromPeer (.stdio program) epoch rpc
  httpBound : ∀ endpoint epoch rpc, p.delivered (.streamableHttp endpoint) epoch rpc → p.fromPeer (.streamableHttp endpoint) epoch rpc
  schemaProfileOnly : ∀ wire schema, p.schemaDecoded wire schema → p.supportedProfile wire

structure Contract : Prop where
  fixedVersion : ∀ s e q v tools header out action, handshake s e q v tools header = some (out, action) →
    e = s.epoch ∧ q = 1 ∧ v = supported ∧ tools = true ∧ out.phase = .initialized ∧ action = .initialized
  atomicCatalog : ∀ s e q items token out, ingestPage s e q items (some token) = some out →
    out.catalog = s.catalog ∧ out.catalogRevision = s.catalogRevision
  freshRevision : ∀ s e q items out, ingestPage s e q items none = some out →
    out.catalogRevision = s.catalogRevision + 1 ∧ out.phase = .ready
  changedNotCallable : ∀ s c, s.phase = .ready → invoke (listChanged s s.epoch) c = none
  changedRejectsOldPage : ∀ s rpc items cursor,
    s.phase = .initialized ∨ s.phase = .ready →
    ingestPage (listChanged s s.epoch) s.epoch rpc items cursor = none
  scopedInvocation : ∀ s c out send, invoke s c = some (out, send) →
    c.phase = .issued ∧ c.definition.id = toolId s c.definition.id.name
  noRepeat : ∀ s c, s.sent.contains c.call.id = true → invoke s c = none
  staleResponse : ∀ s epoch rpc, epoch ≠ s.epoch → correlate s epoch rpc = none
  consumedResponse : ∀ s e q result p payload out, complete s e q result = some (p, payload, out) →
    ∀ x ∈ out.pending, x.requestId ≠ q
  responseFromConfiguredPeer : ∀ port, PlatformAssumptions port → ∀ s epoch rpc result p payload out,
    port.delivered s.transport epoch rpc → complete s epoch rpc result = some (p, payload, out) →
    epoch = s.epoch ∧ port.fromPeer s.transport epoch rpc
  disconnectFences : ∀ s, (disconnect s).1.pending = [] ∧
    (disconnect s).2 = s.pending.map Pending.invocation ∧ (disconnect s).1.sent = s.sent
  reconnectFresh : ∀ s out send, connect (disconnect s).1 = some (out, send) →
    out.epoch = s.epoch + 1 ∧ out.pending = [] ∧ send = .initialize 1 supported

end DL.AgentMcp

namespace DL.AgentGithub

structure Pull where
  instanceId : Nat
  repositoryId : Nat -- stable repository ID, not a renameable slug
  number : Nat
  deriving DecidableEq

inductive Kind where | pull | comment | review | check
  deriving DecidableEq
inductive Source where | webhook | poll
  deriving DecidableEq

structure Event where
  connection : Nat
  pull : Pull
  kind : Kind
  objectId : Nat
  revision : String
  body : String
  deriving DecidableEq

abbrev EventKey := Nat × Pull × Kind × Nat × String

def key (e : Event) : EventKey := (e.connection, e.pull, e.kind, e.objectId, e.revision)

structure Connection where
  id : Nat
  instanceId : Nat
  allowedRepositories : List Nat

def targeted (c : Connection) (p : Pull) : Bool :=
  p.instanceId == c.instanceId && c.allowedRepositories.contains p.repositoryId && p.number > 0

structure Port where
  webhookVerified : Nat → Event → Bool
  apiAuthenticated : Nat → Event → Bool
  correspondsToPull : Event → Prop

structure PlatformAssumptions (p : Port) : Prop where
  webhookBodyBound : ∀ c e, p.webhookVerified c e = true → p.correspondsToPull e
  apiPageBound : ∀ c e, p.apiAuthenticated c e = true → p.correspondsToPull e

def admitting (port : Port) (c : Connection) (source : Source) (e : Event) : Bool :=
  e.connection == c.id && targeted c e.pull && !e.revision.isEmpty &&
  match source with
  | .webhook => port.webhookVerified c.id e
  | .poll => port.apiAuthenticated c.id e

structure Inbox where
  seen : List EventKey := []
  events : List Event := []
  cursor : Nat → Option String := fun _ => none

def ingest (port : Port) (c : Connection) (source : Source) (s : Inbox) (e : Event) : Inbox :=
  if admitting port c source e && !(s.seen.contains (key e)) then
    { s with seen := key e :: s.seen, events := s.events ++ [e] } else s

/-- Authenticated incremental page, with an opaque cursor for this connection.
    Checkpoint advancement and event deduplication commit in one transaction.
    An expired cursor requires connector reconciliation, not invented events. -/
def commitPage (p : Port) (c : Connection) (s : Inbox) (previous next : Option String)
    (items : List Event) : Option Inbox :=
  if s.cursor c.id == previous && items.length ≤ 100 && items.all (admitting p c .poll) then
    let out := items.foldl (ingest p c .poll) s
    some { out with cursor := Thread.put s.cursor c.id next }
  else none

def topic (p : Pull) : Thread.Topic :=
  ⟨"github/pull", toString p.instanceId ++ "/" ++ toString p.repositoryId ++ "/" ++ toString p.number⟩

inductive Operation where | readPull | readDiff | readReviews | readChecks | postComment
  deriving DecidableEq

def effect : Operation → AgentTool.Effect
  | .postComment => .publication
  | _ => .observation

def toolName : Operation → String
  | .readPull => "pull"
  | .readDiff => "diff"
  | .readReviews => "reviews"
  | .readChecks => "checks"
  | .postComment => "post_comment"

def toolId (c : Connection) (revision : Nat) (op : Operation) : AgentTool.ToolId :=
  ⟨.github c.id, toolName op, revision⟩

def required (pull : Pull) (op : Operation) : AgentTool.Scope :=
  ⟨"github/pull", [toString pull.instanceId, toString pull.repositoryId, toString pull.number], false,
    if op == .postComment then .publish else .read⟩

def authorized (c : Connection) (revision : Nat) (gs : List AgentTool.Grant) (owner : AgentTool.Owner)
    (pull : Pull) (op : Operation) : Bool :=
  targeted c pull && AgentTool.permits gs owner (toolId c revision op) (required pull op)

def postAllowed (c : Connection) (revision : Nat) (gs : List AgentTool.Grant) (owner : AgentTool.Owner)
    (pull : Pull) (speculative : Bool) (body : String) : Bool :=
  authorized c revision gs owner pull .postComment && !speculative && !body.isEmpty

structure Contract : Prop where
  webhookChecked : ∀ p c e, admitting p c .webhook e = true →
    p.webhookVerified c.id e = true ∧ targeted c e.pull = true
  apiChecked : ∀ p c e, admitting p c .poll e = true → p.apiAuthenticated c.id e = true
  admittedPullIsAuthentic : ∀ p, PlatformAssumptions p → ∀ c source e,
    admitting p c source e = true → p.correspondsToPull e
  duplicateStable : ∀ p c source s e, s.seen.contains (key e) = true → ingest p c source s e = s
  pageCheckpoint : ∀ p c s previous next items out, commitPage p c s previous next items = some out →
    s.cursor c.id = previous ∧ out.cursor c.id = next ∧ items.all (admitting p c .poll) = true ∧
    ∀ other, other ≠ c.id → out.cursor other = s.cursor other
  postNeedsGrant : ∀ c rev gs owner pull spec body, postAllowed c rev gs owner pull spec body = true →
    AgentTool.permits gs owner (toolId c rev .postComment) (required pull .postComment) = true ∧ spec = false

end DL.AgentGithub
