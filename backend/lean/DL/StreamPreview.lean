import DL.Model

namespace DL.StreamPreview

/-- Interactive root inference is the Core's Router attempt. Background
    inference and delegated Workers do not feed the conversation preview. -/
def interactiveAttempt (request : Request) (background : Bool) : Bool :=
  match request with
  | .root .. => !background
  | .child .. => false

/-- One provider attempt for a main-agent request. -/
structure Key where
  request : Request
  generation : Nat
  attempt : Nat
  deriving DecidableEq

/-- Assistant text deltas received so far, without a model-generated wrapper.
    This lives only in host memory: no
    event, receipt or durable row is written for it, and the committed answer
    always comes from the completed provider response, never from here. -/
structure Preview where
  key : Key
  text : String
  /-- Reasoning received so far, shown apart from the answer. -/
  thinking : String := ""

def maxBytes : Nat := 65536

/-- Host memory beside the durable log; requests run concurrently, each with
    at most its latest attempt's preview. -/
structure Host (Log : Type) where
  log : Log
  previews : List Preview

variable {Log : Type}

/-- A new attempt replaces any older preview of the same request. -/
def begin (h : Host Log) (k : Key) : Host Log :=
  { h with previews := h.previews.filter (fun p => p.key.request ≠ k.request) ++ [⟨k, "", ""⟩] }

def grow (k : Key) (chunk : String) (p : Preview) : Preview :=
  if p.key = k ∧ (p.text ++ chunk).utf8ByteSize ≤ maxBytes then { p with text := p.text ++ chunk }
  else p

def growThinking (k : Key) (chunk : String) (p : Preview) : Preview :=
  if p.key = k ∧ (p.thinking ++ chunk).utf8ByteSize ≤ maxBytes then
    { p with thinking := p.thinking ++ chunk }
  else p

/-- Reasoning follows the same rules as answer text. -/
def appendThinking (h : Host Log) (k : Key) (chunk : String) : Host Log :=
  { h with previews := h.previews.map (growThinking k chunk) }

/-- Append the assistant text delta unchanged. A chunk for another attempt
    changes nothing. A chunk above the bound stops the host preview; the final
    answer is unaffected. -/
def append (h : Host Log) (k : Key) (chunk : String) : Host Log :=
  { h with previews := h.previews.map (grow k chunk) }

/-- Every end of the attempt (commit, failure, stop, restart) clears it. -/
def finish (h : Host Log) (k : Key) : Host Log :=
  { h with previews := h.previews.filter (fun p => p.key ≠ k) }

def visible (h : Host Log) (r : Request) : Option String :=
  (h.previews.find? (fun p => p.key.request = r)).map Preview.text

structure Contract : Prop where
  interactiveRoot : ∀ core key, interactiveAttempt (.root core key) false = true
  backgroundHidden : ∀ r, interactiveAttempt r true = false
  workerHidden : ∀ parent key background, interactiveAttempt (.child parent key) background = false
  beginKeepsLog : ∀ {Log} (h : Host Log) k, (begin h k).log = h.log
  appendKeepsLog : ∀ {Log} (h : Host Log) k c, (append h k c).log = h.log
  thinkingKeepsLog : ∀ {Log} (h : Host Log) k c, (appendThinking h k c).log = h.log
  thinkingBounded : ∀ {Log} (h : Host Log) k c,
    (∀ p ∈ h.previews, p.thinking.utf8ByteSize ≤ maxBytes) →
    ∀ q ∈ (appendThinking h k c).previews, q.thinking.utf8ByteSize ≤ maxBytes
  finishKeepsLog : ∀ {Log} (h : Host Log) k, (finish h k).log = h.log
  staleIgnored : ∀ {Log} (h : Host Log) k c, (∀ p ∈ h.previews, p.key ≠ k) → append h k c = h
  bounded : ∀ {Log} (h : Host Log) k c, (∀ p ∈ h.previews, p.text.utf8ByteSize ≤ maxBytes) →
    ∀ q ∈ (append h k c).previews, q.text.utf8ByteSize ≤ maxBytes
  cleared : ∀ {Log} (h : Host Log) k, ∀ p ∈ (finish h k).previews, p.key ≠ k
  replaced : ∀ {Log} (h : Host Log) k, ∀ p ∈ (begin h k).previews, p.key.request = k.request → p = ⟨k, "", ""⟩

theorem verified : Contract where
  interactiveRoot _ _ := rfl
  backgroundHidden r := by cases r <;> rfl
  workerHidden _ _ _ := rfl
  beginKeepsLog _ _ := rfl
  appendKeepsLog _ _ _ := rfl
  thinkingKeepsLog _ _ _ := rfl
  thinkingBounded h k c inv q mem := by
    simp only [appendThinking, List.mem_map] at mem
    obtain ⟨p, mem, rfl⟩ := mem
    unfold growThinking
    split
    · rename_i ok; exact ok.2
    · exact inv p mem
  finishKeepsLog _ _ := rfl
  staleIgnored h k c other := by
    cases h with
    | mk log previews =>
      simp only [append, Host.mk.injEq, true_and]
      conv => rhs; rw [← List.map_id previews]
      apply List.map_congr_left
      intro p mem
      simp [grow, other p mem]
  bounded h k c inv q mem := by
    simp only [append, List.mem_map] at mem
    obtain ⟨p, mem, rfl⟩ := mem
    unfold grow
    split
    · rename_i ok; exact ok.2
    · exact inv p mem
  cleared h k p mem := by
    simp only [finish, List.mem_filter, decide_eq_true_eq] at mem
    exact mem.2
  replaced h k p mem same := by
    simp only [begin, List.mem_append, List.mem_filter, decide_eq_true_eq, List.mem_singleton] at mem
    rcases mem with ⟨_, other⟩ | rfl
    · exact absurd same other
    · rfl

end DL.StreamPreview
