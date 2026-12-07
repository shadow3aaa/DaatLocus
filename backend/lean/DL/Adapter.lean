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

/-- Only a decoded checkpoint of the current encoding may supply a cursor.
    Older and unreadable checkpoints are not journal records. -/
def recoveryCursor (decodedCurrent : Option Nat) (journalLength : Nat) : Nat :=
  (decodedCurrent.filter (· ≤ journalLength)).getD 0

/-- The concrete binary codec must preserve the full projection, even fields
    that the journal's JSON encoder can omit. -/
structure CheckpointCodec (α : Type) where
  encode : α → List UInt8
  decode : List UInt8 → Option α

structure CheckpointCodecAssumptions (codec : CheckpointCodec α) : Prop where
  roundTrip : ∀ projection, codec.decode (codec.encode projection) = some projection

theorem replayWithoutCheckpoint {α} (db : DiskRep α) (decodedCurrent : Option Nat)
    (rejected : decodedCurrent = none ∨ ∃ n, decodedCurrent = some n ∧ db.rows.length < n) :
    ((db.rows.filter fun r => recoveryCursor decodedCurrent db.rows.length < r.1).map Prod.snd) =
      db.committedPrefix ++ db.suffix := by
  have cursor : recoveryCursor decodedCurrent db.rows.length = 0 := by
    rcases rejected with h | ⟨n, h, beyond⟩
    · simp [recoveryCursor, h]
    · simp [recoveryCursor, h, Option.filter_some, decide_eq_false (Nat.not_le.mpr beyond)]
  rw [cursor, db.dense]
  exact scanAll _ 1 0 (by omega)

theorem replayWithCheckpoint {α} (db : DiskRep α) (bounded : db.checkpointLength ≤ db.rows.length) :
    ((db.rows.filter fun r => recoveryCursor (some db.checkpointLength) db.rows.length < r.1).map Prod.snd) =
      db.suffix := by
  simp only [recoveryCursor, Option.filter_some, decide_eq_true bounded, ite_true, Option.getD_some]
  rw [db.dense, db.checkpoint]
  simpa using scanSuffix db.committedPrefix db.suffix 0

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
    | .child .. => false)

/-- Atomic delegation install: validate on a private prefix, then commit the
    whole prefix (including the wait); failure exposes only the old state. -/
inductive FanOut (d : Device) : State → State → Prop where
  | empty (s) : FanOut d s s
  | append {s t e} : FanOut d s t → (match e with | .spawn .. | .delegate .. | .waitFor .. => True | _ => False) →
      Guard d t e → FanOut d s (e::t)
def afterCommit (old next : State) (ok : Bool) := if ok then next else old

/-- Terminal admission is not fan-out. All three facts refer to the same
    call, and each guard sees the private prefix produced by the previous one. -/
def callPrefix (s : State) (c : Call) (src : Turn) : State :=
  .issue c :: .registerCall c :: .propose c src :: s

def CallGuards (d : Device) (s : State) (c : Call) (src : Turn) : Prop :=
  Guard d s (.propose c src) ∧
  Guard d (.propose c src :: s) (.registerCall c) ∧
  Guard d (.registerCall c :: .propose c src :: s) (.issue c)

/-- Pure result of the call transaction. The host writer does not expose its
    private kernel fold before commit. -/
def callCommit (s : State) (c : Call) (src : Turn) (committed : Bool) : State × Option Call :=
  if committed then (callPrefix s c src, some c) else (s, none)

inductive InstallCall (d : Device) (s : State) (c : Call) (src : Turn)
    (foreground : Bool) (generation captured : Nat) (committed : Bool) : State × Option Call → Prop where
  | rejected : (foreground = false ∨ generation ≠ captured ∨ ¬ CallGuards d s c src) →
      InstallCall d s c src foreground generation captured committed (s, none)
  | attempted : foreground = true → generation = captured → CallGuards d s c src →
      InstallCall d s c src foreground generation captured committed (callCommit s c src committed)

/-- Reply and completion of the same Core result are one commit. A rejected
    or interrupted inference may not leave a model answer without its result.
    Failed results have no reply fact; an already recorded identical answer
    needs only the completion. -/
inductive CoreResult (d : Device) (s : State) (r : Request) (src : Turn) (out : Outcome) : State → Prop where
  | reply (b : Body) : out = .success b →
      Guard d s (.reply r b src) →
      Guard d (.reply r b src :: s) (.publish r (.owner r.core) (.result out) src) →
      CoreResult d s r src out (.publish r (.owner r.core) (.result out) src :: .reply r b src :: s)
  | complete : Guard d s (.publish r (.owner r.core) (.result out) src) →
      CoreResult d s r src out (.publish r (.owner r.core) (.result out) src :: s)

/-- Observations of one SQLite transaction over the fact/feed encoding, on
    an intact single-writer workspace. No other write intervenes between the
    end of the transaction and the subsequent observation or reopen. -/
structure FactJournal where
  completed : State → State → Bool → Prop
  visible : State → State → State → Prop
  reopened : State → State → State → Prop

structure SQLiteAssumptions (j : FactJournal) : Prop where
  visibility : ∀ old staged ok read,
    j.completed old staged ok → j.visible old staged read → read = afterCommit old staged ok
  durability : ∀ old staged read,
    j.completed old staged true → j.reopened old staged read → read = staged

/-- An empty parallel answer cannot establish a join. Complete the invocation
    with failure rather than releasing a still-running request. -/
def emptyFanOutResult := Outcome.failure "The model returned no subtasks."

structure Contract (d : Device) : Prop where
  reopen : ∀ {α} (db : DiskRep α), db.factsTable = db.saved.isSome
  replay : ∀ {α} (db : DiskRep α), ((db.rows.filter fun r => db.checkpointLength < r.1).map Prod.snd) = db.suffix
  replayFromJournal : ∀ {α} (db : DiskRep α) current,
    (current = none ∨ ∃ n, current = some n ∧ db.rows.length < n) →
    ((db.rows.filter fun r => recoveryCursor current db.rows.length < r.1).map Prod.snd) =
      db.committedPrefix ++ db.suffix
  replayFromCheckpoint : ∀ {α} (db : DiskRep α), db.checkpointLength ≤ db.rows.length →
    ((db.rows.filter fun r => recoveryCursor (some db.checkpointLength) db.rows.length < r.1).map Prod.snd) =
      db.suffix
  missingModel : ∀ {α β} (ms : String → Option (String × α)) (ps : String → Option β) k,
    ms k = none → resolveMain ms ps k = none
  historyBound : ∀ c k rs, (priorTurns c k rs).length ≤ rs.length
  batch : ∀ {s t}, Reach (model d) s → FanOut d s t →
    afterCommit s t false = s ∧ Reach (model d) (afterCommit s t true)
  callAbort : ∀ {s c src fg gen captured result},
    InstallCall d s c src fg gen captured false result → result = (s, none)
  callDispatch : ∀ {s c src fg gen captured committed next send}, Reach (model d) s →
    InstallCall d s c src fg gen captured committed (next, some send) →
    fg = true ∧ gen = captured ∧ committed = true ∧ send = c ∧
      next = callPrefix s c src ∧ Reach (model d) next ∧ permit next send = false
  callDispatchDurable : ∀ {s c src fg gen captured committed next send read} (j : FactJournal),
    SQLiteAssumptions j → Reach (model d) s →
    InstallCall d s c src fg gen captured committed (next, some send) →
    j.completed s (callPrefix s c src) committed → j.reopened s (callPrefix s c src) read →
    read = next ∧ .issue send ∈ read
  coreResult : ∀ {s r src out t}, Reach (model d) s → CoreResult d s r src out t →
    afterCommit s t false = s ∧ Reach (model d) (afterCommit s t true)

private theorem callDispatchProof {d s c src fg gen captured committed next send} (reach : Reach (model d) s)
    (h : InstallCall d s c src fg gen captured committed (next, some send)) :
    fg = true ∧ gen = captured ∧ committed = true ∧ send = c ∧
      next = callPrefix s c src ∧ Reach (model d) next ∧ permit next send = false := by
  cases committed with
  | false => cases h <;> contradiction
  | true =>
    cases h with
    | attempted up same guards =>
      have proposed := Reach.next reach (e := .propose c src) ⟨guards.1, rfl⟩
      have registered := Reach.next proposed (e := .registerCall c) ⟨guards.2.1, rfl⟩
      have issued := Reach.next registered (e := .issue c) ⟨guards.2.2, rfl⟩
      exact ⟨up, same, rfl, rfl, rfl, issued, by simp [callPrefix, permit]⟩

theorem verified (d : Device) : Contract d := by
  constructor
  · exact fun db => db.marker
  · intro α db; rw [db.dense,db.checkpoint]; simpa using scanSuffix db.committedPrefix db.suffix 0
  · exact replayWithoutCheckpoint
  · exact replayWithCheckpoint
  · intros; simp_all [resolveMain]
  · intros; exact List.length_filter_le _ _
  · intro s t rs batch; refine ⟨rfl, ?_⟩; change Reach (model d) t
    induction batch with
    | empty => exact rs
    | append _ _ g ih => exact .next ih ⟨g,rfl⟩
  · intro s c src fg gen captured result h
    cases h <;> rfl
  · exact callDispatchProof
  · intro s c src fg gen captured committed next send read j laws reach installed write reopened
    obtain ⟨_, _, rfl, rfl, rfl, _, _⟩ := callDispatchProof reach installed
    have same := laws.durability _ _ _ write reopened
    exact ⟨same, same.symm ▸ List.Mem.head _⟩
  · intro s r src out t before staged
    refine ⟨rfl, ?_⟩
    cases staged with
    | reply b _ reply publish => exact .next (.next before ⟨reply, rfl⟩) ⟨publish, rfl⟩
    | complete publish => exact .next before ⟨publish, rfl⟩

end DL.Runtime.Adapter
