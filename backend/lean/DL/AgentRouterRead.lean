import DL.AgentRouterNative
import DL.AgentReadOutbox
import DL.AgentNativeRead

namespace DL.AgentRouterRead

open AgentPump (Ticket current ownsCore)
open AgentRouting (Router ActionKey ActionRow ReadResult observeLink interrupt)
open AgentNativeNote (Correlation validId)

def alias : String := "read_link"
def limit : Nat := 8
def maxDepth : Nat := 32

def boundedId (id : Nat) : Bool := 0 < id && id ≤ Thread.maxId

def parts : Request → List Nat
  | .root _ k => [k]
  | .child p k => parts p ++ [k]

def validLink : Thread.Link → Bool
  | .thread i | .message i => boundedId i
  | .worker w => boundedId w.id
  | .task r => boundedId r.core.id && (parts r).length ≤ maxDepth + 1 && (parts r).all (· ≤ Thread.maxId)

structure Selection where
  link : Thread.Link
  correlation : Correlation

def valid (selection : Selection) : Bool := validLink selection.link && validId selection.correlation.callId

def known (d : Thread.Directory) (ts : Thread.State) (r : Request) (inputs : List Body) : List Thread.Link :=
  AgentNativeRead.knownLinks inputs (fun link => validLink link && !Thread.isChannelLink ts r.core link && Thread.resolves d ts r.core .router link)

theorem knownAndScoped {d ts r inputs link} (h : link ∈ known d ts r inputs) :
    Thread.resolves d ts r.core .router link = true ∧ ∃ body ∈ inputs, link ∈ body.threadRefs := by
  obtain ⟨candidate, allowedRef⟩ := AgentNativeRead.knownAndEligible h
  simp only [Bool.and_eq_true] at allowedRef
  exact ⟨allowedRef.2, AgentNativeRead.knownFromInput candidate⟩

structure Slot where
  request : Request
  key : ActionKey
  correlation : Correlation
  deriving DecidableEq

def key (t : Ticket) : ActionKey := ⟨t.core,t.epoch,0⟩

def available (s : Router) (used : Nat) : Bool :=
  (AgentReadOutbox.head ⟨s.outbox, fun _ => none⟩ s.core).isNone && used < limit

def admits (s : Router) (g : Nat) (t : Ticket) (selection : Selection) (used : Nat) (duplicate : Bool) : Bool :=
  current s g t && t.request.core == t.core && available s used && valid selection && !duplicate

def stage (s : Router) (g : Nat) (t : Ticket) (selection : Selection) (used : Nat) (duplicate : Bool) :
    Option (Router × Slot) := do
  if !admits s g t selection used duplicate then none else
  let b ← s.active
  some ({ s with
    active := none
    committed := (b.epoch,b.events.map AgentRouting.Event.id) :: s.committed
    outbox := s.outbox ++ [⟨key t,.read selection.link,.pending,none,none⟩] },
    ⟨t.request,key t,selection.correlation⟩)

inductive Commit (d : Thread.Directory) (ts : Thread.State) (inputs : List Body) (h : Runtime.State) (s : Router) (g : Nat) (t : Ticket)
    (selection : Selection) (used : Nat) (duplicate : Bool) : Bool → Router → Option Slot → Prop where
  | aborted : Commit d ts inputs h s g t selection used duplicate false s none
  | installed : ownsCore d h t.request t.source → selection.link ∈ known d ts t.request inputs →
      stage s g t selection used duplicate = some (out,slot) →
      Commit d ts inputs h s g t selection used duplicate true out (some slot)

def observedLink : ReadResult → Thread.Link
  | .thread id _ => .thread id
  | .message id _ => .message id
  | .worker w => .worker w
  | .task r _ _ => .task r

/-- `AgentReadOutbox.stage` produces this ledger entry through a FIFO
    observation. A stored miss (`some none`) is a real native receipt. -/
def receipt (r : Request) (slot : Slot) (row : ActionRow) (ledger : AgentReadOutbox.Ledger) :
    Option (Correlation × AgentReadOutbox.Receipt) := do
  if r != slot.request || r.core != slot.key.core || row.key != slot.key then none else
  let result ← AgentReadOutbox.receipt r.core ledger row
  return (slot.correlation,result)

structure Contract : Prop where
  atomic : ∀ d ts inputs h s g t sel used dup ok out slot,
    Commit d ts inputs h s g t sel used dup ok out slot →
    if ok then ownsCore d h t.request t.source ∧ current s g t = true ∧ t.request.core = s.core ∧
      sel.link ∈ known d ts t.request inputs ∧
      slot = some ⟨t.request,key t,sel.correlation⟩ ∧
      ∃ b, s.active = some b ∧ out = { s with
        active := none
        committed := (b.epoch,b.events.map AgentRouting.Event.id) :: s.committed
        outbox := s.outbox ++ [⟨key t,.read sel.link,.pending,none,none⟩] }
    else out = s ∧ slot = none
  stale : ∀ s g t selection used dup,
    (t.epoch ≠ s.epoch ∨ t.generation ≠ g ∨ t.core ≠ s.core ∨ t.request.core ≠ t.core) →
    stage s g t selection used dup = none
  preempted : ∀ s event g t sel used dup, t.epoch = s.epoch →
    stage (interrupt s event) g t sel used dup = none
  onlyUnblocked : ∀ s g t sel used dup, admits s g t sel used dup = true →
    available s used = true ∧ valid sel = true ∧ dup = false
  oneHop : ∀ d s h core link result, observeLink d s h core link = some result →
    Thread.resolves d s core .router link = true ∧ observedLink result = link
  correlated : ∀ r slot row ledger correlation result, receipt r slot row ledger = some (correlation,result) →
    r = slot.request ∧ r.core = slot.key.core ∧ row.key = slot.key ∧ correlation = slot.correlation ∧
      AgentReadOutbox.receipt r.core ledger row = some result

theorem verified : Contract := by
  constructor
  · intro d ts inputs h s g t sel used dup ok out slot step
    cases step with
    | aborted => simp
    | installed own knownRef installed =>
      cases hc : admits s g t sel used dup <;> cases ha : s.active <;> simp [stage,hc,ha] at installed
      obtain ⟨rfl,rfl⟩ := installed
      simp only [admits, Bool.and_eq_true, beq_iff_eq] at hc
      have cur := hc.1.1.1.1
      have same : t.core = s.core := by
        simp only [current, Bool.and_eq_true, beq_iff_eq] at cur
        exact cur.1.1.1
      simp only [ite_true]
      exact ⟨own, cur, hc.1.1.1.2.trans same, knownRef, True.intro, _, rfl, rfl⟩
  · intro s g t selection used dup bad
    rcases bad with h | h | h | h <;> simp [stage, admits, current,h]
  · intro s event g t sel used dup eq
    have diff : t.epoch ≠ (interrupt s event).epoch := by simp [AgentRouting.interrupt,eq]
    simp [stage, admits, current, diff]
  · intro s g t sel used dup h
    simp only [admits, Bool.and_eq_true] at h
    exact ⟨h.1.1.2,h.1.2,by cases dup <;> simp_all⟩
  · intro d s h core link result found
    cases sc : Thread.resolves d s core .router link
    · simp [observeLink,sc] at found
    refine ⟨rfl,?_⟩
    cases link with
    | thread id => cases eq : s.threads (core,id) <;> simp [observeLink,sc,eq,bind,Option.bind] at found; subst result; rfl
    | message id => cases eq : s.messages (core,id) <;> simp [observeLink,sc,eq,bind,Option.bind] at found; subst result; rfl
    | worker w => simp [observeLink,sc] at found; subst result; rfl
    | task r =>
      cases a : d.assigned r <;> cases p : Runtime.phase h r <;> simp [observeLink,sc,a,p,bind,Option.bind] at found
      subst result; rfl
  · intro r slot row ledger correlation result h
    unfold receipt at h
    split at h <;> try contradiction
    rename_i scope
    simp at scope
    cases found : AgentReadOutbox.receipt r.core ledger row <;> simp [found,bind,Option.bind] at h
    obtain ⟨rfl,rfl⟩ := h
    exact ⟨scope.1.1,scope.1.2,scope.2,rfl,rfl⟩

end DL.AgentRouterRead
