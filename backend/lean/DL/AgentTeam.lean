import DL.AgentIdleDispatch
import DL.AgentTool

namespace DL.AgentTeam

open AgentRouting

def alias : String := "create_team"
def waitReason : String := "team"
def maxMembers : Nat := 8
def maxParallel : Nat := 4
def maxGoalBytes : Nat := 4096
def maxResultBytes : Nat := 4096

def validGoals (goals : List String) : Bool :=
  !goals.isEmpty && goals.length ≤ maxMembers && goals.all (Thread.fits maxGoalBytes)

def goalItems (value : AgentTool.Value) : Option (List String) :=
  (AgentTool.NativeInput.items value).mapM fun arg => match arg with
    | .text goal => some goal
    | _ => none

def readArguments (args : AgentTool.Value) (deviceOffered : Bool) : Option (List String × Option Nat) := do
  let fields ← AgentTool.NativeInput.object ["goal", "goals", "device_member"] args
  let value ← AgentTool.NativeInput.target fields
  let goals ← goalItems value
  if !validGoals goals then none else
  match fields.lookup "device_member" with
  | none => some (goals, none)
  | some (.integer n) => if deviceOffered && 0 < n && n ≤ Int.ofNat goals.length then
      some (goals, some n.toNat) else none
  | _ => none

theorem singletonGoal (goal : String) : goalItems (.text goal) = goalItems (.array [.text goal]) := rfl

def admit (worker pureBackground conflict : Bool) (goals : List String) : Bool :=
  worker && !pureBackground && !conflict && validGoals goals

def members (goals : List String) : List Member :=
  goals.zipIdx 1 |>.map fun (goal, id) => ⟨id, goal, .running⟩

structure Scope where
  request : Request
  source : Turn
  deriving DecidableEq

def startFacts (s : Scope) : List DL.Event :=
  [.waitFor s.request waitReason s.source, .endTurn s.source]

structure Batch where
  scope : Scope
  goals : List String
  entries : List Member

def create (s : Scope) (goals : List String) : Batch := ⟨s,goals,members goals⟩

inductive Install (dev : Runtime.Device) (h : Runtime.State) (s : Scope) (goals : List String)
    (admitted committed : Bool) : Runtime.State → Option Batch → Prop where
  | inert : Install dev h s goals admitted committed h none
  | created : admitted = true → committed = true →
      AgentIdleDispatch.Guarded dev h (startFacts s) out →
      Install dev h s goals admitted committed out (some (create s goals))

/-- Only the exact still-waiting incarnation may settle. A member has no
    directory entry, cannot bind a tool call, and only returns bounded text. -/
def offersTools : Bool := false

def settle (b : Batch) (current : Option Scope) (captured : Scope)
    (generation expected member : Nat) (live committed : Bool) (result : Outcome) : Batch :=
  if live && committed && generation == expected && current == some b.scope && captured == b.scope then
    let t : Team := ⟨⟨b.scope.request.core, b.scope.source.actor⟩, b.scope.request, 1, b.entries⟩
    {b with entries := (finishMember t member result).members}
  else b

def joined : List Member → Option (List (Nat × Outcome))
  | [] => some []
  | m :: rest => match m.phase with
    | .running => none
    | .finished result => (joined rest).map ((m.id, result) :: ·)

def receipt (b : Batch) (request : Request) (worker : Actor) : Option (List (Nat × Outcome)) :=
  if request == b.scope.request && worker == b.scope.source.actor then joined b.entries else none

def receipts (batches : List Batch) (request : Request) (worker : Actor) :=
  batches.filterMap (receipt · request worker)

def recover (b : Batch) : Batch := b

structure Contract : Prop where
  workerOnly : ∀ w bg conflict goals, admit w bg conflict goals = true →
    w = true ∧ bg = false ∧ conflict = false ∧ validGoals goals = true
  boundedMembers : ∀ w bg conflict goals, admit w bg conflict goals = true → (members goals).length ≤ maxMembers
  atomic : ∀ dev h s goals ok out b, Install dev h s goals true ok out (some b) →
    ok = true ∧ b = create s goals ∧ AgentIdleDispatch.Guarded dev h (startFacts s) out
  noAuthorityEffects : ∀ s c, .issue c ∉ startFacts s
  memberNoTools : offersTools = false
  staleIgnored : ∀ b current cap g e m live ok result,
    (g ≠ e ∨ current ≠ some b.scope ∨ cap ≠ b.scope ∨ live = false ∨ ok = false) →
    settle b current cap g e m live ok result = b
  settledStable : ∀ b current cap g e m live ok result entry,
    entry ∈ b.entries → entry.phase ≠ .running → entry ∈ (settle b current cap g e m live ok result).entries
  parentOnly : ∀ b r w rows, receipt b r w = some rows → r = b.scope.request ∧ w = b.scope.source.actor
  runningBlocksJoin : ∀ b r w m, m ∈ b.entries → m.phase = .running → receipt b r w = none
  recoveryStable : ∀ b, (recover b).entries = b.entries
  allSettled : ∀ batches b r w rows, b ∈ batches → receipt b r w = some rows → rows ∈ receipts batches r w

theorem verified (routing : AgentRouting.Contract) : Contract := by
  constructor
  · intros; simp_all [admit, Bool.and_eq_true, and_assoc]
  · intro w bg conflict goals h
    simp [admit, validGoals, Bool.and_eq_true, and_assoc] at h
    simpa [members] using h.2.2.2.2.1
  · intro dev h s goals ok out b hInstall
    cases hInstall with
    | created _ ok steps => exact ⟨ok,rfl,steps⟩
  · intros; simp [startFacts]
  · rfl
  · intro b current cap g e m live ok result h
    rcases h with h | h | h | h | h <;> simp [settle, beq_iff_eq, h]
  · intro b current cap g e m live ok result entry present terminal
    unfold settle
    split
    · exact routing.teamReportsStable _ _ _ _ present terminal
    · exact present
  · intro b r w rows h
    unfold receipt at h
    split at h <;> try contradiction
    rename_i guard
    simpa [Bool.and_eq_true, beq_iff_eq] using guard
  · have blocked : ∀ entries m, m ∈ entries → m.phase = .running → joined entries = none := by
      intro entries
      induction entries with
      | nil => simp
      | cons hd rest ih =>
        intro m member running
        rcases List.mem_cons.mp member with rfl | inside
        · simp [joined, running]
        · have empty := ih m inside running
          cases phase : hd.phase <;> simp_all [joined]
    intro b r w m member running
    simp [receipt, blocked b.entries m member running]
  · intros; rfl
  · intro batches b r w rows included settled
    exact List.mem_filterMap.mpr ⟨b, included, settled⟩

end DL.AgentTeam
