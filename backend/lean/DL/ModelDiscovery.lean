import DL.ProviderProbe

namespace DL.Runtime.ModelDiscovery

open DL.Native (ProviderKind)

inductive Format where | openAI | anthropic | codex | gemini
  deriving DecidableEq
inductive Authentication where | anonymous | draftKey | savedAccount
  deriving DecidableEq

structure Route where
  base : String
  suffix : String
  format : Format
  auth : Authentication
  deriving DecidableEq

def route (kind : ProviderKind) (base : String) : Option Route :=
  match kind with
  | .openCodeZen => some ⟨"https://opencode.ai/inference/v1", "/models", .openAI, .anonymous⟩
  | .openCodeGo => some ⟨"https://opencode.ai/inference/go/v1", "/models", .openAI, .anonymous⟩
  | .codex => some ⟨"https://chatgpt.com/backend-api/codex", "/models?client_version=0.162.0", .codex, .savedAccount⟩
  | .githubCopilot => (ProviderAuth.copilotBase (some base)).map (fun target => ⟨target, "/models", .openAI, .savedAccount⟩)
  | .anthropic => if base.isEmpty then none else some ⟨base, "/v1/models", .anthropic, .draftKey⟩
  | .gemini =>
    let target := ProviderAuth.geminiBase base
    if target.isEmpty then none else some ⟨target, "/models", .gemini, .draftKey⟩
  | _ => if base.isEmpty then none else some ⟨base, "/models", .openAI, .draftKey⟩

def pageLimit : Nat := 8
def modelLimit : Nat := 4096
def byteLimit : Nat := 4 * 1024 * 1024
def timeoutSeconds : Nat := 12

inductive Capability where
  | textInput | imageInput | audioInput | videoInput | textOutput | imageOutput | audioOutput
  | embeddings | tools | reasoning
  deriving DecidableEq

structure Entry where
  id : String
  name : Option String := none
  family : Option String := none
  reported : List Capability := []

/-- Adapter assumptions: bounded GETs to the selected base, no redirects,
    and only same-endpoint Anthropic cursors. The decoded row and its reported
    capabilities must come from the provider response, not the model name. -/
structure Platform (observed : Route → Entry → Prop) (received : Route → Entry → Prop) : Prop where
  genuine : ∀ r e, observed r e → received r e

inductive CapabilityGroup where | input | output | tools | reasoning
  deriving DecidableEq

def Capability.group : Capability → CapabilityGroup
  | .textInput | .imageInput | .audioInput | .videoInput => .input
  | .textOutput | .imageOutput | .audioOutput | .embeddings => .output
  | .tools => .tools
  | .reasoning => .reasoning

/-- The adapter projects published capability fields offline. The `openai`
    catalog in models.dev describes the original OpenAI IDs; reseller records
    with the same ID may describe a restricted deployment. Other IDs retain
    only capabilities shared by their exact matches. This is model reference
    metadata, not evidence that the configured endpoint passed an image probe. -/
structure Reference where
  openAI : List (String × List Capability)
  other : List (String × List Capability)

def exactMatches (records : List (String × List Capability)) (id : String) : List (List Capability) :=
  records.filterMap fun (key, caps) => if key = id then some caps else none

def matching (snapshot : Reference) (id : String) : List (List Capability) :=
  match exactMatches snapshot.openAI id with
  | [] => exactMatches snapshot.other id
  | official => official

def genericReference (snapshot : Reference) (id : String) : List Capability :=
  let candidates := matching snapshot id
  (candidates.headD []).filter fun cap => candidates.all (·.contains cap)

/-- Lookups are exact keys in the offline index. The platform may recognize a
    catalog from the request's normalized API base (scheme, authority, path)
    or from a known `catalog/` prefix in the ID. An ID with an unknown prefix
    is never shortened. Neither lookup changes the request or model ID. -/
structure Metadata where
  capabilities : List Capability
  contextWindow : Option Nat
  maxOutput : Option Nat

/-- Generic duplicates expose the lowest known positive limit; an absent
    limit is not evidence of a smaller supported window. -/
def mergeLimit (a b : Option Nat) : Option Nat :=
  match a, b with
  | some x, some y => some (min x y)
  | _, _ => a.orElse (fun () => b)

abbrev ScopedReference := String → String → Option Metadata
abbrev GenericReference := String → Option Metadata

def reference (localRef : ScopedReference) (generic : GenericReference)
    (catalog : Option String) (id : String) (qualified : Option (String × String)) :
    Option Metadata :=
  (catalog.bind (fun source => localRef source id)).orElse fun () =>
    (qualified.bind (fun (source, bare) => localRef source bare)).orElse fun () =>
      (generic id).orElse fun () => qualified.bind (fun (_, bare) => generic bare)

/-- A reported group wins even when empty, including an explicit false flag.
    Only absent groups are filled from the snapshot. -/
def resolveGroup (fallback : Option (List Capability)) (group : CapabilityGroup)
    (reported : Option (List Capability)) : List Capability :=
  reported.getD ((fallback.getD []).filter (·.group == group))

def ids (rows : List Entry) : List String :=
  ((rows.map Entry.id).filter (!·.isEmpty)).eraseDups.take modelLimit

def expose (rows : List Entry) : List Entry :=
  (ids rows).filterMap fun id => rows.find? (·.id == id)

inductive Stage where | authorization | catalog
  deriving DecidableEq

inductive TransportFailure where
  | timeout | hostNotFound | refused | disconnected | tls | redirect | invalidHttp | other
  deriving DecidableEq

/-- Diagnostics expose the observed failure class and HTTP status, not raw
    transport errors (which may contain URLs), credential paths, or bodies. -/
inductive Failure where
  | missingEndpoint | invalidEndpoint | missingCodexLogin | missingCopilotToken
  | unusableCodexCredential | invalidCopilotTokenResponse
  | http (stage : Stage) (status : Nat)
  | transport (stage : Stage) (cause : TransportFailure)
  | bodyTooLarge | invalidJson | missingModelList (format : Format)
  | missingCursor | repeatedCursor
  deriving DecidableEq

def httpFailure (stage : Stage) (status : Nat) : Option Failure :=
  if 200 ≤ status ∧ status < 300 then none else some (.http stage status)

theorem preservesHttpStatus (stage : Stage) (status : Nat) (failed : ¬ (200 ≤ status ∧ status < 300)) :
    httpFailure stage status = some (.http stage status) := by simp [httpFailure, failed]

structure Effect where
  read : Option Route
  writesConfig : Bool := false
  writesCredentials : Bool := false
  dispatchesEvents : Bool := false

def effect (kind : ProviderKind) (base : String) : Effect := ⟨route kind base, false, false, false⟩

structure Contract : Prop where
  isolated : ∀ kind base, let e := effect kind base
    e.writesConfig = false ∧ e.writesCredentials = false ∧ e.dispatchesEvents = false
  fixedAccountRecipient : ∀ kind base r, route kind base = some r → r.auth = .savedAccount →
    (kind = .codex ∧ r.base = "https://chatgpt.com/backend-api/codex") ∨
     (kind = .githubCopilot ∧ ProviderAuth.copilotBases.contains r.base = true)
  openCodePublic : ∀ base, (route .openCodeZen base).map Route.auth = some .anonymous ∧
    (route .openCodeGo base).map Route.auth = some .anonymous
  bounded : ∀ rows, (expose rows).length ≤ modelLimit
  unchangedEvidence : ∀ rows e, e ∈ expose rows → e ∈ rows
  retainsReported : ∀ fallback group reported,
    resolveGroup fallback group (some reported) = reported
  prefersOpenAI : ∀ snapshot id caps rest, exactMatches snapshot.openAI id = caps :: rest →
    matching snapshot id = caps :: rest
  endpointWins : ∀ localRef generic catalog id qualified caps,
    localRef catalog id = some caps → reference localRef generic (some catalog) id qualified = some caps
  prefixWins : ∀ localRef generic catalog id source bare caps,
    catalog.bind (fun key => localRef key id) = none → localRef source bare = some caps →
    reference localRef generic catalog id (some (source, bare)) = some caps
  fallsBack : ∀ localRef generic catalog id qualified,
    catalog.bind (fun key => localRef key id) = none →
    qualified.bind (fun (key, bare) => localRef key bare) = none →
    reference localRef generic catalog id qualified =
      (generic id).orElse (fun () => qualified.bind (fun (_, bare) => generic bare))
  noMatchNoFallback : ∀ group, resolveGroup none group none = []
  fallbackAgrees : ∀ snapshot id cap, cap ∈ genericReference snapshot id →
    ∀ record, record ∈ matching snapshot id → cap ∈ record
  preservesStatus : ∀ stage status, ¬ (200 ≤ status ∧ status < 300) →
    httpFailure stage status = some (.http stage status)
  geminiRoute : route .gemini "https://anyrouter.top" =
    some ⟨"https://anyrouter.top/v1beta", "/models", .gemini, .draftKey⟩
  geminiRequiresBase : route .gemini "" = none

theorem verified : Contract := by
  constructor
  · intros; exact ⟨rfl, rfl, rfl⟩
  · intro kind base r got auth
    by_cases copilot : kind = .githubCopilot
    · subst kind
      simp only [route, Option.map_eq_some_iff] at got
      obtain ⟨target, selected, rfl⟩ := got
      exact Or.inr ⟨rfl, ProviderAuth.copilotBaseAllowed (some base) target selected⟩
    · cases kind <;> simp_all [route] <;> obtain ⟨_, rfl⟩ := got <;> simp at auth
      rfl
  · intros; exact ⟨rfl, rfl⟩
  · intro rows
    exact Nat.le_trans (List.length_filterMap_le _ (ids rows)) (by simp [ids, Nat.min_le_left])
  · intro rows e member
    obtain ⟨id, _, found⟩ := List.mem_filterMap.mp member
    exact List.mem_of_find?_eq_some found
  · intros; rfl
  · intro snapshot id caps rest official
    simp [matching, official]
  · intro localRef generic catalog id qualified caps found
    simp [reference, found]
  · intro localRef generic catalog id source bare caps missing found
    simp [reference, missing, found]
  · intro localRef generic catalog id qualified endpointMissing prefixMissing
    simp [reference, endpointMissing, prefixMissing]
  · intros; rfl
  · intro snapshot id cap member record exactMatch
    have candidates := (List.mem_filter.mp member).2
    simpa using (List.all_eq_true.mp candidates) record exactMatch
  · exact preservesHttpStatus
  · native_decide
  · native_decide

end DL.Runtime.ModelDiscovery
