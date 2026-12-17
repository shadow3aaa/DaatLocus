import DL.Native
import DL.Storage
import DL.HeaderTemplate

namespace DL.Runtime.ProviderAuth

inductive Realm where | codex | openCode | copilot
  deriving DecidableEq

inductive Wire where | chatCompletions | messages | responses | codexEvents | gemini
  deriving DecidableEq

inductive ModelAPI where | chatCompletions | responses | messages
  deriving DecidableEq

def route : Native.ProviderKind → Wire × Option Realm
  | .openAI | .openAICompatible => (.chatCompletions, none)
  | .anthropic => (.messages, none)
  | .codex => (.codexEvents, some .codex)
  | .codexApiKey => (.responses, none)
  | .openCodeZen | .openCodeGo => (.chatCompletions, some .openCode)
  | .githubCopilot => (.chatCompletions, some .copilot)
  | .gemini => (.gemini, none)

def isOpenCode : Native.ProviderKind → Bool
  | .openCodeZen | .openCodeGo => true
  | _ => false

def selectableAPI (kind : Native.ProviderKind) (api : ModelAPI) : Bool :=
  isOpenCode kind || (match kind, api with
    | .openAICompatible, .responses | .openAI, .responses | _, .chatCompletions => true
    | _, _ => false)

/-- Manual choice, reported API for the same catalog/model, then the bundled
    native API for that catalog/model. Unknown/unsupported native families may
    use Chat Completions, but the adapter does not try multiple requests. -/
def nativeAPI (manual reported bundled : Option ModelAPI) : ModelAPI :=
  (manual.orElse (fun () => reported.orElse (fun () => bundled))).getD .chatCompletions

/-- Selecting the wire never changes the provider's credential realm. -/
def modelRoute (kind : Native.ProviderKind) (api : ModelAPI) : Wire × Option Realm :=
  match kind, api with
  | .openAI, .responses | .openAICompatible, .responses | .openCodeZen, .responses
  | .openCodeGo, .responses =>
    (.responses, (route kind).2)
  | .openCodeZen, .messages | .openCodeGo, .messages => (.messages, (route kind).2)
  | _, _ => route kind

theorem modelRouteKeepsRealm (kind : Native.ProviderKind) (api : ModelAPI) :
    (modelRoute kind api).2 = (route kind).2 := by cases kind <;> cases api <;> rfl

theorem onlyCompatibleSelects {kind : Native.ProviderKind} (api : ModelAPI)
    (fixed : kind ≠ .openAICompatible) (direct : kind ≠ .openAI)
    (other : isOpenCode kind = false) :
    modelRoute kind api = route kind := by
  cases kind <;> cases api <;> simp_all [isOpenCode, modelRoute]

def outputLimitField : Wire → Option String
  | .chatCompletions => some "max_completion_tokens"
  | .responses => some "max_output_tokens"
  | .messages => some "max_tokens"
  | .codexEvents => none
  | .gemini => some "generationConfig.maxOutputTokens"

/-- HTTP adapter projects only `output_text` content blocks on `message`
    items, not reasoning summaries or function calls. -/
def responsesText (direct : Option String) (blocks : List String) : Option String :=
  direct.orElse (fun () => if blocks.isEmpty then none else some (String.join blocks))

inductive Audience where
  | codexIssuer | codexInference | console | zenInference | goInference
  | githubIssuer | githubExchange | copilotInference
  deriving DecidableEq

inductive SecretKind where
  | codexDevice | codexRefresh | codexAccess | consoleDevice | consoleRefresh | consoleAccess
  | githubDevice | githubAccess | copilotSession
  deriving DecidableEq

def permitted : SecretKind → Audience → Prop
  | .codexDevice, .codexIssuer | .codexRefresh, .codexIssuer | .codexAccess, .codexInference
  | .consoleDevice, .console | .consoleRefresh, .console
  | .consoleAccess, .console | .consoleAccess, .zenInference | .consoleAccess, .goInference
  | .githubDevice, .githubIssuer | .githubAccess, .githubExchange
  | .copilotSession, .copilotInference => True
  | _, _ => False

/-- Adapter obligations: no redirects or caller-supplied OAuth recipients. The
    fixed issuers report authentic challenges, outcomes, expiry and identity;
    Copilot exchange endpoints outside the trusted HTTPS inference domain are
    rejected. Codex Responses SSE is accepted only on a completed response;
    failed, interrupted and incomplete streams are not successful completions. -/
structure Platform (send : SecretKind → Audience → Prop)
    (terminal received : String → Prop) : Prop where
  audience : ∀ s a, send s a → permitted s a
  complete : ∀ response, received response → terminal response

abbrev Time := Nat
def minInterval : Time := 5
def slowDownBy : Time := 5
def refreshSkew : Time := 60

structure Challenge where
  expires : Time
  interval : Time
  next : Time

def challenge (now lifetime interval : Time) : Challenge :=
  let delay := max minInterval interval
  ⟨now + lifetime, delay, now + delay⟩

inductive Flow where
  | idle | starting (id : Nat) | waiting (id : Nat) (c : Challenge)
  | polling (id : Nat) (c : Challenge)

structure Slot (α : Type) where
  flow : Flow := .idle
  revision : Nat := 0
  credential : Option α := none

def start (s : Slot α) (fresh : Nat) : Slot α := { s with flow := .starting fresh }
def cancel (s : Slot α) : Slot α := { s with flow := .idle }

def started (s : Slot α) (id : Nat) (result : Option Challenge) : Slot α :=
  match s.flow with
  | .starting current => if current = id then
      { s with flow := result.elim .idle (.waiting id) } else s
  | _ => s

def canPoll (c : Challenge) (now : Time) : Prop := c.next ≤ now ∧ now < c.expires

def takePoll (s : Slot α) (id : Nat) (now : Time) : Slot α :=
  match s.flow with
  | .waiting current c =>
    if current ≠ id then s else if c.expires ≤ now then cancel s else
    if c.next ≤ now then { s with flow := .polling id c } else s
  | _ => s

/-- A successful local replacement is atomic. Failed disk writes publish no
    credential or revision change. Memory replacement never writes to disk. -/
def replace (m : Storage.Medium) (s : Slot α) (next : Option α) (committed : Bool) : Slot α :=
  let post := { s with credential := next, revision := s.revision + 1 }
  match m with
  | .memory => post
  | .disk => if committed then post else s

def logout (m : Storage.Medium) (s : Slot α) (committed : Bool) : Slot α :=
  cancel (replace m s none committed)

inductive PollResult (α : Type) where
  | pending | slowDown | retry | denied | expired | failed | ready (credential : α)

def finish (m : Storage.Medium) (s : Slot α) (id : Nat) (now : Time)
    (result : PollResult α) (committed : Bool) : Slot α :=
  match s.flow with
  | .polling current c =>
    if current ≠ id then s else if c.expires ≤ now then cancel s else
    match result with
    | .denied | .expired | .failed => cancel s
    | .pending | .retry => { s with flow := .waiting id { c with next := now + c.interval } }
    | .slowDown =>
        let delay := c.interval + slowDownBy
        { s with flow := .waiting id { c with interval := delay, next := now + delay } }
    | .ready token => replace m (cancel s) (some token) committed
  | _ => s

structure Identity where
  subject : String
  account : Option String
  deriving DecidableEq

def renewal (expires : Option Time) (now : Time) : Bool :=
  expires.elim false (fun endTime => decide (endTime ≤ now + refreshSkew))

/-- Imported Codex credentials are read from the external file, identity-bound
    and never refreshed by DL. Only an app-owned credential may rotate. -/
inductive Renewal where | useCurrent | readImport | refresh | signIn
  deriving DecidableEq

def renewalPlan (imported : Bool) (expires : Option Time) (hasRefresh : Bool) (now : Time) : Renewal :=
  if imported then .readImport else if renewal expires now then
    if hasRefresh then .refresh else .signIn else .useCurrent

def acceptImport (expected observed : Identity) (expires : Option Time) (now : Time) : Bool :=
  decide (expected = observed) && !(renewal expires now)

/-- Refresh completion rechecks the slot revision and identity after I/O. A
    concurrent logout, rotation, import or successful login fences the result. -/
def refreshCommit (m : Storage.Medium) (s : Slot α) (revision : Nat)
    (sameIdentity : Bool) (ready : Option α) (committed : Bool) : Slot α :=
  if s.revision = revision ∧ sameIdentity then
    match ready with | none => s | some token => replace m s (some token) committed
  else s

def load (m : Storage.Medium) (persisted : Option α) : Slot α :=
  { credential := match m with | .memory => none | .disk => persisted }

def diskWrite (m : Storage.Medium) (committed : Bool) : Bool :=
  match m with | .memory => false | .disk => committed

def deviceKind : Native.ProviderKind → Bool
  | .codex | .openCodeZen | .openCodeGo | .githubCopilot => true
  | _ => false

/-- Copilot uses the existing `main` integration's public client and scope.
    An access token from this issuer is used only with the exchange endpoint. -/
def copilotDeviceClient : String × String := ("Iv1.b507a08c87ecfe98", "read:user")
def copilotDeviceIssuer : String × String :=
  ("https://github.com/login/device/code", "https://github.com/login/oauth/access_token")
def copilotExchange : String := "https://api.github.com/copilot_internal/v2/token"

def copilotDefaultBase : String := "https://api.individual.githubcopilot.com"

def copilotBases : List String := [copilotDefaultBase, "https://api.githubcopilot.com",
  "https://api.business.githubcopilot.com", "https://api.enterprise.githubcopilot.com"]

/-- The adapter canonicalizes the `proxy-ep` field from the session token, not
    from provider configuration. Missing metadata uses the `main` default;
    unrecognized origins fail closed. GitHub OAuth binds the account without
    contacting the exchange; the adapter exchanges at use time for a session
    token. The GitHub access token is never an inference credential. -/
def copilotBase (exchangeBase : Option String) : Option String :=
  let base := exchangeBase.getD copilotDefaultBase
  if copilotBases.contains base then some base else none

theorem copilotBaseAllowed (candidate : Option String) (base : String)
    (h : copilotBase candidate = some base) : copilotBases.contains base = true := by
  simp [copilotBase] at h
  simpa [← h.2] using h.1

def fixedInference : Native.ProviderKind → Option String
  | .codex => some "https://chatgpt.com/backend-api/codex"
  | .openCodeZen => some "https://opencode.ai/inference/openai/v1"
  | .openCodeGo => some "https://opencode.ai/inference/go/openai/v1"
  | .githubCopilot => some copilotDefaultBase
  | _ => none

def inferenceBase (kind : Native.ProviderKind) (configured : String) : String :=
  (fixedInference kind).getD configured

/-- Gemini's v1beta base is normalized without duplicating an explicit suffix. -/
def geminiBase (configured : String) : String :=
  let trimmed := configured.trimAscii.toString
  let base := String.ofList ((trimmed.toList.reverse.dropWhile (fun c => c = '/')).reverse)
  if base.isEmpty || base.endsWith "/v1beta" then base else base ++ "/v1beta"

/-- Gemini selects the streaming method in the model path, not a body flag. -/
def geminiEndpoint (configured model : String) (streamed : Bool) : Option String :=
  let base := geminiBase configured
  if base.isEmpty then none
  else some (base ++ "/models/" ++ model ++
    (if streamed then ":streamGenerateContent?alt=sse" else ":generateContent"))

/-- API-key inference headers. OAuth realms supply their own transport headers. -/
def inferenceAuthHeader (kind : Native.ProviderKind) (token : Option String) : List (String × String) :=
  match token with
  | none => []
  | some value =>
    if value.isEmpty then [] else
    match kind with
    | .anthropic => [("x-api-key", value)]
    | .gemini => [("x-goog-api-key", value)]
    | _ => [("Authorization", "Bearer " ++ value)]

def codexAccountHeaderName : String := "chatgpt-account-id"

def validCodexAccount (account : String) : Bool :=
  !account.isEmpty && account.utf8ByteSize ≤ 256 &&
    account.toList.all (fun c => 33 ≤ c.toNat && c.toNat ≤ 126)

/-- `resolved` is the account field of the same captured OAuth credential as
    the bearer token, after resolution/renewal. Never infer it from a request
    option, a configured base, or a token string. An absent or invalid field
    leaves the header absent; API-key and compatible routes never get it. -/
def codexAccountHeader (kind : Native.ProviderKind) (resolved : Option String) :
    Option (String × String) := do
  if kind != .codex then none else
  let account ← resolved
  if validCodexAccount account then some (codexAccountHeaderName, account) else none

theorem codexAccountHeader_iff {kind resolved name account} :
    codexAccountHeader kind resolved = some (name, account) ↔
    kind = .codex ∧ resolved = some account ∧ validCodexAccount account = true ∧
      name = codexAccountHeaderName := by
  cases kind <;> cases resolved <;>
    simp [codexAccountHeader]
  constructor
  · rintro ⟨valid, rfl, rfl⟩
    exact ⟨rfl, valid, rfl⟩
  · rintro ⟨rfl, valid, rfl⟩
    exact ⟨valid, rfl, rfl⟩

/-- OpenCode endpoints are constructed from the plan and wire, never from
    catalog URLs or model options. Compatible Messages bases accept `/v1`
    once; the provider continues to own the authentication header. -/
def openCodeEndpoint (go : Bool) (wire : Wire) : String :=
  "https://opencode.ai/inference" ++ (if go then "/go" else "") ++
    (match wire with
    | .messages => "/anthropic/v1/messages"
    | .responses | .codexEvents => "/openai/v1/responses"
    | .chatCompletions => "/openai/v1/chat/completions"
    | .gemini => "/v1beta")

def messagesUsesAPIKey (kind : Native.ProviderKind) : Bool := decide (kind = .anthropic)

/-- The OpenCode gateway serves its free tier only to requests shaped like the
    official CLI. The user agent and the two fixed identity headers are static;
    the session and request ids are expanded from header templates. -/
def openCodeAgent : String :=
  "opencode/1.18.34 ai-sdk/provider-utils/4.0.40 runtime/bun/1.3.14"

def openCodeClientIdentity : List (String × String) :=
  [("user-agent", openCodeAgent),
   ("x-opencode-client", "cli"),
   ("x-opencode-project", "global"),
   ("x-opencode-session", "{{session}}"),
   ("x-opencode-request", "{{request}}")]

/-- Zen and Go share the same transport identity. Other providers never receive
    it, so an editable compatible base cannot make the adapter impersonate the
    CLI on an arbitrary endpoint. -/
def clientIdentity : Native.ProviderKind → List (String × String)
  | .openCodeZen | .openCodeGo => openCodeClientIdentity
  | _ => []

def sessionPrefix : String := "ses_"
def requestPrefix : String := "msg_"
def identifierLength : Nat := 26

/-- The OpenCode Console catalog and Zen free models are anonymous. A missing
    credential sends no authorization header; paid Zen models are rejected by
    the gateway. Go subscriptions still require a login. -/
def optionalInferenceAuth : Native.ProviderKind → Bool
  | .openCodeZen => true
  | _ => false

/-- Inference defaults are independent of issuer headers. The build supplies
    DL's version; Copilot retains its existing integration default. OpenCode's
    gateway identity supersedes this value at the transport boundary. -/
def defaultInferenceAgent (kind : Native.ProviderKind) (dl copilot : String) : String :=
  if kind = .githubCopilot then copilot else dl

/-- The storage adapter supplies opaque `ses_` ids keyed by conversation within
    a workspace, stable for as long as the conversation survives, for both Zen
    and Go. Probe and title runs allocate one fresh ID without modifying that
    store. Uniqueness of generated IDs is an external entropy assumption
    (SQLite randomblob). -/
def inferenceSession (conversationID : Nat → String) (core : Nat) : String := conversationID core

/-- Browser links are independent of the token endpoint. The URL adapter
    resolves a reference against the Console base as a directory: a leading
    slash replaces its path, while a relative path extends it. Only HTTP(S)
    targets with the issuer's origin and no userinfo are eligible. -/
def consoleReferencePath (basePath reference : String) : String :=
  if reference.startsWith "/" then reference else basePath ++ "/" ++ reference

/-- Inputs are the eligible, resolved browser URLs, not raw references. -/
def consoleVerification (complete plain : Option String) (fallback : String) : String :=
  (complete.orElse fun () => plain).getD fallback

inductive LoginTarget (α : Type) where
  | draft
  | saved (kind : Native.ProviderKind) (fields : α)

/-- A login result is kind-bound. For a new provider it stays in the editor's
    opaque authorization handle until explicitly saved. For a saved provider
    only its credential binding is replaced; edited fields are not inputs. -/
def bindLogin (kind : Native.ProviderKind) (target : LoginTarget α) (token : β) :
    Option (Option α × β) :=
  if !deviceKind kind then none else
    match target with
    | .draft => some (none, token)
    | .saved existing fields => if existing = kind then some (some fields, token) else none

/-- Saving a completed login publishes the configuration and its credential
    together. The storage medium controls durability, not the visible binding.
    Disk `committed` means that both the credential and its config reference
    were written successfully. No file effect is needed in memory. -/
def commitBinding (m : Storage.Medium) (old : α × Option β) (config : α)
    (credential : β) (committed : Bool) : α × Option β :=
  match m with
  | .memory => (config, some credential)
  | .disk => if committed then (config, some credential) else old

/-- The runtime account is owned by the configured provider. Removing it,
    switching kinds, or changing its source invalidates the runtime binding.
    An explicitly configured file may supply the initial credential in memory;
    any changes are kept only in the runtime binding. -/
def retainRuntimeBinding (kind : Native.ProviderKind)
    (configured : Option Native.ProviderKind) (oldFile newFile : Option String) : Bool :=
  (configured == some kind) && decide (oldFile = newFile)

structure Contract : Prop where
  sharedConsole : route .openCodeZen = route .openCodeGo
  subscriptionWire : route .codex = (.codexEvents, some .codex)
  keyWire : route .codexApiKey = (.responses, none)
  noGithubInference : ¬ permitted .githubAccess .copilotInference
  copilotDeviceLogin : deviceKind .githubCopilot = true
  noRefreshInInference : ∀ a, (a = .codexInference ∨ a = .zenInference ∨ a = .goInference ∨ a = .copilotInference) →
    ¬ permitted .codexRefresh a ∧ ¬ permitted .consoleRefresh a
  earliest : ∀ now lifetime interval, now + 5 ≤ (challenge now lifetime interval).next
  tooEarly : ∀ {α} (s : Slot α) id c now, s.flow = .waiting id c → now < c.next → now < c.expires →
    takePoll s id now = s
  takenOnce : ∀ {α} (s : Slot α) id c now, s.flow = .polling id c → takePoll s id now = s
  cancelled : ∀ {α} m (s : Slot α) id now result committed,
    finish m (cancel s) id now result committed = cancel s
  replacedStart : ∀ {α} (s : Slot α) old fresh result, old ≠ fresh →
    started (start s fresh) old result = start s fresh
  stalePoll : ∀ {α} m (s : Slot α) current old c now result committed,
    s.flow = .polling current c → current ≠ old → finish m s old now result committed = s
  expiredPoll : ∀ {α} m (s : Slot α) id c now result committed,
    s.flow = .polling id c → c.expires ≤ now → finish m s id now result committed = cancel s
  backoff : ∀ {α} m (s : Slot α) id c now committed, s.flow = .polling id c → now < c.expires →
    (finish m s id now .slowDown committed).flow =
      .waiting id { c with interval := c.interval + 5, next := now + (c.interval + 5) }
  diskFailure : ∀ {α} (s : Slot α) next, replace .disk s next false = s
  logoutFences : ∀ {α} m (s : Slot α) id now result committed,
    finish m (logout m s committed) id now result committed = logout m s committed
  freshSession : ∀ {α} (saved : Option α), (load .memory saved).credential = none ∧ diskWrite .memory true = false
  noImportRefresh : ∀ expiry secret now, renewalPlan true expiry secret now = .readImport
  noImportAccountSwitch : ∀ old new expiry now, old ≠ new → acceptImport old new expiry now = false
  noStaleRefresh : ∀ {α} m (s : Slot α) revision same ready committed, s.revision ≠ revision →
    refreshCommit m s revision same ready committed = s
  noRefreshAccountSwitch : ∀ {α} m (s : Slot α) revision ready committed,
    refreshCommit m s revision false ready committed = s
  noFailedRefresh : ∀ {α} m (s : Slot α) revision same committed,
    refreshCommit m s revision same none committed = s
  draftLoginIndependent : ∀ {α β : Type} kind (token : β), deviceKind kind = true →
    @bindLogin α β kind .draft token = some (none, token)
  savedLoginKeepsFields : ∀ {α β : Type} kind (fields : α) (token : β), deviceKind kind = true →
    bindLogin kind (.saved kind fields) token = some (some fields, token)
  loginCannotCrossKind : ∀ {α β : Type} kind other (fields : α) (token : β), other ≠ kind →
    bindLogin kind (.saved other fields) token = none
  bindingParity : ∀ {α β : Type} (old : α × Option β) config token committed,
    commitBinding .memory old config token committed = commitBinding .disk old config token true
  failedBindingUnchanged : ∀ {α β : Type} (old : α × Option β) config token,
    commitBinding .disk old config token false = old
  removedRuntimeBinding : ∀ kind file, retainRuntimeBinding kind none file file = false
  replacedRuntimeSource : ∀ kind configured oldFile newFile, oldFile ≠ newFile →
    retainRuntimeBinding kind configured oldFile newFile = false
  fixedInferenceIgnoresConfig : ∀ kind fixed configured, fixedInference kind = some fixed →
    inferenceBase kind configured = fixed
  codexAccountOnlyResolved : ∀ kind resolved name account,
    codexAccountHeader kind resolved = some (name, account) ↔
    kind = .codex ∧ resolved = some account ∧ validCodexAccount account = true ∧
      name = codexAccountHeaderName
  clientIdentityValid : openCodeClientIdentity.all (fun entry => HeaderTemplate.valid entry.2) = true
  noOtherClientIdentity : ∀ kind, isOpenCode kind = false → clientIdentity kind = []
  consoleRootReference : ∀ base reference, reference.startsWith "/" = true →
    consoleReferencePath base reference = reference
  consoleCompletePreferred : ∀ url plain fallback, consoleVerification (some url) plain fallback = url
  optionalAuthOnlyZen : optionalInferenceAuth .openCodeZen = true ∧
    (∀ kind, kind ≠ .openCodeZen → optionalInferenceAuth kind = false)
  geminiRoute : route .gemini = (.gemini, none)
  geminiOutput : outputLimitField .gemini = some "generationConfig.maxOutputTokens"
  geminiNoDevice : deviceKind .gemini = false
  geminiBaseAppends : geminiBase "https://anyrouter.top" = "https://anyrouter.top/v1beta"
  geminiBaseIdempotent : geminiBase "https://anyrouter.top/v1beta" = "https://anyrouter.top/v1beta"
  geminiBaseTrailingSlash : geminiBase "https://anyrouter.top/v1beta/" = "https://anyrouter.top/v1beta"
  geminiContentEndpoint : geminiEndpoint "https://anyrouter.top" "gemini-4-neon" false =
    some "https://anyrouter.top/v1beta/models/gemini-4-neon:generateContent"
  geminiStreamEndpoint : geminiEndpoint "https://anyrouter.top" "gemini-4-neon" true =
    some "https://anyrouter.top/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse"
  geminiEmptyEndpoint : geminiEndpoint "" "gemini-4-neon" false = none
  geminiAuthHeader : inferenceAuthHeader .gemini (some "k") = [("x-goog-api-key", "k")]

theorem verified : Contract := by
  constructor
  · rfl
  · rfl
  · rfl
  · exact id
  · rfl
  · intro a h; rcases h with rfl | rfl | rfl | rfl <;> exact ⟨id, id⟩
  · intro now lifetime interval
    exact Nat.add_le_add_left (Nat.le_max_left ..) now
  · intro α s id c now h early live
    simp [takePoll, h, Nat.not_le.mpr early, Nat.not_le.mpr live]
  · intros; simp_all [takePoll]
  · intros; rfl
  · intro α s old fresh result h; simp [started, start, Ne.symm h]
  · intros; simp_all [finish]
  · intros; simp_all [finish]
  · intro α m s id c now committed h live
    simp [finish, h, Nat.not_le.mpr live, slowDownBy]
  · intros; rfl
  · intros; rfl
  · intros; exact ⟨rfl, rfl⟩
  · intros; rfl
  · intros; simp_all [acceptImport]
  · intros; simp_all [refreshCommit]
  · intros; simp [refreshCommit]
  · intros; unfold refreshCommit; split <;> rfl
  · intro α β kind token allowed; simp [bindLogin, allowed]
  · intro α β kind fields token allowed; simp [bindLogin, allowed]
  · intro α β kind other fields token mismatch; simp [bindLogin, mismatch]
  · intros; rfl
  · intros; rfl
  · intro kind file; cases kind <;> rfl
  · intro kind configured oldFile newFile changed; simp [retainRuntimeBinding, changed]
  · intro kind fixed configured h; simp [inferenceBase, h]
  · intros; exact codexAccountHeader_iff
  · native_decide
  · intro kind h; cases kind <;> simp_all [clientIdentity, isOpenCode]
  · intro base ref root; simp [consoleReferencePath, root]
  · intros; rfl
  · refine ⟨rfl, ?_⟩
    intro kind h
    cases kind <;> simp_all [optionalInferenceAuth]
  · rfl
  · rfl
  · rfl
  · native_decide
  · native_decide
  · native_decide
  · native_decide
  · native_decide
  · native_decide
  · native_decide

end DL.Runtime.ProviderAuth
