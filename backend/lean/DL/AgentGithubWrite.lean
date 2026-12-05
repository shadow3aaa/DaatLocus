import DL.AgentGithubRead

namespace DL.AgentGithubWrite

def alias : String := "dl_github_write_draft"
def maxCalls : Nat := 4
def maxPending : Nat := 16
def maxText : Nat := 4096
def maxTitle : Nat := 256
def maxBranch : Nat := 240

inductive IssueState where | open_ | closed
  deriving DecidableEq

inductive MergeMethod where | merge | squash | rebase
  deriving DecidableEq

inductive Operation where
  | issueComment (number : Nat) (body : String)
  | pullComment (number : Nat) (body : String)
  | createIssue (title body : String)
  | updateIssue (number : Nat) (title body : Option String) (state : Option IssueState)
  | createPull (head base title body : String) (draft : Bool)
  | mergePull (number : Nat) (headSha : String) (method : MergeMethod)
  | pushBranch (branch commit : String)
  deriving DecidableEq

def safeText (limit : Nat) (s : String) : Bool :=
  s.utf8ByteSize ≤ limit && s.toList.all fun c =>
    (32 ≤ c.toNat && c.toNat != 127 && !(0x202A ≤ c.toNat && c.toNat ≤ 0x202E) &&
      !(0x2066 ≤ c.toNat && c.toNat ≤ 0x2069)) || c == '\t' || c == '\r' || c == '\n'

def titleText (s : String) : Bool := safeText maxTitle s && !s.trimAscii.isEmpty &&
  s.toList.all (fun c => c.toNat ≥ 32)

def branch (s : String) : Bool := Thread.fits maxBranch s && s != "@" &&
  (s.splitOn "..").length == 1 && !s.endsWith "." && s.toList.all (fun c =>
    c.isAlpha && c.toNat < 128 || c.isDigit || "-_/ .".contains c && c != ' ') &&
  (s.splitOn "/").all (fun p => !p.isEmpty && !p.startsWith "." && !p.endsWith ".lock")

def sha (s : String) : Bool := s.utf8ByteSize == 40 && s.toList.all
  (fun c => c.isDigit || "abcdefABCDEF".contains c)

def valid : Operation → Bool
  | .issueComment n text | .pullComment n text =>
    AgentGithubRead.boundedId n && safeText maxText text && !text.trimAscii.isEmpty
  | .createIssue title text => titleText title && safeText maxText text
  | .updateIssue n title text state => AgentGithubRead.boundedId n &&
    (title.isSome || text.isSome || state.isSome) && title.all titleText && text.all (safeText maxText)
  | .createPull head base title text _ => branch head && branch base && head != base &&
    titleText title && safeText maxText text
  | .mergePull n head _ => AgentGithubRead.boundedId n && sha head
  | .pushBranch ref commit => branch ref && sha commit

structure Target where
  core : Actor
  connection : Nat
  instanceId : Nat
  repository : Nat
  routeEpoch : String
  deriving DecidableEq

structure Proposal where
  target : Target
  request : Request
  worker : Actor
  operation : Operation
  workspace : Option String := none
  deriving DecidableEq

def admits (p : Proposal) (live interactive bound unique : Bool) (used pending : Nat) : Bool :=
  live && interactive && bound && unique && p.target.core == p.request.core &&
    AgentMcp.WorkerNative.child p.request && valid p.operation && used < maxCalls && pending < maxPending

def pushSource (p : Proposal) (current : Option String) : Bool :=
  match p.operation with
  | .pushBranch .. => p.workspace.isSome && p.workspace == current
  | _ => p.workspace.isNone

inductive Status where
  | pending | rejected | issued | notSent | confirmed | unknown
  deriving DecidableEq

structure Row where
  proposal : Proposal
  status : Status
  deriving DecidableEq

def available (onDevice live sameRoute currentRequest : Bool) : Bool :=
  onDevice && live && sameRoute && currentRequest

/-- A named OAuth draft keeps its reviewed slug and the captured sign-in.
    After approval the authenticated resolver must cross-check the canonical
    name; the ensuing write uses that numeric identity, not a redirect. -/
def accountApproval (reviewed saved : String) (currentAccount : Bool) : Bool :=
  reviewed == saved && currentAccount

theorem accountApprovalExact {reviewed saved current} (h : accountApproval reviewed saved current = true) :
    reviewed = saved ∧ current = true := by simpa [accountApproval] using h

inductive Verb where | post | patch | put
  deriving DecidableEq

def exchange : Operation → Option (Verb × List String × Nat)
  | .issueComment n _ | .pullComment n _ => some (.post, ["issues", toString n, "comments"], 201)
  | .createIssue .. => some (.post, ["issues"], 201)
  | .updateIssue n .. => some (.patch, ["issues", toString n], 200)
  | .createPull .. => some (.post, ["pulls"], 201)
  | .mergePull n .. => some (.put, ["pulls", toString n, "merge"], 200)
  | .pushBranch .. => none

def resultStatus (prepared : Bool) (http : Nat) (op : Operation) (receiptMatches : Bool) : Status :=
  if !prepared then .notSent
  else if (exchange op).any (fun e => http == e.2.2) && receiptMatches then .confirmed else .unknown

theorem confirmedReceipt {prepared http op matched}
    (h : resultStatus prepared http op matched = .confirmed) :
    prepared = true ∧ (exchange op).any (fun e => http == e.2.2) = true ∧ matched = true := by
  unfold resultStatus at h
  split at h <;> simp_all [Bool.and_eq_true]

structure PushPlan where
  branch : String
  commit : String
  refspec : String
  force : Bool := false
  deriving DecidableEq

def pushPlan (p : Proposal) (current : Option String) : Option PushPlan := do
  let .pushBranch ref commit := p.operation | none
  if pushSource p current && valid p.operation then
    some ⟨ref, commit, commit ++ ":refs/heads/" ++ ref, false⟩
  else none

def pushResult (prepared alreadyAtCommit receivedOk oneMatchingRef : Bool) : Status :=
  if !prepared then .notSent
  else if alreadyAtCommit || (receivedOk && oneMatchingRef) then .confirmed else .unknown

theorem pushPlanExact {p current out} (h : pushPlan p current = some out) :
    ∃ ref commit, p.operation = .pushBranch ref commit ∧
      out = ⟨ref, commit, commit ++ ":refs/heads/" ++ ref, false⟩ ∧
      p.workspace = current := by
  cases hOp : p.operation <;> simp [pushPlan, pushSource, hOp] at h
  exact ⟨_, _, rfl, h.2.symm, h.1.1.2⟩

def maxPackBytes : Nat := 64 * 1024 * 1024

/-- OAuth App tokens use the token as the Basic username for Git over HTTPS,
    not the GitHub App installation-token scheme. -/
def oauthBasic (token : String) : String := token ++ ":x-oauth-basic"

/-- The one command in a v0 receive-pack exchange names the exact observed
    old commit (or zero to create the branch). A server checks it atomically. -/
def updateCommand (old : String) (p : PushPlan) : String :=
  old ++ " " ++ p.commit ++ " refs/heads/" ++ p.branch

def acceptsPush (ref : String) (status : List String) : Bool :=
  status == ["unpack ok", "ok refs/heads/" ++ ref]

/-- Separate external Git assumptions from REST numeric endpoints. Trusted
    local Git prepares just the pack and verifies ancestry. It gets neither
    a GitHub credential nor a network destination. GitHub.com maps the verified
    owner/name to the numeric repository throughout the authorized exchange.
    The v0 smart-HTTP report-status confirms the single compare-and-swap branch
    update; a GitHub rejected/stale old object cannot be reported as confirmed.
    These are platform assumptions, not properties of Lean I/O. -/
structure GitPlatform (Anchor : Target → String → Prop)
    (PushEffect : Target → String → String → Prop)
    (Exchange : PushPlan → String → Prop) : Prop where
  exactRef : ∀ target slug plan,
    Anchor target slug → Exchange plan slug → plan.force = false →
    PushEffect target plan.branch plan.commit

/-- Nontrivial local boundary: the installed Git can import a commit from a
    canonical checkout path (including Windows verbatim paths) into a fresh
    bare repository, and its v0 advertise/receive-pack accepts a single exact
    old/new/ref command plus the pack. A stale old object cannot receive the
    same positive `report-status` as a valid update. Authentication and GitHub
    routing are separate from this local protocol compatibility premise. -/
structure LocalGitPlatform (Packable : String → String → Prop)
    (Reported : String → String → String → List String → Prop) : Prop where
  canonicalCheckout : ∀ path commit, sha commit = true → Packable path commit →
    ∃ report, Reported path commit "valid" report
  staleRejected : ∀ path commit ref report, Reported path commit "stale" report →
    acceptsPush ref report = false

def reject (row : Row) (reviewed : Proposal) (onDevice committed : Bool) : Row :=
  if row.status == .pending && row.proposal == reviewed && onDevice && committed then
    {row with status := .rejected}
  else row

/-- Approval is an exact, single-use, durable transition. Only this transition
    authorizes a network attempt, and there is no transition back to pending. -/
def issue (row : Row) (reviewed : Proposal) (onDevice current explicit committed : Bool) : Option Row :=
  if row.status == .pending && row.proposal == reviewed && onDevice && current && explicit && committed then
    some {row with status := .issued}
  else none

def settle (row : Row) (reported : Proposal) (receipt : Status) : Row :=
  if row.status == .issued && row.proposal == reported &&
      (receipt == .notSent || receipt == .confirmed || receipt == .unknown) then
    {row with status := receipt}
  else row

def recover (row : Row) : Row := settle row row.proposal .unknown

/-- No CLI, raw HTTP tool, or response-selected route. Within the bound numeric
    repository, GitHub interprets each fixed request as its named operation.
    GET proves the issue/PR kind before a numbered write. For a pull merge,
    GitHub checks `sha` atomically with the merge. A create-pull names two live
    branches within the repository, not an immutable snapshot of either tip. -/
structure Platform (Prepared Sent Confirmed : Proposal → Prop) : Prop where
  numericTarget : ∀ p, Prepared p → Sent p → Confirmed p → valid p.operation = true
  mergeHead : ∀ p n head method, p.operation = .mergePull n head method →
    Sent p → Confirmed p → sha head = true

structure Contract : Prop where
  pushExact : ∀ p current out, pushPlan p current = some out →
    ∃ ref commit, p.operation = .pushBranch ref commit ∧
      out = ⟨ref, commit, commit ++ ":refs/heads/" ++ ref, false⟩ ∧ p.workspace = current
  issueExact : ∀ row reviewed onDevice current explicit committed next,
    issue row reviewed onDevice current explicit committed = some next →
    row.status = .pending ∧ row.proposal = reviewed ∧ onDevice = true ∧ current = true ∧
    explicit = true ∧ committed = true ∧ next = {row with status := .issued}
  rejectExact : ∀ row reviewed onDevice committed,
    reject row reviewed onDevice committed ≠ row →
    row.status = .pending ∧ row.proposal = reviewed ∧ onDevice = true ∧ committed = true
  noRepeat : ∀ row reviewed onDevice current explicit committed,
    row.status ≠ .pending → issue row reviewed onDevice current explicit committed = none
  noRecoveryReplay : ∀ row reviewed onDevice current explicit committed,
    row.status = .issued → issue (recover row) reviewed onDevice current explicit committed = none
  resultScoped : ∀ row p receipt, settle row p receipt ≠ row →
    row.status = .issued ∧ row.proposal = p ∧ (receipt = .notSent ∨ receipt = .confirmed ∨ receipt = .unknown)

theorem verified : Contract where
  pushExact := by intro _ _ _ h; exact pushPlanExact h
  issueExact := by
    intro row reviewed onDevice current explicit committed next h
    simp only [issue, Bool.and_eq_true, beq_iff_eq] at h
    split at h <;> grind
  rejectExact := by
    intro row reviewed onDevice committed h
    simp only [reject, Bool.and_eq_true, beq_iff_eq] at h
    split at h <;> grind
  noRepeat := by intros; simp_all [issue]
  noRecoveryReplay := by intros; simp_all [recover, settle, issue]
  resultScoped := by
    intro row reviewed receipt h
    simp only [settle, Bool.and_eq_true, Bool.or_eq_true, beq_iff_eq] at h
    split at h <;> grind

end DL.AgentGithubWrite
