import DL.Editing
import DL.ActiveSession

namespace DL.Runtime.Fork

inductive Point where
  | owner (key ordinal : Nat)
  | agent (key ordinal : Nat)
  deriving DecidableEq

def Point.key : Point → Nat
  | .owner k _ | .agent k _ => k

/-- Frozen, read-only message history, not executable jobs. Attachment IDs
    remain in the same workspace. Inherited turns can themselves be fork points. -/
structure TurnCopy where
  key : Nat
  input : Body
  followups : List Body
  answers : List Body
  deriving DecidableEq

def replies (s : State) (r : Request) : List Body :=
  s.reverse.filterMap fun e => match e with
  | .reply p b _ => if p = r then some b else none
  | _ => none

/-- `keys` are the ascending root keys from the native index, not the raw event log. -/
def localTurns (s : State) (core : Actor) (keys : List Nat) : List TurnCopy :=
  keys.filterMap fun k => do
    let r := Request.root core k
    if Editing.hidden s r then none else
      let first :: rest := Editing.inputs s r | none
      some ⟨k, first, rest, replies s r⟩

abbrev Histories := Actor → List TurnCopy

def transcript (s : State) (histories : Histories) (core : Actor) (keys : List Nat) :=
  histories core ++ localTurns s core keys

/-- Order matches the conversation: root input, follow-ups, then Agent replies. -/
def cutTurn (t : TurnCopy) : Point → Option TurnCopy
  | .owner _ n => if n ≤ t.followups.length then
      some { t with followups := t.followups.take n, answers := [] } else none
  | .agent _ n => if n < t.answers.length then
      some { t with answers := t.answers.take (n+1) } else none

def through (turns : List TurnCopy) (point : Point) : Option (List TurnCopy) :=
  match turns with
  | [] => none
  | t :: ts => if t.key = point.key then (cutTurn t point).map (fun last => [last])
      else if t.key < point.key then (through ts point).map (t :: ·) else none

/-- At the native command boundary, new roots use the next fact position
    (`s.length` at acceptance); the seeded root uses zero. An inherited key is
    from the source transcript before the creation event. Thus inherited and
    locally allocated roots occupy disjoint ranges, unlike arbitrary `Guard`
    traces that may choose their request IDs. -/
def beforePosition (s : State) (turns : List TurnCopy) : Prop :=
  ∀ t ∈ turns, t.key < s.length

theorem inheritedBeforeLocal {s : State} {turns : List TurnCopy}
    (bounded : beforePosition s turns) (creation : s.length < position) :
    ∀ t ∈ turns, t.key < position :=
  fun t ht => Nat.lt_trans (bounded t ht) creation

/-- An ordered read may stop at the requested key, even when it is absent. -/
theorem boundedRead (turns : List TurnCopy) (p : Point) :
    through (turns.takeWhile fun t => t.key ≤ p.key) p = through turns p := by
  induction turns with
  | nil => rfl
  | cons t ts ih =>
    by_cases le : t.key ≤ p.key
    · simp [le,through,ih]
    · have ne : t.key ≠ p.key := fun eq => le (eq ▸ Nat.le_refl _)
      have nlt : ¬ t.key < p.key := fun lt => le (Nat.le_of_lt lt)
      simp [le,through,ne,nlt]

def install (histories : Histories) (fresh : Actor) (turns : List TurnCopy) : Histories :=
  fun core => if core = fresh then turns else histories core

def Plan (d : Device) (s : State) (histories : Histories) (source fresh : Actor)
    (keys : List Nat) (point : Point) (copied : List TurnCopy) : Prop :=
  (session s source).isSome ∧ sessionStatus s source = .active ∧
    fresh.id = highest s + 1 ∧ Guard d s (.newSession fresh (sessionBinding s source)) ∧
    through (transcript s histories source keys) point = some copied

/-- The new-session event, its public feed reference, and the copied history are
    committed in one transaction. A failed commit exposes none of them. -/
def commit (s : State) (histories : Histories) (source fresh : Actor)
    (copied : List TurnCopy) (ok : Bool) : State × Histories :=
  if ok then (.newSession fresh (sessionBinding s source) :: s, install histories fresh copied)
  else (s, histories)

/-- Only fill unused prior-turn slots with inherited data, newest first. The
    adapter can read that suffix by indexed descending key with a limit. -/
def inheritedContext (history : List TurnCopy) (localCount : Nat) :=
  history.reverse.take (12 - localCount)

def priorContext (s : State) (histories : Histories) (r : Request) (descending : List Request) :=
  let roots := Editing.priorRoots s r descending
  (roots, inheritedContext (histories r.core) roots.length)

theorem throughAppend {before after : List TurnCopy} {t last : TurnCopy} {p : Point}
    (earlier : ∀ x ∈ before, x.key < p.key) (atPoint : t.key = p.key)
    (cut : cutTurn t p = some last) :
    through (before ++ t :: after) p = some (before ++ [last]) := by
  induction before with
  | nil => simp [through,atPoint,cut]
  | cons x xs ih =>
    have lt := earlier x (.head _)
    simp [through,Nat.ne_of_lt lt,lt,ih (fun u hu => earlier u (.tail _ hu))]

structure Contract (d : Device) : Prop where
  ownerCut : ∀ t k n, n ≤ t.followups.length → cutTurn t (.owner k n) =
    some { t with followups := t.followups.take n, answers := [] }
  agentCut : ∀ t k n, n < t.answers.length → cutTurn t (.agent k n) =
    some { t with answers := t.answers.take (n+1) }
  missingPoint : ∀ ts p, (∀ t ∈ ts, t.key ≠ p.key) → through ts p = none
  copiesThrough : ∀ {before after t last p}, (∀ x ∈ before, x.key < p.key) →
    t.key = p.key → cutTurn t p = some last →
    through (before ++ t :: after) p = some (before ++ [last])
  failure : ∀ s h a f ts, commit s h a f ts false = (s,h)
  indexedCommit : ∀ {s h a f ts cat ix ref}, Feed.Aligned cat ix s →
    cat ref = .newSession f (sessionBinding s a) →
    Feed.Aligned cat (Feed.appendFact ix (.newSession f (sessionBinding s a)) ref)
      (commit s h a f ts true).1
  success : ∀ {s h a f ks p ts}, Plan d s h a f ks p ts → Reach (model d) s →
    let (next, histories) := commit s h a f ts true
    Reach (model d) next ∧ sessionBinding next f = sessionBinding s a ∧
      sessionStatus next f = .active ∧ histories f = ts ∧
      f ≠ a ∧ session next a = session s a ∧
      (∀ core, core ≠ f → histories core = h core) ∧
      (∀ r, job next r = job s r ∧ phase next r = phase s r) ∧
      (∀ w, active next w = active s w ∧ served next w = served s w)
  contextBound : ∀ s h r descending, let context := priorContext s h r descending
    context.1.length + context.2.length ≤ 12

theorem verified (d : Device) : Contract d := by
  constructor
  · intro t k n h; simp [cutTurn,h]
  · intro t k n h; simp [cutTurn,h]
  · intro ts p missing
    induction ts with
    | nil => rfl
    | cons t ts ih =>
      simp [through, missing t (.head _), ih (fun u hu => missing u (.tail _ hu))]
  · exact fun h e c => throughAppend h e c
  · intros; rfl
  · intro s h a f ts cat ix ref aligned stored
    exact Feed.appendAligned (e := .newSession f (sessionBinding s a)) aligned (fun _ => stored)
  · intro s h a f ks p ts plan reach
    rcases plan with ⟨existsSource,_,_,guard,_⟩
    have existsA : sessionExists s a := by cases hs : sessionExists s a <;> simp_all [session]
    have ne : f ≠ a := by rintro rfl; exact (Nat.not_lt_of_ge (maxCore existsA)) guard.2.1
    dsimp [commit]
    exact ⟨.next reach ⟨guard,rfl⟩,by simp [sessionBinding],
      ActiveSession.freshStatus reach f guard.2.1,by simp [install],ne,
      by simp [session,sessionExists,createdCore,sessionTitle,sessionBinding,sessionStatus,ne],
      fun core ne => by simp [install,ne],
      fun r => ⟨rfl,by rfl⟩,fun w => ⟨rfl,by simp [served]⟩⟩
  · intro s h r descending
    have le := Editing.priorRootsBound s r descending
    simp only [priorContext,inheritedContext,List.length_take,List.length_reverse]
    omega

-- The seed conversation has the same two selectable messages in the native app.
example (text : Welcome.Text) : through (localTurns (Welcome.history text) Welcome.core [0]) (.owner 0 0) =
    some [⟨0, Welcome.question text, [], []⟩] := rfl

example (text : Welcome.Text) : through (localTurns (Welcome.history text) Welcome.core [0]) (.agent 0 0) =
    some [⟨0, Welcome.question text, [], [Welcome.answer text]⟩] := rfl

end DL.Runtime.Fork
