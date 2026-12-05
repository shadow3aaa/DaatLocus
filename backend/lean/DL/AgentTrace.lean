import DL.Model

namespace DL.AgentTrace

/-- Step history of one request for the conversation timeline: each provider
    turn's reasoning text, its duration, and the native call it selected, if
    any. Tool results are not copied here; they are read from the ledgers that
    already own them (terminal, MCP, GitHub and other native receipts), matched
    by the Provider call ID. The trace is advisory: it is written beside the
    kernel and never read by scheduling, recovery or any authority check. -/
structure Call where
  alias : String
  callId : String
  arguments : String
  deriving DecidableEq

structure Row where
  request : Request
  worker : Actor
  seq : Nat
  thinking : String
  startedMs : Nat
  endedMs : Nat
  call : Option Call
  deriving DecidableEq

def maxThinkingBytes : Nat := 262144
def maxArgumentBytes : Nat := 65536
def maxRows : Nat := 64

/-- Stable order within one Bash launch, allocated when each stage starts.
    Settlement does not move stages or infer their order from command text. -/
structure Stage where
  ordinal : Nat
  command : String
  tool : Option String
  deriving DecidableEq

def beginStage (stages : List Stage) (command : String) (tool : Option String) : List Stage :=
  stages ++ [⟨stages.length, command, tool⟩]

theorem beginStageOrder (stages : List Stage) (command : String) (tool : Option String) :
    beginStage stages command tool = stages ++ [⟨stages.length, command, tool⟩] := rfl

structure PipeEnds where
  input : Option String
  output : Option String

def precedes (left right : PipeEnds) : Bool :=
  left.output.isSome && left.output == right.input

/-- Concurrent applets may report in either order. When both ends are
    observable, their pipe identity orders the two steps. Buffered or
    unobserved stages do not establish edges. -/
structure PipePlatform (Process : Type) (ends : Process → PipeEnds)
    (upstream : Process → Process → Prop) : Prop where
  exact : ∀ left right, precedes (ends left) (ends right) = true → upstream left right

structure Ledger where
  rows : List Row := []

def ofRequest (l : Ledger) (r : Request) : List Row := l.rows.filter (·.request = r)

/-- `current` is the same fence as the turn that produced the reply (live
    owner, current generation); a stale reply records nothing. -/
def admits (l : Ledger) (row : Row) (current : Bool) : Bool :=
  current && decide (row.thinking.utf8ByteSize ≤ maxThinkingBytes) &&
    decide (row.startedMs ≤ row.endedMs) &&
    row.call.all (fun c => decide (c.arguments.utf8ByteSize ≤ maxArgumentBytes)) &&
    decide (row.seq = (ofRequest l row.request).length) &&
    decide ((ofRequest l row.request).length < maxRows)

def record (l : Ledger) (row : Row) (current committed : Bool) : Ledger :=
  if committed && admits l row current then { rows := l.rows ++ [row] } else l

/-- The kernel beside the trace: recording never changes it. -/
structure Host (Kernel : Type) where
  kernel : Kernel
  trace : Ledger

def recordIn {Kernel : Type} (h : Host Kernel) (row : Row) (current committed : Bool) : Host Kernel :=
  { h with trace := record h.trace row current committed }

structure Contract : Prop where
  kernelUntouched : ∀ {K} (h : Host K) row current ok, (recordIn h row current ok).kernel = h.kernel
  appendOnly : ∀ l row current ok, ∃ suffix, (record l row current ok).rows = l.rows ++ suffix
  rejectedInert : ∀ l row current ok, admits l row current = false → record l row current ok = l
  staleInert : ∀ l row ok, record l row false ok = l
  bounded : ∀ l row current ok, (∀ x ∈ l.rows, x.thinking.utf8ByteSize ≤ maxThinkingBytes) →
    ∀ x ∈ (record l row current ok).rows, x.thinking.utf8ByteSize ≤ maxThinkingBytes
  sequential : ∀ l row current, record l row current true ≠ l →
    row.seq = (ofRequest l row.request).length ∧ (ofRequest l row.request).length < maxRows

theorem verified : Contract where
  kernelUntouched _ _ _ _ := rfl
  appendOnly l row current ok := by
    unfold record
    split
    · exact ⟨[row], rfl⟩
    · exact ⟨[], by simp⟩
  rejectedInert l row current ok h := by
    simp [record, h]
  staleInert l row ok := by
    simp [record, admits]
  bounded l row current ok inv x mem := by
    unfold record at mem
    split at mem
    · rename_i yes
      simp only [List.mem_append, List.mem_singleton] at mem
      rcases mem with old | rfl
      · exact inv x old
      · simp only [admits, Bool.and_eq_true, decide_eq_true_eq] at yes
        exact yes.2.1.1.1.1.2
    · exact inv x mem
  sequential l row current changed := by
    unfold record at changed
    split at changed
    · rename_i yes
      simp only [admits, Bool.and_eq_true, decide_eq_true_eq] at yes
      exact ⟨yes.2.1.2, yes.2.2⟩
    · exact absurd rfl changed

end DL.AgentTrace
