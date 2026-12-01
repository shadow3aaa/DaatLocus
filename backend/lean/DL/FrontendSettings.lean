import DL.Storage

namespace DL.Runtime.FrontendSettings

inductive ThemeMode where
  | system | light | dark
  deriving DecidableEq

def ThemeMode.tag : ThemeMode → String
  | .system => "system"
  | .light => "light"
  | .dark => "dark"

/-- Application-wide UI preferences, not session facts or provider configuration.
    The seed is a packed sRGB `0xRRGGBB`; the font size is in dp. -/
structure Settings where
  themeMode : ThemeMode := .system
  monetSeed : Nat := 0x3E5D9A
  chatFontSizeDp : Nat := 16
  showUserAvatar : Bool := false
  showAgentAvatar : Bool := true
  wrapCodeBlocks : Bool := true
  deriving DecidableEq

def defaults : Settings := {}

def valid (s : Settings) : Prop :=
  s.monetSeed ≤ 0xFFFFFF ∧ 12 ≤ s.chatFontSizeDp ∧ s.chatFontSizeDp ≤ 28

instance (s : Settings) : Decidable (valid s) := by
  unfold valid
  infer_instance

structure Update where
  themeMode : Option ThemeMode := none
  monetSeed : Option Nat := none
  chatFontSizeDp : Option Nat := none
  showUserAvatar : Option Bool := none
  showAgentAvatar : Option Bool := none
  wrapCodeBlocks : Option Bool := none

def merge (s : Settings) (u : Update) : Settings where
  themeMode := u.themeMode.getD s.themeMode
  monetSeed := u.monetSeed.getD s.monetSeed
  chatFontSizeDp := u.chatFontSizeDp.getD s.chatFontSizeDp
  showUserAvatar := u.showUserAvatar.getD s.showUserAvatar
  showAgentAvatar := u.showAgentAvatar.getD s.showAgentAvatar
  wrapCodeBlocks := u.wrapCodeBlocks.getD s.wrapCodeBlocks

/-- The legacy file is consulted only when opening disk storage without a row. -/
def readsLegacy (m : Storage.Medium) (saved : Option Settings) : Bool :=
  match m with
  | .memory => false
  | .disk => saved.isNone

def modeFromTag (tag : String) : Option ThemeMode :=
  match tag with
  | "system" => some .system
  | "light" => some .light
  | "dark" => some .dark
  | _ => none

def decodeLegacy (text : String) : Option ThemeMode := modeFromTag text.trimAscii.toString

/-- Absence and undecodable contents are not errors. An actual legacy read
    failure is surfaced rather than silently replacing a possibly saved mode. -/
def legacyMode (file : Except Unit (Option String)) : Except Unit (Option ThemeMode) :=
  file.map (·.bind decodeLegacy)

/-- Missing or unrecognized legacy contents are supplied as `none`.
    Loading is read-only; the first successful settings update installs the
    authoritative row. A memory open ignores both sources. -/
def load (m : Storage.Medium) (saved : Option Settings) (legacy : Option ThemeMode) : Settings :=
  match m with
  | .memory => defaults
  | .disk => saved.getD { defaults with themeMode := legacy.getD defaults.themeMode }

/-- `other` frames the host, provider configuration and adapter data outside
    preferences. This operation neither dispatches a host step nor emits any
    effect besides an optional write of the dedicated settings row. -/
structure Workspace (α : Type) where
  other : α
  settings : Settings
  saved : Option Settings

def read (w : Workspace α) : Settings := w.settings

inductive Failure where
  | invalid | storage
  deriving DecidableEq

/-- SQLite's atomic replacement boundary, stated separately from the logical
    state transition. `observed` is the durable singleton after the attempt. -/
def AtomicReplacement (old : Option Settings) (next : Settings) (committed : Bool)
    (observed : Option Settings) : Prop :=
  observed = if committed then some next else old

/-- `committed` is the adapter's answer for the atomic SQLite replacement.
    A failed transaction leaves the previous row intact (including absence).
    A memory update has no dependency on that answer and emits no disk write. -/
def update (m : Storage.Medium) (w : Workspace α) (u : Update) (committed : Bool) :
    Workspace α × Except Failure Settings × List Settings :=
  let next := merge w.settings u
  if valid next then
    match m with
    | .memory => ({ w with settings := next }, .ok next, [])
    | .disk =>
        if committed then ({ w with settings := next, saved := some next }, .ok next, [next])
        else (w, .error .storage, [])
  else (w, .error .invalid, [])

structure Contract : Prop where
  defaultValid : valid defaults
  modeRoundTrip : ∀ mode, modeFromTag mode.tag = some mode
  validLoad : ∀ m saved legacy, (∀ s, saved = some s → valid s) → valid (load m saved legacy)
  legacyReadFailure : legacyMode (.error ()) = .error ()
  readOnly : ∀ {α} (w : Workspace α), (w, read w) = (w, w.settings)
  mergeFields : ∀ s u,
    (merge s u).themeMode = u.themeMode.getD s.themeMode ∧
    (merge s u).monetSeed = u.monetSeed.getD s.monetSeed ∧
    (merge s u).chatFontSizeDp = u.chatFontSizeDp.getD s.chatFontSizeDp ∧
    (merge s u).showUserAvatar = u.showUserAvatar.getD s.showUserAvatar ∧
    (merge s u).showAgentAvatar = u.showAgentAvatar.getD s.showAgentAvatar ∧
    (merge s u).wrapCodeBlocks = u.wrapCodeBlocks.getD s.wrapCodeBlocks
  invalidIsAtomic : ∀ {α} m (w : Workspace α) u committed, ¬ valid (merge w.settings u) →
    update m w u committed = (w, .error .invalid, [])
  diskFailureIsAtomic : ∀ {α} (w : Workspace α) u, valid (merge w.settings u) →
    update .disk w u false = (w, .error .storage, [])
  diskCommit : ∀ {α} (w : Workspace α) u, valid (merge w.settings u) →
    let next := merge w.settings u
    update .disk w u true = ({ w with settings := next, saved := some next }, .ok next, [next])
  diskReopenAfterCommit : ∀ {α} (w : Workspace α) u legacy, valid (merge w.settings u) →
    load .disk (update .disk w u true).1.saved legacy = merge w.settings u
  diskAdapter : ∀ {α} (w : Workspace α) u committed observed, valid (merge w.settings u) →
    AtomicReplacement w.saved (merge w.settings u) committed observed →
    (update .disk w u committed).1.saved = observed
  savedWins : ∀ saved legacy, load .disk (some saved) legacy = saved ∧
    readsLegacy .disk (some saved) = false
  legacyOnlySetsMode : ∀ legacy, load .disk none legacy =
    { defaults with themeMode := legacy.getD defaults.themeMode } ∧ readsLegacy .disk none = true
  memoryCommit : ∀ {α} (w : Workspace α) u committed, valid (merge w.settings u) →
    let next := merge w.settings u
    update .memory w u committed = ({ w with settings := next }, .ok next, [])
  memoryOpen : ∀ saved legacy, load .memory saved legacy = defaults ∧
    readsLegacy .memory saved = false
  warmResume : ∀ (d : Device) {cat} (host : App.Host) (settings : Settings),
    host.mode = .foreground →
    Storage.Run .memory d cat ⟨host, settings⟩ []
      ⟨App.activate { host with mode := .suspended }, settings⟩
  frame : ∀ {α} m (w : Workspace α) u committed, (update m w u committed).1.other = w.other

theorem verified : Contract := by
  constructor
  · decide
  · intro mode; cases mode <;> rfl
  · intro m saved legacy h
    cases m with
    | memory => exact (by decide : valid defaults)
    | disk =>
      cases saved with
      | some s => exact h s rfl
      | none => change valid defaults; decide
  · rfl
  · intros; rfl
  · intros; exact ⟨rfl, rfl, rfl, rfl, rfl, rfl⟩
  · intro α m w u committed h; simp [update, h]
  · intro α w u h; simp [update, h]
  · intro α w u h; simp [update, h]
  · intro α w u legacy h; simp [update, h, load]
  · intro α w u committed observed h atomic
    cases committed <;> simpa [update, h, AtomicReplacement] using atomic.symm
  · intros; exact ⟨rfl, rfl⟩
  · intros; exact ⟨rfl, rfl⟩
  · intro α w u committed h; simp [update, h]
  · intros; exact ⟨rfl, rfl⟩
  · intro d cat host settings foreground
    exact (Storage.verified d).warmResume host settings foreground
  · intro α m w u committed
    cases m <;> by_cases h : valid (merge w.settings u) <;> cases committed <;> simp [update, h]

end DL.Runtime.FrontendSettings
