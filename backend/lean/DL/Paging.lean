import DL.OwnerView
import DL.Schedule

namespace DL.Runtime.Feed

/-- Fixed-width, stream-scoped immutable fact references. The catalogue is the
    local durable fact store. The Owner surface reads the index in-process.
    Bulk bodies are resolved separately on expansion. Cursor = committed offset. -/
abbrev Ref := UInt64
abbrev Index := Array Ref
def Aligned (catalogue : Ref → Event) (ix : Index) (s : State) := ix.toList.map catalogue = stream s

def appendFact (ix : Index) (e : Event) (ref : Ref) := if publicFact e then ix.push ref else ix

theorem appendAligned {cat ix s e ref} (old : Aligned cat ix s) (stored : publicFact e → cat ref = e) :
    Aligned cat (appendFact ix e ref) (e::s) := by
  unfold Aligned at *; by_cases h : publicFact e = true <;> simp [appendFact,h,old,stream] at *
  exact stored

/-- One metadata size/seek per page, followed solely by these addressed reads.
    No history list or replayed `State` is an argument to the read algorithm. -/
def addresses (size cursor requested cap : Nat) := List.range' cursor (min (size-cursor) (min requested cap))
def page (ix : Index) (cursor requested cap : Nat) : List Ref :=
  (addresses ix.size cursor requested cap).map (fun i => ix[i]?.getD 0)

theorem exactSlice (ix : Index) (cursor requested cap : Nat) :
    page ix cursor requested cap = (ix.toList.drop cursor).take (min requested cap) := by
  apply List.ext_getElem
  · simp [page,addresses,Nat.min_comm]
  · intro i hi hj
    simp only [page,addresses,List.length_map,List.length_range'] at hi
    have valid : cursor+i < ix.size := by omega
    simp [page,addresses,List.getElem_range',List.getElem_drop,getElem?_pos,valid]

theorem boundedReads (ix : Index) (cursor requested cap : Nat) :
    let plan := addresses ix.size cursor requested cap
    plan.Nodup ∧ (∀ p ∈ plan, cursor ≤ p ∧ p < ix.size) ∧
    plan.length = min (ix.size-cursor) (min requested cap) ∧
    (page ix cursor requested cap).length = plan.length := by
  dsimp only; refine ⟨List.nodup_range' 1,?_,by simp [addresses],by simp [page]⟩
  intro p hp; simp [addresses,List.mem_range'] at hp; omega

theorem pageAdvances {ix : Index} {cursor req cap} (lag : cursor < ix.size) (pos : 0 < req) (limit : 0 < cap) :
    cursor < cursor + (page ix cursor req cap).length := by simp [page,addresses]; omega

/-- A local projection stages one page. Persist its references and new cursor
    together; older pages are not inputs to the next read. -/
structure Batch where
  start : Nat
  refs : List Ref

def stage (ix : Index) (cursor req cap : Nat) : Batch := ⟨cursor,page ix cursor req cap⟩
def Batch.next (b : Batch) := b.start + b.refs.length
def Batch.indexBytes (b : Batch) := 8*b.refs.length
def commit (replica : Index) (b : Batch) : Option Index :=
  if replica.size = b.start then some (replica ++ b.refs.toArray) else none

/-- Reapplying a nonempty page cannot advance the projection twice. Indexing
    and appending the projection are local store primitives. -/
theorem commitExact {ix replica : Index} {cursor req cap} (valid : cursor ≤ ix.size)
    (old : replica.toList = ix.toList.take cursor) :
    let b := stage ix cursor req cap
    ∃ next, commit replica b = some next ∧ next.size = b.next ∧ next.toList = ix.toList.take b.next ∧
      (b.refs ≠ [] → commit next b = none) := by
  dsimp only
  have size : replica.size = cursor := by simpa [Nat.min_eq_left valid] using congrArg List.length old
  refine ⟨replica ++ (stage ix cursor req cap).refs.toArray,by simp [commit,stage,size],?_,?_,?_⟩
  · simp [Batch.next,stage,size]
  · simp [stage,old,Batch.next,exactSlice,List.take_add]
  · intro nonempty; simp [commit,stage,size] at *; grind

theorem bytesBound (ix : Index) (cursor req cap : Nat) :
    (stage ix cursor req cap).indexBytes = 8 * min (ix.size-cursor) (min req cap) ∧
    (stage ix cursor req cap).refs.length ≤ cap := by
  simp [Batch.indexBytes,stage,page,addresses]; omega

/-- Refinement to the semantic stream at the projection's committed cursor. -/
theorem atCursor {cat ix s replica : _} {cursor req cap} (aligned : Aligned cat ix s)
    (valid : cursor ≤ ix.size) (old : replica.toList = ix.toList.take cursor) :
    ∃ next, commit replica (stage ix cursor req cap) = some next ∧
      next.toList.map cat = (stream s).take (stage ix cursor req cap).next := by
  obtain ⟨next,done_,_,rows,_⟩ := commitExact (req := req) (cap := cap) valid old
  exact ⟨next,done_,by rw [rows,←aligned,List.map_take]⟩

theorem ackCursor {d s c o} (recorded : Event.receive c o ∈ s) :
    Enabled (model d) s (.receiptAck c o) ∧ stream (.receiptAck c o :: s) = stream s ∧
    ¬ Enabled (model d) s (.receive c o) :=
  ⟨enabled recorded,by simp [stream,publicFact],fun ⟨_,g,_⟩ => g.2.2.2 recorded⟩

def receiptEvent (s : State) (c : Call) (o : Outcome) :=
  if Event.receive c o ∈ s then Event.receiptAck c o else .receive c o

theorem handleReceipt {d s c o} (onlineNow : online s) (sent : Event.issue c ∈ s) (response : arrived s c o) :
    Enabled (model d) s (receiptEvent s c o) ∧
    stream (receiptEvent s c o :: s) = if Event.receive c o ∈ s then stream s else stream s ++ [.receive c o] := by
  by_cases recorded : Event.receive c o ∈ s
  · simp [receiptEvent,recorded,(ackCursor (d := d) recorded).1,(ackCursor (d := d) recorded).2.1]
  · refine ⟨by simpa [receiptEvent,recorded] using (enabled (d := d) (s := s) (e := .receive c o) ⟨onlineNow,sent,response,recorded⟩),?_⟩
    simp [receiptEvent,recorded,stream,List.filter_cons,publicFact]

/-- Fixed snapshot, serial pulls (backpressure = one outstanding page). Each
    transition charges the actual addresses it reads; the next page starts at
    the committed cursor, with no old page retained as protocol working state. -/
inductive Pulls (ix : Index) (req cap : Nat) : Nat → Nat → Nat → Prop where
  | done : Pulls ix req cap ix.size 0 0
  | more {cursor reads pages} : cursor < ix.size →
      Pulls ix req cap (stage ix cursor req cap).next reads pages →
      Pulls ix req cap cursor ((addresses ix.size cursor req cap).length + reads) (1+pages)

theorem entireSuffix (ix : Index) (cursor req cap : Nat) (valid : cursor ≤ ix.size)
    (rp : 0 < req) (cp : 0 < cap) : ∃ pages, pages ≤ ix.size-cursor ∧ Pulls ix req cap cursor (ix.size-cursor) pages := by
  by_cases done_ : cursor = ix.size
  · subst cursor; exact ⟨0,by omega,by simpa using Pulls.done (ix := ix) (req := req) (cap := cap)⟩
  · have lag : cursor < ix.size := by omega
    let next := (stage ix cursor req cap).next
    have progress : cursor < next := pageAdvances lag rp cp
    have count := boundedReads ix cursor req cap
    have len : next = cursor + min (ix.size-cursor) (min req cap) := by simp [next,stage,Batch.next,page,addresses]
    have within : next ≤ ix.size := by omega
    obtain ⟨pages,hp,suffix⟩ := entireSuffix ix next req cap within rp cp
    refine ⟨1+pages,by omega,?_⟩
    have path := Pulls.more lag suffix
    have eq : (addresses ix.size cursor req cap).length + (ix.size-next) = ix.size-cursor := by rw [count.2.2.1]; omega
    exact eq ▸ path
termination_by ix.size-cursor

theorem indexedCaughtUp {cat ix s} (aligned : Aligned cat ix s) :
    view (ix.toList.map cat).reverse = view s := by rw [aligned]; exact presentCommitted s

end DL.Runtime.Feed

namespace DL.Runtime

structure PerfSpec (d : Device) : Prop extends SchedulingPerf d where
  incremental : ∀ (ix : Feed.Index) c req cap,
    let plan := Feed.addresses ix.size c req cap
    let b := Feed.stage ix c req cap
    plan.Nodup ∧ (∀ p ∈ plan, c ≤ p ∧ p < ix.size) ∧
      plan.length = min (ix.size-c) (min req cap) ∧ b.refs.length = plan.length ∧
      b.indexBytes = 8 * plan.length ∧ b.refs.length ≤ cap
  suffix : ∀ (ix : Feed.Index) c req cap, c ≤ ix.size → 0 < req → 0 < cap →
    ∃ pages ≤ ix.size-c, Feed.Pulls ix req cap c (ix.size-c) pages

theorem perf (d : Device) : PerfSpec d := by
  refine ⟨schedulingPerf d,?_,Feed.entireSuffix⟩; intro ix c req cap
  obtain ⟨nd,range,len,used⟩ := Feed.boundedReads ix c req cap
  obtain ⟨bytes,buffer⟩ := Feed.bytesBound ix c req cap
  exact ⟨nd,range,len,used,len ▸ bytes,buffer⟩

end DL.Runtime
