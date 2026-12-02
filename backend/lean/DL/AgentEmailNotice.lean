import DL.AgentNoticeOutbox

namespace DL.AgentEmailNotice

open AgentRouting AgentNoticeOutbox

structure Binding where
  core : Actor
  sender : String
  recipient : String
  deriving DecidableEq

/-- Disabling a route removes its live credentials, not its durable address.
    Re-enabling cannot redirect already queued notices to another mailbox. -/
def acceptsBinding (stored : Option String) (proposed : String) : Bool :=
  stored.isNone || stored == some proposed

def routes (b : Binding) : Routes := fun core channel =>
  if b.core == core && channel == .email then some (.smtp b.core b.sender b.recipient) else none

structure Envelope where
  core : Actor
  sender : String
  recipient : String
  messageId : String
  deriving DecidableEq

structure Send where
  notice : Permit
  envelope : Envelope

/-- Outbox issuance and the selected SMTP envelope share the writer commit.
    Nothing in the model's notice can supply a header, address or Message-ID. -/
def stage (dir : Thread.Directory) (up : Bool) (s : Router) (b : Binding)
    (stored : Option String) (gen captured : Nat) (key : ActionKey) (id : String) : Option (Router × Send) := do
  if stored != some b.recipient || !Thread.fits 128 id then none else
  let (out, p) ← stageIssue dir up (routes b) s gen captured key
  if p.target == .smtp b.core b.sender b.recipient then
    some (out, ⟨p, ⟨b.core, b.sender, b.recipient, id⟩⟩)
  else none

abbrev Journal := ActionKey → Option Envelope

def install (s : Router) (old : Journal) (staged : Option (Router × Send)) (committed : Bool) :
    (Router × Journal) × Option Send :=
  if committed then staged.map (fun (out, send) =>
    ((out, Thread.put old send.notice.key (some send.envelope)), some send)) |>.getD ((s, old), none)
  else ((s, old), none)

/-- SMTP standard final positive completion after DATA is an acceptance by
    the relay, not delivery to the mailbox. The Message-ID is local; it is
    not a server-generated queue ID. No SMTP idempotency is assumed. -/
def confirms (s : Send) (stored : Option Envelope) (generation replyCode : Nat) : Bool :=
  stored == some s.envelope && generation == s.notice.fence && replyCode == 250

structure SmtpPort where
  finalDataReplyOnExchange : Send → Nat → Prop
  relayAccepted : Send → Prop

/-- Standard SMTP completion semantics, not an empirical interoperability
    hypothesis about delivery. There is deliberately no promise of mailbox delivery. -/
structure SmtpAssumptions (port : SmtpPort) : Prop where
  dataAccepted : ∀ send, port.finalDataReplyOnExchange send 250 → port.relayAccepted send

structure Contract : Prop where
  recipientCannotChange : ∀ old proposed, acceptsBinding (some old) proposed = true → old = proposed
  exactEnvelope : ∀ d up s b stored g c key id out send,
    stage d up s b stored g c key id = some (out, send) →
    stored = some b.recipient ∧ send.notice.key = key ∧ send.envelope = ⟨s.core, b.sender, b.recipient, id⟩ ∧
    send.notice.fence = g ∧ c = g ∧
    ∃ row ∈ s.outbox, row.key = key ∧ row.state = .pending ∧
      row.decision = .tell send.notice.kind .email send.notice.text
  issued : ∀ d up s b stored g c key id out send,
    stage d up s b stored g c key id = some (out, send) →
    ∀ row ∈ out.outbox, row.key = key → row.state = .issued ∧ row.issuedAt = some g
  noSendBeforeCommit : ∀ s old staged, install s old staged false = ((s, old), none)
  atomicEnvelope : ∀ s old next ok out journal send,
    install s old next ok = ((out, journal), some send) →
    ok = true ∧ next = some (out, send) ∧ journal send.notice.key = some send.envelope
  noReplay : ∀ d up s b stored g c key id,
    (∀ row ∈ s.outbox, row.key = key → row.state ≠ .pending) →
    stage d up (recover s) b stored g c key id = none
  unknownCannotReissue : ∀ d up s b stored g c key id,
    (∀ row ∈ s.outbox, row.key = key → row.state = .issued ∧ row.issuedAt = some g) →
    stage d up (ambiguous s key g) b stored g c key id = none
  exactReceipt : ∀ s stored g code, confirms s stored g code = true →
    stored = some s.envelope ∧ g = s.notice.fence ∧ code = 250

private theorem fromStage {d up s b stored g c key id out send}
    (h : stage d up s b stored g c key id = some (out, send)) :
    stored = some b.recipient ∧ stageIssue d up (routes b) s g c key = some (out, send.notice) ∧
    send.notice.target = .smtp b.core b.sender b.recipient ∧ send.envelope = ⟨b.core,b.sender,b.recipient,id⟩ := by
  unfold stage at h
  split at h <;> try contradiction
  rename_i no
  have current : stored = some b.recipient := by by_cases eq : stored = some b.recipient <;> simp_all
  cases issued : stageIssue d up (routes b) s g c key with
  | none => simp [issued] at h
  | some pair =>
    obtain ⟨next, p⟩ := pair
    simp only [issued, bind, Option.bind] at h
    split at h <;> try contradiction
    rename_i scope
    cases h
    exact ⟨current, rfl, beq_iff_eq.mp scope, rfl⟩

theorem verified : Contract := by
  constructor
  · intro old proposed h; simpa [acceptsBinding] using h
  · intro d up s b stored g c key id out send h
    obtain ⟨stored, staged, target, env⟩ := fromStage h
    obtain ⟨keyEq, fence, gen, core, ⟨pre,row,post,rows,rowKey,pending,decision,_⟩, _⟩ :=
      AgentNoticeOutbox.verified.issueOrdered _ _ _ _ _ _ _ _ _ staged
    have same : b.core = s.core := by simpa [target, Target.core] using core
    refine ⟨stored, keyEq, by rw [env, same], fence, gen, row, ?_, rowKey, pending, ?_⟩
    · rw [rows]; simp
    · simpa [target, Target.channel] using decision
  · intro d up s b stored g c key id out send h
    exact (AgentNoticeOutbox.verified.issueOrdered _ _ _ _ _ _ _ _ _ (fromStage h).2.1).2.2.2.2.2
  · intros; rfl
  · intro s old next ok out journal send h
    cases ok <;> cases next <;> simp_all [install, Prod.ext_iff]
    rw [← h.1.2, h.2]
    simp [Thread.put]
  · intro d up s b stored g c key id no
    have blocked := AgentNoticeOutbox.verified.restartNoResend d up (routes b) s g c key no
    simp [stage, blocked]
  · intro d up s b stored g c key id before
    cases issued : stage d up (ambiguous s key g) b stored g c key id with
    | none => rfl
    | some pair =>
      obtain ⟨out,send⟩ := pair
      have h := (fromStage issued).2.1
      obtain ⟨same,_,_,_,⟨pre,row,post,rows,rowKey,pending,_,_⟩,_⟩ :=
        AgentNoticeOutbox.verified.issueOrdered _ _ _ _ _ _ _ _ _ h
      have mem : row ∈ (ambiguous s key g).outbox := by rw [rows]; simp
      obtain ⟨r, hr, rfl⟩ := List.mem_map.mp mem
      have eq : r.key = key := by by_cases eq : r.key = key <;> simp_all [ambiguous, updateAction]
      obtain ⟨state, fence⟩ := before r hr eq
      simp [eq, state, fence] at pending
  · intro s stored g code h; simpa [confirms, Bool.and_eq_true, beq_iff_eq, and_assoc] using h

end DL.AgentEmailNotice
