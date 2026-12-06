import DL.AgentGithubRead

namespace DL.AgentGithubWrite

def alias : String := "github_write"
def cloneAlias : String := "github_clone"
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
    c.isAlpha && c.toNat < 128 || c.isDigit || "-_/.".contains c) &&
  (s.splitOn "/").all (fun p => !p.isEmpty && !p.startsWith "." && !p.endsWith ".lock")

def sha (s : String) : Bool := s.utf8ByteSize == 40 && s.toList.all
  (fun c => c.isDigit || "abcdefABCDEF".contains c)

def workspaceName (name : String) : Bool :=
  Thread.fits 128 name && !name.startsWith "." && !name.endsWith "." && name.toList.all
    (fun c => c.isAlpha && c.toNat < 128 || c.isDigit || "-_.".contains c) &&
  (match (name.splitOn ".").head!.toUpper.toList with
   | ['C','O','N'] | ['P','R','N'] | ['A','U','X'] | ['N','U','L'] => false
   | ['C','O','M',n] | ['L','P','T',n] => !n.isDigit
   | _ => true)

def cloneTarget (name : String) (ref : Option String) (pull : Option Nat) : Bool :=
  workspaceName name && ref.all (fun r => branch r && !r.startsWith "-") &&
    pull.all AgentGithubRead.boundedId && !(ref.isSome && pull.isSome)

structure ClonePlatform (Plan : Type) (started isolated published freshAtomic : Plan → Prop) : Prop where
  /-- In-process Git uses only the selected repository over HTTPS, without
      redirects, inherited Git configuration, helpers or hooks. -/
  isolatedClone : ∀ plan, started plan → isolated plan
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

def workspaceMatches (op : Operation) (captured current : Option String) : Bool :=
  match op with
  | .clone .. => captured.isSome && captured == current
  | _ => captured.isNone

/-- Dispatch comes only from a live Bash stage, after registration and
    connector binding/argument validation. No owner or model review exists. -/
def issue (op : Operation) (live bound recorded : Bool) (captured current : Option String) : Bool :=
  live && bound && recorded && valid op && workspaceMatches op captured current

inductive Status where | notSent | rejected | confirmed | unknown
  deriving DecidableEq

/-- The API adapter exposes response evidence even if the operation cannot
    be confirmed. A GraphQL response can contain both data and errors. -/
def apiResultStatus (http : Nat) (complete : Bool) : Status :=
  if 400 ≤ http ∧ http < 500 then .rejected
  else if (200 ≤ http ∧ http < 300) ∧ complete then .confirmed
  else .unknown

inductive Verb where | post | patch | put
  deriving DecidableEq

def exchange : Operation → Option (Verb × List String × Nat)
  | .issueComment n _ | .pullComment n _ => some (.post, ["issues", toString n, "comments"], 201)
  | .createIssue .. => some (.post, ["issues"], 201)
  | .updateIssue n .. => some (.patch, ["issues", toString n], 200)
  | .createPull .. => some (.post, ["pulls"], 201)
  | .mergePull n .. => some (.put, ["pulls", toString n, "merge"], 200)
  | .api .. | .clone .. => none

def resultStatus (prepared rejected : Bool) (http : Nat) (op : Operation) (receiptMatches : Bool) : Status :=
  if !prepared then .notSent
  else if rejected then .rejected
  else if (exchange op).any (fun e => http == e.2.2) && receiptMatches then .confirmed else .unknown

theorem confirmedReceipt {prepared rejected http op matched}
    (h : resultStatus prepared rejected http op matched = .confirmed) :
    prepared = true ∧ rejected = false ∧ (exchange op).any (fun e => http == e.2.2) = true ∧ matched = true := by
  cases prepared <;> cases rejected <;> simp_all [resultStatus, Bool.and_eq_true]

/-- OAuth App tokens are Basic usernames for Git over HTTPS. -/
def oauthBasic (token : String) : String := token ++ ":x-oauth-basic"

/-- The API interprets a fixed path in the resolved numeric repository as
    its named operation; merge checks the supplied head SHA atomically. -/
structure Platform (Prepared Sent Confirmed : Operation → Prop) : Prop where
  numericTarget : ∀ op, Prepared op → Sent op → Confirmed op → valid op = true
  mergeHead : ∀ n head method, Sent (.mergePull n head method) →
    Confirmed (.mergePull n head method) → sha head = true

structure Contract : Prop where
  cloneSourceExact : ∀ destination ref pull captured current,
    issue (.clone destination ref pull) true true true captured current = true →
    cloneTarget destination ref pull = true ∧ captured.isSome = true ∧ captured = current
  apiWriteNotRead : ∀ route payload, valid (.api route payload) = true → AgentGithubRead.Api.readOnly route = false
  issueExact : ∀ op live bound recorded captured current,
    issue op live bound recorded captured current = true →
    live = true ∧ bound = true ∧ recorded = true ∧ valid op = true ∧ workspaceMatches op captured current = true
  direct : ∀ op captured current, valid op = true → workspaceMatches op captured current = true →
    issue op true true true captured current = true

theorem verified : Contract where
  cloneSourceExact := by
    intros; simpa [issue, valid, workspaceMatches, Bool.and_eq_true, and_assoc] using
      ‹issue (.clone _ _ _) true true true _ _ = true›
  apiWriteNotRead := by
    intro route payload h
    have allowed := (Bool.and_eq_true_iff.mp h).1
    simpa [AgentGithubRead.Api.admits, Bool.and_eq_true] using (Bool.and_eq_true_iff.mp allowed).2
  issueExact := by intros; simpa [issue, Bool.and_eq_true, and_assoc] using ‹issue _ _ _ _ _ _ = true›
  direct := by intros; simp_all [issue]

end DL.AgentGithubWrite
