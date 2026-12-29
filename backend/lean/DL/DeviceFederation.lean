import DL.Fork
import DL.StreamPreview

namespace DL.Runtime.DeviceFederation

abbrev DeviceId := String

def isDeviceIdChar (c : Char) : Bool :=
  0x20 < c.toNat && c.toNat < 0x7f

/-- Printable non-whitespace ASCII identifier of length 1..128. -/
def validDeviceId (id : DeviceId) : Bool :=
  !id.isEmpty && decide (id.length ≤ 128) && id.toList.all isDeviceIdChar

/-- Globally unique session handle across federated devices. Two devices may
    independently allocate `Actor.mk 1` without colliding in the unified view. -/
structure SessionRef where
  deviceId : DeviceId
  core : Actor
  deriving DecidableEq

inductive Reachability where
  | offline
  | connecting
  | online (epoch : Nat)
  deriving DecidableEq

def Reachability.isOnline : Reachability → Bool
  | .online _ => true
  | .offline | .connecting => false

structure RemoteSessionSummary where
  core : Actor
  title : String
  status : SessionStatus := .active
  projectName : Option String := none
  live : Bool := false
  deriving DecidableEq

structure RemoteSessionDetail where
  core : Actor
  title : String
  status : SessionStatus := .active
  turns : List Fork.TaggedTurn := []
  previews : List StreamPreview.Preview := []
  live : Bool := false
  pendingOwnerReview : Bool := false

structure PeerReplica where
  deviceId : DeviceId
  displayName : String
  reachability : Reachability := .offline
  lastEpoch : Nat := 0
  lastSeq : Nat := 0
  sessions : List RemoteSessionSummary := []
  details : List RemoteSessionDetail := []

structure DeviceDirectory where
  localDeviceId : DeviceId
  localDisplayName : String := "This Device"
  peers : List PeerReplica := []

def findPeer (dir : DeviceDirectory) (peerId : DeviceId) : Option PeerReplica :=
  dir.peers.find? (fun p => p.deviceId == peerId)

def WellFormed (dir : DeviceDirectory) : Prop :=
  validDeviceId dir.localDeviceId = true ∧
    (dir.peers.map PeerReplica.deviceId).Nodup ∧
    ∀ p ∈ dir.peers,
      validDeviceId p.deviceId = true ∧
      p.deviceId ≠ dir.localDeviceId ∧
      (p.sessions.map RemoteSessionSummary.core).Nodup

structure TransportPort where
  localDeviceId : DeviceId
  frameDelivered : DeviceId → Nat → Nat → Prop
  authenticatedOrigin : DeviceId → Nat → Nat → Prop
  commandSent : DeviceId → Nat → Actor → Prop
  commandReceivedByOwner : DeviceId → Nat → Actor → Prop
  socketClosed : DeviceId → Nat → Prop
  disconnectObserved : DeviceId → Nat → Prop

/-- Explicit external transport assumptions for multi-device federation:
    authenticated peer origin and epoch/sequence framing on delivered updates,
    non-spoofing of `localDeviceId`, single-owner command delivery on an active
    epoch, and disconnect observation when a peer transport closes. -/
structure TransportAssumptions (port : TransportPort) : Prop where
  validLocalId : validDeviceId port.localDeviceId = true
  authenticFrame : ∀ peerId epoch seq,
    port.frameDelivered peerId epoch seq →
      peerId ≠ port.localDeviceId ∧
      validDeviceId peerId = true ∧
      port.authenticatedOrigin peerId epoch seq
  ownerDelivery : ∀ peerId epoch core,
    port.commandSent peerId epoch core →
      peerId ≠ port.localDeviceId →
      port.commandReceivedByOwner peerId epoch core
  closureObserved : ∀ peerId epoch,
    port.socketClosed peerId epoch → port.disconnectObserved peerId epoch

/-- Strict monotonic sequence gate within an active connection epoch. -/
def acceptSeq (lastSeq incomingSeq : Nat) : Bool :=
  decide (lastSeq < incomingSeq)

inductive RouteDecision where
  | executeLocal (core : Actor)
  | forwardRemote (peerId : DeviceId) (epoch : Nat) (core : Actor)
  | rejectOffline (peerId : DeviceId)
  | rejectUnknownDevice (deviceId : DeviceId)
  deriving DecidableEq

/-- Single-owner command router: mutations execute locally if and only if owned
    by `localDeviceId`, forward over the active epoch to the sole owning online
    peer, and reject offline/unknown remote targets without local side effects. -/
def routeSessionCommand (dir : DeviceDirectory) (target : SessionRef) : RouteDecision :=
  if target.deviceId == dir.localDeviceId then
    .executeLocal target.core
  else
    match findPeer dir target.deviceId with
    | none => .rejectUnknownDevice target.deviceId
    | some peer =>
      match peer.reachability with
      | .online epoch => .forwardRemote peer.deviceId epoch target.core
      | .offline | .connecting => .rejectOffline peer.deviceId

private def clearPeerVolatile (peer : PeerReplica) (nextReach : Reachability) : PeerReplica :=
  { peer with
    reachability := nextReach
    lastSeq := 0
    sessions := peer.sessions.map (fun s => { s with live := false })
    details := peer.details.map (fun d =>
      { d with previews := [], live := false, pendingOwnerReview := false }) }

/-- Transition a new or existing remote peer into `.online epoch` with a strictly
    monotonic connection epoch, resetting `lastSeq := 0` and clearing any prior
    volatile live spinners or stream previews until fresh frames arrive. -/
def connectPeer (dir : DeviceDirectory) (peerId : DeviceId) (displayName : String)
    (epoch : Nat) : Option DeviceDirectory :=
  if !validDeviceId peerId || peerId == dir.localDeviceId || epoch == 0 then
    none
  else
    let resolvedName := if displayName.isEmpty then peerId else displayName
    match findPeer dir peerId with
    | none =>
      let fresh : PeerReplica :=
        { deviceId := peerId
          displayName := resolvedName
          reachability := .online epoch
          lastEpoch := epoch
          lastSeq := 0
          sessions := []
          details := [] }
      some { dir with peers := dir.peers ++ [fresh] }
    | some existing =>
      if existing.lastEpoch < epoch then
        let cleared := clearPeerVolatile existing (.online epoch)
        let updated : PeerReplica :=
          { cleared with
            displayName := if displayName.isEmpty then existing.displayName else displayName
            lastEpoch := epoch }
        some { dir with peers := dir.peers.map (fun p => if p.deviceId == peerId then updated else p) }
      else none

def acceptDirectory (dir : DeviceDirectory) (peerId : DeviceId) (epoch seq : Nat)
    (summaries : List RemoteSessionSummary) : Option DeviceDirectory :=
  match findPeer dir peerId with
  | none => none
  | some peer =>
    if peer.reachability == .online epoch &&
        acceptSeq peer.lastSeq seq &&
        decide (summaries.map RemoteSessionSummary.core).Nodup then
      let activeCores := summaries.map RemoteSessionSummary.core
      let keptDetails := peer.details.filter (fun d => activeCores.contains d.core)
      let updated : PeerReplica :=
        { peer with
          lastSeq := seq
          sessions := summaries
          details := keptDetails }
      some { dir with peers := dir.peers.map (fun p => if p.deviceId == peerId then updated else p) }
    else none

private def upsertDetail (details : List RemoteSessionDetail) (incoming : RemoteSessionDetail) :
    List RemoteSessionDetail :=
  incoming :: details.filter (fun d => d.core != incoming.core)

def acceptSessionDetail (dir : DeviceDirectory) (peerId : DeviceId) (epoch seq : Nat)
    (detail : RemoteSessionDetail) : Option DeviceDirectory :=
  match findPeer dir peerId with
  | none => none
  | some peer =>
    if peer.reachability == .online epoch && acceptSeq peer.lastSeq seq then
      let updatedSummaries := peer.sessions.map fun s =>
        if s.core == detail.core then
          { s with title := detail.title, status := detail.status, live := detail.live }
        else s
      let updated : PeerReplica :=
        { peer with
          lastSeq := seq
          sessions := updatedSummaries
          details := upsertDetail peer.details detail }
      some { dir with peers := dir.peers.map (fun p => if p.deviceId == peerId then updated else p) }
    else none

def disconnectPeer (dir : DeviceDirectory) (peerId : DeviceId)
    (expectedEpoch : Option Nat := none) : DeviceDirectory :=
  { dir with
    peers := dir.peers.map fun p =>
      if p.deviceId == peerId then
        match expectedEpoch, p.reachability with
        | some ep, .online cur => if ep == cur then clearPeerVolatile p .offline else p
        | some _, .offline => p
        | some _, .connecting => p
        | none, _ => clearPeerVolatile p .offline
      else p }

def effectiveSummaryLive (reach : Reachability) (summary : RemoteSessionSummary) : Bool :=
  reach.isOnline && summary.live

def visibleRemoteDetail (dir : DeviceDirectory) (peerId : DeviceId) (core : Actor) :
    Option RemoteSessionDetail :=
  match findPeer dir peerId with
  | none => none
  | some peer =>
    match peer.details.find? (fun d => d.core == core) with
    | none => none
    | some d =>
      if peer.reachability.isOnline then
        some d
      else
        some { d with previews := [], live := false, pendingOwnerReview := false }

def visibleRemotePreviews (dir : DeviceDirectory) (peerId : DeviceId) (core : Actor) :
    List StreamPreview.Preview :=
  match visibleRemoteDetail dir peerId core with
  | some d => d.previews
  | none => []

def remoteInteractiveAllowed (dir : DeviceDirectory) (peerId : DeviceId) : Bool :=
  if peerId == dir.localDeviceId then false
  else
    match findPeer dir peerId with
    | some peer => peer.reachability.isOnline
    | none => false

structure UnifiedSessionRow where
  ref : SessionRef
  deviceName : String
  isLocal : Bool
  reachability : Reachability
  title : String
  status : SessionStatus
  projectName : Option String
  live : Bool
  interactiveAllowed : Bool
  deriving DecidableEq

def localUnifiedRow (dir : DeviceDirectory) (localOnline : Bool)
    (localProject : SessionBinding → Option String) (localLive : Actor → Bool)
    (sess : Session) : UnifiedSessionRow :=
  { ref := ⟨dir.localDeviceId, sess.core⟩
    deviceName := dir.localDisplayName
    isLocal := true
    reachability := if localOnline then .online 0 else .offline
    title := sess.title
    status := sess.status
    projectName := localProject sess.binding
    live := localOnline && localLive sess.core
    interactiveAllowed := localOnline }

def remoteUnifiedRow (peer : PeerReplica) (summary : RemoteSessionSummary) : UnifiedSessionRow :=
  { ref := ⟨peer.deviceId, summary.core⟩
    deviceName := peer.displayName
    isLocal := false
    reachability := peer.reachability
    title := summary.title
    status := summary.status
    projectName := summary.projectName
    live := effectiveSummaryLive peer.reachability summary
    interactiveAllowed := peer.reachability.isOnline }

def unifiedSessions (dir : DeviceDirectory) (localSessions : List Session)
    (localProject : SessionBinding → Option String) (localLive : Actor → Bool)
    (localOnline : Bool := true) : List UnifiedSessionRow :=
  let localRows := localSessions.map (localUnifiedRow dir localOnline localProject localLive)
  let remoteRows := dir.peers.flatMap (fun peer => peer.sessions.map (remoteUnifiedRow peer))
  localRows ++ remoteRows

/-! ## Helper Lemmas -/

private theorem findPeerDeviceId {dir : DeviceDirectory} {peerId : DeviceId} {peer : PeerReplica}
    (h : findPeer dir peerId = some peer) : peer.deviceId = peerId := by
  unfold findPeer at h
  exact beq_iff_eq.mp (List.find?_some (p := fun (p : PeerReplica) => p.deviceId == peerId) h)

private theorem findPeerNoneMem {dir : DeviceDirectory} {peerId : DeviceId}
    (h : findPeer dir peerId = none) :
    peerId ∉ dir.peers.map PeerReplica.deviceId := by
  unfold findPeer at h
  intro hMem
  obtain ⟨p, hpMem, hpEq⟩ := List.mem_map.mp hMem
  have hNone := List.find?_eq_none.mp h p hpMem
  simp [hpEq] at hNone

private theorem mapPeersDeviceIds (peers : List PeerReplica) (peerId : DeviceId)
    (f : PeerReplica → PeerReplica) (sameId : ∀ p, p.deviceId = peerId → (f p).deviceId = peerId) :
    (peers.map (fun p => if p.deviceId == peerId then f p else p)).map PeerReplica.deviceId =
      peers.map PeerReplica.deviceId := by
  induction peers with
  | nil => rfl
  | cons p ps ih =>
    simp only [List.map_cons]
    cases hEq : (p.deviceId == peerId) with
    | false =>
      exact congrArg (p.deviceId :: ·) ih
    | true =>
      have hId : p.deviceId = peerId := beq_iff_eq.mp hEq
      simp only [↓reduceIte]
      rw [sameId p hId, hId]
      exact congrArg (peerId :: ·) ih

private theorem replacePeerDeviceIdsNodup {peers : List PeerReplica} {peerId : DeviceId}
    {updated : PeerReplica} (hId : updated.deviceId = peerId)
    (hNodup : (peers.map PeerReplica.deviceId).Nodup) :
    ((peers.map (fun p => if p.deviceId == peerId then updated else p)).map
      PeerReplica.deviceId).Nodup := by
  rw [mapPeersDeviceIds peers peerId (fun _ => updated) (fun _ _ => hId)]
  exact hNodup

private theorem findMappedPeer (peers : List PeerReplica) (peerId : DeviceId)
    (f : PeerReplica → PeerReplica) (sameId : ∀ p, p.deviceId = peerId → (f p).deviceId = peerId) :
    (peers.map (fun p => if p.deviceId == peerId then f p else p)).find?
      (fun p => p.deviceId == peerId) =
      (peers.find? (fun p => p.deviceId == peerId)).map f := by
  induction peers with
  | nil => rfl
  | cons p ps ih =>
    cases hEq : (p.deviceId == peerId) with
    | false =>
      simp only [List.map_cons, Bool.false_eq_true, ↓reduceIte, List.find?_cons, hEq]
      exact ih
    | true =>
      have hId : p.deviceId = peerId := beq_iff_eq.mp hEq
      have hfEq : ((f p).deviceId == peerId) = true := by
        rw [sameId p hId]
        exact beq_self_eq_true _
      simp only [List.map_cons, ↓reduceIte, List.find?_cons, hEq, hfEq, Option.map_some]

private theorem findReplacedPeer {peers : List PeerReplica} {peerId : DeviceId}
    {old : PeerReplica} (updated : PeerReplica)
    (hFind : peers.find? (fun p => p.deviceId == peerId) = some old)
    (hId : updated.deviceId = peerId) :
    (peers.map (fun p => if p.deviceId == peerId then updated else p)).find?
      (fun p => p.deviceId == peerId) = some updated := by
  rw [findMappedPeer peers peerId (fun _ => updated) (fun _ _ => hId), hFind]
  rfl

private theorem findReplacedPeerEq {peers : List PeerReplica} {peerId : DeviceId}
    {old updated found : PeerReplica}
    (hMapped : (peers.map (fun p => if p.deviceId == peerId then updated else p)).find?
      (fun p => p.deviceId == peerId) = some found)
    (hFind : peers.find? (fun p => p.deviceId == peerId) = some old)
    (hId : updated.deviceId = peerId) :
    found = updated := by
  rw [findReplacedPeer updated hFind hId] at hMapped
  injection hMapped with hEq
  exact hEq.symm

private theorem nodupAppend {α : Type} {xs ys : List α}
    (hx : xs.Nodup) (hy : ys.Nodup) (hdisj : ∀ x ∈ xs, ∀ y ∈ ys, x ≠ y) :
    (xs ++ ys).Nodup := by
  induction xs with
  | nil => exact hy
  | cons x xs ih =>
    rcases List.pairwise_cons.mp hx with ⟨hhead, htail⟩
    apply List.Pairwise.cons
    · intro z hz
      rcases List.mem_append.mp hz with hzx | hzy
      · exact hhead z hzx
      · exact hdisj x (.head _) z hzy
    · exact ih htail (fun u hu v hv => hdisj u (.tail _ hu) v hv)

private theorem nodupMap {α β : Type} (f : α → β)
    (inj : ∀ a b, f a = f b → a = b) {xs : List α} (h : xs.Nodup) :
    (xs.map f).Nodup := by
  induction xs with
  | nil => exact List.Pairwise.nil
  | cons x xs ih =>
    rcases List.pairwise_cons.mp h with ⟨hhead, htail⟩
    apply List.Pairwise.cons
    · intro y hy
      obtain ⟨a, ha, rfl⟩ := List.mem_map.mp hy
      intro heq
      exact hhead a ha (inj x a heq)
    · exact ih htail

private theorem memRemoteRowsDeviceId {peers : List PeerReplica} {ref : SessionRef}
    (hMem : ref ∈ (peers.flatMap (fun peer => peer.sessions.map (remoteUnifiedRow peer))).map
      UnifiedSessionRow.ref) :
    ∃ p ∈ peers, ref.deviceId = p.deviceId := by
  obtain ⟨row, hRowMem, rfl⟩ := List.mem_map.mp hMem
  obtain ⟨p, hpMem, hInPeer⟩ := List.mem_flatMap.mp hRowMem
  obtain ⟨s, _, rfl⟩ := List.mem_map.mp hInPeer
  exact ⟨p, hpMem, rfl⟩

private theorem remoteRowsNodup {peers : List PeerReplica}
    (hIds : (peers.map PeerReplica.deviceId).Nodup)
    (hPeers : ∀ p ∈ peers, (p.sessions.map RemoteSessionSummary.core).Nodup) :
    ((peers.flatMap (fun peer => peer.sessions.map (remoteUnifiedRow peer))).map
      UnifiedSessionRow.ref).Nodup := by
  induction peers with
  | nil => exact List.Pairwise.nil
  | cons p ps ih =>
    simp only [List.map_cons] at hIds
    rcases List.pairwise_cons.mp hIds with ⟨hIdDisj, hIdsTail⟩
    simp only [List.flatMap_cons, List.map_append]
    apply nodupAppend
    · have hEq : (p.sessions.map (remoteUnifiedRow p)).map UnifiedSessionRow.ref =
          (p.sessions.map RemoteSessionSummary.core).map (SessionRef.mk p.deviceId) := by
        simp [List.map_map, Function.comp, remoteUnifiedRow]
      rw [hEq]
      apply nodupMap (SessionRef.mk p.deviceId)
      · intro a b hSame
        injection hSame
      · exact hPeers p (.head _)
    · exact ih hIdsTail (fun q hq => hPeers q (.tail _ hq))
    · intro r₁ hr₁ r₂ hr₂ hSame
      obtain ⟨row₁, hRow₁, rfl⟩ := List.mem_map.mp hr₁
      obtain ⟨s₁, _, rfl⟩ := List.mem_map.mp hRow₁
      obtain ⟨q, hqMem, hqDev⟩ := memRemoteRowsDeviceId hr₂
      have hDevEq : p.deviceId = q.deviceId := by
        have h := congrArg SessionRef.deviceId hSame
        simpa [remoteUnifiedRow, hqDev] using h
      exact hIdDisj q.deviceId (List.mem_map.mpr ⟨q, hqMem, rfl⟩) hDevEq

theorem unifiedSessionsNodup {dir : DeviceDirectory} {localSessions : List Session}
    (localProject : SessionBinding → Option String) (localLive : Actor → Bool)
    (localOnline : Bool)
    (wf : WellFormed dir)
    (hLocal : (localSessions.map Session.core).Nodup) :
    ((unifiedSessions dir localSessions localProject localLive localOnline).map
      UnifiedSessionRow.ref).Nodup := by
  rcases wf with ⟨_, hPeerIds, hPeers⟩
  unfold unifiedSessions
  simp only [List.map_append]
  apply nodupAppend
  · have hEq : (localSessions.map (localUnifiedRow dir localOnline localProject localLive)).map
        UnifiedSessionRow.ref =
        (localSessions.map Session.core).map (SessionRef.mk dir.localDeviceId) := by
      simp [List.map_map, Function.comp, localUnifiedRow]
    rw [hEq]
    apply nodupMap (SessionRef.mk dir.localDeviceId)
    · intro a b hSame
      injection hSame
    · exact hLocal
  · exact remoteRowsNodup hPeerIds (fun p hp => (hPeers p hp).2.2)
  · intro r₁ hr₁ r₂ hr₂ hSame
    obtain ⟨row₁, hRow₁, rfl⟩ := List.mem_map.mp hr₁
    obtain ⟨sess, _, rfl⟩ := List.mem_map.mp hRow₁
    obtain ⟨p, hpMem, hpDev⟩ := memRemoteRowsDeviceId hr₂
    have hDevEq : dir.localDeviceId = p.deviceId := by
      have h := congrArg SessionRef.deviceId hSame
      simpa [localUnifiedRow, hpDev] using h
    exact (hPeers p hpMem).2.1 hDevEq.symm

theorem connectPeerPreservesWellFormed {dir : DeviceDirectory} {peerId : DeviceId}
    {displayName : String} {epoch : Nat} {dir' : DeviceDirectory}
    (wf : WellFormed dir)
    (h : connectPeer dir peerId displayName epoch = some dir') :
    WellFormed dir' := by
  rcases wf with ⟨hLoc, hIds, hPeers⟩
  unfold connectPeer at h
  by_cases hBad : (!validDeviceId peerId || peerId == dir.localDeviceId || epoch == 0) = true
  · rw [ite_eq_left hBad] at h
    cases h
  · rw [ite_eq_right hBad] at h
    have hValidPeer : validDeviceId peerId = true := by
      cases hv : validDeviceId peerId
      · simp [hv] at hBad
      · rfl
    have hNotLocal : peerId ≠ dir.localDeviceId := by
      intro hEq
      simp [hEq] at hBad
    cases hFind : findPeer dir peerId with
    | none =>
      simp only [hFind, Option.some.injEq] at h
      subst h
      refine ⟨hLoc, ?_, ?_⟩
      · simp only [List.map_append, List.map_cons, List.map_nil]
        apply nodupAppend hIds (List.Pairwise.cons (fun _ hm => False.elim (List.not_mem_nil hm)) List.Pairwise.nil)
        intro x hx y hy hEq
        simp only [List.mem_singleton] at hy
        subst hy
        subst hEq
        exact findPeerNoneMem hFind hx
      · intro p hpMem
        rcases List.mem_append.mp hpMem with hpOld | hpNew
        · exact hPeers p hpOld
        · simp only [List.mem_singleton] at hpNew
          subst hpNew
          exact ⟨hValidPeer, hNotLocal, List.Pairwise.nil⟩
    | some existing =>
      simp only [hFind] at h
      have hExistingId : existing.deviceId = peerId := findPeerDeviceId hFind
      by_cases hLt : existing.lastEpoch < epoch
      · simp only [hLt, ↓reduceIte, Option.some.injEq] at h
        subst h
        refine ⟨hLoc, replacePeerDeviceIdsNodup hExistingId hIds, ?_⟩
        intro p hpMem
        obtain ⟨orig, hOrigMem, hOrigEq⟩ := List.mem_map.mp hpMem
        obtain ⟨ov, one, onodup⟩ := hPeers orig hOrigMem
        cases hMatch : (orig.deviceId == peerId) with
        | false =>
          simp only [hMatch, Bool.false_eq_true, ↓reduceIte] at hOrigEq
          subst hOrigEq
          exact ⟨ov, one, onodup⟩
        | true =>
          simp only [hMatch, ↓reduceIte] at hOrigEq
          subst hOrigEq
          obtain ⟨ev, ene, enodup⟩ := hPeers existing (List.mem_of_find?_eq_some hFind)
          refine ⟨ev, ene, ?_⟩
          have hCores : ((clearPeerVolatile existing (.online epoch)).sessions.map
              RemoteSessionSummary.core) = existing.sessions.map RemoteSessionSummary.core := by
            simp [clearPeerVolatile, List.map_map, Function.comp]
          simpa [hCores] using enodup
      · simp [hLt] at h

theorem acceptDirectoryPreservesWellFormed {dir : DeviceDirectory} {peerId : DeviceId}
    {epoch seq : Nat} {summaries : List RemoteSessionSummary} {dir' : DeviceDirectory}
    (wf : WellFormed dir)
    (h : acceptDirectory dir peerId epoch seq summaries = some dir') :
    WellFormed dir' := by
  rcases wf with ⟨hLoc, hIds, hPeers⟩
  unfold acceptDirectory at h
  cases hFind : findPeer dir peerId with
  | none => simp [hFind] at h
  | some peer =>
    rw [hFind] at h
    dsimp only at h
    have hPeerId : peer.deviceId = peerId := findPeerDeviceId hFind
    by_cases hCond : (peer.reachability == .online epoch &&
        acceptSeq peer.lastSeq seq &&
        decide (summaries.map RemoteSessionSummary.core).Nodup) = true
    · rw [ite_eq_left hCond] at h
      injection h with h
      subst h
      have hSumNodup : (summaries.map RemoteSessionSummary.core).Nodup := by
        simp only [Bool.and_eq_true, decide_eq_true_eq] at hCond
        exact hCond.2
      refine ⟨hLoc, replacePeerDeviceIdsNodup hPeerId hIds, ?_⟩
      intro p hpMem
      obtain ⟨orig, hOrigMem, hOrigEq⟩ := List.mem_map.mp hpMem
      cases hMatch : (orig.deviceId == peerId) with
      | false =>
        simp only [hMatch, Bool.false_eq_true, ↓reduceIte] at hOrigEq
        subst hOrigEq
        exact hPeers orig hOrigMem
      | true =>
        simp only [hMatch, ↓reduceIte] at hOrigEq
        subst hOrigEq
        obtain ⟨pv, pne, _⟩ := hPeers peer (List.mem_of_find?_eq_some hFind)
        exact ⟨pv, pne, hSumNodup⟩
    · rw [ite_eq_right hCond] at h
      cases h

theorem acceptSessionDetailPreservesWellFormed {dir : DeviceDirectory} {peerId : DeviceId}
    {epoch seq : Nat} {detail : RemoteSessionDetail} {dir' : DeviceDirectory}
    (wf : WellFormed dir)
    (h : acceptSessionDetail dir peerId epoch seq detail = some dir') :
    WellFormed dir' := by
  rcases wf with ⟨hLoc, hIds, hPeers⟩
  unfold acceptSessionDetail at h
  cases hFind : findPeer dir peerId with
  | none => simp [hFind] at h
  | some peer =>
    rw [hFind] at h
    dsimp only at h
    have hPeerId : peer.deviceId = peerId := findPeerDeviceId hFind
    by_cases hCond : (peer.reachability == .online epoch && acceptSeq peer.lastSeq seq) = true
    · rw [ite_eq_left hCond] at h
      injection h with h
      subst h
      refine ⟨hLoc, replacePeerDeviceIdsNodup hPeerId hIds, ?_⟩
      intro p hpMem
      obtain ⟨orig, hOrigMem, hOrigEq⟩ := List.mem_map.mp hpMem
      cases hMatch : (orig.deviceId == peerId) with
      | false =>
        simp only [hMatch, Bool.false_eq_true, ↓reduceIte] at hOrigEq
        subst hOrigEq
        exact hPeers orig hOrigMem
      | true =>
        simp only [hMatch, ↓reduceIte] at hOrigEq
        subst hOrigEq
        obtain ⟨pv, pne, pnodup⟩ := hPeers peer (List.mem_of_find?_eq_some hFind)
        have hCores : ((peer.sessions.map fun s =>
            if s.core == detail.core then
              { s with title := detail.title, status := detail.status, live := detail.live }
            else s).map RemoteSessionSummary.core) = peer.sessions.map RemoteSessionSummary.core := by
          rw [List.map_map]
          have hIdFun : (RemoteSessionSummary.core ∘ fun (s : RemoteSessionSummary) =>
              if s.core == detail.core then
                { s with title := detail.title, status := detail.status, live := detail.live }
              else s) = RemoteSessionSummary.core := by
            funext s
            dsimp only [Function.comp]
            split <;> rfl
          rw [hIdFun]
        exact ⟨pv, pne, hCores.symm ▸ pnodup⟩
    · rw [ite_eq_right hCond] at h
      cases h

theorem disconnectPeerPreservesWellFormed {dir : DeviceDirectory} {peerId : DeviceId}
    {expectedEpoch : Option Nat} (wf : WellFormed dir) :
    WellFormed (disconnectPeer dir peerId expectedEpoch) := by
  rcases wf with ⟨hLoc, hIds, hPeers⟩
  have sameDev : ∀ p : PeerReplica, p.deviceId = peerId →
      (match expectedEpoch, p.reachability with
        | some ep, .online cur => if ep == cur then clearPeerVolatile p .offline else p
        | some _, .offline => p
        | some _, .connecting => p
        | none, _ => clearPeerVolatile p .offline).deviceId = peerId := by
    intro p hpId
    cases expectedEpoch with
    | none => exact hpId
    | some ep =>
      cases p.reachability with
      | offline | connecting => exact hpId
      | online cur =>
        dsimp only
        cases hEp : (ep == cur) <;> exact hpId
  refine ⟨hLoc, ?_, ?_⟩
  · unfold disconnectPeer
    rw [mapPeersDeviceIds dir.peers peerId _ sameDev]
    exact hIds
  · intro p hpMem
    unfold disconnectPeer at hpMem
    obtain ⟨orig, hOrigMem, hOrigEq⟩ := List.mem_map.mp hpMem
    obtain ⟨ov, one, onodup⟩ := hPeers orig hOrigMem
    cases hMatch : (orig.deviceId == peerId) with
    | false =>
      simp only [hMatch, Bool.false_eq_true, ↓reduceIte] at hOrigEq
      subst hOrigEq
      exact ⟨ov, one, onodup⟩
    | true =>
      simp only [hMatch, ↓reduceIte] at hOrigEq
      have hClearProps :
          validDeviceId (clearPeerVolatile orig .offline).deviceId = true ∧
          (clearPeerVolatile orig .offline).deviceId ≠ dir.localDeviceId ∧
          ((clearPeerVolatile orig .offline).sessions.map RemoteSessionSummary.core).Nodup := by
        refine ⟨ov, one, ?_⟩
        have hCores : (clearPeerVolatile orig .offline).sessions.map RemoteSessionSummary.core =
            orig.sessions.map RemoteSessionSummary.core := by
          simp [clearPeerVolatile, List.map_map, Function.comp]
        rw [hCores]
        exact onodup
      cases expectedEpoch with
      | none =>
        subst hOrigEq
        exact hClearProps
      | some ep =>
        cases hR : orig.reachability with
        | offline | connecting =>
          simp only [hR] at hOrigEq
          subst hOrigEq
          exact ⟨ov, one, onodup⟩
        | online cur =>
          simp only [hR] at hOrigEq
          cases hEp : (ep == cur) with
          | false =>
            simp only [hEp, Bool.false_eq_true, ↓reduceIte] at hOrigEq
            subst hOrigEq
            exact ⟨ov, one, onodup⟩
          | true =>
            simp only [hEp, ↓reduceIte] at hOrigEq
            subst hOrigEq
            exact hClearProps

private theorem findDisconnectedPeer (dir : DeviceDirectory) (peerId : DeviceId) :
    findPeer (disconnectPeer dir peerId none) peerId =
      (findPeer dir peerId).map (fun p => clearPeerVolatile p .offline) := by
  unfold findPeer disconnectPeer
  exact findMappedPeer dir.peers peerId (fun p => clearPeerVolatile p .offline) (fun _ h => h)

/-! ## Federation Contract -/

structure Contract : Prop where
  singleOwnerRouting :
    (∀ dir target core,
      routeSessionCommand dir target = .executeLocal core ↔
        target.deviceId = dir.localDeviceId ∧ core = target.core) ∧
    (∀ dir target peerId epoch core,
      routeSessionCommand dir target = .forwardRemote peerId epoch core →
        peerId = target.deviceId ∧
        peerId ≠ dir.localDeviceId ∧
        core = target.core ∧
        ∃ peer, findPeer dir peerId = some peer ∧ peer.reachability = .online epoch) ∧
    (∀ port, TransportAssumptions port →
      ∀ dir target peerId epoch core,
        dir.localDeviceId = port.localDeviceId →
        routeSessionCommand dir target = .forwardRemote peerId epoch core →
        port.commandSent peerId epoch core →
        port.commandReceivedByOwner target.deviceId epoch target.core)
  staleEpochDropped :
    (∀ dir peerId epoch seq summaries detail,
      (∀ peer, findPeer dir peerId = some peer → peer.reachability ≠ .online epoch) →
      acceptDirectory dir peerId epoch seq summaries = none ∧
        acceptSessionDetail dir peerId epoch seq detail = none) ∧
    (∀ dir peerId name newEpoch oldEpoch seq summaries detail dir',
      connectPeer dir peerId name newEpoch = some dir' →
      oldEpoch ≠ newEpoch →
      acceptDirectory dir' peerId oldEpoch seq summaries = none ∧
        acceptSessionDetail dir' peerId oldEpoch seq detail = none)
  replaySeqRejected :
    (∀ lastSeq incomingSeq,
      incomingSeq ≤ lastSeq → acceptSeq lastSeq incomingSeq = false) ∧
    (∀ dir peerId epoch seq summaries detail peer,
      findPeer dir peerId = some peer →
      seq ≤ peer.lastSeq →
      acceptDirectory dir peerId epoch seq summaries = none ∧
        acceptSessionDetail dir peerId epoch seq detail = none) ∧
    (∀ dir peerId epoch seq summaries dir' seq₂,
      acceptDirectory dir peerId epoch seq summaries = some dir' →
      seq₂ ≤ seq →
      acceptDirectory dir' peerId epoch seq₂ summaries = none)
  offlineClearsGhostSpinners :
    (∀ summary,
      effectiveSummaryLive .offline summary = false ∧
        effectiveSummaryLive .connecting summary = false) ∧
    (∀ peer summary,
      peer.reachability.isOnline = false →
      (remoteUnifiedRow peer summary).live = false) ∧
    (∀ dir peerId peer,
      findPeer (disconnectPeer dir peerId) peerId = some peer →
      peer.reachability = .offline ∧
        (∀ s ∈ peer.sessions, s.live = false ∧ effectiveSummaryLive peer.reachability s = false) ∧
        (∀ d ∈ peer.details, d.live = false)) ∧
    (∀ dir peerId core d,
      visibleRemoteDetail (disconnectPeer dir peerId) peerId core = some d →
      d.live = false)
  offlineHasNoStreamPreviews :
    (∀ dir peerId core,
      (∀ peer, findPeer dir peerId = some peer → peer.reachability.isOnline = false) →
      visibleRemotePreviews dir peerId core = []) ∧
    (∀ dir peerId core,
      visibleRemotePreviews (disconnectPeer dir peerId) peerId core = []) ∧
    (∀ dir peerId peer,
      findPeer (disconnectPeer dir peerId) peerId = some peer →
      ∀ d ∈ peer.details, d.previews = [])
  offlineDisablesControls :
    (∀ dir peerId,
      (∀ peer, findPeer dir peerId = some peer → peer.reachability.isOnline = false) →
      remoteInteractiveAllowed dir peerId = false) ∧
    (∀ dir peerId,
      remoteInteractiveAllowed (disconnectPeer dir peerId) peerId = false) ∧
    (∀ dir peerId core,
      remoteInteractiveAllowed dir peerId = false →
      peerId ≠ dir.localDeviceId →
      (∀ p ep c, routeSessionCommand dir ⟨peerId, core⟩ ≠ .forwardRemote p ep c) ∧
        (∀ c, routeSessionCommand dir ⟨peerId, core⟩ ≠ .executeLocal c)) ∧
    (∀ peer summary,
      peer.reachability.isOnline = false →
      (remoteUnifiedRow peer summary).interactiveAllowed = false)
  sessionRefUnique :
    (∀ d₁ d₂ core, d₁ ≠ d₂ → (⟨d₁, core⟩ : SessionRef) ≠ ⟨d₂, core⟩) ∧
    (∀ dir localSessions localProject localLive localOnline,
      WellFormed dir →
      (localSessions.map Session.core).Nodup →
      ((unifiedSessions dir localSessions localProject localLive localOnline).map
        UnifiedSessionRow.ref).Nodup) ∧
    (∀ dir peerId name epoch dir',
      WellFormed dir →
      connectPeer dir peerId name epoch = some dir' →
      WellFormed dir') ∧
    (∀ dir peerId epoch seq summaries dir',
      WellFormed dir →
      acceptDirectory dir peerId epoch seq summaries = some dir' →
      WellFormed dir') ∧
    (∀ dir peerId epoch seq detail dir',
      WellFormed dir →
      acceptSessionDetail dir peerId epoch seq detail = some dir' →
      WellFormed dir') ∧
    (∀ dir peerId expectedEpoch,
      WellFormed dir →
      WellFormed (disconnectPeer dir peerId expectedEpoch))

theorem verified : Contract := by
  have hRouteFwd : ∀ dir target peerId epoch core,
      routeSessionCommand dir target = .forwardRemote peerId epoch core →
        peerId = target.deviceId ∧
        peerId ≠ dir.localDeviceId ∧
        core = target.core ∧
        ∃ peer, findPeer dir peerId = some peer ∧ peer.reachability = .online epoch := by
    intro dir target peerId epoch core hRoute
    unfold routeSessionCommand at hRoute
    cases hLoc : (target.deviceId == dir.localDeviceId) with
    | true => simp [hLoc] at hRoute
    | false =>
      simp only [hLoc, Bool.false_eq_true, ↓reduceIte] at hRoute
      cases hFind : findPeer dir target.deviceId with
      | none => simp [hFind] at hRoute
      | some peer =>
        simp only [hFind] at hRoute
        cases hReach : peer.reachability with
        | offline | connecting => simp [hReach] at hRoute
        | online ep =>
          simp only [hReach, RouteDecision.forwardRemote.injEq] at hRoute
          rcases hRoute with ⟨hPeerEq, hEpEq, hCoreEq⟩
          have hDev : peer.deviceId = target.deviceId := findPeerDeviceId hFind
          have hTargetEq : peerId = target.deviceId := hPeerEq.symm.trans hDev
          have hNotLoc : target.deviceId ≠ dir.localDeviceId := by
            intro hEq
            simp [hEq] at hLoc
          subst hEpEq
          exact ⟨hTargetEq, hTargetEq ▸ hNotLoc, hCoreEq.symm, peer, hTargetEq ▸ hFind, hReach⟩
  have hStaleDrop : ∀ dir peerId epoch seq summaries detail,
      (∀ peer, findPeer dir peerId = some peer → peer.reachability ≠ .online epoch) →
      acceptDirectory dir peerId epoch seq summaries = none ∧
        acceptSessionDetail dir peerId epoch seq detail = none := by
    intro dir peerId epoch seq summaries detail hNotEpoch
    unfold acceptDirectory acceptSessionDetail
    cases hFind : findPeer dir peerId with
    | none => exact ⟨rfl, rfl⟩
    | some peer =>
      have hNe : (peer.reachability == .online epoch) = false :=
        beq_eq_false_iff_ne.mpr (hNotEpoch peer hFind)
      simp [hNe]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · -- singleOwnerRouting
    refine ⟨?_, hRouteFwd, ?_⟩
    · intro dir target core
      constructor
      · intro hRoute
        unfold routeSessionCommand at hRoute
        cases hLoc : (target.deviceId == dir.localDeviceId) with
        | true =>
          simp only [hLoc, ↓reduceIte, RouteDecision.executeLocal.injEq] at hRoute
          exact ⟨beq_iff_eq.mp hLoc, hRoute.symm⟩
        | false =>
          simp only [hLoc, Bool.false_eq_true, ↓reduceIte] at hRoute
          cases hFind : findPeer dir target.deviceId with
          | none => simp [hFind] at hRoute
          | some peer =>
            simp only [hFind] at hRoute
            cases hR : peer.reachability <;> simp [hR] at hRoute
      · rintro ⟨hDev, rfl⟩
        simp [routeSessionCommand, hDev]
    · intro port assumptions dir target peerId epoch core hLocalId hRoute hSent
      obtain ⟨hPeerEq, hNotLoc, hCoreEq, _⟩ := hRouteFwd dir target peerId epoch core hRoute
      have hNotPortLoc : peerId ≠ port.localDeviceId := hLocalId ▸ hNotLoc
      have hDelivered := assumptions.ownerDelivery peerId epoch core hSent hNotPortLoc
      simpa [hPeerEq, hCoreEq] using hDelivered
  · -- staleEpochDropped
    refine ⟨hStaleDrop, ?_⟩
    intro dir peerId name newEpoch oldEpoch seq summaries detail dir' hConn hNe
    apply hStaleDrop
    intro peer hFind'
    unfold connectPeer at hConn
    by_cases hBad : (!validDeviceId peerId || peerId == dir.localDeviceId || newEpoch == 0) = true
    · rw [ite_eq_left hBad] at hConn
      cases hConn
    · rw [ite_eq_right hBad] at hConn
      cases hFind : findPeer dir peerId with
      | none =>
        simp only [hFind, Option.some.injEq] at hConn
        subst hConn
        unfold findPeer at hFind'
        rw [List.find?_append, show dir.peers.find? (fun p => p.deviceId == peerId) = none from hFind] at hFind'
        simp only [Option.none_or, List.find?_cons, beq_self_eq_true, Option.some.injEq] at hFind'
        subst hFind'
        intro hEq
        injection hEq with hEp
        exact hNe hEp.symm
      | some existing =>
        simp only [hFind] at hConn
        have hExistingId : existing.deviceId = peerId := findPeerDeviceId hFind
        by_cases hLt : existing.lastEpoch < newEpoch
        · simp only [hLt, ↓reduceIte, Option.some.injEq] at hConn
          subst hConn
          unfold findPeer at hFind'
          dsimp only at hFind'
          obtain rfl := findReplacedPeerEq hFind' hFind hExistingId
          intro hEq
          change Reachability.online newEpoch = Reachability.online oldEpoch at hEq
          injection hEq with hEp
          exact hNe hEp.symm
        · simp [hLt] at hConn
  · -- replaySeqRejected
    refine ⟨?_, ?_, ?_⟩
    · intro lastSeq incomingSeq hLe
      simp [acceptSeq, Nat.not_lt.mpr hLe]
    · intro dir peerId epoch seq summaries detail peer hFind hLe
      have hSeqFalse : acceptSeq peer.lastSeq seq = false := by
        simp [acceptSeq, Nat.not_lt.mpr hLe]
      unfold acceptDirectory acceptSessionDetail
      rw [hFind]
      simp [hSeqFalse]
    · intro dir peerId epoch seq summaries dir' seq₂ hAcc hLe
      unfold acceptDirectory at hAcc
      cases hFind : findPeer dir peerId with
      | none => simp [hFind] at hAcc
      | some peer =>
        rw [hFind] at hAcc
        dsimp only at hAcc
        have hPeerId : peer.deviceId = peerId := findPeerDeviceId hFind
        by_cases hCond : (peer.reachability == .online epoch &&
            acceptSeq peer.lastSeq seq &&
            decide (summaries.map RemoteSessionSummary.core).Nodup) = true
        · rw [ite_eq_left hCond] at hAcc
          injection hAcc with hAcc
          subst hAcc
          unfold acceptDirectory
          have hFind' : findPeer
              { dir with peers := dir.peers.map (fun p =>
                if p.deviceId == peerId then
                  { peer with
                    lastSeq := seq
                    sessions := summaries
                    details := peer.details.filter (fun d => (summaries.map RemoteSessionSummary.core).contains d.core) }
                else p) } peerId =
              some { peer with
                lastSeq := seq
                sessions := summaries
                details := peer.details.filter (fun d => (summaries.map RemoteSessionSummary.core).contains d.core) } := by
            unfold findPeer
            dsimp only
            exact findReplacedPeer _ hFind hPeerId
          rw [hFind']
          have hSeqFalse : acceptSeq seq seq₂ = false := by
            simp [acceptSeq, Nat.not_lt.mpr hLe]
          simp [hSeqFalse]
        · rw [ite_eq_right hCond] at hAcc
          cases hAcc
  · -- offlineClearsGhostSpinners
    refine ⟨fun _ => ⟨rfl, rfl⟩, ?_, ?_, ?_⟩
    · intro peer summary hOff
      simp [remoteUnifiedRow, effectiveSummaryLive, hOff]
    · intro dir peerId peer hFind
      rw [findDisconnectedPeer] at hFind
      cases hOrig : findPeer dir peerId with
      | none => simp [hOrig] at hFind
      | some orig =>
        simp only [hOrig, Option.map_some, Option.some.injEq] at hFind
        subst hFind
        refine ⟨rfl, ?_, ?_⟩
        · intro s hsMem
          simp only [clearPeerVolatile, List.mem_map] at hsMem
          obtain ⟨_, _, rfl⟩ := hsMem
          exact ⟨rfl, rfl⟩
        · intro d hdMem
          simp only [clearPeerVolatile, List.mem_map] at hdMem
          obtain ⟨_, _, rfl⟩ := hdMem
          rfl
    · intro dir peerId core d hVis
      unfold visibleRemoteDetail at hVis
      rw [findDisconnectedPeer] at hVis
      cases hOrig : findPeer dir peerId with
      | none =>
        rw [hOrig] at hVis
        cases hVis
      | some orig =>
        rw [hOrig] at hVis
        dsimp only [Option.map] at hVis
        cases hDet : (clearPeerVolatile orig .offline).details.find? (fun x => x.core == core) with
        | none =>
          rw [hDet] at hVis
          cases hVis
        | some det =>
          rw [hDet] at hVis
          injection hVis with hVis
          subst hVis
          rfl
  · -- offlineHasNoStreamPreviews
    refine ⟨?_, ?_, ?_⟩
    · intro dir peerId core hNotOnline
      unfold visibleRemotePreviews visibleRemoteDetail
      cases hFind : findPeer dir peerId with
      | none => rfl
      | some peer =>
        have hOff := hNotOnline peer hFind
        dsimp only
        cases peer.details.find? (fun d => d.core == core) with
        | none => rfl
        | some d =>
          dsimp only
          rw [hOff]
          rfl
    · intro dir peerId core
      unfold visibleRemotePreviews visibleRemoteDetail
      rw [findDisconnectedPeer]
      cases findPeer dir peerId with
      | none => rfl
      | some orig =>
        dsimp only [Option.map]
        cases (clearPeerVolatile orig .offline).details.find? (fun d => d.core == core) with
        | none => rfl
        | some d => rfl
    · intro dir peerId peer hFind d hdMem
      rw [findDisconnectedPeer] at hFind
      cases hOrig : findPeer dir peerId with
      | none => simp [hOrig] at hFind
      | some orig =>
        simp only [hOrig, Option.map_some, Option.some.injEq] at hFind
        subst hFind
        simp only [clearPeerVolatile, List.mem_map] at hdMem
        obtain ⟨_, _, rfl⟩ := hdMem
        rfl
  · -- offlineDisablesControls
    refine ⟨?_, ?_, ?_, ?_⟩
    · intro dir peerId hNotOnline
      unfold remoteInteractiveAllowed
      cases hLoc : (peerId == dir.localDeviceId) with
      | true => simp
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte]
        cases hFind : findPeer dir peerId with
        | none => rfl
        | some peer => exact hNotOnline peer hFind
    · intro dir peerId
      unfold remoteInteractiveAllowed
      have hSameLoc : (disconnectPeer dir peerId).localDeviceId = dir.localDeviceId := rfl
      rw [hSameLoc]
      cases hLoc : (peerId == dir.localDeviceId) with
      | true => simp
      | false =>
        simp only [Bool.false_eq_true, ↓reduceIte]
        rw [findDisconnectedPeer]
        cases findPeer dir peerId with
        | none => rfl
        | some orig => rfl
    · intro dir peerId core hDis hNotLoc
      have hLocB : (peerId == dir.localDeviceId) = false := beq_eq_false_iff_ne.mpr hNotLoc
      unfold remoteInteractiveAllowed at hDis
      simp only [hLocB, Bool.false_eq_true, ↓reduceIte] at hDis
      refine ⟨?_, ?_⟩
      · intro p ep c hFwd
        unfold routeSessionCommand at hFwd
        simp only [hLocB, Bool.false_eq_true, ↓reduceIte] at hFwd
        cases hFind : findPeer dir peerId with
        | none => simp [hFind] at hFwd
        | some peer =>
          simp only [hFind] at hDis hFwd
          cases hR : peer.reachability with
          | offline | connecting => simp [hR] at hFwd
          | online e => simp [hR, Reachability.isOnline] at hDis
      · intro c hLocExec
        unfold routeSessionCommand at hLocExec
        simp only [hLocB, Bool.false_eq_true, ↓reduceIte] at hLocExec
        cases hFind : findPeer dir peerId with
        | none => simp [hFind] at hLocExec
        | some peer =>
          simp only [hFind] at hLocExec
          cases hR : peer.reachability <;> simp [hR] at hLocExec
    · intro peer summary hOff
      simp [remoteUnifiedRow, hOff]
  · -- sessionRefUnique
    refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩
    · intro d₁ d₂ core hNe hEq
      injection hEq with hDev _
      exact hNe hDev
    · intro dir localSessions localProject localLive localOnline wf hLocal
      exact unifiedSessionsNodup localProject localLive localOnline wf hLocal
    · intro dir peerId name epoch dir' wf hConn
      exact connectPeerPreservesWellFormed wf hConn
    · intro dir peerId epoch seq summaries dir' wf hAcc
      exact acceptDirectoryPreservesWellFormed wf hAcc
    · intro dir peerId epoch seq detail dir' wf hAcc
      exact acceptSessionDetailPreservesWellFormed wf hAcc
    · intro dir peerId expectedEpoch wf
      exact disconnectPeerPreservesWellFormed wf

end DL.Runtime.DeviceFederation
