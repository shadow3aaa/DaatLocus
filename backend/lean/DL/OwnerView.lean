import DL.Runtime

namespace DL.Runtime

/-- Public durable facts used to derive the Owner's presentation. -/
def publicFact : Event → Bool
  | .newSession .. | .renameSession .. | .moveSession .. | .archiveSession _ | .restoreSession _
  | .createProject .. | .renameProject .. | .commitInput .. | .accept .. | .delegate .. | .tick _ | .waitFor .. | .wake ..
  | .reply .. | .follow .. | .publish .. | .cancel _ | .registerCall _ | .receive ..
  | .reviseMessage .. | .redoFrom .. => true
  | _ => false

def stream (s : State) := (s.filter publicFact).reverse -- chronological public history

theorem directoryFilter (s : State) : directory (s.filter publicFact) = directory s := by
  induction s with
  | nil => rfl
  | cons e s ih => cases e <;> simp [List.filter_cons,publicFact,directory,birth,ih]

theorem marksFilter (s : State) (r : Request) :
    (s.filter publicFact).findSome? (fun e => phaseChange e r) = s.findSome? (fun e => phaseChange e r) := by
  induction s with
  | nil => rfl
  | cons e s ih => cases e <;> simp [List.filter_cons,publicFact,ih,List.findSome?_cons] <;> rfl

theorem ticksFilter (s : State) (a : Actor) : served (s.filter publicFact) a = served s a := by
  induction s with
  | nil => rfl
  | cons e s ih => cases e <;> simp_all [List.filter_cons,publicFact,served,List.count_cons]

structure View where
  session : Actor → Prop
  card : Request → Option (Actor × Body × Phase)
  notice : Destination → Request → Notice → Prop
  answer : Request → Body → Prop
  pendingOrSent : Call → Prop
  toolResult : Call → Outcome → Prop

def view (s : State) : View where
  session a := sessionExists s a
  card r := do let j ← job s r; let p ← phase s r; return (j.actor,j.input,p)
  notice d r n := ∃ src, .publish r d n src ∈ s
  answer r b := ∃ src, .reply r b src ∈ s
  pendingOrSent c := .registerCall c ∈ s
  toolResult c o := .receive c o ∈ s

theorem publicView (s : State) : view (s.filter publicFact) = view s := by
  have cores (a : Actor) : sessionExists (s.filter publicFact) a = sessionExists s a := by
    induction s with
    | nil => rfl
    | cons e s ih => cases e <;> simp_all [List.filter_cons,publicFact,sessionExists,createdCore]
  simp [view,job,phase,directoryFilter,marksFilter,ticksFilter,cores,publicFact]

/-- Semantic reference for presenting a committed prefix, independent of how it
    reaches the screen. This is not an instruction to scan history on each frame. -/
def present (chronological : List Event) : View := view chronological.reverse

theorem presentCommitted (s : State) : present (stream s) = view s := by
  simpa [present,stream] using publicView s

end DL.Runtime
