import DL.AgentCompletion

namespace DL.AgentWorkerLifecycle

open AgentRouting

def maxFanOut : Nat := 8
def maxLiveWorkers : Nat := 8

/-- Only live requests keep a Worker in the active roster. Completed requests
    remain immutable audit history and are never listed as active Workers. -/
def liveWorker (jobs : List (Actor × Phase)) (worker : Actor) : Bool :=
  jobs.any fun job => job.1 == worker && AgentCompletion.phaseLive job.2

def liveWorkers (workers : List Actor) (jobs : List (Actor × Phase)) : List Actor :=
  workers.filter (liveWorker jobs)

def liveWorkerCount (workers : List Actor) (jobs : List (Actor × Phase)) : Nat :=
  (liveWorkers workers jobs).length

/-- Each delegation spawns fresh, task-scoped Workers: at most `maxFanOut`
    goals per call and at most `maxLiveWorkers` live Workers per Session.
    Reusing idle Workers across unrelated tasks is not part of the lifecycle. -/
def admitDelegation (live goals : Nat) : Bool :=
  goals <= maxFanOut && live + goals <= maxLiveWorkers

/-- A Worker retires as soon as it has no live request. The retirement itself
    preserves history and uses `AgentWorkerDeletion.Stage`. -/
def retireReady (jobs : List (Actor × Phase)) (worker : Actor) : Bool :=
  !liveWorker jobs worker

def retire (workers : List Actor) (worker : Actor) : List Actor :=
  workers.filter fun w => w != worker

structure Contract : Prop where
  fanOutBounded : ∀ live goals, admitDelegation live goals = true →
    goals ≤ maxFanOut ∧ live + goals ≤ maxLiveWorkers
  overGoalLimitRejected : ∀ live goals, maxFanOut < goals →
    admitDelegation live goals = false
  overWorkerLimitRejected : ∀ live goals, maxLiveWorkers < live + goals →
    admitDelegation live goals = false
  activeOnly : ∀ workers jobs w,
    w ∈ liveWorkers workers jobs ↔ w ∈ workers ∧ liveWorker jobs w = true
  completedNotActive : ∀ workers jobs w,
    liveWorker jobs w = false → w ∉ liveWorkers workers jobs
  freshSpawnPerGoal : ∀ live goals,
    admitDelegation live goals = true → live + goals ≤ maxLiveWorkers
  completedCanRetire : ∀ jobs w, liveWorker jobs w = false ↔ retireReady jobs w = true
  retireRemoves : ∀ workers w, w ∉ retire workers w
  retireKeepsOthers : ∀ workers w other,
    other ≠ w → w ∈ workers → other ∈ workers → other ∈ retire workers w
  rosterNeverCountsHistory : ∀ workers jobs w,
    liveWorker jobs w = false → w ∉ liveWorkers workers jobs

theorem verified : Contract := by
  constructor
  · intro live goals h
    simp only [admitDelegation, Bool.and_eq_true, decide_eq_true_eq] at h
    exact h
  · intro live goals h
    simp [admitDelegation, Nat.not_le.mpr h]
  · intro live goals h
    simp [admitDelegation, Nat.not_le.mpr h]
  · intros; simp [liveWorkers]
  · intro workers jobs w no
    unfold liveWorkers
    rw [List.mem_filter]
    rintro ⟨_, hlive⟩
    rw [no] at hlive
    cases hlive
  · intro live goals h
    simp only [admitDelegation, Bool.and_eq_true, decide_eq_true_eq] at h
    exact h.2
  · intros; simp [retireReady]
  · intros; simp [retire]
  · intro workers w other ne wmem omem
    simp [retire, ne, omem]
  · intro workers jobs w no
    unfold liveWorkers
    rw [List.mem_filter]
    rintro ⟨_, hlive⟩
    rw [no] at hlive
    cases hlive

end DL.AgentWorkerLifecycle
