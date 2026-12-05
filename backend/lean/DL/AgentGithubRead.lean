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

namespace Api

inductive Method where | get | head | post | put | patch | delete
  deriving DecidableEq

inductive OperationKind where | query | mutation | subscription
  deriving DecidableEq

inductive Route where
  | rest (verb : Method) (segments : List String)
  | graphql (kind : OperationKind)
  deriving DecidableEq

def segment (s : String) : Bool :=
  Thread.fits 2048 s && s != "." && s != ".." && s.toList.all fun c =>
    c.toNat > 32 && c.toNat < 127 && !"/\\%?#".contains c

def readOnly : Route → Bool
  | .rest method _ => method == .get || method == .head
  | .graphql kind => kind == .query

def allowed : Route → Bool
  | .rest _ parts => !parts.isEmpty && parts.all segment && parts != ["graphql"]
  | .graphql kind => kind != .subscription

def admits (route : Route) (forRead : Bool) : Bool := allowed route && readOnly route == forRead

structure ParserAssumptions (Document : Type) (recognizes : Document → OperationKind → Prop)
    (executes : Document → OperationKind → Prop) : Prop where
  /-- The GraphQL AST contains one operation; fragments cannot add an operation. -/
  operationMatches : ∀ d classified actual, recognizes d classified → executes d actual → actual = classified

structure Platform (Request : Type) (prepared effective : Request → String → Prop) : Prop where
  /-- Each encoded segment is interpreted within the fixed GitHub API origin;
      redirects are off and the generated request carries no caller-supplied headers. -/
  originBound : ∀ request host, prepared request "https://api.github.com" → effective request host →
    host = "https://api.github.com"

theorem separated {route} (h : admits route true = true) : admits route false = false := by
  unfold admits at *
  simp_all [Bool.and_eq_true]

end Api

namespace Search

def alias : String := "dl_github_search"

inductive Kind where | repositories | code | issues | pullRequests
  deriving DecidableEq

structure Query where
  kind : Kind
  query : String
  repository : Option (String × String) := none
  page : Option Nat := none
  deriving DecidableEq

def maxQueryBytes : Nat := 256
def maxPage : Nat := 100
def resultLimit : Nat := 10
def pageNumber (q : Query) : Nat := q.page.getD 1

def valid (q : Query) : Bool :=
  Thread.fits maxQueryBytes q.query &&
    q.query.toList.all (fun c => 32 ≤ c.toNat && (c.toNat < 127 || 159 < c.toNat)) &&
    q.repository.all (fun (owner, repo) => q.kind != .repositories && slugPart owner && slugPart repo) &&
    1 ≤ pageNumber q && pageNumber q ≤ maxPage

def route : Kind → Api.Route
  | .repositories => .rest .get ["search", "repositories"]
  | .code => .rest .get ["search", "code"]
  | .issues | .pullRequests => .rest .get ["search", "issues"]

def slug (repo : String × String) : String := repo.1 ++ "/" ++ repo.2

/-- Encode this as the `q` query value, never as a path or as raw URL syntax. -/
def qualifiedQuery (q : Query) : String :=
  q.query ++ (match q.kind with | .issues => " is:issue" | .pullRequests => " is:pr" | _ => "") ++
    (q.repository.map (fun repo => " repo:" ++ slug repo)).getD ""

def matchesHit (q : Query) (repo : Option String) (isPull : Bool) : Bool :=
  q.repository.all (fun expected => repo.any (fun actual => actual.toLower == (slug expected).toLower)) &&
    (match q.kind with | .issues => !isPull | .pullRequests => isPull | _ => true)

def results (q : Query) (repo : α → Option String) (isPull : α → Bool) (rows : List α) : List α :=
  (rows.filter (fun hit => matchesHit q (repo hit) (isPull hit))).take resultLimit

structure Platform (Hit : Type) (reported effective : Hit → Option String)
    (reportedPull effectivePull : Hit → Bool) : Prop where
  /-- The authenticated REST hit identifies its repository via `repository.full_name` or
      the fixed API `repository_url`, and the issue hit denotes a PR iff it includes `pull_request`. -/
  hitIdentity : ∀ hit slug, reported hit = some slug → effective hit = some slug
  hitKind : ∀ hit, reportedPull hit = effectivePull hit

end Search

inductive LoginTool where | read | apiRead | search | draft
  deriving DecidableEq

def LoginTool.alias : LoginTool → String
  | .read => AgentGithubRead.alias
  | .apiRead => "dl_github_api_read"
  | .search => Search.alias
  | .draft => "dl_github_write_draft"

def loginRequired (onDevice signedIn sessionRoute : Bool) : Bool :=
  onDevice && !signedIn && !sessionRoute

def loginRequiredCode : String := "github_login_required"

def loginRequiredMessage : String :=
  "Ask the user to sign in to GitHub in Settings → User → Connections, then ask them to retry. No GitHub operation was performed."

/-- A local, settled error receipt only. It never issues a read or a write. -/
def loginReceipt (tool : LoginTool) (needed current alreadyReported : Bool) : Option LoginTool :=
  if needed && current && !alreadyReported then some tool else none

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

def workerAdmits (owner : Owner) (request : Request) (worker : Actor)
    (live current background duplicate : Bool) (used : Nat) : Bool :=
  request.core == owner.session && worker == owner.worker && AgentMcp.WorkerNative.child request &&
    live && current && !background && !duplicate && used < maxCalls

/-- A Session binding permits repository reads without a separate grant. -/
def admits (connected : Bool) (wanted : Scope) (request : Request) (worker : Actor)
    (live current background duplicate : Bool) (used : Nat) : Bool :=
  connected && readable wanted && workerAdmits wanted.owner request worker live current background duplicate used

def Search.admits (query : Search.Query) (epoch : String) (account : Option String)
    (owner : Owner) (request : Request) (worker : Actor) (live current background duplicate : Bool) (used : Nat) : Bool :=
  account == some epoch && Search.valid query && workerAdmits owner request worker live current background duplicate used

/-- Search and repository reads share the ledger and budget, not their argument identity. -/
inductive ReadScope where
  | repository (scope : Scope)
  | search (owner : Owner) (epoch : String) (query : Search.Query)
  deriving DecidableEq

def ReadScope.owner : ReadScope → Owner
  | .repository scope => scope.owner
  | .search owner .. => owner

structure Ticket where
  scope : ReadScope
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
  apiReadNotWrite : ∀ route, Api.admits route true = true → Api.admits route false = false
  searchReadOnly : ∀ kind, Api.readOnly (Search.route kind) = true
  searchAccount : ∀ query epoch account owner request worker live current bg dup used,
    Search.admits query epoch account owner request worker live current bg dup used = true →
    account = some epoch ∧ Search.valid query = true ∧ workerAdmits owner request worker live current bg dup used = true
  searchResults : ∀ (α : Type) query repo isPull (rows : List α),
    (Search.results query repo isPull rows).length ≤ Search.resultLimit ∧
      ∀ hit ∈ Search.results query repo isPull rows, Search.matchesHit query (repo hit) (isPull hit) = true
  loginReceiptScoped : ∀ tool onDevice signedIn bound current reported result,
    loginReceipt tool (loginRequired onDevice signedIn bound) current reported = some result →
    onDevice = true ∧ signedIn = false ∧ bound = false ∧ current = true ∧
      reported = false ∧ result = tool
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
  · intro _ h; exact Api.separated h
  · intro kind; cases kind <;> rfl
  · intros
    simpa [Search.admits, Bool.and_eq_true, beq_iff_eq, and_assoc] using
      ‹Search.admits _ _ _ _ _ _ _ _ _ _ _ = true›
  · intro α q repo isPull rows
    refine ⟨by rw [Search.results, List.length_take]; omega, ?_⟩
    intro hit h
    exact (List.mem_filter.mp (List.mem_of_mem_take h)).2
  · intro tool onDevice signedIn bound current reported result h
    cases onDevice <;> cases signedIn <;> cases bound <;> cases current <;> cases reported <;>
      simp_all [loginReceipt, loginRequired]
  · intro _ _ _ _ h; exact nextPageSequential h
  · intro _ h notContents; exact validPathScoped h notContents
  · intro c wanted r w live current bg dup n h
    simpa [admits, workerAdmits, Bool.and_eq_true, beq_iff_eq, and_assoc] using h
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
