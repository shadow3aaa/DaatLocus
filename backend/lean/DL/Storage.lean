import DL.Welcome

namespace DL.Runtime.Storage

inductive Medium where | disk | memory

/-- Host history/index plus adapter-owned workspace data (configuration,
    projection, attachments, device records and checkpoints). -/
structure Image (α : Type) where
  host : App.Host
  data : α

def fresh (text : Welcome.Text) (defaults : α) : Image α := ⟨Welcome.host text, defaults⟩

def load (m : Medium) (text : Welcome.Text) (defaults : α) (saved : Option (Image α)) : Image α := match m with
  | .disk => saved.getD (fresh text defaults)
  | .memory => fresh text defaults

/-- Physical workspace writes emitted on commit. In-instance state advances
    on either medium. An empty effect list means *no writes*, not write/undo. -/
def writes (m : Medium) (next : Image α) : List (Image α) := match m with
  | .disk => [next]
  | .memory => []

inductive Run (m : Medium) (d : Device) (cat : Feed.Ref → Event) :
    Image α → List (Image α) → Image α → Prop where
  | stop {i} : Run m d cat i [] i
  | host {h t a data effects last} : App.Step d cat h a t →
      Run m d cat ⟨t,data⟩ effects last →
      Run m d cat ⟨h,data⟩ (writes m ⟨t,data⟩ ++ effects) last
  | commitData {h old new effects last} : Run m d cat ⟨h,new⟩ effects last →
      Run m d cat ⟨h,old⟩ (writes m ⟨h,new⟩ ++ effects) last

theorem memoryTrace {i t : Image α} (run : Run .memory d cat i effects t) :
    effects = [] ∧ App.Later d cat i.host t.host := by
  induction run with
  | stop => exact ⟨rfl,.refl⟩
  | host step _ ih => exact ⟨ih.1,.cons ⟨_,step⟩ ih.2⟩
  | commitData _ ih => exact ih

structure FirstOpenSpec (d : Device) : Prop where
  firstOpen : ∀ {α} text (defaults : α), load .disk text defaults none = fresh text defaults
  privateOpen : ∀ {α} text (defaults : α) saved, load .memory text defaults saved = fresh text defaults
  reopen : ∀ {α} text (defaults : α) saved, load .disk text defaults (some saved) = saved
  validImage : ∀ text later, App.Valid d (Welcome.catalog text later) (Welcome.host text)
  sampleConversation : ∀ (text : Welcome.Text), sessions (Welcome.history text) = [⟨Welcome.core,text.title,.unbound,.active⟩] ∧
    original (Welcome.history text) Welcome.request = some (Welcome.question text) ∧
    phase (Welcome.history text) Welcome.request = some (.finished (.success (Welcome.answer text))) ∧
    active (Welcome.history text) Welcome.core = none

theorem firstOpenVerified (d : Device) : FirstOpenSpec d :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl, fun _ _ _ => rfl, Welcome.valid d, Welcome.contents⟩

structure Contract (d : Device) : Prop where
  isolation : ∀ {α cat text defaults saved effects} {t : Image α},
    Run .memory d (Welcome.catalog text cat) (load .memory text defaults saved) effects t →
    effects = [] ∧ App.Valid d (Welcome.catalog text cat) t.host ∧ load .memory text defaults saved = fresh text defaults
  warmResume : ∀ {α cat} (h : App.Host) (data : α), h.mode = .foreground →
    Run .memory d cat ⟨h,data⟩ [] ⟨App.activate {h with mode := .suspended},data⟩

theorem verified (d : Device) : Contract d := by
  constructor
  · intro α cat text defaults saved effects t run
    obtain ⟨empty,path⟩ := memoryTrace run
    exact ⟨empty,App.validLater (Welcome.valid d text cat) path,rfl⟩
  · intro α cat h data fg
    exact .host (.suspend fg) (.host (.resume rfl) .stop)

end DL.Runtime.Storage
