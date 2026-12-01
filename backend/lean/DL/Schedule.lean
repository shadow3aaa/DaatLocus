import DL.Routing

namespace DL.Runtime

theorem ticketBelowTail {s r j} (found : job s r = some j) : j.slot < (directory s).tail j.actor := by
  induction s with
  | nil => contradiction
  | cons e s ih =>
    cases old : job s r with
    | some x =>
      cases Option.some.inj ((preserved old).symm.trans found)
      exact Nat.lt_of_lt_of_le (ih old) (priorTail ..)
    | none =>
      change (directory (e::s)).job r = some j at found
      simp only [directory] at found ⊢
      split at found <;> rename_i hb
      · unfold insert at found ⊢; split at found <;> rename_i h
        · simp [h] at *; exact absurd (old.symm.trans found) (by simp)
        · simp [h] at *; split at found <;> simp_all [job]; subst j; simp
      · exact absurd (old.symm.trans found) (by simp)

theorem queued {s r} (ready : phase s r = some .queued) : ∃ j, job s r = some j ∧
    s.findSome? (fun e => phaseChange e r) = none ∧ served s j.actor ≤ j.slot := by
  obtain ⟨j, hj⟩ := phase_has_job ready
  refine ⟨j,hj,?_⟩
  have notQ : ∀ e, phaseChange e r ≠ some .queued := by
    intro e; cases e <;> simp [phaseChange] <;> split <;> simp
  have hist : s.findSome? (fun e => phaseChange e r) ≠ some .queued := by
    clear ready hj
    induction s with
    | nil => simp
    | cons e s ih => cases h : phaseChange e r <;> simp_all <;> grind
  cases hm : s.findSome? (fun e => phaseChange e r) with
  | none => simpa [phase,hj,hm] using ready
  | some p => simp [phase,hj,hm] at ready; subst p; contradiction

theorem runnable {d s r} (h : (model d).ready s r) : ∃ w k,
    (model d).ticket s r = some (w,k) ∧ assigned s r = some w ∧ served s w ≤ k := by
  obtain ⟨j,hj,_,le⟩ := queued h
  exact ⟨_,_,by simp [model,hj],by simp [assigned,hj],le⟩

theorem canTick {d s r w} (up : online s) (idle : active s w = none) (h : phase s r = some .queued) (hw : assigned s r = some w) :
    Enabled (model d) s (.tick w) := by
  obtain ⟨j,hj,_,le⟩ := queued h
  simp [assigned,hj] at hw; subst w
  exact enabled ⟨up,Nat.lt_of_le_of_lt le (ticketBelowTail hj),idle⟩

theorem dispatchHead {d s t r w} (ready : phase s r = some .queued)
    (ticket : (model d).ticket s r = some (w,served s w)) (step : (model d).step s (.tick w) t) :
    phase t r = some .running := by
  obtain ⟨j,hj,marks,_⟩ := queued ready
  obtain ⟨_,rfl⟩ := step
  simp [model,hj] at ticket; obtain ⟨actor,slot⟩ := ticket
  simp [phase,preserved (e := .tick w) hj,show phaseChange (.tick w) r = none from rfl,marks,actor,slot,served,resolvePhase]

theorem jobLater {d} (x : Run (model d)) {n k r j} (le : n ≤ k) (hj : job (x.state n) r = some j) :
    job (x.state k) r = some j := by
  induction le with
  | refl => exact hj
  | @step k _ ih => rw [(x.moves k).2]; exact preserved ih

theorem servedLater {d} (x : Run (model d)) (a : Actor) {n k} (le : n ≤ k) :
    served (x.state n) a ≤ served (x.state k) a := by
  induction le with
  | refl => exact Nat.le_refl _
  | @step k _ ih => rw [(x.moves k).2]; simp only [served,List.count_cons] at *; split <;> omega

private theorem idleUntilTick {d s e t w} (step : (model d).step s e t) (idle : active s w = none)
    (_pending : served s w < (directory s).tail w) (ne : e ≠ .tick w) : active t w = none := by
  obtain ⟨g,rfl⟩ := step
  cases e <;> simp_all [active]
  case tick => exact Ne.symm ne

/-- Stronger than eventually not-queued: the actor actually visits the given
    slot. A cancelled slot can be skipped, a still queued input starts there. -/
theorem fairTicket {d} (x : Run (model d)) {j : Job} {n} (le : served (x.state n) j.actor ≤ j.slot)
    (allocated : j.slot < (directory (x.state n)).tail j.actor) (fair : Fair x) (settle : TurnsSettle x)
    (up : ∀ k ≥ n, online (x.state k) = true) :
    ∃ k ≥ n, x.event k = .tick j.actor ∧ served (x.state k) j.actor = j.slot := by
  have tail (u) (nu : n ≤ u) : j.slot < (directory (x.state u)).tail j.actor := by
    induction nu with
    | refl => exact allocated
    | @step k _ ih => rw [(x.moves k).2]; exact Nat.lt_of_lt_of_le ih (priorTail ..)
  have visit (i : Nat) (atMost : i ≤ j.slot - served (x.state n) j.actor) :
      ∃ k ≥ n, served (x.state k) j.actor = served (x.state n) j.actor + i ∧ x.event k = .tick j.actor := by
    have next (t : Nat) (nt : n ≤ t) (ht : served (x.state t) j.actor ≤ j.slot) :
        ∃ k ≥ t, served (x.state k) j.actor = served (x.state t) j.actor ∧ x.event k = .tick j.actor := by
      classical
      apply Classical.byContradiction; intro no
      have flat (k : Nat) (tk : t ≤ k) : served (x.state k) j.actor = served (x.state t) j.actor := by
        induction tk with
        | refl => rfl
        | @step k tk ih =>
          have ne : x.event k ≠ .tick j.actor := fun eq => no ⟨k,tk,ih,eq⟩
          rw [(x.moves k).2]; simpa [served,List.count_cons,ne] using ih
      obtain ⟨idleAt,ti,idle⟩ := settle j.actor t
      have backlog (u) (tu : t ≤ u) : served (x.state u) j.actor < (directory (x.state u)).tail j.actor := by
        rw [flat u tu]; exact Nat.lt_of_le_of_lt ht (tail u (Nat.le_trans nt tu))
      have staysIdle (u) (iu : idleAt ≤ u) : active (x.state u) j.actor = none := by
        induction iu with
        | refl => exact idle
        | @step k ik ih =>
          have tk := Nat.le_trans ti ik
          exact idleUntilTick (x.moves k) ih (backlog k tk) (fun he => no ⟨k,tk,flat k tk,he⟩)
      obtain ⟨k,ik,he⟩ := fair j.actor idleAt (by
        intro u tu
        have tu' := Nat.le_trans ti tu
        exact enabled ⟨up u (Nat.le_trans nt tu'),backlog u tu',staysIdle u tu⟩)
      have tk := Nat.le_trans ti ik
      exact no ⟨k,tk,flat k tk,he⟩
    induction i with
    | zero => simpa using next n (Nat.le_refl _) le
    | succ i ih =>
      obtain ⟨k,nk,atK,tick⟩ := ih (by omega)
      have plus : served (x.state (k+1)) j.actor = served (x.state n) j.actor + (i+1) := by
        rw [(x.moves k).2,tick]; simp [served] at *; omega
      obtain ⟨u,ku,same,he⟩ := next (k+1) (by omega) (by omega)
      exact ⟨u,by omega,same.trans plus,he⟩
  obtain ⟨k,nk,slot,tick⟩ := visit _ (Nat.le_refl _)
  exact ⟨k,nk,tick,by omega⟩

theorem fairDispatch {d} (x : Run (model d)) {r j n} (ready : phase (x.state n) r = some .queued)
    (hj : job (x.state n) r = some j) (fair : Fair x) (settle : TurnsSettle x) (up : ∀ k ≥ n, online (x.state k) = true) :
    ∃ k ≥ n, x.event k = .tick j.actor ∧ served (x.state k) j.actor = j.slot := by
  obtain ⟨j',hj',_,le⟩ := queued ready; rw [hj] at hj'; cases hj'
  exact fairTicket x le (ticketBelowTail hj) fair settle up

theorem fairExit {d} (x : Run (model d)) (r : Request) (n : Nat) (fair : Fair x) (settle : TurnsSettle x)
    (up : ∀ k ≥ n, online (x.state k) = true) : ∃ k ≥ n, phase (x.state k) r ≠ some .queued := by
  by_cases h : phase (x.state n) r = some .queued
  · obtain ⟨j,hj,_,_⟩ := queued h
    obtain ⟨k,nk,tick,slot⟩ := fairDispatch x h hj fair settle up
    refine ⟨k+1,by omega,?_⟩
    intro still
    obtain ⟨j',hj',_,le⟩ := queued still
    rw [jobLater x (by omega : n ≤ k+1) hj] at hj'; cases hj'
    rw [(x.moves k).2,tick] at le; simp [served] at le slot; omega
  · exact ⟨n,Nat.le_refl _,h⟩

/-- Costs are in global transition opportunities. `gap` bounds the wait for one
    actor opportunity; `quantum` bounds opportunities per completed local slot.
    `budget` is required only while a ticket remains queued throughout the window. -/
def BoundedService {d} (x : Run (model d)) (a : Actor) (r : Request) (stride : Nat) :=
  ∀ n, (∀ k, n ≤ k → k ≤ n+stride → phase (x.state k) r = some .queued) →
    served (x.state n) a < served (x.state (n+stride)) a

/-- Independent host and local-service assumptions. The actor opportunity counter
    may advance without completing a ticket. Neither bound is implied by fairness. -/
theorem splitBudget {d} {x : Run (model d)} {a r gap quantum} (opportunities : Nat → Nat)
    (host : ∀ n, opportunities n + 1 ≤ opportunities (n+gap))
    (localBound : ∀ n k, n ≤ k → (∀ u, n ≤ u → u ≤ k → phase (x.state u) r = some .queued) →
      opportunities n + quantum ≤ opportunities k → served (x.state n) a < served (x.state k) a) :
    BoundedService x a r (gap*quantum) := by
  intro n waits
  have count (i : Nat) : opportunities n + i ≤ opportunities (n+gap*i) := by
    induction i with
    | zero => simp
    | succ i ih => have next := host (n+gap*i); simp only [Nat.mul_succ,←Nat.add_assoc] at *; omega
  exact localBound _ _ (by omega) waits (count quantum)

/-- One actor tick admits at most one request. New work gets a strictly newer
    ticket; retries preserve the old one. Cancelled tickets cost at most one skip. -/
theorem serialTicket {s p q j k} (a : job s p = some j) (b : job s q = some k)
    (actor : j.actor = k.actor) (slot : j.slot = k.slot) : p = q := by
  induction s with
  | nil => contradiction
  | cons e s ih =>
    by_cases same : p = q
    · exact same
    cases hp : job s p with
    | some x =>
      cases Option.some.inj ((preserved hp).symm.trans a)
      cases hq : job s q with
      | some y => cases Option.some.inj ((preserved hq).symm.trans b); exact ih hp hq
      | none =>
        have lt := ticketBelowTail hp
        simp only [job,directory] at b; split at b
        · unfold insert at b; split at b <;> simp_all [job] <;> grind
        · exact absurd (hq.symm.trans b) (by simp)
    | none =>
      simp only [job,directory] at a b; split at a <;> rename_i hb
      · rw [hb] at b; unfold insert at a b; split at a <;> rename_i hc
        · exact absurd (hp.symm.trans a) (by simp)
        · simp [hc] at b; dsimp only at a; split at a <;> rename_i eq
          · subst_vars; simp_all [job,Ne.symm same]; have lt := ticketBelowTail b; grind
          · exact absurd (hp.symm.trans a) (by simp)
      · exact absurd (hp.symm.trans a) (by simp)

structure SchedulingPerf (d : Device) : Prop where
  fifoDeadline : ∀ (x : Run (model d)) n r j gap quantum,
    job (x.state n) r = some j → BoundedService x j.actor r (gap*quantum) →
    ∃ k, n ≤ k ∧ k ≤ n + (j.slot - served (x.state n) j.actor + 1) * (gap*quantum) ∧
      phase (x.state k) r ≠ some .queued

theorem schedulingPerf (d : Device) : SchedulingPerf d := by
  constructor; intro x n r j gap quantum hj budget
  let stride := gap*quantum
  let count := j.slot - served (x.state n) j.actor + 1
  classical
  apply Classical.byContradiction; intro no
  have waits (k) (lo : n ≤ k) (hi : k ≤ n+count*stride) : phase (x.state k) r = some .queued := by
    exact Classical.byContradiction fun h => no ⟨k,lo,hi,h⟩
  have accum (i : Nat) (hi : i ≤ count) : served (x.state n) j.actor + i ≤ served (x.state (n+i*stride)) j.actor := by
    induction i with
    | zero => simp
    | succ i ih =>
      have a := ih (by omega)
      have b := budget (n+i*stride) (by
        intro k lo up; apply waits k (by omega)
        have := Nat.mul_le_mul_right stride hi
        simp only [Nat.succ_mul] at this
        change k ≤ n+i*stride+stride at up; omega)
      change served _ _ < served (x.state (n+i*stride+stride)) _ at b
      simp only [Nat.succ_mul,←Nat.add_assoc] at *; omega
  have exceeds := accum count (Nat.le_refl _)
  obtain ⟨j',hj',_,le⟩ := queued (waits (n+count*stride) (by omega) (Nat.le_refl _))
  rw [jobLater x (by omega : n ≤ n+count*stride) hj] at hj'; cases hj'; dsimp [count] at exceeds le; omega

/-- Quantitative counterpart of `TurnsSettle` and weak fairness. Neither
    premise assumes the served counter increases. Time units: global transitions. -/
theorem serialDeadline {d} (x : Run (model d)) {n r j} (hj : job (x.state n) r = some j)
    (Q G : Nat) (up : ∀ k, online (x.state k) = true)
    (releaseBound : ∀ t, ∃ u ≥ t, u ≤ t+Q ∧ active (x.state u) j.actor = none)
    (hostBound : ∀ t, (∀ u, t ≤ u → u ≤ t+G → Enabled (model d) (x.state u) (.tick j.actor)) →
      ∃ k ≥ t, k ≤ t+G ∧ x.event k = .tick j.actor) :
    ∃ k ≥ n, k ≤ n + (j.slot - served (x.state n) j.actor + 1) * (Q+G+1) ∧ phase (x.state k) r ≠ some .queued := by
  let stride := Q+G+1
  -- Anchor request identity for all windows, even those before n: if r was
  -- already queued then, its allocation is the very same immutable job.
  have atWindow {t} (h : phase (x.state t) r = some .queued) : job (x.state t) r = some j := by
    by_cases le : n ≤ t
    · exact jobLater x le hj
    obtain ⟨old,found,_,_⟩ := queued h
    have eq := Option.some.inj ((jobLater x (by omega : t ≤ n) found).symm.trans hj)
    exact eq ▸ found
  have service : BoundedService x j.actor r stride := by
    intro t waits
    apply Classical.byContradiction; intro flat
    have noTick (k) (lo : t ≤ k) (hi : k < t+stride) : x.event k ≠ .tick j.actor := by
      intro tick
      have pre := servedLater x j.actor lo
      have post := servedLater x j.actor (by omega : k+1 ≤ t+stride)
      rw [(x.moves k).2,tick] at post; simp [served] at post pre flat; omega
    have backlog (k) (lo : t ≤ k) (hi : k ≤ t+stride) : served (x.state k) j.actor < (directory (x.state k)).tail j.actor := by
      have ready := waits k lo hi
      have found := atWindow ready
      obtain ⟨j',hj',_,le⟩ := queued ready; rw [found] at hj'; cases hj'
      exact Nat.lt_of_le_of_lt le (ticketBelowTail found)
    obtain ⟨u,tu,uq,idle⟩ := releaseBound t
    have persists (k) (uk : u ≤ k) (hi : k ≤ u+G) : active (x.state k) j.actor = none := by
      induction uk with
      | refl => exact idle
      | @step p pLo ih =>
        have tp := Nat.le_trans tu pLo
        have bound : p < t+stride := by dsimp [stride]; omega
        exact idleUntilTick (x.moves p) (ih (by omega)) (backlog p tp (by omega)) (noTick p tp bound)
    obtain ⟨k,uk,kG,tick⟩ := hostBound u (by
      intro k lo hi
      exact enabled ⟨up k,backlog k (by omega) (by dsimp [stride]; omega),persists k lo hi⟩)
    exact noTick k (by omega) (by dsimp [stride]; omega) tick
  simpa [stride] using (schedulingPerf d).fifoDeadline x n r j stride 1 hj (by simpa using service)

end DL.Runtime
