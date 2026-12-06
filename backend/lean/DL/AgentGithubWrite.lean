import DL.AgentGithubRead
import DL.AgentAutoReview

namespace DL.AgentGithubWrite

def alias : String := "github_write_draft"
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
  | api (route : AgentGithubRead.Api.Route) (payload : String)
  | clone (destination : String) (ref : Option String) (pull : Option Nat)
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

def workspaceName (name : String) : Bool :=
  Thread.fits 128 name && !name.startsWith "." && !name.endsWith "." && name.toList.all
    (fun c => c.isAlpha && c.toNat < 128 || c.isDigit || "-_.".contains c)

def cloneTarget (name : String) (ref : Option String) (pull : Option Nat) : Bool :=
  workspaceName name && ref.all (fun r => branch r && !r.startsWith "-") &&
    pull.all AgentGithubRead.boundedId && !(ref.isSome && pull.isSome)

structure ClonePlatform (Plan : Type) (started isolated published freshAtomic : Plan → Prop) : Prop where
  /-- In-process clone sends credentials only to the fixed HTTPS upload-pack routes of the
      approved repository, without redirects, inherited Git config, helpers or hooks. -/
  isolatedClone : ∀ plan, started plan → isolated plan
  /-- The staged clone is published atomically at the reviewed fresh destination, never over an existing path. -/
  freshPublication : ∀ plan, published plan → freshAtomic plan

def valid : Operation → Bool
  | .issueComment n text | .pullComment n text =>
    AgentGithubRead.boundedId n && safeText maxText text && !text.trimAscii.isEmpty
  | .createIssue title text => titleText title && safeText maxText text
  | .updateIssue n title text state => AgentGithubRead.boundedId n &&
    (title.isSome || text.isSome || state.isSome) && title.all titleText && text.all (safeText maxText)
  | .createPull head base title text _ => branch head && branch base && head != base &&
    titleText title && safeText maxText text
  | .mergePull n head _ => AgentGithubRead.boundedId n && sha head
  | .api route payload => AgentGithubRead.Api.admits route false && payload.utf8ByteSize ≤ 16384
  | .clone name ref pull => cloneTarget name ref pull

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

def admits (p : Proposal) (live interactive bound unique : Bool) : Bool :=
  live && interactive && bound && unique && p.target.core == p.request.core &&
    AgentMcp.WorkerNative.child p.request && valid p.operation

def workspaceMatches (p : Proposal) (current : Option String) : Bool :=
  match p.operation with
  | .clone .. => p.workspace.isSome && p.workspace == current
  | _ => p.workspace.isNone

inductive Status where
  | pending | rejected | issued | notSent | confirmed | unknown
  deriving DecidableEq

/-- Seek by immutable descending draft ID within the selected view. A status
    change may move that row between views, but does not move any other row. -/
def pageSize : Nat := 32

/-- Stale proposals still need a possible dismissal, but never become
    approvable merely by appearing in this view. -/
def inReviewQueue (status : Status) : Bool := status == .pending

def pageMember (reviewQueue pendingView : Bool) (before : Option Nat) (id : Nat) : Bool :=
  reviewQueue == pendingView && before.all (fun boundary => decide (id < boundary))

theorem pageExclusive {reviewQueue pendingView before id}
    (h : pageMember reviewQueue pendingView (some before) id = true) : id < before := by
  simpa using (Bool.and_eq_true_iff.mp h).2

def nextBefore (descendingMatches : List Nat) : Option Nat :=
  if pageSize < descendingMatches.length then descendingMatches[pageSize - 1]? else none

theorem nextNeedsAnotherRow {ids cursor} (h : nextBefore ids = some cursor) : pageSize < ids.length := by
  unfold nextBefore at h
  split at h <;> simp_all

theorem pageDoesNotRepeatBoundary (queued selected : Bool) (id : Nat) :
    pageMember queued selected (some id) id = false := by
  simp [pageMember]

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
  | .api .. | .clone .. => none

def resultStatus (prepared : Bool) (http : Nat) (op : Operation) (receiptMatches : Bool) : Status :=
  if !prepared then .notSent
  else if (exchange op).any (fun e => http == e.2.2) && receiptMatches then .confirmed else .unknown

theorem confirmedReceipt {prepared http op matched}
    (h : resultStatus prepared http op matched = .confirmed) :
    prepared = true ∧ (exchange op).any (fun e => http == e.2.2) = true ∧ matched = true := by
  unfold resultStatus at h
  split at h <;> simp_all [Bool.and_eq_true]

/-- OAuth App tokens use the token as the Basic username for Git over HTTPS,
    not the GitHub App installation-token scheme. -/
def oauthBasic (token : String) : String := token ++ ":x-oauth-basic"

def reject (row : Row) (reviewed : Proposal) (onDevice committed : Bool) : Row :=
  if row.status == .pending && row.proposal == reviewed && onDevice && committed then
    {row with status := .rejected}
  else row

def autoAuthorized (ownerInput active enabled unchanged : Bool) (now deadline : Nat)
    (verdict : AgentAutoReview.Advice) : Bool :=
  ownerInput && active && enabled && unchanged && now < deadline && decide (verdict = .approve)

def ownerSubmission (request : Request) : Event → Bool
  | .accept core key _ root => core == request.core && key == request.rootKey && root == .root core key
  | _ => false

theorem ownerSubmissionNotIngress (r : Request) (core : Actor) (key : Nat) (body : Body) :
    ownerSubmission r (.commitInput core key body) = false := rfl

def reviewInputs (owner : Bool) (inputs : List Body) : Option (List Body) :=
  if owner && !inputs.isEmpty && (inputs.map fun b => b.text.utf8ByteSize).sum ≤ 16384 then
    some (inputs.map fun b => {b with attachments := []})
  else none

theorem reviewDoesNotSendAttachments {owner inputs captured} (h : reviewInputs owner inputs = some captured) :
    ∀ b ∈ captured, b.attachments = [] := by
  unfold reviewInputs at h
  split at h
  · have eq := Option.some.inj h
    rw [← eq]
    intro b mem
    obtain ⟨_, _, rfl⟩ := List.mem_map.mp mem
    rfl
  · contradiction

structure ReviewAuthorization where
  ownerApproved : Bool := false
  coreApproved : Bool := false

def ReviewAuthorization.granted (a : ReviewAuthorization) : Bool := a.ownerApproved || a.coreApproved

/-- Approval is an exact, single-use, durable transition. Only this transition
     authorizes a network attempt, and there is no transition back to pending. -/
def issue (row : Row) (reviewed : Proposal) (onDevice current : Bool)
    (authorization : ReviewAuthorization) (committed : Bool) : Option Row :=
  if row.status == .pending && row.proposal == reviewed && onDevice && current && authorization.granted && committed then
    some {row with status := .issued}
  else none

def settle (row : Row) (reported : Proposal) (receipt : Status) : Row :=
  if row.status == .issued && row.proposal == reported &&
      (receipt == .notSent || receipt == .confirmed || receipt == .unknown) then
    {row with status := receipt}
  else row

def recover (row : Row) : Row := settle row row.proposal .unknown

/-- For the fixed numeric operations (not the general GitHub API adapter), within the bound numeric
    repository, GitHub interprets each fixed request as its named operation.
    GET proves the issue/PR kind before a numbered write. For a pull merge,
    GitHub checks `sha` atomically with the merge. A create-pull names two live
    branches within the repository, not an immutable snapshot of either tip. -/
structure Platform (Prepared Sent Confirmed : Proposal → Prop) : Prop where
  numericTarget : ∀ p, Prepared p → Sent p → Confirmed p → valid p.operation = true
  mergeHead : ∀ p n head method, p.operation = .mergePull n head method →
    Sent p → Confirmed p → sha head = true

structure Contract : Prop where
  cloneSourceExact : ∀ p destination ref pull current, p.operation = .clone destination ref pull →
    valid p.operation = true → workspaceMatches p current = true →
    cloneTarget destination ref pull = true ∧ p.workspace.isSome = true ∧ p.workspace = current
  apiWriteNotRead : ∀ route payload, valid (.api route payload) = true → AgentGithubRead.Api.readOnly route = false
  automaticExact : ∀ owner active enabled unchanged now deadline verdict,
    autoAuthorized owner active enabled unchanged now deadline verdict = true →
    owner = true ∧ active = true ∧ enabled = true ∧ unchanged = true ∧ now < deadline ∧ verdict = .approve
  issueExact : ∀ row reviewed onDevice current authorization committed next,
    issue row reviewed onDevice current authorization committed = some next →
    row.status = .pending ∧ row.proposal = reviewed ∧ onDevice = true ∧ current = true ∧
    (authorization.ownerApproved = true ∨ authorization.coreApproved = true) ∧
    committed = true ∧ next = {row with status := .issued}
  rejectExact : ∀ row reviewed onDevice committed,
    reject row reviewed onDevice committed ≠ row →
    row.status = .pending ∧ row.proposal = reviewed ∧ onDevice = true ∧ committed = true
  noRepeat : ∀ row reviewed onDevice current authorization committed,
    row.status ≠ .pending → issue row reviewed onDevice current authorization committed = none
  noRecoveryReplay : ∀ row reviewed onDevice current authorization committed,
    row.status = .issued → issue (recover row) reviewed onDevice current authorization committed = none
  resultScoped : ∀ row p receipt, settle row p receipt ≠ row →
    row.status = .issued ∧ row.proposal = p ∧ (receipt = .notSent ∨ receipt = .confirmed ∨ receipt = .unknown)

theorem verified : Contract where
  cloneSourceExact := by
    intro p destination ref pull current op validOp source
    rw [op] at validOp
    rw [workspaceMatches, op] at source
    exact ⟨validOp, (Bool.and_eq_true_iff.mp source).1, beq_iff_eq.mp (Bool.and_eq_true_iff.mp source).2⟩
  apiWriteNotRead := by
    intro route payload h
    have allowed := (Bool.and_eq_true_iff.mp h).1
    simpa [AgentGithubRead.Api.admits, Bool.and_eq_true] using (Bool.and_eq_true_iff.mp allowed).2
  automaticExact := by
    intros
    simpa [autoAuthorized, Bool.and_eq_true, and_assoc] using ‹autoAuthorized _ _ _ _ _ _ _ = true›
  issueExact := by
    intro row reviewed onDevice current authorization committed next h
    simp only [issue, ReviewAuthorization.granted, Bool.and_eq_true, Bool.or_eq_true, beq_iff_eq] at h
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
