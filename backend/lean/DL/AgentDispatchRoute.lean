import DL.AgentRouterNative
import DL.AgentTeam

namespace DL.AgentDispatchRoute

open AgentMcp.WorkerNative (ProviderBinding nativeHistory bindEndpoint EndpointAssumptions)
open AgentNativeNote (Correlation)

inductive Target where
  | task (request : Request)
  | member (scope : AgentTeam.Scope) (ordinal : Nat)
  deriving DecidableEq

structure Link where
  target : Target
  goal : String
  correlation : Correlation

/-- Project each exact child (or member) in the committed order, not a task
    matched by goal text. The other dispatch contracts govern the commit. -/
def worker (row : AgentNativeDelegate.Row) : Link :=
  ⟨.task row.child, row.goal, row.correlation⟩

def tasks (children : List Request) (goals : List String) (c : Correlation) : List Link :=
  (children.zip goals).map fun (child,goal) => ⟨.task child,goal,c⟩

def team (batch : AgentTeam.Batch) (c : Correlation) : List Link :=
  batch.entries.map fun entry => ⟨.member batch.scope entry.id,entry.goal,c⟩

inductive Origin where
  /-- Root, background task, or an exact settled non-native dispatch.
      Absence of a native link alone is not evidence of ordinary provenance. -/
  | ordinary
  | unknown
  | native (link : Link)

/-- A positive ordinary provenance is considered only when no native link
    matches. Ambiguous or unreadable evidence fails closed. -/
def classify (readable ordinary : Bool) (links : List Link) : Origin :=
  if !readable then .unknown else
    match links with
    | [] => if ordinary then .ordinary else .unknown
    | [link] => if ordinary then .unknown else .native link
    | _ => .unknown

/-- `original` is the stable task body or Team goal, not an editable view.
    Reuse the same prepared route for the guard and the HTTP POST. There is
    no first-send or restart exception; denial withholds the whole payload. -/
def permits (origin : Origin) (target : Target) (original : String) (now : ProviderBinding) : Bool :=
  match origin with
  | .ordinary => true
  | .unknown => false
  | .native link => link.target == target && link.goal == original && nativeHistory link.correlation.binding now

def payload (origin : Origin) (target : Target) (original : String) (now : ProviderBinding)
    (body : AgentTool.Value) : Option AgentTool.Value :=
  if permits origin target original now then some body else none

/-- Only the owner-selected Worker route can receive a verified task goal on
    a different model. Provider tool receipts still use `nativeHistory` and
    never cross this boundary. An unknown or ambiguous goal is never sent. -/
def workerPermits (explicitWorker : Bool) (origin : Origin) (target : Target)
    (original : String) (now : ProviderBinding) : Bool :=
  permits origin target original now || (explicitWorker && match origin, target with
    | .native link, .task _ => link.target == target && link.goal == original
    | _, _ => false)

theorem workerPermitsUnknown (enabled : Bool) target goal now :
    workerPermits enabled .unknown target goal now = false := by
  cases target <;> simp [workerPermits, permits]

theorem workerPermitsUnselected (origin : Origin) target goal now :
    workerPermits false origin target goal now = permits origin target goal now := by
  simp [workerPermits]

namespace LegacyFanOut

open AgentPump (Pending Plan Effects Goals ownsCore)

structure Assignment where
  child : Request
  worker : Actor
  goal : String
  deriving DecidableEq

def assignment (parent : Request) : DL.Event → Option Assignment
  | .delegate source child w body _ =>
    if source == parent then some ⟨child,w,body.text⟩ else none
  | _ => none

/-- Runtime histories are newest-first. Project only the facts added by the
    successful application, in dispatch order; never search old task text. -/
def assignments (parent : Request) (before after : Runtime.State) : List Assignment :=
  (after.take (after.length - before.length)).reverse.filterMap (assignment parent)

structure Link where
  parent : Request
  batch : Nat
  child : Request
  worker : Actor
  ordinal : Nat
  deriving DecidableEq

def links (p : Pending) (rows : List Assignment) : List Link :=
  rows.zipIdx |>.map fun (a,i) => ⟨p.request,p.batch,a.child,a.worker,i⟩

def invalid : Outcome := .failure "The stored legacy Router fan-out has invalid goals. No Workers were dispatched."

/-- A legacy row is precisely a non-native `FanOut`, not a native call whose
    correlation is unreadable. The pending plan, guarded facts, and links share
    a commit; a readable but invalid legacy plan settles with a local failure. -/
inductive Apply (dev : Runtime.Device) (dir : Thread.Directory) (before : Runtime.State)
    (p : Pending) (generation controller : Nat) : Bool → Runtime.State → Bool → List Link → Prop where
  | aborted : Apply dev dir before p generation controller false before false []
  | dispatched : controller = generation → ownsCore dir before p.request src →
    p.plan = .fanOut goals → (Plan.fanOut goals).valid = true →
    Effects dev before p.request src (.fanOut goals) after →
    Apply dev dir before p generation controller true after true (links p (assignments p.request before after))
  | rejected : controller = generation → ownsCore dir before p.request src →
    p.plan = .fanOut goals → (Plan.fanOut goals).valid = false →
    Effects dev before p.request src (.finish invalid) after →
    Apply dev dir before p generation controller true after true []

def direct (parent child : Request) : Bool :=
  match parent, child with
  | .root _ _, .child p _ => p == parent
  | _, _ => false

/-- Called only for a typed legacy plan at the persisted link's `(parent,batch)`.
    The ordinal reads the original plan, not an editable body or another batch. -/
def opens (p : Pending) (settled : Bool) (row : Link) (child : Request) (w : Actor) (goal : String) : Bool :=
  match p.plan with
  | .finish _ => false
  | .fanOut goals =>
    settled && row.parent == p.request && row.batch == p.batch && row.child == child &&
      row.worker == w && direct p.request child && p.plan.valid && goals[row.ordinal]? == some goal

/-- Images made before this ledger was introduced cannot supply any links. -/
def restore (rows : Option (List Link)) : List Link := rows.getD []

private theorem goalsPrefix {dev r src body before goals after}
    (h : Goals dev r src body before goals after) :
    ∃ pre, after = pre ++ before ∧ (pre.reverse.filterMap (assignment r)).map Assignment.goal = goals := by
  induction h with
  | done => exact ⟨[],rfl,rfl⟩
  | spawn _ _ ih =>
    obtain ⟨pre,eq,same⟩ := ih
    refine ⟨pre ++ [_],by simpa [List.append_assoc] using eq,?_⟩
    simpa only [List.reverse_append, List.reverse_singleton, List.singleton_append,
      List.filterMap_cons, assignment] using same
  | @delegate _ _ goal _ _ _ _ _ ih =>
    obtain ⟨pre,eq,same⟩ := ih
    refine ⟨pre ++ [_],by simpa [List.append_assoc] using eq,?_⟩
    simpa only [List.reverse_append, List.reverse_singleton, List.singleton_append,
       List.filterMap_cons, assignment, beq_self_eq_true, ite_true, List.map_cons, Body.childText] using
      congrArg (List.cons goal) same

private theorem projectedGoals {dev before r src goals after}
    (h : Effects dev before r src (.fanOut goals) after) :
    (assignments r before after).map Assignment.goal = goals := by
  cases h with
  | fanOut _ step _ _ =>
    obtain ⟨pre,eq,same⟩ := goalsPrefix step
    rw [eq]
    change (assignments r before ((.endTurn src :: .waitFor r "child" src :: pre) ++ before)).map Assignment.goal = goals
    rw [assignments,List.length_append,Nat.add_sub_cancel,List.take_left]
    simp only [List.reverse_cons,List.filterMap_append,List.filterMap_cons,assignment,
      List.filterMap_nil,List.append_nil]
    exact same

structure Contract : Prop where
  applied : ∀ dev dir before p g c after settled rows, Apply dev dir before p g c true after settled rows →
    c = g ∧ settled = true ∧ ∃ goals src, p.plan = .fanOut goals ∧ ownsCore dir before p.request src ∧
      (if (Plan.fanOut goals).valid then
        Effects dev before p.request src (.fanOut goals) after ∧
        rows = links p (assignments p.request before after) ∧
        (assignments p.request before after).map Assignment.goal = goals
      else Effects dev before p.request src (.finish invalid) after ∧ rows = [])
  rollback : ∀ dev dir before p g c after settled rows, Apply dev dir before p g c false after settled rows →
    after = before ∧ settled = false ∧ rows = []
  exact : ∀ p settled row child w goal, opens p settled row child w goal = true →
    settled = true ∧ row.parent = p.request ∧ row.batch = p.batch ∧ row.child = child ∧ row.worker = w ∧
    direct p.request child = true ∧ ∃ goals, p.plan = .fanOut goals ∧ goals[row.ordinal]? = some goal
  preLedgerEmpty : restore none = []
  restoredExact : ∀ rows, restore (some rows) = rows

theorem verified : Contract := by
  constructor
  · intro dev dir before p g c after settled rows h
    cases h with
    | dispatched same owned eq valid effects =>
      exact ⟨same,rfl,_,_,eq,owned,by simp [valid,effects,projectedGoals effects]⟩
    | rejected same owned eq bad effects => exact ⟨same,rfl,_,_,eq,owned,by simp [bad,effects]⟩
  · intro dev dir before p g c after settled rows h; cases h; exact ⟨rfl,rfl,rfl⟩
  · intro p settled row child w goal h
    cases eq : p.plan with
    | finish o => simp [opens,eq] at h
    | fanOut goals =>
      simp [opens,eq,Bool.and_eq_true,beq_iff_eq,and_assoc] at h
      exact ⟨h.1,h.2.1,h.2.2.1,h.2.2.2.1,h.2.2.2.2.1,h.2.2.2.2.2.1,goals,rfl,h.2.2.2.2.2.2.2⟩
  · rfl
  · intros; rfl

end LegacyFanOut

structure Contract : Prop where
  legacyFanOut : LegacyFanOut.Contract
  workerExact : ∀ row, worker row = ⟨.task row.child,row.goal,row.correlation⟩
  batchExact : ∀ children goals c child goal,
    (child,goal) ∈ children.zip goals → ⟨.task child,goal,c⟩ ∈ tasks children goals c
  memberExact : ∀ batch c entry, entry ∈ batch.entries →
    ⟨.member batch.scope entry.id,entry.goal,c⟩ ∈ team batch c
  unknownWithheld : ∀ target original now body,
    payload .unknown target original now body = none
  noOrdinaryFallback : ∀ ordinary links link, link ∈ links →
    (match classify true ordinary links with | .ordinary => false | _ => true) = true
  ordinaryAllowed : ∀ target original now body,
    payload (classify true true []) target original now body = some body
  nativeExact : ∀ link target original now body,
    payload (.native link) target original now body = some body →
    link.target = target ∧ link.goal = original ∧ link.correlation.binding.endpoint.isSome = true ∧
    link.correlation.binding = now
  legacyWithheld : ∀ link target original now body, link.correlation.binding.endpoint = none →
    payload (.native link) target original now body = none
  changedWithheld : ∀ port a b, EndpointAssumptions port a b → a ≠ b →
    ∀ (c : Correlation) target goal now body,
    payload (.native ⟨target,goal,{ c with binding := bindEndpoint port c.binding a }⟩)
      target goal (bindEndpoint port now b) body = none

theorem verified : Contract := by
  constructor
  · exact LegacyFanOut.verified
  · intros; rfl
  · intro children goals c child goal present
    exact List.mem_map.mpr ⟨(child,goal),present,rfl⟩
  · intro batch c entry present
    exact List.mem_map.mpr ⟨entry,present,rfl⟩
  · intros; rfl
  · intro ordinary links link present
    cases links with
    | nil => simp at present
    | cons head tail => cases tail <;> cases ordinary <;> rfl
  · intros; rfl
  · intro link target original now body sent
    simpa [payload, permits, nativeHistory, Bool.and_eq_true, beq_iff_eq, and_assoc] using sent
  · intro link target original now body missing
    simp [payload, permits, nativeHistory, missing]
  · intro p a b laws changed c target goal now body
    have different : bindEndpoint p c.binding a ≠ bindEndpoint p now b := by
      intro same
      apply changed
      apply laws.noCollision
      simpa [bindEndpoint] using congrArg ProviderBinding.endpoint same
    simp [payload, permits, nativeHistory, different]

end DL.AgentDispatchRoute
