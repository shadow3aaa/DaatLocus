import DL.AgentRouting

namespace DL.AgentGithubRead

open AgentTool (Owner)
open AgentGithub (Pull Operation)

def revision : Nat := 1
def alias : String := "dl_github_read"
def maxCalls : Nat := 8
def maxOffers : Nat := 32
def pageSize : Nat := 20
def maxOutputBytes : Nat := 16384

structure Scope where
  owner : Owner
  connection : Nat
  pull : Pull
  operation : Operation
  revision : Nat
  deriving DecidableEq

def readable (s : Scope) : Bool :=
  s.operation != .postComment && s.revision == revision &&
    ([s.connection,s.pull.instanceId,s.pull.repositoryId,s.pull.number].all fun n => 0 < n && n ≤ Thread.maxId)

def admits (grant wanted : Scope) (request : Request) (worker : Actor)
    (live current background duplicate : Bool) (used : Nat) : Bool :=
  grant == wanted && readable wanted && request.core == wanted.owner.session &&
    worker == wanted.owner.worker && AgentMcp.WorkerNative.child request &&
    live && current && !background && !duplicate && used < maxCalls

structure Ticket where
  scope : Scope
  request : Request
  turn : Turn
  generation : Nat
  correlation : AgentMcp.WorkerNative.ProviderBinding
  callId : String
  deriving DecidableEq

inductive Result where | success (text : String) | failed
  deriving DecidableEq

structure Row where
  ticket : Ticket
  result : Option Result := none

def issue (t : Ticket) (allowed committed : Bool) : Option Row :=
  if allowed && committed then some ⟨t, none⟩ else none

def settle (row : Row) (t : Ticket) (current committed : Bool) (answer : Result) : Row :=
  if row.ticket == t && row.result.isNone && current && committed &&
      (match answer with | .success text => Thread.fits maxOutputBytes text | .failed => true) then
    { row with result := some answer } else row

def resume (row : Row) (r : Request) (w : Actor) (grantStillPresent : Bool) : Option Result :=
  if r == row.ticket.request && w == row.ticket.scope.owner.worker && grantStillPresent then
    row.result else none

structure Contract : Prop where
  exactRead : ∀ g wanted r w live current bg dup n, admits g wanted r w live current bg dup n = true →
    g = wanted ∧ wanted.operation ≠ .postComment ∧ wanted.revision = revision ∧
    r.core = wanted.owner.session ∧ w = wanted.owner.worker ∧
    AgentMcp.WorkerNative.child r = true ∧ live = true ∧ current = true ∧ bg = false ∧ dup = false ∧ n < maxCalls
  atomicIssue : ∀ t allowed ok row, issue t allowed ok = some row →
    allowed = true ∧ ok = true ∧ row = ⟨t, none⟩
  staleInert : ∀ row t current ok a,
    (t ≠ row.ticket ∨ current = false ∨ ok = false ∨ row.result.isSome = true) →
    settle row t current ok a = row
  boundedSettlement : ∀ row t current ok text,
    settle row t current ok (.success text) ≠ row → Thread.fits maxOutputBytes text = true
  resumeScoped : ∀ row r w allowed a, resume row r w allowed = some a →
    r = row.ticket.request ∧ w = row.ticket.scope.owner.worker ∧ allowed = true ∧ row.result = some a

theorem verified : Contract := by
  constructor
  · intro g wanted r w live current bg dup n h
    simp only [admits, readable, Bool.and_eq_true, beq_iff_eq, bne_iff_ne,
      decide_eq_true_eq] at h
    obtain ⟨a, limit⟩ := h
    obtain ⟨a, noDuplicate⟩ := a
    obtain ⟨a, noBackground⟩ := a
    obtain ⟨a, currentYes⟩ := a
    obtain ⟨a, liveYes⟩ := a
    obtain ⟨a, child⟩ := a
    obtain ⟨a, worker⟩ := a
    obtain ⟨⟨same, ⟨⟨read, rev⟩, _⟩⟩, core⟩ := a
    exact ⟨same, read, rev, core, worker, child, liveYes, currentYes,
      by simpa using noBackground, by simpa using noDuplicate, limit⟩
  · intro t allowed ok row h
    simpa [issue, Bool.and_eq_true, and_assoc, eq_comm (a := row)] using h
  · intro row t current ok a h
    rcases h with h | h | h | h
    · simp [settle, Ne.symm h]
    · simp [settle, h]
    · simp [settle, h]
    · cases seen : row.result <;> simp_all [settle]
  · intro row t current ok text h
    cases hfit : Thread.fits maxOutputBytes text <;> simp_all [settle]
  · intro row r w allowed a h
    simpa [resume, Bool.and_eq_true, beq_iff_eq, and_assoc] using h

end DL.AgentGithubRead
