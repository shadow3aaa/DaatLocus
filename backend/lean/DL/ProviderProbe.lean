import DL.ProviderAuth

namespace DL.Runtime.ProviderProbe

open ProviderAuth (Wire Audience)

inductive Check where | plain | stream | tool
  deriving DecidableEq

inductive Status where | passed | failed | unsupported
  deriving DecidableEq

/-- Adapters report original errors as plain text. Before publication they
    remove known request secrets and control characters; transport headers and
    request bodies are not diagnostic inputs. Limit the resulting preview. -/
def detailLimit : Nat := 280

def diagnosticPreview (sanitized : String) : String :=
  if sanitized.length ≤ detailLimit then sanitized
  else String.ofList (sanitized.toList.take (detailLimit - 1) ++ ['…'])

def bodyPreviewLimit : Nat := 16384

/-- Response data is optional even for a failed check (e.g. a timeout before
    headers). Only an inference response can contribute a body. The adapter
    redacts known request secrets before truncating and preserves line breaks;
    the result is inert text, not markup or tool input. -/
structure ResponseDetail where
  status : Nat
  body : String
  truncated : Bool

def responseDetail (status : Nat) (sanitized : String) (incomplete : Bool) : ResponseDetail :=
  ⟨status, String.ofList (sanitized.toList.take bodyPreviewLimit),
    incomplete || decide (bodyPreviewLimit < sanitized.length)⟩

inductive Report where
  | passed (response : ResponseDetail)
  | failed (reason : String) (response : Option ResponseDetail)
  | unsupported

def report (outcome : Except String Unit) (response : ResponseDetail) : Report :=
  match outcome with
  | .ok () => .passed response
  | .error reason => .failed (diagnosticPreview reason) (some response)

/-- Codex subscription only offers the streamed Responses protocol. Its tool
    test also travels over that protocol. -/
def transport (wire : Wire) (check : Check) : Option Bool :=
  match wire, check with
  | .codexEvents, .plain => none
  | .codexEvents, _ | _, .stream => some true
  | _, _ => some false

def checks : List Check := [.plain, .stream, .tool]
def timeoutSeconds : Nat := 12
def responseLimit : Nat := 256 * 1024
def toolName : String := "dl_connection_probe"
def textPrompt : String := "Reply with OK."
def toolPrompt : String := "Call dl_connection_probe with an empty object."
def endpointSuffix : Wire → String
  | .chatCompletions => "/chat/completions"
  | .messages => "/v1/messages"
  | .responses | .codexEvents => "/responses"
  | .gemini => "/models"

/-- Only the model identifier comes from the caller. Authentication and the
    endpoint are adapter inputs, never returned with a diagnostic result. -/
structure Request where
  model : String
  check : Check
  streamed : Bool
  deriving DecidableEq

def request (wire : Wire) (model : String) (check : Check) : Option Request := do
  let streamed ← transport wire check
  some ⟨model, check, streamed⟩

/-- The adapter must recognize the wire's successful terminal JSON or SSE
    boundary, actual text, and the name of a genuine returned tool call. HTTP
    status alone, malformed frames and truncated streams are not evidence. -/
structure Evidence where
  terminal : Bool
  text : Bool
  tool : Bool

structure Platform (observe : Wire → Request → String → Option Evidence)
    (terminal hasText hasTool : Wire → Request → String → Prop) : Prop where
  completedFrame : ∀ w r raw e, observe w r raw = some e → e.terminal = true → terminal w r raw
  actualText : ∀ w r raw e, observe w r raw = some e → e.text = true → hasText w r raw
  inertToolCall : ∀ w r raw e, observe w r raw = some e → e.tool = true → hasTool w r raw

/-- The saved credential reference, not any reference from the draft, may
    supply authentication. The saved provider must have the same OAuth kind. -/
def savedAuth (kind : DL.Native.ProviderKind) (saved : Option (DL.Native.ProviderKind × α)) : Option α := do
  let (old, credential) ← saved
  if old = kind then some credential else none

def assess (check : Check) (observed : Option Evidence) : Status :=
  match observed with
  | none => .failed
  | some e => if e.terminal && (if check = .tool then e.tool else e.text) then .passed else .failed

def result (wire : Wire) (check : Check) (observed : Option Evidence) : Status :=
  if (transport wire check).isNone then .unsupported else assess check observed

def requireEvidence (check : Check) (streamed : Bool) (e : Evidence) : Except String Unit :=
  if !e.terminal then .error (if streamed then "Stream ended without a completion event" else "Response did not report completion")
  else if check = .tool then (if e.tool then .ok () else .error "Response did not contain the requested tool call")
  else if e.text then .ok () else .error "Response did not contain any text"

def subscriptionAudience : DL.Native.ProviderKind → Option Audience
  | .codex => some .codexInference
  | .openCodeZen => some .zenInference
  | .openCodeGo => some .goInference
  | .githubCopilot => some .copilotInference
  | _ => none

/-- Copilot uses only a verified session endpoint. Other subscription inference
    uses a single fixed destination. Explicit API keys may use an entered URL. -/
def subscriptionBase := ProviderAuth.fixedInference

def chooseBase (kind : DL.Native.ProviderKind) (base : String) : Option String :=
  if kind = .githubCopilot then ProviderAuth.copilotBase (some base) else
  match subscriptionBase kind with
  | none => some base
  | some fixed => if base = fixed then some fixed else none

def usable (expiry : Option Nat) (now : Nat) : Prop := expiry.isNone ∨ ∃ endTime, expiry = some endTime ∧ now < endTime

/-- Provider I/O is outside the kernel. The probe can read an existing
    credential or exchange Copilot's token at its issuer, but cannot refresh or
    write credentials, follow redirects, or send account credentials to a
    caller-selected destination. The only emitted effects are inert inference
    requests; tool names in replies are evidence, not executable instructions. -/
structure Effect where
  requests : List Request
  writesConfig : Bool := false
  writesCredentials : Bool := false
  dispatchesEvents : Bool := false
  executesTools : Bool := false

def effects (wire : Wire) (model : String) : Effect := ⟨checks.filterMap (request wire model), false, false, false, false⟩

structure Contract : Prop where
  isolated : ∀ wire model, let e := effects wire model
    e.writesConfig = false ∧ e.writesCredentials = false ∧ e.dispatchesEvents = false ∧ e.executesTools = false
  selectedModel : ∀ wire model req, req ∈ (effects wire model).requests → req.model = model
  codexOnlyStreams : ∀ model req, req ∈ (effects .codexEvents model).requests → req.streamed = true
  incompleteFails : ∀ check text tool, assess check (some ⟨false, text, tool⟩) = .failed
  noPretendTool : ∀ terminal text, assess .tool (some ⟨terminal, text, false⟩) = .failed
  toolOnlyOnEvidence : ∀ e, assess .tool (some e) = .passed → e.terminal = true ∧ e.tool = true
  unsupportedPlain : ∀ e, result .codexEvents .plain e = .unsupported
  fixedRecipient : ∀ kind fixed base target, kind ≠ .githubCopilot → subscriptionBase kind = some fixed →
    chooseBase kind base = some target → target = fixed
  copilotRecipient : ∀ base target, chooseBase .githubCopilot base = some target →
    ProviderAuth.copilotBases.contains target = true
  noExpiredCredential : ∀ now expires, expires ≤ now → ¬ usable (some expires) now
  noOtherCredential : ∀ {α : Type} kind other (credential : α), other ≠ kind →
    savedAuth kind (some (other, credential)) = none
  previewBound : ∀ detail, (diagnosticPreview detail).length ≤ detailLimit
  responseBound : ∀ status body incomplete, (responseDetail status body incomplete).body.length ≤ bodyPreviewLimit
  failureRetainsResponse : ∀ reason response,
    report (.error reason) response = .failed (diagnosticPreview reason) (some response)
  distinguishesTruncatedStream : ∀ check text tool,
    requireEvidence check true ⟨false, text, tool⟩ = .error "Stream ended without a completion event"

theorem verified : Contract := by
  constructor
  · intros; exact ⟨rfl, rfl, rfl, rfl⟩
  · intro wire model req h
    cases wire <;> simp [effects, checks, request, transport] at h <;>
      rcases h with h | h <;>
      first | (subst req; rfl) | (rcases h with h | h <;> subst req <;> rfl)
  · intro model req h
    simp [effects, checks, request, transport] at h
    rcases h with rfl | rfl <;> rfl
  · intros; simp [assess]
  · intros; simp [assess]
  · intro e h; simpa [assess] using h
  · intros; rfl
  · intro kind fixed base target other h chosen
    by_cases same : base = fixed <;> simp_all [chooseBase]
  · intro base target chosen
    exact ProviderAuth.copilotBaseAllowed (some base) target (by simpa [chooseBase] using chosen)
  · intro now expires h; simpa [usable] using h
  · intros; simp_all [savedAuth]
  · intro detail
    unfold diagnosticPreview
    split
    · assumption
    · simp only [String.length_ofList, List.length_append, List.length_take, List.length_cons, List.length_nil]
      exact Nat.succ_le_succ (Nat.min_le_left _ _)
  · intro status body incomplete
    simpa [responseDetail, List.length_take] using (Nat.min_le_left bodyPreviewLimit body.toList.length)
  · intros; rfl
  · intros; rfl

end DL.Runtime.ProviderProbe
