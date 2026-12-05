import DL.AgentRouting

namespace DL.AgentGithubRead

open AgentTool (Owner)

def revision : Nat := 1
def alias : String := "dl_github_read"
def maxCalls : Nat := 8
def maxOffers : Nat := 32
def pageSize : Nat := 20
def maxOutputBytes : Nat := 16384
def maxPathBytes : Nat := 1024
def slugPart (s : String) : Bool :=
  Thread.fits 100 s && s != "." && s != ".." && s.toList.all fun c =>
    (c.isAlpha && c.toNat < 128) || c.isDigit || "-_.".contains c

/-- An OAuth account permits an explicitly named github.com repository.
    The authenticated lookup supplies the numeric repository before any read. -/
def accountRoute (owner repo : String) (signedIn current : Bool) : Bool :=
  signedIn && current && slugPart owner && slugPart repo

theorem accountRouteSignedOut (owner repo : String) (current : Bool) :
    accountRoute owner repo false current = false := rfl
def maxRefBytes : Nat := 255
def directoryLimit : Nat := 1000
def filePageBytes : Nat := 6000
def listTextBytes : Nat := 240
def listSmallTextBytes : Nat := 96

/-- All operations in the Worker catalog are observations. Publishing uses a
    separate Owner-approved operation. -/
inductive Operation where
  | readPull | readDiff | readReviews | readChecks | readIssue | listIssues | repository
  | listPulls | issueComments | pullComments | pullFiles | contents | branches
  deriving DecidableEq

def needsNumber : Operation → Bool
  | .listIssues | .repository | .listPulls | .contents | .branches => false
  | _ => true

def paginated : Operation → Bool
  | .listIssues | .listPulls | .readReviews | .readChecks | .issueComments |
    .pullComments | .pullFiles | .contents | .branches => true
  | _ => false

def filtersState : Operation → Bool
  | .listIssues | .listPulls => true
  | _ => false

inductive StateFilter where | all | open_ | closed
  deriving DecidableEq

def pathSegment (s : String) : Bool :=
  !(s == "" || s == "." || s == "..") &&
    s.toList.all fun c => c.toNat > 31 && !(c.toNat == 127) && c != '\\' && c != '%'

def relativePath (s : String) : Bool :=
  s == "" || (s.utf8ByteSize ≤ maxPathBytes && (s.splitOn "/").all pathSegment)

def refName (s : String) : Bool :=
  Thread.fits maxRefBytes s && s.toList.all fun c => c.toNat > 31 && c.toNat != 127

def boundedId (n : Nat) : Bool := 0 < n && n ≤ Thread.maxId

structure Scope where
  owner : Owner
  connection : Nat
  instanceId : Nat
  repository : Nat
  number : Option Nat
  operation : Operation
  revision : Nat
  page : Option Nat := none
  state : Option StateFilter := none
  path : Option String := none
  refName : Option String := none
  deriving DecidableEq

def validOptions (s : Scope) : Bool :=
  (s.page.isNone || (paginated s.operation && s.page.any boundedId)) &&
  (s.state.isNone || filtersState s.operation) &&
  (if s.operation == .contents then
    relativePath (s.path.getD "") && (s.refName.isNone || s.refName.any refName)
  else s.path.isNone && s.refName.isNone)

def readable (s : Scope) : Bool :=
  boundedId s.connection && boundedId s.instanceId && boundedId s.repository &&
    (if needsNumber s.operation then s.number.any boundedId else s.number.isNone) &&
    s.revision == revision && validOptions s

def nextPage (sameOrigin : Bool) (page advertised : Nat) : Option Nat :=
  if sameOrigin && advertised == page + 1 && boundedId advertised then some advertised else none

def directoryWindow (page rows : Nat) : Nat × Option Nat :=
  let start := (page - 1) * pageSize
  (start, if start + pageSize < rows then nextPage true page (page + 1) else none)

theorem nextPageSequential {sameOrigin page advertised n} (h : nextPage sameOrigin page advertised = some n) :
    sameOrigin = true ∧ n = page + 1 ∧ boundedId n = true := by
  simp only [nextPage, Bool.and_eq_true, beq_iff_eq] at h
  split at h <;> grind

theorem validPathScoped {s} (h : validOptions s = true) (notContents : s.operation ≠ .contents) :
    s.path = none ∧ s.refName = none := by
  simp [validOptions, notContents, Bool.and_eq_true, and_assoc] at h
  grind

def operationRoute (op : Operation) (n : Nat) : List String :=
  match op with
  | .repository => []
  | .listIssues => ["issues"]
  | .readIssue => ["issues", toString n]
  | .issueComments | .pullComments => ["issues", toString n, "comments"]
  | .listPulls => ["pulls"]
  | .readPull | .readDiff => ["pulls", toString n]
  | .readReviews => ["pulls", toString n, "reviews"]
  | .pullFiles => ["pulls", toString n, "files"]
  | .readChecks => ["commits"]  -- followed by the observed head SHA and check-runs
  | .contents => ["contents"]  -- followed by validated relative path segments
  | .branches => ["branches"]

def issueEvidence (scope : Scope) (repositoryNumber number : Nat) (isPull : Bool) : Bool :=
  scope.repository == repositoryNumber && scope.number == some number && !isPull

def listIssueEvidence (scope : Scope) (repositoryNumber number : Nat) (isPull : Bool) : Bool :=
  issueEvidence {scope with number := some number} repositoryNumber number isPull && boundedId number

/-- The adapter uses the authenticated numeric repository endpoint. The
    canonical repository URL constructed from its verified metadata is the
    same identity GitHub puts in the issue's `repository_url`. -/
structure IssuePlatform (canonical reported : Nat → String) : Prop where
  repositoryAnchor : ∀ repository, reported repository = canonical repository

/-- External API boundary: the authenticated numeric repository route and its
    descendants identify the named repository and resource. Path segments and
    query values are encoded separately; a pagination URL is never sent. -/
structure ResourcePlatform (routeOwner : Nat → Nat) : Prop where
  numericRepositoryAnchor : ∀ id, routeOwner id = id

/-- GitHub returns at most the first 1000 entries from Contents for a directory.
    A window of that snapshot cannot claim that the provider returned it all. -/
def directoryMayBeIncomplete (rows : Nat) : Bool := directoryLimit ≤ rows

/-- UTF-8 prefix without splitting a codepoint. -/
def prefixChars : List Char → Nat → List Char
  | [], _ => []
  | c :: rest, bytes =>
    if c.utf8Size ≤ bytes then c :: prefixChars rest (bytes - c.utf8Size) else []

def visibleText (s : String) : String :=
  String.ofList (s.toList.filter fun c => c.toNat ≥ 32 || c == '\n' || c == '\r' || c == '\t')

def excerpt (s : String) (bytes : Nat) : String :=
  String.ofList (prefixChars (visibleText s).toList bytes)

/-- A file returns a UTF-8 window when the provider includes its contents in
    base64 and they decode as text. Adjacent windows share exactly the same
    rounded UTF-8 boundary. Other objects are metadata only. -/
def fileWindow (decoded : Option String) (page : Nat) : Option (String × Option Nat) :=
  (decoded.filter fun s => !(s.toList.any fun c => c.toNat == 0)).map fun s =>
    let chars := (visibleText s).toList
    let start := prefixChars chars ((page - 1) * filePageBytes)
    let finish := prefixChars chars (page * filePageBytes)
    (String.ofList (finish.drop start.length),
      if finish.length < chars.length then nextPage true page (page + 1) else none)

theorem issueEvidenceExact {s repo n isPull} (h : issueEvidence s repo n isPull = true) :
    s.repository = repo ∧ s.number = some n ∧ isPull = false := by
  simpa [issueEvidence, Bool.and_eq_true, beq_iff_eq, and_assoc] using h

theorem repositoryReadsNotNumbered {s} (h : readable s = true) (kind : needsNumber s.operation = false) :
    s.number = none := by
  simp [readable, kind, Bool.and_eq_true] at h
  grind

/-- No per-read grant: a repository the user connected to this Session is
    readable by its Workers. `connected` holds when `wanted` names a current
    ingress binding of the Session. Comments still require approval. -/
def admits (connected : Bool) (wanted : Scope) (request : Request) (worker : Actor)
    (live current background duplicate : Bool) (used : Nat) : Bool :=
  connected && readable wanted && request.core == wanted.owner.session &&
    worker == wanted.owner.worker && AgentMcp.WorkerNative.child request &&
    live && current && !background && !duplicate && used < maxCalls

structure Ticket where
  scope : Scope
  request : Request
  turn : Turn
  generation : Nat
  correlation : AgentMcp.WorkerNative.ProviderBinding
  callId : String
  deriving DecidableEq

inductive Result where | success (text : String) | failed
  deriving DecidableEq

structure Row where
  ticket : Ticket
  result : Option Result := none

def issue (t : Ticket) (allowed committed : Bool) : Option Row :=
  if allowed && committed then some ⟨t, none⟩ else none

def settle (row : Row) (t : Ticket) (current committed : Bool) (answer : Result) : Row :=
  if row.ticket == t && row.result.isNone && current && committed &&
      (match answer with | .success text => Thread.fits maxOutputBytes text | .failed => true) then
    { row with result := some answer } else row

def resume (row : Row) (r : Request) (w : Actor) : Option Result :=
  if r == row.ticket.request && w == row.ticket.scope.owner.worker then row.result else none

structure Contract : Prop where
  safePage : ∀ same p advertised n, nextPage same p advertised = some n →
    same = true ∧ n = p + 1 ∧ boundedId n = true
  scopedPath : ∀ s, validOptions s = true → s.operation ≠ .contents →
    s.path = none ∧ s.refName = none
  exactRead : ∀ c wanted r w live current bg dup n, admits c wanted r w live current bg dup n = true →
    c = true ∧ readable wanted = true ∧
    r.core = wanted.owner.session ∧ w = wanted.owner.worker ∧
    AgentMcp.WorkerNative.child r = true ∧ live = true ∧ current = true ∧ bg = false ∧ dup = false ∧ n < maxCalls
  atomicIssue : ∀ t allowed ok row, issue t allowed ok = some row →
    allowed = true ∧ ok = true ∧ row = ⟨t, none⟩
  staleInert : ∀ row t current ok a,
    (t ≠ row.ticket ∨ current = false ∨ ok = false ∨ row.result.isSome = true) →
    settle row t current ok a = row
  boundedSettlement : ∀ row t current ok text,
    settle row t current ok (.success text) ≠ row → Thread.fits maxOutputBytes text = true
  resumeScoped : ∀ row r w a, resume row r w = some a →
    r = row.ticket.request ∧ w = row.ticket.scope.owner.worker ∧ row.result = some a

theorem verified : Contract := by
  constructor
  · intro _ _ _ _ h; exact nextPageSequential h
  · intro _ h notContents; exact validPathScoped h notContents
  · intro c wanted r w live current bg dup n h
    simp only [admits, Bool.and_eq_true, beq_iff_eq,
      decide_eq_true_eq] at h
    obtain ⟨a, limit⟩ := h
    obtain ⟨a, noDuplicate⟩ := a
    obtain ⟨a, noBackground⟩ := a
    obtain ⟨a, currentYes⟩ := a
    obtain ⟨a, liveYes⟩ := a
    obtain ⟨a, child⟩ := a
    obtain ⟨a, worker⟩ := a
    obtain ⟨⟨same, read⟩, core⟩ := a
    exact ⟨same, read, core, worker, child, liveYes, currentYes,
      by simpa using noBackground, by simpa using noDuplicate, limit⟩
  · intro t allowed ok row h
    simpa [issue, Bool.and_eq_true, and_assoc, eq_comm (a := row)] using h
  · intro row t current ok a h
    rcases h with h | h | h | h
    · simp [settle, Ne.symm h]
    · simp [settle, h]
    · simp [settle, h]
    · cases seen : row.result <;> simp_all [settle]
  · intro row t current ok text h
    cases hfit : Thread.fits maxOutputBytes text <;> simp_all [settle]
  · intro row r w a h
    simpa [resume, Bool.and_eq_true, beq_iff_eq, and_assoc] using h

end DL.AgentGithubRead
