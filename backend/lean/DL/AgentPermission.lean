import DL.AgentTool
import DL.Adapter

namespace DL.AgentPermission

open AgentTool

/-- Permission review concerns only sandbox writes. Reads are unrestricted
    (DL.Sandbox.permits), and by default a launch may write its Session
    workspace (DL.Terminal.workspace); a grant adds one exact host path that
    the requesting Worker's later launches may also write. -/
inductive Resource where
  | path (canonical : String)
  deriving DecidableEq

structure Scope where
  resource : Resource
  deriving DecidableEq

def toolId : ToolId := terminalOffer .exec

structure Grant where
  owner : Owner
  tool : ToolId
  scope : Scope
  deriving DecidableEq

def grant (owner : Owner) (scope : Scope) : Grant := ⟨owner, toolId, scope⟩

def scopeFits (s : Scope) : Bool := match s.resource with
  | .path p => !p.isEmpty && Thread.fits 16384 p

structure Application where
  id : Nat
  grant : Grant
  reason : String
  deriving DecidableEq

inductive Decision where | approved | denied
  deriving DecidableEq

structure State where
  pending : List Application := []
  granted : List Grant := []
  audit : List (Application × Decision) := []
  next : Nat := 1
  history : Runtime.State := []
  adapterState : Nat := 0 -- running sandbox/process state is not written by review

/-- Trusted predicates are evaluated on the current host and Actor directory.
    The reviewer never supplies replacement scope, tool, owner or reason. -/
def admissible (live : Owner → Bool) (ceiling : Grant → Bool) (g : Grant) : Bool :=
  live g.owner && scopeFits g.scope && g.tool == toolId && ceiling g

def request (live : Owner → Bool) (ceiling : Grant → Bool) (s : State)
    (owner : Owner) (scope : Scope) (reason : String) : Option (State × Application) :=
  let g := grant owner scope
  if admissible live ceiling g && Thread.fits 4096 reason && s.next ≤ Thread.maxId then
    let a := ⟨s.next, g, reason⟩
    some ({s with pending := a :: s.pending, next := s.next + 1}, a)
  else none

/-- The Worker owner is obtained from the captured Actor turn. Permission
    arguments never choose a Session, Worker, tool revision, or execution mode. -/
noncomputable def requestFromTurn (foreground : Bool) (generation captured : Nat)
    (live : Owner → Bool) (ceiling : Grant → Bool) (s : State)
    (r : Request) (src : Turn) (scope : Scope) (reason : String) : Option (State × Application) := by
  classical
  exact if foreground && generation == captured && Runtime.online s.history then
    match r with
    | .root .. => none
    | .child .. => if Runtime.owns s.history src r ∧ Runtime.live s.history r then
        request live ceiling s ⟨r.core, src.actor⟩ scope reason
      else none
  else none

def review (live : Owner → Bool) (ceiling : Grant → Bool) (s : State)
    (id : Nat) (core : Actor) (allow : Bool) : State :=
  match s.pending.find? (fun a => a.id == id && a.grant.owner.session == core) with
  | none => s
  | some a =>
    let approved := allow && admissible live ceiling a.grant
    {s with
      pending := s.pending.filter (fun x => x.id != id || x.grant.owner.session != core)
      granted := if approved then a.grant :: s.granted else s.granted
      audit := (a, if approved then .approved else .denied) :: s.audit}

def permitted (live : Owner → Bool) (ceiling : Grant → Bool) (s : State) (needed : Grant) : Bool :=
  admissible live ceiling needed && s.granted.contains needed

/-- Both registration and issue consult the same exact authorization guard.
    No review transition enters the Actor ledger. -/
def authorize (live : Owner → Bool) (ceiling : Grant → Bool) (s : State) (needed : Grant)
    (actorAuthorized : Bool) : Bool := actorAuthorized && permitted live ceiling s needed

def reopen (s : State) : State := {s with adapterState := 0}

/-- Extra sandbox scopes for one Worker's next terminal launch: exactly its
    own grants that still pass the current live and host checks. -/
def launchScopes (live : Owner → Bool) (ceiling : Grant → Bool) (s : State) (owner : Owner) : List Scope :=
  (s.granted.filter fun g => g.owner == owner && admissible live ceiling g).map Grant.scope

theorem launchScopesOwned {live ceiling s owner scope}
    (h : scope ∈ launchScopes live ceiling s owner) :
    ∃ g ∈ s.granted, g.owner = owner ∧ admissible live ceiling g = true ∧ g.scope = scope := by
  obtain ⟨g, mem, rfl⟩ := List.mem_map.mp h
  obtain ⟨present, ok⟩ := List.mem_filter.mp mem
  simp only [Bool.and_eq_true, beq_iff_eq] at ok
  exact ⟨g, present, ok.1, ok.2, rfl⟩

structure Contract : Prop where
  requestExact : ∀ live ceiling s owner scope reason out a,
    request live ceiling s owner scope reason = some (out,a) →
    a.grant = grant owner scope ∧ a.reason = reason ∧ Thread.fits 4096 reason = true ∧
    out.history = s.history ∧ out.granted = s.granted
  reviewNoExecution : ∀ live ceiling s id core allow,
    let out := review live ceiling s id core allow
    out.history = s.history ∧ out.adapterState = s.adapterState
  approvedExact : ∀ live ceiling s id core allow,
    let out := review live ceiling s id core allow
    out.granted ≠ s.granted → ∃ a ∈ s.pending,
      a.id = id ∧ a.grant.owner.session = core ∧ allow = true ∧ admissible live ceiling a.grant = true ∧
      out.granted = a.grant :: s.granted
  issueIsolated : ∀ live cap s g actorOk, authorize live cap s g actorOk = true →
    actorOk = true ∧ admissible live cap g = true ∧ g ∈ s.granted
  durable : ∀ s, (reopen s).granted = s.granted ∧ (reopen s).pending = s.pending ∧ (reopen s).audit = s.audit

theorem verified : AgentPermission.Contract := by
  constructor
  · intro live cap s owner scope reason out a h
    dsimp [request] at h
    split at h <;> try contradiction
    rename_i ok
    cases h
    exact ⟨rfl, rfl, (Bool.and_eq_true_iff.mp (Bool.and_eq_true_iff.mp ok).1).2, rfl, rfl⟩
  · intro live ceiling s id core allow
    dsimp only
    unfold review; split <;> exact ⟨rfl,rfl⟩
  · intro live cap s id core allow
    dsimp only
    unfold review
    split <;> try (intro unchanged; exact False.elim (unchanged rfl))
    rename_i a h
    intro changed
    by_cases approved : (allow && admissible live cap a.grant) = true
    · have bound := List.find?_some (p := fun a : Application => a.id == id && a.grant.owner.session == core) h
      simp only [Bool.and_eq_true, beq_iff_eq] at bound approved
      exact ⟨a, List.mem_of_find?_eq_some h, bound.1, bound.2, approved.1, approved.2,
        by simp [approved.1, approved.2]⟩
    · simp [approved] at changed
  · intro live cap s g actorOk h
    simpa [authorize, permitted, Bool.and_eq_true, List.contains_iff_mem] using h
  · intro s; exact ⟨rfl,rfl,rfl⟩

theorem requestTurnBound {fg g captured live cap s r src scope reason out a}
    (h : requestFromTurn fg g captured live cap s r src scope reason = some (out,a)) :
    g = captured ∧ Runtime.owns s.history src r ∧ Runtime.live s.history r ∧
    a.grant.owner = ⟨r.core, src.actor⟩ := by
  classical
  unfold requestFromTurn at h
  split at h <;> try contradiction
  rename_i host
  have gen := beq_iff_eq.mp (Bool.and_eq_true_iff.mp (Bool.and_eq_true_iff.mp host).1).2
  cases r with
  | root => contradiction
  | child parent key =>
    by_cases owned : Runtime.owns s.history src (.child parent key) ∧ Runtime.live s.history (.child parent key)
    · simp only [owned] at h
      have bound := (verified.requestExact _ _ _ _ _ _ _ _ h).1
      exact ⟨gen, owned.1, owned.2, congrArg Grant.owner bound⟩
    · simp [owned] at h

end DL.AgentPermission
