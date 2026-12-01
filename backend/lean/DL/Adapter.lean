import DL.Storage
import DL.Native

namespace DL.Runtime.Adapter

/-- Physical representation of an intact, single-writer SQLite workspace in
    the current encoding. The schema and seed are one commit. No deletes or
    externally inserted rows. Checkpoints represent a committed prefix only. -/
def hasImage (saved : Option (Storage.Image α)) := saved.isSome
def rowsFrom (first : Nat) : List Event → List (Nat × Event)
  | [] => []
  | e :: es => (first,e) :: rowsFrom (first+1) es

structure DiskRep (α : Type) where
  saved : Option (Storage.Image α)
  factsTable : Bool
  marker : factsTable = hasImage saved
  committedPrefix : List Event
  suffix : List Event  -- chronological
  rows : List (Nat × Event)
  dense : rows = rowsFrom 1 (committedPrefix ++ suffix)
  checkpointLength : Nat
  checkpoint : checkpointLength = committedPrefix.length
  fitsRowId : rows.length ≤ 2^63 - 1

private theorem scanAll (es : List Event) (start cursor : Nat) (h : cursor < start) :
    (((rowsFrom start es).filter fun r => cursor < r.1).map Prod.snd) = es := by
  induction es generalizing start with
  | nil => rfl
  | cons e es ih => simp [rowsFrom,h,ih (start+1) (by omega)]

private theorem scanSuffix (pre tail : List Event) (n : Nat) :
    (((rowsFrom (n+1) (pre ++ tail)).filter fun r => n + pre.length < r.1).map Prod.snd) = tail := by
  induction pre generalizing n with
  | nil => simpa using scanAll tail (n+1) n (by omega)
  | cons e es ih =>
    have skip : ¬ n + (es.length + 1) < n + 1 := by omega
    simpa only [List.cons_append, rowsFrom, List.length_cons, List.filter_cons, decide_eq_false skip, Bool.false_eq_true, ↓reduceIte, Nat.add_right_comm, Nat.add_assoc, Nat.add_comm 1 es.length] using ih (n+1)

/-- No model or provider is a configuration error at invocation, not evidence
    that the configuration contains a hidden default. -/
def resolveMain {α β : Type} (models : String → Option (String × α)) (providers : String → Option β) (key : String) := do
  let (p,m) ← models key
  return (← providers p, m)

/-- Input policy: most recent earlier root requests of this Core, newest first.
    The argument is the native ordered job index traversed in descending order. -/
def priorTurns (core : Actor) (key : Nat) (descending : List Request) :=
  (descending.filter fun r => match r with
    | .root c k => c == core && k < key
    | .child .. => false).take 12

/-- Atomic delegation install: validate on a private prefix, then commit the
    whole prefix (including the wait); failure exposes only the old state. -/
inductive FanOut (d : Device) : State → State → Prop where
  | empty (s) : FanOut d s s
  | append {s t e} : FanOut d s t → (match e with | .spawn .. | .delegate .. | .waitFor .. => True | _ => False) →
      Guard d t e → FanOut d s (e::t)
def afterCommit (old next : State) (ok : Bool) := if ok then next else old

/-- An empty parallel answer cannot establish a join. Complete the invocation
    with failure rather than releasing a still-running request. -/
def emptyFanOutResult := Outcome.failure "The model returned no subtasks."

structure Contract (d : Device) : Prop where
  reopen : ∀ {α} (db : DiskRep α), db.factsTable = db.saved.isSome
  replay : ∀ {α} (db : DiskRep α), ((db.rows.filter fun r => db.checkpointLength < r.1).map Prod.snd) = db.suffix
  missingModel : ∀ {α β} (ms : String → Option (String × α)) (ps : String → Option β) k,
    ms k = none → resolveMain ms ps k = none
  historyBound : ∀ c k rs, (priorTurns c k rs).length ≤ 12
  batch : ∀ {s t}, Reach (model d) s → FanOut d s t →
    afterCommit s t false = s ∧ Reach (model d) (afterCommit s t true)

theorem verified (d : Device) : Contract d := by
  constructor
  · exact fun db => db.marker
  · intro α db; rw [db.dense,db.checkpoint]; simpa using scanSuffix db.committedPrefix db.suffix 0
  · intros; simp_all [resolveMain]
  · intros; simp [priorTurns,Nat.min_le_left]
  · intro s t rs batch; refine ⟨rfl, ?_⟩; change Reach (model d) t
    induction batch with
    | empty => exact rs
    | append _ _ g ih => exact .next ih ⟨g,rfl⟩

end DL.Runtime.Adapter
