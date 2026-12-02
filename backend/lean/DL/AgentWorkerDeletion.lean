import DL.AgentPermission
import DL.AgentMailbox

namespace DL.AgentWorkerDeletion

open AgentTool (Owner)

/-- Authority is projected from the Actor history and the durable tombstone
    table. History and the highest allocated Actor ID are never erased. -/
structure State where
  directory : Thread.Directory
  history : Runtime.State
  retired : Actor → Option Actor
  highest : Nat
  reviews : AgentPermission.State
  mailbox : AgentMailbox.State

def workerCore (s : State) (w : Actor) : Option Actor :=
  if (s.retired w).isSome then none else s.directory.workerCore w

def member (s : State) (o : Owner) : Bool := workerCore s o.worker == some o.session

def fresh (s : State) (w : Actor) : Prop := s.highest < w.id ∧ s.retired w = none

/-- Cancel only live tasks assigned to the retired Worker, releasing its
    captured Actor turn. The durable history still identifies all old calls.
    The Rust writer enumerates those tasks in Request order. -/
inductive Cleanup (dev : Runtime.Device) (o : Owner) : Runtime.State → Runtime.State → Prop where
  | done : Cleanup dev o h h
  | cancel : r.core = o.session → Runtime.assigned h r = some o.worker →
      Runtime.Guard dev h (.cancelIntent r) → Runtime.Guard dev (.cancelIntent r :: h) (.cancel r) →
      Cleanup dev o (.cancel r :: .cancelIntent r :: h) out → Cleanup dev o h out
  | release (src : Turn) : src.actor = o.worker → Runtime.Guard dev h (.endTurn src) →
      Cleanup dev o (.endTurn src :: h) out → Cleanup dev o h out

def clearedMailbox (m : AgentMailbox.State) (o : Owner) : AgentMailbox.State :=
  let slot := (o.session, o.worker)
  let belongs := fun sub : Thread.Subscription => (sub.1.1, sub.2) == slot
  { m with
    threads := { m.threads with
      subscriptions := fun sub => !belongs sub && m.threads.subscriptions sub
      pending := fun key => !belongs key.1 && m.threads.pending key }
    claims := Thread.put m.claims slot none
    receipts := fun t => if t.slot = slot then none else m.receipts t }

def apply (s : State) (o : Owner) (after : Runtime.State) : State :=
  {s with
    history := after
    retired := Thread.put s.retired o.worker (some o.session)
    reviews := { s.reviews with
      history := after
      granted := s.reviews.granted.filter fun g => g.owner != o
      pending := s.reviews.pending.filter fun a => a.grant.owner != o
      audit := s.reviews.audit.filter fun a => a.1.grant.owner != o }
    mailbox := clearedMailbox s.mailbox o }

inductive Stage (dev : Runtime.Device) (s : State) (o : Owner) : State → Prop where
  | delete : Thread.mayWrite s.directory o.session = true → Runtime.online s.history →
    member s o = true → o.worker.id ≤ s.highest → Cleanup dev o s.history after →
    (∀ r, r.core = o.session → Runtime.assigned after r = some o.worker → ¬ Runtime.live after r) →
    Runtime.active after o.worker = none → Stage dev s o (apply s o after)

/-- All grants, requests, mailbox subscriptions/deliveries/claims/receipts,
    tombstone, cancellation facts and feed index publish together. SQLite's
    single-writer transaction provides visibility; restart reuses the saved
    tombstone and reconstructs authority from that projection. No receipt for
    an already sent effect is synthesized by deletion. -/
def commit (old staged : State) (ok : Bool) : State := if ok then staged else old

structure SQLitePort where
  observed : State → State → Bool → State → Prop

structure SQLiteAssumptions (p : SQLitePort) : Prop where
  visibility : ∀ old staged committed visible,
    p.observed old staged committed visible → visible = commit old staged committed

def callback (s : State) (o : Owner) (generation captured : Nat) (actorGuard : Bool) : Bool :=
  member s o && generation == captured && actorGuard

def canIssue (s : State) (cap : AgentPermission.Grant → Bool) (g : AgentPermission.Grant)
    (actorGuard : Bool) : Bool := AgentPermission.authorize (member s) cap s.reviews g actorGuard

theorem cleanupReach {dev o before after} (h : Cleanup dev o before after)
    (ready : Reach (Runtime.model dev) before) : Reach (Runtime.model dev) after := by
  induction h with
  | done => exact ready
  | cancel _ _ intent cancel _ ih => exact ih (.next (.next ready ⟨intent, rfl⟩) ⟨cancel, rfl⟩)
  | release src _ release _ ih => exact ih (.next ready ⟨release, rfl⟩)

structure Contract : Prop where
  deletion : ∀ dev s o out, Stage dev s o out →
    commit s out false = s ∧ commit s out true = out ∧
    (∀ g ∈ out.reviews.granted, g.owner ≠ o) ∧
    (∀ a ∈ out.reviews.pending, a.grant.owner ≠ o) ∧
    (∀ a ∈ out.reviews.audit, a.1.grant.owner ≠ o) ∧
    out.mailbox.claims (o.session, o.worker) = none ∧
    (∀ thread msg, out.mailbox.threads.pending (((o.session, thread), o.worker), msg) = false) ∧
    (∀ t : AgentMailbox.Target, t.slot = (o.session, o.worker) → out.mailbox.receipts t = none) ∧
    (∀ r, r.core = o.session → Runtime.assigned out.history r = some o.worker → ¬ Runtime.live out.history r) ∧
    Runtime.active out.history o.worker = none ∧
    (∀ gen captured actorGuard, callback out o gen captured actorGuard = false) ∧
    (∀ cap g actorGuard, g.owner = o → canIssue out cap g actorGuard = false) ∧ ¬ fresh out o.worker
  unrelated : ∀ dev s o out, Stage dev s o out →
    ∀ other, other.worker ≠ o.worker → member out other = member s other
  restoredFence : ∀ s o, s.retired o.worker = some o.session →
    ∀ gen captured guard, callback s o gen captured guard = false
  mailboxFenced : ∀ dev s o out, Stage dev s o out → ∀ d g now up t value,
    t.target.slot = (o.session, o.worker) →
    AgentMailbox.stage d out.mailbox g now up t value = none

theorem verified : Contract := by
  constructor
  · intro dev s o out h
    cases h with
    | delete _ _ _ bound _ cancelled released =>
      refine ⟨rfl, rfl, ?_, ?_, ?_, ?_, ?_, ?_, cancelled, released, ?_, ?_, ?_⟩
      · intro g mem; simpa [apply] using (List.mem_filter.mp mem).2
      · intro a mem; simpa [apply] using (List.mem_filter.mp mem).2
      · intro a mem; simpa [apply] using (List.mem_filter.mp mem).2
      · simp [apply, clearedMailbox, Thread.put]
      · intro thread msg; simp [apply, clearedMailbox]
      · intro t same; simp [apply, clearedMailbox, same]
      · intros; simp [callback, member, workerCore, apply, Thread.put]
      · intro cap g guard own
        simp [canIssue, AgentPermission.authorize, AgentPermission.permitted, AgentPermission.admissible,
          own, member, workerCore, apply, Thread.put]
      · simp [fresh, apply, Thread.put]
  · intro dev s o out h other ne
    cases h
    simp [member, workerCore, apply, Thread.put, ne]
  · intro s o retired gen captured guard
    simp [callback, member, workerCore, retired]
  · intro dev s o out deleted d g now up t value same
    cases deleted
    apply AgentMailbox.verified.stale
    exact .inr (by simp [apply, clearedMailbox, same, Thread.put])

theorem observedDeletion {p : SQLitePort} (laws : SQLiteAssumptions p) {dev s o out visible ok}
    (planned : Stage dev s o out) (seen : p.observed s out ok visible) :
    (ok = false → visible = s) ∧
    (ok = true → ∀ g old actorGuard, callback visible o g old actorGuard = false) := by
  rw [laws.visibility _ _ _ _ seen]
  constructor
  · intro failed; simp [commit, failed]
  · intro success; cases planned; simp [commit, success, callback, member, workerCore, apply, Thread.put]

end DL.AgentWorkerDeletion
