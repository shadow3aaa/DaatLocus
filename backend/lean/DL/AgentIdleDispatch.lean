import DL.AgentIdle

namespace DL.AgentIdleDispatch

open AgentRouting

def backgroundLabel : String := "Background event dispatch"
def backgroundComplete : String := "Background Worker task settled"

def allowsWorkerTools (background : Bool) : Bool := !background

/-- The source event supplies only untrusted context. A host-allocated root
    anchors the task without an Owner Accept or Trigger. A fresh Worker
    gets a single child. The parent waits; neither Actor keeps the Core turn. -/
def plan (core worker : Actor) (goal : String) (h : Runtime.State) : List DL.Event :=
      let root := Request.root core h.length
      let child := Request.child root 0
      let input := DL.Event.commitInput core h.length ⟨backgroundLabel,[],[]⟩
      let t := Turn.mk core ((Runtime.directory h).tail core) (h.length + 1)
      let tick := DL.Event.tick core
      let spawn := DL.Event.spawn core worker
      let delegate := DL.Event.delegate root child worker ⟨goal,[],[]⟩ t
      let wait := DL.Event.waitFor root "child" t
      [input,tick,spawn,delegate,wait,.endTurn t]

inductive Guarded (dev : Runtime.Device) : Runtime.State → List DL.Event → Runtime.State → Prop where
  | done : Guarded dev h [] h
  | next : Runtime.Guard dev h e → Guarded dev (e :: h) rest out → Guarded dev h (e :: rest) out

def ActorPlan (dev : Runtime.Device) (core : Actor) (goal : String)
    (h out : Runtime.State) (child : Request) : Prop :=
  child = .child (.root core h.length) 0 ∧ ∃ worker, Guarded dev h (plan core worker goal h) out

def quietAllowed : DL.Event → Bool
  | .publish _ _ (.result _) _ | .endTurn _ => true
  | _ => false

theorem guardedReach (steps : Guarded dev h facts out) (reach : Reach (Runtime.model dev) h) :
    Reach (Runtime.model dev) out := by
  induction steps with
  | done => exact reach
  | next guard _ ih => exact ih (.next reach ⟨guard,rfl⟩)

structure State where
  router : Router
  history : Runtime.State
  tasks : ActionKey → Option (EventId × Request)

def put (s : State) (row : ActionRow) (event : EventId) (child : Request) (after : Runtime.State) : State :=
  ⟨updateAction s.router row.key (fun r => {r with state := .settled}), after,
   Thread.put s.tasks row.key (some (event, child))⟩

def committedSource (s : Router) (key : ActionKey) (event : EventId) : Prop :=
  ∃ ids, (key.batch, ids) ∈ s.committed ∧ event ∈ ids

/-- The journal entry is permanent (including after Worker deletion). It
    records both the event reference and the allocated task, not a permit. -/
inductive Apply (dev : Runtime.Device) (s : State) (generation captured : Nat)
    (key : ActionKey) (online active busy committed : Bool) : State → Prop where
  | abort : Apply dev s generation captured key online active busy committed s
  | install : committed = true → generation = captured → online = true → active = true → busy = false →
    key.core = s.router.core → s.tasks key = none → headAction s.router = some row → row.key = key →
    row.decision = .idleDispatch event goal → committedSource s.router key event →
    ActorPlan dev key.core goal s.history after child →
    Apply dev s generation captured key online active busy committed (put s row event child after)

def recover (s : State) : State := {s with router := AgentRouting.recover s.router, history := .restart :: s.history}

structure Contract : Prop where
  admitted : ∀ d ts s up g marker t channels event goal out,
    AgentIdle.stage d ts s up g marker t channels (.dispatch event goal) = some out →
    AgentIdle.current s g marker t = true ∧ Thread.fits 16384 goal = true ∧
    (∃ b e, s.active = some b ∧ e ∈ AgentIdle.externalEvents b ∧ e.cause.core = s.core ∧ e.id = event) ∧
    out.outbox = s.outbox ++ actionRows s.core t.epoch [.idleDispatch event goal]
  staleCapture : ∀ d ts s up g marker t channels event goal,
    (t.epoch ≠ s.epoch ∨ t.generation ≠ g ∨ marker ≠ some t.epoch) →
    AgentIdle.stage d ts s up g marker t channels (.dispatch event goal) = none
  atomic : ∀ dev s g c key up active busy ok out,
    Apply dev s g c key up active busy ok out → out = s ∨
      ok = true ∧ g = c ∧ ∃ event child goal, out.tasks key = some (event, child) ∧
        committedSource s.router key event ∧
        ActorPlan dev key.core goal s.history out.history child ∧
        (∀ row ∈ out.router.outbox, row.key = key → row.state = .settled)
  replayQuiet : ∀ dev s g c key up active busy ok out record,
    s.tasks key = some record → Apply dev (recover s) g c key up active busy ok out → out = recover s
  pendingSurvives : ∀ s row, row ∈ s.router.outbox → row.state = .pending → row ∈ (recover s).router.outbox
  actorGuarded : ∀ dev core goal h out child, Reach (Runtime.model dev) h →
    ActorPlan dev core goal h out child → Reach (Runtime.model dev) out
  quietWorker : allowsWorkerTools true = false

theorem verified : Contract := by
  constructor
  · intro d ts s up g marker t ch event goal out h
    obtain ⟨current, _, _, rows, _, _⟩ := AgentIdle.verified.commit _ _ _ _ _ _ _ _ _ _ h
    have valid : AgentIdle.admissible s ch (.dispatch event goal) = true := by
      by_cases yes : AgentIdle.admissible s ch (.dispatch event goal) = true
      · exact yes
      · cases bad : AgentIdle.admissible s ch (.dispatch event goal) <;> simp_all [AgentIdle.stage]
    simp only [AgentIdle.admissible, Bool.and_eq_true] at valid
    refine ⟨current, valid.1, ?_, rows⟩
    cases batch : s.active with
    | none => simp [batch] at valid
    | some b =>
      simp only [batch, Option.any_some, List.any_eq_true, Bool.and_eq_true, beq_iff_eq] at valid
      obtain ⟨e, mem, core, id⟩ := valid.2
      exact ⟨b,e,rfl,mem,core,id⟩
  · intros; exact AgentIdle.verified.stale _ _ _ _ _ _ _ _ _ (by assumption)
  · intro dev s g c key up active busy ok out h
    cases h with
    | abort => exact .inl rfl
    | @install row event goal after child committed generation _ _ _ _ _ _ same _ source plan =>
      refine .inr ⟨committed,generation,event,child,goal,by simp [put, Thread.put,same],source,plan,?_⟩
      intro result member eq
      obtain ⟨old, _, rfl⟩ := List.mem_map.mp member
      by_cases h : old.key = key <;> simp_all
  · intro dev s g c key up active busy ok out record stored run
    cases run with
    | abort => rfl
    | install _ _ _ _ _ _ absent _ _ _ _ _ => simp [recover,stored] at absent
  · intro s row member pending
    change row ∈ s.router.outbox.map recoverAction
    exact List.mem_map.mpr ⟨row,member,by simp [recoverAction,pending]⟩
  · intro dev core goal h out child reach plan
    obtain ⟨_, _, guards⟩ := plan
    exact guardedReach guards reach
  · rfl

end DL.AgentIdleDispatch
