import DL.Model

namespace DL.Admission

/-- One durable row *is* the work item. There is no separate enqueue after commit. -/
structure Row where
  input : Body
  phase : Phase
  worker : Option Actor := none  -- only delegated rows override the session Core

/-- `insert` is the state at the linearization point of an insert-if-absent.
    A network failure before this point makes no change; after it the response may be lost. -/
structure Store (D : Type) where
  read : D → Request → Option Row
  insert : D → Request → Row → D
  recover : D → D

structure Laws {D} (db : Store D) : Prop where
  inserted : ∀ d r v, db.read d r = none → db.read (db.insert d r v) r = some v
  existing : ∀ d r old v, db.read d r = some old → db.read (db.insert d r v) r = some old
  other : ∀ d r v q, q ≠ r → db.read (db.insert d r v) q = db.read d q
  durable : ∀ d r, db.read (db.recover d) r = db.read d r

variable {D : Type} (db : Store D)

def commit (d : D) (a : Actor) (k : Nat) (b : Body) : D :=
  db.insert d (.root a k) { input := b, phase := .queued }

/-- Only return success for the exact content read from committed storage. -/
def acknowledge (d : D) (a : Actor) (k : Nat) (b : Body) : Option Request := do
  let row ← db.read d (.root a k)
  if row.input = b then some (.root a k) else none

theorem acknowledged_is_durable (h : Laws db) {d a k b r}
    (ok : acknowledge db d a k b = some r) :
    r = .root a k ∧ ∃ row, db.read (db.recover d) r = some row ∧ row.input = b := by
  cases hr : db.read d (.root a k) with
  | none => simp [acknowledge, hr] at ok
  | some row =>
    by_cases hb : row.input = b
    · simp [acknowledge, hr, hb] at ok
      subst r
      exact ⟨rfl, row, (h.durable ..).trans hr, hb⟩
    · simp [acknowledge, hr, hb] at ok

/-- Even if work has already advanced, a retry does not reset its phase or create
    a second item at any other key. No database-wide availability assumption. -/
theorem retry_preserves_work (h : Laws db) {d a k old} (b : Body)
    (found : db.read d (.root a k) = some old) (q : Request) :
    db.read (commit db d a k b) q = db.read d q := by
  by_cases eq : q = .root a k
  · subst q
    exact (h.existing _ _ _ _ found).trans found.symm
  · exact h.other _ _ _ _ eq

/-- Commit succeeds, its reply is never observed, the service crashes, and the
    client submits the same input. The retry returns the original ID and leaves
    the entire durable workset observationally unchanged. -/
theorem retry_after_lost_ack (h : Laws db) {d a k} (b : Body)
    (fresh : db.read d (.root a k) = none) :
    let first := commit db d a k b
    let back := db.recover first
    let retry := commit db back a k b
    acknowledge db retry a k b = some (.root a k) ∧ ∀ q, db.read retry q = db.read first q := by
  dsimp only
  have first := h.inserted d (.root a k) { input := b, phase := .queued } fresh
  have back : db.read (db.recover (commit db d a k b)) (.root a k) = some { input := b, phase := .queued } :=
    (h.durable ..).trans first
  have unchanged := retry_preserves_work db h b back
  constructor
  · simp [acknowledge, unchanged, back]
  · intro q
    exact (unchanged q).trans (h.durable ..)

/-- A witness that the resource assumptions are jointly satisfiable. -/
def table : Store (Request → Option Row) where
  read d := d
  insert d r v q := if q = r then (d r).or (some v) else d q
  recover d := d

theorem table_laws : Laws table := by
  constructor <;> intros <;> simp_all [table]

end DL.Admission
