import DL.AgentTimer

namespace DL.AgentNativeTimer

open AgentTimer (Schedule)

/-- The main agent schedules a message to its own session, as the owner
    could from the interface. No approval: the owner sees, pauses, edits or
    deletes every schedule in settings. -/
def alias : String := "dl_schedule_message"
def msPerMinute : Nat := 60000
def maxPerRequest : Nat := 4
def maxSchedulesPerSession : Nat := 32

structure Args where
  afterMinutes : Nat
  everyMinutes : Option Nat
  text : String

def firstAt (now : Nat) (a : Args) : Nat := now + a.afterMinutes * msPerMinute
def interval (a : Args) : Option Nat := a.everyMinutes.map (· * msPerMinute)

def admits (now : Nat) (a : Args) : Bool :=
  decide (1 ≤ a.afterMinutes) && decide (firstAt now a ≤ Thread.maxId) &&
    a.everyMinutes.all (fun m => decide (1 ≤ m) && decide (m * msPerMinute ≤ Thread.maxId)) &&
    !a.text.isEmpty && Thread.fits AgentTimer.maxContentBytes a.text

/-- Only the main agent of a live, foreground request, never the Router or a
    background source; bounded per request and per session. -/
def eligible (generation current : Nat) (owned background root : Bool) (used existing : Nat) : Bool :=
  generation == current && owned && !background && root &&
    decide (used < maxPerRequest) && decide (existing < maxSchedulesPerSession)

def schedule (core : Actor) (id now : Nat) (a : Args) : Schedule :=
  { core, id, next := some (firstAt now a), interval := interval a, text := a.text }

structure Row where
  request : Request
  callId : String
  schedule : Schedule

/-- The schedule and the call record commit together, or neither does. -/
def commit (schedules : List Schedule) (rows : List Row) (allowed committed : Bool) (row : Row) :
    List Schedule × List Row :=
  if allowed && committed then (schedules ++ [row.schedule], rows ++ [row]) else (schedules, rows)

structure Contract : Prop where
  validSchedule : ∀ now a, admits now a = true →
    AgentTimer.valid (firstAt now a) (interval a) a.text = true
  exactEligible : ∀ g c own bg root used n, eligible g c own bg root used n = true →
    g = c ∧ own = true ∧ bg = false ∧ root = true ∧ used < maxPerRequest ∧ n < maxSchedulesPerSession
  together : ∀ ss rs ok row, commit ss rs true ok row ≠ (ss, rs) →
    commit ss rs true ok row = (ss ++ [row.schedule], rs ++ [row])
  rollback : ∀ ss rs allowed row, commit ss rs allowed false row = (ss, rs)
  refused : ∀ ss rs ok row, commit ss rs false ok row = (ss, rs)

theorem verified : Contract where
  validSchedule now a h := by
    simp only [admits, Bool.and_eq_true, decide_eq_true_eq, Bool.not_eq_true',
      Option.all_eq_true] at h
    obtain ⟨⟨⟨⟨one, fits⟩, every⟩, _⟩, text⟩ := h
    simp only [AgentTimer.valid, Bool.and_eq_true, decide_eq_true_eq, Option.all_eq_true]
    refine ⟨⟨⟨?_, fits⟩, ?_⟩, text⟩
    · simp only [firstAt, msPerMinute]; omega
    · intro ms mem
      simp only [interval, Option.map_eq_some_iff] at mem
      obtain ⟨m, hm, rfl⟩ := mem
      have := every m hm
      simp only [AgentTimer.minIntervalMs, msPerMinute] at this ⊢
      omega
  exactEligible g c own bg root used n h := by
    simp only [eligible, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq, Bool.not_eq_true'] at h
    obtain ⟨⟨⟨⟨⟨gen, o⟩, b⟩, r⟩, u⟩, e⟩ := h
    exact ⟨gen, o, b, r, u, e⟩
  together ss rs ok row h := by
    unfold commit at h ⊢
    cases ok <;> simp_all
  rollback ss rs allowed row := by simp [commit]
  refused ss rs ok row := by simp [commit]

end DL.AgentNativeTimer
