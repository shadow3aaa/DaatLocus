import DL.Schedule

namespace DL.Runtime.Scenario

abbrev core : Actor := ⟨1⟩
abbrev wa : Actor := ⟨2⟩
abbrev wb : Actor := ⟨3⟩
abbrev p := Request.root core 0
abbrev a := p.child 0
abbrev b := p.child 1
abbrev text (s : String) : Body := ⟨s,[],[],[]⟩
abbrev answerA := Notice.result (.success (text "A"))
abbrev answerB := Notice.result (.success (text "B"))
abbrev dest := Destination.actor core

abbrev coreTurn : Turn := ⟨core,0,2⟩
abbrev pair : State := [.delegate p b wb (text "B?") coreTurn, .delegate p a wa (text "A?") coreTurn,
  .spawn core wb, .spawn core wa, .tick core, .accept core 0 (text "both") p, .newSession core .unbound]

abbrev turnA : Turn := ⟨wa,0,pair.length⟩
abbrev turnB : Turn := ⟨wb,0,pair.length+1⟩

syntax "guard_ok" : tactic
macro_rules | `(tactic| guard_ok) => `(tactic| repeat' first
  | exact ⟨Phase.queued,rfl,True.intro⟩ | exact ⟨Phase.running,rfl,True.intro⟩
  | exact ⟨0,rfl⟩ | exact ⟨1,rfl⟩ | exact Or.inl rfl | rfl | decide | constructor!)

theorem push {d s e} (rs : Reach (model d) s) (g : Guard d s e) : Reach (model d) (e::s) := .next rs ⟨g,rfl⟩

theorem pairReach (d : Device) : Reach (model d) pair := by
  unfold pair
  repeat' (apply push; case g => guard_ok)
  exact .init rfl

theorem overlap (d : Device) : ∃ s a b wa wb why, Reach (model d) s ∧ a ≠ b ∧ wa ≠ wb ∧
    assigned s a = some wa ∧ assigned s b = some wb ∧ phase s a = some (.waiting why) ∧
    phase s b = some .queued ∧ ∃ t, (model d).step s (.tick wb) t ∧ phase t b = some .running ∧ phase t a = some (.waiting why) := by
  let s := Event.waitFor a "device" turnA :: .tick wa :: pair
  have start : Reach (model d) (.tick wa :: pair) := push (pairReach d) (by guard_ok)
  have wait : Reach (model d) s := push start (by guard_ok)
  exact ⟨s,a,b,wa,wb,"device",wait,by decide,by decide,rfl,rfl,rfl,rfl,_,⟨by guard_ok,rfl⟩,rfl,rfl⟩

abbrev reverseReturn := Event.publish a dest answerA turnA :: .follow a wa (text "extra A") ::
  .publish b dest answerB turnB :: .tick wb :: .tick wa :: pair

theorem outOfOrder (d : Device) : Reach (model d) reverseReturn ∧
    inbox reverseReturn wa a (text "extra A") ∧ ¬ inbox reverseReturn wb b (text "extra A") ∧
    (model d).delivered reverseReturn dest b answerB ∧ (model d).delivered reverseReturn dest a answerA ∧
    ¬ (model d).delivered reverseReturn dest a answerB := by
  have both := push (e := .tick wb) (push (e := .tick wa) (pairReach d) (by guard_ok)) (by guard_ok)
  have first := push (e := .publish b dest answerB turnB) both (by guard_ok)
  have follow := push (e := .follow a wa (text "extra A")) first (by guard_ok)
  refine ⟨push follow (by guard_ok),.inl (by decide),?_,⟨turnB,by decide⟩,⟨turnA,by decide⟩,?_⟩
  · change ¬ (_ ∨ _ ∧ _); decide
  · intro ⟨src,wrong⟩; simp [reverseReturn,pair,a,b,answerA,answerB,text] at wrong

end DL.Runtime.Scenario
