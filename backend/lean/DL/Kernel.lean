import DL.Features
import DL.Admission

namespace DL.Kernel

open Admission

/-- The additional DB operation updates one column of one existing durable row. -/
structure Storage (D : Type) extends Store D where
  setPhase : D → Request → Phase → D

structure StorageLaws {D} (db : Storage D) : Prop extends Laws db.toStore where
  set_read : ∀ d r p q, db.read (db.setPhase d r p) q =
    if q = r then (db.read d q).map (fun row => { row with phase := p }) else db.read d q

/-- A service opened on a newly provisioned session directory. Store outages gate
    commits; recovery guarantees below concern the committed data, not uptime. -/
structure Env (D : Type) where
  db : Storage D
  resources : Resources D
  core : Actor → Prop
  workerOf : Actor → Actor → Prop
  seed : D

variable {D : Type} (env : Env D)

def original (d : D) (r : Request) := (env.db.read d r).map Row.input
def phase (d : D) (r : Request) := (env.db.read d r).map Row.phase
def assigned (d : D) (r : Request) := (env.db.read d r).bind fun row =>
  match r with
  | .root a _ => some a
  | .child _ _ => row.worker

def afterSubmit (d : D) (a : Actor) (k : Nat) (b : Body) := commit env.db.toStore d a k b

inductive Step : D → Event → D → Prop where
  | accept {d a k b} : env.core a → env.resources.storeOnline d →
      acknowledge env.db.toStore (afterSubmit env d a k b) a k b = some (.root a k) →
      Step d (.accept a k b (.root a k)) (afterSubmit env d a k b)
  | lostAck {d a k b} : env.core a → env.resources.storeOnline d →
      Step d (.commitInput a k b) (afterSubmit env d a k b)
  | delegate {d p k w b ph src} : phase env d p = some ph → ph.live →
      env.workerOf w p.core → w ≠ p.core → env.resources.storeOnline d →
      env.db.read d (.child p k) = none → Step d (.delegate p (.child p k) w b src)
        (env.db.insert d (.child p k) ⟨b, .queued, some w⟩)
  | start {d r} : phase env d r = some .queued → env.resources.storeOnline d →
      Step d (.startWork r) (env.db.setPhase d r .running)
  | cancel {d r ph} : phase env d r = some ph → ph.live → env.resources.storeOnline d →
      Step d (.cancel r) (env.db.setPhase d r .cancelled)
  | restart {d} : Step d .restart (env.db.recover d)

/-- Admission/lifecycle kernel. Its other observable channels are initially empty;
    transitions for external calls and result delivery are separate obligations. -/
def model : Model D where
  initial d := d = env.seed
  step := Step env
  env := env.resources
  isCore _ := env.core
  workerOf _ := env.workerOf
  assigned := assigned env
  original := original env
  phase := phase env
  visiblePhase := phase env
  ready d r := phase env d r = some .queued
  answered _ _ _ := False
  inbox d w r b := assigned env d r = some w ∧ original env d r = some b
  delivered _ _ _ _ := False
  issued _ _ := False
  confirmed _ _ _ := False
  proposed _ _ := False

variable (h : StorageLaws env.db)
include h

private theorem insert_stable {d r row} (old : env.db.read d r = some row) (q v) :
    env.db.read (env.db.insert d q v) r = some row := by
  by_cases eq : r = q
  · subst q; exact h.existing _ _ _ _ old
  · exact (h.other _ _ _ _ eq).trans old

/-- A lifecycle transition may update a phase, never the original input or routing. -/
private theorem keep {s e t r row} (step : Step env s e t) (old : env.db.read s r = some row) :
    ∃ row', env.db.read t r = some row' ∧ row'.input = row.input ∧ row'.worker = row.worker := by
  cases step with
  | accept | lostAck | delegate => exact ⟨_, insert_stable env h old _ _, rfl, rfl⟩
  | restart => exact ⟨_, (h.durable ..).trans old, rfl, rfl⟩
  | start | cancel => rw [h.set_read, old]; split <;> exact ⟨_, rfl, rfl, rfl⟩

theorem admission (empty : ∀ r, env.db.read env.seed r = none)
    (openSession : ∃ a, env.core a) (online : env.resources.storeOnline env.seed) :
    AdmissionSpec (model env) := by
  constructor
  · obtain ⟨a, ha⟩ := openSession
    exact ⟨_, a, .init rfl, ha, online, fun k => by simp [model, original, empty]⟩
  · intro s a k b _ core up allowed
    refine ⟨_, Step.accept core up ?_⟩
    change original env s (.root a k) = none ∨ original env s (.root a k) = some b at allowed
    cases hr : env.db.read s (.root a k) with
    | none =>
      have ins := h.inserted s (.root a k) { input := b, phase := .queued } hr
      simp [acknowledge, afterSubmit, commit, ins]
    | some row =>
      have hb : row.input = b := by simpa [original, hr] using allowed
      simp [acknowledge, afterSubmit, commit, h.existing _ _ _ _ hr, hb]
  · intro s a k b r t _ step
    cases step with
    | accept core _ ack =>
      obtain ⟨_, row, hr, hb⟩ := acknowledged_is_durable _ h.toLaws ack
      rw [h.durable] at hr
      refine ⟨core, rfl, ?_, ?_, ?_, ?_⟩
      · simp [model, original, hr, hb]
      · simp [model, assigned, hr]
      · intro fresh
        have no : env.db.read s (.root a k) = none := by simpa [model, original] using fresh
        simp [model, phase, afterSubmit, commit, h.inserted _ _ _ no]
      · intro old found
        obtain ⟨prev, had, rfl⟩ := Option.map_eq_some_iff.mp found
        have same := retry_preserves_work _ h.toLaws b had (.root a k)
        change env.db.read (afterSubmit env s a k b) (.root a k) = _ at same
        have eq := Option.some.inj ((same.trans had).symm.trans hr)
        exact ⟨eq ▸ hb, congrArg (Option.map Row.phase) same⟩
  · intro s e t r b _ step found
    obtain ⟨row, had, rfl⟩ := Option.map_eq_some_iff.mp found
    obtain ⟨row', now, input, worker⟩ := keep env h step had
    exact ⟨by simp [model, original, now, input], by cases r <;> simp [model, assigned, had, now, worker]⟩

/-- After actual cancellation, restart and retry are legal steps, and the retry
    changes no work item. Only the two write boundaries need an online store. -/
theorem retry_cancelled_after_restart {s a k row} (old : env.db.read s (.root a k) = some row)
    (live : row.phase.live) (core : env.core a) (up : env.resources.storeOnline s)
    (backUp : env.resources.storeOnline (env.db.recover (env.db.setPhase s (.root a k) .cancelled))) :
    ∃ stopped back retry, Step env s (.cancel (.root a k)) stopped ∧
      Step env stopped .restart back ∧ Step env back (.accept a k row.input (.root a k)) retry ∧
      phase env retry (.root a k) = some .cancelled ∧
      ∀ q, env.db.read retry q = env.db.read stopped q := by
  let r := Request.root a k
  let stopped := env.db.setPhase s r .cancelled
  let back := env.db.recover stopped
  have cancelled : env.db.read stopped r = some { row with phase := .cancelled } := by
    simp [stopped, r, h.set_read, old]
  have recovered := (h.durable stopped r).trans cancelled
  dsimp only [r] at recovered
  have same := retry_preserves_work _ h.toLaws row.input recovered
  refine ⟨stopped, back, afterSubmit env back a k row.input,
    .cancel (by simp [phase, old]) live up, .restart, .accept core backUp ?_, ?_, ?_⟩
  · simp [afterSubmit, back, acknowledge, same, recovered]
  · simp [phase, afterSubmit, back, same, recovered]
  · intro q; exact (same q).trans (h.durable ..)

/-- Concrete consistency witness for the extended store contract. -/
def memory : Storage (Request → Option Row) where
  toStore := table
  setPhase d r p q := if q = r then (d q).map (fun row => { row with phase := p }) else d q

omit h in
theorem memory_laws : StorageLaws memory := ⟨table_laws, by intros; rfl⟩

end DL.Kernel
