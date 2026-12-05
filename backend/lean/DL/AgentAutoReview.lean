import DL.AgentPermission

namespace DL.AgentAutoReview

open AgentPermission

abbrev Key := Actor × Nat

def Application.key (a : Application) : Key := (a.grant.owner.session, a.id)

def pending (s : AgentPermission.State) (key : Key) : Option Application :=
  s.pending.find? fun a => a.id == key.2 && a.grant.owner.session == key.1

inductive Advice where | approve | deny | defer
  deriving DecidableEq

structure Lease where
  original : Application
  generation : Nat
  nonce : Nat
  deriving DecidableEq

structure Ticket extends Lease where
  deadline : Nat

def policyEnabled (override : Option Bool) : Bool := override.getD true

structure State where
  ledger : AgentPermission.State
  enabled : Actor → Bool := fun _ => policyEnabled none
  claims : Key → Option Lease := fun _ => none
  deferred : Key → Bool := fun _ => false
  next : Nat := 1

def lifetimeMs : Nat := 25000
def requestTimeoutMs : Nat := 20000

def claim (s : State) (foreground online active configured : Bool)
    (generation now : Nat) (key : Key) : Option (State × Ticket) := do
  let a ← pending s.ledger key
  if foreground && online && active && configured && s.enabled key.1 &&
      (s.claims key).isNone && !s.deferred key && s.next ≤ Thread.maxId then
    let lease := ⟨a, generation, s.next⟩
    some ({s with claims := Thread.put s.claims key (some lease), next := s.next + 1},
      ⟨lease, now + lifetimeMs⟩)
  else none

def current (s : State) (foreground : Bool) (generation : Nat) (t : Ticket) : Bool :=
  foreground && t.generation == generation && s.claims (Application.key t.original) == some t.toLease &&
    pending s.ledger (Application.key t.original) == some t.original

/-- No tool arguments or identity are decoded from the response. Approval
    additionally needs the current, trusted directory and host ceiling. An
    unavailable session/target, bad response or timeout leaves a manual row. -/
def effective (s : State) (online active : Bool) (live : AgentTool.Owner → Bool)
    (ceiling : Grant → Bool) (now : Nat) (t : Ticket) (hint : Advice) : Advice :=
  if online && active && s.enabled t.original.grant.owner.session &&
      admissible live ceiling t.original.grant && now < t.deadline then hint else .defer

def stage (s : State) (foreground online active : Bool) (generation now : Nat)
    (live : AgentTool.Owner → Bool) (ceiling : Grant → Bool) (t : Ticket) (hint : Advice) : Option State :=
  if !current s foreground generation t then none else
  let key := Application.key t.original
  let out := {s with claims := Thread.put s.claims key none}
  match effective s online active live ceiling now t hint with
  | .defer => some {out with deferred := Thread.put s.deferred key true}
  | .approve => some {out with ledger := review live ceiling s.ledger key.2 key.1 true}
  | .deny => some {out with ledger := review live ceiling s.ledger key.2 key.1 false}

def recover (s : State) : State := {s with claims := fun _ => none}

/-- The durable writer clears the matching lease along with manual settlement,
    Worker deletion, or a change to the Session's review mode. This
    projection describes the lease invalidation, not the other ledger writes. -/
def fence (s : State) (key : Key) : State := {s with claims := Thread.put s.claims key none}

def setEnabled (s : State) (core : Actor) (enabled : Bool) : State :=
  if s.enabled core == enabled then s else
  {s with
    enabled := fun c => if c == core then enabled else s.enabled c
    claims := fun key => (s.claims key).filter fun l =>
      !(l.original.grant.owner.session == core)}

/-- A read-only Provider exchange offers no tools. The external transport
    must associate the returned body with its own request, without deriving
    a local ticket from Provider fields. No claim is made about advice quality. -/
structure ProviderPort where
  payload : Type
  sent : Ticket → Prop
  receivedFor : Ticket → payload → Prop
  fromExchange : Ticket → payload → Prop

structure ProviderAssumptions (p : ProviderPort) : Prop where
  correlation : ∀ t body, p.receivedFor t body → p.sent t ∧ p.fromExchange t body

def commit (s : State) (staged : Option State) (committed : Bool) : State :=
  if committed then staged.getD s else s

/-- Only the SQLite visibility relation is external. Eligibility and all
    review decisions are computed before this boundary. -/
structure Journal where
  observed : State → State → Bool → State → Prop

structure SQLiteAssumptions (j : Journal) : Prop where
  visibility : ∀ old staged ok visible,
    j.observed old staged ok visible → visible = commit old (some staged) ok

structure Contract : Prop where
  defaultPolicy : policyEnabled none = true
  manualOnly : ∀ s fg up active cfg gen now key,
    s.enabled key.1 = policyEnabled (some false) →
    claim s fg up active cfg gen now key = none
  claimExact : ∀ s fg up active cfg gen now key out t,
    claim s fg up active cfg gen now key = some (out, t) →
    pending s.ledger key = some t.original ∧ Application.key t.original = key ∧ t.generation = gen ∧
    t.deadline = now + lifetimeMs ∧ out.claims key = some t.toLease ∧ out.ledger = s.ledger
  stale : ∀ s fg up active gen now live cap t hint,
    (fg = false ∨ t.generation ≠ gen ∨ s.claims (Application.key t.original) ≠ some t.toLease ∨
      pending s.ledger (Application.key t.original) ≠ some t.original) →
    stage s fg up active gen now live cap t hint = none
  restarted : ∀ s fg up active gen now live cap t hint,
    stage (recover s) fg up active gen now live cap t hint = none
  fenced : ∀ s fg up active gen now live cap t hint,
    stage (fence s (Application.key t.original)) fg up active gen now live cap t hint = none
  exactSettlement : ∀ s fg up active gen now live cap t hint out,
    stage s fg up active gen now live cap t hint = some out →
    out.ledger.history = s.ledger.history ∧ out.ledger.adapterState = s.ledger.adapterState ∧
    out.claims (Application.key t.original) = none ∧
    commit s (some out) false = s ∧ commit s (some out) true = out ∧
    (now ≥ t.deadline → out.ledger = s.ledger) ∧
    (∀ grant ∈ out.ledger.granted, grant ∈ s.ledger.granted ∨
      (grant = t.original.grant ∧ hint = .approve ∧
        s.enabled t.original.grant.owner.session = true ∧
        live grant.owner = true ∧ cap grant = true)) ∧
    (out.ledger.audit = s.ledger.audit ∨ ∃ decision,
      out.ledger.audit = (t.original, decision) :: s.ledger.audit ∧
      pending out.ledger (Application.key t.original) = none)

private theorem keyOfPending {s key a} (h : pending s key = some a) : Application.key a = key := by
  have p := List.find?_some (p := fun a : Application => a.id == key.2 && a.grant.owner.session == key.1) h
  simp only [Bool.and_eq_true, beq_iff_eq] at p
  exact Prod.ext p.2 p.1

private theorem consumed (s : AgentPermission.State) (a : Application) (allow : Bool)
    (live : AgentTool.Owner → Bool) (cap : Grant → Bool)
    (h : pending s (Application.key a) = some a) :
    pending (review live cap s a.id a.grant.owner.session allow) (Application.key a) = none := by
  have found := h
  simp only [pending, Application.key] at found
  simp only [review, found, pending, Application.key]
  cases x : (s.pending.filter (fun x => x.id != a.id || x.grant.owner.session != a.grant.owner.session)).find?
      (fun x => x.id == a.id && x.grant.owner.session == a.grant.owner.session) with
  | none => rfl
  | some b =>
    have matchKey := List.find?_some (p := fun x : Application => x.id == a.id && x.grant.owner.session == a.grant.owner.session) x
    have otherKey := (List.mem_filter.mp (List.mem_of_find?_eq_some x)).2
    simp at matchKey
    simp [matchKey.1, matchKey.2] at otherKey

theorem verified : AgentAutoReview.Contract := by
  constructor
  · rfl
  · intro s fg up active cfg gen now key disabled
    cases found : pending s.ledger key <;> simp [claim, found, disabled, policyEnabled]
  · intro s fg up active cfg gen now key out t h
    cases found : pending s.ledger key with
    | none => simp [claim, found] at h
    | some a =>
      simp [claim, found] at h
      obtain ⟨_, rfl, rfl⟩ := h
      exact ⟨rfl, keyOfPending found, rfl, rfl, by simp [Thread.put], rfl⟩
  · intro s fg up active gen now live cap t hint no
    rcases no with no | no | no | no <;> simp [stage, current, no]
  · intros; simp [stage, current, recover]
  · intros; simp [stage, current, fence, Thread.put]
  · intro s fg up active gen now live cap t hint out h
    unfold stage at h
    split at h <;> try contradiction
    rename_i yes
    have found : pending s.ledger (Application.key t.original) = some t.original := by
      simpa [current, Bool.and_eq_true] using (Bool.and_eq_true_iff.mp (by simpa using yes : current s fg gen t = true)).2
    have lookup := found
    simp only [pending, Application.key] at lookup
    cases decision : effective s up active live cap now t hint <;> simp only [decision, Option.some.injEq] at h
    all_goals subst out
    case defer =>
      exact ⟨rfl, rfl, by simp [Thread.put], rfl, rfl, fun _ => rfl, fun _ mem => .inl mem, .inl rfl⟩
    all_goals
      have timely : now < t.deadline := by
        by_cases late : now ≥ t.deadline
        · simp [effective, Nat.not_lt_of_ge late] at decision
        · omega
      refine ⟨?_, ?_, by simp [Thread.put], rfl, rfl, fun late => False.elim (Nat.not_le_of_gt timely late), ?_, .inr ?_⟩
      · simp [review, lookup, Application.key]
      · simp [review, lookup, Application.key]
      · intro g mem
        first
        | exact .inl (by simpa [review, lookup, Application.key] using mem)
        | have checks : hint = .approve ∧
              s.enabled t.original.grant.owner.session = true ∧
              admissible live cap t.original.grant = true := by
            unfold effective at decision
            split at decision <;> try contradiction
            rename_i guard
            simp only [Bool.and_eq_true, decide_eq_true_eq] at guard
            exact ⟨decision, guard.1.1.2, guard.1.2⟩
          simp [review, lookup, Application.key, checks.2.2] at mem
          rcases mem with rfl | old
          · have allowed := checks.2.2
            simp only [admissible, Bool.and_eq_true] at allowed
            exact .inr ⟨rfl, checks.1, checks.2.1, allowed.1.1.1, allowed.2⟩
          · exact .inl old
      · first
        | exact ⟨.denied, by simp [review, lookup, Application.key], consumed s.ledger t.original false live cap found⟩
        | exact ⟨if admissible live cap t.original.grant then .approved else .denied,
            by simp [review, lookup, Application.key], consumed s.ledger t.original true live cap found⟩

theorem ruleChangeFences {s core enabled} {t : Ticket} (changed : s.enabled core ≠ enabled)
    (sameCore : t.original.grant.owner.session = core) :
    (setEnabled s core enabled).claims (Application.key t.original) ≠ some t.toLease := by
  cases previous : s.claims (Application.key t.original) with
  | none => simp [setEnabled, changed, previous]
  | some l =>
    by_cases same : l = t.toLease
    · subst l; simp [setEnabled, changed, previous, sameCore]
    · simp [setEnabled, changed, previous, same]

theorem observedSettlement {j : Journal} (laws : SQLiteAssumptions j) {s staged ok visible}
    (h : j.observed s staged ok visible) :
    (ok = false → visible = s) ∧ (ok = true → visible = staged) := by
  rw [laws.visibility _ _ _ _ h]
  constructor <;> intro status <;> simp [commit, status]

end DL.AgentAutoReview
