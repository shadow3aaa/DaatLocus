namespace DL.Runtime.ProviderNetwork

structure Route where
  origin : String
  proxy : Option String

/-- Adapter inputs are usable proxy addresses and the bypass match for the
    request host. The system input comes from the enabled Windows manual HTTP
    proxy setting; PAC and proxy auto-discovery are not queried. An explicit
    NO_PROXY list supplies its own match result, even when it matches nothing. -/
def route (origin : String) (envProxy systemProxy : Option String)
    (envBypass : Option Bool) (systemBypass : Bool) : Route :=
  ⟨origin, if envBypass.getD systemBypass then none else envProxy.or systemProxy⟩

structure Contract : Prop where
  sameOrigin : ∀ origin env sys skip bypass, (route origin env sys skip bypass).origin = origin
  respectsBypass : ∀ origin env sys skip bypass, skip.getD bypass = true →
    (route origin env sys skip bypass).proxy = none
  explicitWins : ∀ origin proxy sys skip bypass, skip.getD bypass = false →
    (route origin (some proxy) sys skip bypass).proxy = some proxy
  usesSystemWithoutOverride : ∀ origin sys skip bypass, skip.getD bypass = false →
    (route origin none sys skip bypass).proxy = sys

theorem verified : Contract := by
  refine ⟨fun _ _ _ _ _ => rfl, ?_, ?_, ?_⟩
  · intro origin env sys skip bypass h
    simp [route, h]
  · intro origin proxy sys skip bypass h
    simp [route, h]
  · intro origin sys skip bypass h
    simp [route, h]

end DL.Runtime.ProviderNetwork
