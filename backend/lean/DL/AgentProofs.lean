import DL.SuperAgent

namespace DL.AgentTool

theorem verified : Contract := by
  constructor
  · intro d h
    exact (by simpa [visible, Bool.and_eq_true, Bool.or_eq_true] using h :
      d.role = .router ∧ d.id.origin = .core ∧ (d.effect = .coordination ∨ d.effect = .observation)).2
  · intro dir gs role d c h
    simp only [allowed, Bool.and_eq_true] at h
    exact h.1.2
  · intro dir gs role d c spec effect
    simp [allowed, modeAllows, spec, effect]
  · intro gs owner tool scope h
    obtain ⟨g, mem, allowed⟩ := List.any_eq_true.mp h
    simp only [Bool.and_eq_true, beq_iff_eq] at allowed
    exact ⟨g, mem, allowed.1.1, allowed.1.2, allowed.2⟩
  · intro gs owner g h
    simpa [deleteWorker, List.mem_filter] using (List.mem_filter.mp h).2
  · intro gs owner g mem ne
    exact List.mem_filter.mpr ⟨mem, by simp [ne]⟩
  · intro host live asked id verdict gs changed
    unfold approve at *
    split at changed
    · rename_i h
      simp only [Bool.and_eq_true, beq_iff_eq] at h
      obtain ⟨⟨⟨⟨same, yes⟩, reason⟩, alive⟩, within⟩ := h
      exact ⟨same, yes, alive, within, by simp [same, yes, reason, alive, within]⟩
    · exact False.elim (changed rfl)
  · intro dir gs epoch e out h
    unfold issue at h
    split at h <;> try contradiction
    rename_i enabled
    cases h
    exact ⟨(Bool.and_eq_true_iff.mp enabled).2, rfl, rfl, rfl, rfl⟩
  · intro dir gs epoch e h
    cases seen : e.issuedAt <;> simp [seen] at h
    simp [issue, seen]
  · intro dir gs epoch e
    unfold loseContinuation
    split <;> rename_i h <;> simp_all [issue, beq_iff_eq]
  · intro e
    by_cases active : e.phase = .issued <;> cases k : e.definition.duration <;> simp [requestStop, active, k]
    rename_i stoppable
    cases stoppable <;> split <;> exact ⟨rfl, rfl⟩
  · intro port e r out h
    unfold receive at h
    split at h <;> try contradiction
    rename_i accepted
    cases h
    simp only [Bool.and_eq_true, beq_iff_eq] at accepted
    exact ⟨accepted.1.1.1.1.2, accepted.1.1.1.2, accepted.1.1.2, accepted.1.2, rfl⟩
  · intro p laws defs wire d args h
    cases decoded : p.decode wire with
    | none => simp [resolveCall, decoded] at h
    | some pair =>
      obtain ⟨alias, value⟩ := pair
      cases found : defs[alias]? with
      | none => simp [resolveCall, decoded, found] at h
      | some defn =>
        simp [resolveCall, decoded, found] at h
        obtain ⟨rfl, rfl⟩ := h
        exact ⟨alias, laws.callNotAssistantText _ _ _ decoded,
          (laws.offerExact _ _ _).mpr ⟨defn, found, rfl⟩⟩
  · intro offered alias args tool canonical h
    cases found : offered[alias]? with
    | none => simp [terminalArgs, found] at h
    | some selected =>
      cases normalized : normalizeTerminalArgs selected args with
      | none => simp [terminalArgs, found, normalized] at h
      | some value =>
        by_cases valid : validates 32 (terminalInput selected) value = true
        · simp [terminalArgs, found, normalized, valid] at h
          obtain ⟨rfl, rfl⟩ := h
          exact ⟨rfl, normalized, valid⟩
        · simp [terminalArgs, found, normalized, valid] at h
  · intro tool revision args yes
    exact beq_iff_eq.mp (Bool.and_eq_true_iff.mp yes).1

end DL.AgentTool

namespace DL.AgentMcp

theorem verified : Contract := by
  constructor
  · intro s e q v tools header out action h
    unfold handshake at h
    split at h <;> try contradiction
    rename_i allowed
    cases h
    simp only [Bool.and_eq_true, beq_iff_eq] at allowed
    exact ⟨allowed.1.1.1.1.2, allowed.1.1.1.2, allowed.1.1.2, allowed.1.2, rfl, rfl⟩
  · intro s e q items token out h
    simp only [ingestPage] at h
    split at h <;> try contradiction
    split at h <;> try contradiction
    cases h
    exact ⟨rfl, rfl⟩
  · intro s e q items out h
    simp only [ingestPage] at h
    split at h <;> try contradiction
    cases h
    exact ⟨rfl, rfl⟩
  · intro s c ready
    simp [listChanged, invalidateCatalog, invoke, ready]
  · intro s rpc items cursor h
    rcases h with h | h <;> simp [listChanged, invalidateCatalog, ingestPage, h]
  · intro s c out send h
    simp only [invoke] at h
    split at h <;> try contradiction
    rename_i allowed
    simp only [Bool.and_eq_true, beq_iff_eq] at allowed
    exact ⟨allowed.1.1.1.1.2, allowed.1.1.2⟩
  · intro s c sent
    have mem := List.contains_iff_mem.mp sent
    simp [invoke, mem]
  · intro s epoch rpc stale
    simp [correlate, stale]
  · intro s e q result p payload out h
    cases found : correlate s e q with
    | none => simp [complete, found] at h
    | some ticket =>
      simp [complete, found] at h
      obtain ⟨rfl, rfl, rfl⟩ := h
      intro x mem
      simpa using (List.mem_filter.mp mem).2
  · intro port laws s epoch rpc result p payload out delivered done
    have same : epoch = s.epoch := by
      by_cases yes : epoch = s.epoch
      · exact yes
      · simp [complete, correlate, yes] at done
    refine ⟨same, ?_⟩
    cases h : s.transport with
    | stdio program => exact laws.stdioFramed program epoch rpc (h ▸ delivered)
    | streamableHttp endpoint => exact laws.httpBound endpoint epoch rpc (h ▸ delivered)
  · intro s
    exact ⟨rfl, rfl, rfl⟩
  · intro s out send h
    simp [connect, disconnect, invalidateCatalog] at h
    obtain ⟨rfl, rfl⟩ := h
    exact ⟨rfl, rfl, rfl⟩

end DL.AgentMcp

namespace DL.AgentGithub

theorem verified : Contract := by
  constructor
  · intro p c e h
    simp only [admitting, Bool.and_eq_true] at h
    exact ⟨h.2, h.1.1.2⟩
  · intro p c e h
    exact (Bool.and_eq_true_iff.mp h).2
  · intro p laws c source e h
    have bound := (Bool.and_eq_true_iff.mp h).2
    cases source with
    | webhook => exact laws.webhookBodyBound c.id e bound
    | poll => exact laws.apiPageBound c.id e bound
  · intro p c source s e seen
    simp [ingest, List.contains_iff_mem.mp seen]
  · intro p c s previous next items out h
    unfold commitPage at h
    split at h <;> try contradiction
    rename_i allowed
    simp only [Bool.and_eq_true, beq_iff_eq] at allowed
    cases h
    exact ⟨allowed.1.1, by simp [Thread.put], allowed.2, fun other ne => by simp [Thread.put, ne]⟩
  · intro c rev gs owner pull spec body h
    simp only [postAllowed, authorized, Bool.and_eq_true] at h
    exact ⟨h.1.1.2, by simpa using h.1.2⟩

end DL.AgentGithub

namespace DL.AgentRouting

private theorem chooseThread {e subs t} (h : choose e subs = .thread t) :
    e.thread = some t ∧ subs t = true := by
  unfold choose at h
  split at h <;> try contradiction
  split at h <;> try contradiction
  rename_i id target
  split at h <;> try contradiction
  cases h
  exact ⟨target, by assumption⟩

private theorem gateThread {p e subs t} (h : gate p e subs = .thread t) :
    e.thread = some t ∧ subs t = true := by
  unfold gate at h
  split at h <;> try contradiction
  split at h <;> try contradiction
  split at h <;> try contradiction
  split at h <;> try contradiction
  split at h
  · rename_i id selected
    cases h
    exact chooseThread selected
  · split at h <;> contradiction

private theorem ownerSource {position fact event} (h : ownerTrigger position fact = some event) :
    event.origin = .human 0 := by
  cases fact <;> simp [ownerTrigger] at h
  all_goals subst event; rfl

private theorem ownerStage {d s ts history fact out}
    (h : stageOwnerIngress d s ts history fact = some out) :
    ∃ event, ownerTrigger history.length fact = some event ∧ event.core = s.core ∧
      priority event = true ∧ out.active = none ∧ out.epoch = s.epoch + 1 ∧
      out.backlog = activeEvents s ++ s.backlog ++ [⟨s.nextId, event⟩] ∧
      out.committed = s.committed ∧ out.outbox = s.outbox ∧
      callbackCurrent out (some (ownerHead s)) = false := by
  cases got : ownerTrigger history.length fact with
  | none => simp [stageOwnerIngress, got] at h
  | some event =>
    have source := ownerSource got
    have human : priority event = true := by simp [priority, source]
    by_cases rejected : event.core ≠ s.core ∨ event.sourceId.isEmpty = true ∨ key event ∈ s.seen
    · have rejected' : (event.core != s.core || event.sourceId.isEmpty ||
          !accepted ownerPolicy event || s.seen.contains (key event)) = true := by
        simpa [ownerPolicy, accepted, List.contains_iff_mem, or_assoc] using rejected
      have ignored : ingest ownerPolicy s event (fun _ => false) = (s, .ignored) := by
        unfold ingest
        rw [ite_eq_left rejected']
      by_cases writable : Thread.mayWrite d s.core = true <;>
        by_cases index : indexable s = true <;>
        simp [stageOwnerIngress, got, localIngress, commitIngress, ignored, writable, index] at h
    · have admitted : event.core = s.core ∧ event.sourceId.isEmpty = false ∧ key event ∉ s.seen := by
        simpa [not_or] using rejected
      let next := interrupt { s with nextId := s.nextId + 1, seen := key event :: s.seen }
        ⟨s.nextId, event⟩
      have routed : ingest ownerPolicy s event (fun _ => false) = (next, .queued) := by
        simp [ingest, admitted.1, admitted.2.1, admitted.2.2, ownerPolicy, accepted, gate, human, next]
      by_cases writable : Thread.mayWrite d s.core = true <;>
        by_cases index : indexable next = true <;>
        simp [stageOwnerIngress, got, localIngress, commitIngress, routed, writable, index] at h
      subst out
      refine ⟨event, rfl, admitted.1, human, rfl, rfl, rfl, rfl, rfl, ?_⟩
      have newer : ownerHead next = some event.sourceId := by
        simp [ownerHead, next, interrupt, key, source, admitted.1]
      have different : ownerHead s ≠ some event.sourceId := by
        intro same
        unfold ownerHead at same
        obtain ⟨k, found, text⟩ := Option.map_eq_some_iff.mp same
        obtain ⟨sameCore, origin⟩ := Bool.and_eq_true_iff.mp
          (List.find?_some (p := fun k : EventKey => k.1 == s.core && k.2.1 == .human 0) found)
        obtain ⟨core, src, id⟩ := k
        change (src == .human 0) = true at origin
        change (core == s.core) = true at sameCore
        change id = event.sourceId at text
        have srcEq := beq_iff_eq.mp origin
        subst src; subst id
        have mem := List.mem_of_find?_eq_some found
        change (core, Source.human 0, event.sourceId) ∈ s.seen at mem
        have coreEq : core = event.core := (beq_iff_eq.mp sameCore).trans admitted.1.symm
        exact admitted.2.2 (by simpa [key, source, coreEq] using mem)
      simp [callbackCurrent, newer, different]

theorem verified : Contract := by
  constructor
  · exact Thread.verified
  · intros; rfl
  · intros; rfl
  · intro s member c out h
    unfold teamCall at h
    split at h <;> try contradiction
    rename_i ok
    cases h
    simp only [Bool.and_eq_true, beq_iff_eq] at ok
    exact ⟨rfl, ok.1.1.2, ok.1.2, ok.2⟩
  · intro s member result m mem finished
    apply List.mem_map.mpr
    exact ⟨m, mem, by simp [finished]⟩
  · intro a b ne
    simp [versionAllows, ne]
  · intro p e subs h
    cases yes : accepted p e <;> simp_all [gate]
  · intro p e subs h
    cases decision : p.rule e with
    | none => simp [decision] at h
    | some yes =>
      cases yes <;> simp [gate, decision]
      all_goals split <;> try (intro h; cases h)
      all_goals split <;> try (intro h; cases h)
      all_goals split <;> try (intro h; cases h)
      all_goals split <;> (intro h; cases h)
  · intro p e subs v h
    unfold afterAssessment at h
    split at h <;> try contradiction
    rename_i good
    simpa only [Bool.and_eq_true, beq_iff_eq] using good
  · intro p s e subs t event out h
    simp only [ingest] at h
    split at h
    · cases h
    rename_i admitted
    split at h
    · cases h
    · cases h
    · split at h <;> cases h
    · rename_i id route
      cases h
      have ok : accepted p e = true := by
        cases he : accepted p e <;> simp [he] at admitted ⊢
      exact ⟨ok, (gateThread route).1, (gateThread route).2, rfl⟩
  · intro p d s ts e subs out threads t ev h
    cases delivery : ingest p s e subs with
    | mk next action =>
      cases action <;> simp [commitIngress, delivery] at h
      rename_i target event
      split at h <;> try contradiction
      rename_i id snapshot stored
      obtain ⟨rfl, rfl, rfl, rfl⟩ := h
      exact ⟨id, stored⟩
  · intro p d s ts e subs out threads action h
    cases allow : Thread.mayWrite d s.core <;> simp [localIngress, allow] at h
    cases result : commitIngress p d s ts e subs with
    | none => simp [result] at h
    | some value =>
      obtain ⟨state, stored, route⟩ := value
      simp [result] at h
      obtain ⟨bound, rfl, rfl, rfl⟩ := h
      exact ⟨rfl, bound, rfl⟩
  · intro p s e subs seen
    simp [ingest, List.contains_iff_mem.mp seen]
  · intro s out b h
    unfold begin at h
    split at h <;> try contradiction
    cases h
    exact ⟨by simpa only [List.length_take] using Nat.min_le_left batchLimit s.backlog.length,
      List.take_append_drop ..⟩
  · intro p s e subs same nonempty ok fresh human
    have absent : key e ∉ s.seen := fun mem => by
      have yes := List.contains_iff_mem.mpr mem
      rw [fresh] at yes
      contradiction
    simp [ingest, same, nonempty, ok, absent, gate, human, interrupt, activeEvents]
  · intro d ts s epoch actions stale
    cases found : s.active <;> simp [commit, found, stale]
  · intro d ts s epoch actions out sent h
    unfold commit at h
    split at h <;> try contradiction
    split at h <;> try contradiction
    cases h
    exact ⟨rfl, rfl, rfl⟩
  · intro d ts s epoch actions out sent h
    unfold commit at h
    split at h <;> try contradiction
    split at h <;> try contradiction
    cases h
    rfl
  · intros; rfl
  · intro dev dir ts history s fact success after out h
    cases h with
    | unchanged no => simp [no]
    | committed yes guard staged =>
      simp only [yes, ite_true, true_and]
      exact ⟨guard, ownerStage staged⟩
  · intro s; rfl
  · intro s row mem pending
    exact List.mem_map.mpr ⟨row, mem, by simp [recoverAction, pending]⟩
  · intro s row mem issued
    exact List.mem_map.mpr ⟨row, mem, by simp [recoverAction, issued]⟩
  · intro s key fence out act h
    cases found : headAction s with
    | none => simp [claimExternal, found] at h
    | some row =>
      have pending : row.state = .pending := by
        have p := List.find?_some (show s.outbox.find? (fun a => a.state == .pending) = some row from found)
        exact beq_iff_eq.mp p
      by_cases ok : (row.key = key ∧ row.issuedAt = none) ∧ external row.decision = true
      · simp [claimExternal, found, ok.1.1, ok.1.2, ok.2] at h
        exact ⟨row, rfl, pending, ok.1.2, ok.1.1, h.2, h.2 ▸ ok.2⟩
      · simp [claimExternal, found, Bool.and_eq_true, ok] at h
  · intro s receipt authentic out h
    cases found : s.outbox.find? (fun row => row.key == receipt.key) with
    | none => simp [settleExternal, found] at h
    | some row =>
      simp [settleExternal, found] at h
      have matched : (row.key == receipt.key) = true :=
        List.find?_some (p := fun (a : ActionRow) => a.key == receipt.key) found
      refine ⟨⟨row, List.mem_of_find?_eq_some found, beq_iff_eq.mp matched, h.1.1.1.2, h.1.2⟩, ?_⟩
      rw [← h.2]
      intro final mem key
      obtain ⟨original, _, rfl⟩ := List.mem_map.mp mem
      have same : original.key = receipt.key := by
        by_cases eq : original.key = receipt.key
        · exact eq
        · simp [eq] at key
      simp [same]
  · intro dev d ts history s key next out result h
    cases h with
    | delegated p r w goal b sr _ core _ _ guard => exact .inr ⟨p, r, w, b, sr, rfl, core, guard⟩
    | observed => exact .inl rfl
  · intro d ts history core link row h
    cases valid : Thread.resolves d ts core .router link
    · simp [observeLink, valid] at h
    · rfl
  · intros; simp [allowedDecision, proactive]
  · intro p e target h
    simp only [stopAllowed, Bool.and_eq_true, beq_iff_eq] at h
    exact ⟨h.1.1, h.2⟩

end DL.AgentRouting

namespace DL.AgentDeployment

private theorem transferShape {s old direction out} (h : transfer s old direction = some out) :
    old = s.lease ∧ ∃ next, target s.lease.controller direction = some next ∧
      out.state = { s with
        lease := ⟨s.lease.core, next, s.lease.epoch + 1⟩
        checkpoint := recoverCompute s.checkpoint } := by
  cases found : target s.lease.controller direction with
  | none => by_cases ok : old = s.lease <;> simp [transfer, current, ok, found] at h
  | some next =>
    by_cases ok : old = s.lease
    · simp [transfer, current, ok, found] at h
      subst out
      exact ⟨ok, next, rfl, rfl⟩
    · simp [transfer, current, ok] at h

private theorem oldLeaseFenced {s old direction out} (h : transfer s old direction = some out) :
    current out.state old = false := by
  obtain ⟨rfl, _, _, hs⟩ := transferShape h
  rw [hs]
  apply Bool.eq_false_iff.mpr
  intro same
  exact Nat.ne_of_lt (Nat.lt_succ_self _) (congrArg Lease.epoch (beq_iff_eq.mp same))

theorem verified (tools : AgentTool.Contract) : Contract := by
  constructor
  · intro s a b ha hb
    exact (beq_iff_eq.mp ha).trans (beq_iff_eq.mp hb).symm
  · intros; rfl
  · intro s id task off
    simp [pauseForDevice, off]
  · intro s dev id task online waiting unobserved
    simp [resumeDevice, online, waiting, unobserved]
  · intro s token out h
    unfold restart at h
    split at h <;> try contradiction
    cases h
    exact ⟨rfl, rfl, rfl, rfl⟩
  · intro s old direction out h
    obtain ⟨_, _, _, hs⟩ := transferShape h
    exact ⟨oldLeaseFenced h, by rw [hs], by rw [hs]⟩
  · intro s old direction out h
    obtain ⟨_, _, _, hs⟩ := transferShape h
    rw [hs]
    exact ⟨rfl, rfl, rfl, rfl, rfl⟩
  · intro s old direction out record dir gs epoch h mem
    obtain ⟨_, _, _, hs⟩ := transferShape h
    rw [hs] at mem
    obtain ⟨original, _, rfl⟩ := List.mem_map.mp mem
    exact tools.noRecoveryIssue dir gs epoch original.call
  · intro s token dir role defn call row seen
    simp [stageCall, seen]
  · intro s old direction out dir threadDir id port receipt actions epoch key notice authentic h
    have stale := oldLeaseFenced h
    simp [registerCall, issueCall, settleCall, releaseRouterBatch, claimRouterNotice,
      settleRouterNotice, stale]
  · intro s old direction out dev dir key before next after result h localStep
    cases localStep with
    | commit allowed _ _ => simp [oldLeaseFenced h] at allowed
  · intro p laws dev token revision h
    obtain ⟨commit, durable⟩ := laws.runnerFenced dev token revision h
    exact ⟨laws.conditionalCommit token revision commit, durable⟩

end DL.AgentDeployment

namespace DL.AgentWatchdog

theorem verified : Contract := by
  constructor
  · intro cfg s check same
    simp [tick, due, same]
  · intro cfg s check n h
    unfold recovery at h
    split at h <;> try contradiction
    rename_i safe
    simp [Bool.or_eq_true, Bool.not_eq_true, Nat.not_le] at safe
    exact ⟨safe.1.1, safe.1.2, safe.2⟩
  · intro cfg s check same
    simp [tick, due, same]
  · intro cfg s id v flag stale
    simp [decide, stale]
  · intro cfg s id v unresolved out h
    by_cases fresh : s.assessment = some id
    · cases v <;> cases unresolved <;>
        by_cases limit : cfg.maxWorkerRestarts ≤ s.workerRestarts <;>
        simp_all [decide, Nat.not_le]
    · simp [decide, fresh] at h
  · intro t
    cases h : t.waiting <;> simp [restartWorker, AgentDeployment.fenceTask, h]

end DL.AgentWatchdog

namespace DL.SuperAgent

theorem verified : Contract :=
  ⟨AgentRouting.verified, StreamPreview.verified, AgentTrace.verified, AgentNativeTimer.verified, AgentTeam.verified AgentRouting.verified, AgentTeamDevice.verified, AgentNativeNote.verified, AgentNativePermission.verified,
    AgentNativeRead.verified, AgentNativeTerminal.verified, AgentNativeDelegate.verified, AgentNativeParallel.verified, AgentRouterNative.verified, AgentDispatchRoute.verified, AgentRouterRead.verified,
    AgentTimer.verified, AgentGroupChat.verified, AgentCalendar.verified,
    AgentPump.verified, AgentIdle.verified, AgentIdleDispatch.verified, AgentReadOutbox.verified,
     AgentAssessment.verified AgentRouting.verified, AgentMailbox.verified, Thread.Channel.verified, AgentDispatchOutbox.verified,
    AgentNoticeOutbox.verified, AgentPullComment.verified, AgentPermission.verified,
    AgentAutoReview.verified, AgentWorkerDeletion.verified,
    AgentTool.verified, AgentTool.Bash.verified, AgentMcp.verified, AgentMcp.StdioHost.verified, AgentMcp.StreamableHttp.verified,
     AgentMcp.WorkerNative.verified, AgentGithub.verified, AgentGithub.NativeIngress.verified, AgentGithubRead.verified,
     AgentGithubWrite.verified, AgentDeployment.verified AgentTool.verified, AgentDeployment.WorkspaceHandoff.verified,
    AgentDeployment.RemoteAuthority.verified, AgentDeviceDaemon.verified, AgentDeviceDaemon.Scheduling.verified,
      AgentWatchdog.verified, AgentWatchdog.Production.verified, AgentWatchdog.Recovery.verified,
     AgentDeployment.PortableExecution.verified AgentTool.verified, Terminal.verified⟩

end DL.SuperAgent
