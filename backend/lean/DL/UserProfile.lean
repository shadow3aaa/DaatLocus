import DL.Storage

namespace DL.Runtime.UserProfile

/-- Unicode White_Space; names are measured in scalar values, not UTF-8 bytes. -/
def whitespace (c : Char) : Bool :=
  let n := c.toNat
  (9 ≤ n && n ≤ 13) || n == 0x20 || n == 0x85 || n == 0xA0 || n == 0x1680 ||
    (0x2000 ≤ n && n ≤ 0x200A) || n == 0x2028 || n == 0x2029 || n == 0x202F ||
    n == 0x205F || n == 0x3000

def forbidden (c : Char) : Bool :=
  let n := c.toNat
  n < 0x20 || (0x7F ≤ n && n ≤ 0x9F) || n == 0x2028 || n == 0x2029

def trimName (s : String) : String :=
  String.ofList (((s.toList.dropWhile whitespace).reverse.dropWhile whitespace).reverse)

def normalizeName (raw : String) : Option String :=
  let name := trimName raw
  if !raw.toList.any forbidden && 0 < name.length && name.length ≤ 40 then some name else none

abbrev Bytes := List UInt8

inductive Format where
  | png | jpeg | other
  deriving DecidableEq

structure ImageInfo where
  format : Format
  still : Bool
  width : Nat
  height : Nat

def avatarSide : Nat := 256
def maxPngBytes : Nat := 512 * 1024

def allowedImage (i : ImageInfo) : Bool :=
  (i.format == .png || i.format == .jpeg) && i.still &&
    0 < i.width && 0 < i.height

structure Crop where
  x : Nat
  y : Nat
  side : Nat

def centerSquare (i : ImageInfo) : Crop :=
  let side := min i.width i.height
  ⟨(i.width - side) / 2, (i.height - side) / 2, side⟩

/-- In-memory codec boundary: inspect actual encoded contents, then decode, crop,
    resample and encode fresh PNG from pixels (without carrying input metadata).
    A codec may fail on invalid data or if decoding exceeds available resources;
    the profile policy imposes no fixed byte count or dimensions on the input. -/
structure Codec where
  inspect : Bytes → Option ImageInfo
  encode : Bytes → Crop → Nat → Option Bytes

/-- The adapter assumption is about real images, not a proof of a codec implementation.
    `describes` witnesses actual format, animation state and dimensions;
    `freshPng` witnesses a static PNG of the requested pixel result and no source metadata. -/
structure CodecContract (codec : Codec) (describes : Bytes → ImageInfo → Prop)
    (freshPng : Bytes → Crop → Nat → Bytes → Prop) : Prop where
  actual : ∀ raw i, codec.inspect raw = some i → describes raw i
  rendered : ∀ raw crop side png, codec.encode raw crop side = some png →
    freshPng raw crop side png

def normalizeAvatar (codec : Codec) (raw : Bytes) : Option Bytes := do
  if raw.isEmpty then none else
    let info ← codec.inspect raw
    if !allowedImage info then none else
      let png ← codec.encode raw (centerSquare info) avatarSide
      if png.isEmpty || maxPngBytes < png.length then none else some png

/-- Decoding can take place before obtaining access to the profile store. Only
    bytes produced by the normalizer may cross back as a prepared image. -/
def PreparedImage (codec : Codec) := { png : Bytes // ∃ raw, normalizeAvatar codec raw = some png }

inductive Preset where
  | orbit | arc | kite | bloom
  deriving DecidableEq

def Preset.tag : Preset → String
  | .orbit => "orbit"
  | .arc => "arc"
  | .kite => "kite"
  | .bloom => "bloom"

def presetFromTag : String → Option Preset
  | "orbit" => some .orbit
  | "arc" => some .arc
  | "kite" => some .kite
  | "bloom" => some .bloom
  | _ => none

/-- Uploaded pixels and a bundled preset are mutually exclusive. Only the
    preset ID is stored; the frontend provides the artwork and colors. -/
inductive Avatar where
  | image (bytes : Bytes)
  | preset (id : Preset)

def prepareAvatar (codec : Codec) : Avatar → Option Avatar
  | .image raw => (normalizeAvatar codec raw).map .image
  | .preset id => some (.preset id)

def encodeAvatar : Option Avatar → Option Bytes × Option String
  | none => (none, none)
  | some (.image png) => (some png, none)
  | some (.preset id) => (none, some id.tag)

/-- The new preset column is nullable. Legacy rows have no preset tag. -/
def decodeAvatar : Option Bytes × Option String → Option (Option Avatar)
  | (png, none) => some (png.map .image)
  | (none, some tag) => (presetFromTag tag).map (some ∘ .preset)
  | (some _, some _) => none

structure Profile where
  name : Option String := none
  avatar : Option Avatar := none

def defaults : Profile := {}

inductive Change (α : Type) where
  | keep | clear | set (value : α)
  deriving Inhabited

inductive Failure where
  | name | avatar | storage
  deriving DecidableEq

def applyField (old : Option α) (change : Change β) (prepare : β → Option α)
    (err : Failure) : Except Failure (Option α) :=
  match change with
  | .keep => .ok old
  | .clear => .ok none
  | .set raw => match prepare raw with
    | some value => .ok (some value)
    | none => .error err

structure Update where
  name : Change String := .keep
  avatar : Change Avatar := .keep

def prepare (codec : Codec) (old : Profile) (u : Update) : Except Failure Profile :=
  match applyField old.name u.name normalizeName .name with
  | .error err => .error err
  | .ok name =>
    match applyField old.avatar u.avatar (prepareAvatar codec) .avatar with
    | .error err => .error err
    | .ok avatar => .ok { name, avatar }

def applyPreparedImage (old : Profile) (image : PreparedImage codec) : Profile :=
  { old with avatar := some (.image image.val) }

def load (m : Storage.Medium) (saved : Option Profile) : Profile :=
  match m with
  | .memory => defaults
  | .disk => saved.getD defaults

/-- `other` includes all non-profile state, including chat/Forks, settings, and
    the data used by providers and exports. The only effect is a profile row write. -/
structure Workspace (α : Type) where
  other : α
  profile : Profile
  saved : Option Profile

def read (w : Workspace α) : Profile := w.profile

def AtomicReplacement (old : Option Profile) (next : Profile) (committed : Bool)
    (observed : Option Profile) : Prop :=
  observed = if committed then some next else old

def update (m : Storage.Medium) (codec : Codec) (w : Workspace α) (u : Update)
    (committed : Bool) : Workspace α × Except Failure Profile × List Profile :=
  match prepare codec w.profile u with
  | .error err => (w, .error err, [])
  | .ok next => match m with
    | .memory => ({ w with profile := next }, .ok next, [])
    | .disk =>
      if committed then ({ w with profile := next, saved := some next }, .ok next, [next])
      else (w, .error .storage, [])

structure Contract : Prop where
  nameBounds : ∀ raw name, normalizeName raw = some name →
    name = trimName raw ∧ raw.toList.any forbidden = false ∧ 0 < name.length ∧ name.length ≤ 40
  emptyInput : ∀ codec, normalizeAvatar codec [] = none
  normalizeDecodable : ∀ codec raw i png, raw.isEmpty = false →
    codec.inspect raw = some i → allowedImage i = true →
    codec.encode raw (centerSquare i) avatarSide = some png →
    png.isEmpty = false → png.length ≤ maxPngBytes → normalizeAvatar codec raw = some png
  avatarResult : ∀ codec describes freshPng, CodecContract codec describes freshPng →
    ∀ raw png, normalizeAvatar codec raw = some png →
    ∃ i, describes raw i ∧ allowedImage i = true ∧ freshPng raw (centerSquare i) avatarSide png ∧
      png.isEmpty = false ∧ png.length ≤ maxPngBytes
  presetRoundTrip : ∀ id, presetFromTag id.tag = some id
  avatarRoundTrip : ∀ avatar, decodeAvatar (encodeAvatar avatar) = some avatar
  legacyAvatar : ∀ png, decodeAvatar (png, none) = some (png.map Avatar.image)
  mutuallyExclusive : ∀ avatar, (encodeAvatar avatar).1 = none ∨ (encodeAvatar avatar).2 = none
  choosePreset : ∀ codec old id,
    prepare codec old ⟨.keep, .set (.preset id)⟩ = .ok ⟨old.name, some (.preset id)⟩
  chooseImage : ∀ codec old raw png, normalizeAvatar codec raw = some png →
    prepare codec old ⟨.keep, .set (.image raw)⟩ = .ok ⟨old.name, some (.image png)⟩
  preparedImageRefines : ∀ codec old (image : PreparedImage codec), ∃ raw,
    prepare codec old ⟨.keep, .set (.image raw)⟩ = .ok (applyPreparedImage old image)
  independentName : ∀ codec old change name,
    applyField old.name change normalizeName .name = .ok name →
    prepare codec old ⟨change, .keep⟩ = .ok ⟨name, old.avatar⟩
  independentAvatar : ∀ codec old change avatar,
    applyField old.avatar change (prepareAvatar codec) .avatar = .ok avatar →
    prepare codec old ⟨.keep, change⟩ = .ok ⟨old.name, avatar⟩
  clearName : ∀ codec old, prepare codec old ⟨.clear, .keep⟩ = .ok ⟨none, old.avatar⟩
  clearAvatar : ∀ codec old, prepare codec old ⟨.keep, .clear⟩ = .ok ⟨old.name, none⟩
  readOnly : ∀ {α} (w : Workspace α), (w, read w) = (w, w.profile)
  invalidIsAtomic : ∀ {α} m codec (w : Workspace α) u committed err,
    prepare codec w.profile u = .error err → update m codec w u committed = (w, .error err, [])
  diskFailureIsAtomic : ∀ {α} codec (w : Workspace α) u next,
    prepare codec w.profile u = .ok next → update .disk codec w u false = (w, .error .storage, [])
  diskCommit : ∀ {α} codec (w : Workspace α) u next, prepare codec w.profile u = .ok next →
    update .disk codec w u true = ({ w with profile := next, saved := some next }, .ok next, [next])
  diskReopen : ∀ {α} codec (w : Workspace α) u next, prepare codec w.profile u = .ok next →
    load .disk (update .disk codec w u true).1.saved = next
  diskAdapter : ∀ {α} codec (w : Workspace α) u next committed observed,
    prepare codec w.profile u = .ok next → AtomicReplacement w.saved next committed observed →
    (update .disk codec w u committed).1.saved = observed
  missing : load .disk none = defaults
  memoryCommit : ∀ {α} codec (w : Workspace α) u next committed,
    prepare codec w.profile u = .ok next →
    update .memory codec w u committed = ({ w with profile := next }, .ok next, [])
  memoryOpen : ∀ saved, load .memory saved = defaults
  frame : ∀ {α} m codec (w : Workspace α) u committed,
    (update m codec w u committed).1.other = w.other

theorem verified : Contract := by
  constructor
  · intro raw name h
    dsimp only [normalizeName] at h
    split at h
    · rename_i content
      simp at content
      cases h
      exact ⟨rfl, by simpa using content.1.1, content.1.2, content.2⟩
    · contradiction
  · intros; rfl
  · intro codec raw i png input inspected allowed encoded nonempty bound
    have nonempty' : png ≠ [] := by simpa using nonempty
    simp [normalizeAvatar, input, inspected, Option.bind, allowed, encoded, nonempty', bound]
  · intro codec describes freshPng adapter raw png h
    cases inspected : codec.inspect raw with
    | none => simp [normalizeAvatar, inspected, Option.bind] at h
    | some i =>
      cases allowed : allowedImage i with
      | false => simp [normalizeAvatar, inspected, Option.bind, allowed] at h
      | true =>
        cases encoded : codec.encode raw (centerSquare i) avatarSide with
        | none => simp [normalizeAvatar, inspected, Option.bind, allowed, encoded] at h
        | some out =>
          simp [normalizeAvatar, inspected, Option.bind, allowed, encoded] at h
          obtain ⟨_, ⟨nonempty, bound⟩, rfl⟩ := h
          exact ⟨i, adapter.actual raw i inspected, allowed,
            adapter.rendered raw (centerSquare i) avatarSide out encoded, by simpa, bound⟩
  · intro id; cases id <;> rfl
  · intro avatar
    cases avatar with
    | none => rfl
    | some value =>
      cases value with
      | image png => rfl
      | preset id => cases id <;> rfl
  · intros; rfl
  · intro avatar
    cases avatar with
    | none => exact Or.inl rfl
    | some value => cases value <;> first | exact Or.inl rfl | exact Or.inr rfl
  · intros; rfl
  · intro codec old raw png h
    simp [prepare, applyField, prepareAvatar, h]
  · intro codec old image
    obtain ⟨raw, ready⟩ := image.property
    exact ⟨raw, by simp [prepare, applyField, prepareAvatar, ready, applyPreparedImage]⟩
  · intro codec old change name h
    unfold prepare
    dsimp only
    rw [h]
    rfl
  · intro codec old change avatar h
    change (match applyField old.avatar change (prepareAvatar codec) .avatar with
      | .error err => Except.error err
      | .ok value => Except.ok (⟨old.name, value⟩ : Profile)) =
      Except.ok (⟨old.name, avatar⟩ : Profile)
    rw [h]
  · intros; rfl
  · intros; rfl
  · intros; rfl
  · intros; simp_all [update]
  · intros; simp_all [update]
  · intros; simp_all [update]
  · intros; simp_all [update, load]
  · intro α codec w u next committed observed ok atomic
    cases committed <;> simpa [update, ok, AtomicReplacement] using atomic.symm
  · rfl
  · intros; simp_all [update]
  · intros; rfl
  · intro α m codec w u committed
    cases m <;> cases h : prepare codec w.profile u <;> cases committed <;> simp [update, h]

end DL.Runtime.UserProfile
