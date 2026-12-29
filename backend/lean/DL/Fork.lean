import DL.Editing
import DL.ActiveSession

namespace DL.Runtime.Fork

/-- Transcript keys partition inherited turns from local native-index root keys.
    Inherited turns strictly precede local turns regardless of numeric values,
    so multi-hop and cross-device forks never collide with a target device's
    smaller local event counter. -/
inductive TurnKey where
  | inherited (key : Nat)
  | local (key : Nat)
  deriving DecidableEq

def TurnKey.lt : TurnKey → TurnKey → Bool
  | .inherited a, .inherited b => decide (a < b)
  | .inherited _, .local _ => true
  | .local _, .inherited _ => false
  | .local a, .local b => decide (a < b)

def TurnKey.le (a b : TurnKey) : Bool :=
  a == b || TurnKey.lt a b

theorem TurnKey.inheritedBeforeLocal (i l : Nat) :
    TurnKey.lt (.inherited i) (.local l) = true := rfl

theorem TurnKey.notLocalBeforeInherited (l i : Nat) :
    TurnKey.lt (.local l) (.inherited i) = false := rfl

theorem TurnKey.ne_of_lt {a b : TurnKey} (h : TurnKey.lt a b = true) : a ≠ b := by
  cases a <;> cases b <;> simp [TurnKey.lt] at h ⊢ <;> omega

theorem TurnKey.lt_trans {a b c : TurnKey}
    (hab : TurnKey.lt a b = true) (hbc : TurnKey.lt b c = true) :
    TurnKey.lt a c = true := by
  cases a <;> cases b <;> cases c <;> simp [TurnKey.lt] at hab hbc ⊢ <;> omega

inductive Point where
  | owner (key : TurnKey) (ordinal : Nat)
  | agent (key : TurnKey) (ordinal : Nat)
  deriving DecidableEq

def Point.key : Point → TurnKey
  | .owner k _ | .agent k _ => k

/-- Frozen, read-only message history, not executable jobs. Installed inherited
    turns are densely reindexed `0..M-1`. Inherited turns can themselves be fork
    points across arbitrary local and cross-device hops. -/
structure TurnCopy where
  key : Nat
  input : Body
  followups : List Body
  answers : List Body
  deriving DecidableEq

structure TaggedTurn where
  key : TurnKey
  input : Body
  followups : List Body
  answers : List Body
  deriving DecidableEq

def tagInherited (t : TurnCopy) : TaggedTurn :=
  ⟨.inherited t.key, t.input, t.followups, t.answers⟩

def tagLocal (t : TurnCopy) : TaggedTurn :=
  ⟨.local t.key, t.input, t.followups, t.answers⟩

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

def transcript (s : State) (histories : Histories) (core : Actor) (keys : List Nat) : List TaggedTurn :=
  (histories core).map tagInherited ++ (localTurns s core keys).map tagLocal

/-- Order matches the conversation: root input, follow-ups, then Agent replies. -/
def cutTurn (t : TaggedTurn) : Point → Option TaggedTurn
  | .owner _ n => if n ≤ t.followups.length then
      some { t with followups := t.followups.take n, answers := [] } else none
  | .agent _ n => if n < t.answers.length then
      some { t with answers := t.answers.take (n + 1) } else none

def through (turns : List TaggedTurn) (point : Point) : Option (List TaggedTurn) :=
  match turns with
  | [] => none
  | t :: ts => if t.key = point.key then (cutTurn t point).map (fun last => [last])
      else if TurnKey.lt t.key point.key then (through ts point).map (t :: ·) else none

theorem throughNonEmpty {turns : List TaggedTurn} {p : Point} {copied : List TaggedTurn}
    (h : through turns p = some copied) : copied ≠ [] := by
  induction turns generalizing copied with
  | nil => simp [through] at h
  | cons t ts _ =>
    unfold through at h
    by_cases eq : t.key = p.key
    · simp [eq] at h
      rcases h with ⟨_, _, rfl⟩
      simp
    · by_cases lt : TurnKey.lt t.key p.key = true
      · simp [eq, lt] at h
        rcases h with ⟨_, _, rfl⟩
        simp
      · simp [eq, lt] at h

/-- An ordered read may stop at the requested key, even when it is absent. -/
theorem boundedRead (turns : List TaggedTurn) (p : Point) :
    through (turns.takeWhile fun t => TurnKey.le t.key p.key) p = through turns p := by
  induction turns with
  | nil => rfl
  | cons t ts ih =>
    cases hle : TurnKey.le t.key p.key
    · have hne : t.key ≠ p.key := by
        intro eq; rw [eq] at hle; simp [TurnKey.le] at hle
      have hnlt : TurnKey.lt t.key p.key = false := by
        cases hlt : TurnKey.lt t.key p.key
        · rfl
        · simp [TurnKey.le, hlt] at hle
      simp [List.takeWhile, hle, through, hne, hnlt]
    · simp [List.takeWhile, hle, through, ih]

def reindexFrom (start : Nat) : List TaggedTurn → List TurnCopy
  | [] => []
  | t :: ts => ⟨start, t.input, t.followups, t.answers⟩ :: reindexFrom (start + 1) ts

def reindex (turns : List TaggedTurn) : List TurnCopy :=
  reindexFrom 0 turns

@[simp] theorem reindexFromLength (start : Nat) (turns : List TaggedTurn) :
    (reindexFrom start turns).length = turns.length := by
  induction turns generalizing start with
  | nil => rfl
  | cons _ ts ih => simp [reindexFrom, ih (start + 1)]

@[simp] theorem reindexLength (turns : List TaggedTurn) :
    (reindex turns).length = turns.length :=
  reindexFromLength 0 turns

theorem reindexFromKeyBounds {start : Nat} {turns : List TaggedTurn} {t : TurnCopy}
    (mem : t ∈ reindexFrom start turns) : start ≤ t.key ∧ t.key < start + turns.length := by
  induction turns generalizing start with
  | nil => simp [reindexFrom] at mem
  | cons _ ts ih =>
    simp only [reindexFrom, List.mem_cons] at mem
    rcases mem with rfl | tailMem
    · simp
    · have ⟨lo, hi⟩ := ih tailMem
      simp only [List.length_cons]
      omega

theorem reindexKeyBound {turns : List TaggedTurn} {t : TurnCopy}
    (mem : t ∈ reindex turns) : t.key < turns.length := by
  have ⟨_, hi⟩ := reindexFromKeyBounds mem
  omega

theorem reindexFromKeysRange' (start : Nat) (turns : List TaggedTurn) :
    (reindexFrom start turns).map TurnCopy.key = List.range' start turns.length := by
  induction turns generalizing start with
  | nil => rfl
  | cons _ ts ih => simp [reindexFrom, List.range', ih (start + 1)]

theorem reindexKeys (turns : List TaggedTurn) :
    (reindex turns).map TurnCopy.key = List.range turns.length := by
  rw [List.range_eq_range']
  exact reindexFromKeysRange' 0 turns

theorem reindexFromPayloads (start : Nat) (turns : List TaggedTurn) :
    (reindexFrom start turns).map (fun t => (t.input, t.followups, t.answers)) =
      turns.map (fun t => (t.input, t.followups, t.answers)) := by
  induction turns generalizing start with
  | nil => rfl
  | cons _ ts ih => simp [reindexFrom, ih (start + 1)]

theorem reindexPayloads (turns : List TaggedTurn) :
    (reindex turns).map (fun t => (t.input, t.followups, t.answers)) =
      turns.map (fun t => (t.input, t.followups, t.answers)) :=
  reindexFromPayloads 0 turns

def install (histories : Histories) (fresh : Actor) (turns : List TaggedTurn) : Histories :=
  fun core => if core = fresh then reindex turns else histories core

/-- Locate a displayed body inside `core`'s inherited turns. Local points are
    rejected here and handled by the local request store instead. -/
def inheritedBody (histories : Histories) (core : Actor) : Point → Option Body
  | .owner (.inherited k) ordinal => do
      let t ← (histories core).find? (fun t => t.key == k)
      (t.input :: t.followups)[ordinal]?
  | .agent (.inherited k) ordinal => do
      let t ← (histories core).find? (fun t => t.key == k)
      t.answers[ordinal]?
  | _ => none

/-- Open one attachment from an inherited message of `core`, scoped strictly to
    the attachments referenced by that inherited message body. -/
def previewInheritedAttachment (read : Nat → Option String) (histories : Histories)
    (core : Actor) (point : Point) (ref : Nat) : Option String := do
  let b ← inheritedBody histories core point
  DL.Native.previewAttachment read b ref

theorem inheritedBodyScoped {histories : Histories} {core : Actor} {point : Point} {b : Body}
    (found : inheritedBody histories core point = some b) :
    ∃ k t, point.key = .inherited k ∧ t ∈ histories core ∧ t.key = k ∧
      (b = t.input ∨ b ∈ t.followups ∨ b ∈ t.answers) := by
  match point with
  | .owner (.local _) _ => simp [inheritedBody] at found
  | .agent (.local _) _ => simp [inheritedBody] at found
  | .owner (.inherited k) ordinal =>
    cases hf : (histories core).find? (fun t => t.key == k) with
    | none => simp [inheritedBody, hf] at found
    | some t =>
      have mem := List.mem_of_find?_eq_some hf
      have hk : t.key = k := by simpa using List.find?_some hf
      simp only [inheritedBody, hf] at found
      change (t.input :: t.followups)[ordinal]? = some b at found
      have bmem : b ∈ t.input :: t.followups := List.mem_of_getElem? found
      rcases List.mem_cons.mp bmem with rfl | hfol
      · exact ⟨k, t, rfl, mem, hk, Or.inl rfl⟩
      · exact ⟨k, t, rfl, mem, hk, Or.inr (Or.inl hfol)⟩
  | .agent (.inherited k) ordinal =>
    cases hf : (histories core).find? (fun t => t.key == k) with
    | none => simp [inheritedBody, hf] at found
    | some t =>
      have mem := List.mem_of_find?_eq_some hf
      have hk : t.key = k := by simpa using List.find?_some hf
      simp only [inheritedBody, hf] at found
      change t.answers[ordinal]? = some b at found
      have bmem : b ∈ t.answers := List.mem_of_getElem? found
      exact ⟨k, t, rfl, mem, hk, Or.inr (Or.inr bmem)⟩

theorem previewInheritedScoped (read : Nat → Option String) (histories : Histories)
    (core : Actor) (point : Point) (ref : Nat) (text : String) :
    previewInheritedAttachment read histories core point ref = some text ↔
      ∃ b, inheritedBody histories core point = some b ∧
        ref ∈ b.attachments ∧ read ref = some text := by
  cases hb : inheritedBody histories core point with
  | none => simp [previewInheritedAttachment, hb]
  | some b =>
    have lhs : previewInheritedAttachment read histories core point ref =
        DL.Native.previewAttachment read b ref := by
      simp [previewInheritedAttachment, hb]
    rw [lhs]
    unfold DL.Native.previewAttachment
    by_cases hmem : ref ∈ b.attachments <;> simp [hmem]

def Plan (d : Device) (s : State) (histories : Histories) (source fresh : Actor)
    (keys : List Nat) (point : Point) (copied : List TaggedTurn) : Prop :=
  (session s source).isSome ∧ sessionStatus s source = .active ∧
    fresh.id = highest s + 1 ∧ Guard d s (.newSession fresh (sessionBinding s source)) ∧
    through (transcript s histories source keys) point = some copied

/-- The new-session event, its public feed reference, and the reindexed copied
    history are committed in one transaction. A failed commit exposes none of them. -/
def commit (s : State) (histories : Histories) (source fresh : Actor)
    (copied : List TaggedTurn) (ok : Bool) : State × Histories :=
  if ok then (.newSession fresh (sessionBinding s source) :: s, install histories fresh copied)
  else (s, histories)

/-- Include all inherited context, newest first. Compression is a Provider
    projection and does not edit the inherited history. -/
def inheritedContext (history : List TurnCopy) := history.reverse

def priorContext (s : State) (histories : Histories) (r : Request) (descending : List Request) :=
  let roots := Editing.priorRoots s r descending
  (roots, inheritedContext (histories r.core))

theorem throughAppend {before after : List TaggedTurn} {t last : TaggedTurn} {p : Point}
    (earlier : ∀ x ∈ before, TurnKey.lt x.key p.key = true) (atPoint : t.key = p.key)
    (cut : cutTurn t p = some last) :
    through (before ++ t :: after) p = some (before ++ [last]) := by
  induction before with
  | nil => simp [through, atPoint, cut]
  | cons x xs ih =>
    have lt := earlier x (.head _)
    simp [through, TurnKey.ne_of_lt lt, lt, ih (fun u hu => earlier u (.tail _ hu))]

structure Contract (d : Device) : Prop where
  inheritedBeforeLocal : ∀ i l,
    TurnKey.lt (.inherited i) (.local l) = true ∧ TurnKey.lt (.local l) (.inherited i) = false
  ownerCut : ∀ t k n, n ≤ t.followups.length → cutTurn t (.owner k n) =
    some { t with followups := t.followups.take n, answers := [] }
  agentCut : ∀ t k n, n < t.answers.length → cutTurn t (.agent k n) =
    some { t with answers := t.answers.take (n + 1) }
  missingPoint : ∀ ts p, (∀ t ∈ ts, t.key ≠ p.key) → through ts p = none
  copiesThrough : ∀ {before after t last p}, (∀ x ∈ before, TurnKey.lt x.key p.key = true) →
    t.key = p.key → cutTurn t p = some last →
    through (before ++ t :: after) p = some (before ++ [last])
  bounded : ∀ ts p,
    through (ts.takeWhile fun t => TurnKey.le t.key p.key) p = through ts p
  reindexedDense : ∀ ts,
    (reindex ts).map TurnCopy.key = List.range ts.length ∧
      ∀ t ∈ reindex ts, t.key < ts.length
  previewScoped : ∀ read h core point ref text,
    previewInheritedAttachment read h core point ref = some text ↔
      ∃ b, inheritedBody h core point = some b ∧ ref ∈ b.attachments ∧ read ref = some text
  failure : ∀ s h a f ts, commit s h a f ts false = (s, h)
  indexedCommit : ∀ {s h a f ts cat ix ref}, Feed.Aligned cat ix s →
    cat ref = .newSession f (sessionBinding s a) →
    Feed.Aligned cat (Feed.appendFact ix (.newSession f (sessionBinding s a)) ref)
      (commit s h a f ts true).1
  success : ∀ {s h a f ks p ts}, Plan d s h a f ks p ts → Reach (model d) s →
    let (next, histories) := commit s h a f ts true
    Reach (model d) next ∧ sessionBinding next f = sessionBinding s a ∧
      sessionStatus next f = .active ∧ histories f = reindex ts ∧
      f ≠ a ∧ session next a = session s a ∧
      (∀ core, core ≠ f → histories core = h core) ∧
      (∀ r, job next r = job s r ∧ phase next r = phase s r) ∧
      (∀ w, active next w = active s w ∧ served next w = served s w)
  contextIncludesInherited : ∀ s h r descending,
    (priorContext s h r descending).2 = (h r.core).reverse

theorem verified (d : Device) : Contract d := by
  constructor
  · intro i l; exact ⟨rfl, rfl⟩
  · intro t k n h; simp [cutTurn, h]
  · intro t k n h; simp [cutTurn, h]
  · intro ts p missing
    induction ts with
    | nil => rfl
    | cons t ts ih =>
      simp [through, missing t (.head _), ih (fun u hu => missing u (.tail _ hu))]
  · exact fun h e c => throughAppend h e c
  · exact boundedRead
  · intro ts; exact ⟨reindexKeys ts, fun _ mem => reindexKeyBound mem⟩
  · exact previewInheritedScoped
  · intros; rfl
  · intro s h a f ts cat ix ref aligned stored
    exact Feed.appendAligned (e := .newSession f (sessionBinding s a)) aligned (fun _ => stored)
  · intro s h a f ks p ts plan reach
    rcases plan with ⟨existsSource, _, _, guard, _⟩
    have existsA : sessionExists s a := by cases hs : sessionExists s a <;> simp_all [session]
    have ne : f ≠ a := by rintro rfl; exact (Nat.not_lt_of_ge (maxCore existsA)) guard.2.1
    dsimp [commit]
    exact ⟨.next reach ⟨guard, rfl⟩, by simp [sessionBinding],
      ActiveSession.freshStatus reach f guard.2.1, by simp [install], ne,
      by simp [session, sessionExists, createdCore, sessionTitle, sessionBinding, sessionStatus, ne],
      fun core ne => by simp [install, ne],
      fun r => ⟨rfl, by rfl⟩, fun w => ⟨rfl, by simp [served]⟩⟩
  · intros; rfl

-- The seed conversation has the same two selectable messages in the native app.
example (text : Welcome.Text) :
    through (transcript (Welcome.history text) (fun _ => []) Welcome.core [0]) (.owner (.local 0) 0) =
      some [⟨.local 0, Welcome.question text, [], []⟩] := rfl

example (text : Welcome.Text) :
    through (transcript (Welcome.history text) (fun _ => []) Welcome.core [0]) (.agent (.local 0) 0) =
      some [⟨.local 0, Welcome.question text, [], [Welcome.answer text]⟩] := rfl

end DL.Runtime.Fork
