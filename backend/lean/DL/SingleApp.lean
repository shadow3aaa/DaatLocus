import DL.Paging
import DL.Execution

namespace DL.Runtime

inductive Steps {α : Type} (R : α → α → Prop) : α → α → Prop where
  | refl {x} : Steps R x x
  | cons {x y z} : R x y → Steps R y z → Steps R x z

namespace App

inductive Mode where | closed | foreground | suspended deriving DecidableEq

/-- `history` is the kernel's semantic history (including ghost volatile events),
    not a serialization format. The adapter restores a committed local snapshot.
    A generation belongs to one activation of the app's executor. -/
structure Host where
  mode : Mode := .closed
  generation : Nat := 0
  history : State := []
  index : Feed.Index := #[]

inductive Action where
  | launch | suspend | resume | quit
  | dispatch (capturedGeneration : Nat) (event : Event) (ref : Feed.Ref)

def activate (h : Host) : Host :=
  { h with mode := .foreground, generation := h.generation+1, history := .restart :: h.history }

/-- One native App owns scheduling, Owner presentation, and local fact commits.
    The OS supplies lifecycle notifications. Re-entry fences the old executor
    before enabling a dispatch, even after an exit without a shutdown write.
    The store supplies stable references resolving to the committed facts. -/
inductive Step (d : Device) (cat : Feed.Ref → Event) : Host → Action → Host → Prop where
  | launch {h} : h.mode = .closed → Step d cat h .launch (activate h)
  | suspend {h} : h.mode = .foreground → Step d cat h .suspend {h with mode := .suspended}
  | resume {h} : h.mode = .suspended → Step d cat h .resume (activate h)
  | quit {h} : h.mode ≠ .closed → Step d cat h .quit {h with mode := .closed}
  | dispatch {h e ref} : h.mode = .foreground → e ≠ .restart → Guard d h.history e →
      (publicFact e → cat ref = e) → Step d cat h (.dispatch h.generation e ref)
        {h with history := e :: h.history, index := Feed.appendFact h.index e ref}

def Later (d : Device) (cat : Feed.Ref → Event) := Steps (fun h t => ∃ a, Step d cat h a t)

theorem dispatchAuthority {d cat h t g e ref} (step : Step d cat h (.dispatch g e ref) t) :
    h.mode = .foreground ∧ g = h.generation ∧ (model d).step h.history e t.history := by
  cases step with | dispatch fg _ valid _ => exact ⟨fg,rfl,valid,rfl⟩

theorem generationLater {d cat h t} (path : Later d cat h t) : h.generation ≤ t.generation := by
  induction path with
  | refl => exact Nat.le_refl _
  | cons head _ ih => obtain ⟨_,move⟩ := head; apply Nat.le_trans _ ih; cases move <;> simp [activate]

theorem staleRejected {d cat h t} (later : Later d cat (activate h) t) (e ref u) :
    ¬ Step d cat t (.dispatch h.generation e ref) u := by
  intro move
  have lt := generationLater later
  change h.generation + 1 ≤ t.generation at lt
  have := (dispatchAuthority move).2.1; omega

def Valid (d : Device) (cat : Feed.Ref → Event) (h : Host) :=
  Reach (model d) h.history ∧ Feed.Aligned cat h.index h.history

theorem initialValid (d cat) : Valid d cat {} := ⟨.init rfl,rfl⟩

theorem activateValid {d cat h} (ok : Valid d cat h) : Valid d cat (activate h) :=
  ⟨.next ok.1 ⟨(show Guard d h.history .restart from True.intro),rfl⟩,
   Feed.appendAligned (e := .restart) (ref := 0) ok.2 (by simp [publicFact])⟩

theorem validLater {d cat h t} (ok : Valid d cat h) (path : Later d cat h t) : Valid d cat t := by
  induction path with
  | refl => exact ok
  | cons head _ ih =>
    apply ih; obtain ⟨_,move⟩ := head; cases move with
    | launch | resume => exact activateValid ok
    | suspend | quit => exact ok
    | dispatch _ _ valid stored => exact ⟨.next ok.1 ⟨valid,rfl⟩,Feed.appendAligned ok.2 stored⟩

theorem kernelPath {d cat h t} (path : Later d cat h t) :
    Steps (fun s t => ∃ e, (model d).step s e t) h.history t.history := by
  induction path with
  | refl => exact .refl
  | cons head _ ih =>
    obtain ⟨_,move⟩ := head; cases move with
    | suspend | quit => exact ih
    | launch | resume => exact .cons ⟨.restart,True.intro,rfl⟩ ih
    | dispatch _ _ valid _ => exact .cons ⟨_,valid,rfl⟩ ih

/-- An interrupted running job can rejoin its original Actor FIFO. No liveness
    promise is made while the single App is closed or suspended. -/
theorem recoverJob {d h r j} (up : online h.history) (found : job h.history r = some j)
    (running : phase h.history r = some .running) :
    Enabled (model d) (activate h).history
      (.wake r j.actor j.slot ((directory h.history).tail j.actor) .interrupted) := by
  have card : phase (.restart :: h.history) r = some .running :=
    (neutralPhase rfl rfl (by intro a eq; cases eq)).trans running
  have stable := preserved (e := .restart) found
  exact enabled ⟨up,⟨_,card,True.intro⟩,by change (job (.restart :: _) r).map _ = _; rw [stable]; rfl,
    rfl,card,by rintro ⟨src,ownsTurn,_⟩; contradiction⟩

end App
end DL.Runtime
