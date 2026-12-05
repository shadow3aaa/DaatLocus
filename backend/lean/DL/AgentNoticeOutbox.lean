import DL.AgentReadOutbox

namespace DL.AgentNoticeOutbox

open AgentRouting

inductive Target where
  | conversation (core : Actor)
  deriving DecidableEq

def Target.core : Target → Actor
  | .conversation core => core

def Target.channel : Target → Channel
  | .conversation _ => .conversation

def allowed (text : String) : Bool := !text.isEmpty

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
        if target.core != key.core || target.channel != channel || !allowed text then none else
        some (updateAction s key (fun r => {r with state := .issued, issuedAt := some generation}),
          ⟨key, generation, target, kind, text⟩)
    | _ => none

/-- The permit is a one-shot, nonserializable handoff of the writer, never
    reconstructed from the ledger. SQLite failure exposes neither half. -/
def issueCommit (old : Router) (next : Option (Router × Permit)) (committed : Bool) : Router × Option Permit :=
  if committed then next.map (fun (s,p) => (s, some p)) |>.getD (old, none) else (old, none)

/-- The durable conversation row supplies its receipt in the same transaction as settlement. -/
def deliverLocal (foreground : Bool) (s : Router) (generation : Nat) (p : Permit) : Option (Router × Permit) := do
  if !foreground || p.fence != generation || p.target != .conversation s.core || p.key.core != s.core then none else
  let out ← settleExternal s ⟨p.key, p.fence, true⟩ (fun _ => true)
  pure (out, p)

/-- Preserve old delivery history without letting obsolete destinations block the outbox. -/
def retireRemoved (row : ActionRow) : ActionRow :=
  match row.decision with
  | .tell _ .im _ | .tell _ .email _ =>
    if row.state == .pending || row.state == .issued then {row with state := .unknown} else row
  | _ => row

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
  retireExact : ∀ row kind ch text, row.decision = .tell kind ch text → (ch = .im ∨ ch = .email) →
    (row.state = .pending ∨ row.state = .issued) → retireRemoved row = {row with state := .unknown}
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
  · intro row kind ch text decision channel stage
    rcases channel with rfl | rfl <;> rcases stage with h | h <;> simp [retireRemoved, decision, h]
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
