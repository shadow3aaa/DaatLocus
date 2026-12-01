import DL.Welcome

namespace DL.Runtime.Storage

inductive Medium where | disk | memory

/-- Host history/index plus adapter-owned workspace data (configuration,
    projection, attachments, device records and checkpoints). -/
structure Image (α : Type) where
  host : App.Host
  data : α

def fresh (defaults : α) : Image α := ⟨Welcome.host, defaults⟩

def load (m : Medium) (defaults : α) (saved : Option (Image α)) : Image α := match m with
  | .disk => saved.getD (fresh defaults)
  | .memory => fresh defaults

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
  firstOpen : ∀ {α} (defaults : α), load .disk defaults none = fresh defaults
  privateOpen : ∀ {α} (defaults : α) saved, load .memory defaults saved = fresh defaults
  reopen : ∀ {α} (defaults : α) saved, load .disk defaults (some saved) = saved
  validImage : ∀ later, App.Valid d (Welcome.catalog later) Welcome.host
  sampleConversation : sessions Welcome.history = [⟨Welcome.core,Welcome.title,.unbound,.active⟩] ∧
    original Welcome.history Welcome.request = some Welcome.question ∧
    phase Welcome.history Welcome.request = some (.finished (.success Welcome.answer)) ∧ active Welcome.history Welcome.core = none

theorem firstOpenVerified (d : Device) : FirstOpenSpec d :=
  ⟨fun _ => rfl, fun _ _ => rfl, fun _ _ => rfl, Welcome.valid d, Welcome.contents⟩

structure Contract (d : Device) : Prop where
  isolation : ∀ {α cat defaults saved effects} {t : Image α},
    Run .memory d (Welcome.catalog cat) (load .memory defaults saved) effects t →
    effects = [] ∧ App.Valid d (Welcome.catalog cat) t.host ∧ load .memory defaults saved = fresh defaults
  warmResume : ∀ {α cat} (h : App.Host) (data : α), h.mode = .foreground →
    Run .memory d cat ⟨h,data⟩ [] ⟨App.activate {h with mode := .suspended},data⟩

theorem verified (d : Device) : Contract d := by
  constructor
  · intro α cat defaults saved effects t run
    obtain ⟨empty,path⟩ := memoryTrace run
    exact ⟨empty,App.validLater (Welcome.valid d cat) path,rfl⟩
  · intro α cat h data fg
    exact .host (.suspend fg) (.host (.resume rfl) .stop)

end DL.Runtime.Storage
