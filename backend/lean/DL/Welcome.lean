import DL.Scenarios
import DL.SingleApp

namespace DL.Runtime.Welcome

/-- The host supplies a complete sample; no language choice is made by the kernel. -/
structure Text where
  title : String
  question : String
  answer : String
  named : title ≠ ""

def english : Text := ⟨"Example session", "How do I turn a discussion into a next step?",
  "Write down what you agreed on, then pick one thing you can do now.\n\nFor example, after planning a trip, your next step could be: tonight, look up two trains that leave on Saturday and send the times and fares to your travel companions.", by decide⟩

abbrev core : Actor := ⟨1⟩
abbrev request := Request.root core 0
abbrev question (text : Text) : Body := ⟨text.question, [], [], []⟩
abbrev answer (text : Text) : Body := ⟨text.answer, [], [], []⟩
abbrev turn : Turn := ⟨core, 0, 3⟩

/-- A closed, self-contained example image, installed atomically on creation. -/
def history (text : Text) : State := [.endTurn turn, .publish request (.owner core) (.result (.success (answer text))) turn,
  .reply request (answer text) turn, .tick core, .accept core 0 (question text) request,
  .renameSession core text.title, .newSession core .unbound]
def host (text : Text) : App.Host := { history := history text, index := #[1,2,3,4,5,6] }
def catalog (text : Text) (later : Feed.Ref → Event) (ref : Feed.Ref) : Event :=
  if ref = 0 then later ref else ((history text).reverse[ref.toNat - 1]?).getD (later ref)

theorem valid (d text later) : App.Valid d (catalog text later) (host text) := by
  constructor
  · change Reach (model d) (history text)
    unfold history
    repeat' (apply Scenario.push; case g => guard_ok <;> exact text.named)
    exact .init rfl
  · rfl

theorem contents (text : Text) : sessions (history text) = [⟨core,text.title,.unbound,.active⟩] ∧
    original (history text) request = some (question text) ∧
    phase (history text) request = some (.finished (.success (answer text))) ∧
    active (history text) core = none := by
  refine ⟨?_,rfl,rfl,rfl⟩
  unfold sessions sessionIds
  rw [show ((history text).filterMap createdCore).eraseDups = [core] from rfl, List.mergeSort_singleton]
  rfl

end DL.Runtime.Welcome
