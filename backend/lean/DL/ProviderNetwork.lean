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

inductive InferenceTimeoutClass where
  | boundedUtility (totalSecs : Nat)
  | longInference (streamed : Bool)
  deriving DecidableEq

structure TimeoutBudget where
  globalSecs : Option Nat
  connectSecs : Option Nat
  perWriteSecs : Option Nat
  recvResponseSecs : Option Nat
  perReadSecs : Option Nat
  deriving DecidableEq

def utilityTimeoutSecs : Nat := 20
def inferenceConnectSecs : Nat := 30
def inferencePerWriteSecs : Nat := 30
def streamedRecvResponseSecs : Nat := 120
def streamedPerReadSecs : Nat := 120
def nonStreamedRecvResponseSecs : Nat := 300
def nonStreamedPerReadSecs : Nat := 300

/-- Long inference requests omit a global end-to-end cap so normal long
    reasoning or output is not aborted after a fixed wall-clock duration, while
    still bounding connection setup, writes, response headers, and per-read
    stalls. Short utility requests retain a global cap. -/
def inferenceBudget : InferenceTimeoutClass → TimeoutBudget
  | .boundedUtility totalSecs =>
      ⟨some totalSecs, none, none, none, none⟩
  | .longInference true =>
      ⟨none, some inferenceConnectSecs, some inferencePerWriteSecs,
        some streamedRecvResponseSecs, some streamedPerReadSecs⟩
  | .longInference false =>
      ⟨none, some inferenceConnectSecs, some inferencePerWriteSecs,
        some nonStreamedRecvResponseSecs, some nonStreamedPerReadSecs⟩

def forwardedUserAgentHeader : String := "x-dl-user-agent"

def browserCorsRestrictedHosts : List String :=
  ["opencode.ai", "auth.openai.com", "chatgpt.com", "github.com", "api.github.com",
   "api.githubcopilot.com", "api.individual.githubcopilot.com",
   "api.business.githubcopilot.com", "api.enterprise.githubcopilot.com"]

def browserCorsRestrictedHost (host : String) : Bool :=
  let lower := host.toLower
  browserCorsRestrictedHosts.contains lower || lower.endsWith ".githubcopilot.com"

def selectBrowserRelay (enabled : Bool) (customRelay defaultRelay : Option String)
    (isLoopback isSameOrigin hasCustomUserAgent : Bool) (host : String) : Option String :=
  if !enabled || isLoopback || isSameOrigin then none
  else
    match customRelay with
    | some custom => some custom
    | none =>
      if hasCustomUserAgent || browserCorsRestrictedHost host then defaultRelay
      else none

def rewriteBrowserUserAgent (useRelay : Bool) (name value : String) : Option (String × String) :=
  if name.toLower == "user-agent" then
    if useRelay then some (forwardedUserAgentHeader, value) else none
  else
    some (name, value)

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
  longInferenceNoGlobalCap : ∀ streamed, (inferenceBudget (.longInference streamed)).globalSecs = none
  longInferencePhaseBounded : ∀ streamed, ∃ c w r p,
    inferenceBudget (.longInference streamed) = ⟨none, some c, some w, some r, some p⟩ ∧
      0 < c ∧ 0 < w ∧ 0 < r ∧ 0 < p ∧ r ≤ p
  utilityGloballyBounded : ∀ n, (inferenceBudget (.boundedUtility n)).globalSecs = some n
  loopbackBypassesBrowserRelay : ∀ enabled custom defaultRelay sameOrigin hasUA host,
    selectBrowserRelay enabled custom defaultRelay true sameOrigin hasUA host = none
  sameOriginBypassesBrowserRelay : ∀ enabled custom defaultRelay loopback hasUA host,
    selectBrowserRelay enabled custom defaultRelay loopback true hasUA host = none
  disabledBypassesBrowserRelay : ∀ custom defaultRelay loopback sameOrigin hasUA host,
    selectBrowserRelay false custom defaultRelay loopback sameOrigin hasUA host = none
  customRelayOverridesDefault : ∀ custom defaultRelay hasUA host,
    selectBrowserRelay true (some custom) defaultRelay false false hasUA host = some custom
  openCodeUsesDefaultRelay : ∀ defaultRelay hasUA,
    selectBrowserRelay true none defaultRelay false false hasUA "opencode.ai" = defaultRelay
  directBrowserStripsUserAgent : ∀ value,
    rewriteBrowserUserAgent false "User-Agent" value = none
  relayedBrowserForwardsUserAgent : ∀ value,
    rewriteBrowserUserAgent true "User-Agent" value = some (forwardedUserAgentHeader, value)

theorem verified : Contract := by
  refine ⟨fun _ _ _ _ _ => rfl, ?_, ?_, ?_, fun _ _ _ => reuseBound,
    fun _ _ idle changed => proxyChangePreventsReuse idle changed, fun _ _ => rfl, ?_, ?_, ?_,
    fun _ => rfl, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · intro origin env sys skip bypass h
    simp [route, h]
  · intro origin proxy sys skip bypass h
    simp [route, h]
  · intro origin sys skip bypass h
    simp [route, h]
  · intro tail
    cases tail <;> decide
  · intro streamed
    cases streamed <;> rfl
  · intro streamed
    cases streamed
    · exact ⟨inferenceConnectSecs, inferencePerWriteSecs, nonStreamedRecvResponseSecs,
        nonStreamedPerReadSecs, rfl, by decide⟩
    · exact ⟨inferenceConnectSecs, inferencePerWriteSecs, streamedRecvResponseSecs,
        streamedPerReadSecs, rfl, by decide⟩
  · intro enabled custom defaultRelay sameOrigin hasUA host
    simp [selectBrowserRelay]
  · intro enabled custom defaultRelay loopback hasUA host
    simp [selectBrowserRelay]
  · intro custom defaultRelay loopback sameOrigin hasUA host
    simp [selectBrowserRelay]
  · intro custom defaultRelay hasUA host
    simp [selectBrowserRelay]
  · intro defaultRelay hasUA
    have restricted : browserCorsRestrictedHost "opencode.ai" = true := by native_decide
    simp [selectBrowserRelay, restricted]
  · intro value
    have ua : ("User-Agent".toLower == "user-agent") = true := by native_decide
    simp [rewriteBrowserUserAgent, ua]
  · intro value
    have ua : ("User-Agent".toLower == "user-agent") = true := by native_decide
    simp [rewriteBrowserUserAgent, ua]

end DL.Runtime.ProviderNetwork
