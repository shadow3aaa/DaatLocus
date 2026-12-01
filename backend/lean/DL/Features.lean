import DL.Model

/-!
# DL 的可观察契约：前提 → 结果；应排除的轨迹

* F01 有 Core、可写存储、同一提交键和原文 → 找回同一工作项；拒绝异文覆盖或重试重新排队。
* F02 已调度的活 Core、存储在线 → 可直接持久答复；结束模型回合本身不算送达。
* F03 已调度的父请求、本会话 worker、新子键、在线 → 子请求绑定执行者、约束与附件；不允许跨会话委派。
* F04 活请求及其执行者、在线 → 补充进入该请求收件箱；不能按“最近活跃”改投兄弟任务。
* F05 已调度的活请求、正确回程、在线 → 可投递进展/产物/失败；B 先返回也不能用 A 的回程替代。
* F06 请求排队、存储持续在线、每个占用的回合最终让出、Actor 获得弱公平调度 → 队列向前推进。
* F07 客户端消费至指定持久前缀 → 会话、任务卡与交付等于该前缀权威视图；Core 回合结束不能完成子任务。
* F08 活请求可离线发起取消。待处理意图是易失的，可重试；在线提交后取消生效，才允许向用户确认。
  生效前允许已获权调用；生效后禁止新发送；迟到回执不复活任务。不能把按钮点击当作持久取消。
* F09 可用设备、已调度 worker、有效授权 → 可登记、发送、记录成功或失败；工具提议不是执行。
* F10 实际发送时校验请求、worker、资源及当前策略；只有认证的策略更新能扩大权限，建议或委派不能授权。
* F11 已登记但无可信回执 → 结果未知；收到该调用的设备回执并成功提交后才确认。模型文字不能生成设备回执。
* F12 在持久存储未损毁且未显式删除的故障范围内，重启保留原请求、排队、结果与登记，撤销易失发送许可；
  登记后未发出和已发出未收到回执都不能自动重试。恢复可读不蕴含设备或数据库最终在线。
-/

namespace DL

variable {S : Type} (m : Model S)

def Live (s : S) (r : Request) := ∃ p, m.phase s r = some p ∧ p.live

def OwnsTurn (s : S) (src : Turn) (r : Request) :=
  m.active s src.actor = some src ∧ m.ticket s r = some (src.actor,src.slot)

/-- Acceptance is a durable observation. A retry is a read of the existing request,
    including its progress, not a new queued item. Conflicting reuse cannot succeed. -/
structure AdmissionSpec : Prop where
  usable : ∃ s a, Reach m s ∧ m.isCore s a ∧ m.env.storeOnline s ∧
    ∀ k, m.original s (.root a k) = none
  submit : ∀ s a k b, Reach m s → m.isCore s a → m.env.storeOnline s →
    (m.original s (.root a k) = none ∨ m.original s (.root a k) = some b) →
    Enabled m s (.accept a k b (.root a k))
  accepted : ∀ s a k b r t, Reach m s → m.step s (.accept a k b r) t →
    m.isCore s a ∧ r = .root a k ∧ m.original t r = some b ∧ m.assigned t r = some a ∧
    (m.original s r = none → m.phase t r = some .queued) ∧
    (∀ old, m.original s r = some old → old = b ∧ m.phase t r = m.phase s r)
  retained : ∀ s e t r b, Reach m s → m.step s e t → m.original s r = some b →
    m.original t r = some b ∧ m.assigned t r = m.assigned s r

structure CollaborationSpec : Prop where
  -- F02: a direct delivery need not issue a device operation.
  direct : ∀ s a k b src, Reach m s → m.env.storeOnline s → Live m s (.root a k) → OwnsTurn m s src (.root a k) →
    Enabled m s (.reply (.root a k) b src)
  replyRecord : ∀ s e t r b, Reach m s → m.step s e t →
    (m.answered t r b ↔ m.answered s r b ∨ ∃ src, e = .reply r b src)
  -- F03: fresh and existing workers, with a request-scoped handoff.
  createWorker : ∀ s a, Reach m s → m.env.storeOnline s → m.isCore s a →
    ∃ w, ¬ m.workerOf s w a ∧ Enabled m s (.spawn a w)
  spawned : ∀ s a w t, Reach m s → m.step s (.spawn a w) t → w ≠ a ∧ m.workerOf t w a
  delegate : ∀ s p k w b src, Reach m s → m.env.storeOnline s → Live m s p → OwnsTurn m s src p → m.workerOf s w p.core →
    m.original s (.child p k) = none → Enabled m s (.delegate p (.child p k) w b src)
  handoff : ∀ s p r w b src t, Reach m s → m.step s (.delegate p r w b src) t →
    (∃ k, r = .child p k) ∧ m.workerOf s w p.core ∧ m.assigned t r = some w ∧
    m.original t r = some b ∧ m.inbox t w r b ∧ m.phase t r = some .queued
  endTurn : ∀ s a t r, Reach m s → m.step s (.endTurn a) t →
    m.assigned s r ≠ some a.actor → m.phase t r = m.phase s r
  -- F04: follow-up delivery is addressed by request, not last active conversation.
  follow : ∀ s r w b, Reach m s → m.env.storeOnline s → Live m s r → m.assigned s r = some w →
    Enabled m s (.follow r w b)
  followRoute : ∀ s r w b t, Reach m s → m.step s (.follow r w b) t →
    m.assigned s r = some w ∧ m.inbox t w r b ∧
    ∀ w' r' b', m.inbox t w' r' b' → ¬ m.inbox s w' r' b' → w' = w ∧ r' = r ∧ b' = b
  -- F05: records are keyed by the originating request and its return address.
  publish : ∀ s r d n src, Reach m s → m.env.storeOnline s → Live m s r → OwnsTurn m s src r → r.destination (m.assigned s) = some d →
    Enabled m s (.publish r d n src)
  routed : ∀ s r d n src t, Reach m s → m.step s (.publish r d n src) t →
    r.destination (m.assigned s) = some d
  notices : ∀ s e t r d n, Reach m s → m.step s e t →
    (m.delivered t d r n ↔ m.delivered s d r n ∨ ∃ src, e = .publish r d n src)

structure ExecutionSpec : Prop where
  -- F06: dispatch is possible without waiting for other requests. Fairness is on
  -- Actors; eventual start is a separate obligation on each request.
  queuedReady : ∀ s r, Reach m s → m.phase s r = some .queued → m.ready s r
  runnable : ∀ s r, Reach m s → m.ready s r → ∃ w k, m.ticket s r = some (w,k) ∧
    m.assigned s r = some w ∧ m.served s w ≤ k
  dispatchable : ∀ s r w, Reach m s → m.env.storeOnline s → m.active s w = none → m.ready s r → m.assigned s r = some w → Enabled m s (.tick w)
  overlap : ∃ s a b wa wb why, Reach m s ∧ a ≠ b ∧ wa ≠ wb ∧
    m.assigned s a = some wa ∧ m.assigned s b = some wb ∧
    m.phase s a = some (.waiting why) ∧ m.ready s b ∧
    ∃ t, m.step s (.tick wb) t ∧ m.phase t b = some .running ∧ m.phase t a = some (.waiting why)
  starts : ∀ s r w t, Reach m s → m.ready s r → m.ticket s r = some (w,m.served s w) →
    m.step s (.tick w) t → m.phase t r = some .running
  -- A ticket cannot remain queued forever in an online, fair suffix. Cancellation
  -- and early completion are legitimate exits; a tick at the head really starts it.
  progress : ∀ (x : Run m) r n, Fair x → TurnsSettle x → (∀ k ≥ n, m.env.storeOnline (x.state k)) →
    ∃ k ≥ n, ¬ m.ready (x.state k) r
  -- F07: the Owner sees the authoritative per-request state.
  status : ∀ s r, Reach m s → m.visiblePhase s r = m.phase s r
  -- F08: cancellation is effective at one transition. Late receipts remain legal.
  intent : ∀ s r, Reach m s → Live m s r → Enabled m s (.cancelIntent r)
  intentOnly : ∀ s r t, Reach m s → m.step s (.cancelIntent r) t →
    m.cancelPending t r ∧ m.phase t r = m.phase s r
  cancel : ∀ s r, Reach m s → Live m s r → m.cancelPending s r → m.env.storeOnline s → Enabled m s (.cancel r)
  commitGate : ∀ s r t, Reach m s → m.step s (.cancel r) t → m.env.storeOnline s ∧ m.cancelPending s r
  ack : ∀ s r, Reach m s → m.phase s r = some .cancelled → Enabled m s (.cancelAck r)
  ackTruth : ∀ s r t, Reach m s → m.step s (.cancelAck r) t → m.phase s r = some .cancelled
  cancelled : ∀ s r t, Reach m s → m.step s (.cancel r) t →
    m.phase t r = some .cancelled ∧ ∀ q, q ≠ r → m.phase t q = m.phase s q
  staysCancelled : ∀ s e t r, Reach m s → m.step s e t → m.phase s r = some .cancelled →
    m.phase t r = some .cancelled
  -- F09/F10: execution-side checks, including proposed target and current authority.
  register : ∀ s c w, Reach m s → m.assigned s c.request = some w → m.workerOf s w c.request.core →
    Live m s c.request → m.proposed s c → ¬ m.registered s c → m.env.storeOnline s →
    m.env.authorized s c → Enabled m s (.registerCall c)
  registerOnce : ∀ s c t, Reach m s → m.step s (.registerCall c) t →
    ¬ m.registered s c ∧ m.registered t c ∧ m.sendPermit t c
  execute : ∀ s c w, Reach m s → m.assigned s c.request = some w → m.workerOf s w c.request.core →
    Live m s c.request → m.proposed s c → m.sendPermit s c → ¬ m.issued s c → m.env.available s c →
    m.env.authorized s c → Enabled m s (.issue c)
  permitted : ∀ s c t, Reach m s → m.step s (.issue c) t → Live m s c.request ∧
    m.proposed s c ∧ m.env.authorized s c ∧ ¬ m.issued s c ∧
    ∃ w, m.assigned s c.request = some w ∧ m.workerOf s w c.request.core
  noImplicitGrant : ∀ s e t c, Reach m s → m.step s e t → e ≠ .authorityUpdate →
    m.env.authorized t c → m.env.authorized s c
  proposal : ∀ s e t c, Reach m s → m.step s e t →
    (m.proposed t c ↔ m.proposed s c ∨ ∃ src, e = .propose c src)
  canPropose : ∀ s c src, Reach m s → m.env.storeOnline s → Live m s c.request → OwnsTurn m s src c.request → Enabled m s (.propose c src)
  -- F11: absence of a confirmed outcome after issue means unknown, not failure.
  canRecord : ∀ s c o, Reach m s → m.env.storeOnline s → m.issued s c → m.env.receipt s c o → ¬ m.confirmed s c o →
    Enabled m s (.receive c o)
  dedup : ∀ s c o, Reach m s → m.confirmed s c o → Enabled m s (.receiptAck c o) ∧ ¬ Enabled m s (.receive c o)
  evidence : ∀ s c o t, Reach m s → m.step s (.receive c o) t → m.issued s c ∧ m.env.receipt s c o
  issues : ∀ s e t c, Reach m s → m.step s e t → (m.issued t c ↔ m.issued s c ∨ e = .issue c)
  outcomes : ∀ s e t c o, Reach m s → m.step s e t →
    (m.confirmed t c o ↔ m.confirmed s c o ∨ e = .receive c o)
  cleanLedger : ∀ s, m.initial s → ∀ c, ¬ m.issued s c ∧ ∀ o, ¬ m.confirmed s c o
  -- F12: restart preserves pending work and the durable effects ledger. Replay
  -- protection also follows across arbitrary intervening transitions from `issues`.
  restart : ∀ s, Reach m s → Enabled m s .restart
  recover : ∀ s t, Reach m s → m.step s .restart t → ∀ r,
    m.original t r = m.original s r ∧ m.assigned t r = m.assigned s r ∧
    m.phase t r = m.phase s r ∧ ∀ w b, m.inbox t w r b ↔ m.inbox s w r b

/-- These events carry two independent facts: the runner's captured invocation and
    the request to be credited. Checking only the return address is insufficient. -/
def Event.callback : Event → Option (Turn × Request)
  | .reply r _ src | .publish r _ _ src | .delegate r _ _ _ src | .waitFor r _ src => some (src,r)
  | .propose c src => some (src,c.request)
  | _ => none

structure TurnSpec : Prop where
  busy : ∀ s w src, m.active s w = some src → ¬ Enabled m s (.tick w)
  exclusive : ∀ s src r q, OwnsTurn m s src r → OwnsTurn m s src q → r = q
  origin : ∀ s e t src r, m.step s e t → e.callback = some (src,r) → OwnsTurn m s src r
  release : ∀ s src, m.active s src.actor = some src → Enabled m s (.endTurn src)

/-- The target for a concrete runtime. These are obligations, not global axioms. -/
structure FeatureSpec : Prop extends AdmissionSpec m, CollaborationSpec m, ExecutionSpec m, TurnSpec m

/-- Cancelling before issue forbids the effect. If issue preceded cancellation,
    recording the device's late receipt is still possible. -/
theorem cancel_boundary (spec : ExecutionSpec m) {s t r} (rs : Reach m s)
    (cancel : m.step s (.cancel r) t) (c : Call) (belongs : c.request = r) :
    ¬ Enabled m t (.issue c) ∧
    (m.issued s c → m.env.storeOnline t → ∀ o, m.env.receipt t c o → ¬ m.confirmed t c o → Enabled m t (.receive c o)) := by
  have rt := Reach.next rs cancel
  constructor
  · rintro ⟨u, issue⟩
    obtain ⟨p, phase, live⟩ := (spec.permitted _ _ _ rt issue).1
    rw [belongs, (spec.cancelled _ _ _ rs cancel).1] at phase
    cases phase
    exact live
  · intro issued up o receipt fresh
    exact spec.canRecord _ _ _ rt up ((spec.issues _ _ _ _ rs cancel).2 (.inl issued)) receipt fresh

end DL
