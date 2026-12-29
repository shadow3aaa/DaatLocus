import DL.Runtime
import DL.Thread

namespace DL.CommandMemory

/-- Memory is shared across all Workers in the same Project folder, or within
    one unbound general Session. -/
inductive MemoryScope where
  | session (core : Actor)
  | project (projectId : Nat)
  deriving DecidableEq

def scopeOfBinding (core : Actor) : SessionBinding → MemoryScope
  | .folder id => .project id
  | .unbound => .session core

/-- Stored approval pattern: either a simple argv token prefix (for simple
    pipelines/lists without redirections, subshells, or shell wrappers) or an
    exact trimmed command string. -/
inductive Rule where
  | prefix (tokens : List String)
  | exact (command : String)
  deriving DecidableEq

inductive QuoteMode where | unquoted | single | double
  deriving DecidableEq

def isForbiddenChar (c : Char) : Bool :=
  c == '>' || c == '<' || c == '$' || c == '`' || c == '(' || c == ')' ||
  c == '{' || c == '}' || c == '\n' || c == '\r' || c == '\x00'

def isSpace (c : Char) : Bool :=
  c == ' ' || c == '\t'

private def finishToken (cur : List Char) (acc : List String) : List String :=
  if cur.isEmpty then acc else String.ofList cur.reverse :: acc

private def finishSegment (cur : List Char) (toks : List String)
    (segs : List (List String)) : Option (List (List String)) :=
  let finalToks := (finishToken cur toks).reverse
  if finalToks.isEmpty then none else some (finalToks :: segs)

/-- Total lexical splitter for simple shell command segments separated by
    unquoted `;`, `|`, `&&`, or `||`. Returns `none` on unclosed quotes,
    variable/command expansions, redirections, subshells, background `&`,
    newlines, or empty pipeline segments. -/
def scanChars : List Char → QuoteMode → List Char → List String → List (List String) →
    Option (List (List String))
  | [], .unquoted, cur, toks, segs =>
    match finishSegment cur toks segs with
    | some all => some all.reverse
    | none => none
  | [], .single, _, _, _ => none
  | [], .double, _, _, _ => none
  | c :: rest, .single, cur, toks, segs =>
    if c == '\x00' || c == '\n' || c == '\r' then none
    else if c == '\'' then scanChars rest .unquoted cur toks segs
    else scanChars rest .single (c :: cur) toks segs
  | c :: rest, .double, cur, toks, segs =>
    if c == '\x00' || c == '\n' || c == '\r' || c == '$' || c == '`' || c == '\\' then none
    else if c == '"' then scanChars rest .unquoted cur toks segs
    else scanChars rest .double (c :: cur) toks segs
  | '\'' :: rest, .unquoted, cur, toks, segs =>
    scanChars rest .single cur toks segs
  | '"' :: rest, .unquoted, cur, toks, segs =>
    scanChars rest .double cur toks segs
  | '\\' :: _, .unquoted, _, _, _ => none
  | '&' :: '&' :: rest, .unquoted, cur, toks, segs =>
    match finishSegment cur toks segs with
    | some segs' => scanChars rest .unquoted [] [] segs'
    | none => none
  | '&' :: _, .unquoted, _, _, _ => none
  | '|' :: '|' :: rest, .unquoted, cur, toks, segs =>
    match finishSegment cur toks segs with
    | some segs' => scanChars rest .unquoted [] [] segs'
    | none => none
  | '|' :: rest, .unquoted, cur, toks, segs =>
    match finishSegment cur toks segs with
    | some segs' => scanChars rest .unquoted [] [] segs'
    | none => none
  | ';' :: rest, .unquoted, cur, toks, segs =>
    match finishSegment cur toks segs with
    | some segs' => scanChars rest .unquoted [] [] segs'
    | none => none
  | c :: rest, .unquoted, cur, toks, segs =>
    if isForbiddenChar c then none
    else if isSpace c then
      scanChars rest .unquoted [] (finishToken cur toks) segs
    else
      scanChars rest .unquoted (c :: cur) toks segs

def trimCommand (cmd : String) : String :=
  cmd.trimAscii.toString

def splitSimpleSegments (cmd : String) : Option (List (List String)) :=
  scanChars (trimCommand cmd).toList .unquoted [] [] []

def shellWrappers : List String :=
  ["bash", "sh", "dl-bash", "zsh", "fish", "cmd", "powershell", "pwsh",
   "sudo", "su", "doas", "eval", "exec", "xargs", "env", "nohup", "timeout"]

def interpreterHeads : List String :=
  ["python", "python3", "node", "perl", "ruby"]

def inlineEvalFlags : List String :=
  ["-c", "-e"]

def forbiddenPrefix : List String → Bool
  | [] => true
  | head :: tail =>
    shellWrappers.contains head ||
    (interpreterHeads.contains head && (tail.isEmpty || tail.any inlineEvalFlags.contains))

def validRule : Rule → Bool
  | .prefix tokens =>
    !tokens.isEmpty && decide (tokens.length ≤ 8) &&
    tokens.all (fun t => !t.isEmpty && Thread.fits 256 t) &&
    !forbiddenPrefix tokens
  | .exact command =>
    let trimmed := trimCommand command
    !trimmed.isEmpty && Thread.fits 16384 trimmed

def normalizeRule : Rule → Rule
  | .prefix tokens => .prefix tokens
  | .exact command => .exact (trimCommand command)

def segmentMatchesRule (seg : List String) : Rule → Bool
  | .prefix p => !p.isEmpty && seg.take p.length == p
  | .exact _ => false

def matchesSegments (rules : List Rule) (segs : List (List String)) : Bool :=
  !segs.isEmpty && segs.all (fun seg => rules.any (segmentMatchesRule seg))

def matchesCommand (rules : List Rule) (cmd : String) : Bool :=
  let trimmed := trimCommand cmd
  rules.contains (.exact trimmed) ||
  match splitSimpleSegments trimmed with
  | some segs => matchesSegments rules segs
  | none => false

def multiVerbHeads : List String :=
  ["git", "cargo", "npm", "pnpm", "yarn", "bun", "docker", "kubectl",
   "gh", "go", "uv", "pip", "poetry", "lake", "rustup"]

def deriveOwnerRule (cmd : String) : Option Rule :=
  let trimmed := trimCommand cmd
  match splitSimpleSegments trimmed with
  | some [prog :: rest] =>
    let candidate :=
      match rest with
      | sub :: _ =>
        if multiVerbHeads.contains prog && !sub.startsWith "-" then [prog, sub]
        else [prog]
      | [] => [prog]
    if validRule (.prefix candidate) && matchesCommand [.prefix candidate] trimmed then
      some (.prefix candidate)
    else if validRule (.exact trimmed) then
      some (.exact trimmed)
    else none
  | _ =>
    if validRule (.exact trimmed) then some (.exact trimmed) else none

structure Entry where
  scope : MemoryScope
  rule : Rule
  deriving DecidableEq

abbrev State := List Entry

def rulesFor (s : State) (scope : MemoryScope) : List Rule :=
  s.filterMap fun e => if e.scope == scope then some e.rule else none

def matchesScope (s : State) (scope : MemoryScope) (cmd : String) : Bool :=
  matchesCommand (rulesFor s scope) cmd

def remember (s : State) (scope : MemoryScope) (rule : Rule) : State :=
  let norm := normalizeRule rule
  if validRule norm then
    let entry : Entry := ⟨scope, norm⟩
    if s.contains entry then s else entry :: s
  else s

structure Contract : Prop where
  emptyNeverMatches : ∀ cmd, matchesCommand [] cmd = false
  compoundRequiresEverySegment : ∀ rules cmd segs,
    !rules.contains (.exact (trimCommand cmd)) = true →
    splitSimpleSegments (trimCommand cmd) = some segs →
    matchesCommand rules cmd = true →
    ∀ seg ∈ segs, rules.any (segmentMatchesRule seg) = true
  metacharacterBypassesPrefix : ∀ rules cmd,
    (∀ r ∈ rules, ∃ toks, r = .prefix toks) →
    splitSimpleSegments (trimCommand cmd) = none →
    matchesCommand rules cmd = false
  forbiddenWrapperNeverValid : ∀ tokens,
    forbiddenPrefix tokens = true → validRule (.prefix tokens) = false
  rememberAdmitsOnlyValid : ∀ s scope rule,
    (∀ e ∈ s, validRule e.rule = true) →
    ∀ e ∈ remember s scope rule, validRule e.rule = true
  rememberIsolatesScopes : ∀ s scope other rule,
    scope ≠ other → rulesFor (remember s scope rule) other = rulesFor s other

theorem verified : Contract := by
  constructor
  · intro cmd
    simp only [matchesCommand, List.contains_nil, Bool.false_or]
    cases splitSimpleSegments (trimCommand cmd) with
    | none => rfl
    | some segs =>
      cases segs with
      | nil => rfl
      | cons _ _ => simp [matchesSegments]
  · intro rules cmd segs noExact hSplit hMatch seg hMem
    have noExactF : rules.contains (.exact (trimCommand cmd)) = false := by
      cases hc : rules.contains (.exact (trimCommand cmd)) <;> simp_all
    unfold matchesCommand at hMatch
    dsimp only at hMatch
    rw [noExactF, hSplit] at hMatch
    simp only [Bool.false_or, matchesSegments, Bool.and_eq_true, List.all_eq_true] at hMatch
    exact hMatch.2 seg hMem
  · intro rules cmd allPrefix hNone
    have noExact : rules.contains (.exact (trimCommand cmd)) = false := by
      cases hc : rules.contains (.exact (trimCommand cmd)) with
      | false => rfl
      | true =>
        have mem := List.mem_of_elem_eq_true hc
        obtain ⟨toks, hEq⟩ := allPrefix _ mem
        cases hEq
    unfold matchesCommand
    dsimp only
    rw [noExact, hNone]
    rfl
  · intro tokens hForb
    simp [validRule, hForb]
  · intro s scope rule hInv e hMem
    unfold remember at hMem
    dsimp only at hMem
    split at hMem
    · next hv =>
      split at hMem
      · exact hInv e hMem
      · rcases List.mem_cons.mp hMem with rfl | old
        · exact hv
        · exact hInv e old
    · exact hInv e hMem
  · intro s scope other rule hNe
    unfold remember
    dsimp only
    split
    · split
      · rfl
      · simp [rulesFor, hNe]
    · rfl

end DL.CommandMemory
