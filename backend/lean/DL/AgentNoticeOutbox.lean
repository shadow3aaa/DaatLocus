import DL.AgentReadOutbox

namespace DL.AgentNoticeOutbox

open AgentRouting

inductive Target where
  | conversation (core : Actor)
  | ntfy (core : Actor) (endpoint topic : String)
  | smtp (core : Actor) (sender recipient : String)
  deriving DecidableEq

def Target.core : Target → Actor
  | .conversation core | .ntfy core .. | .smtp core .. => core

def Target.channel : Target → Channel
  | .conversation _ => .conversation
  | .ntfy .. => .im
  | .smtp .. => .email

def title : AgentRouting.Notice → String
  | .ready => "DL: Result ready"
  | .decision => "DL: Decision needed"
  | .blocked => "DL: Unable to complete"
  | .progress => "DL: Progress"

def allowed (target : Target) (kind : AgentRouting.Notice) (text : String) : Bool :=
  match target with
  | .conversation _ => !text.isEmpty
  | .ntfy .. | .smtp .. => proactive kind && Thread.fits 4096 text

structure Permit where
  key : ActionKey
  fence : Nat
  target : Target
  kind : AgentRouting.Notice
  text : String
  deriving DecidableEq

abbrev Routes := Actor → Channel → Option Target

def head (rows : List ActionRow) (core : Actor) := rows.find? (AgentReadOutbox.pendingFor core)

def stageIssue (dir : Thread.Directory) (online : Bool) (routes : Routes) (s : Router)
    (generation captured : Nat) (key : ActionKey) : Option (Router × Permit) :=
  if !Thread.mayWrite dir s.core || !online || key.core != s.core || generation != captured then none else
  match head s.outbox s.core with
  | none => none
  | some row =>
    if row.key != key || row.issuedAt.isSome then none else
    match row.decision with
    | .tell kind channel text =>
      match routes s.core channel with
      | none => none
      | some target =>
        if target.core != key.core || target.channel != channel || !allowed target kind text then none else
        some (updateAction s key (fun r => {r with state := .issued, issuedAt := some generation}),
          ⟨key, generation, target, kind, text⟩)
    | _ => none

/-- The permit is a one-shot, nonserializable handoff of the writer, never
    reconstructed from the ledger. SQLite failure exposes neither half. -/
def issueCommit (old : Router) (next : Option (Router × Permit)) (committed : Bool) : Router × Option Permit :=
  if committed then next.map (fun (s,p) => (s, some p)) |>.getD (old, none) else (old, none)

structure NtfyReply where
  id : String
  event : String
  topic : String
  title : String
  message : String

def validId (id : String) : Bool := Thread.fits 128 id && id.toList.all (fun c => c.isAlpha || c.isDigit)

def binds (p : Permit) (reply : NtfyReply) : Bool :=
  match p.target with
  | .conversation _ | .smtp .. => false
  | .ntfy _ _ topic => validId reply.id && reply.event == "message" && reply.topic == topic &&
      reply.title == title p.kind && reply.message == p.text

structure Port where
  responseOnExchange : Permit → NtfyReply → Prop
  accepted : Permit → String → Prop

/-- HTTP is HTTPS (or a trusted loopback server) with no redirects. The adapter
    takes an HTTP 200 JSON response from the very POST that consumed the permit.
    ntfy's returned ID refers to the accepted publication, not a read receipt
    or a guarantee of delivery to any subscriber. -/
structure NtfyAssumptions (remote : Port) : Prop where
  acceptance : ∀ p reply, remote.responseOnExchange p reply → binds p reply = true → remote.accepted p reply.id

def receipt (p : Permit) (reply : NtfyReply) : Option NoticeReceipt :=
  if binds p reply then some ⟨p.key, p.fence, true⟩ else none

def settle (foreground : Bool) (s : Router) (generation captured : Nat) (p : Permit)
    (reply : NtfyReply) : Option Router := do
  if !foreground || generation != captured || p.key.core != s.core then none else
  let r ← receipt p reply
  settleExternal s r (fun _ => true)

/-- In the local adapter the durable conversation row supplies its own
    authentic receipt, in the same transaction as settlement. Unlike a
    verified remote receipt it cannot be installed from an old permit. -/
def deliverLocal (foreground : Bool) (s : Router) (generation : Nat) (p : Permit) : Option (Router × Permit) := do
  if !foreground || p.fence != generation || p.target != .conversation s.core || p.key.core != s.core then none else
  let out ← settleExternal s ⟨p.key, p.fence, true⟩ (fun _ => true)
  pure (out, p)

def ambiguous (s : Router) (key : ActionKey) (fence : Nat) : Router :=
  updateAction s key (fun r => if r.state == .issued && r.issuedAt == some fence then {r with state := .unknown} else r)

structure Contract : Prop where
  issueOrdered : ∀ dir up routes s gen captured key out permit,
    stageIssue dir up routes s gen captured key = some (out, permit) →
    permit.key = key ∧ permit.fence = gen ∧ captured = gen ∧ permit.target.core = s.core ∧
    (∃ pre row post, s.outbox = pre ++ row :: post ∧ row.key = key ∧ row.state = .pending ∧
      row.decision = .tell permit.kind permit.target.channel permit.text ∧
      ∀ prior ∈ pre, AgentReadOutbox.pendingFor s.core prior = false) ∧
    (∀ row ∈ out.outbox, row.key = key → row.state = .issued ∧ row.issuedAt = some gen)
  commitBound : ∀ old next committed stored permit, issueCommit old next committed = (stored, some permit) →
    committed = true ∧ next = some (stored, permit)
  receiptBound : AgentRouting.Contract → ∀ remote, NtfyAssumptions remote →
    ∀ fg s gen captured p reply out, remote.responseOnExchange p reply → settle fg s gen captured p reply = some out →
    remote.accepted p reply.id ∧ gen = captured ∧
    (∃ row ∈ s.outbox, row.key = p.key ∧ row.issuedAt = some p.fence) ∧
    ∀ row ∈ out.outbox, row.key = p.key → row.state = .settled ∧ row.noticeResult = some true
  restartNoResend : ∀ dir up routes s gen captured key,
    (∀ row ∈ s.outbox, row.key = key → row.state ≠ .pending) →
    stageIssue dir up routes (recover s) gen captured key = none
  localFenced : ∀ fg s g p, p.fence ≠ g → deliverLocal fg s g p = none

theorem verified : AgentNoticeOutbox.Contract := by
  constructor
  · intro dir up routes s gen cap key out permit h
    unfold stageIssue at h
    split at h <;> try contradiction
    rename_i admitted
    have scope : key.core = s.core := by by_cases eq : key.core = s.core <;> simp_all
    have generation : cap = gen := by by_cases eq : gen = cap <;> simp_all
    cases found : head s.outbox s.core with
    | none => simp [found] at h
    | some row =>
      simp only [found] at h
      split at h <;> try contradiction
      rename_i bound
      have same : row.key = key := by by_cases eq : row.key = key <;> simp_all
      cases decision : row.decision <;> simp [decision] at h
      rename_i kind channel text
      cases route : routes s.core channel with
      | none => simp [route] at h
      | some target =>
        simp only [route] at h
        split at h <;> try contradiction
        rename_i eligible
        have channelOk : target.channel = channel := by by_cases eq : target.channel = channel <;> simp_all
        have targetOk : target.core = key.core := by by_cases eq : target.core = key.core <;> simp_all
        cases h
        obtain ⟨pre, post, ordered, pending, prior⟩ := AgentReadOutbox.first (AgentReadOutbox.pendingFor s.core) found
        simp [AgentReadOutbox.pendingFor, Bool.and_eq_true] at pending
        refine ⟨rfl, rfl, generation, targetOk.trans scope,
          ⟨pre, row, post, ordered, same, pending.2, by simpa [channelOk] using decision, prior⟩, ?_⟩
        intro after mem keyEq
        obtain ⟨before, _, rfl⟩ := List.mem_map.mp mem
        by_cases eq : before.key = key <;> simp_all
  · intro s next ok out p h
    cases ok <;> cases next <;> simp_all [issueCommit, Prod.ext_iff]
  · intro routing remote law fg s g c p reply out exchange h
    have same : g = c := by by_cases eq : g = c <;> simp_all [settle]
    by_cases valid : binds p reply = true
    · have receiptOk : settleExternal s ⟨p.key, p.fence, true⟩ (fun _ => true) = some out := by
        unfold settle at h
        split at h <;> simp_all [receipt]
      obtain ⟨found, settled⟩ := routing.externalReceiptBound _ _ _ _ receiptOk
      obtain ⟨row, mem, key, fence, _⟩ := found
      exact ⟨law.acceptance p reply exchange valid, same, ⟨row, mem, key, fence⟩, settled⟩
    · simp [settle, receipt, valid] at h
  · intro dir up routes s gen cap key absent
    cases eq : stageIssue dir up routes (recover s) gen cap key with
    | none => rfl
    | some pair =>
      obtain ⟨out, p⟩ := pair
      have found : ∃ r ∈ (recover s).outbox, r.key = key ∧ r.state = .pending := by
        unfold stageIssue at eq
        split at eq <;> try contradiction
        cases lookup : head (recover s).outbox (recover s).core with
        | none => simp [lookup] at eq
        | some row =>
          have same : row.key = key := by by_cases ne : row.key = key <;> simp_all
          have pending := List.find?_some (p := AgentReadOutbox.pendingFor (recover s).core) lookup
          exact ⟨row, List.mem_of_find?_eq_some lookup, same,
            (by simpa [AgentReadOutbox.pendingFor, Bool.and_eq_true] using (Bool.and_eq_true_iff.mp pending).2)⟩
      obtain ⟨r, mem, same, pending⟩ := found
      obtain ⟨before, present, rfl⟩ := List.mem_map.mp mem
      have keyEq : before.key = key := by cases state : before.state <;> simpa [recoverAction, state] using same
      have no := absent before present keyEq
      cases state : before.state <;> simp_all [recoverAction]
  · intro fg s g p no; simp [deliverLocal, no]

/-- Restart after the issue transaction is enough to suppress another permit,
    even when the sender died before obtaining any acknowledgement. -/
theorem committedIssueCannotReplay {dir up routes s gen captured key stored p ok}
    (h : issueCommit s (stageIssue dir up routes s gen captured key) ok = (stored, some p))
    (nextGeneration : Nat) :
    stageIssue dir up routes (recover stored) nextGeneration nextGeneration key = none := by
  have issued := (verified.commitBound _ _ _ _ _ h).2
  obtain ⟨_, _, _, _, _, rows⟩ := verified.issueOrdered _ _ _ _ _ _ _ _ _ issued
  apply verified.restartNoResend
  intro row member keyEq
  rw [(rows row member keyEq).1]
  decide

end DL.AgentNoticeOutbox
