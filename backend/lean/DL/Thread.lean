import DL.Model

namespace DL.Thread

abbrev Id := Nat
abbrev MessageId := Nat
abbrev Scope := Actor × Id
abbrev Subscription := Scope × Actor

inductive Principal where
  | router
  | worker (actor : Actor)
  deriving DecidableEq

structure Topic where
  domain : String
  key : String
  deriving DecidableEq

inductive Link where
  | thread (id : Id)
  | message (id : MessageId)
  | worker (actor : Actor)
  | task (request : Request)
  deriving DecidableEq

structure Message where
  author : Principal
  sourceKey : String
  text : String
  links : List Link
  deriving DecidableEq

structure Row where
  thread : Id
  body : Message
  deriving DecidableEq

/-- Supplied by the local single writer, not reconstructed from event text.
    `assigned` includes the actor of each retained task. -/
structure Directory where
  foreground : Bool
  session : Actor → Bool
  active : Actor → Bool
  workerCore : Actor → Option Actor
  assigned : Request → Option Actor

structure State where
  nextThread : Id := 1
  nextMessage : MessageId := 1
  topics : Actor × Topic → Option Id := fun _ => none
  threads : Scope → Option Topic := fun _ => none
  messages : Actor × MessageId → Option Row := fun _ => none
  source : Scope × Principal × String → Option MessageId := fun _ => none
  subscriptions : Subscription → Bool := fun _ => false
  pending : Subscription × MessageId → Bool := fun _ => false

def put [DecidableEq α] (f : α → β) (key : α) (value : β) : α → β :=
  fun k => if k = key then value else f k

def belongs (d : Directory) (core worker : Actor) : Bool := d.workerCore worker == some core

def hasThread (s : State) (scope : Scope) : Bool := (s.threads scope).isSome

def mayRead (d : Directory) (s : State) (scope : Scope) (who : Principal) : Bool :=
  d.session scope.1 && hasThread s scope &&
    match who with
    | .router => true
    | .worker w => belongs d scope.1 w && s.subscriptions (scope, w)

def mayWrite (d : Directory) (core : Actor) : Bool :=
  d.foreground && d.session core && d.active core

def fits (bound : Nat) (text : String) : Bool :=
  text.utf8ByteSize > 0 && text.utf8ByteSize ≤ bound

def validTopic (topic : Topic) : Bool := fits 128 topic.domain && fits 1024 topic.key

/-- Resolve a single edge. No recursive traversal and no history search.
    Worker reads of actor/task records are limited to that Worker's own records.
    Historical messages can retain a link which no longer resolves. -/
def resolves (d : Directory) (s : State) (core : Actor) (who : Principal) : Link → Bool
  | .thread id => mayRead d s (core, id) who
  | .message id =>
    match s.messages (core, id) with
    | none => false
    | some row => mayRead d s (core, row.thread) who
  | .worker w => d.session core && belongs d core w && (who == .router || who == .worker w)
  | .task r => d.session core && r.core == core &&
    match d.assigned r with
    | none => false
    | some w => who == .router || (who == .worker w && belongs d core w)

def maxId : Nat := 9223372036854775807

inductive Refusal where
  | unavailable | invalid | exhausted | conflictingSource | wrongHead
  deriving DecidableEq

def openThread (d : Directory) (s : State) (core : Actor) (topic : Topic) :
    Except Refusal (Id × State) :=
  if !mayWrite d core then .error .unavailable
  else if !validTopic topic then .error .invalid
  else match s.topics (core, topic) with
    | some id => .ok (id, s)
    | none =>
      let id := s.nextThread
      if id > maxId then .error .exhausted
      else .ok (id, { s with
        nextThread := id + 1
        topics := put s.topics (core, topic) (some id)
        threads := put s.threads (core, id) (some topic) })

/-- Subscribing starts live delivery, not history replay. Unsubscribing removes
    pending entries, not the immutable thread history. Only the trusted
    coordinator changes subscriptions. -/
def changeSubscription (d : Directory) (s : State) (sub : Subscription) (on : Bool) :
    Except Refusal State :=
  if !(mayWrite d sub.1.1 && hasThread s sub.1 && belongs d sub.1.1 sub.2) then
    .error .unavailable
  else .ok { s with
    subscriptions := put s.subscriptions sub on
    pending := fun (k, m) => if k = sub && !on then false else s.pending (k, m) }

def accepted (d : Directory) (s : State) (scope : Scope) (m : Message) : Bool :=
  mayWrite d scope.1 && mayRead d s scope m.author

def validMessage (m : Message) : Bool :=
  fits 256 m.sourceKey && fits 65536 m.text && m.links.length ≤ 32

def fanout (d : Directory) (s : State) (scope : Scope) (id : MessageId)
    (key : Subscription × MessageId) : Bool :=
  if key.1.1 = scope && key.2 = id &&
    mayRead d s scope (.worker key.1.2) then true else s.pending key

/-- A source key is immutable within (session, thread, author). Identical
    retries return only an ID; conflicts do not replace history. Existing
    references are not revalidated on an identical retry. -/
def append (d : Directory) (s : State) (scope : Scope) (m : Message) :
    Except Refusal (MessageId × State) :=
  if !accepted d s scope m then .error .unavailable
  else if !validMessage m then .error .invalid
  else match s.source (scope, m.author, m.sourceKey) with
    | some id =>
      if s.messages (scope.1, id) = some ⟨scope.2, m⟩ then .ok (id, s)
      else .error .conflictingSource
    | none =>
      if !m.links.all (resolves d s scope.1 m.author) then .error .invalid
      else
        let id := s.nextMessage
        if id > maxId then .error .exhausted
        else .ok (id, { s with
          nextMessage := id + 1
          messages := put s.messages (scope.1, id) (some ⟨scope.2, m⟩)
          source := put s.source (scope, m.author, m.sourceKey) (some id)
          pending := fanout d s scope id })

def nextPending (s : State) (sub : Subscription) (id : MessageId) : Prop :=
  s.pending (sub, id) = true ∧ ∀ earlier, earlier < id → s.pending (sub, earlier) = false

structure HeadRead (s : State) (sub : Subscription) (id : MessageId) where
  atHead : Bool
  exactMatch : atHead = true ↔ nextPending s sub id

/-- Acknowledge only the earliest pending message. A read does not consume.
    Unacknowledged items survive restart. `HeadRead` observes the first row
    of the indexed inbox in the same transaction. -/
def acknowledge (d : Directory) (s : State) (sub : Subscription) (id : MessageId)
    (head : HeadRead s sub id) : Except Refusal State :=
  if !(mayWrite d sub.1.1 && mayRead d s sub.1 (.worker sub.2)) then .error .unavailable
  else if !head.atHead then .error .wrongHead
  else .ok { s with pending := put s.pending (sub, id) false }

def pageLimit (requested : Nat) : Nat := min requested 128

/-- Storage operations refine these indexes. A point lookup addresses a full
    key. History seeks the (session, thread, id) range after the cursor;
    mailbox seeks (session, thread, worker, id), without a filter over other
    threads or acknowledged messages. Each returns at most `pageLimit` rows.
    Work is counted in index seeks and materialized matching rows, not disk
    latency. Append commits its row, source identity and all matching inbox
    entries in one transaction. Subscribe/clear and acknowledgements are atomic.
    The implementation has one active SQLite writer; a restart preserves the
    tables and changes only the trusted foreground/generation context. -/
inductive IndexRead where
  | topic (core : Actor) (topic : Topic)
  | thread (scope : Scope)
  | message (core : Actor) (id : MessageId)
  | subscription (sub : Subscription)
  | history (scope : Scope) (after limit : Nat)
  | inbox (sub : Subscription) (limit : Nat)

def linkRead : Link → Actor → Option IndexRead
  | .thread id, core => some (.thread (core, id))
  | .message id, core => some (.message core id)
  | _, _ => none -- Workers and tasks have their own keyed kernel directories.

def historyRead (scope : Scope) (after requested : Nat) :=
  IndexRead.history scope after (pageLimit requested)

def inboxRead (sub : Subscription) (requested : Nat) :=
  IndexRead.inbox sub (pageLimit requested)

def topicLookup (d : Directory) (s : State) (core : Actor) (topic : Topic) : Option Id :=
  if d.session core then s.topics (core, topic) else none

def appendFacts (d : Directory) (s out : State) (scope : Scope) (m : Message) (id : MessageId) : Prop :=
  id = s.nextMessage ∧ out.nextMessage = s.nextMessage + 1 ∧
  out.source (scope, m.author, m.sourceKey) = some id ∧
  out.messages (scope.1, id) = some ⟨scope.2, m⟩ ∧
  out.pending = fanout d s scope id

inductive Step (d : Directory) : State → State → Prop where
  | openThread {id : Id} : openThread d s core topic = .ok (id, out) → Step d s out
  | subscribe : changeSubscription d s sub on = .ok out → Step d s out
  | append {id : MessageId} : append d s scope m = .ok (id, out) → Step d s out
  | ack {id : MessageId} {head : HeadRead s sub id} : acknowledge d s sub id head = .ok out → Step d s out
  | reopen : Step d s s

/-- Directory membership can change between transitions. The persisted state
    never reconstructs the source-key index from the current subscriptions. -/
inductive Reach : State → Prop where
  | empty : Reach {}
  | next : Reach s → Step d s out → Reach out

def Frontier (s : State) : Prop :=
  (∀ core id, s.nextMessage ≤ id → s.messages (core, id) = none) ∧
  (∀ key, s.nextMessage ≤ key.2 → s.pending key = false) ∧
  (∀ key id, s.source key = some id → id < s.nextMessage)

/- Normalize the successful transitions once, so the invariants below use
   the same concrete state updates as the executable definitions. -/
private theorem appendShape {d s scope m id out}
    (h : append d s scope m = .ok (id, out)) :
    (s.source (scope, m.author, m.sourceKey) = some id ∧ out = s) ∨
    (s.source (scope, m.author, m.sourceKey) = none ∧ id = s.nextMessage ∧
      out = { s with
        nextMessage := s.nextMessage + 1
        messages := put s.messages (scope.1, id) (some ⟨scope.2, m⟩)
        source := put s.source (scope, m.author, m.sourceKey) (some id)
        pending := fanout d s scope id }) := by
  unfold append at h
  split at h <;> try contradiction
  split at h <;> try contradiction
  split at h
  · rename_i sId eq
    split at h <;> try contradiction
    injection h with same
    cases same
    exact .inl ⟨eq, rfl⟩
  · rename_i eq
    split at h <;> try contradiction
    dsimp only at h
    split at h <;> try contradiction
    injection h with same
    cases same
    exact .inr ⟨eq, rfl, rfl⟩

private theorem stepFrontier {d s out} (step : Step d s out) (old : Frontier s) : Frontier out := by
  cases step with
  | reopen => exact old
  | openThread h =>
    unfold openThread at h
    split at h <;> try contradiction
    split at h <;> try contradiction
    split at h
    · injection h with eq; cases eq; exact old
    · dsimp only at h
      split at h <;> try contradiction
      injection h with eq; cases eq; exact old
  | subscribe h =>
    unfold changeSubscription at h
    split at h <;> try contradiction
    cases h
    refine ⟨old.1, ?_, old.2.2⟩
    rintro ⟨key, id⟩ hi
    simp [old.2.1 (key, id) hi]
  | ack h =>
    unfold acknowledge at h
    split at h <;> try contradiction
    split at h <;> try contradiction
    cases h
    refine ⟨old.1, ?_, old.2.2⟩
    intro key hi
    simp [put, old.2.1 key hi]
  | append h =>
    rcases appendShape h with ⟨_, rfl⟩ | ⟨_, rfl, rfl⟩
    · exact old
    · refine ⟨?_, ?_, ?_⟩
      · intro core id hi
        change s.nextMessage + 1 ≤ id at hi
        have ne : id ≠ s.nextMessage := (Nat.ne_of_lt hi).symm
        simp [put, Prod.mk.injEq, ne, old.1 core id (Nat.le_of_lt hi)]
      · intro key hi
        change s.nextMessage + 1 ≤ key.2 at hi
        have ne : key.2 ≠ s.nextMessage := (Nat.ne_of_lt hi).symm
        simp [fanout, ne, old.2.1 key (Nat.le_of_lt hi)]
      · intro key id found
        dsimp [put] at found
        split at found
        · cases found; exact Nat.lt_succ_self _
        · exact Nat.lt_succ_of_lt (old.2.2 key id found)

theorem frontier {s} (reach : Reach s) : Frontier s := by
  induction reach with
  | empty => simp [Frontier]
  | next _ step ih => exact stepFrontier step ih

theorem noOldDelivery {d s out} (step : Step d s out) (key : Subscription × MessageId)
    (old : key.2 < s.nextMessage) (absent : s.pending key = false) : out.pending key = false := by
  cases step with
  | reopen => exact absent
  | openThread h =>
    unfold openThread at h
    split at h <;> try contradiction
    split at h <;> try contradiction
    split at h
    · injection h with eq; cases eq; exact absent
    · dsimp only at h
      split at h <;> try contradiction
      injection h with eq; cases eq; exact absent
  | subscribe h =>
    unfold changeSubscription at h
    split at h <;> try contradiction
    cases h
    rcases key with ⟨sub, id⟩
    simp [absent]
  | append h =>
    rcases appendShape h with ⟨_, rfl⟩ | ⟨_, rfl, rfl⟩
    · exact absent
    · have ne : key.2 ≠ s.nextMessage := Nat.ne_of_lt old
      simp [fanout, ne, absent]
  | ack h =>
    unfold acknowledge at h
    split at h <;> try contradiction
    split at h <;> try contradiction
    cases h
    simp [put, absent]

private theorem nextMessageMonotone {d s out} (step : Step d s out) :
    s.nextMessage ≤ out.nextMessage := by
  cases step with
  | reopen => exact Nat.le_refl _
  | openThread h =>
    unfold openThread at h
    split at h <;> try contradiction
    split at h <;> try contradiction
    split at h
    · injection h with eq; cases eq; exact Nat.le_refl _
    · dsimp only at h
      split at h <;> try contradiction
      injection h with eq; cases eq; exact Nat.le_refl _
  | subscribe h =>
    unfold changeSubscription at h
    split at h <;> try contradiction
    cases h
    exact Nat.le_refl _
  | ack h =>
    unfold acknowledge at h
    split at h <;> try contradiction
    split at h <;> try contradiction
    cases h
    exact Nat.le_refl _
  | append h =>
    rcases appendShape h with ⟨_, rfl⟩ | ⟨_, rfl, rfl⟩
    · exact Nat.le_refl _
    · exact Nat.le_succ _

inductive Later (s : State) : State → Prop where
  | here : Later s s
  | next : Later s t → Step d t u → Later s u

theorem neverRedelivers {s out} (later : Later s out) (key : Subscription × MessageId)
    (old : key.2 < s.nextMessage) (absent : s.pending key = false) : out.pending key = false := by
  suffices ∀ t, Later s t → key.2 < t.nextMessage ∧ t.pending key = false by
    exact (this out later).2
  intro t path
  induction path with
  | here => exact ⟨old, absent⟩
  | next _ step ih =>
    exact ⟨Nat.lt_of_lt_of_le ih.1 (nextMessageMonotone step), noOldDelivery step key ih.1 ih.2⟩

structure Contract : Prop where
  workerReadScoped : ∀ d s scope w, mayRead d s scope (.worker w) = true →
    d.workerCore w = some scope.1 ∧ s.subscriptions (scope, w) = true
  taskLinkScoped : ∀ d s core who r, resolves d s core who (.task r) = true → r.core = core
  messageLinkScoped : ∀ d s core who id, resolves d s core who (.message id) = true →
    ∃ row, s.messages (core, id) = some row ∧ mayRead d s (core, row.thread) who = true
  replayStable : ∀ d s scope m id result,
    s.source (scope, m.author, m.sourceKey) = some id →
    append d s scope m = .ok result → result = (id, s)
  freshAppendAtomic : ∀ d s scope m id out,
    s.source (scope, m.author, m.sourceKey) = none →
    append d s scope m = .ok (id, out) → appendFacts d s out scope m id
  conflictRefused : ∀ d s scope m id,
    accepted d s scope m = true → validMessage m = true →
    s.source (scope, m.author, m.sourceKey) = some id →
    s.messages (scope.1, id) ≠ some ⟨scope.2, m⟩ →
    append d s scope m = .error .conflictingSource
  fanoutAuthorized : ∀ d s scope id key, s.pending key = false →
    fanout d s scope id key = true →
    key.1.1 = scope ∧ key.2 = id ∧ mayRead d s scope (.worker key.1.2) = true
  fanoutComplete : ∀ d s scope id w, mayRead d s scope (.worker w) = true →
    fanout d s scope id ((scope, w), id) = true
  unsubscribeClears : ∀ d s sub out, changeSubscription d s sub false = .ok out →
    out.subscriptions sub = false ∧ ∀ id, out.pending (sub, id) = false
  mailboxHeadUnique : ∀ s sub a b, nextPending s sub a → nextPending s sub b → a = b
  ackRemoves : ∀ d s sub id head out, acknowledge d s sub id head = .ok out →
    nextPending s sub id ∧ out.pending (sub, id) = false ∧
      ∀ key, key ≠ (sub, id) → out.pending key = s.pending key
  pageBounded : ∀ n, pageLimit n ≤ 128
  freshIds : ∀ s, Reach s → Frontier s
  noRedelivery : ∀ s out key, Later s out → key.2 < s.nextMessage →
    s.pending key = false → out.pending key = false

theorem verified : Contract := by
  constructor
  · intro d s scope w h
    simp [mayRead, belongs, Bool.and_eq_true] at h
    exact h.2
  · intro d s core who r h
    simp only [resolves, Bool.and_eq_true, beq_iff_eq] at h
    exact h.1.2
  · intro d s core who id h
    cases found : s.messages (core, id) with
    | none => simp [resolves, found] at h
    | some row => exact ⟨row, rfl, by simpa [resolves, found] using h⟩
  · intro d s scope m id result seen h
    simp [append, seen] at h
    split at h <;> try contradiction
    split at h <;> try contradiction
    split at h <;> simp_all
  · intro d s scope m id out unseen h
    simp [append, unseen] at h
    split at h <;> try contradiction
    split at h <;> try contradiction
    split at h <;> try contradiction
    split at h <;> try contradiction
    obtain ⟨rfl, rfl⟩ := h
    simp [appendFacts, put]
  · intro d s scope m id allow valid seen conflict
    simp [append, allow, valid, seen, conflict]
  · intro d s scope id key old h
    unfold fanout at h
    split at h
    · rename_i ok
      simp only [Bool.and_eq_true, decide_eq_true_eq] at ok
      exact ⟨ok.1.1, ok.1.2, ok.2⟩
    · simp_all
  · intro d s scope id w h
    simp [fanout, h]
  · intro d s sub out h
    unfold changeSubscription at h
    split at h <;> try contradiction
    cases h
    simp [put]
  · intro s sub a b first second
    rcases Nat.lt_trichotomy a b with h | h | h
    · exact False.elim (Bool.noConfusion (first.1.symm.trans (second.2 a h)))
    · exact h
    · exact False.elim (Bool.noConfusion (second.1.symm.trans (first.2 b h)))
  · intro d s sub id head out h
    by_cases ok : head.atHead = true
    · simp [acknowledge, ok] at h
      split at h <;> try contradiction
      cases h
      exact ⟨head.exactMatch.mp ok, by simp [put], fun key ne => by simp [put, ne]⟩
    · simp [acknowledge, Bool.eq_false_iff.mpr ok] at h
      split at h <;> contradiction
  · intro n
    exact Nat.min_le_right ..
  · exact fun _ => frontier
  · exact fun _ _ key later => neverRedelivers later key

end DL.Thread
