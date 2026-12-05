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

namespace StdioHost

open AgentTool (Owner)

/-- One tool invocation. A Worker call commits it as issued; there is no
    separate review. The configured MCP server is a user-trusted external
    boundary outside the terminal sandbox, so the connection itself is the
    authorization and the arguments are checked only against its schema. -/
structure Scope where
  owner : Owner
  server : Nat
  epoch : Nat
  revision : Nat
  name : String
  arguments : Value

inductive Status where | issued | unknown | settled
  deriving DecidableEq

structure Row where
  id : Nat
  scope : Scope
  status : Status

def current (s : Connection) (scope : Scope) : Bool :=
  s.phase == .ready && s.server == scope.server && s.epoch == scope.epoch && s.catalogRevision == scope.revision &&
    s.catalog.any (fun t => t.name == scope.name && AgentTool.validates 32 t.input scope.arguments)

def retire (row : Row) : Row :=
  if row.status == .issued then {row with status := .unknown} else row

def accepts (generation captured epoch replyEpoch rpc replyRpc : Nat) (row : Row) : Bool :=
  generation == captured && epoch == replyEpoch && row.scope.epoch == epoch && rpc == replyRpc &&
    row.status == .issued

def settle (generation captured epoch replyEpoch rpc replyRpc : Nat) (row : Row)
    (result : Except Value Value) : Option (Row × Except Value Value) :=
  if accepts generation captured epoch replyEpoch rpc replyRpc row then
    some ({row with status := .settled}, result)
  else none

/-- A host launch reserves a fresh durable epoch before creating the child.
    No process, outstanding RPC, or catalog is restored from this counter. -/
def maxEpoch : Nat := Thread.maxId
def nextEpoch (durable : Nat) : Option Nat := if durable < maxEpoch then some (durable + 1) else none

def rpcTimeoutMs : Nat := 30000
def maxFrameBytes : Nat := 262144
def maxCallBytes : Nat := 16384

/-- A deliberately closed first profile: both schemas must decode, argument
    and structured success values are checked locally. Unusable definitions
    do not become callable. The wire-side name set still includes them for
    duplicate detection across pages. RPC/tool errors are receipts, not
    authority to retry. Unsupported or malformed reply data supplies none. -/
def checkedSuccess (schema : Schema) (value : Value) : Option (Except Value Value) :=
  if AgentTool.validates 32 schema value then some (.ok value) else none

/-- Non-trivial port observation: independently launched SDK peers return a
    newline-framed response through the pipe pair of that exact child, even
    when a replacement child reuses request IDs. Stdout is protocol only. -/
structure PipePort where
  observed : Nat → Nat → String → Prop
  emitted : Nat → Nat → String → Prop

structure PipeAssumptions (p : PipePort) : Prop where
  childBound : ∀ epoch rpc frame, p.observed epoch rpc frame → p.emitted epoch rpc frame

/-- Interoperability with an installed, tools-capable peer: its handshake,
    final catalog page and structured call result are observed on the child
    transport, not manufactured by the DL writer. -/
structure SdkPort where
  handshake : Nat → Version → Bool → Prop
  paged : Nat → List String → Prop
  toolResult : Nat → Nat → String → Prop

structure SdkAssumptions (p : SdkPort) (epoch rpc : Nat) (names : List String) (structured : String) : Prop where
  negotiated : p.handshake epoch supported true
  catalog : p.paged epoch names
  returned : p.toolResult epoch rpc structured

structure Contract : Prop where
  retireUnknown : ∀ row, row.status = .issued → (retire row).status = .unknown
  fenced : ∀ generation captured epoch old rpc reply row,
    (generation ≠ captured ∨ epoch ≠ old ∨ rpc ≠ reply) →
    accepts generation captured epoch old rpc reply row = false
  retiredRejects : ∀ g c e old q reply row value, row.status = .issued →
    settle g c e old q reply (retire row) value = none
  freshEpoch : ∀ before after, nextEpoch before = some after → before < after ∧ after ≤ maxEpoch
  validSuccess : ∀ schema value result, checkedSuccess schema value = some result →
    AgentTool.validates 32 schema value = true ∧ result = .ok value

theorem verified : Contract := by
  constructor
  · intro row issued; simp [retire, issued]
  · intro g c e old rpc reply row bad
    rcases bad with bad | bad | bad <;> simp [accepts, bad]
  · intro g c e old q reply row value issued
    simp [settle, accepts, retire, issued]
  · intro before after h
    unfold nextEpoch at h
    split at h <;> try contradiction
    cases h
    omega
  · intro schema value result h
    unfold checkedSuccess at h
    split at h <;> try contradiction
    cases h
    exact ⟨by assumption, rfl⟩

end StdioHost

namespace StreamableHttp

structure Binding where
  endpoint : String
  epoch : Nat
  session : Option String
  deriving DecidableEq

inductive Purpose where
  | initialize | request (rpc : Nat) | notification | response
  deriving DecidableEq

def Purpose.expected : Purpose → Option Nat
  | .initialize => some 1
  | .request q => some q
  | _ => none

def protocolHeader : Purpose → Option Version
  | .initialize => none
  | _ => some supported

def sessionHeader (binding : Binding) : Purpose → Option String
  | .initialize => none
  | _ => binding.session

def validSession (value : String) : Bool :=
  !value.isEmpty && value.utf8ByteSize ≤ 4096 &&
    value.toList.all (fun c => c.toNat ≥ 0x21 && c.toNat ≤ 0x7e)

/-- Normalized host-supplied URL only; plaintext is limited to loopback IPs.
    Userinfo, query strings and fragments are not accepted as credentials. -/
def endpointAllowed (https http loopback hasUserinfo hasQuery hasFragment : Bool) : Bool :=
  (https || (http && loopback)) && !hasUserinfo && !hasQuery && !hasFragment

inductive Bootstrap where | initializing | awaitingInitializedAck | discovering
  deriving DecidableEq

def startCatalog (phase : Bootstrap) (epoch ackEpoch status : Nat) : Option (Bootstrap × Send) :=
  if phase == .awaitingInitializedAck && epoch == ackEpoch && status == 202 then
    some (.discovering, .listTools 2 none)
  else none

inductive Frame where
  | serverMessage
  | reply (rpc : Nat)

inductive Encoding where | json | eventStream

/-- A POST response cannot settle another POST's invocation, even within the
    same HTTP session. Only an SSE stream carrying a non-initialize request
    may deliver intervening server messages. Redirects are never followed. -/
def admit (expected actual : Binding) (purpose : Purpose) (encoding : Encoding) (frame : Frame) : Bool :=
  expected == actual && match frame with
  | .reply rpc => purpose.expected == some rpc
  | .serverMessage => match encoding, purpose with
    | .eventStream, .request _ => true
    | _, _ => false

def expires (binding : Binding) (purpose : Purpose) (status : Nat) : Bool :=
  status == 404 && (sessionHeader binding purpose).isSome

/-- A 404 for a session creates a new initialization, never another tool POST.
    The writer retires outstanding sends before installing this new binding.
    Transport failure without an expiry response does not trigger a retry. -/
def replacement (binding : Binding) (purpose : Purpose) (status : Nat) : Option (Binding × Purpose) := do
  if !expires binding purpose status then none else
  let epoch ← StdioHost.nextEpoch binding.epoch
  pure ({binding with epoch, session := none}, .initialize)

def maxBodyBytes : Nat := 1048576
def maxSends : Nat := 24

structure PeerPort where
  received : Binding → Purpose → Encoding → Frame → Prop
  emittedFor : Binding → Purpose → Encoding → Frame → Prop
  expiredResponse : Binding → Prop
  sessionWasExpired : Binding → Prop

/-- Observe both independent SDK server encodings against a sessionful route.
    Wire attribution is about the actual HTTP exchange, not IDs in JSON. -/
structure PeerAssumptions (p : PeerPort) : Prop where
  postBound : ∀ b q e f, p.received b q e f → p.emittedFor b q e f
  expiry : ∀ b, p.expiredResponse b → p.sessionWasExpired b

structure Contract : Prop where
  replyExact : ∀ expected actual purpose encoding rpc,
    admit expected actual purpose encoding (.reply rpc) = true →
    expected = actual ∧ purpose.expected = some rpc
  serverMessages : ∀ expected actual purpose encoding,
    admit expected actual purpose encoding .serverMessage = true →
    expected = actual ∧ ∃ q, purpose = .request q ∧ (match encoding with | .eventStream => True | .json => False)
  freshAfterExpiry : ∀ binding purpose status next action,
    replacement binding purpose status = some (next, action) →
    status = 404 ∧ (sessionHeader binding purpose).isSome = true ∧ next.endpoint = binding.endpoint ∧
    binding.epoch < next.epoch ∧ next.session = none ∧ action = .initialize ∧
    sessionHeader next action = none ∧ protocolHeader action = none
  noInitExpiryLoop : ∀ b status, replacement b .initialize status = none
  noPlaintextRemote : ∀ http u q f, endpointAllowed false http false u q f = false
  waitForInitialization : ∀ phase epoch observed status next action,
    startCatalog phase epoch observed status = some (next, action) →
    phase = .awaitingInitializedAck ∧ epoch = observed ∧ status = 202 ∧
    next = .discovering ∧ action = .listTools 2 none
  noReplayOnExpiry : ∀ row, row.status = .issued → (StdioHost.retire row).status ≠ .issued

theorem verified : Contract := by
  constructor
  · intro expected actual purpose encoding rpc h
    simpa [admit, Bool.and_eq_true, beq_iff_eq] using h
  · intro expected actual purpose encoding h
    cases encoding <;> cases purpose <;> simp_all [admit]
  · intro binding purpose status next action h
    unfold replacement at h
    split at h <;> try contradiction
    rename_i active
    cases fresh : StdioHost.nextEpoch binding.epoch with
    | none => simp [fresh] at h
    | some epoch =>
      simp [fresh] at h
      obtain ⟨rfl, rfl⟩ := h
      have reason : expires binding purpose status = true := by
        cases e : expires binding purpose status <;> simp_all
      simp only [expires, Bool.and_eq_true, beq_iff_eq] at reason
      exact ⟨reason.1, reason.2, rfl, (StdioHost.verified.freshEpoch _ _ fresh).1, rfl, rfl, rfl, rfl⟩
  · intros; simp [replacement, expires, sessionHeader]
  · intros; simp [endpointAllowed]
  · intro phase epoch observed status next action h
    unfold startCatalog at h
    split at h <;> try contradiction
    rename_i ready
    cases h
    simp only [Bool.and_eq_true, beq_iff_eq] at ready
    exact ⟨ready.1.1, ready.1.2, ready.2, rfl, rfl⟩
  · intro row issued; simp [StdioHost.retire, issued]

end StreamableHttp

namespace WorkerNative

open StdioHost

structure Ticket where
  request : Request
  turn : Turn
  generation : Nat

structure Reply where
  alias : String
  arguments : Value

def alias (index : Nat) : String := "dl_mcp_" ++ toString index

def child : Request → Bool
  | .root .. => false
  | .child .. => true

def maxOffers : Nat := 32
def maxPerRequest : Nat := 8

/-- A Worker is offered the first tools of the current catalog under
    positional aliases. A catalog change bumps the revision, so an alias
    from an older offer no longer names a callable tool. -/
def offers (peer : Connection) : List ServerTool :=
  if peer.phase == .ready then peer.catalog.take maxOffers else []

def findAlias : List ServerTool → Nat → String → Option ServerTool
  | [], _, _ => none
  | t :: ts, i, a => if alias i == a then some t else findAlias ts (i + 1) a

theorem findAlias_mem : ∀ {ts : List ServerTool} {i a t}, findAlias ts i a = some t → t ∈ ts
  | [], _, _, _, h => by simp [findAlias] at h
  | x :: xs, i, a, t, h => by
    unfold findAlias at h
    split at h
    · cases h; exact List.mem_cons_self
    · exact List.mem_cons_of_mem _ (findAlias_mem h)

def scope (peer : Connection) (ticket : Ticket) (tool : ServerTool) (reply : Reply) : Scope :=
  { owner := { session := ticket.request.core, worker := ticket.turn.actor }
    server := peer.server, epoch := peer.epoch, revision := peer.catalogRevision
    name := tool.name, arguments := reply.arguments }

/-- `owned` checks the foreground live turn, lineage and Session; `count` is
    the number of calls already bound to this request; `bytes` is the
    encoded argument size. Only a Worker may call, never the main agent. -/
def admit (peer : Connection) (ticket : Ticket) (generation : Nat) (owned : Bool)
    (count bytes : Nat) (reply : Reply) : Option Scope :=
  if owned && ticket.generation == generation && child ticket.request && decide (count < maxPerRequest) &&
      decide (bytes ≤ maxCallBytes) then
    match findAlias (offers peer) 0 reply.alias with
    | some tool => if AgentTool.validates 32 tool.input reply.arguments then some (scope peer ticket tool reply) else none
    | none => none
  else none

inductive WorkerCommit where
  | unchanged
  | issued (row : Row) (request : Request) (send : Scope)

/-- Insert the issued row and its Worker association in one transaction.
    Only a successful commit creates the send capability. -/
def commitCall (peer : Connection) (ticket : Ticket) (generation : Nat) (owned : Bool)
    (count bytes id : Nat) (reply : Reply) (committed : Bool) : WorkerCommit :=
  if committed then
    match admit peer ticket generation owned count bytes reply with
    | some send => .issued ⟨id, send, .issued⟩ ticket.request send
    | none => .unchanged
  else .unchanged

def maxReceiptBytes : Nat := 8192

inductive Resume where | awaitReceipt | outcomeUnknown | returnReceipt | invalid

/-- Recovery consults only the durable association. No response state can
    return a send command or recreate the original captured Actor turn. -/
def resume : Status → Resume
  | .issued => .awaitReceipt
  | .unknown => .outcomeUnknown
  | .settled => .returnReceipt

inductive Wire where | chatCompletions | messages | responses | codexEvents
  deriving DecidableEq

/-- Correlation IDs are all from decoded Provider calls, never MCP RPC IDs.
    A completed invocation is eligible for disclosure only to the same
    Provider, model, wire and effective inference endpoint. Old rows without
    an endpoint have no authority to disclose. The Provider may reject a request. -/
structure ProviderBinding where
  provider : String
  model : String
  wire : Wire
  endpoint : Option String := none
  deriving DecidableEq

def nativeHistory (captured current : ProviderBinding) : Bool :=
  captured.endpoint.isSome && captured == current

/-- Digest of the canonical POST URL, not the configured name or OAuth base
    before route resolution. The digest avoids persisting the raw URL. -/
structure EndpointPort where
  identity : String → String

structure EndpointAssumptions (p : EndpointPort) (captured current : String) : Prop where
  noCollision : p.identity captured = p.identity current → captured = current

def bindEndpoint (p : EndpointPort) (binding : ProviderBinding) (target : String) : ProviderBinding :=
  { binding with endpoint := some (p.identity target) }

/-- Prepare the actual transport target once, then use it both to construct
    the binding and to send. Denied history contributes neither arguments nor
    a receipt, including to ordinary context. -/
def disclose (old now : ProviderBinding) (arguments result : Value) : Option (Value × Value) :=
  if nativeHistory old now then some (arguments,result) else none

def continuationAllowed (history : List ProviderBinding) (current : ProviderBinding) : Bool :=
  history.all (nativeHistory · current)

theorem continuationContainsOnlyBound {history current old}
    (allowed : continuationAllowed history current = true) (member : old ∈ history) :
    nativeHistory old current = true :=
  List.all_eq_true.mp allowed old member

/-- Chat Completions must leave native tool selection available. The Worker
    still validates ordinary text answers locally; provider JSON-object mode
    is not part of admission and is disabled while an MCP offer is present. -/
def forceTextJson (mcpOffers : Nat) : Bool := mcpOffers == 0

structure ProviderPort where
  offered : ProviderBinding → String → Prop
  selected : ProviderBinding → String → Value → String → Prop
  returned : ProviderBinding → String → Prop
  accepted : ProviderBinding → String → Prop

structure ProviderAssumptions (p : ProviderPort) : Prop where
  /-- Native tool support on a configured route must be observed at the
      Provider, including acceptance of a matched tool-result continuation. -/
  continuation : ∀ binding name args callId, p.offered binding name →
    p.selected binding name args callId → p.returned binding callId → p.accepted binding callId

structure Contract : Prop where
  exact : ∀ p t g own n bytes id reply ok next request send,
    commitCall p t g own n bytes id reply ok = .issued next request send →
    ok = true ∧ own = true ∧ t.generation = g ∧ child t.request = true ∧ n < maxPerRequest ∧
    bytes ≤ maxCallBytes ∧ next.status = .issued ∧ next.scope = send ∧ request = t.request ∧
    send.owner.session = request.core ∧ send.owner.worker = t.turn.actor ∧
    current p send = true ∧ send.arguments = reply.arguments
  rollback : ∀ p t g own n bytes id reply, commitCall p t g own n bytes id reply false = .unchanged
  mainAgentCannotCall : ∀ p t g own n bytes id reply ok,
    child t.request = false → commitCall p t g own n bytes id reply ok = .unchanged
  retiredDoesNotResume : ∀ row, row.status = .issued → resume (StdioHost.retire row).status = .outcomeUnknown
  historyBound : ∀ old now, nativeHistory old now = true → old = now
  legacyWithheld : ∀ old now args result, old.endpoint = none → disclose old now args result = none
  changedWithheld : ∀ p a b, EndpointAssumptions p a b → ∀ old now args result, a ≠ b →
    disclose (bindEndpoint p old a) (bindEndpoint p now b) args result = none
  toolsWithoutTextConstraint : ∀ n, 0 < n → forceTextJson n = false

theorem verified : Contract := by
  constructor
  · intro p t g own n bytes id reply ok next request send h
    unfold commitCall at h
    split at h
    · rename_i okTrue
      split at h
      · rename_i send' admitted
        cases h
        unfold admit at admitted
        split at admitted
        · rename_i guard
          simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at guard
          obtain ⟨⟨⟨⟨own', gen⟩, isChild⟩, few⟩, small⟩ := guard
          split at admitted
          · rename_i tool found
            split at admitted
            · rename_i valid
              cases admitted
              have mem : tool ∈ p.catalog := by
                have inOffers := findAlias_mem found
                unfold offers at inOffers
                split at inOffers
                · exact List.mem_of_mem_take inOffers
                · simp at inOffers
              have ready : p.phase = .ready := by
                have inOffers := findAlias_mem found
                unfold offers at inOffers
                split at inOffers
                · rename_i r; simpa using r
                · simp at inOffers
              refine ⟨okTrue, own', gen, isChild, few, small, rfl, rfl, rfl, rfl, rfl, ?_, rfl⟩
              simp only [current, scope, ready, Bool.and_eq_true, beq_iff_eq, and_self, true_and,
                List.any_eq_true, decide_eq_true_eq]
              exact ⟨tool, mem, by simpa using valid⟩
            · contradiction
          · contradiction
        · contradiction
      · contradiction
    · contradiction
  · intros; simp [commitCall]
  · intro p t g own n bytes id reply ok no
    simp [commitCall, admit, no]
  · intro row issued; simp [StdioHost.retire, issued, resume]
  · intro old now h; exact beq_iff_eq.mp (Bool.and_eq_true_iff.mp h).2
  · intro old now args result h; simp [disclose,nativeHistory,h]
  · intro p a b laws old now args result changed
    have different : bindEndpoint p old a ≠ bindEndpoint p now b := by
      intro same
      apply changed
      apply laws.noCollision
      simpa [bindEndpoint] using congrArg ProviderBinding.endpoint same
    simp [disclose,nativeHistory,different]
  · intro n nonempty; simp [forceTextJson, Nat.ne_of_gt nonempty]

end WorkerNative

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

namespace NativeIngress

structure Binding where
  core : Actor
  connection : Nat
  instanceId : Nat
  repository : Nat
  apiBase : String
  deriving DecidableEq

structure Candidate where
  repository : Nat
  associatedRepository : Nat
  number : Nat
  kind : Kind
  object : Nat
  revision : String
  body : String

def maxItems : Nat := 32
def apiWindow : Nat := 20
def maxPayload : Nat := 2097152

inductive PullFilter where | any | openPull | closedPull
  deriving DecidableEq

/-- A desktop automation selects reviewed, authenticated PR snapshots only.
    The sampling interval is a host policy, not a second type of trigger. -/
def matchesAutomation (filter : PullFilter) (state : String) (newEnough : Bool) : Bool :=
  newEnough && (match filter with
    | .any => state == "open" || state == "closed"
    | .openPull => state == "open"
    | .closedPull => state == "closed")

def automationContent (message event : String) : String :=
  if message.isEmpty then event else message

def automationCurrent (sameTask sameAccount sameGeneration active paused : Bool) : Bool :=
  sameTask && sameAccount && sameGeneration && active && !paused

def automationPage (pastBoundary : Bool) (next : Option Nat) : Option Nat :=
  if pastBoundary then none else next

/-- A complete traversal may advance the lower time bound. Keep two minutes
    of overlap with the scan start; duplicates are absorbed by the journal.
    An interrupted traversal never advances the bound. Page-number polling
    still observes snapshots, not a complete event stream. -/
def automationCheckpoint (old sweep : Nat) (complete : Bool) : Nat :=
  if complete then max old (sweep - 120000) else old

theorem automationCheckpointInert (old sweep : Nat) : automationCheckpoint old sweep false = old := rfl

theorem automationPausedQuiet (task account generation active : Bool) :
    automationCurrent task account generation active true = false := by simp [automationCurrent]

theorem automationPastQuiet (filter : PullFilter) (state : String) :
    matchesAutomation filter state false = false := rfl

theorem automationDefaultContent (event : String) : automationContent "" event = event := rfl

def fixedBinding (stored proposed : Option Binding) : Bool :=
  stored.isNone || stored == proposed

def authenticatedWebhook (hasSecret signatureVerified withinLimit : Bool) : Bool :=
  hasSecret && signatureVerified && withinLimit

/-- Source-specific decoders supply both repository anchors. For API these
    are the requested numeric repository and the response's PR base repo;
    for PR/review/check webhooks use the signed repo and the signed PR ref.
    Issue comments require the signed PR marker and use that issue's repo. -/
def normalize (binding : Binding) (row : Candidate) : Option Event :=
  if row.repository == binding.repository && row.associatedRepository == binding.repository &&
      row.number > 0 && row.object > 0 && !row.revision.isEmpty && !row.body.isEmpty then
    some ⟨binding.connection, ⟨binding.instanceId, binding.repository, row.number⟩,
      row.kind, row.object, row.revision, row.body⟩
  else none

/-- Both PR decoders use the same policy for identity. The authenticated
    timestamp, head SHA, state and draft flag describe a snapshot (not the
    delivery attempt or action string). -/
def pullRevision (updated head state : String) (draft : Bool) : String :=
  updated ++ "/" ++ head ++ "/" ++ state ++ "/" ++ (if draft then "draft" else "ready")

structure IngressKey where
  core : Actor
  event : EventKey
  deriving DecidableEq

def scopedKey (binding : Binding) (observed : Event) : IngressKey := ⟨binding.core, key observed⟩

def stage (expected captured : Binding) (generation capturedGeneration : Nat)
    (active authenticated : Bool) (items : List Candidate) : Option (List Event) := do
  if expected == captured && generation == capturedGeneration && active && authenticated &&
      items.length ≤ maxItems then items.mapM (normalize expected) else none

structure Journal where
  seen : List IngressKey := []
  triggers : List (Actor × Event) := []

def add (binding : Binding) (s : Journal) (e : Event) : Journal :=
  let k := scopedKey binding e
  if s.seen.contains k then s else
    { seen := k :: s.seen, triggers := s.triggers ++ [(binding.core, e)] }

def commit (s : Journal) (binding : Binding) (staged : Option (List Event)) (ok : Bool) : Journal :=
  if ok then (staged.map (fun rows => rows.foldl (add binding) s)).getD s else s

/-- A REST poll reads one bounded page per host request. `none` starts a
    fresh sweep. Page numbers are traversal state, not a consistent snapshot
    of a changing repository. Signed webhooks do not modify this cursor. -/
def pageNumber (cursor : Option Nat) : Nat := cursor.getD 1

def validNext (previous next : Option Nat) (count : Nat) : Bool :=
  count ≤ apiWindow && (match next with
  | none => true
  | some n => count > 0 && n == pageNumber previous + 1 && n ≤ 9223372036854775807)

def commitPoll (s : Journal) (binding : Binding) (current previous next : Option Nat)
    (staged : Option (List Event)) (ok : Bool) : Option (Journal × Option Nat) := do
  let items ← staged
  if ok && current == previous && validNext previous next items.length then
    some (commit s binding (some items) true, next) else none

/-- Network/codec boundary. Authenticate bytes before decoding; signature
    verification itself is not a predicate supplied by models. GitHub TLS
    responses for numeric repo routes have corresponding PR base IDs.
    Neither platform property replaces normalization or deduplication. -/
structure ExternalPort where
  platformSigned : Binding → ByteArray → ByteArray → Prop
  verified : Binding → ByteArray → ByteArray → Prop
  receivedRest : Binding → List Candidate → Prop
  baseScoped : Binding → List Candidate → Prop

structure ExternalAssumptions (p : ExternalPort) : Prop where
  realDelivery : ∀ b body tag, p.platformSigned b body tag → p.verified b body tag
  restIdentity : ∀ b items, p.receivedRest b items → p.baseScoped b items

structure Contract : Prop where
  normalizedScope : ∀ b c e, normalize b c = some e →
    c.repository = b.repository ∧ c.associatedRepository = b.repository ∧ e.connection = b.connection ∧
    e.pull.instanceId = b.instanceId ∧ e.pull.repositoryId = b.repository ∧ e.pull.number = c.number ∧
    e.objectId = c.object ∧ e.revision = c.revision
  staleOrUnauthenticated : ∀ expected captured gen old active authenticated items,
    (expected ≠ captured ∨ gen ≠ old ∨ active = false ∨ authenticated = false) →
    stage expected captured gen old active authenticated items = none
  rejectedPageAtomic : ∀ s b, commit s b none true = s
  failedCommitAtomic : ∀ s b rows, commit s b rows false = s
  duplicateInert : ∀ s b e, scopedKey b e ∈ s.seen → add b s e = s
  sameObjectSameKey : ∀ a b x y, a.core = b.core → key x = key y → scopedKey a x = scopedKey b y
  isolatedSession : ∀ a b x y, a.core ≠ b.core → scopedKey a x ≠ scopedKey b y
  noRebind : ∀ stored proposed, fixedBinding (some stored) (some proposed) = true → stored = proposed
  verifyBeforeDecode : ∀ secret signature size, authenticatedWebhook secret signature size = true →
    secret = true ∧ signature = true ∧ size = true
  pollAtomic : ∀ s b current previous next staged ok out saved,
    commitPoll s b current previous next staged ok = some (out, saved) →
    ∃ items, staged = some items ∧ ok = true ∧ current = previous ∧
      validNext previous next items.length = true ∧ out = commit s b staged true ∧ saved = next

theorem verified : Contract := by
  constructor
  · intro b c e h
    unfold normalize at h
    split at h <;> try contradiction
    rename_i guard
    cases h
    simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at guard
    exact ⟨guard.1.1.1.1.1, guard.1.1.1.1.2, rfl, rfl, rfl, rfl, rfl, rfl⟩
  · intro expected captured gen old active authenticated items no
    rcases no with bad | bad | bad | bad <;> simp [stage, bad]
  · intros; rfl
  · intros; rfl
  · intro s b e h; simp [add, h]
  · intro a b x y owner id; simp [scopedKey, owner, id]
  · intro a b x y different h; exact different (congrArg IngressKey.core h)
  · intro stored proposed h; simpa [fixedBinding] using h
  · intro secret signature size h
    simp [authenticatedWebhook, Bool.and_eq_true] at h
    exact ⟨h.1.1, h.1.2, h.2⟩
  · intro s b current previous next staged ok out saved h
    cases staged with
    | none => simp [commitPoll] at h
    | some items =>
      simp only [commitPoll, bind, Option.bind] at h
      split at h <;> try contradiction
      rename_i guard
      cases h
      simp only [Bool.and_eq_true, beq_iff_eq] at guard
      exact ⟨items, rfl, guard.1.1, guard.1.2, guard.2, rfl, rfl⟩

end NativeIngress

end DL.AgentGithub
