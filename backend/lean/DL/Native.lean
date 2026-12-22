import DL.SingleApp

namespace DL.Native

inductive ProviderKind where
  | openAI
  | openAICompatible
  | anthropic
  | githubCopilot
  | codex
  | codexApiKey
  | openCodeZen
  | openCodeGo
  | gemini
  deriving DecidableEq

/-- Provider credentials and model discovery are external
    platform assumptions. The kernel does not invent their behavior. -/
structure PlatformAssumptions where
  providerConfigured : ProviderKind → String → Prop
  modelConfigured : String → String → Prop
  providerRequest : ProviderKind → String → Body → List Body → Prop
  modelDiscovery : ProviderKind → String → List String → Prop
  credentialValid : ProviderKind → String → Prop
  discoveryAvailable : ∀ kind name, providerConfigured kind name → ∃ models, modelDiscovery kind name models
  credentialAvailable : ∀ kind name, providerConfigured kind name → credentialValid kind name

/-- Inference ends with ordinary assistant text, not an action encoded in it.
    A native selection (including a rejected one) takes the tool path instead.
    An incomplete provider reply cannot deliver a final answer. -/
def finalText (complete hasSelection : Bool) (text : String) : Option String :=
  if complete && !hasSelection && !text.trimAscii.isEmpty then some text else none

theorem finalTextUnchanged {complete selected text result}
    (h : finalText complete selected text = some result) :
    complete = true ∧ selected = false ∧ result = text := by
  cases complete <;> cases selected <;> simp [finalText] at h ⊢
  exact h.2.symm

theorem nativeSelectionNotFinal (complete : Bool) (text : String) :
    finalText complete true text = none := by cases complete <;> rfl

/-- A chat-completions stream needs either the Provider's choice finish reason
    or its explicit end marker. A transport EOF alone does not commit text. -/
def chatStreamEnded (finishReason endMarker : Bool) : Bool := finishReason || endMarker

theorem bareEofIsNotCompletion : chatStreamEnded false false = false := rfl

inductive StreamFrame where
  | data
  | error (detail : Option String)
  | endMarker
  deriving DecidableEq

inductive StreamDisposition where
  | continueStream
  | failProvider (message : String)
  | complete
  deriving DecidableEq

def defaultStreamError : String := "Provider stream reported an error"

def streamErrorMessage (detail : Option String) : String :=
  match detail with
  | some text =>
      let trimmed := text.trimAscii.toString
      if trimmed.isEmpty then defaultStreamError
      else s!"Provider stream reported an error: {trimmed}"
  | none => defaultStreamError

def handleStreamFrame : StreamFrame → StreamDisposition
  | .data => .continueStream
  | .error detail => .failProvider (streamErrorMessage detail)
  | .endMarker => .complete

/-- A fan-out allocates request IDs from the parent's namespace. The join waits
    for every delegated job, including failures and cancellations. Attachments
    are local immutable text references explicitly selected for this body. -/
def childBody (parent : Body) (instruction : String) := parent.forChild instruction
def joined (children : List Phase) : Prop := children ≠ [] ∧ ∀ p ∈ children, ¬ p.live

def attach (b : Body) (ref : Nat) := { b with attachments := b.attachments ++ [ref] }

/-- Immutable attachment catalogue supplied by the local store. Model inputs
    resolve every selected ref in order; a missing row is a read failure, not
    an empty attachment. The detail view opens one ref from a displayed body. -/
def attachmentTexts (read : Nat → Option String) (b : Body) := b.attachments.mapM read

def previewAttachment (read : Nat → Option String) (b : Body) (ref : Nat) :=
  if ref ∈ b.attachments then read ref else none

def resolvedInbox (read : Nat → Option String) (r : Request) (s : Runtime.State) :=
  (s.reverse.filterMap fun e => match e with
    | .follow p _ b => if p = r then some b else none
    | _ => none).map fun b => (b, attachmentTexts read b)

/-- The native note device appends one local note per worker request. Once a
    reservation exists, a new model response must not become a fresh invocation
    key that retries an ambiguous write. Only its durable device receipt settles it. -/
inductive NotePlan where | propose (call : Call) | unknown | settled (o : Outcome)

def notePlan (r : Request) (body : String) (reserved : Bool) (receipt : Option Outcome) : NotePlan :=
  match receipt with
  | some o => .settled o
  | none => if reserved then .unknown else .propose ⟨r,0,0,body⟩

/-- Local Owner action toggles the note grant. A fresh installation denies writes. -/
def authorized (revision : Nat) (call : Call) := revision % 2 == 1 && call.resource == 0

/-- Volatile completion cursor owned by a captured invocation. A release is a
    distinct durable step. An unsuccessful transaction consumes neither step. -/
inductive Completion (α : Type) where | result (payload : α) | release | done

def Completion.remaining : Completion α → List (Option α)
  | .result a => [some a, none]
  | .release => [none]
  | .done => []

def Completion.after (c : Completion α) : Bool → Completion α
  | false => c
  | true => match c with | .result _ => .release | .release | .done => .done

def Completion.trace (c : Completion α) : List Bool → List (Option α)
  | [] => []
  | ok :: rest => (if ok then c.remaining.take 1 else []) ++ (c.after ok).trace rest

theorem completionPrefix (c : Completion α) (attempts : List Bool) :
    c.trace attempts = c.remaining.take (attempts.count true) := by
  induction attempts generalizing c with
  | nil => simp [Completion.trace]
  | cons ok rest ih => cases ok <;> cases c <;>
      simp [Completion.trace, Completion.remaining, Completion.after, ih]

/-- A Provider selection rejected before dispatch can be corrected on the same
    interactive turn, without scheduling a tool or consuming the Router page.
    The host abandons any captured page and rebuilds the request with a
    rejection, never an issued or durable result. An accepted selection resets the budget. -/
def maxToolCorrections : Nat := 3

inductive ToolCorrection where
  | stale | retry (used : Nat) | exhausted
  deriving DecidableEq

def correctTool (interactive current : Bool) (used : Nat) : ToolCorrection :=
  if !current then .stale
  else if interactive && used < maxToolCorrections then .retry (used + 1)
  else .exhausted

inductive PreDispatchFailure where
  | selectionRejected
  | hostUnavailable
  deriving DecidableEq

/-- Only rejected model selections consume interactive correction retries;
    host terminal or tool-port I/O failures settle without model retries. -/
def preDispatchCorrection (kind : PreDispatchFailure) (interactive current : Bool) (used : Nat) :
    ToolCorrection :=
  match kind with
  | .selectionRejected => correctTool interactive current used
  | .hostUnavailable => if !current then .stale else .exhausted

inductive RejectionContext where
  | diagnostic | failedCall (id : String)
  deriving DecidableEq

/-- An identifiable, unused original call may receive a volatile failure pair.
    This is an observation marked `executed: false`, not a dispatch permit. -/
def rejectionContext (candidate : Option String) (sameRoute : Bool) (usedIds : List String) : RejectionContext :=
  match candidate with
  | some id => if sameRoute && !usedIds.contains id then .failedCall id else .diagnostic
  | none => .diagnostic

theorem rejectionPairBound {candidate route used id}
    (h : rejectionContext candidate route used = .failedCall id) :
    candidate = some id ∧ route = true ∧ id ∉ used := by
  cases candidate with
  | none => simp [rejectionContext] at h
  | some original =>
    by_cases hroute : route = true <;> by_cases seen : original ∈ used <;>
      simp_all [rejectionContext]

/-- Provider-native replay is not the trace and does not grant execution.
    The adapter captures ordered wire items before dispatch, for tool-call
    turns and for plain assistant replies alike. Provider-required reasoning
    fields (Chat Completions `reasoning_content`, Messages `thinking` blocks
    with signatures, Responses `reasoning` items) live inside those wire items
    and replay verbatim; omitting them from a tool-bearing request is invalid.
    A separate receipt ledger authorizes pairing, including an explicit
    unknown result. The route key binds the wire, model, endpoint and current
    credential scope. -/
structure AssistantSelection (Wire : Type) where
  request : Request
  actor : Actor
  route : String
  id : String
  alias : String
  original : List Wire

def assistantReplay (row : AssistantSelection Wire) (request : Request) (actor : Actor)
    (route id alias : String) (receipt : Bool) : Option (List Wire) :=
  if receipt && row.request == request && row.actor == actor && row.route == route &&
    row.id == id && row.alias == alias then some row.original else none

theorem assistantReplayBound {Wire} {row : AssistantSelection Wire} {r actor route id alias receipt original}
    (h : assistantReplay row r actor route id alias receipt = some original) :
    receipt = true ∧ row.request = r ∧ row.actor = actor ∧ row.route = route ∧
      row.id = id ∧ row.alias = alias ∧ original = row.original := by
  simp [assistantReplay, Bool.and_eq_true, beq_iff_eq, and_assoc] at h
  obtain ⟨received, requestEq, actorEq, routeEq, idEq, aliasEq, same⟩ := h
  exact ⟨received, requestEq, actorEq, routeEq, idEq, aliasEq, same.symm⟩

/-- Preserve ledger insertion order across tool families. An unpaired row
    (e.g. a crash before dispatch) does not enter the Provider transcript. -/
def orderedReplay (journal : List (AssistantSelection Wire))
    (pair : AssistantSelection Wire → Option (List Wire)) := journal.filterMap pair

theorem orderedReplayAppend (rows extra : List (AssistantSelection Wire)) pair :
    orderedReplay (rows ++ extra) pair = orderedReplay rows pair ++ orderedReplay extra pair := by
  simp [orderedReplay]

/-- Only a completed selection on the still-owned task (and, for the Router,
    its exact capture) can add to the local replay journal. -/
def captureAssistant (complete owned current : Bool) : Bool := complete && owned && current

namespace Batch

/-- Interactive replies may select any ordered list of offered native calls.
    Validation of every selection precedes execution. -/
def admitted (interactive : Bool) (ids previous : List String) (valid : Bool) : Bool :=
  valid && (interactive || ids.length ≤ 1) && decide ids.Nodup &&
    ids.all (fun id => !previous.contains id)

/-- Resume the next unattempted item only in the same generation and with an
    owned, running turn. The queue is volatile; never rebuild it from
    durable assistant text. The journal projects missing results as unknown. -/
def next (current : Bool) (pending : List α) : Option (α × List α) :=
  if current then match pending with
    | call :: rest => some (call, rest)
    | [] => none
  else none

/-- Effectful dispatch reuses its ordinary ownership and per-tool checks.
    A pending batch is additionally fenced when its model configuration changes. -/
def batchCurrent (generation actor lineage model : Bool) : Bool := generation && actor && lineage && model

/-- A Provider which emits a batch must accept one original assistant message
    followed by the complete, ordered result group on its own wire. -/
structure ProviderBatchPort where
  selected : List String → Prop
  returned : List String → Prop
  accepted : List String → Prop

structure ProviderBatchAssumptions (port : ProviderBatchPort) : Prop where
  acceptsCompleteGroup : ∀ ids, port.selected ids → port.returned ids → port.accepted ids

inductive Observation (Receipt : Type) where
  | result (value : Receipt) | refused (detail : String) | unknown

def observe (receipt : Option α) (refusal : Option String) : Observation α :=
  match receipt, refusal with
  | some value, _ => .result value
  | none, some detail => .refused detail
  | none, none => .unknown

theorem admittedDistinct {interactive ids previous valid}
    (h : admitted interactive ids previous valid = true) : ids.Nodup := by
  simp only [admitted, Bool.and_eq_true, decide_eq_true_eq] at h
  exact h.1.2

theorem staleCannotRun (items : List α) : next false items = none := rfl

theorem nextInOrder (call : α) (rest : List α) : next true (call :: rest) = some (call, rest) := rfl

theorem missingIsUnknown : observe (none : Option α) none = .unknown := rfl

end Batch

inductive ProviderFailure where
  | http (status : Nat) | transientTransport | permanent
  deriving DecidableEq

def ProviderFailure.backoff : ProviderFailure → List Nat
  | .http status => if [408, 429, 500, 502, 503, 504].contains status then [20, 40, 80, 160, 300] else []
  | .transientTransport => [2, 10, 30, 80, 160]
  | .permanent => []

def ProviderFailure.retryable (failure : ProviderFailure) : Bool :=
  !failure.backoff.isEmpty

/-- Body-read error classification. External adapter note: `ureq 3.x` wraps
    non-`Error::Io` errors (including `Error::Timeout(_)` and
    `Error::ConnectionFailed`) inside `std::io::ErrorKind::Other` via
    `Error::into_io`, so the adapter must inspect the wrapped `ureq::Error`
    rather than relying only on `io::Error::kind`. -/
inductive BodyTransportError where
  | wrappedTimeout
  | wrappedConnectionFailed
  | transientIo
  | bodyLimitExceeded
  | other
  deriving DecidableEq

def classifyBodyError : BodyTransportError → ProviderFailure
  | .wrappedTimeout | .wrappedConnectionFailed | .transientIo => .transientTransport
  | .bodyLimitExceeded | .other => .permanent

/-- Delays for five retries after the initial inference request. HTTP status
    retries start at 20s for rate-limit/overload recovery; transient transport
    failures (dropped or stale sockets, proxy/TLS EOF, timeouts) start at 2s so
    a fresh connection can recover promptly. Retry-After seconds can extend, but
    not shorten, the delay, up to 300 seconds. -/
def inferenceRetry (failure : ProviderFailure) (used retryAfter : Nat) : Option Nat :=
  (failure.backoff[used]?).map (fun n => min 300 (max n retryAfter))

theorem inferenceRetryBound {failure used after delay} (h : inferenceRetry failure used after = some delay) :
    used < 5 ∧ delay ≤ 300 := by
  unfold inferenceRetry at h
  cases d : failure.backoff[used]? with
  | none => simp [d] at h
  | some n =>
    simp [d] at h
    subst delay
    have hlen : failure.backoff.length ≤ 5 := by
      cases failure with
      | http status =>
        dsimp [ProviderFailure.backoff]
        split <;> decide
      | transientTransport | permanent => decide
    have hlt : used < failure.backoff.length := List.getElem?_eq_some_iff.mp d |>.1
    exact ⟨Nat.lt_of_lt_of_le hlt hlen, Nat.min_le_left ..⟩

/-- A retryable inference failure exposes the upcoming one-based retry number
    and its backoff delay. The reason text is host-supplied Provider detail and
    does not change this schedule. -/
structure RetryStatus where
  attempt : Nat
  delaySecs : Nat
  deriving DecidableEq

def retryStatus (failure : ProviderFailure) (used retryAfter : Nat) : Option RetryStatus :=
  (inferenceRetry failure used retryAfter).map fun delay => ⟨used + 1, delay⟩

theorem retryStatusBound {failure used after status}
    (h : retryStatus failure used after = some status) :
    status.attempt = used + 1 ∧ used < 5 ∧ status.delaySecs ≤ 300 := by
  unfold retryStatus at h
  cases h' : inferenceRetry failure used after with
  | none => simp [h'] at h
  | some delay =>
    simp [h'] at h
    cases h
    have bound := inferenceRetryBound h'
    exact ⟨rfl, bound.1, bound.2⟩

theorem noPermanentRetry (used after : Nat) : inferenceRetry .permanent used after = none := by
  simp [inferenceRetry, ProviderFailure.backoff]

theorem defaultBackoff : (List.range 6).map (fun n => inferenceRetry (.http 429) n 0) =
    [some 20, some 40, some 80, some 160, some 300, none] := by decide

theorem transportBackoff : (List.range 6).map (fun n => inferenceRetry .transientTransport n 0) =
    [some 2, some 10, some 30, some 80, some 160, none] := by decide

theorem noAuthenticationRetry (used after : Nat) :
    inferenceRetry (.http 401) used after = none ∧ inferenceRetry (.http 403) used after = none := by
  constructor <;> simp [inferenceRetry, ProviderFailure.backoff]

inductive Recovery where
  | unverified | unknown | confirmed (outcome : Outcome)

/-- A verified prior issue can produce an observation without claiming a
    receipt. It never gives permission to reissue the old invocation. -/
def recoveredTool (verified : Bool) (receipt : Option Outcome) : Recovery :=
  if verified then match receipt with | none => .unknown | some out => .confirmed out
  else .unverified

theorem unknownIsNotConfirmed : recoveredTool true none = .unknown := rfl

structure Contract (platform : PlatformAssumptions) : Prop where
  directAnswer : ∀ complete selected text result, finalText complete selected text = some result →
    complete = true ∧ selected = false ∧ result = text
  unfinishedStream : chatStreamEnded false false = false
  streamErrorFails : ∀ detail, handleStreamFrame (.error detail) = .failProvider (streamErrorMessage detail)
  blankStreamErrorDefault : ∀ text, text.trimAscii.toString.isEmpty = true →
    streamErrorMessage (some text) = defaultStreamError
  nonBlankStreamErrorDetail : ∀ text, text.trimAscii.toString.isEmpty = false →
    streamErrorMessage (some text) = s!"Provider stream reported an error: {text.trimAscii.toString}"
  unknown : ∀ r text, notePlan r text true none = .unknown
  settled : ∀ r text reserved o, notePlan r text reserved (some o) = .settled o
  defaultDeny : ∀ c, authorized 0 c = false
  inherited : ∀ b ref instruction, (childBody (attach b ref) instruction).attachments = b.attachments ++ [ref] ∧
    (childBody (attach b ref) instruction).constraints = b.constraints
  joinPending : ∀ ps p, p ∈ ps → p.live → ¬ joined ps
  completion : ∀ (o : Outcome) attempts, (Completion.result o).trace attempts =
    [some o, none].take (attempts.count true)
  staleCannotCorrect : ∀ interactive used, correctTool interactive false used = .stale
  onlyInteractiveCorrects : ∀ used, correctTool false true used = .exhausted
  correctionBound : ∀ used, correctTool true true used = .retry (used + 1) ↔ used < maxToolCorrections
  selectionUsesCorrection : ∀ interactive current used,
    preDispatchCorrection .selectionRejected interactive current used = correctTool interactive current used
  hostFailureNeverRetries : ∀ interactive used,
    preDispatchCorrection .hostUnavailable interactive true used = .exhausted
  retryBound : ∀ failure used after delay, inferenceRetry failure used after = some delay → used < 5 ∧ delay ≤ 300
  retryStatusBound : ∀ failure used after status, retryStatus failure used after = some status →
    status.attempt = used + 1 ∧ used < 5 ∧ status.delaySecs ≤ 300
  httpBackoffSchedule : (List.range 6).map (fun n => inferenceRetry (.http 429) n 0) =
    [some 20, some 40, some 80, some 160, some 300, none]
  transportBackoffSchedule : (List.range 6).map (fun n => inferenceRetry .transientTransport n 0) =
    [some 2, some 10, some 30, some 80, some 160, none]
  noPermanentFailureRetry : ∀ used after, inferenceRetry .permanent used after = none
  wrappedTimeoutRetries : classifyBodyError .wrappedTimeout = .transientTransport
  bodyLimitPermanent : classifyBodyError .bodyLimitExceeded = .permanent
  recoveredUnknown : recoveredTool true none = .unknown
  followContents : ∀ read s r p a b, resolvedInbox read r (.follow p a b :: s) =
    resolvedInbox read r s ++ (if p = r then [(b, attachmentTexts read b)] else [])
  preview : ∀ read b ref text, previewAttachment read b ref = some text ↔
    ref ∈ b.attachments ∧ read ref = some text
  discovery : ∀ kind name, platform.providerConfigured kind name → ∃ models, platform.modelDiscovery kind name models
  credential : ∀ kind name, platform.providerConfigured kind name → platform.credentialValid kind name
  platformAssumption : platform = platform
  assistantScoped : ∀ (row : AssistantSelection String) r actor route id alias receipt original,
    assistantReplay row r actor route id alias receipt = some original →
    receipt = true ∧ row.request = r ∧ row.actor = actor ∧ row.route = route ∧
      row.id = id ∧ row.alias = alias ∧ original = row.original
  assistantOrdered : ∀ (rows extra : List (AssistantSelection String)) pair,
    orderedReplay (rows ++ extra) pair = orderedReplay rows pair ++ orderedReplay extra pair
  assistantCaptureCurrent : ∀ complete owned current, captureAssistant complete owned current = true →
    complete = true ∧ owned = true ∧ current = true
  admittedBatchDistinct : ∀ interactive ids previous valid, Batch.admitted interactive ids previous valid = true → ids.Nodup
  orderedBatch : ∀ (call : String) rest, Batch.next true (call :: rest) = some (call, rest)
  staleBatch : ∀ (items : List String), Batch.next false items = none

theorem verified (platform : PlatformAssumptions) : Contract platform := ⟨
  fun _ _ _ _ => finalTextUnchanged, bareEofIsNotCompletion,
  fun _ => rfl,
  by intro text h; dsimp only [streamErrorMessage]; rw [h]; rfl,
  by intro text h; dsimp only [streamErrorMessage]; rw [h]; rfl,
  fun _ _ => rfl,fun _ _ _ _ => rfl,fun _ => rfl,
  fun _ _ _ => ⟨rfl,rfl⟩,fun _ p member live ready => ready.2 p member live,
  fun o => completionPrefix (.result o),
  by intros; simp [correctTool],
  by intros; simp [correctTool],
  by intro used; by_cases h : used < maxToolCorrections <;> simp [correctTool, h],
  fun _ _ _ => rfl,
  fun _ _ => rfl,
  fun _ _ _ _ => inferenceRetryBound,
  fun _ _ _ _ => retryStatusBound,
  defaultBackoff,
  transportBackoff,
  noPermanentRetry,
  rfl,
  rfl,
  unknownIsNotConfirmed,
  by intros; split <;> simp_all [resolvedInbox],
  by intros; unfold previewAttachment; split <;> simp_all,
  platform.discoveryAvailable,
  platform.credentialAvailable,
  rfl,
  fun _ _ _ _ _ _ _ _ => assistantReplayBound,
  orderedReplayAppend,
  by intros; simp_all [captureAssistant, Bool.and_eq_true],
  fun _ _ _ _ => Batch.admittedDistinct,
  Batch.nextInOrder,
  Batch.staleCannotRun⟩

end DL.Native
