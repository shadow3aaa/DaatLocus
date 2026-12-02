import DL.AgentRouting
import Std.Data.String.ToNat

namespace DL.AgentCalendar

open AgentRouting

def pageLimit : Nat := 32
def maxResponseBytes : Nat := 1048576
def maxTokenBytes : Nat := 4096
def pollSeconds : Nat := 60
def maxEventTextBytes : Nat := 16384

structure Binding where
  core : Actor
  connection : Nat
  calendarId : String
  deriving DecidableEq

def sameCalendar (existing proposed : Binding) : Bool := existing == proposed

def topic (b : Binding) : String × String := ("google-calendar", b.calendarId)

structure Cursor where
  serial : Nat := 0
  sync : Option String := none
  page : Option String := none
  deriving DecidableEq

structure Capture where
  binding : Binding
  generation : Nat
  cursor : Cursor
  deriving DecidableEq

abbrev Revision := String × String  -- event ID, ETag (empty only for a deletion with no ETag)

structure Event where
  revision : Revision
  text : String

inductive Reply where
  | more (page : String) (events : List Event)
  | complete (sync : String) (events : List Event)
  | expired

/-- A source is the fixed Google Calendar HTTPS API, with the credential
    bound to a host-configured explicit calendar ID (never `primary`). The
    GET uses singleEvents=false, showDeleted=true and a fixed field profile. -/
structure Port where
  authenticated : Capture → Reply → Prop
  observedAtGoogle : Capture → Reply → Prop

structure Assumptions (p : Port) : Prop where
  origin : ∀ c r, p.authenticated c r → p.observedAtGoogle c r

def next (c : Cursor) : Reply → Option Cursor
  | .more token rows =>
    if Thread.fits maxTokenBytes token && c.page != some token && rows.length ≤ pageLimit then
      some ⟨c.serial + 1,c.sync,some token⟩ else none
  | .complete token rows =>
    if Thread.fits maxTokenBytes token && rows.length ≤ pageLimit then
      some ⟨c.serial + 1,some token,none⟩ else none
  | .expired => if c.sync.isSome || c.page.isSome then some ⟨c.serial+1,none,none⟩ else none

def ready (current captured : Capture) (authenticated committed : Bool) (reply : Reply) : Option Cursor :=
  if authenticated && committed && current == captured && current.cursor.serial < Thread.maxId then next current.cursor reply
  else none

def trigger (b : Binding) (observation : Nat) (e : Event) (thread : Thread.Id) : Trigger :=
  ⟨.calendar b.connection, toString observation, b.core, some thread, .conversation, e.text, [.thread thread], false⟩

structure Journal where
  seen : List Revision
  emitted : List Revision
  deriving DecidableEq

/-- Under the fixed binding, the unique (event ID, ETag) row is the identity
    across pagination, credential rotation, and full resync. A fresh row's
    sequence becomes the Trigger source ID. A denied event still consumes its
    revision; old revisions are history, not a mutable mirror of Google. -/
def observe (j : Journal) (revision : Revision) (allowed : Bool) : Journal :=
  if j.seen.contains revision then j
  else ⟨revision :: j.seen, if allowed then revision :: j.emitted else j.emitted⟩

def commit (current captured : Capture) (auth ok : Bool) (reply : Reply)
    (j : Journal) (admit : Event → Bool) : Cursor × Journal :=
  match ready current captured auth ok reply with
  | none => (current.cursor,j)
  | some cursor =>
    let events := match reply with | .more _ xs | .complete _ xs => xs | .expired => []
    (cursor, events.foldl (fun acc e => observe acc e.revision (admit e)) j)

structure Contract : Prop where
  fixedBinding : ∀ a b, sameCalendar a b = true → a = b
  capturedSource : ∀ c s a ok r out, ready c s a ok r = some out → a = true ∧ ok = true ∧ c = s
  atomicFailure : ∀ c s a r j p, commit c s a false r j p = (c.cursor,j)
  staleQuiet : ∀ c s a ok r j p, c ≠ s → commit c s a ok r j p = (c.cursor,j)
  pageKeepsSync : ∀ c token rows out, next c (.more token rows) = some out →
    out.sync = c.sync ∧ out.page = some token ∧ out.serial = c.serial + 1
  finalInstallsSync : ∀ c token rows out, next c (.complete token rows) = some out →
    out.sync = some token ∧ out.page = none ∧ out.serial = c.serial + 1
  expiryKeepsHistory : ∀ c s a ok j p, (commit c s a ok .expired j p).2 = j
  duplicateQuiet : ∀ j r a, r ∈ j.seen → observe j r a = j
  stableOnRetry : ∀ j r a b, observe (observe j r a) r b = observe j r a
  triggerIdentity : ∀ b b' n n' e e' t t', key (trigger b n e t) = key (trigger b' n' e' t') ↔
    b.core = b'.core ∧ b.connection = b'.connection ∧ n = n'
  noPreemption : ∀ b n e t, priority (trigger b n e t) = false ∧ (trigger b n e t).changesGoal = false

theorem verified : Contract := by
  constructor
  · intros; simp_all [sameCalendar, beq_iff_eq]
  · intro c s a ok r out h
    unfold ready at h
    split at h <;> try contradiction
    rename_i guard
    simp only [Bool.and_eq_true, beq_iff_eq] at guard
    exact ⟨guard.1.1.1,guard.1.1.2,guard.1.2⟩
  · intros; simp [commit,ready]
  · intros; simp_all [commit,ready]
  · intro c token rows out h
    simp [next] at h
    cases h.2; exact ⟨rfl,rfl,rfl⟩
  · intro c token rows out h
    simp [next] at h
    cases h.2; exact ⟨rfl,rfl,rfl⟩
  · intro c s a ok j p; unfold commit; split <;> rfl
  · intros; simp_all [observe]
  · intro j r a b
    by_cases h : r ∈ j.seen <;> simp [observe,h]
  · intros; simp [key,trigger,Nat.repr_inj]
  · intros; exact ⟨rfl,rfl⟩

end DL.AgentCalendar
