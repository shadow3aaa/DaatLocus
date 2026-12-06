import DL.AgentIdleDispatch
import DL.AgentConnectors

namespace DL.AgentNativeNote

def alias : String := "save_note"
def maxTextBytes : Nat := 8192
def saved : Outcome := .success ⟨"Note saved",[],[],[]⟩

structure Ticket where
  request : Request
  turn : Turn
  generation : Nat

structure Correlation where
  binding : AgentMcp.WorkerNative.ProviderBinding
  callId : String
  deriving DecidableEq

def validId (id : String) : Bool :=
  Thread.fits 128 id && id.toList.all (fun c => c.isAlphanum || c == '_' || c == '-')

def decode (name : String) (args : AgentTool.Value) (id : String) : Option String :=
  match AgentTool.NativeInput.field "text" args with
  | some (.text text) =>
    if name == alias && Thread.fits maxTextBytes text && validId id then some text else none
  | _ => none

/-- No Worker grant: permission review concerns only the terminal sandbox.
    The host's notes switch is the Runtime authorization of the call. -/
def eligible (t : Ticket) (generation : Nat) (owned background duplicate : Bool) : Bool :=
  generation == t.generation && owned && !background && !duplicate && AgentMcp.WorkerNative.child t.request

def nextSerial (latest : Option Nat) : Nat := latest.elim 0 (· + 1)

def invocation (t : Ticket) (serial : Nat) (text : String) : Call := ⟨t.request,serial,0,text⟩

def facts (t : Ticket) (serial : Nat) (text : String) : List DL.Event :=
  let c := invocation t serial text
  [.propose c t.turn, .registerCall c, .issue c, .deviceReply c saved, .receive c saved]

structure Row where
  call : Call
  worker : Actor
  correlation : Correlation
  result : Outcome

inductive Commit (dev : Runtime.Device) (history : Runtime.State) (t : Ticket) (serial : Nat) (text : String)
    (correlation : Correlation) (allowed committed : Bool) : Runtime.State → Option Row → Prop where
  | inert : Commit dev history t serial text correlation allowed committed history none
  | save : allowed = true → committed = true →
      AgentIdleDispatch.Guarded dev history (facts t serial text) after →
      Commit dev history t serial text correlation allowed committed after (some ⟨invocation t serial text,t.turn.actor,correlation,saved⟩)

/-- Reads only the committed row. Older notes have no native correlation;
    absent or foreign rows provide neither a result nor a write permit. -/
def receipt (row : Option Row) (request : Request) (worker : Actor) : Option (Correlation × Outcome) := do
  let r ← row
  if r.call.request == request && r.worker == worker then some (r.correlation,r.result) else none

structure Contract : Prop where
  closedInput : ∀ name args id text, decode name args id = some text →
    name = alias ∧ Thread.fits maxTextBytes text = true ∧ validId id = true ∧
    AgentTool.NativeInput.field "text" args = some (.text text)
  noReplay : ∀ t g owned bg, eligible t g owned bg true = false
  freshSerial : ∀ latest serial, serial ≤ latest → serial < nextSerial (some latest)
  exactTicket : ∀ t g owned bg duplicate, eligible t g owned bg duplicate = true →
    g = t.generation ∧ owned = true ∧ bg = false ∧ duplicate = false ∧
    AgentMcp.WorkerNative.child t.request = true
  atomic : ∀ dev h t serial text binding allow ok after result,
    Commit dev h t serial text binding allow ok after (some result) →
    allow = true ∧ ok = true ∧ result.call = invocation t serial text ∧ result.correlation = binding ∧
    result.result = saved ∧ AgentIdleDispatch.Guarded dev h (facts t serial text) after
  correlated : ∀ row r w correlation result, receipt row r w = some (correlation,result) →
    ∃ a, row = some a ∧ a.call.request = r ∧ a.worker = w ∧ a.correlation = correlation ∧ a.result = result
  missing : ∀ r w, receipt none r w = none

theorem verified : Contract := by
  constructor
  · intro name args id text h
    unfold decode at h
    split at h
    · rename_i body present
      simp [Bool.and_eq_true, beq_iff_eq] at h
      exact ⟨h.1.1.1, h.2 ▸ h.1.1.2, h.1.2, h.2 ▸ present⟩
    · contradiction
  · intros; simp [eligible]
  · intro latest serial h; exact Nat.lt_succ_of_le h
  · intro t g owned bg duplicate h
    simp [eligible, Bool.and_eq_true, beq_iff_eq, and_assoc] at h
    exact ⟨h.1,h.2.1,h.2.2.1,h.2.2.2.1,h.2.2.2.2⟩
  · intro dev h t serial text binding allow ok after result hCommit
    cases hCommit with
    | save a c steps => exact ⟨a,c,rfl,rfl,rfl,steps⟩
  · intro row r w correlation result h
    cases row with
    | none => simp [receipt] at h
    | some a =>
      simp [receipt, bind, Option.bind, Bool.and_eq_true, beq_iff_eq] at h
      exact ⟨a,rfl,h.1.1,h.1.2,h.2.1,h.2.2⟩
  · intros; rfl

end DL.AgentNativeNote
