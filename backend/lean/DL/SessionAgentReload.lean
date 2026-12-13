namespace DL.SessionAgentReload

/-- Durable session identity and history are separate from loaded Agent actors,
    in-flight requests, and their process-local terminal handles. -/
structure State where
  session : Nat
  history : List Nat
  actors : List Nat
  running : List Nat
  terminals : List Nat
  deriving DecidableEq

/-- Reload retires this session's runtime actors and processes. The next request
    reconstructs them from the retained session history. -/
def reload (s : State) : State :=
  { s with actors := [], running := [], terminals := [] }

structure Contract : Prop where
  sessionPreserved : ∀ s, (reload s).session = s.session
  historyPreserved : ∀ s, (reload s).history = s.history
  actorsRetired : ∀ s, (reload s).actors = []
  requestsInterrupted : ∀ s, (reload s).running = []
  terminalsClosed : ∀ s, (reload s).terminals = []

theorem verified : Contract where
  sessionPreserved := by intro; rfl
  historyPreserved := by intro; rfl
  actorsRetired := by intro; rfl
  requestsInterrupted := by intro; rfl
  terminalsClosed := by intro; rfl

end DL.SessionAgentReload
