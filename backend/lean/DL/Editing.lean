import DL.Adapter

namespace DL.Runtime.Editing

def reviseBody (b : Body) (text : String) : Body := { b with text := text }

def inputs (s : State) (r : Request) : List Body :=
  match original s r with
  | none => []
  | some b => (b :: followBodies s r).zipIdx |>.map fun (body,n) => effective s r n body

def replacement (s : State) (r : Request) (n : Nat) (text : String) : Option (List Body) := do
  let b ← bodyAt s r n
  return (inputs s r).take n ++ [reviseBody b text]

def hidden (s : State) (r : Request) : Bool := s.any fun e => match e with
  | .redoFrom c lo _ hi _ => c == r.core && lo ≤ r.rootKey && r.rootKey < hi
  | _ => false

def activeRequests (s : State) (core : Actor) (requests : List Request) : List Request :=
  requests.filter fun r => r.core == core && !hidden s r

def priorRoots (s : State) (r : Request) (descending : List Request) :=
  Adapter.priorTurns r.core r.rootKey (activeRequests s r.core descending)

theorem hiddenSpec (s : State) (r : Request) : hidden s r = true ↔ superseded s r := by
  unfold hidden superseded
  rw [List.any_eq_true]
  constructor
  · rintro ⟨e,member,test⟩
    cases e <;> simp at test
    case redoFrom c lo n hi text => exact ⟨c,lo,n,hi,text,member,⟨test.1.1.symm,test.1.2,test.2⟩⟩
  · rintro ⟨a,lo,n,hi,text,member,h⟩
    exact ⟨_,member,by simp [h.1,h.2.1,h.2.2]⟩

theorem supersededExcluded {s r q descending} (old : superseded s q) :
    q ∉ priorRoots s r descending := by
  intro included
  have root := (List.mem_filter.mp included).1
  have visible := (List.mem_filter.mp root).2
  simp [(hiddenSpec s q).2 old] at visible

/-- A newer cut absorbs any older interval starting at or after its start.
    This justifies discarding those intervals in the ordered cut index. -/
theorem absorbsCut {a lo hi start stop r} (left : lo ≤ start) (right : stop ≤ hi)
    (old : inCut a start stop r) : inCut a lo hi r :=
  ⟨old.1,Nat.le_trans left old.2.1,Nat.lt_of_lt_of_le old.2.2 right⟩

/-- Captured data becomes an immutable value before handing it to the provider.
    Workers keep their delegated instructions and also receive the root inputs. -/
structure Prompt where
  current : List Body
  root : Option (List Body)
  prior : List (List Body × Option Phase)

def prompt (s : State) (r : Request) (descending : List Request) : Prompt :=
  ⟨inputs s r, if r = .root r.core r.rootKey then none else some (inputs s (.root r.core r.rootKey)),
   (priorRoots s r descending).map
     fun q => (inputs s q, phase s q)⟩

def stopRequest (s : State) (r : Request) : List Event :=
  (match phase s r with
   | some .queued | some .running | some (.waiting _) | some (.resumable _) => [.cancelIntent r, .cancel r]
   | _ => []) ++ (owningTurn s r).toList.map Event.endTurn

def stopCut (s : State) (a : Actor) (cut : Nat) (requests : List Request) : List Event :=
  requests.flatMap fun r =>
    if r.core = a ∧ cut ≤ r.rootKey ∧ r.rootKey < s.length then stopRequest s r else []

def redoPlan (s : State) (a : Actor) (cut n : Nat) (text : String) (requests : List Request) :
    Option (Request × List Event) := do
  let first :: rest ← replacement s (.root a cut) n text | none
  let stop := stopCut s a cut requests
  let fresh := s.length + stop.length + 1
  let r := Request.root a fresh
  return (r, stop ++ [.redoFrom a cut n fresh text, .accept a fresh first r] ++ rest.map (Event.follow r a))

/-- New snapshots include the edit indexes. An intact legacy snapshot is a
    prefix from before these events existed; its edit indexes start empty. -/
def editFact : Event → Bool
  | .reviseMessage .. | .redoFrom .. => true
  | _ => false

def editFacts (s : State) := s.filter editFact

theorem legacyReplay (prefixState suffix : State) (legacy : editFacts prefixState = []) :
    editFacts (suffix ++ prefixState) = editFacts suffix := by
  simp [editFacts,List.filter_append,show prefixState.filter editFact = [] from legacy]

/-- The single writer checks each event against the preceding staged state.
    Neither that state nor the public index is installed before SQLite commits. -/
inductive Stage (d : Device) : State → List Event → State → Prop where
  | done (s) : Stage d s [] s
  | next : Guard d s e → Stage d (e::s) es t → Stage d s (e::es) t

theorem stageReach {d s es t} (rs : Reach (model d) s) (checked : Stage d s es t) : Reach (model d) t := by
  induction checked with
  | done => exact rs
  | next ok _ ih => exact ih (.next rs ⟨ok,rfl⟩)

theorem stageFacts {d s es t} (checked : Stage d s es t) : t = es.reverse ++ s := by
  induction checked with
  | done => rfl
  | next _ _ ih => simpa [List.reverse_cons,List.append_assoc] using ih

def indexBatch (ix : Feed.Index) (facts : List (Event × Feed.Ref)) : Feed.Index :=
  facts.foldl (fun ix (e,ref) => Feed.appendFact ix e ref) ix

theorem stageIndex {d s es t} (checked : Stage d s es t) (cat : Feed.Ref → Event)
    (ix : Feed.Index) (facts : List (Event × Feed.Ref)) (aligned : Feed.Aligned cat ix s)
    (events : facts.map Prod.fst = es) (stored : ∀ p ∈ facts, publicFact p.1 → cat p.2 = p.1) :
    Feed.Aligned cat (indexBatch ix facts) t := by
  induction checked generalizing ix facts with
  | done => cases facts <;> simp_all [indexBatch]
  | @next s e es t ok _ ih =>
    cases facts with
    | nil => simp at events
    | cons p ps =>
      obtain ⟨rfl,h⟩ := List.cons.inj events
      exact ih (Feed.appendFact ix p.1 p.2) ps (Feed.appendAligned aligned (stored p (.head _))) h
        (fun q hq => stored q (.tail _ hq))

theorem hotChange (s : State) (a : Actor) (k n : Nat) (text : String) (b : Body) :
    effective (.reviseMessage a k n text :: s) (.root a k) n b = reviseBody b text := by
  simp [effective,revisedText,reviseBody]

theorem hotOther (s : State) (a c : Actor) (k n key i : Nat) (text : String) (b : Body)
    (other : (c,key,i) ≠ (a,k,n)) :
    effective (.reviseMessage a k n text :: s) (.root c key) i b = effective s (.root c key) i b := by
  have ne : ¬ (c = a ∧ key = k ∧ i = n) := by simpa using other
  simp [effective,revisedText,ne]

theorem hotDoesNotReschedule (s : State) (a : Actor) (k n : Nat) (text : String) :
    let t := Event.reviseMessage a k n text :: s
    directory t = directory s ∧ (∀ w, served t w = served s w ∧ active t w = active s w) ∧
      (∀ r, phase t r = phase s r) ∧ view t = view s := by
  dsimp only
  refine ⟨rfl,fun _ => ⟨by simp [served],rfl⟩,
    fun _ => neutralPhase rfl rfl (by simp),?_⟩
  simp [view,job,directory,birth,sessionExists,createdCore,neutralPhase (e := .reviseMessage a k n text) rfl rfl (by simp)]

theorem redoCuts {d s a cut n fresh text} (ok : Guard d s (.redoFrom a cut n fresh text)) :
    let t := Event.redoFrom a cut n fresh text :: s
    (∀ r, superseded t r ↔ superseded s r ∨ inCut a cut fresh r) ∧
    (∀ r, inCut a cut fresh r → ¬ live t r ∧ ∀ src, ¬ owns t src r) ∧
    (∀ c, inCut a cut fresh c.request → .registerCall c ∈ s → ∃ o, .receive c o ∈ s) := by
  dsimp only
  have quiet := ok.2.2.2.2.2
  refine ⟨?_,?_,quiet.2⟩
  · intro r; unfold superseded; simp only [List.mem_cons]; grind
  · intro r cutR
    have same : phase (.redoFrom a cut n fresh text :: s) r = phase s r := neutralPhase rfl rfl (by simp)
    exact ⟨by simpa [live,same] using (quiet.1 r cutR).1,
      fun src => (quiet.1 r cutR).2 src⟩

theorem redoRejectsUnsettled {d s a cut n fresh text c} (inSuffix : inCut a cut fresh c.request)
    (reserved : .registerCall c ∈ s) (unresolved : ∀ o, .receive c o ∉ s) :
    ¬ Enabled (model d) s (.redoFrom a cut n fresh text) := by
  rintro ⟨_,g,_⟩
  obtain ⟨o,done⟩ := g.2.2.2.2.2.2 c inSuffix reserved
  exact unresolved o done

theorem terminalStays {d s e t r p} (step : (model d).step s e t)
    (found : phase s r = some p) (dead : ¬ p.live) : phase t r = some p := by
  cases p with
  | cancelled => exact sticky step found
  | finished o =>
    obtain ⟨g,rfl⟩ := step
    obtain ⟨j,hj⟩ := phase_has_job found
    have notLive : ¬ live s r := by
      rintro ⟨p,hp,h⟩; rw [found] at hp; cases hp; exact h
    have mark : s.findSome? (fun e => phaseChange e r) = some (.finished o) := by
      cases hm : s.findSome? (fun e => phaseChange e r) with
      | none => simp [phase,hj,hm] at found; split at found <;> contradiction
      | some p => simp [phase,hj,hm] at found
                  cases p <;> simp [resolvePhase] at found ⊢
                  · split at found <;> contradiction
                  · exact found
    have noMark : phaseChange e r = none := by
      cases e <;> simp [phaseChange] <;>
        try (intro eq; subst_vars; simp [Guard,notLive,found] at g)
      case publish p dest notice src =>
        cases notice <;> simp; intro eq; subst_vars; exact notLive g.2.1
    simp [phase,preserved (e := e) hj,noMark,mark,resolvePhase]
  | _ => exact False.elim (dead trivial)

theorem noLateActions {d s t r p} (found : phase s r = some p) (dead : ¬ p.live)
    (later : Steps (fun s t => ∃ e, (model d).step s e t) s t) :
    phase t r = some p ∧
    (∀ dest notice src, ¬ Enabled (model d) t (.publish r dest notice src)) ∧
    (∀ c, c.request = r → ¬ Enabled (model d) t (.issue c)) := by
  have persist {u v} (path : Steps (fun s t => ∃ e, (model d).step s e t) u v) :
      phase u r = some p → phase v r = some p := by
    induction path with
    | refl => exact id
    | cons next _ ih => obtain ⟨_,step⟩ := next; exact fun old => ih (terminalStays step old dead)
  have final := persist later found
  have blocked : ¬ live t r := by
    rintro ⟨q,hq,liveQ⟩; rw [final] at hq; cases hq; exact dead liveQ
  exact ⟨final,fun _ _ _ ⟨_,g,_⟩ => blocked g.2.1,
    fun c h ⟨_,g,_⟩ => blocked (h ▸ g.1)⟩

theorem priorRootsBound (s : State) (r : Request) (descending : List Request) :
    (priorRoots s r descending).length ≤ (activeRequests s r.core descending).length := by
  exact List.length_filter_le _ _

theorem replacementKeepsPrefix {s r n text b} (found : bodyAt s r n = some b) :
    replacement s r n text = some ((inputs s r).take n ++ [reviseBody b text]) := by
  simp [replacement,found]

theorem redoRecords {d s a cut n text requests fresh es t}
    (built : redoPlan s a cut n text requests = some (.root a fresh,es)) (checked : Stage d s es t) :
    .redoFrom a cut n fresh text ∈ t ∧
    (∀ r, inCut a cut fresh r → superseded t r) ∧
    ∃ b, .accept a fresh b (.root a fresh) ∈ t := by
  cases h : replacement s (.root a cut) n text with
  | none => simp [redoPlan,h] at built
  | some bs => cases bs with
    | nil => simp [redoPlan,h] at built
    | cons b bs =>
      simp [redoPlan,h] at built
      obtain ⟨eq,rfl⟩ := built; cases eq
      rw [stageFacts checked]
      let f := s.length + (stopCut s a cut requests).length + 1
      have mark : Event.redoFrom a cut n f text ∈
          (stopCut s a cut requests ++ (.redoFrom a cut n f text ::
            .accept a f b (.root a f) :: bs.map (Event.follow (.root a f) a))).reverse ++ s := by simp
      exact ⟨mark,fun r hr => ⟨a,cut,n,_,text,mark,hr⟩,b,by simp⟩

structure Contract (d : Device) : Prop where
  newText : ∀ s a k n text b, effective (.reviseMessage a k n text :: s) (.root a k) n b = reviseBody b text
  otherText : ∀ s a c k n key i text b, (c,key,i) ≠ (a,k,n) →
    effective (.reviseMessage a k n text :: s) (.root c key) i b = effective s (.root c key) i b
  hotNeutral : ∀ s a k n text, let t := Event.reviseMessage a k n text :: s
    directory t = directory s ∧ (∀ w, served t w = served s w ∧ active t w = active s w) ∧
      (∀ r, phase t r = phase s r) ∧ view t = view s
  protectedCut : ∀ {s a cut n fresh text c}, inCut a cut fresh c.request →
    .registerCall c ∈ s → (∀ o, .receive c o ∉ s) → ¬ Enabled (model d) s (.redoFrom a cut n fresh text)
  cut : ∀ {s a cut n fresh text}, Guard d s (.redoFrom a cut n fresh text) →
    let t := Event.redoFrom a cut n fresh text :: s
    (∀ r, superseded t r ↔ superseded s r ∨ inCut a cut fresh r) ∧
    (∀ r, inCut a cut fresh r → ¬ live t r ∧ ∀ src, ¬ owns t src r) ∧
    (∀ c, inCut a cut fresh c.request → .registerCall c ∈ s → ∃ o, .receive c o ∈ s)
  noLate : ∀ {s t r p}, phase s r = some p → ¬ p.live →
    Steps (fun s t => ∃ e, (model d).step s e t) s t → phase t r = some p ∧
    (∀ dest notice src, ¬ Enabled (model d) t (.publish r dest notice src)) ∧
    (∀ c, c.request = r → ¬ Enabled (model d) t (.issue c))
  keepsPrefix : ∀ {s r n text b}, bodyAt s r n = some b →
    replacement s r n text = some ((inputs s r).take n ++ [reviseBody b text])
  contextLimit : ∀ s r descending,
    (priorRoots s r descending).length ≤ (activeRequests s r.core descending).length
  historyExcludes : ∀ {s r q descending}, superseded s q → q ∉ priorRoots s r descending
  checkpoint : ∀ prefixState suffix, editFacts prefixState = [] →
    editFacts (suffix ++ prefixState) = editFacts suffix
  indexed : ∀ {s es t} (_checked : Stage d s es t) cat ix facts,
    Feed.Aligned cat ix s → facts.map Prod.fst = es →
    (∀ p ∈ facts, publicFact p.1 → cat p.2 = p.1) → Feed.Aligned cat (indexBatch ix facts) t
  atomic : ∀ {s es t}, Reach (model d) s → Stage d s es t →
    Adapter.afterCommit s t false = s ∧ Reach (model d) (Adapter.afterCommit s t true) ∧ t = es.reverse ++ s
  installed : ∀ {s a cut n text requests fresh es t},
    redoPlan s a cut n text requests = some (.root a fresh,es) → Stage d s es t →
    .redoFrom a cut n fresh text ∈ t ∧ (∀ r, inCut a cut fresh r → superseded t r) ∧
    ∃ b, .accept a fresh b (.root a fresh) ∈ t

theorem verified (d : Device) : Contract d :=
  ⟨hotChange,hotOther,hotDoesNotReschedule,redoRejectsUnsettled,redoCuts,noLateActions,replacementKeepsPrefix,priorRootsBound,supersededExcluded,legacyReplay,stageIndex,
    fun rs checked => ⟨rfl,stageReach rs checked,stageFacts checked⟩,redoRecords⟩

namespace Scenario

private def core : Actor := ⟨1⟩
private def worker : Actor := ⟨2⟩
private def r := Request.root core 1
private def w := r.child 0
private def src : Turn := ⟨core,0,2⟩
private def oldInput : Body := ⟨"First",[7],["Keep this"],[]⟩
private def followInput : Body := ⟨"Second",[8],[],[]⟩
private def oldState : State := [ .tick worker, .follow r core followInput,
  .delegate r w worker ⟨"Worker instructions",[],[],[]⟩ src, .spawn core worker,
  .tick core, .accept core 1 oldInput r, .newSession core .unbound ]

theorem hotWhileRunning :
    let updated := Event.reviseMessage core 1 1 "Updated" :: oldState
    (prompt oldState w [r]).root = some [oldInput,followInput] ∧
    (prompt updated w [r]).root = some [oldInput,reviseBody followInput "Updated"] ∧
    active updated worker = active oldState worker ∧ phase updated r = phase oldState r := by
  decide

theorem redoWhileRunning (d : Device) :
    ∃ es t, redoPlan oldState core 1 1 "Updated" [r,w] = some (.root core 14,es) ∧
      Stage d oldState es t ∧
      phase t r = some .cancelled ∧ phase t w = some .cancelled ∧
      phase t (.root core 14) = some .queued ∧
      inputs t (.root core 14) = [oldInput,reviseBody followInput "Updated"] ∧
      priorRoots t (.root core 14) [.root core 14,r] = [] := by
  let fresh := Request.root core 14
  let es := [Event.cancelIntent r, .cancel r, .endTurn src,
    .cancelIntent w, .cancel w, .endTurn ⟨worker,0,6⟩, .redoFrom core 1 1 14 "Updated",
    .accept core 14 oldInput fresh, .follow fresh core (reviseBody followInput "Updated")]
  refine ⟨es,es.reverse ++ oldState,by decide,?_,by decide⟩
  repeat' apply Stage.next
  · exact ⟨.running,rfl,trivial⟩
  · exact ⟨rfl,⟨.running,rfl,trivial⟩,rfl⟩
  · rfl
  · exact ⟨.running,rfl,trivial⟩
  · exact ⟨rfl,⟨.running,rfl,trivial⟩,rfl⟩
  · rfl
  · refine ⟨rfl,⟨rfl,?_,followInput,rfl,by decide,Or.inl (by decide)⟩,by decide,rfl,rfl,?_,?_⟩
    · simp [superseded,oldState]
    · intro q cutQ
      have idle (a : Actor) : active ((es.take 6).reverse ++ oldState) a = none := by
        change active (.endTurn ⟨worker,0,6⟩ :: .cancel w :: .cancelIntent w ::
          .endTurn src :: .cancel r :: .cancelIntent r :: oldState) a = none
        by_cases ha : a = worker <;> by_cases hb : a = core <;> simp [active,src,oldState,ha,hb]
      have only : q = r ∨ q = w ∨ job ((es.take 6).reverse ++ oldState) q = none := by
        by_cases hr : q = r
        · exact Or.inl hr
        by_cases hw : q = w
        · exact Or.inr (Or.inl hw)
        change q ≠ (Request.root core 1).child 0 at hw
        change q ≠ .root core 1 at hr
        exact Or.inr (Or.inr (by simp [es,oldState,r,w,job,directory,birth,insert,hr,hw]))
      change ¬ live ((es.take 6).reverse ++ oldState) q ∧ ∀ t, ¬ owns ((es.take 6).reverse ++ oldState) t q
      refine ⟨?_,fun t h => by have bad := (idle t.actor).symm.trans h.1; contradiction⟩
      rcases only with rfl | rfl | absent
      · rintro ⟨p,h,hp⟩; change some Phase.cancelled = some p at h; cases h; exact hp
      · rintro ⟨p,h,hp⟩; change some Phase.cancelled = some p at h; cases h; exact hp
      · rintro ⟨p,h,_⟩; simp [phase,absent] at h
    · intro c _ sent; simp [oldState] at sent
  · exact ⟨rfl,rfl,rfl,Or.inl rfl⟩
  · exact ⟨rfl,⟨.queued,rfl,trivial⟩,rfl⟩
  · exact Stage.done _

end Scenario

end DL.Runtime.Editing
