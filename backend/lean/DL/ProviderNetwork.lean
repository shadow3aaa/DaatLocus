namespace DL.Runtime.ProviderNetwork

structure Route where
  origin : String
  proxy : Option String
  deriving DecidableEq

/-- Adapter inputs are usable proxy addresses and the bypass match for the
    request host. The system input comes from the enabled Windows manual HTTP
    proxy setting; PAC and proxy auto-discovery are not queried. An explicit
    NO_PROXY list supplies its own match result, even when it matches nothing. -/
def route (origin : String) (envProxy systemProxy : Option String)
    (envBypass : Option Bool) (systemBypass : Bool) : Route :=
  ⟨origin, if envBypass.getD systemBypass then none else envProxy.or systemProxy⟩

/-- Maximum idle lifetime of a pooled Provider socket, and bounded tail-drain
    window after a reply completes at the protocol layer so HTTP/1.1 framing
    can return the socket to the pool without stalling on a non-closing peer. -/
def maxIdleAgeSecs : Nat := 15
def streamDrainMillis : Nat := 50
def maxStreamDrainBytes : Nat := 4096

/-- An idle socket is reusable only when the current proxy snapshot matches the
    pool that opened it, the origin matches, and its idle age is strictly below
    `maxIdleAgeSecs`. -/
def canReuseSocket (pooled current : Route) (idleSecs : Nat) : Bool :=
  pooled == current && idleSecs < maxIdleAgeSecs

inductive StreamTail where
  | cleanEof | timeout | transportError
  deriving DecidableEq

def recycleAfterComplete : StreamTail → Bool
  | .cleanEof => true
  | .timeout | .transportError => false

def settleCompletedStream (reply : α) (tail : StreamTail) : α × Bool :=
  (reply, recycleAfterComplete tail)

theorem reuseBound {pooled current idle} (h : canReuseSocket pooled current idle = true) :
    pooled = current ∧ idle < maxIdleAgeSecs := by
  simp [canReuseSocket, Bool.and_eq_true, beq_iff_eq] at h
  exact h

theorem proxyChangePreventsReuse {pooled current : Route} (idle : Nat)
    (changed : pooled.proxy ≠ current.proxy) :
    canReuseSocket pooled current idle = false := by
  cases h : canReuseSocket pooled current idle with
  | false => rfl
  | true =>
    have same := (reuseBound h).1
    exact False.elim (changed (congrArg Route.proxy same))

structure Contract : Prop where
  sameOrigin : ∀ origin env sys skip bypass, (route origin env sys skip bypass).origin = origin
  respectsBypass : ∀ origin env sys skip bypass, skip.getD bypass = true →
    (route origin env sys skip bypass).proxy = none
  explicitWins : ∀ origin proxy sys skip bypass, skip.getD bypass = false →
    (route origin (some proxy) sys skip bypass).proxy = some proxy
  usesSystemWithoutOverride : ∀ origin sys skip bypass, skip.getD bypass = false →
    (route origin none sys skip bypass).proxy = sys
  reuseExactRoute : ∀ pooled current idle, canReuseSocket pooled current idle = true →
    pooled = current ∧ idle < maxIdleAgeSecs
  proxyChangeDropsReuse : ∀ pooled current idle, pooled.proxy ≠ current.proxy →
    canReuseSocket pooled current idle = false
  completedReplyPreserved : ∀ (reply : String) tail, (settleCompletedStream reply tail).1 = reply
  onlyCleanTailRecycles : ∀ tail, recycleAfterComplete tail = true ↔ tail = .cleanEof

theorem verified : Contract := by
  refine ⟨fun _ _ _ _ _ => rfl, ?_, ?_, ?_, fun _ _ _ => reuseBound,
    fun _ _ idle changed => proxyChangePreventsReuse idle changed, fun _ _ => rfl, ?_⟩
  · intro origin env sys skip bypass h
    simp [route, h]
  · intro origin proxy sys skip bypass h
    simp [route, h]
  · intro origin sys skip bypass h
    simp [route, h]
  · intro tail
    cases tail <;> decide

end DL.Runtime.ProviderNetwork
