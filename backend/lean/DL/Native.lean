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

inductive ProviderFailure where
  | http (status : Nat) | transientTransport | permanent
  deriving DecidableEq

def ProviderFailure.retryable : ProviderFailure → Bool
  | .http status => [408, 429, 500, 502, 503, 504].contains status
  | .transientTransport => true
  | .permanent => false

/-- Delays for five retries after the initial inference request. Retry-After
    seconds can extend, but not shorten, the delay, up to 300 seconds. -/
def inferenceRetry (failure : ProviderFailure) (used retryAfter : Nat) : Option Nat :=
  if failure.retryable then ([20, 40, 80, 160, 300][used]?).map (fun n => min 300 (max n retryAfter))
  else none

theorem inferenceRetryBound {failure used after delay} (h : inferenceRetry failure used after = some delay) :
    used < 5 ∧ delay ≤ 300 := by
  unfold inferenceRetry at h
  split at h <;> try contradiction
  cases d : [20, 40, 80, 160, 300][used]? with
  | none => simp [d] at h
  | some n =>
    simp [d] at h
    subst delay
    exact ⟨List.getElem?_eq_some_iff.mp d |>.1, Nat.min_le_left ..⟩

theorem noPermanentRetry (used after : Nat) : inferenceRetry .permanent used after = none := rfl

theorem defaultBackoff : (List.range 6).map (fun n => inferenceRetry (.http 429) n 0) =
    [some 20, some 40, some 80, some 160, some 300, none] := by decide

theorem noAuthenticationRetry (used after : Nat) :
    inferenceRetry (.http 401) used after = none ∧ inferenceRetry (.http 403) used after = none := by
  exact ⟨rfl, rfl⟩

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
  retryBound : ∀ failure used after delay, inferenceRetry failure used after = some delay → used < 5 ∧ delay ≤ 300
  noPermanentFailureRetry : ∀ used after, inferenceRetry .permanent used after = none
  recoveredUnknown : recoveredTool true none = .unknown
  followContents : ∀ read s r p a b, resolvedInbox read r (.follow p a b :: s) =
    resolvedInbox read r s ++ (if p = r then [(b, attachmentTexts read b)] else [])
  preview : ∀ read b ref text, previewAttachment read b ref = some text ↔
    ref ∈ b.attachments ∧ read ref = some text
  discovery : ∀ kind name, platform.providerConfigured kind name → ∃ models, platform.modelDiscovery kind name models
  credential : ∀ kind name, platform.providerConfigured kind name → platform.credentialValid kind name
  platformAssumption : platform = platform

theorem verified (platform : PlatformAssumptions) : Contract platform := ⟨
  fun _ _ _ _ => finalTextUnchanged, bareEofIsNotCompletion,
  fun _ _ => rfl,fun _ _ _ _ => rfl,fun _ => rfl,
  fun _ _ _ => ⟨rfl,rfl⟩,fun _ p member live ready => ready.2 p member live,
  fun o => completionPrefix (.result o),
  by intros; simp [correctTool],
  by intros; simp [correctTool],
  by intro used; by_cases h : used < maxToolCorrections <;> simp [correctTool, h],
  fun _ _ _ _ => inferenceRetryBound,
  noPermanentRetry,
  unknownIsNotConfirmed,
  by intros; split <;> simp_all [resolvedInbox],
  by intros; unfold previewAttachment; split <;> simp_all,
  platform.discoveryAvailable,
  platform.credentialAvailable,
  rfl⟩

end DL.Native
