import DL.AgentRouting
import DL.Adapter

namespace DL.AgentPump

open _root_.DL.Runtime AgentRouting

def mailboxWait : String := "router-mailbox"

def hasLiveChild (s : Runtime.State) (r : Request) : Prop :=
  ∃ key, Runtime.live s (.child r key)

/-- The production conversation adapter can also capture an empty event page:
    a pre-existing root or a continuation after joining Workers still reasons.
    Extra events are context; they grant no authority over another root. -/
structure Ticket where
  core : Actor
  generation : Nat
  request : Request
  source : Turn
  epoch : Nat

def ownsCore (d : Thread.Directory) (s : Runtime.State) (r : Request) (src : Turn) : Prop :=
  Thread.mayWrite d r.core = true ∧ (∃ k, r = .root r.core k) ∧
  src.actor = r.core ∧ owns s src r ∧ phase s r = some .running ∧ online s

def page (s : Router) (generation : Nat) (r : Request) (src : Turn) : Option (Router × Batch × Ticket) :=
  if s.core != r.core || s.active.isSome || s.epoch ≥ Thread.maxId then none
  else
    let b := ⟨s.epoch + 1, s.backlog.take batchLimit⟩
    some ({ s with epoch := b.epoch, backlog := s.backlog.drop batchLimit, active := some b },
      b, ⟨r.core, generation, r, src, b.epoch⟩)

/-- Later items of an already validated native reply get an empty writer
    capture. They may not consume events that the Provider never saw. -/
def continuationPage (s : Router) (generation : Nat) (r : Request) (src : Turn) : Option (Router × Batch × Ticket) :=
  if s.core != r.core || s.active.isSome || s.epoch ≥ Thread.maxId then none
  else
    let b : Batch := ⟨s.epoch + 1, []⟩
    some ({ s with epoch := b.epoch, active := some b }, b, ⟨r.core, generation, r, src, b.epoch⟩)

theorem continuationPreservesBacklog {s g r src out b t}
    (h : continuationPage s g r src = some (out,b,t)) :
    b.events = [] ∧ out.backlog = s.backlog ∧ t.epoch = s.epoch + 1 := by
  unfold continuationPage at h
  split at h <;> try contradiction
  cases h
  exact ⟨rfl,rfl,rfl⟩

inductive Plan where
  | finish (outcome : Outcome)
  | fanOut (goals : List String)
  | refresh

def Plan.valid : Plan → Bool
  | .finish _ => true
  | .fanOut goals => !goals.isEmpty && goals.all (! ·.isEmpty)
  | .refresh => true

structure Pending where
  request : Request
  batch : Nat
  plan : Plan

def current (s : Router) (generation : Nat) (t : Ticket) : Bool :=
  t.core == s.core && t.generation == generation && t.epoch == s.epoch &&
    (s.active.map Batch.epoch) == some t.epoch

/-- The commit records the consumed page and appends exactly one typed local
    command. It does not modify Actor history. No Provider data supplies ticket
    fields. Store guards additionally check the live Actor turn and no earlier
    pending command for this request. -/
def stage (s : Router) (generation : Nat) (t : Ticket) (plan : Plan) : Option (Router × Pending) := do
  if !current s generation t || !plan.valid then none else
  let b ← s.active
  some ({ s with active := none, committed := (b.epoch, b.events.map Event.id) :: s.committed },
    ⟨t.request, t.epoch, plan⟩)

inductive CommitPlan (dir : Thread.Directory) (history : Runtime.State) (s : Router)
    (queue : List Pending) (generation : Nat) (t : Ticket) (plan : Plan) (ok : Bool) :
    Router → List Pending → Prop where
  | aborted : ok = false → CommitPlan dir history s queue generation t plan ok s queue
  | installed : ok = true → ownsCore dir history t.request t.source →
    (∀ item ∈ queue, item.request ≠ t.request) → stage s generation t plan = some (out, item) →
    CommitPlan dir history s queue generation t plan ok out (queue ++ [item])

/-- Abandon only the page captured by this exact controller/epoch. The queue's
    original order is restored; neither committed plans nor old actors change. -/
def abandon (s : Router) (generation : Nat) (t : Ticket) : Router :=
  if current s generation t then { s with active := none, backlog := activeEvents s ++ s.backlog }
  else s

/-- Fan-out allocates Worker IDs and child keys at application time on the
    current guarded Actor prefix. The model supplies only the list of goals. -/
inductive Goals (dev : Device) (r : Request) (src : Turn) (body : Body) :
    Runtime.State → List String → Runtime.State → Prop where
  | done : Goals dev r src body s [] s
  | spawn : Guard dev s (.spawn r.core w) → Goals dev r src body (.spawn r.core w :: s) goals out →
    Goals dev r src body s goals out
  | delegate (childKey : Nat) : Guard dev s (.delegate r (.child r childKey) w (body.forChild goal) src) →
    Goals dev r src body (.delegate r (.child r childKey) w (body.forChild goal) src :: s) goals out →
    Goals dev r src body s (goal :: goals) out

inductive Effects (dev : Device) (s : Runtime.State) (r : Request) (src : Turn) :
    Plan → Runtime.State → Prop where
  | finish : (∀ answer, value = .success answer → ¬ hasLiveChild s r) →
    Adapter.CoreResult dev s r src value completed → Guard dev completed (.endTurn src) →
    Effects dev s r src (.finish value) (.endTurn src :: completed)
  | fanOut : job s r = some j → Goals dev r src j.input s goals dispatched →
    Guard dev dispatched (.waitFor r mailboxWait src) →
    Guard dev (.waitFor r mailboxWait src :: dispatched) (.endTurn src) →
    Effects dev s r src (.fanOut goals) (.endTurn src :: .waitFor r mailboxWait src :: dispatched)
  | interim : hasLiveChild s r → Guard dev s (.reply r answer src) →
    Guard dev (.reply r answer src :: s) (.waitFor r mailboxWait src) →
    Guard dev (.waitFor r mailboxWait src :: .reply r answer src :: s) (.endTurn src) →
    Effects dev s r src (.finish (.success answer))
      (.endTurn src :: .waitFor r mailboxWait src :: .reply r answer src :: s)
  | refresh : Guard dev s (.waitFor r mailboxWait src) →
    Guard dev (.waitFor r mailboxWait src :: s) (.endTurn src) →
    Effects dev s r src .refresh (.endTurn src :: .waitFor r mailboxWait src :: s)

/-- Apply from a durable pending row using current authority, not the Provider
    epoch or the old Actor turn. SQLite publishes the guarded fact/feed prefix
    together with settlement; rollback keeps both the plan and the old history.
    Restart leaves pending plans intact. No external issue is in Effects. -/
inductive ApplyPlan (dev : Device) (dir : Thread.Directory) (generation controller : Nat)
    (s : Runtime.State) (queue : List Pending) (ok : Bool) : Runtime.State → List Pending → Prop where
  | aborted : ok = false → ApplyPlan dev dir generation controller s queue ok s queue
  | settled : ok = true → controller = generation → item ∈ queue →
    ownsCore dir s item.request src → Effects dev s item.request src item.plan after →
    ApplyPlan dev dir generation controller s queue ok after
      (queue.filter fun p => !(p.request == item.request && p.batch == item.batch))

structure Contract : Prop where
  bounded : ∀ s g r src out b t, page s g r src = some (out, b, t) →
    b.events.length ≤ 32 ∧ b.events ++ out.backlog = s.backlog ∧
    t = ⟨r.core, g, r, src, b.epoch⟩ ∧ out.active = some b
  stale : ∀ s g t plan, (t.epoch ≠ s.epoch ∨ t.generation ≠ g) → stage s g t plan = none
  staleAbandon : ∀ s g t, (t.epoch ≠ s.epoch ∨ t.generation ≠ g) → abandon s g t = s
  preempted : ∀ s ev g t plan, t.epoch = s.epoch → stage (interrupt s ev) g t plan = none
  atomicPlan : ∀ dir h s queue g t p ok after pending,
    CommitPlan dir h s queue g t p ok after pending →
    if ok then current s g t = true ∧ pending = queue ++ [⟨t.request, t.epoch, p⟩] ∧
      ∃ b, s.active = some b ∧ after = { s with
        active := none
        committed := (b.epoch, b.events.map Event.id) :: s.committed }
    else after = s ∧ pending = queue
  atomicApply : ∀ dev dir g c h queue ok after pending, Reach (model dev) h →
    ApplyPlan dev dir g c h queue ok after pending →
    if ok then c = g ∧ Reach (model dev) after ∧
      (∀ e ∈ after, e ∉ h → ∀ call, e ≠ .issue call) ∧
      ∃ item ∈ queue, ∀ remaining ∈ pending, remaining.request ≠ item.request ∨ remaining.batch ≠ item.batch
    else after = h ∧ pending = queue

private theorem staleCurrent {s g t} (bad : t.epoch ≠ s.epoch ∨ t.generation ≠ g) : current s g t = false := by
  rcases bad with bad | bad <;> simp [current, bad]

private theorem advanceGoals {dev r src body s goals t} (run : Goals dev r src body s goals t)
    (start : Reach (model dev) s) : Reach (model dev) t ∧
      (∀ e ∈ t, e ∉ s → ∀ call, e ≠ .issue call) := by
  induction run with
  | done => exact ⟨start, fun _ mem absent => False.elim (absent mem)⟩
  | @spawn before worker _ _ guard _ ih =>
    obtain ⟨reach, safe⟩ := ih (.next start ⟨guard, rfl⟩)
    refine ⟨reach, fun e mem absent c => ?_⟩
    by_cases h : e = .spawn r.core worker
    · subst e; simp
    · exact safe e mem (by simp [h, absent]) c
  | @delegate before worker goal _ _ childKey guard _ ih =>
    obtain ⟨reach, safe⟩ := ih (.next start ⟨guard, rfl⟩)
    refine ⟨reach, fun e mem absent c => ?_⟩
    by_cases h : e ∈ .delegate r (.child r childKey) worker (body.forChild goal) src :: before
    · rcases List.mem_cons.mp h with he | old
      · subst e; simp
      · exact False.elim (absent old)
    · exact safe e mem h c

private theorem advanceEffects {dev h r src plan after} (base : Reach (model dev) h)
    (effects : Effects dev h r src plan after) : Reach (model dev) after ∧
      (∀ e ∈ after, e ∉ h → ∀ call, e ≠ .issue call) := by
  cases effects with
  | finish _ staged release =>
    refine ⟨.next ((Adapter.verified dev).coreResult base staged).2 ⟨release, rfl⟩, ?_⟩
    intro e seen absent call
    cases staged
    · simp [absent] at seen
      rcases seen with rfl | rfl | rfl <;> (intro eq; cases eq)
    · simp [absent] at seen
      rcases seen with rfl | rfl <;> (intro eq; cases eq)
  | fanOut _ goals waiting release =>
    obtain ⟨reach, safe⟩ := advanceGoals goals base
    refine ⟨.next (.next reach ⟨waiting, rfl⟩) ⟨release, rfl⟩, ?_⟩
    intro e seen absent call
    rcases List.mem_cons.mp seen with eq | tail
    · subst e; simp
    rcases List.mem_cons.mp tail with eq | tail
    · subst e; simp
    exact safe e tail absent call
  | interim _ reply waiting release =>
    refine ⟨.next (.next (.next base ⟨reply, rfl⟩) ⟨waiting, rfl⟩) ⟨release, rfl⟩, ?_⟩
    intro e seen absent call
    simp [absent] at seen
    rcases seen with rfl | rfl | rfl <;> (intro eq; cases eq)
  | refresh waiting release =>
    refine ⟨.next (.next base ⟨waiting, rfl⟩) ⟨release, rfl⟩, ?_⟩
    intro e seen absent call
    simp [absent] at seen
    rcases seen with rfl | rfl <;> (intro eq; cases eq)

theorem verified : Contract := by
  constructor
  · intro s g r src out b t h
    unfold page at h
    split at h <;> try contradiction
    cases h
    exact ⟨by simp [batchLimit, Nat.min_le_left], List.take_append_drop .., rfl, rfl⟩
  · intro s g t p bad; simp [stage, staleCurrent bad]
  · intro s g t bad; simp [abandon, staleCurrent bad]
  · intro s ev g t plan same
    have bad : t.epoch ≠ (interrupt s ev).epoch := by simp [interrupt, same]
    simp [stage, staleCurrent (.inl bad)]
  · intro dir h s queue g t p ok after pending hstep
    cases hstep with
    | aborted no => simp [no]
    | installed yes own free staged =>
      rw [yes]; simp only [ite_true]
      cases hc : current s g t <;> cases ha : s.active <;> simp [stage, hc, ha] at staged
      obtain ⟨_, rfl, rfl⟩ := staged
      exact ⟨rfl, rfl, _, rfl, rfl⟩
  · intro dev dir g c h queue ok after pending base step
    cases step with
    | aborted no => simp [no]
    | @settled item _ _ yes same mem own effects =>
      rw [yes]; simp only [ite_true]
      obtain ⟨reach, safe⟩ := advanceEffects base effects
      refine ⟨same, reach, safe, item, mem, ?_⟩
      intro remaining present
      have filtered := (List.mem_filter.mp present).2
      by_cases req : remaining.request = item.request
      · exact .inr (by simpa [req] using filtered)
      · exact .inl req

end DL.AgentPump
