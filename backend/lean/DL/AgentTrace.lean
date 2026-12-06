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
  /-- Local validation rejected this exact call before dispatch. Not a tool receipt. -/
  rejection : Option String := none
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
def maxRejectionBytes : Nat := 1024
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

/-- A shell exit report contains only its signed exit status. In the trace
    projection this stays a process result even if an older row marked it as
    an error. A tool-stage receipt retains its own error classification. -/
def stageError (shellExit : Option Int) (recordedError : Bool) : Bool :=
  if shellExit.isSome then false else recordedError

theorem shellExitIsNotError (code : Int) (recordedError : Bool) :
    stageError (some code) recordedError = false := rfl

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

namespace Diagnostic

def taskLimit : Nat := 128
def terminalLimit : Nat := 128
def taskBytes : Nat := 24 * 1024 * 1024
def terminalBytes : Nat := 8 * 1024 * 1024

def allowed (memory foreground sessionExists : Bool) : Bool := memory && foreground && sessionExists

/-- Selection is over the indexed session range, newest keys first. A
    diagnostic is a read-only projection, not a store backup. It reads no
    Provider configuration, credentials, attachment contents, or raw ledgers. -/
def taskWindow (core : Actor) (newest : List Request) : List Request :=
  (newest.filter (·.core = core)).take taskLimit

def terminalWindow (core : Actor) (newest : List (Actor × Nat)) : List (Actor × Nat) :=
  (newest.filter (·.1 = core)).take terminalLimit

def reserve (remaining encoded : Nat) : Option Nat :=
  if encoded ≤ remaining then some (remaining - encoded) else none

theorem onlyLocalMemory {memory foreground sessionExists} (h : allowed memory foreground sessionExists = true) :
    memory = true ∧ foreground = true ∧ sessionExists = true := by
  simpa [allowed, and_assoc] using h

theorem boundedReservation {remaining encoded next} (h : reserve remaining encoded = some next) :
    encoded + next = remaining := by
  unfold reserve at h
  split at h
  · rename_i bound
    cases h
    exact Nat.add_sub_of_le bound
  · contradiction

theorem taskScoped {core newest r} (h : r ∈ taskWindow core newest) : r.core = core := by
  have selected := (List.mem_filter.mp (List.mem_of_mem_take h)).2
  simpa using selected

theorem terminalScoped {core newest entry} (h : entry ∈ terminalWindow core newest) : entry.1 = core := by
  have selected := (List.mem_filter.mp (List.mem_of_mem_take h)).2
  simpa using selected

end Diagnostic

/-- Idle inference is separate; live interactive Core and Worker turns both
    contribute a timeline to their own request. -/
def tracesAttempt (background : Bool) : Bool := !background

/-- `current` is the same fence as the turn that produced the reply (live
    owner, current generation); a stale reply records nothing. -/
def admits (l : Ledger) (row : Row) (current : Bool) : Bool :=
  current && decide (row.thinking.utf8ByteSize ≤ maxThinkingBytes) &&
    decide (row.startedMs ≤ row.endedMs) &&
    row.call.all (fun c => decide (c.arguments.utf8ByteSize ≤ maxArgumentBytes) &&
      c.rejection.all (fun reason => decide (reason.utf8ByteSize ≤ maxRejectionBytes))) &&
    decide (row.seq = (ofRequest l row.request).length) &&
    decide ((ofRequest l row.request).length < maxRows)

def record (l : Ledger) (row : Row) (current committed : Bool) : Ledger :=
  if committed && admits l row current then { rows := l.rows ++ [row] } else l

/-- A writer refusal may annotate the latest observed call for that owner,
    without appending a fake execution or changing the call's identity. -/
def rejectLatest (row : Row) (r : Request) (worker : Actor) (alias id detail : String) : Row :=
  if row.request == r && row.worker == worker && detail.utf8ByteSize ≤ maxRejectionBytes then
    { row with call := row.call.map fun call =>
        if call.alias == alias && call.callId == id && call.rejection.isNone then
          { call with rejection := some detail }
        else call }
  else row

theorem rejectLatestKeepsOrder (row : Row) (r : Request) (worker : Actor) (alias id detail : String) :
    (rejectLatest row r worker alias id detail).seq = row.seq := by
  unfold rejectLatest
  split <;> rfl

/-- The kernel beside the trace: recording never changes it. -/
structure Host (Kernel : Type) where
  kernel : Kernel
  trace : Ledger

def recordIn {Kernel : Type} (h : Host Kernel) (row : Row) (current committed : Bool) : Host Kernel :=
  { h with trace := record h.trace row current committed }

structure Contract : Prop where
  processStageNotError : ∀ code recordedError, stageError (some code) recordedError = false
  diagnosticScope : ∀ core newest r, r ∈ Diagnostic.taskWindow core newest → r.core = core
  diagnosticTerminalScope : ∀ core newest entry, entry ∈ Diagnostic.terminalWindow core newest → entry.1 = core
  kernelUntouched : ∀ {K} (h : Host K) row current ok, (recordIn h row current ok).kernel = h.kernel
  appendOnly : ∀ l row current ok, ∃ suffix, (record l row current ok).rows = l.rows ++ suffix
  rejectedInert : ∀ l row current ok, admits l row current = false → record l row current ok = l
  staleInert : ∀ l row ok, record l row false ok = l
  bounded : ∀ l row current ok, (∀ x ∈ l.rows, x.thinking.utf8ByteSize ≤ maxThinkingBytes) →
    ∀ x ∈ (record l row current ok).rows, x.thinking.utf8ByteSize ≤ maxThinkingBytes
  sequential : ∀ l row current, record l row current true ≠ l →
    row.seq = (ofRequest l row.request).length ∧ (ofRequest l row.request).length < maxRows

theorem verified : Contract where
  processStageNotError := shellExitIsNotError
  diagnosticScope _ _ _ := Diagnostic.taskScoped
  diagnosticTerminalScope _ _ _ := Diagnostic.terminalScoped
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
