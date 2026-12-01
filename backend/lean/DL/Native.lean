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

/-- Payload from the configured chat-completions adapter. No actor, grant,
    return address, tool receipt or turn identity is accepted from the model. -/
inductive Answer where
  | finish (text : String) | delegate (instruction : String) | parallel (instructions : List String) | note (content : String)

/-- A fan-out allocates request IDs from the parent's namespace. The join waits
    for every delegated job, including failures and cancellations. Attachments
    are local immutable text references explicitly selected for this body. -/
def childBody (parent : Body) (instruction : String) := {parent with text := instruction}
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

structure Contract (platform : PlatformAssumptions) : Prop where
  unknown : ∀ r text, notePlan r text true none = .unknown
  settled : ∀ r text reserved o, notePlan r text reserved (some o) = .settled o
  defaultDeny : ∀ c, authorized 0 c = false
  inherited : ∀ b ref instruction, (childBody (attach b ref) instruction).attachments = b.attachments ++ [ref] ∧
    (childBody (attach b ref) instruction).constraints = b.constraints
  joinPending : ∀ ps p, p ∈ ps → p.live → ¬ joined ps
  completion : ∀ (o : Outcome) attempts, (Completion.result o).trace attempts =
    [some o, none].take (attempts.count true)
  followContents : ∀ read s r p a b, resolvedInbox read r (.follow p a b :: s) =
    resolvedInbox read r s ++ (if p = r then [(b, attachmentTexts read b)] else [])
  preview : ∀ read b ref text, previewAttachment read b ref = some text ↔
    ref ∈ b.attachments ∧ read ref = some text
  discovery : ∀ kind name, platform.providerConfigured kind name → ∃ models, platform.modelDiscovery kind name models
  credential : ∀ kind name, platform.providerConfigured kind name → platform.credentialValid kind name
  platformAssumption : platform = platform

theorem verified (platform : PlatformAssumptions) : Contract platform := ⟨fun _ _ => rfl,fun _ _ _ _ => rfl,fun _ => rfl,
  fun _ _ _ => ⟨rfl,rfl⟩,fun _ p member live ready => ready.2 p member live,
  fun o => completionPrefix (.result o),
  by intros; split <;> simp_all [resolvedInbox],
  by intros; unfold previewAttachment; split <;> simp_all,
  platform.discoveryAvailable,
  platform.credentialAvailable,
  rfl⟩

end DL.Native
