import DL.AgentNoticeOutbox

namespace DL.AgentPullComment

open AgentRouting

structure Target where
  core : Actor
  connection : Nat
  pull : AgentGithub.Pull
  object : Nat
  deriving DecidableEq

inductive Operation where | postComment
  deriving DecidableEq

structure Grant where
  key : ActionKey
  target : Target
  kind : AgentRouting.Notice
  text : String
  operation : Operation := .postComment
  version : Nat := 1
  deriving DecidableEq

def exact (g : Grant) (row : ActionRow) : Bool :=
  g.key == row.key && g.target.core == row.key.core && g.version == 1 &&
    row.decision == .tell g.kind .pullComment g.text && proactive g.kind && Thread.fits 4096 g.text

/-- The host reviews one pending outbox row; review does not change its state
    or mint a permit. The approved bytes and target cannot be replaced. -/
def approve (head : Option ActionRow) (old : Option Grant) (g : Grant) : Option Grant := do
  let row ← head
  if !old.isSome && row.state == .pending && row.issuedAt.isNone && exact g row then some g else none

structure Permit where
  grant : Grant
  fence : Nat
  issueUrl : String

/-- Preparing a numeric route is a read. The preflight observes an exact PR
    target and returns the issue URL only for checking the POST response. -/
def issue (head : Option ActionRow) (approved : Option Grant) (request : Grant)
    (observed : Target) (issueUrl : String) (live explicit sameBinding committed : Bool)
    (generation captured : Nat) : Option (ActionRow × Permit) := do
  let row ← head
  if live && explicit && sameBinding && committed && generation == captured &&
      approved == some request && observed == request.target && !issueUrl.isEmpty &&
      row.state == .pending && row.issuedAt.isNone && exact request row then
    some ({row with state := .issued, issuedAt := some generation}, ⟨request, generation, issueUrl⟩)
  else none

structure Reply where
  status : Nat
  id : Nat
  issueUrl : String
  body : String

def accepts (p : Permit) (r : Reply) : Bool :=
  r.status == 201 && r.id > 0 && r.issueUrl == p.issueUrl && r.body == p.grant.text

def confirms (row : ActionRow) (approved : Option Grant) (p : Permit) (r : Reply) : Bool :=
  (row.state == .issued || row.state == .unknown) && row.issuedAt == some p.fence &&
    approved == some p.grant && exact p.grant row && accepts p r

def unconfirmed (row : ActionRow) (key : ActionKey) (fence : Nat) : ActionRow :=
  if row.key == key && row.issuedAt == some fence && row.state == .issued then
    { row with state := .unknown }
  else row

/-- On the configured TLS exchange, POST to the stable numeric repository
    and PR number refers to the same PR as GET. A matching 201 identifies its
    created comment, not a user read receipt. No assumption of idempotency. -/
structure Port where
  preflight : Target → String → Prop
  responseOnExchange : Permit → Reply → Prop
  created : Target → Nat → String → Prop

structure GitHubAssumptions (port : Port) : Prop where
  numericReceipt : ∀ p r, port.preflight p.grant.target p.issueUrl → port.responseOnExchange p r →
    accepts p r = true → port.created p.grant.target r.id p.grant.text

structure Contract : Prop where
  approvalExact : ∀ row old g stored,
    approve (some row) old g = some stored →
    old = none ∧ stored = g ∧ row.state = .pending ∧ row.issuedAt = none ∧ exact g row = true
  exactIssue : ∀ head approved request observed url live explicit binding ok g captured out p,
    issue head approved request observed url live explicit binding ok g captured = some (out, p) →
    live = true ∧ explicit = true ∧ binding = true ∧ ok = true ∧ g = captured ∧
    approved = some request ∧ observed = request.target ∧ p.grant = request ∧ p.fence = g ∧
    ∃ row, head = some row ∧ row.state = .pending ∧ row.issuedAt = none ∧
      request.key = row.key ∧ request.target.core = row.key.core ∧ request.version = 1 ∧
      row.decision = .tell request.kind .pullComment request.text ∧
      out = {row with state := .issued, issuedAt := some g}
  noReplay : ∀ row approved request observed url live explicit binding ok g captured,
    row.state ≠ .pending → issue (some row) approved request observed url live explicit binding ok g captured = none
  recoveredNoReplay : ∀ row approved request observed url live explicit binding ok g captured,
    row.state = .issued → issue (some (recoverAction row)) approved request observed url live explicit binding ok g captured = none
  exactReceipt : ∀ row approved p r, confirms row approved p r = true →
    row.issuedAt = some p.fence ∧ approved = some p.grant ∧
    r.status = 201 ∧ r.id > 0 ∧ r.issueUrl = p.issueUrl ∧ r.body = p.grant.text
  missingReceiptUnknown : ∀ row key fence,
    row.key = key → row.issuedAt = some fence → row.state = .issued →
    (unconfirmed row key fence).state = .unknown ∧ (unconfirmed row key fence).issuedAt = some fence

theorem verified : Contract := by
  constructor
  · intro row old g stored h
    simp only [approve, bind, Option.bind] at h
    split at h <;> try contradiction
    rename_i yes
    cases h
    simp only [Bool.and_eq_true, beq_iff_eq, Bool.not_eq_eq_eq_not, Bool.not_true] at yes
    exact ⟨by cases old <;> simp_all, rfl, yes.1.1.2, Option.isNone_iff_eq_none.mp yes.1.2, yes.2⟩
  · intro h a req obs url live explicit b ok g c out p success
    cases hh : h with
    | none => simp [issue, hh] at success
    | some row =>
      simp only [issue, hh, bind, Option.bind] at success
      split at success <;> try contradiction
      rename_i guard
      cases success
      simp only [exact, Bool.and_eq_true, beq_iff_eq] at guard
      obtain ⟨⟨⟨⟨⟨⟨⟨⟨⟨⟨live, explicit⟩, binding⟩, ok⟩, generation⟩, approved⟩, observed⟩, _⟩, pending⟩, unsent⟩, scope⟩ := guard
      obtain ⟨⟨⟨⟨⟨key, core⟩, version⟩, decision⟩, _⟩, _⟩ := scope
      exact ⟨live, explicit, binding, ok, generation, approved, observed, rfl, rfl,
        row, rfl, pending, Option.isNone_iff_eq_none.mp unsent, key, core, version, decision, rfl⟩
  · intros; simp_all [issue]
  · intros; simp_all [issue, recoverAction]
  · intro row approved p r h
    simp only [confirms, accepts, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at h
    exact ⟨h.1.1.1.2, h.1.1.2, h.2.1.1.1, h.2.1.1.2, h.2.1.2, h.2.2⟩
  · intros; simp_all [unconfirmed]

end DL.AgentPullComment
