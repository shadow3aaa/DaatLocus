import DL.Scenarios
import DL.SingleApp

namespace DL.Runtime.Welcome

abbrev core : Actor := ⟨1⟩
abbrev request := Request.root core 0
abbrev title := "Example session"
abbrev question : Body := ⟨"How do I turn a discussion into a next step?", [], []⟩
abbrev answer : Body := ⟨"Write down what you agreed on, then pick one thing you can do now.\n\nFor example, after planning a trip, your next step could be: tonight, look up two trains that leave on Saturday and send the times and fares to your travel companions.", [], []⟩
abbrev turn : Turn := ⟨core, 0, 3⟩

/-- A closed, self-contained example image, installed atomically on creation. -/
def history : State := [.endTurn turn, .publish request (.owner core) (.result (.success answer)) turn,
  .reply request answer turn, .tick core, .accept core 0 question request,
  .renameSession core title, .newSession core .unbound]
def host : App.Host := { history, index := #[1,2,3,4,5,6] }
def catalog (later : Feed.Ref → Event) (ref : Feed.Ref) : Event :=
  if ref = 0 then later ref else (history.reverse[ref.toNat - 1]?).getD (later ref)

theorem valid (d later) : App.Valid d (catalog later) host := by
  constructor
  · change Reach (model d) history
    unfold history
    repeat' (apply Scenario.push; case g => guard_ok)
    exact .init rfl
  · rfl

theorem contents : sessions history = [⟨core,title,.unbound,.active⟩] ∧
    original history request = some question ∧ phase history request = some (.finished (.success answer)) ∧
    active history core = none := by
  refine ⟨?_,rfl,rfl,rfl⟩
  unfold sessions sessionIds
  rw [show (history.filterMap createdCore).eraseDups = [core] from rfl, List.mergeSort_singleton]
  rfl

end DL.Runtime.Welcome
