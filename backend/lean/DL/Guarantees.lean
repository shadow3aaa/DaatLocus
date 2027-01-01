import DL.SingleApp
import DL.Storage
import DL.Sessions
import DL.ActiveSession
import DL.Reactivation
import DL.Native
import DL.Adapter
import DL.Editing
import DL.Fork
import DL.CrossDeviceFork
import DL.DeviceFederation
import DL.FrontendSettings
import DL.UserProfile
import DL.HeaderTemplate
import DL.ProviderAuth
import DL.ProviderProbe
import DL.ModelDiscovery
import DL.ProviderNetwork
import DL.ProviderModels
import DL.CommandRuntime
import DL.Terminal
import DL.Thread
import DL.AgentProofs
import DL.ActorBoundary
import DL.AgentCompletion
import DL.AgentWorkerLifecycle
import DL.AgentSkills
import DL.SessionAgentReload

namespace DL.Runtime

theorem commandRuntimeVerified : CommandRuntime.FeatureSpec := CommandRuntime.verified

theorem sessionAgentReloadVerified : SessionAgentReload.Contract :=
  SessionAgentReload.verified

theorem terminalVerified : Terminal.FeatureSpec :=
  Terminal.verified commandRuntimeVerified

/-- Once a restart fences a registered invocation, no later transition can mint
    a new send permit for it, including an authority update or another restart. -/
def Fenced (s : State) (c : Call) := Event.registerCall c ∈ s ∧ permit s c = false

theorem fenceStep {d s t e c} (f : Fenced s c) (step : (model d).step s e t) : Fenced t c := by
  obtain ⟨g,rfl⟩ := step
  refine ⟨.tail _ f.1,?_⟩
  cases e <;> simp [permit,f.2]
  case registerCall x => intro same; subst x; exact g.2.2.2.2.1 f.1

theorem noReplay {d s t c} (registered : Event.registerCall c ∈ s)
    (later : Steps (fun s t => ∃ e, (model d).step s e t) (.restart::s) t) :
    ¬ Enabled (model d) t (.issue c) := by
  have persist {u v} (steps : Steps (fun s t => ∃ e, (model d).step s e t) u v) : Fenced u c → Fenced v c := by
    induction steps with
    | refl => exact id
    | cons head _ ih => obtain ⟨e,step⟩ := head; exact fun f => ih (fenceStep f step)
  have f := persist later ⟨.tail _ registered,rfl⟩
  rintro ⟨_,⟨_,_,_,send,_⟩,_⟩; rw [f.2] at send; contradiction

theorem terminalRecoveryDoesNotReissue {d s t c} (registered : Event.registerCall c ∈ s)
    (later : Steps (fun s t => ∃ e, (model d).step s e t) (.restart::s) t) :
    Terminal.recover true false = .unknown ∧ ¬ Enabled (model d) t (.issue c) :=
  ⟨rfl, noReplay registered later⟩

theorem recordedReceiptIsGenuine {d s c o} (rs : Reach (model d) s) (recorded : .receive c o ∈ s) :
    .issue c ∈ s ∧ d.receipt c = some o := by
  have delivery {u} (hu : Reach (model d) u) (h : arrived u c o = true) : d.receipt c = some o := by
    induction hu with
    | init h0 => cases h0; contradiction
    | @next s e t _ step ih =>
      obtain ⟨g,rfl⟩ := step; cases e <;> simp [arrived] at h <;> try exact ih h
      case deviceReply x v => rcases h with ⟨rfl,rfl⟩ | old; exact g.2; exact ih old
  induction rs with
  | init h0 => cases h0; contradiction
  | @next s e t rs step ih =>
    obtain ⟨g,rfl⟩ := step
    rcases List.mem_cons.mp recorded with eq | old
    · subst e; exact ⟨.tail _ g.2.1,delivery rs g.2.2.1⟩
    · exact ⟨.tail _ (ih old).1,(ih old).2⟩

theorem turnEndPreservesView (s : State) (a : Turn) : view (.endTurn a :: s) = view s := by
  rw [← publicView (.endTurn a :: s),← publicView s]; rfl

/-- A runner captures this context when invoking the model. Returned data has no
    actor, request, slot, or epoch field from which to reconstruct an origin. -/
structure Invocation where
  source : Turn
  request : Request

def capture (s : State) (r : Request) : Option Invocation := do
  let j ← job s r
  let src ← active s j.actor
  if src.actorSlot = (j.actor,j.slot) then some ⟨src,r⟩ else none

inductive ModelOutput where
  | reply (body : Body)
  | publish (dest : Destination) (notice : Notice)
  | propose (serial resource : Nat) (action : String)
  | delegate (key : Nat) (worker : Actor) (body : Body)
  | waitFor (reason : String)

def Invocation.emit (i : Invocation) : ModelOutput → Event
  | .reply b => .reply i.request b i.source
  | .publish d n => .publish i.request d n i.source
  | .propose k res act => .propose ⟨i.request,k,res,act⟩ i.source
  | .delegate k w b => .delegate i.request (.child i.request k) w b i.source
  | .waitFor why => .waitFor i.request why i.source

theorem captureOwns {s r i} (got : capture s r = some i) : i.request = r ∧ owns s i.source r := by
  cases hj : job s r with
  | none => simp [capture,hj] at got
  | some j =>
    cases ha : active s j.actor with
    | none => simp [capture,hj,ha] at got
    | some src =>
      by_cases ok : src.actorSlot = (j.actor,j.slot)
      · simp [capture,hj,ha,ok] at got; subst i
        exact ⟨rfl,by rw [show src.actor = j.actor from congrArg Prod.fst ok]; exact ha, by simp [hj,←ok,Turn.actorSlot]⟩
      · simp [capture,hj,ha,ok] at got

theorem emissionOrigin (i : Invocation) (out : ModelOutput) :
    (i.emit out).callback = some (i.source,i.request) := by cases out <;> rfl

/-- Even a relabelled event that bypasses `emit` cannot be accepted. The claim
    covers arbitrary finite interleavings between capture and delivery. -/
theorem noCallbackRetag {d s t u r q i e} (got : capture s r = some i)
    (later : Steps (fun s t => ∃ e, (model d).step s e t) s t)
    (step : (model d).step t e u) (labelled : e.callback = some (i.source,q)) : q = r := by
  obtain ⟨_,_,ticket⟩ := captureOwns got
  obtain ⟨j,hj,hpair⟩ := Option.map_eq_some_iff.mp ticket
  have stable {s t} (path : Steps (fun s t => ∃ e, (model d).step s e t) s t) : job s r = some j → job t r = some j := by
    induction path with
    | refl => exact id
    | cons move _ ih => obtain ⟨_,_,rfl⟩ := move; exact fun h => ih (preserved h)
  exact sameSlot (src := i.source) ((turns d).origin _ _ _ _ _ step labelled).2
    (by simp [stable later hj]; exact hpair)

theorem busyUntilRelease {d s t w src} (held : active s w = some src)
    (later : Steps (fun s t => ∃ e, (model d).step s e t ∧ e ≠ .endTurn src ∧ e ≠ .restart) s t) :
    active t w = some src := by
  induction later with
  | refl => exact held
  | cons move _ ih =>
    obtain ⟨e,⟨g,rfl⟩,ne,nc⟩ := move
    apply ih; cases e <;> simp_all [active]
    case tick => intro eq; subst w; cases held.symm.trans g.2.2
    case endTurn p => intro eq; subst w; exact ne (Option.some.inj (g.symm.trans held))

structure AppSpec (d : Device) : Prop where
  safe : ∀ {cat h t}, App.Valid d cat h → App.Later d cat h t → App.Valid d cat t
  localView : ∀ {cat h t}, App.Valid d cat h → App.Later d cat h t →
    present (t.index.toList.map cat) = view t.history
  dispatch : ∀ {cat h t g e ref}, App.Step d cat h (.dispatch g e ref) t →
    h.mode = .foreground ∧ g = h.generation ∧ (model d).step h.history e t.history
  stale : ∀ {cat h t}, App.Later d cat (App.activate h) t → ∀ e ref u,
    ¬ App.Step d cat t (.dispatch h.generation e ref) u
  recover : ∀ {h r j}, online h.history → job h.history r = some j → phase h.history r = some .running →
    Enabled (model d) (App.activate h).history (.wake r j.actor j.slot ((directory h.history).tail j.actor) .interrupted)
  noResend : ∀ {cat h t c}, Event.registerCall c ∈ h.history → App.Later d cat (App.activate h) t →
    ¬ Enabled (model d) t.history (.issue c)
  indexedReplay : ∀ {cat ix s replica cursor req cap}, Feed.Aligned cat ix s → cursor ≤ ix.size →
    replica.toList = ix.toList.take cursor → ∃ next, Feed.commit replica (Feed.stage ix cursor req cap) = some next ∧
      next.toList.map cat = (stream s).take (Feed.stage ix cursor req cap).next
  receipt : ∀ {s c o}, online s → Event.issue c ∈ s → arrived s c o →
    Enabled (model d) s (Feed.receiptEvent s c o) ∧ stream (Feed.receiptEvent s c o :: s) =
      if Event.receive c o ∈ s then stream s else stream s ++ [.receive c o]

theorem appVerified (d : Device) : AppSpec d :=
  ⟨App.validLater,fun ok later => Feed.indexedCaughtUp (App.validLater ok later).2,
   App.dispatchAuthority,App.staleRejected,App.recoverJob,
   fun old path => noReplay old (App.kernelPath path),Feed.atCursor,Feed.handleReceipt⟩

structure TerminalContract (d : Device) : Prop where
  tools : Terminal.FeatureSpec
  noReissue : ∀ {s t c}, Event.registerCall c ∈ s →
    Steps (fun s t => ∃ e, (model d).step s e t) (.restart :: s) t →
    Terminal.recover true false = .unknown ∧ ¬ Enabled (model d) t (.issue c)
  genuineReceipt : ∀ {s c o}, Reach (model d) s → .receive c o ∈ s →
    .issue c ∈ s ∧ d.receipt c = some o
  guestHomeReady : ∀ {reexec workspace home uid gid apk tty},
    Terminal.GuestAssumptions true reexec workspace home uid gid apk tty →
    Terminal.guestLaunch true = true ∧ reexec ∧ workspace ∧ home ∧
      uid = Terminal.guestRootId ∧ gid = Terminal.guestRootId ∧ apk
  wasmGuestReady : ∀ {isolated arch64 ws sh ex ssd trim},
    Terminal.WasmGuestAssumptions isolated true arch64 ws sh ex ssd trim →
    Terminal.wasmGuestLaunch isolated true = true ∧ arch64 ∧ ws ∧ sh ∧ ex ∧ ssd ∧ trim

theorem terminalContract (d : Device) : TerminalContract d :=
  ⟨terminalVerified, terminalRecoveryDoesNotReissue, recordedReceiptIsGenuine,
   fun h => ⟨Terminal.guestLaunchReady true, h.probeWitness rfl⟩,
   fun h => by
     have hi := h.isolationWitness rfl
     subst hi
     exact ⟨Terminal.wasmGuestLaunchReady true, h.bootWitness rfl⟩⟩

theorem verified (d : Device) (platform : Native.PlatformAssumptions) : FeatureSpec (model d) ∧ ReactivationSpec d ∧ PerfSpec d ∧ AppSpec d ∧ Storage.Contract d ∧ Storage.FirstOpenSpec d ∧ SessionModel.Contract ∧ ActiveSession.Contract d ∧ Native.Contract platform ∧ Adapter.Contract d ∧ Editing.Contract d ∧ Fork.Contract d ∧ CrossDeviceFork.Contract d ∧ DeviceFederation.Contract ∧ FrontendSettings.Contract ∧ UserProfile.Contract ∧ HeaderTemplate.Contract ∧ ProviderAuth.Contract ∧ ProviderProbe.Contract ∧ ModelDiscovery.Contract ∧ ProviderNetwork.Contract ∧ ProviderModels.Contract ∧ CommandRuntime.FeatureSpec ∧ TerminalContract d ∧ Thread.Contract ∧ SuperAgent.Contract ∧ AgentMcp.Configuration.Contract ∧ ActorBoundary.Contract ∧ AgentCompletion.Contract ∧ AgentWorkerLifecycle.Contract ∧ AgentSkills.Contract :=
   ⟨features d,reactivation d,perf d,appVerified d,Storage.verified d,Storage.firstOpenVerified d,SessionModel.verified,ActiveSession.verified d,Native.verified platform,Adapter.verified d,Editing.verified d,Fork.verified d,CrossDeviceFork.verified d,DeviceFederation.verified,FrontendSettings.verified,UserProfile.verified,HeaderTemplate.verified,ProviderAuth.verified,ProviderProbe.verified,ModelDiscovery.verified,ProviderNetwork.verified,ProviderModels.verified,commandRuntimeVerified,terminalContract d,Thread.verified,SuperAgent.verified,AgentMcp.Configuration.verified,ActorBoundary.verified,AgentCompletion.verified,AgentWorkerLifecycle.verified,AgentSkills.verified⟩

namespace Scenario

/-- The writer signals two separate nonempty pages while the same sole Worker
    owns its original turn. Neither signal needs a child-completion fact. -/
theorem routerWakesTwice (d : Device)
    (signal : ∀ src, d.satisfied p src AgentPump.mailboxWait) :
    let dispatch := pair.tail
    let why := AgentPump.mailboxWait
    let parked := Event.endTurn coreTurn :: .waitFor p why coreTurn :: dispatch
    let workerTurn : Turn := ⟨wa, 0, parked.length⟩
    let first := Event.follow p core (text "first") :: .tick wa :: parked
    let resumed := Event.tick core :: .wake p core 0 1 (.signal coreTurn why) :: first
    let nextTurn : Turn := ⟨core, 0, first.length + 1⟩
    let answered := Event.reply p (text "first answer") nextTurn :: resumed
    let again := Event.follow p core (text "second") :: .endTurn nextTurn :: .waitFor p why nextTurn :: answered
    let second := Event.tick core :: .wake p core 0 2 (.signal nextTurn why) :: again
    Reach (model d) second ∧
      active parked core = none ∧ owns resumed nextTurn p ∧ owns second workerTurn a ∧
      phase second a = some .running ∧ phase second p = some .running := by
  dsimp only
  have dispatch : Reach (model d) pair.tail := by
    unfold pair
    repeat' (apply push; case g => guard_ok)
    exact .init rfl
  let why := AgentPump.mailboxWait
  have parked := push (e := .endTurn coreTurn)
    (push (e := .waitFor p why coreTurn) dispatch (by guard_ok)) rfl
  have first := push (e := .follow p core (text "first"))
    (push (e := .tick wa) parked (by guard_ok)) (by guard_ok)
  have w1 := push (e := .wake p core 0 1 (.signal coreTurn why)) first
    ⟨rfl, ⟨_, rfl, True.intro⟩, rfl, rfl, rfl, rfl, signal coreTurn⟩
  have resumed := push (e := .tick core) w1 (by guard_ok)
  let nextTurn : Turn := ⟨core, 0, 11⟩
  have answered := push (e := .reply p (text "first answer") nextTurn) resumed
    ⟨rfl, ⟨_, rfl, True.intro⟩, ⟨rfl, rfl⟩, ⟨_, _, rfl⟩⟩
  have again := push (e := .follow p core (text "second"))
    (push (e := .endTurn nextTurn)
      (push (e := .waitFor p why nextTurn) answered (by guard_ok)) rfl) (by guard_ok)
  have w2 := push (e := .wake p core 0 2 (.signal nextTurn why)) again
    ⟨rfl, ⟨_, rfl, True.intro⟩, rfl, rfl, rfl, rfl, signal nextTurn⟩
  exact ⟨push w2 (by guard_ok), rfl, ⟨rfl,rfl⟩, ⟨rfl,rfl⟩, rfl, rfl⟩

/-- Two sibling tasks on the *same* worker with the *same* return destination.
    B is enabled only after A yields. Keeping A's captured token while labelling
    its late callback B fails; the identical payload is accepted from B's turn. -/
theorem sharedWorkerHandoff (d : Device) :
    let shared := Event.delegate p b wa (text "B?") coreTurn :: pair.tail
    let ownerA : Turn := ⟨wa,0,shared.length⟩
    let first := Event.tick wa :: shared
    let released := Event.endTurn ownerA :: first
    let second := Event.tick wa :: released
    let ownerB : Turn := ⟨wa,1,released.length⟩
    Reach (model d) first ∧ ¬ Enabled (model d) first (.tick wa) ∧
    Reach (model d) second ∧ ¬ Enabled (model d) second (.publish b dest answerB ownerA) ∧
    Enabled (model d) second (.publish b dest answerB ownerB) := by
  dsimp only
  have shared : Reach (model d) (Event.delegate p b wa (text "B?") coreTurn :: pair.tail) := by
    change Reach (model d) (_::_::_::_::_::_::_::[])
    repeat' (apply push; case g => guard_ok)
    exact .init rfl
  have first := push (e := .tick wa) shared (by guard_ok)
  have released := push (e := .endTurn ⟨wa,0,7⟩) first rfl
  have second := push (e := .tick wa) released (by guard_ok)
  refine ⟨first,(turns d).busy _ _ ⟨wa,0,7⟩ rfl,second,?_,enabled (by guard_ok)⟩
  rintro ⟨_,g,_⟩; have bad := g.2.2.1.1
  change some (⟨wa,1,9⟩ : Turn) = some ⟨wa,0,7⟩ at bad; contradiction

abbrev call : Call := ⟨a,0,7,"write"⟩
abbrev result := Outcome.success (text "saved")
abbrev device : Device := ⟨fun _ => true,fun _ _ => true,fun _ => some result,fun _ _ _ => true⟩
abbrev sent : State := [.issue call,.registerCall call,.propose call turnA,.tick wa] ++ pair

theorem sentReach : Reach (model device) sent := by
  have started := push (e := .tick wa) (pairReach device) (by guard_ok)
  have prop := push (e := .propose call turnA) started (by guard_ok)
  have worker : access (.propose call turnA :: .tick wa :: pair) call := ⟨wa,rfl,by decide⟩
  have reg := push (e := .registerCall call) prop (by
    exact ⟨rfl,⟨.running,rfl,True.intro⟩,worker,⟨turnA,.head _⟩,by decide,rfl⟩)
  exact push reg ⟨⟨.running,rfl,True.intro⟩,⟨wa,rfl,by decide⟩,⟨turnA,by decide⟩,rfl,by decide,rfl,rfl⟩

/-- The device already executed the operation. Cross both a warm resume and a
    cold launch before authentic redelivery; only the receipt adds an index row. -/
theorem receiptAcrossActivations (ix : Feed.Index) (cat : Feed.Ref → Event) (ref : Feed.Ref)
    (aligned : Feed.Aligned cat ix sent) (stored : cat ref = .receive call result) :
    let h : App.Host := ⟨.foreground,1,sent,ix⟩
    ∃ final, App.Later device cat h final ∧ App.Valid device cat final ∧
      final.generation = 3 ∧ final.index = ix.push ref ∧ (view final.history).toolResult call result ∧
      ¬ Enabled (model device) final.history (.issue call) := by
  dsimp only
  let h : App.Host := ⟨.foreground,1,sent,ix⟩
  let paused := {h with mode := .suspended}
  let resumed := App.activate paused
  let closed := {resumed with mode := .closed}
  let launched := App.activate closed
  let reply := Event.deviceReply call result
  let recorded := Event.receive call result
  let got := {launched with history := reply :: launched.history}
  let final := {got with history := recorded :: got.history, index := ix.push ref}
  have delivery : App.Step device cat launched (.dispatch 3 reply ref) got :=
    .dispatch rfl (by decide) ⟨.tail _ (.tail _ (.head _)),rfl⟩ (by simp [reply,publicFact])
  have commit : App.Step device cat got (.dispatch 3 recorded ref) final :=
    .dispatch rfl (by decide) ⟨rfl,.tail _ (.tail _ (.tail _ (.head _))),rfl,
      (show Event.receive call result ∉ reply :: .restart :: .restart :: sent from by decide)⟩ (fun _ => stored)
  have tailPath : App.Later device cat launched final := .cons ⟨_,delivery⟩ (.cons ⟨_,commit⟩ .refl)
  have path : App.Later device cat h final := .cons ⟨_,App.Step.suspend rfl⟩
    (.cons ⟨_,App.Step.resume rfl⟩ (.cons ⟨_,App.Step.quit (by intro eq; cases eq)⟩ (.cons ⟨_,App.Step.launch rfl⟩ tailPath)))
  exact ⟨final,path,App.validLater ⟨sentReach,aligned⟩ path,rfl,rfl,.head _,
    (appVerified device).noResend (h := closed) (.tail _ (.tail _ (.head _))) tailPath⟩

/-- Crash after transport delivery but before receipt commit. Redelivery after
    restart resolves this call only. No new issue occurs anywhere in this suffix. -/
theorem lostReceipt :
    let crashed := Event.restart :: .deviceReply call result :: sent
    let resolved := Event.receive call result :: .deviceReply call result :: crashed
    Reach (model device) crashed ∧ Unknown crashed call ∧ ¬ Enabled (model device) crashed (.issue call) ∧
    Reach (model device) resolved ∧ (view resolved).toolResult call result := by
  dsimp only
  have transport := push (e := .deviceReply call result) sentReach ⟨.head _,rfl⟩
  have crash := push (e := .restart) transport True.intro
  have again := push (e := .deviceReply call result) crash ⟨by decide,rfl⟩
  exact ⟨crash,⟨by decide,fun o => by simp [sent,pair]⟩,
    noReplay (by decide) (.refl),push again ⟨rfl,by decide,rfl,by decide⟩,.head _⟩

theorem offlineCancel :
    let offline := Event.storeConnection false :: pair
    let pending := Event.cancelIntent a :: offline
    let stopped := Event.cancel a :: .storeConnection true :: pending
    Reach (model device) pending ∧ intent pending a ∧ phase pending a = some .queued ∧
    ¬ Enabled (model device) pending (.cancel a) ∧ ¬ Enabled (model device) pending (.cancelAck a) ∧
    Reach (model device) (.cancelAck a :: stopped) ∧ phase stopped a = some .cancelled := by
  dsimp only
  have off := push (e := .storeConnection false) (pairReach device) True.intro
  have pending := push (e := .cancelIntent a) off ⟨.queued,rfl,True.intro⟩
  have up := push (e := .storeConnection true) pending True.intro
  have stop := push (e := .cancel a) up ⟨rfl,⟨.queued,rfl,True.intro⟩,rfl⟩
  exact ⟨pending,rfl,rfl,fun ⟨_,g,_⟩ => Bool.noConfusion g.1,
    fun ⟨_,g,_⟩ => by change some Phase.queued = some Phase.cancelled at g; contradiction,push stop rfl,rfl⟩

/-- One new job is already ahead of the wake, another arrives after it. With a
    nonempty first-admission backlog the original request still gets its turn. -/
theorem wakeInBacklog :
    let waiting := Event.endTurn turnA :: .waitFor a "device" turnA :: .tick wa :: pair
    let before := Event.delegate p (p.child 2) wa (text "older") coreTurn :: waiting
    let woken := Event.wake a wa 0 2 (.signal turnA "device") :: before
    let later := Event.delegate p (p.child 3) wa (text "newer") coreTurn :: woken
    let resumed := Event.tick wa :: .endTurn ⟨wa,1,later.length⟩ :: .tick wa :: later
    Reach (model device) resumed ∧ (view waiting).card a = some (wa,text "A?",.waiting "device") ∧
      phase woken a = some (.resumable 2) ∧ (view resumed).card a = some (wa,text "A?",.running) ∧
      phase resumed (p.child 3) = some .queued ∧
      ¬ Enabled (model device) before (.wake a wa 0 2 (.signal turnB "device")) := by
  dsimp only
  have start := push (e := .tick wa) (pairReach device) (by guard_ok)
  have wait := push (e := .waitFor a "device" turnA) start (by guard_ok)
  have idle := push (e := .endTurn turnA) wait rfl
  have older := push (e := .delegate p (p.child 2) wa (text "older") coreTurn) idle
    ⟨rfl,⟨_,rfl,True.intro⟩,⟨rfl,rfl⟩,⟨2,rfl⟩,by decide,rfl⟩
  have ready := push (e := .wake a wa 0 2 (.signal turnA "device")) older
    ⟨rfl,⟨_,rfl,True.intro⟩,rfl,rfl,rfl,rfl,rfl⟩
  have newer := push (e := .delegate p (p.child 3) wa (text "newer") coreTurn) ready
    ⟨rfl,⟨_,rfl,True.intro⟩,⟨rfl,rfl⟩,⟨3,rfl⟩,by decide,rfl⟩
  have first := push (e := .tick wa) newer (by guard_ok)
  have release := push (e := .endTurn ⟨wa,1,pair.length+6⟩) first rfl
  refine ⟨push release (by guard_ok),rfl,rfl,rfl,rfl,?_⟩
  rintro ⟨_,g,_⟩; have wrong := g.2.2.2.2.2.1
  change some (turnA,"device") = some (turnB,"device") at wrong; contradiction

theorem repeatedReceipt :
    let first := Event.receive call result :: .deviceReply call result :: sent
    let duplicate := Event.deviceReply call result :: first
    let ack := Feed.receiptEvent duplicate call result
    Reach (model device) (ack::duplicate) ∧ ack = .receiptAck call result ∧
      stream (ack::duplicate) = stream first ∧ ¬ Enabled (model device) duplicate (.receive call result) := by
  have response := push (e := .deviceReply call result) sentReach ⟨.head _,rfl⟩
  have first := push (e := .receive call result) response ⟨rfl,by decide,rfl,by decide⟩
  have again := push (e := .deviceReply call result) first ⟨by decide,rfl⟩
  dsimp only
  exact ⟨push again (show Guard device _ (.receiptAck call result) from .tail _ (.head _)),rfl,rfl,
    fun ⟨_,g,_⟩ => g.2.2.2 (by decide)⟩

theorem mailBetweenIssueAndReceipt :
    let arrived := Event.follow a wa (text "new mail") :: sent
    let received := Event.receive call result :: .deviceReply call result :: arrived
    Reach (model device) received ∧ (view received).toolResult call result ∧
      ¬ Enabled (model device) received (.receive call result) ∧
      ¬ Enabled (model device) received (.issue call) ∧
      ActorBoundary.unsentAfter true [1] = [] := by
  dsimp only
  have mail := push (e := .follow a wa (text "new mail")) sentReach (by guard_ok)
  have got := push (e := .deviceReply call result) mail ⟨by decide,rfl⟩
  have recorded := push (e := .receive call result) got ⟨rfl,by decide,rfl,by decide⟩
  refine ⟨recorded, .head _, ?_, ?_, rfl⟩
  · exact fun ⟨_,g,_⟩ => g.2.2.2 (.head _)
  · exact fun ⟨_,g,_⟩ => g.2.2.2.2.1 (by decide)

end Scenario
end DL.Runtime
