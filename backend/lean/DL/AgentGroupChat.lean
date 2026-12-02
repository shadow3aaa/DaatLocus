import DL.AgentRouting
import Std.Data.String.ToNat

namespace DL.AgentGroupChat

open AgentRouting

def maxBodyBytes : Nat := 65536
def maxTextBytes : Nat := 16384
def tokenHexBytes : Nat := 64

def validChat (chat : Int) : Bool := chat < 0

structure Binding where
  id : Nat
  core : Actor
  chat : Int
  deriving DecidableEq

/-- Reprovisioning a group rotates its credential, never its identity or
    Session. The ledger uniquely indexes both the chat and allocated ID. -/
def sameGroup (b : Binding) (core : Actor) (chat : Int) : Bool :=
  b.core == core && b.chat == chat

def groupTopic (b : Binding) : String × String := ("telegram", toString b.chat)

structure Scope where
  binding : Binding
  epoch : Nat
  deriving DecidableEq

inductive Kind where | group | supergroup | other
  deriving DecidableEq

structure Message where
  chat : Int
  kind : Kind
  id : Nat
  attributedHuman : Bool
  text : String

def authorizes (current : Scope) (scheduled : Scope) (tokenMatches : Bool) : Bool :=
  tokenMatches && current == scheduled

def qualifies (b : Binding) (m : Message) : Bool :=
  m.chat == b.chat && (m.kind == .group || m.kind == .supergroup) &&
  m.id > 0 && m.id ≤ Thread.maxId && m.attributedHuman && Thread.fits maxTextBytes m.text

/-- The wire contributes only data. It cannot name a Session or choose an
    admission policy, Thread, or priority. The Thread is resolved in the writer. -/
def normalize (b : Binding) (m : Message) (thread : Thread.Id) : Trigger :=
  ⟨.chat b.id, toString m.id, b.core, some thread, .im, m.text, [.thread thread], false⟩

def stage (current captured : Scope) (validToken active online committed : Bool)
    (p : Policy) (d : Thread.Directory) (r : Router) (ts : Thread.State)
    (m : Message) (thread : Thread.Id) (subs : Thread.Id → Bool) : Option (Router × Thread.State × Dispatch) :=
  if authorizes current captured validToken && active && online && committed && qualifies current.binding m &&
      current.binding.core == r.core then
    localIngress p d r ts (normalize current.binding m thread) subs
  else none

/-- `secret_token` is a bearer header, not a signature on the JSON. The
    configured TLS endpoint/forwarder must keep it confidential and preserve
    the header and body. The Bot API supplies chat-local message IDs. -/
structure Port where
  acceptedBearer : Nat → Prop
  genuineDelivery : Nat → Prop

structure Assumptions (p : Port) : Prop where
  privateWebhook : ∀ delivery, p.acceptedBearer delivery → p.genuineDelivery delivery

structure Contract : Prop where
  fixedBinding : ∀ b core chat, sameGroup b core chat = true → b.core = core ∧ b.chat = chat
  authenticated : ∀ c s token active online ok p d r ts m thread subs out,
    stage c s token active online ok p d r ts m thread subs = some out →
      token = true ∧ s = c ∧ m.chat = c.binding.chat ∧ r.core = c.binding.core ∧
      active = true ∧ online = true ∧ ok = true
  rollback : ∀ c s a active online p d r ts m thread subs,
    stage c s a active online false p d r ts m thread subs = none
  staleEpochQuiet : ∀ c s a active online ok p d r ts m thread subs,
    c.epoch ≠ s.epoch → stage c s a active online ok p d r ts m thread subs = none
  stableKey : ∀ b b' m m' t t', key (normalize b m t) = key (normalize b' m' t') ↔
    b.core = b'.core ∧ b.id = b'.id ∧ m.id = m'.id
  duplicateQuiet : ∀ b m t p r subs, key (normalize b m t) ∈ r.seen →
    ingest p r (normalize b m t) subs = (r,.ignored)
  noPreemption : ∀ b m t, priority (normalize b m t) = false ∧ (normalize b m t).changesGoal = false

theorem verified : Contract := by
  constructor
  · intros; simp_all [sameGroup, Bool.and_eq_true, beq_iff_eq]
  · intro c s token active online ok p d r ts m t subs out h
    unfold stage at h
    split at h <;> try contradiction
    rename_i checks
    simp only [authorizes, Bool.and_eq_true, beq_iff_eq] at checks
    obtain ⟨⟨⟨⟨⟨⟨token, scope⟩, active⟩, online⟩, ok⟩, valid⟩, core⟩ := checks
    simp only [qualifies, Bool.and_eq_true, beq_iff_eq] at valid
    exact ⟨token,scope.symm,valid.1.1.1.1.1,core.symm,active,online,ok⟩
  · intros; simp [stage]
  · intro c s a active online ok p d r ts m thread subs stale
    have different : c ≠ s := fun same => stale (congrArg Scope.epoch same)
    simp [stage, authorizes, different]
  · intros; simp [key,normalize,Nat.repr_inj]
  · intros; simp_all [ingest]
  · intros; exact ⟨rfl,rfl⟩

end DL.AgentGroupChat
