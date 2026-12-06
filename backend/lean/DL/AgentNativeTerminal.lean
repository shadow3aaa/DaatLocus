import DL.AgentNativeNote

namespace DL.AgentNativeTerminal

open AgentNativeNote (Correlation)
open AgentMcp.WorkerNative (ProviderBinding nativeHistory)

structure Ticket where
  call : Call
  turn : Turn
  generation : Nat
  alias : String
  correlation : Correlation
  deriving DecidableEq

def issueFacts (t : Ticket) : List DL.Event :=
  [.propose t.call t.turn, .registerCall t.call, .issue t.call]

structure Row where
  ticket : Ticket
  outcome : Option Outcome := none
  deriving DecidableEq

inductive IssueCommit (dev : Runtime.Device) (h : Runtime.State) (t : Ticket)
    (fresh permitted committed : Bool) : Runtime.State → Option Row → Prop where
  | inert : IssueCommit dev h t fresh permitted committed h none
  | issued : fresh = true → permitted = true → committed = true →
      AgentIdleDispatch.Guarded dev h (issueFacts t) out →
      IssueCommit dev h t fresh permitted committed out (some ⟨t,none⟩)

/-- Runtime authorization is still the exact terminal scope. This extra
    check fences delivery across stop, lost turns and authority generations. -/
def current (t : Ticket) (g : Nat) (owner : Option Turn) (live : Bool) : Bool :=
  g == t.generation && owner == some t.turn && live

def settle (r : Row) (call : Call) (g : Nat) (owner : Option Turn)
    (live committed : Bool) (outcome : Outcome) : Row :=
  if committed && current r.ticket g owner live && call == r.ticket.call && r.outcome.isNone then
    {r with outcome := some outcome}
  else r

def receiptFacts (t : Ticket) (o : Outcome) : List DL.Event :=
  [.deviceReply t.call o,.receive t.call o]

/-- The absent outcome remains unknown; the recovery receipt forbids replay. -/
def receiptError : Option Outcome → Bool
  | some (.failure _) => true
  | _ => false

theorem unknownIsNotError : receiptError none = false := rfl

inductive SettleCommit (dev : Runtime.Device) (h : Runtime.State) (r : Row) (call : Call)
    (g : Nat) (owner : Option Turn) (live committed : Bool) (answer : Outcome) : Runtime.State → Row → Prop where
  | inert : SettleCommit dev h r call g owner live committed answer h r
  | received : settle r call g owner live committed answer ≠ r →
      AgentIdleDispatch.Guarded dev h (receiptFacts r.ticket answer) out →
      SettleCommit dev h r call g owner live committed answer out (settle r call g owner live committed answer)

inductive Resume where
  | unrelated | unknown | withheld | native (alias id : String) (o : Outcome)
  deriving DecidableEq

/-- History is a read, never a permit. A new turn may read a confirmed
    result of its own request; it does not inherit the old send or process. -/
def resume (r : Row) (request : Request) (worker : Actor) (binding : ProviderBinding) : Resume :=
  if r.ticket.call.request != request || r.ticket.turn.actor != worker then .unrelated
  else match r.outcome with
    | none => .unknown
    | some o => if nativeHistory r.ticket.correlation.binding binding then
        .native r.ticket.alias r.ticket.correlation.callId o else .withheld

structure Contract : Prop where
  issueAtomic : ∀ dev h t fresh allowed ok out row,
    IssueCommit dev h t fresh allowed ok out (some row) →
    fresh = true ∧ allowed = true ∧ ok = true ∧ row = ⟨t,none⟩ ∧
      AgentIdleDispatch.Guarded dev h (issueFacts t) out
  lateQuiet : ∀ row c g t live ok o,
    (g ≠ row.ticket.generation ∨ t ≠ some row.ticket.turn ∨ live = false ∨ c ≠ row.ticket.call ∨ ok = false) →
    settle row c g t live ok o = row
  firstReceipt : ∀ row c g t live ok old o, row.outcome = some old → settle row c g t live ok o = row
  atomicReceipt : ∀ dev h row c g t live ok answer out next,
    SettleCommit dev h row c g t live ok answer out next → next ≠ row →
    next.ticket = row.ticket ∧ next.outcome = some answer ∧ ok = true ∧
    AgentIdleDispatch.Guarded dev h (receiptFacts row.ticket answer) out
  exactNative : ∀ row r w b alias id o, resume row r w b = .native alias id o →
    row.ticket.call.request = r ∧ row.ticket.turn.actor = w ∧
    b = row.ticket.correlation.binding ∧ alias = row.ticket.alias ∧ id = row.ticket.correlation.callId ∧ row.outcome = some o
  unknownNoReplay : ∀ row b, row.outcome = none → resume row row.ticket.call.request row.ticket.turn.actor b = .unknown
  settlementNotIssue : ∀ t o c, .issue c ∉ receiptFacts t o
  unknownNotConfirmedError : receiptError none = false

theorem verified : Contract := by
  constructor
  · intro dev h t fresh allowed ok out row step
    cases step with
    | issued f a c facts => exact ⟨f,a,c,rfl,facts⟩
  · intro row c g t live ok o h
    rcases h with h | h | h | h | h <;> simp [settle,current,beq_iff_eq,h]
  · intros; simp_all [settle]
  · intro dev h row c g t live ok answer out next step changed
    cases step with
    | inert => contradiction
    | received _ facts =>
      unfold settle at changed ⊢
      split at changed
      · rename_i yes
        simp only [Bool.and_eq_true] at yes
        simp only [show (ok && current row.ticket g t live && c == row.ticket.call && row.outcome.isNone) = true from by
          simp only [Bool.and_eq_true]; exact yes, ite_true]
        exact ⟨True.intro,True.intro,yes.1.1.1,facts⟩
      · contradiction
  · intro row r w b alias id o h
    unfold resume at h
    split at h <;> try contradiction
    rename_i scope
    cases result : row.outcome with
    | none => simp [result] at h
    | some out =>
      simp only [result] at h
      split at h <;> try contradiction
      rename_i binding
      simp [Bool.or_eq_true] at scope
      simp [nativeHistory, Bool.and_eq_true, beq_iff_eq] at binding
      cases h
      exact ⟨scope.1,scope.2,binding.2.symm,rfl,rfl,rfl⟩
  · intros; simp_all [resume]
  · intros; simp [receiptFacts]
  · exact unknownIsNotError

end DL.AgentNativeTerminal
