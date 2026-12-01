namespace DL.Runtime.HeaderTemplate

/-- Header values may reference request metadata with `{{name}}` tokens. The
    allowlist is deliberately small: no message text, attachments, titles or
    environment values can reach a transport header. -/
inductive Var where
  | session | request | model | provider
  deriving DecidableEq, Repr

def token : Var → String
  | .session => "{{session}}"
  | .request => "{{request}}"
  | .model => "{{model}}"
  | .provider => "{{provider}}"

def variables : List Var := [.session, .request, .model, .provider]

/-- Values available when one HTTP request is constructed. The adapter supplies
    one request id per attempt; `session` is present only for OpenCode, where the
    conversation owns a stable gateway session. -/
structure Context where
  session : String
  request : String
  model : String
  provider : String

def placeholderFree (s : String) : Bool :=
  !s.contains "{{" && !s.contains "}}"

/-- Only OpenCode exposes a session id. Other providers reject `{{session}}` at
    configuration validation rather than sending an empty value. -/
def usable (openCode : Bool) : Var → Bool
  | .session => openCode
  | _ => true

def uses (s : String) (v : Var) : Bool := s.contains (token v)

/-- Substitution is fixed-order and non-recursive. The adapter rejects a context
    whose values contain tokens, so a replacement cannot introduce a new one. -/
def render (ctx : Context) (s : String) : String :=
  s.replace (token .session) ctx.session
   |>.replace (token .request) ctx.request
   |>.replace (token .model) ctx.model
   |>.replace (token .provider) ctx.provider

def residual (s : String) : String :=
  render ⟨"", "", "", ""⟩ s

/-- A template is well-formed when every token is known and every brace pair is
    part of one. Unknown or malformed tokens are rejected before persistence. -/
def valid (s : String) : Bool :=
  !(residual s).contains "{{" && !(residual s).contains "}}"

def contextValid (ctx : Context) : Bool :=
  placeholderFree ctx.session && placeholderFree ctx.request &&
    placeholderFree ctx.model && placeholderFree ctx.provider

def unavailable (openCode : Bool) (s : String) : Bool :=
  variables.any fun v => uses s v && !usable openCode v

def available (openCode : Bool) (s : String) : Bool := !unavailable openCode s

/-- The adapter checks the template, the provider-dependent variable set and the
    context before substituting. Failure is reported, never rendered partially. -/
def expand (openCode : Bool) (ctx : Context) (s : String) : Except String String :=
  if !valid s then .error "invalid template"
  else if unavailable openCode s then .error "template variable is unavailable"
  else if !contextValid ctx then .error "template context is invalid"
  else .ok (render ctx s)

def maxLength : Nat := 4096

structure Contract : Prop where
  invalidRejected : ∀ openCode ctx s r, valid s = false → expand openCode ctx s ≠ .ok r
  unavailableRejected : ∀ ctx s r, unavailable false s = true → expand false ctx s ≠ .ok r
  invalidContextRejected : ∀ openCode ctx s r, valid s = true → unavailable openCode s = false →
    contextValid ctx = false → expand openCode ctx s ≠ .ok r
  sessionUnavailable : ∀ s, uses s .session = true → available false s = false
  sessionToken : render ⟨"S", "R", "M", "P"⟩ "{{session}}" = "S"
  requestToken : render ⟨"S", "R", "M", "P"⟩ "{{request}}" = "R"
  modelToken : render ⟨"S", "R", "M", "P"⟩ "{{model}}" = "M"
  providerToken : render ⟨"S", "R", "M", "P"⟩ "{{provider}}" = "P"

theorem verified : Contract := by
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · intro openCode ctx s r h
    simp [expand, h]
  · intro ctx s r h
    unfold expand
    split <;> simp_all
  · intro openCode ctx s r ok unavailable context
    unfold expand
    split <;> simp_all
  · intro s h
    simp [available, unavailable, variables, usable, h]
  · native_decide
  · native_decide
  · native_decide
  · native_decide

end DL.Runtime.HeaderTemplate
