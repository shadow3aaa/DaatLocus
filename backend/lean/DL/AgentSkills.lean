namespace DL.AgentSkills

/-- Discovery discloses metadata and a path in the existing Bash namespace, not the body. -/
structure Entry where
  name : String
  description : String
  path : String
  deriving DecidableEq

abbrev Catalog := String → Option Entry

/-- The UI receives searchable metadata, never the manifest path or file body. -/
structure DisplayEntry where
  id : String
  name : String
  description : String
  deriving DecidableEq

def display (catalog : Catalog) (id : String) : Option DisplayEntry := do
  let entry ← catalog id
  some { id, name := entry.name, description := entry.description }

def overlay (global project : Catalog) : Catalog := fun name => (project name).or (global name)

theorem projectWins {global project : Catalog} {name entry} (h : project name = some entry) :
    overlay global project name = some entry := by simp [overlay, h]

inductive Change where
  | added (entry : Entry)
  | changed (entry : Entry)
  | removed
  deriving DecidableEq

abbrev Delta := String → Option Change

def difference (previous current : Catalog) : Delta := fun key =>
  match previous key, current key with
  | none, none => none
  | none, some e => some (.added e)
  | some _, none => some .removed
  | some old, some e => if old = e then none else some (.changed e)

def applyDelta (previous : Catalog) (delta : Delta) : Catalog := fun key =>
  match delta key with
  | none => previous key
  | some (.added e) | some (.changed e) => some e
  | some .removed => none

theorem exactDelta (previous current : Catalog) :
    applyDelta previous (difference previous current) = current := by
  funext key
  cases h : previous key <;> cases k : current key <;> simp [applyDelta, difference, h, k]
  split <;> simp_all

theorem noChanges (catalog : Catalog) : difference catalog catalog = fun _ => none := by
  funext key
  cases h : catalog key <;> simp [difference, h]

inductive Notice where
  | baseline (catalog : Catalog)
  | updated (delta : Delta)

/-- Observation runs at the Worker inference boundary. A missing scan is not
    interpreted as an empty directory, and unavailable Bash does not disclose files. -/
noncomputable def capture (bash settled : Bool) (previous observed : Option Catalog) : Option Notice :=
  if !bash || !settled then none else
  match observed, previous with
  | none, _ => none
  | some now, none => some (.baseline now)
  | some now, some old => open Classical in
      if now = old then none else some (.updated (difference old now))

inductive Role where
  | user
  | assistant
  | toolResult
  deriving DecidableEq

inductive Input where
  | ordinary (role : Role)
  | skillUpdate (delta : Delta)

/-- Host-originated directory data is transported as ordinary user data, not
    user authorship, model output, privilege, or a tool receipt. -/
def Input.wireRole : Input → Role
  | .ordinary role => role
  | .skillUpdate _ => .user

/-- Replay groups are indivisible. A catalog update is anchored after a whole
    assistant/tool receipt group and before the next model step. -/
def replay : List (List Input × List Delta) → List Input
  | [] => []
  | (group, updates) :: remaining => group ++ updates.map Input.skillUpdate ++ replay remaining

theorem updatesAfterGroup (group groups updates) :
    (replay ((group, updates) :: groups)).drop group.length =
      updates.map Input.skillUpdate ++ replay groups := by simp [replay]

/-- The filesystem adapter enumerates `.agents/skills/<name>/SKILL.md` in
    the bound project and home skill roots. Only regular manifests resolving
    inside a source are admitted; metadata is parsed from YAML. The resolved
    paths must identify files Bash can read in the same workspace/home mounts.
    This assumes a path is not rebound between validation and reading. -/
structure PlatformAssumptions (File : Type) where
  admitted : File → Prop
  insideSource : File → Prop
  regularManifest : File → Prop
  readableByBash : File → Prop
  safe : ∀ f, admitted f → insideSource f ∧ regularManifest f ∧ readableByBash f

structure Contract : Prop where
  pathScope : ∀ {File} (platform : PlatformAssumptions File) file,
    platform.admitted file →
      platform.insideSource file ∧ platform.regularManifest file ∧ platform.readableByBash file
  precedence : ∀ {global project name entry}, project name = some entry →
    overlay global project name = some entry
  initial : ∀ catalog, capture true true none (some catalog) = some (.baseline catalog)
  noDuplicate : ∀ catalog, capture true true (some catalog) (some catalog) = none
  noBash : ∀ previous observed, capture false true previous observed = none
  notSettled : ∀ previous observed, capture true false previous observed = none
  failedScan : ∀ previous, capture true true previous none = none
  exact : ∀ previous current, applyDelta previous (difference previous current) = current
  chronological : ∀ group groups updates,
    (replay ((group, updates) :: groups)).drop group.length =
      updates.map Input.skillUpdate ++ replay groups
  ordinaryAuthority : ∀ delta, (Input.skillUpdate delta).wireRole = .user
  uiMetadataOnly : ∀ catalog id entry, catalog id = some entry →
    display catalog id = some ⟨id, entry.name, entry.description⟩

theorem verified : Contract where
  pathScope := by intro File platform file admitted; exact platform.safe file admitted
  precedence := projectWins
  initial := by intro; rfl
  noDuplicate := by intro; simp [capture]
  noBash := by intros; rfl
  notSettled := by intros; rfl
  failedScan := by intro; rfl
  exact := exactDelta
  chronological := updatesAfterGroup
  ordinaryAuthority := by intro; rfl
  uiMetadataOnly := by intro catalog id entry found; simp [display, found]

end DL.AgentSkills
