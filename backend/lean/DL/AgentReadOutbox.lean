import DL.AgentRouting

namespace DL.AgentReadOutbox

open AgentRouting

abbrev Ledger := ActionKey → Option (Option ReadResult)

structure State where
  /-- Committed order: ascending (batch, index) within each Core. -/
  rows : List ActionRow
  results : Ledger

def pendingFor (core : Actor) (row : ActionRow) : Bool :=
  row.key.core == core && row.state == .pending

def head (s : State) (core : Actor) : Option ActionRow := s.rows.find? (pendingFor core)

/-- Look at the pending head before classifying the action. A different
    pending action blocks later reads in this Core, but not in another Core. -/
def claim (s : State) (core : Actor) : Option (ActionKey × Thread.Link) := do
  let row ← head s core
  match row.decision with
  | .read link => some (row.key, link)
  | _ => none

/-- Recheck the exact claimed key under the writer transaction. Observation
    uses that Core and the current directory; an unavailable link stores an
    explicit miss, different from an absent result. No Actor fact is emitted. -/
def stage (d : Thread.Directory) (ts : Thread.State) (history : Runtime.State)
    (s : State) (generation captured : Nat) (key : ActionKey) : Option State := do
  if !Thread.mayWrite d key.core || generation != captured then none else
  let (next, link) ← claim s key.core
  if next != key then none else
  pure ⟨s.rows.map (fun row => if row.key = key then {row with state := .settled} else row),
    Thread.put s.results key (some (observeLink d ts history key.core link))⟩

/-- SQLite's single-writer transaction exposes either the old image or the
    whole staged image (stage and receipt). That boundary is not a claim that
    the disk or VFS survives arbitrary hardware failure. -/
def install (s : State) (next : Option State) (committed : Bool) : State :=
  if committed then next.getD s else s

structure Receipt where
  key : ActionKey
  link : Thread.Link
  observation : Option ReadResult
  deriving DecidableEq

def receipt (core : Actor) (ledger : Ledger) (row : ActionRow) : Option Receipt := do
  if row.key.core != core || row.state != .settled then none else
  match row.decision with
  | .read link => return ⟨row.key, link, ← ledger row.key⟩
  | _ => none

def contextLimit : Nat := 8

/-- Reuse durable snapshots, not a repeat read. The host exposes this bounded
    indexed suffix only in the matching Router prompt, never in Worker prompts. -/
def context (s : State) (core : Actor) : List Receipt :=
  (s.rows.reverse.filterMap (receipt core s.results)).take contextLimit

structure Contract : Prop where
  fifo : ∀ s core key link, claim s core = some (key, link) →
    ∃ pre row post, s.rows = pre ++ row :: post ∧ row.key = key ∧ key.core = core ∧
      row.state = .pending ∧ row.decision = .read link ∧ ∀ p ∈ pre, pendingFor core p = false
  stale : ∀ d ts h s g capture key, g ≠ capture → stage d ts h s g capture key = none
  atomic : ∀ d ts h s g capture key out, stage d ts h s g capture key = some out →
    ∃ link, claim s key.core = some (key, link) ∧
      install s (some out) false = s ∧
      (install s (some out) true).results key = some (observeLink d ts h key.core link) ∧
      (∀ row ∈ (install s (some out) true).rows, row.key = key → row.state = .settled) ∧
      (∀ other, other ≠ key → out.results other = s.results other) ∧
      (∀ value, out.results key = some (some value) → Thread.resolves d ts key.core .router link = true)
  boundedScope : ∀ s core, (context s core).length ≤ 8 ∧
    ∀ got ∈ context s core, got.key.core = core ∧ s.results got.key = some got.observation ∧
      ∃ row ∈ s.rows, row.key = got.key ∧ row.state = .settled ∧ row.decision = .read got.link

theorem first {α : Type} (p : α → Bool) {xs : List α} {x : α}
    (h : xs.find? p = some x) : ∃ pre post, xs = pre ++ x :: post ∧ p x = true ∧ ∀ a ∈ pre, p a = false := by
  induction xs with
  | nil => simp at h
  | cons y ys ih =>
    cases hp : p y with
    | true =>
      simp [List.find?, hp] at h
      subst x
      exact ⟨[], ys, rfl, hp, by simp⟩
    | false =>
      obtain ⟨pre, post, eq, yes, none⟩ := ih (by simpa [List.find?, hp] using h)
      exact ⟨y :: pre, post, by simp [eq], yes, by simpa using ⟨hp, none⟩⟩

theorem verified : AgentReadOutbox.Contract := by
  constructor
  · intro s core key link h
    cases found : head s core with
    | none => simp [claim, found] at h
    | some row =>
      cases dec : row.decision <;> simp [claim, found, dec] at h
      obtain ⟨rfl, rfl⟩ := h
      obtain ⟨pre, post, eq, yes, skip⟩ := first (pendingFor core) found
      simp [pendingFor, Bool.and_eq_true] at yes
      exact ⟨pre, row, post, eq, rfl, yes.1, yes.2, dec, skip⟩
  · intro d ts h s g capture key stale; simp [stage, stale]
  · intro d ts h s g capture key out run
    unfold stage at run
    split at run <;> try contradiction
    cases selected : claim s key.core with
    | none => simp [selected] at run
    | some pair =>
      obtain ⟨k, link⟩ := pair
      simp [selected] at run
      obtain ⟨rfl, rfl⟩ := run
      refine ⟨link, rfl, rfl, by simp [install, Thread.put], ?_, ?_, ?_⟩
      · intro row mem same
        obtain ⟨source, _, rfl⟩ := List.mem_map.mp mem
        by_cases eq : source.key = k <;> simp_all
      · intro other ne; simp [Thread.put, ne]
      · intro value found
        cases scope : Thread.resolves d ts k.core .router link
        · simp [Thread.put, observeLink, scope] at found
        · rfl
  · intro s core
    refine ⟨by simp [context, contextLimit, Nat.min_le_left], ?_⟩
    intro got mem
    obtain ⟨row, present, decoded⟩ := List.mem_filterMap.mp (List.mem_of_mem_take mem)
    by_cases scope : row.key.core = core <;> by_cases settled : row.state = .settled <;>
      cases dec : row.decision <;> simp [receipt, scope, settled, dec] at decoded
    cases found : s.results row.key <;> simp [found] at decoded
    subst got
    exact ⟨scope, found, row, by simpa using present, rfl, settled, dec⟩

end DL.AgentReadOutbox
