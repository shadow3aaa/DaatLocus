import DL.Fork

namespace DL.Runtime.CrossDeviceFork

def formatVersion : Nat := 1

/-- Portable message payload across devices. Attachment contents are carried inline
    by value rather than device-local numeric IDs; device-local `Thread.Link`
    references are omitted by construction so no cross-device dangling link
    can ever be serialized or imported. -/
structure ExportedBody where
  text : String
  attachments : List String
  constraints : List String
  deriving DecidableEq

structure ExportedTurn where
  input : ExportedBody
  followups : List ExportedBody
  answers : List ExportedBody
  deriving DecidableEq

structure ExportedTranscript where
  version : Nat := formatVersion
  title : String
  turns : List ExportedTurn
  deriving DecidableEq

def validExportedBody (b : ExportedBody) : Bool :=
  !b.text.isEmpty || !b.attachments.isEmpty

def validExportedTurn (t : ExportedTurn) : Bool :=
  validExportedBody t.input &&
    t.followups.all validExportedBody &&
    t.answers.all validExportedBody

def validExportedTranscript (tr : ExportedTranscript) : Bool :=
  tr.version == formatVersion &&
    !tr.title.isEmpty &&
    !tr.turns.isEmpty &&
    tr.turns.all validExportedTurn

def exportBody (read : Nat → Option String) (b : Body) : Option ExportedBody := do
  let resolved ← DL.Native.attachmentTexts read b
  let out : ExportedBody := ⟨b.text, resolved, b.constraints⟩
  if validExportedBody out then some out else none

def exportTurn (read : Nat → Option String) (t : Fork.TaggedTurn) : Option ExportedTurn := do
  let input ← exportBody read t.input
  let followups ← t.followups.mapM (exportBody read)
  let answers ← t.answers.mapM (exportBody read)
  some ⟨input, followups, answers⟩

def exportTitle (s : State) (source : Actor) : String :=
  let title := sessionTitle s source
  if title.isEmpty then "Session " ++ toString source.id else title

/-- Export a session transcript sliced through `point`. Active or uncertain jobs
    and tool calls on the source device are never exported; only frozen message
    bodies and resolved attachment contents cross the device boundary. -/
def exportTranscript (read : Nat → Option String) (s : State) (histories : Fork.Histories)
    (source : Actor) (keys : List Nat) (point : Fork.Point) : Option ExportedTranscript :=
  if !(session s source).isSome || sessionStatus s source != .active then none
  else do
    let sliced ← Fork.through (Fork.transcript s histories source keys) point
    let turns ← sliced.mapM (exportTurn read)
    if turns.isEmpty then none
    else some ⟨formatVersion, exportTitle s source, turns⟩

/-- Target-device attachment catalogue and monotonic ID allocator. -/
structure AttachmentStore where
  nextId : Nat := 0
  read : Nat → Option String := fun _ => none

def FreshFrom (read : Nat → Option String) (start : Nat) : Prop :=
  ∀ id, start ≤ id → read id = none

def allocOneAttachment (store : AttachmentStore) (text : String) : AttachmentStore × Nat :=
  let id := store.nextId
  ({ nextId := id + 1
     read := fun k => if k = id then some text else store.read k },
   id)

def allocAttachments (store : AttachmentStore) : List String → AttachmentStore × List Nat
  | [] => (store, [])
  | text :: rest =>
      let (store₁, id) := allocOneAttachment store text
      let (store₂, ids) := allocAttachments store₁ rest
      (store₂, id :: ids)

def materializeBody (store : AttachmentStore) (eb : ExportedBody) : AttachmentStore × Body :=
  let (store', refs) := allocAttachments store eb.attachments
  (store', ⟨eb.text, refs, eb.constraints, []⟩)

def materializeBodyList (store : AttachmentStore) : List ExportedBody → AttachmentStore × List Body
  | [] => (store, [])
  | eb :: rest =>
      let (store₁, b) := materializeBody store eb
      let (store₂, bs) := materializeBodyList store₁ rest
      (store₂, b :: bs)

def materializeTurn (store : AttachmentStore) (idx : Nat) (et : ExportedTurn) :
    AttachmentStore × Fork.TaggedTurn :=
  let (store₁, input) := materializeBody store et.input
  let (store₂, followups) := materializeBodyList store₁ et.followups
  let (store₃, answers) := materializeBodyList store₂ et.answers
  (store₃, ⟨.inherited idx, input, followups, answers⟩)

def materializeTurnsFrom (store : AttachmentStore) (idx : Nat) :
    List ExportedTurn → AttachmentStore × List Fork.TaggedTurn
  | [] => (store, [])
  | et :: rest =>
      let (store₁, t) := materializeTurn store idx et
      let (store₂, ts) := materializeTurnsFrom store₁ (idx + 1) rest
      (store₂, t :: ts)

def materializeTurns (store : AttachmentStore) (turns : List ExportedTurn) :
    AttachmentStore × List Fork.TaggedTurn :=
  materializeTurnsFrom store 0 turns

/-- Chronological durable facts emitted when importing a forked session onto the
    target device. Zero job births, tool registrations, or call issues occur. -/
def importEvents (fresh : Actor) (targetBinding : SessionBinding) (tr : ExportedTranscript) : List Event :=
  [.newSession fresh targetBinding, .renameSession fresh tr.title]

def ImportPlan (d : Device) (s : State) (attStore : AttachmentStore)
    (fresh : Actor) (targetBinding : SessionBinding) (tr : ExportedTranscript) : Prop :=
  validExportedTranscript tr = true ∧
    fresh.id = highest s + 1 ∧
    Guard d s (.newSession fresh targetBinding) ∧
    FreshFrom attStore.read attStore.nextId

/-- The new-session and title facts, densely reindexed inherited turns, and
    newly allocated target-local attachments commit atomically. A failed commit
    exposes none of them. -/
def importCommit (s : State) (histories : Fork.Histories) (attStore : AttachmentStore)
    (fresh : Actor) (targetBinding : SessionBinding) (tr : ExportedTranscript)
    (ok : Bool) : State × Fork.Histories × AttachmentStore :=
  if ok then
    let (attStore', materialized) := materializeTurns attStore tr.turns
    let next := (importEvents fresh targetBinding tr).reverse ++ s
    (next, Fork.install histories fresh materialized, attStore')
  else
    (s, histories, attStore)

def BodyMatches (read : Nat → Option String) (b : Body) (eb : ExportedBody) : Prop :=
  b.text = eb.text ∧
    b.constraints = eb.constraints ∧
    b.threadRefs = [] ∧
    DL.Native.attachmentTexts read b = some eb.attachments

def BodiesMatch (read : Nat → Option String) : List Body → List ExportedBody → Prop
  | [], [] => True
  | b :: bs, eb :: ebs => BodyMatches read b eb ∧ BodiesMatch read bs ebs
  | _, _ => False

def TurnMatches (read : Nat → Option String) (t : Fork.TurnCopy) (et : ExportedTurn) : Prop :=
  BodyMatches read t.input et.input ∧
    BodiesMatch read t.followups et.followups ∧
    BodiesMatch read t.answers et.answers

def TurnsMatch (read : Nat → Option String) : List Fork.TurnCopy → List ExportedTurn → Prop
  | [], [] => True
  | t :: ts, et :: ets => TurnMatches read t et ∧ TurnsMatch read ts ets
  | _, _ => False

theorem exportBodyValid {read : Nat → Option String} {b : Body} {eb : ExportedBody}
    (h : exportBody read b = some eb) :
    validExportedBody eb = true ∧
      eb.text = b.text ∧
      eb.constraints = b.constraints ∧
      DL.Native.attachmentTexts read b = some eb.attachments := by
  cases ha : DL.Native.attachmentTexts read b with
  | none => simp [exportBody, ha] at h
  | some resolved =>
    simp only [exportBody, ha] at h
    change (if validExportedBody ⟨b.text, resolved, b.constraints⟩ then
      some ⟨b.text, resolved, b.constraints⟩ else none) = some eb at h
    by_cases hv : validExportedBody ⟨b.text, resolved, b.constraints⟩ = true
    · simp [hv] at h
      subst h
      exact ⟨hv, rfl, rfl, rfl⟩
    · simp [hv] at h

private theorem mapMAllValid {α β : Type} (f : α → Option β) (valid : β → Bool)
    (step : ∀ a b, f a = some b → valid b = true) :
    ∀ (xs : List α) (ys : List β), xs.mapM f = some ys → ys.all valid = true
  | [], ys, h => by
    simp at h
    subst h
    rfl
  | x :: xs, ys, h => by
    rw [List.mapM_cons] at h
    cases hfx : f x with
    | none => simp [hfx] at h
    | some y =>
      simp only [hfx] at h
      change (do let ys' ← xs.mapM f; pure (y :: ys')) = some ys at h
      cases hfxs : xs.mapM f with
      | none => simp [hfxs] at h
      | some ys' =>
        simp only [hfxs] at h
        injection h with h
        subst h
        simp [List.all_cons, step x y hfx, mapMAllValid f valid step xs ys' hfxs]

theorem exportTurnValid {read : Nat → Option String} {t : Fork.TaggedTurn} {et : ExportedTurn}
    (h : exportTurn read t = some et) : validExportedTurn et = true := by
  cases hi : exportBody read t.input with
  | none => simp [exportTurn, hi] at h
  | some input =>
    cases hf : t.followups.mapM (exportBody read) with
    | none => simp [exportTurn, hi, hf] at h
    | some followups =>
      cases ha : t.answers.mapM (exportBody read) with
      | none => simp [exportTurn, hi, hf, ha] at h
      | some answers =>
        simp only [exportTurn, hi, hf, ha] at h
        change some ⟨input, followups, answers⟩ = some et at h
        injection h with h
        subst h
        have vi := (exportBodyValid hi).1
        have vf := mapMAllValid (exportBody read) validExportedBody
          (fun _ _ hb => (exportBodyValid hb).1) t.followups followups hf
        have va := mapMAllValid (exportBody read) validExportedBody
          (fun _ _ hb => (exportBodyValid hb).1) t.answers answers ha
        simp [validExportedTurn, vi, vf, va]

private theorem defaultTitleNotEmpty (id : Nat) :
    ("Session " ++ toString id).isEmpty = false := by
  cases h : ("Session " ++ toString id).isEmpty
  · rfl
  · have eq : "Session " ++ toString id = "" := String.isEmpty_iff.mp h
    have len := congrArg (fun s => s.toList.length) eq
    simp [String.toList_append] at len

theorem exportTitleNonEmpty (s : State) (source : Actor) :
    (exportTitle s source).isEmpty = false := by
  unfold exportTitle
  by_cases h : (sessionTitle s source).isEmpty = true
  · rw [ite_eq_left h]
    exact defaultTitleNotEmpty source.id
  · rw [ite_eq_right h]
    exact Bool.eq_false_iff.mpr h

theorem exportTranscriptValid {read : Nat → Option String} {s : State}
    {histories : Fork.Histories} {source : Actor} {keys : List Nat}
    {point : Fork.Point} {tr : ExportedTranscript}
    (h : exportTranscript read s histories source keys point = some tr) :
    validExportedTranscript tr = true := by
  unfold exportTranscript at h
  by_cases hcond : (!(session s source).isSome || sessionStatus s source != .active) = true
  · rw [ite_eq_left hcond] at h
    cases h
  · rw [ite_eq_right hcond] at h
    cases hs : Fork.through (Fork.transcript s histories source keys) point with
    | none => simp [hs] at h
    | some sliced =>
      simp only [hs] at h
      change (do
        let turns ← sliced.mapM (exportTurn read)
        if turns.isEmpty then none
        else some ⟨formatVersion, exportTitle s source, turns⟩) = some tr at h
      cases ht : sliced.mapM (exportTurn read) with
      | none => simp [ht] at h
      | some turns =>
        simp only [ht] at h
        change (if turns.isEmpty then none
          else some ⟨formatVersion, exportTitle s source, turns⟩) = some tr at h
        cases hempty : turns.isEmpty with
        | true => simp [hempty] at h
        | false =>
          simp only [hempty, Bool.false_eq_true, ↓reduceIte, Option.some.injEq] at h
          subst h
          have vt := mapMAllValid (exportTurn read) validExportedTurn
            (fun _ _ hturn => exportTurnValid hturn) sliced turns ht
          simp [validExportedTranscript, formatVersion, exportTitleNonEmpty, hempty, vt]

private theorem mapMReadCongr {f g : Nat → Option String} {refs : List Nat}
    (agree : ∀ k ∈ refs, f k = g k) :
    refs.mapM f = refs.mapM g := by
  induction refs with
  | nil => simp
  | cons r rs ih =>
    rw [List.mapM_cons, List.mapM_cons, agree r (.head _),
      ih (fun k hk => agree k (.tail _ hk))]

theorem allocAttachmentsSpec (store : AttachmentStore) (contents : List String) :
    let (store', ids) := allocAttachments store contents
    store.nextId ≤ store'.nextId ∧
      (∀ k < store.nextId, store'.read k = store.read k) ∧
      (∀ k, store'.nextId ≤ k → store'.read k = store.read k) ∧
      (∀ id ∈ ids, store.nextId ≤ id ∧ id < store'.nextId) ∧
      ids.mapM store'.read = some contents := by
  induction contents generalizing store with
  | nil =>
    simp [allocAttachments]
  | cons text rest ih =>
    let store₁ := (allocOneAttachment store text).1
    have ha : allocOneAttachment store text = (store₁, store.nextId) := rfl
    have h1 : store₁.nextId = store.nextId + 1 := rfl
    have hreadSelf : store₁.read store.nextId = some text := by
      simp [store₁, allocOneAttachment]
    have hreadLt : ∀ k < store.nextId, store₁.read k = store.read k := by
      intro k hk
      have ne : k ≠ store.nextId := Nat.ne_of_lt hk
      simp [store₁, allocOneAttachment, ne]
    have hreadGe : ∀ k, store₁.nextId ≤ k → store₁.read k = store.read k := by
      intro k hk
      have ne : k ≠ store.nextId := by omega
      simp [store₁, allocOneAttachment, ne]
    have spec₂ := ih store₁
    rcases h₂ : allocAttachments store₁ rest with ⟨store₂, ids⟩
    simp only [h₂] at spec₂
    obtain ⟨le₂, frameLt₂, frameGe₂, bounds₂, map₂⟩ := spec₂
    simp only [allocAttachments, ha, h₂]
    refine ⟨by omega, ?_, ?_, ?_, ?_⟩
    · intro k hk
      have hk1 : k < store₁.nextId := by omega
      rw [frameLt₂ k hk1, hreadLt k hk]
    · intro k hk
      have hk1 : store₁.nextId ≤ k := by omega
      rw [frameGe₂ k hk, hreadGe k hk1]
    · intro id mem
      rcases List.mem_cons.mp mem with rfl | tailMem
      · exact ⟨Nat.le_refl _, by omega⟩
      · obtain ⟨lo, hi⟩ := bounds₂ id tailMem
        exact ⟨by omega, hi⟩
    · rw [List.mapM_cons]
      have headRead : store₂.read store.nextId = some text := by
        have hk1 : store.nextId < store₁.nextId := by omega
        rw [frameLt₂ store.nextId hk1, hreadSelf]
      change (do
        let y ← store₂.read store.nextId
        let ys ← ids.mapM store₂.read
        pure (y :: ys)) = some (text :: rest)
      rw [headRead, map₂]
      rfl

theorem materializeBodySpec (store : AttachmentStore) (eb : ExportedBody) :
    let (store', b) := materializeBody store eb
    store.nextId ≤ store'.nextId ∧
      (∀ k < store.nextId, store'.read k = store.read k) ∧
      (∀ k, store'.nextId ≤ k → store'.read k = store.read k) ∧
      (∀ ref ∈ b.attachments, ref < store'.nextId) ∧
      BodyMatches store'.read b eb := by
  have spec := allocAttachmentsSpec store eb.attachments
  rcases ha : allocAttachments store eb.attachments with ⟨store', refs⟩
  simp only [ha] at spec
  obtain ⟨le', frameLt, frameGe, bounds, resolved⟩ := spec
  simp only [materializeBody, ha]
  refine ⟨le', frameLt, frameGe, fun ref mem => (bounds ref mem).2, ?_⟩
  exact ⟨rfl, rfl, rfl, resolved⟩

private theorem bodyMatchesMono {read₁ read₂ : Nat → Option String} {bound : Nat}
    {b : Body} {eb : ExportedBody}
    (matched : BodyMatches read₁ b eb)
    (bounded : ∀ ref ∈ b.attachments, ref < bound)
    (frame : ∀ k < bound, read₂ k = read₁ k) :
    BodyMatches read₂ b eb := by
  rcases matched with ⟨ht, hc, href, ha⟩
  refine ⟨ht, hc, href, ?_⟩
  unfold DL.Native.attachmentTexts at ha ⊢
  rw [mapMReadCongr (fun k hk => frame k (bounded k hk))]
  exact ha

private theorem materializeBodyListSpec (store : AttachmentStore) (ebs : List ExportedBody) :
    let (store', bs) := materializeBodyList store ebs
    store.nextId ≤ store'.nextId ∧
      (∀ k < store.nextId, store'.read k = store.read k) ∧
      (∀ k, store'.nextId ≤ k → store'.read k = store.read k) ∧
      (∀ b ∈ bs, ∀ ref ∈ b.attachments, ref < store'.nextId) ∧
      BodiesMatch store'.read bs ebs := by
  induction ebs generalizing store with
  | nil =>
    simp [materializeBodyList, BodiesMatch]
  | cons eb rest ih =>
    have spec₁ := materializeBodySpec store eb
    rcases h₁ : materializeBody store eb with ⟨store₁, b⟩
    simp only [h₁] at spec₁
    obtain ⟨le₁, frameLt₁, frameGe₁, bounds₁, match₁⟩ := spec₁
    have spec₂ := ih store₁
    rcases h₂ : materializeBodyList store₁ rest with ⟨store₂, bs⟩
    simp only [h₂] at spec₂
    obtain ⟨le₂, frameLt₂, frameGe₂, bounds₂, match₂⟩ := spec₂
    simp only [materializeBodyList, h₁, h₂]
    refine ⟨Nat.le_trans le₁ le₂, ?_, ?_, ?_, ?_⟩
    · intro k hk
      rw [frameLt₂ k (Nat.lt_of_lt_of_le hk le₁), frameLt₁ k hk]
    · intro k hk
      rw [frameGe₂ k hk, frameGe₁ k (Nat.le_trans le₂ hk)]
    · intro x mem ref rmem
      rcases List.mem_cons.mp mem with rfl | tailMem
      · exact Nat.lt_of_lt_of_le (bounds₁ ref rmem) le₂
      · exact bounds₂ x tailMem ref rmem
    · exact ⟨bodyMatchesMono match₁ bounds₁ frameLt₂, match₂⟩

private theorem bodiesMatchMono {read₁ read₂ : Nat → Option String} {bound : Nat}
    {bs : List Body} {ebs : List ExportedBody}
    (matched : BodiesMatch read₁ bs ebs)
    (bounded : ∀ b ∈ bs, ∀ ref ∈ b.attachments, ref < bound)
    (frame : ∀ k < bound, read₂ k = read₁ k) :
    BodiesMatch read₂ bs ebs := by
  induction bs generalizing ebs with
  | nil =>
    cases ebs <;> simp_all [BodiesMatch]
  | cons b bs ih =>
    cases ebs with
    | nil => simp [BodiesMatch] at matched
    | cons eb ebs =>
      exact ⟨bodyMatchesMono matched.1 (fun ref hm => bounded b (.head _) ref hm) frame,
        ih matched.2 (fun x hx ref hm => bounded x (.tail _ hx) ref hm)⟩

private theorem materializeTurnSpec (store : AttachmentStore) (idx : Nat) (et : ExportedTurn) :
    let (store', t) := materializeTurn store idx et
    store.nextId ≤ store'.nextId ∧
      (∀ k < store.nextId, store'.read k = store.read k) ∧
      (∀ k, store'.nextId ≤ k → store'.read k = store.read k) ∧
      (∀ ref ∈ t.input.attachments, ref < store'.nextId) ∧
      (∀ b ∈ t.followups, ∀ ref ∈ b.attachments, ref < store'.nextId) ∧
      (∀ b ∈ t.answers, ∀ ref ∈ b.attachments, ref < store'.nextId) ∧
      BodyMatches store'.read t.input et.input ∧
      BodiesMatch store'.read t.followups et.followups ∧
      BodiesMatch store'.read t.answers et.answers := by
  have spec₁ := materializeBodySpec store et.input
  rcases h₁ : materializeBody store et.input with ⟨s₁, input⟩
  simp only [h₁] at spec₁
  obtain ⟨le₁, frameLt₁, frameGe₁, bounds₁, match₁⟩ := spec₁
  have spec₂ := materializeBodyListSpec s₁ et.followups
  rcases h₂ : materializeBodyList s₁ et.followups with ⟨s₂, followups⟩
  simp only [h₂] at spec₂
  obtain ⟨le₂, frameLt₂, frameGe₂, bounds₂, match₂⟩ := spec₂
  have spec₃ := materializeBodyListSpec s₂ et.answers
  rcases h₃ : materializeBodyList s₂ et.answers with ⟨s₃, answers⟩
  simp only [h₃] at spec₃
  obtain ⟨le₃, frameLt₃, frameGe₃, bounds₃, match₃⟩ := spec₃
  simp only [materializeTurn, h₁, h₂, h₃]
  refine ⟨Nat.le_trans le₁ (Nat.le_trans le₂ le₃), ?_, ?_, ?_, ?_, bounds₃, ?_, ?_, match₃⟩
  · intro k hk
    have hk₁ : k < s₁.nextId := Nat.lt_of_lt_of_le hk le₁
    have hk₂ : k < s₂.nextId := Nat.lt_of_lt_of_le hk₁ le₂
    rw [frameLt₃ k hk₂, frameLt₂ k hk₁, frameLt₁ k hk]
  · intro k hk
    have hk₂ : s₂.nextId ≤ k := Nat.le_trans le₃ hk
    have hk₁ : s₁.nextId ≤ k := Nat.le_trans le₂ hk₂
    rw [frameGe₃ k hk, frameGe₂ k hk₂, frameGe₁ k hk₁]
  · intro ref rmem
    exact Nat.lt_of_lt_of_le (bounds₁ ref rmem) (Nat.le_trans le₂ le₃)
  · intro b bmem ref rmem
    exact Nat.lt_of_lt_of_le (bounds₂ b bmem ref rmem) le₃
  · have match₁₂ := bodyMatchesMono match₁ bounds₁ frameLt₂
    exact bodyMatchesMono match₁₂
      (fun ref rmem => Nat.lt_of_lt_of_le (bounds₁ ref rmem) le₂) frameLt₃
  · exact bodiesMatchMono match₂ bounds₂ frameLt₃

private theorem turnsMatchMono {read₁ read₂ : Nat → Option String} {bound : Nat}
    {ts : List Fork.TurnCopy} {ets : List ExportedTurn}
    (matched : TurnsMatch read₁ ts ets)
    (bounded : ∀ t ∈ ts,
      (∀ ref ∈ t.input.attachments, ref < bound) ∧
      (∀ b ∈ t.followups, ∀ ref ∈ b.attachments, ref < bound) ∧
      (∀ b ∈ t.answers, ∀ ref ∈ b.attachments, ref < bound))
    (frame : ∀ k < bound, read₂ k = read₁ k) :
    TurnsMatch read₂ ts ets := by
  induction ts generalizing ets with
  | nil =>
    cases ets <;> simp_all [TurnsMatch]
  | cons t ts ih =>
    cases ets with
    | nil => simp [TurnsMatch] at matched
    | cons et ets =>
      obtain ⟨bi, bf, ba⟩ := bounded t (.head _)
      refine ⟨⟨bodyMatchesMono matched.1.1 bi frame,
        bodiesMatchMono matched.1.2.1 bf frame,
        bodiesMatchMono matched.1.2.2 ba frame⟩,
        ih matched.2 (fun u hu => bounded u (.tail _ hu))⟩

private theorem materializeTurnsFromSpec (store : AttachmentStore) (idx : Nat)
    (ets : List ExportedTurn) :
    let (store', tagged) := materializeTurnsFrom store idx ets
    let reindexed := Fork.reindexFrom idx tagged
    tagged.length = ets.length ∧
      store.nextId ≤ store'.nextId ∧
      (∀ k < store.nextId, store'.read k = store.read k) ∧
      (∀ k, store'.nextId ≤ k → store'.read k = store.read k) ∧
      (∀ t ∈ reindexed,
        (∀ ref ∈ t.input.attachments, ref < store'.nextId) ∧
        (∀ b ∈ t.followups, ∀ ref ∈ b.attachments, ref < store'.nextId) ∧
        (∀ b ∈ t.answers, ∀ ref ∈ b.attachments, ref < store'.nextId)) ∧
      TurnsMatch store'.read reindexed ets := by
  induction ets generalizing store idx with
  | nil =>
    simp [materializeTurnsFrom, Fork.reindexFrom, TurnsMatch]
  | cons et rest ih =>
    have spec₁ := materializeTurnSpec store idx et
    rcases h₁ : materializeTurn store idx et with ⟨s₁, t⟩
    simp only [h₁] at spec₁
    obtain ⟨le₁, frameLt₁, frameGe₁, bi₁, bf₁, ba₁, mi₁, mf₁, ma₁⟩ := spec₁
    have spec₂ := ih s₁ (idx + 1)
    rcases h₂ : materializeTurnsFrom s₁ (idx + 1) rest with ⟨s₂, ts⟩
    simp only [h₂] at spec₂
    obtain ⟨len₂, le₂, frameLt₂, frameGe₂, bounds₂, match₂⟩ := spec₂
    simp only [materializeTurnsFrom, h₁, h₂, Fork.reindexFrom]
    refine ⟨by simp [len₂], Nat.le_trans le₁ le₂, ?_, ?_, ?_, ?_⟩
    · intro k hk
      rw [frameLt₂ k (Nat.lt_of_lt_of_le hk le₁), frameLt₁ k hk]
    · intro k hk
      rw [frameGe₂ k hk, frameGe₁ k (Nat.le_trans le₂ hk)]
    · intro u mem
      rcases List.mem_cons.mp mem with rfl | tailMem
      · exact ⟨fun ref hm => Nat.lt_of_lt_of_le (bi₁ ref hm) le₂,
          fun b hb ref hm => Nat.lt_of_lt_of_le (bf₁ b hb ref hm) le₂,
          fun b hb ref hm => Nat.lt_of_lt_of_le (ba₁ b hb ref hm) le₂⟩
      · exact bounds₂ u tailMem
    · refine ⟨⟨bodyMatchesMono mi₁ bi₁ frameLt₂,
        bodiesMatchMono mf₁ bf₁ frameLt₂,
        bodiesMatchMono ma₁ ba₁ frameLt₂⟩, match₂⟩

theorem materializeTurnsSpec (store : AttachmentStore) (turns : List ExportedTurn) :
    let (store', tagged) := materializeTurns store turns
    let reindexed := Fork.reindex tagged
    tagged.length = turns.length ∧
      store.nextId ≤ store'.nextId ∧
      (∀ k < store.nextId, store'.read k = store.read k) ∧
      (∀ k, store'.nextId ≤ k → store'.read k = store.read k) ∧
      TurnsMatch store'.read reindexed turns := by
  have spec := materializeTurnsFromSpec store 0 turns
  rcases hm : materializeTurnsFrom store 0 turns with ⟨store', tagged⟩
  simp only [hm] at spec
  obtain ⟨len, le', flt, fge, _, tm⟩ := spec
  simp only [materializeTurns, hm]
  exact ⟨len, le', flt, fge, tm⟩

theorem freshPreserved {store : AttachmentStore} {turns : List ExportedTurn}
    (fresh : FreshFrom store.read store.nextId) :
    let (store', _) := materializeTurns store turns
    FreshFrom store'.read store'.nextId ∧
      ∀ k v, store.read k = some v → store'.read k = some v := by
  have spec := materializeTurnsSpec store turns
  rcases hm : materializeTurns store turns with ⟨store', tagged⟩
  simp only [hm] at spec ⊢
  obtain ⟨_, le', flt, fge, _⟩ := spec
  refine ⟨?_, ?_⟩
  · intro id hid
    rw [fge id hid]
    exact fresh id (Nat.le_trans le' hid)
  · intro k v hkv
    rcases Nat.lt_or_ge k store.nextId with hlt | hge
    · rw [flt k hlt, hkv]
    · have hnone := fresh k hge
      rw [hnone] at hkv
      cases hkv

private theorem bodiesNoThreadRefs {read : Nat → Option String}
    {bs : List Body} {ebs : List ExportedBody}
    (matched : BodiesMatch read bs ebs) :
    ∀ b ∈ bs, b.threadRefs = [] := by
  induction bs generalizing ebs with
  | nil => intro _ mem; cases mem
  | cons b bs ih =>
    cases ebs with
    | nil => simp [BodiesMatch] at matched
    | cons eb ebs =>
      intro x mem
      rcases List.mem_cons.mp mem with rfl | tailMem
      · exact matched.1.2.2.1
      · exact ih matched.2 x tailMem

theorem turnsNoThreadRefs {read : Nat → Option String}
    {ts : List Fork.TurnCopy} {ets : List ExportedTurn}
    (matched : TurnsMatch read ts ets) :
    ∀ t ∈ ts, t.input.threadRefs = [] ∧
      (∀ b ∈ t.followups, b.threadRefs = []) ∧
      (∀ b ∈ t.answers, b.threadRefs = []) := by
  induction ts generalizing ets with
  | nil => intro _ mem; cases mem
  | cons t ts ih =>
    cases ets with
    | nil => simp [TurnsMatch] at matched
    | cons et ets =>
      intro x mem
      rcases List.mem_cons.mp mem with rfl | tailMem
      · exact ⟨matched.1.1.2.2.1,
          bodiesNoThreadRefs matched.1.2.1,
          bodiesNoThreadRefs matched.1.2.2⟩
      · exact ih matched.2 x tailMem

theorem importStage {d : Device} {s : State} {attStore : AttachmentStore}
    {fresh : Actor} {targetBinding : SessionBinding} {tr : ExportedTranscript}
    (plan : ImportPlan d s attStore fresh targetBinding tr) :
    Editing.Stage d s (importEvents fresh targetBinding tr)
      ((importEvents fresh targetBinding tr).reverse ++ s) := by
  rcases plan with ⟨hvalid, _, guardNew, _⟩
  have htitleNe : tr.title ≠ "" := by
    simp only [validExportedTranscript, Bool.and_eq_true] at hvalid
    have hne : (!tr.title.isEmpty) = true := hvalid.1.1.2
    intro hEmpty
    rw [hEmpty] at hne
    simp at hne
  let s₁ := Event.newSession fresh targetBinding :: s
  have guardRename : Guard d s₁ (.renameSession fresh tr.title) := by
    refine ⟨guardNew.1, ?_, htitleNe⟩
    simp [s₁, session, sessionExists, createdCore]
  exact .next guardNew (.next guardRename (.done _))

structure Contract (d : Device) : Prop where
  exportValid :
    (∀ read b eb, exportBody read b = some eb → validExportedBody eb = true) ∧
    (∀ read t et, exportTurn read t = some et → validExportedTurn et = true) ∧
    (∀ read s histories source keys point tr,
      exportTranscript read s histories source keys point = some tr →
      validExportedTranscript tr = true)
  attachmentsPreserved :
    (∀ srcRead b eb store,
      exportBody srcRead b = some eb →
      let (store', b') := materializeBody store eb
      b'.text = b.text ∧ b'.constraints = b.constraints ∧
        DL.Native.attachmentTexts store'.read b' = DL.Native.attachmentTexts srcRead b) ∧
    (∀ s histories attStore fresh targetBinding tr,
      FreshFrom attStore.read attStore.nextId →
      let (_, histories', attStore') := importCommit s histories attStore fresh targetBinding tr true
      TurnsMatch attStore'.read (histories' fresh) tr.turns ∧
        FreshFrom attStore'.read attStore'.nextId ∧
        (∀ k v, attStore.read k = some v → attStore'.read k = some v))
  noCrossDeviceThreadRefs :
    ∀ s histories attStore fresh targetBinding tr,
      let (_, histories', _) := importCommit s histories attStore fresh targetBinding tr true
      ∀ t ∈ histories' fresh,
        t.input.threadRefs = [] ∧
          (∀ b ∈ t.followups, b.threadRefs = []) ∧
          (∀ b ∈ t.answers, b.threadRefs = [])
  disjointInheritedKeys :
    ∀ s histories attStore fresh targetBinding tr,
      let (_, histories', _) := importCommit s histories attStore fresh targetBinding tr true
      (histories' fresh).map Fork.TurnCopy.key = List.range tr.turns.length ∧
        ∀ t ∈ histories' fresh,
          t.key < tr.turns.length ∧
            ∀ locKey, Fork.TurnKey.lt (.inherited t.key) (.local locKey) = true ∧
              Fork.TurnKey.inherited t.key ≠ Fork.TurnKey.local locKey
  failureAtomic :
    ∀ s histories attStore fresh targetBinding tr,
      importCommit s histories attStore fresh targetBinding tr false = (s, histories, attStore)
  successSessionActive :
    ∀ {s histories attStore fresh targetBinding tr},
      ImportPlan d s attStore fresh targetBinding tr →
      Reach (model d) s →
      let (next, histories', _) := importCommit s histories attStore fresh targetBinding tr true
      Reach (model d) next ∧
        Editing.Stage d s (importEvents fresh targetBinding tr) next ∧
        (session next fresh).isSome = true ∧
        sessionStatus next fresh = .active ∧
        sessionBinding next fresh = targetBinding ∧
        sessionTitle next fresh = tr.title ∧
        (∀ core, core ≠ fresh → session next core = session s core ∧ histories' core = histories core)
  zeroJobOrCallReplay :
    ∀ s histories attStore fresh targetBinding tr,
      let (next, _, _) := importCommit s histories attStore fresh targetBinding tr true
      (∀ r, job next r = job s r ∧ phase next r = phase s r) ∧
        (∀ w, active next w = active s w ∧ served next w = served s w) ∧
        (∀ c, permit next c = permit s c ∧
          (.issue c ∈ next ↔ .issue c ∈ s) ∧
          (.registerCall c ∈ next ↔ .registerCall c ∈ s))

theorem verified (d : Device) : Contract d := by
  constructor
  · exact ⟨fun _ _ _ h => (exportBodyValid h).1,
      fun _ _ _ h => exportTurnValid h,
      fun _ _ _ _ _ _ _ h => exportTranscriptValid h⟩
  · constructor
    · intro srcRead b eb store hexp
      obtain ⟨_, htext, hcon, hres⟩ := exportBodyValid hexp
      have spec := materializeBodySpec store eb
      rcases hm : materializeBody store eb with ⟨store', b'⟩
      simp only [hm] at spec ⊢
      obtain ⟨_, _, _, _, hmatch⟩ := spec
      rcases hmatch with ⟨mt, mc, _, ma⟩
      exact ⟨mt.trans htext, mc.trans hcon, ma.trans hres.symm⟩
    · intro s histories attStore fresh targetBinding tr hfresh
      have spec := materializeTurnsSpec attStore tr.turns
      have fp := freshPreserved (store := attStore) (turns := tr.turns) hfresh
      rcases hm : materializeTurns attStore tr.turns with ⟨attStore', tagged⟩
      simp only [hm] at spec fp
      obtain ⟨_, _, _, _, hmatch⟩ := spec
      obtain ⟨hfresh', hkeep⟩ := fp
      simp only [importCommit, ↓reduceIte, hm, Fork.install]
      exact ⟨hmatch, hfresh', hkeep⟩
  · intro s histories attStore fresh targetBinding tr
    have spec := materializeTurnsSpec attStore tr.turns
    rcases hm : materializeTurns attStore tr.turns with ⟨attStore', tagged⟩
    simp only [hm] at spec
    obtain ⟨_, _, _, _, hmatch⟩ := spec
    simp only [importCommit, ↓reduceIte, hm, Fork.install]
    exact turnsNoThreadRefs hmatch
  · intro s histories attStore fresh targetBinding tr
    have spec := materializeTurnsSpec attStore tr.turns
    rcases hm : materializeTurns attStore tr.turns with ⟨attStore', tagged⟩
    simp only [hm] at spec
    obtain ⟨hlen, _, _, _, _⟩ := spec
    simp only [importCommit, ↓reduceIte, hm, Fork.install]
    refine ⟨?_, ?_⟩
    · rw [Fork.reindexKeys, hlen]
    · intro t mem
      have hbound : t.key < tr.turns.length := by
        rw [← hlen]
        exact Fork.reindexKeyBound mem
      exact ⟨hbound, fun _ => ⟨rfl, fun h => Fork.TurnKey.noConfusion h⟩⟩
  · intros; rfl
  · intro s histories attStore fresh targetBinding tr plan reach
    have stage := importStage plan
    have reachNext := Editing.stageReach reach stage
    rcases plan with ⟨_, _, guardNew, _⟩
    dsimp only [importCommit]
    refine ⟨reachNext, stage, ?_, ?_, ?_, ?_, ?_⟩
    · simp [importEvents, session, sessionExists, createdCore]
    · have baseStatus := ActiveSession.freshStatus reach fresh guardNew.2.1
      simpa [importEvents, sessionStatus] using baseStatus
    · simp [importEvents, sessionBinding]
    · simp [importEvents, sessionTitle]
    · intro core ne
      have ne' : fresh ≠ core := ne.symm
      refine ⟨?_, ?_⟩
      · simp [importEvents, session, sessionExists, createdCore, sessionTitle,
          sessionBinding, sessionStatus, ne']
      · simp [Fork.install, ne]
  · intro s histories attStore fresh targetBinding tr
    dsimp only [importCommit, importEvents]
    refine ⟨?_, ?_, ?_⟩
    · intro r
      have hjob1 : job (.newSession fresh targetBinding :: s) r = job s r := rfl
      have hjob2 : job (.renameSession fresh tr.title :: .newSession fresh targetBinding :: s) r =
          job s r := rfl
      have hph1 : phase (.newSession fresh targetBinding :: s) r = phase s r :=
        neutralPhase rfl rfl (by simp)
      have hph2 : phase (.renameSession fresh tr.title :: .newSession fresh targetBinding :: s) r =
          phase (.newSession fresh targetBinding :: s) r :=
        neutralPhase rfl rfl (by simp)
      exact ⟨hjob2, hph2.trans hph1⟩
    · intro w
      exact ⟨rfl, by simp [served]⟩
    · intro c
      exact ⟨rfl, by simp, by simp⟩

end DL.Runtime.CrossDeviceFork
