import DL.AgentNativeNote

namespace DL.AgentNativeRead

open AgentNativeNote (Ticket Correlation validId)

def alias : String := "dl_read_thread_message"
def limit : Nat := 8
def maxTextBytes : Nat := 8192

def validMessageId (id : Nat) : Bool := 0 < id && id ≤ Thread.maxId

def decode (name : String) (args : AgentTool.Value) (id : String) : Option Thread.MessageId :=
  match args with
  | .object [("message_id", .integer n)] =>
    if name == alias && 0 ≤ n && validMessageId n.toNat && validId id then some n.toNat else none
  | _ => none

def admit (t : Ticket) (generation used : Nat) (owned background duplicate : Bool) : Bool :=
  generation == t.generation && owned && !background && !duplicate && used < limit &&
    AgentMcp.WorkerNative.child t.request

structure Row where
  request : Request
  worker : Actor
  correlation : Correlation
  message : Thread.MessageId
  readable : Bool

def scope (d : Thread.Directory) (s : Thread.State) (r : Request) (w : Actor) (m : Thread.MessageId) :=
  Thread.resolves d s r.core (.worker w) (.message m)

/-- Same writer transaction as the permission lookup. An initial miss is
    final for this call; committed entries contain no copy of message text. -/
def stage (d : Thread.Directory) (s : Thread.State) (t : Ticket) (m : Thread.MessageId)
    (c : Correlation) (admitted committed : Bool) : Option Row :=
  if admitted && committed && validMessageId m then
    some ⟨t.request,t.turn.actor,c,m,scope d s t.request t.turn.actor m⟩ else none

structure View where
  message : Thread.MessageId
  thread : Thread.Id
  author : Thread.Principal
  text : Option String
  links : List Thread.Link

def boundedText (text : String) : Option String :=
  if text.utf8ByteSize ≤ maxTextBytes then some text else none

def view (d : Thread.Directory) (s : Thread.State) (row : Row) : Option View := do
  if !row.readable || !scope d s row.request row.worker row.message then none else
  let record ← s.messages (row.request.core,row.message)
  some ⟨row.message, record.thread, record.body.author, boundedText record.body.text, record.body.links⟩

/-- The receipt can be resent to the owner, but cannot resend content from
    an unsubscribed thread. Links remain IDs; no second edge is fetched. -/
def receipt (d : Thread.Directory) (s : Thread.State) (r : Request) (w : Actor) (row : Row) :
    Option (Correlation × Option View) :=
  if row.request == r && row.worker == w then some (row.correlation,view d s row) else none

structure Contract : Prop where
  onlyCurrentWorker : ∀ t g n owned bg duplicate, admit t g n owned bg duplicate = true →
    g = t.generation ∧ owned = true ∧ bg = false ∧ duplicate = false ∧ n < limit ∧
      AgentMcp.WorkerNative.child t.request = true
  validInput : ∀ name args id m, decode name args id = some m →
    name = alias ∧ validMessageId m = true ∧ validId id = true
  atomic : ∀ d s t m c allowed committed row, stage d s t m c allowed committed = some row →
    allowed = true ∧ committed = true ∧ row.request = t.request ∧ row.worker = t.turn.actor ∧
    row.message = m ∧ row.correlation = c ∧ row.readable = scope d s t.request t.turn.actor m
  cannotExpose : ∀ d s row, row.readable = false ∨ scope d s row.request row.worker row.message = false →
    view d s row = none
  oneHop : ∀ d s row v, view d s row = some v →
    scope d s row.request row.worker row.message = true ∧ ∃ record,
      s.messages (row.request.core,row.message) = some record ∧ v.message = row.message ∧
      v.links = record.body.links ∧ v.text = boundedText record.body.text
  bound : ∀ text out, boundedText text = some out → out.utf8ByteSize ≤ maxTextBytes
  boundOwner : ∀ d s r w row c v, receipt d s r w row = some (c,v) →
    row.request = r ∧ row.worker = w ∧ c = row.correlation ∧ v = view d s row

theorem verified : Contract := by
  constructor
  · intros; simpa [admit, Bool.and_eq_true, beq_iff_eq, and_assoc] using ‹admit _ _ _ _ _ _ = true›
  · intro name args id m h
    unfold decode at h
    split at h
    · simp [Bool.and_eq_true, beq_iff_eq] at h
      obtain ⟨⟨⟨⟨name, _⟩, valid⟩, cid⟩, rfl⟩ := h
      exact ⟨name,valid,cid⟩
    · contradiction
  · intro d s t m c allowed committed row h
    simp [stage, Bool.and_eq_true] at h
    rw [← h.2]
    exact ⟨h.1.1.1,h.1.1.2,rfl,rfl,rfl,rfl,rfl⟩
  · intro d s row h
    rcases h with h | h <;> simp [view,h]
  · intro d s row v h
    unfold view at h
    split at h <;> try contradiction
    rename_i scope
    simp at scope
    cases rec : s.messages (row.request.core,row.message) with
    | none => simp [rec] at h
    | some record =>
      simp [rec, bind, Option.bind] at h
      rw [← h]
      exact ⟨scope.2,record,rfl,rfl,rfl,rfl⟩
  · intro text out h
    simp [boundedText] at h
    exact h.2 ▸ h.1
  · intro d s r w row c v h
    simp [receipt, Bool.and_eq_true, beq_iff_eq] at h
    exact ⟨h.1.1,h.1.2,h.2.1.symm,h.2.2.symm⟩

end DL.AgentNativeRead
