import DL.AgentRouting

namespace DL.AgentInboundMail

open AgentRouting

def maxBodyBytes : Nat := 262144
def maxTextBytes : Nat := 16384
def maxIdBytes : Nat := 128
def passwordBytes : Nat := 64
def username : String := "dl"

structure Binding where
  connection : Nat
  core : Actor
  recipient : String
  deriving DecidableEq

def mailboxTopic (b : Binding) : String × String := ("postmark", b.recipient)

def sameMailbox (b : Binding) (core : Actor) (recipient : String) : Bool :=
  b.core == core && b.recipient == recipient

structure Scope where
  binding : Binding
  epoch : Nat
  deriving DecidableEq

structure Message where
  originalRecipient : String
  providerId : String
  textBody : String

def supportedMailbox (address : String) : Bool :=
  Thread.fits 254 address &&
  match address.splitOn "@" with
  | [localPart, domain] => !localPart.isEmpty && !domain.isEmpty &&
    address.toList.all (fun c => c.isAlphanum || ".-_+@".contains c)
  | _ => false

def qualifies (b : Binding) (m : Message) : Bool :=
  m.originalRecipient == b.recipient && Thread.fits maxIdBytes m.providerId &&
    m.providerId.toList.all (fun c => 33 ≤ c.toNat && c.toNat ≤ 126) &&
    Thread.fits maxTextBytes m.textBody

def authenticates (current supplied : Scope) (passwordMatches : Bool) : Bool :=
  passwordMatches && current == supplied

/-- No RFC Message-ID, From, To, HTML, or attachment supplies identity or
    authority. The parsed plain-text body is untrusted data, not a user turn. -/
def trigger (b : Binding) (m : Message) (thread : Thread.Id) : Trigger :=
  ⟨.mail b.connection, m.providerId, b.core, some thread, .email, m.textBody, [.thread thread], false⟩

def stage (current supplied : Scope) (matched active online committed : Bool)
    (policy : Policy) (directory : Thread.Directory) (router : Router) (threads : Thread.State)
    (message : Message) (thread : Thread.Id) (subs : Thread.Id → Bool) : Option (Router × Thread.State × Dispatch) :=
  if authenticates current supplied matched && active && online && committed && qualifies current.binding message &&
    current.binding.core == router.core then
    localIngress policy directory router threads (trigger current.binding message thread) subs
  else none

/-- The HTTPS endpoint and trusted proxy preserve Basic credentials and body
    confidentiality/integrity. A dedicated credential authenticates the
    configured Postmark stream, not the author of an individual email. -/
structure Port where
  acceptedWebhook : Nat → Prop
  configuredStreamDelivered : Nat → Prop

structure Assumptions (p : Port) : Prop where
  privateWebhook : ∀ id, p.acceptedWebhook id → p.configuredStreamDelivered id

structure Contract : Prop where
  fixedBinding : ∀ b core address, sameMailbox b core address = true → b.core = core ∧ b.recipient = address
  admitted : ∀ c s matched active online ok p d r ts m t subs out,
    stage c s matched active online ok p d r ts m t subs = some out →
      matched = true ∧ c = s ∧ active = true ∧ online = true ∧ ok = true ∧
      m.originalRecipient = c.binding.recipient ∧ r.core = c.binding.core
  staleQuiet : ∀ c s a active online ok p d r ts m t subs, c.epoch ≠ s.epoch →
    stage c s a active online ok p d r ts m t subs = none
  rollback : ∀ c s a active online p d r ts m t subs,
    stage c s a active online false p d r ts m t subs = none
  identity : ∀ b b' m m' t t', key (trigger b m t) = key (trigger b' m' t') ↔
    b.core = b'.core ∧ b.connection = b'.connection ∧ m.providerId = m'.providerId
  duplicateQuiet : ∀ b m t p r subs, key (trigger b m t) ∈ r.seen →
    ingest p r (trigger b m t) subs = (r,.ignored)
  noPreemption : ∀ b m t, priority (trigger b m t) = false ∧ (trigger b m t).changesGoal = false

theorem verified : Contract := by
  constructor
  · intros; simp_all [sameMailbox, Bool.and_eq_true, beq_iff_eq]
  · intro c s matched active online ok p d r ts m t subs out h
    unfold stage at h
    split at h <;> try contradiction
    rename_i checks
    simp only [authenticates, Bool.and_eq_true, beq_iff_eq] at checks
    obtain ⟨⟨⟨⟨⟨⟨matched, scope⟩, active⟩, online⟩, ok⟩, qualified⟩, core⟩ := checks
    simp only [qualifies, Bool.and_eq_true, beq_iff_eq] at qualified
    exact ⟨matched,scope,active,online,ok,qualified.1.1.1,core.symm⟩
  · intro c s a active online ok p d r ts m t subs stale
    have different : c ≠ s := fun eq => stale (congrArg Scope.epoch eq)
    simp [stage, authenticates, different]
  · intros; simp [stage]
  · intros; simp [key,trigger]
  · intros; simp_all [ingest]
  · intros; exact ⟨rfl,rfl⟩

end DL.AgentInboundMail
