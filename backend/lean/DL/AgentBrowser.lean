import DL.Runtime
import DL.Native
import DL.Thread

namespace DL.AgentBrowser

/-!
# Built-in Native Browser & Agent AX Contract

Formal kernel specification for the native `browser` tool (`resourceId = 2`):
1. Tool surface, Worker-only authorization, and default-deny URL security policy.
2. Per-session tab isolation, epoch-fenced `ref=eN` interaction, human takeover
   mutation blocking, and Owner focus/selection preservation.
3. AX observation budgeting (viewport-first deterministic truncation), sensitive
   value redaction, and bounded scroll progress telemetry.
4. Two-phase durable Issue/Settle ledger, crash non-replay (`resume true false = .unknown`),
   and explicit UI WebView bridge `PlatformAssumptions`.
-/

/-! ## 1. Tool Surface & URL Security Policy -/

def alias : String := "browser"

/-- Distinct device resource identifier (`0` = note, `1` = terminal, `2` = browser). -/
def resourceId : Nat := 2

theorem resourceIdDistinct : resourceId ≠ 0 ∧ resourceId ≠ 1 := by
  decide

def isWorkerRequest : Request → Bool
  | .root _ _ => false
  | .child _ _ => true

/-- Core delegates browser tasks to Workers; only active child requests are authorized. -/
def workerAuthorized (isChild active : Bool) : Bool :=
  isChild && active

theorem routerNeverAuthorized : ∀ active, workerAuthorized false active = false :=
  fun _ => rfl

/-- Unicode C0 control characters (including NUL, CR, LF, TAB), DEL, and C1 controls. -/
def isControlOrNul (c : Char) : Bool :=
  c.toNat ≤ 0x1f || (0x7f ≤ c.toNat && c.toNat ≤ 0x9f)

def hasControlOrNul (s : String) : Bool :=
  s.toList.any isControlOrNul

def dropLeadingSpaces : List Char → List Char
  | [] => []
  | c :: cs => if c == ' ' then dropLeadingSpaces cs else c :: cs

def dropTrailingSpaces : List Char → List Char
  | [] => []
  | c :: cs =>
    match dropTrailingSpaces cs with
    | [] => if c == ' ' then [] else [c]
    | rest => c :: rest

def trimSpaces (cs : List Char) : List Char :=
  dropTrailingSpaces (dropLeadingSpaces cs)

def isAuthorityDelimiter (c : Char) : Bool :=
  c == '/' || c == '?' || c == '#'

def takeAuthority : List Char → List Char
  | [] => []
  | c :: cs => if isAuthorityDelimiter c then [] else c :: takeAuthority cs

/-- Non-empty host[:port] authority with no embedded `user:pass@` userinfo,
    backslash authority confusion, spaces, leading empty port, or control bytes. -/
def validAuthority : List Char → Bool
  | [] => false
  | first :: rest =>
    first != ':' &&
    (first :: rest).all (fun c => c != '@' && c != '\\' && c != ' ' && !isControlOrNul c)

def stripHttpRest : List Char → Option (List Char)
  | ':' :: '/' :: '/' :: rest => some rest
  | s :: ':' :: '/' :: '/' :: rest => if s.toLower == 's' then some rest else none
  | _ => none

def stripHttpScheme : List Char → Option (List Char)
  | h :: t1 :: t2 :: p :: tail =>
    if h.toLower == 'h' && t1.toLower == 't' && t2.toLower == 't' && p.toLower == 'p' then
      stripHttpRest tail
    else none
  | _ => none

def aboutBlankChars : List Char :=
  ['a', 'b', 'o', 'u', 't', ':', 'b', 'l', 'a', 'n', 'k']

def allowedUrlChars (cs : List Char) : Bool :=
  if cs.any isControlOrNul then false
  else
    let trimmed := trimSpaces cs
    if trimmed.map Char.toLower == aboutBlankChars then true
    else match stripHttpScheme trimmed with
      | some rest => validAuthority (takeAuthority rest)
      | none => false

/-- Admits `about:blank` or trimmed non-empty `http://...` / `https://...` URLs
    without control characters / NULs or embedded `user:pass@` authority before host. -/
def allowedUrl (url : String) : Bool :=
  allowedUrlChars url.toList

def normalizeUrl (url : String) : Option String :=
  if allowedUrl url then some (String.ofList (trimSpaces url.toList)) else none

def hasUnsafeSchemePrefix (url : String) : Bool :=
  let lower := (trimSpaces url.toList).map Char.toLower
  ['j', 'a', 'v', 'a', 's', 'c', 'r', 'i', 'p', 't', ':'].isPrefixOf lower ||
  ['f', 'i', 'l', 'e', ':'].isPrefixOf lower ||
  ['d', 'a', 't', 'a', ':'].isPrefixOf lower ||
  ['v', 'b', 's', 'c', 'r', 'i', 'p', 't', ':'].isPrefixOf lower

private theorem trimSpaces_head_nonSpace {c : Char} (h : c ≠ ' ') (cs : List Char) :
    ∃ tail, trimSpaces (c :: cs) = c :: tail := by
  have hLead : dropLeadingSpaces (c :: cs) = c :: cs := by
    simp [dropLeadingSpaces, h]
  unfold trimSpaces
  rw [hLead]
  unfold dropTrailingSpaces
  cases dropTrailingSpaces cs with
  | nil =>
    have hne : (c == ' ') = false := beq_eq_false_iff_ne.mpr h
    simp [hne]
  | cons r rs =>
    exact ⟨r :: rs, rfl⟩

private theorem dropTrailingSpaces_nonempty_of_append_nonSpace {c : Char} (h : c ≠ ' ')
    (xs ys : List Char) :
    dropTrailingSpaces (xs ++ (c :: ys)) = xs ++ (c :: dropTrailingSpaces ys) := by
  induction xs with
  | nil =>
    simp only [List.nil_append, dropTrailingSpaces]
    cases dropTrailingSpaces ys with
    | nil =>
      have hne : (c == ' ') = false := beq_eq_false_iff_ne.mpr h
      simp [hne]
    | cons r rs =>
      rfl
  | cons x xs ih =>
    simp only [List.cons_append, dropTrailingSpaces, ih]
    cases xs with
    | nil => rfl
    | cons x2 xs2 => rfl

private theorem rejected_of_trimmed_head {cs : List Char} {c : Char} {tail : List Char}
    (hTrim : trimSpaces cs = c :: tail)
    (notA : c.toLower ≠ 'a') (notH : c.toLower ≠ 'h') :
    allowedUrlChars cs = false := by
  unfold allowedUrlChars
  cases cs.any isControlOrNul with
  | true => rfl
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte, hTrim, List.map_cons]
    have hNotAbout : ((c.toLower :: tail.map Char.toLower) == aboutBlankChars) = false := by
      apply beq_eq_false_iff_ne.mpr
      intro hEq
      have hHead : c.toLower = 'a' := by
        injection hEq
      exact notA hHead
    rw [hNotAbout]
    simp only [Bool.false_eq_true, ↓reduceIte]
    unfold stripHttpScheme
    cases tail with
    | nil => rfl
    | cons t1 rest1 =>
      cases rest1 with
      | nil => rfl
      | cons t2 rest2 =>
        cases rest2 with
        | nil => rfl
        | cons p rest3 =>
          have hNotH : (c.toLower == 'h') = false := beq_eq_false_iff_ne.mpr notH
          simp [hNotH]

private theorem isPrefixOf_head_eq {c : Char} {pat xs : List Char}
    (h : (c :: pat).isPrefixOf xs = true) :
    ∃ y ys, xs = y :: ys ∧ y = c := by
  cases xs with
  | nil => simp [List.isPrefixOf] at h
  | cons y ys =>
    simp [List.isPrefixOf, Bool.and_eq_true, beq_iff_eq] at h
    exact ⟨y, ys, rfl, h.1.symm⟩

theorem rejectsUnsafePrefix (url : String) (h : hasUnsafeSchemePrefix url = true) :
    allowedUrl url = false := by
  unfold hasUnsafeSchemePrefix at h
  simp only [Bool.or_eq_true] at h
  have hBad : ∃ c tail, trimSpaces url.toList = c :: tail ∧ c.toLower ≠ 'a' ∧ c.toLower ≠ 'h' := by
    rcases h with ((hJs | hFile) | hData) | hVb
    · obtain ⟨_, _, hEq, hCh⟩ := isPrefixOf_head_eq hJs
      cases hTrim : trimSpaces url.toList with
      | nil => simp [hTrim] at hEq
      | cons c tail =>
        simp [hTrim] at hEq
        exact ⟨c, tail, rfl, by rw [hEq.1, hCh]; decide, by rw [hEq.1, hCh]; decide⟩
    · obtain ⟨_, _, hEq, hCh⟩ := isPrefixOf_head_eq hFile
      cases hTrim : trimSpaces url.toList with
      | nil => simp [hTrim] at hEq
      | cons c tail =>
        simp [hTrim] at hEq
        exact ⟨c, tail, rfl, by rw [hEq.1, hCh]; decide, by rw [hEq.1, hCh]; decide⟩
    · obtain ⟨_, _, hEq, hCh⟩ := isPrefixOf_head_eq hData
      cases hTrim : trimSpaces url.toList with
      | nil => simp [hTrim] at hEq
      | cons c tail =>
        simp [hTrim] at hEq
        exact ⟨c, tail, rfl, by rw [hEq.1, hCh]; decide, by rw [hEq.1, hCh]; decide⟩
    · obtain ⟨_, _, hEq, hCh⟩ := isPrefixOf_head_eq hVb
      cases hTrim : trimSpaces url.toList with
      | nil => simp [hTrim] at hEq
      | cons c tail =>
        simp [hTrim] at hEq
        exact ⟨c, tail, rfl, by rw [hEq.1, hCh]; decide, by rw [hEq.1, hCh]; decide⟩
  obtain ⟨c, tail, hTrim, notA, notH⟩ := hBad
  exact rejected_of_trimmed_head hTrim notA notH

private theorem takeAuthority_append_no_delim :
    ∀ (xs ys : List Char),
      xs.all (fun c => !isAuthorityDelimiter c) = true →
      takeAuthority (xs ++ ys) = xs ++ takeAuthority ys
  | [], ys, _ => rfl
  | x :: xs, ys, h => by
    simp only [List.all_cons, Bool.and_eq_true, Bool.not_eq_true'] at h
    simp [takeAuthority, h.1, takeAuthority_append_no_delim xs ys h.2]

private theorem validAuthority_false_of_mem_at {auth : List Char} (hMem : '@' ∈ auth) :
    validAuthority auth = false := by
  cases auth with
  | nil => rfl
  | cons first rest =>
    unfold validAuthority
    have hAll : ((first :: rest).all (fun c => c != '@' && c != '\\' && c != ' ' && !isControlOrNul c)) = false := by
      apply Bool.eq_false_iff.mpr
      intro hTrue
      have hAt := List.all_eq_true.mp hTrue '@' hMem
      simp at hAt
    simp [hAll]

theorem rejectsEmbeddedCredentials (scheme creds hostRest : String)
    (hScheme : scheme = "http://" ∨ scheme = "https://")
    (hCreds : creds.toList.all (fun c => !isAuthorityDelimiter c) = true) :
    allowedUrl (scheme ++ creds ++ "@" ++ hostRest) = false := by
  unfold allowedUrl allowedUrlChars
  cases ((scheme ++ creds ++ "@" ++ hostRest).toList.any isControlOrNul) with
  | true => rfl
  | false =>
    simp only [Bool.false_eq_true, ↓reduceIte]
    rcases hScheme with rfl | rfl
    · have hList : ("http://" ++ creds ++ "@" ++ hostRest).toList =
          (['h', 't', 't', 'p', ':', '/', '/'] ++ creds.toList) ++ ('@' :: hostRest.toList) := by
        simp [String.toList_append, List.append_assoc]
      rw [hList]
      have hLead : dropLeadingSpaces ((['h', 't', 't', 'p', ':', '/', '/'] ++ creds.toList) ++ ('@' :: hostRest.toList)) =
          (['h', 't', 't', 'p', ':', '/', '/'] ++ creds.toList) ++ ('@' :: hostRest.toList) := by
        rfl
      have hTrim : trimSpaces ((['h', 't', 't', 'p', ':', '/', '/'] ++ creds.toList) ++ ('@' :: hostRest.toList)) =
          ['h', 't', 't', 'p', ':', '/', '/'] ++ (creds.toList ++ ('@' :: dropTrailingSpaces hostRest.toList)) := by
        unfold trimSpaces
        rw [hLead, dropTrailingSpaces_nonempty_of_append_nonSpace (by decide : '@' ≠ ' ')]
        simp
      rw [hTrim]
      have hNotAbout : ((['h', 't', 't', 'p', ':', '/', '/'] ++ (creds.toList ++ ('@' :: dropTrailingSpaces hostRest.toList))).map Char.toLower == aboutBlankChars) = false := by
        apply beq_eq_false_iff_ne.mpr
        intro hEq
        simp [aboutBlankChars] at hEq
      rw [hNotAbout]
      simp only [Bool.false_eq_true, ↓reduceIte]
      have hStrip : stripHttpScheme (['h', 't', 't', 'p', ':', '/', '/'] ++ (creds.toList ++ ('@' :: dropTrailingSpaces hostRest.toList))) =
          some (creds.toList ++ ('@' :: dropTrailingSpaces hostRest.toList)) := rfl
      rw [hStrip]
      dsimp only
      rw [takeAuthority_append_no_delim creds.toList ('@' :: dropTrailingSpaces hostRest.toList) hCreds]
      have hAt : takeAuthority ('@' :: dropTrailingSpaces hostRest.toList) =
          '@' :: takeAuthority (dropTrailingSpaces hostRest.toList) := rfl
      rw [hAt]
      apply validAuthority_false_of_mem_at
      exact List.mem_append_right _ (List.Mem.head _)
    · have hList : ("https://" ++ creds ++ "@" ++ hostRest).toList =
          (['h', 't', 't', 'p', 's', ':', '/', '/'] ++ creds.toList) ++ ('@' :: hostRest.toList) := by
        simp [String.toList_append, List.append_assoc]
      rw [hList]
      have hLead : dropLeadingSpaces ((['h', 't', 't', 'p', 's', ':', '/', '/'] ++ creds.toList) ++ ('@' :: hostRest.toList)) =
          (['h', 't', 't', 'p', 's', ':', '/', '/'] ++ creds.toList) ++ ('@' :: hostRest.toList) := by
        rfl
      have hTrim : trimSpaces ((['h', 't', 't', 'p', 's', ':', '/', '/'] ++ creds.toList) ++ ('@' :: hostRest.toList)) =
          ['h', 't', 't', 'p', 's', ':', '/', '/'] ++ (creds.toList ++ ('@' :: dropTrailingSpaces hostRest.toList)) := by
        unfold trimSpaces
        rw [hLead, dropTrailingSpaces_nonempty_of_append_nonSpace (by decide : '@' ≠ ' ')]
        simp
      rw [hTrim]
      have hNotAbout : ((['h', 't', 't', 'p', 's', ':', '/', '/'] ++ (creds.toList ++ ('@' :: dropTrailingSpaces hostRest.toList))).map Char.toLower == aboutBlankChars) = false := by
        apply beq_eq_false_iff_ne.mpr
        intro hEq
        simp [aboutBlankChars] at hEq
      rw [hNotAbout]
      simp only [Bool.false_eq_true, ↓reduceIte]
      have hStrip : stripHttpScheme (['h', 't', 't', 'p', 's', ':', '/', '/'] ++ (creds.toList ++ ('@' :: dropTrailingSpaces hostRest.toList))) =
          some (creds.toList ++ ('@' :: dropTrailingSpaces hostRest.toList)) := rfl
      rw [hStrip]
      dsimp only
      rw [takeAuthority_append_no_delim creds.toList ('@' :: dropTrailingSpaces hostRest.toList) hCreds]
      have hAt : takeAuthority ('@' :: dropTrailingSpaces hostRest.toList) =
          '@' :: takeAuthority (dropTrailingSpaces hostRest.toList) := rfl
      rw [hAt]
      apply validAuthority_false_of_mem_at
      exact List.mem_append_right _ (List.Mem.head _)

theorem rejectsUnsafeSchemes :
    allowedUrl "" = false ∧
    allowedUrl "   " = false ∧
    allowedUrl "http://" = false ∧
    allowedUrl "https://" = false ∧
    (∀ suffix, allowedUrl ("javascript:" ++ suffix) = false) ∧
    (∀ suffix, allowedUrl ("file:" ++ suffix) = false) ∧
    (∀ suffix, allowedUrl ("data:" ++ suffix) = false) ∧
    (∀ url, hasUnsafeSchemePrefix url = true → allowedUrl url = false) ∧
    (∀ url, hasControlOrNul url = true → allowedUrl url = false) ∧
    (∀ scheme creds hostRest,
      (scheme = "http://" ∨ scheme = "https://") →
      creds.toList.all (fun c => !isAuthorityDelimiter c) = true →
      allowedUrl (scheme ++ creds ++ "@" ++ hostRest) = false) := by
  refine ⟨by decide, by decide, by decide, by decide, ?_, ?_, ?_, rejectsUnsafePrefix, ?_, rejectsEmbeddedCredentials⟩
  · intro suffix
    have hList : ("javascript:" ++ suffix).toList = 'j' :: ("avascript:".toList ++ suffix.toList) := by
      simp [String.toList_append]
    obtain ⟨tail, hTrim⟩ := trimSpaces_head_nonSpace (by decide : 'j' ≠ ' ') ("avascript:".toList ++ suffix.toList)
    unfold allowedUrl
    rw [hList]
    exact rejected_of_trimmed_head hTrim (by decide) (by decide)
  · intro suffix
    have hList : ("file:" ++ suffix).toList = 'f' :: ("ile:".toList ++ suffix.toList) := by
      simp [String.toList_append]
    obtain ⟨tail, hTrim⟩ := trimSpaces_head_nonSpace (by decide : 'f' ≠ ' ') ("ile:".toList ++ suffix.toList)
    unfold allowedUrl
    rw [hList]
    exact rejected_of_trimmed_head hTrim (by decide) (by decide)
  · intro suffix
    have hList : ("data:" ++ suffix).toList = 'd' :: ("ata:".toList ++ suffix.toList) := by
      simp [String.toList_append]
    obtain ⟨tail, hTrim⟩ := trimSpaces_head_nonSpace (by decide : 'd' ≠ ' ') ("ata:".toList ++ suffix.toList)
    unfold allowedUrl
    rw [hList]
    exact rejected_of_trimmed_head hTrim (by decide) (by decide)
  · intro url hCtrl
    unfold allowedUrl allowedUrlChars hasControlOrNul at *
    simp [hCtrl]

theorem admitsSafeUrls :
    allowedUrl "about:blank" = true ∧
    allowedUrl "  about:blank  " = true ∧
    allowedUrl "http://example.com" = true ∧
    allowedUrl "https://example.com/path?q=1" = true := by
  decide

/-! ## 2. Tab Model, Human-Agent Shared Control & Focus Isolation -/

abbrev TabId := Nat
abbrev SnapshotEpoch := Nat

structure TabState where
  id : TabId
  session : Actor
  url : String
  title : String
  loading : Bool
  canGoBack : Bool
  canGoForward : Bool
  snapshotEpoch : SnapshotEpoch
  humanTakeover : Bool
  agentBusy : Bool
  deriving DecidableEq

structure BrowserWorkspace where
  tabs : List TabState := []
  ownerSelectedTab : Option TabId := none
  ownerFocused : Bool := false
  deriving DecidableEq

inductive Action where
  | openUrl (url : String) (newTab : Bool)
  | snapshot (tab : Option TabId)
  | click (tab : TabId) (epoch : SnapshotEpoch) (ref : Nat)
  | fill (tab : TabId) (epoch : SnapshotEpoch) (ref : Nat) (text : String) (submit : Bool)
  | press (tab : TabId) (key : String)
  | scroll (tab : TabId) (dy : Int) (ref : Option Nat)
  | navigateHistory (tab : TabId) (back : Bool)
  | reload (tab : TabId)
  | closeTab (tab : TabId)
  | evaluate (tab : TabId) (script : String)
  deriving DecidableEq

def Action.targetTab? : Action → Option TabId
  | .openUrl _ _ => none
  | .snapshot tab => tab
  | .click tab _ _
  | .fill tab _ _ _ _
  | .press tab _
  | .scroll tab _ _
  | .navigateHistory tab _
  | .reload tab
  | .closeTab tab
  | .evaluate tab _ => some tab

/-- Mutating actions on an existing tab that must pause/refuse while `humanTakeover = true`. -/
def Action.isMutating : Action → Bool
  | .snapshot _ => false
  | .openUrl _ true => false
  | .openUrl _ false
  | .click _ _ _
  | .fill _ _ _ _ _
  | .press _ _
  | .scroll _ _ _
  | .navigateHistory _ _
  | .reload _
  | .closeTab _
  | .evaluate _ _ => true

inductive RefusalReason where
  | unsafeUrl
  | tabNotFound
  | crossSession
  | humanTakeover
  | staleSnapshotEpoch
  | invalidRef
  deriving DecidableEq

inductive AdmittedPlan where
  | openNewTab (session : Actor) (normalizedUrl : String)
  | actOnTab (tab : TabId) (action : Action)
  deriving DecidableEq

inductive Verdict where
  | admitted (plan : AdmittedPlan)
  | refused (reason : RefusalReason)
  deriving DecidableEq

def Verdict.executed : Verdict → Bool
  | .admitted _ => true
  | .refused _ => false

def Verdict.pausedByTakeover : Verdict → Bool
  | .refused .humanTakeover => true
  | _ => false

def findTab (ws : BrowserWorkspace) (tabId : TabId) : Option TabState :=
  ws.tabs.find? (fun t => t.id == tabId)

def defaultSessionTab (callerSession : Actor) (ws : BrowserWorkspace) : Option TabState :=
  ws.tabs.reverse.find? (fun t => t.session == callerSession)

def highestTabId : List TabState → Nat
  | [] => 0
  | t :: ts => max t.id (highestTabId ts)

def nextTabId (ws : BrowserWorkspace) : TabId :=
  highestTabId ws.tabs + 1

def admitOnTab (callerSession : Actor) (tab : TabState) (act : Action) : Verdict :=
  if tab.session != callerSession then
    .refused .crossSession
  else
    match act with
    | .snapshot _ =>
      .admitted (.actOnTab tab.id act)
    | .openUrl url _ =>
      if !allowedUrl url then .refused .unsafeUrl
      else if tab.humanTakeover then .refused .humanTakeover
      else .admitted (.actOnTab tab.id act)
    | .click _ epoch ref | .fill _ epoch ref _ _ =>
      if tab.humanTakeover then .refused .humanTakeover
      else if epoch != tab.snapshotEpoch then .refused .staleSnapshotEpoch
      else if ref == 0 then .refused .invalidRef
      else .admitted (.actOnTab tab.id act)
    | .scroll _ _ (some ref) =>
      if tab.humanTakeover then .refused .humanTakeover
      else if ref == 0 then .refused .invalidRef
      else .admitted (.actOnTab tab.id act)
    | .scroll _ _ none
    | .press _ _
    | .navigateHistory _ _
    | .reload _
    | .closeTab _
    | .evaluate _ _ =>
      if tab.humanTakeover then .refused .humanTakeover
      else .admitted (.actOnTab tab.id act)

def admitAction (callerSession : Actor) (ws : BrowserWorkspace) (act : Action) : Verdict :=
  match act with
  | .openUrl url true =>
    if !allowedUrl url then .refused .unsafeUrl
    else .admitted (.openNewTab callerSession (String.ofList (trimSpaces url.toList)))
  | .openUrl url false =>
    if !allowedUrl url then .refused .unsafeUrl
    else match defaultSessionTab callerSession ws with
      | none => .admitted (.openNewTab callerSession (String.ofList (trimSpaces url.toList)))
      | some tab => admitOnTab callerSession tab act
  | .snapshot none =>
    match defaultSessionTab callerSession ws with
    | none => .refused .tabNotFound
    | some tab => admitOnTab callerSession tab act
  | .snapshot (some tabId)
  | .click tabId _ _
  | .fill tabId _ _ _ _
  | .press tabId _
  | .scroll tabId _ _
  | .navigateHistory tabId _
  | .reload tabId
  | .closeTab tabId
  | .evaluate tabId _ =>
    match findTab ws tabId with
    | none => .refused .tabNotFound
    | some tab => admitOnTab callerSession tab act

theorem crossSessionDenied (callerSession : Actor) (ws : BrowserWorkspace)
    (act : Action) (tabId : TabId) (tab : TabState)
    (hTarget : act.targetTab? = some tabId)
    (hFound : findTab ws tabId = some tab)
    (hForeign : tab.session ≠ callerSession) :
    admitAction callerSession ws act = .refused .crossSession ∧
    (admitAction callerSession ws act).executed = false := by
  have hNe : (tab.session != callerSession) = true := by
    simp [bne_iff_ne, hForeign]
  cases act with
  | openUrl _ _ => simp [Action.targetTab?] at hTarget
  | snapshot optTab =>
    cases optTab with
    | none => simp [Action.targetTab?] at hTarget
    | some id =>
      simp [Action.targetTab?] at hTarget
      subst hTarget
      simp [admitAction, hFound, admitOnTab, hNe, Verdict.executed]
  | click id _ _ | fill id _ _ _ _ | press id _ | scroll id _ _
  | navigateHistory id _ | reload id | closeTab id | evaluate id _ =>
    simp [Action.targetTab?] at hTarget
    subst hTarget
    simp [admitAction, hFound, admitOnTab, hNe, Verdict.executed]

private theorem defaultSessionTab_session {callerSession : Actor} {ws : BrowserWorkspace} {tab : TabState}
    (h : defaultSessionTab callerSession ws = some tab) :
    tab.session = callerSession := by
  unfold defaultSessionTab at h
  have hPred := List.find?_some h
  exact beq_iff_eq.mp hPred

private theorem admitOnTab_owner {callerSession : Actor} {tab : TabState} {act : Action} {plan : AdmittedPlan}
    (h : admitOnTab callerSession tab act = .admitted plan) :
    tab.session = callerSession ∧ plan = .actOnTab tab.id act := by
  by_cases hSess : tab.session = callerSession
  · have hBne : (tab.session != callerSession) = false := by simp [hSess]
    refine ⟨hSess, ?_⟩
    cases act with
    | snapshot _ =>
      simp only [admitOnTab, hBne, Bool.false_eq_true, ↓reduceIte] at h
      injection h with hPlan; exact hPlan.symm
    | openUrl url _ =>
      simp only [admitOnTab, hBne, Bool.false_eq_true, ↓reduceIte] at h
      split at h <;> try contradiction
      split at h <;> try contradiction
      injection h with hPlan; exact hPlan.symm
    | click _ _ _ | fill _ _ _ _ _ =>
      simp only [admitOnTab, hBne, Bool.false_eq_true, ↓reduceIte] at h
      split at h <;> try contradiction
      split at h <;> try contradiction
      split at h <;> try contradiction
      injection h with hPlan; exact hPlan.symm
    | scroll _ _ optRef =>
      cases optRef with
      | none =>
        simp only [admitOnTab, hBne, Bool.false_eq_true, ↓reduceIte] at h
        split at h <;> try contradiction
        injection h with hPlan; exact hPlan.symm
      | some ref =>
        simp only [admitOnTab, hBne, Bool.false_eq_true, ↓reduceIte] at h
        split at h <;> try contradiction
        split at h <;> try contradiction
        injection h with hPlan; exact hPlan.symm
    | press _ _ | navigateHistory _ _ | reload _ | closeTab _ | evaluate _ _ =>
      simp only [admitOnTab, hBne, Bool.false_eq_true, ↓reduceIte] at h
      split at h <;> try contradiction
      injection h with hPlan; exact hPlan.symm
  · have hBne : (tab.session != callerSession) = true := by simp [bne_iff_ne, hSess]
    simp [admitOnTab, hBne] at h

/-- Even for implicit-tab actions (`snapshot none`, `openUrl _ false`), an admitted plan
    is strictly scoped to `callerSession` and never resolves a foreign session's tab. -/
theorem admittedActionScopedToCaller (callerSession : Actor) (ws : BrowserWorkspace)
    (act : Action) (plan : AdmittedPlan)
    (hAdmit : admitAction callerSession ws act = .admitted plan) :
    (∃ url, plan = .openNewTab callerSession url) ∨
    (∃ tab ∈ ws.tabs, tab.session = callerSession ∧ plan = .actOnTab tab.id act) := by
  cases act with
  | openUrl url newTab =>
    cases newTab with
    | true =>
      simp only [admitAction] at hAdmit
      split at hAdmit <;> try contradiction
      injection hAdmit with hPlan
      exact .inl ⟨_, hPlan.symm⟩
    | false =>
      simp only [admitAction] at hAdmit
      split at hAdmit <;> try contradiction
      cases hDef : defaultSessionTab callerSession ws with
      | none =>
        simp only [hDef] at hAdmit
        injection hAdmit with hPlan
        exact .inl ⟨_, hPlan.symm⟩
      | some tab =>
        simp only [hDef] at hAdmit
        obtain ⟨hSess, hPlan⟩ := admitOnTab_owner hAdmit
        have hMem : tab ∈ ws.tabs := List.mem_reverse.mp (List.mem_of_find?_eq_some hDef)
        exact .inr ⟨tab, hMem, hSess, hPlan⟩
  | snapshot optTab =>
    cases optTab with
    | none =>
      simp only [admitAction] at hAdmit
      cases hDef : defaultSessionTab callerSession ws with
      | none => simp [hDef] at hAdmit
      | some tab =>
        simp only [hDef] at hAdmit
        obtain ⟨hSess, hPlan⟩ := admitOnTab_owner hAdmit
        have hMem : tab ∈ ws.tabs := List.mem_reverse.mp (List.mem_of_find?_eq_some hDef)
        exact .inr ⟨tab, hMem, hSess, hPlan⟩
    | some tabId =>
      simp only [admitAction] at hAdmit
      cases hFind : findTab ws tabId with
      | none => simp [hFind] at hAdmit
      | some tab =>
        simp only [hFind] at hAdmit
        obtain ⟨hSess, hPlan⟩ := admitOnTab_owner hAdmit
        exact .inr ⟨tab, List.mem_of_find?_eq_some hFind, hSess, hPlan⟩
  | click tabId _ _ | fill tabId _ _ _ _ | press tabId _ | scroll tabId _ _
  | navigateHistory tabId _ | reload tabId | closeTab tabId | evaluate tabId _ =>
    simp only [admitAction] at hAdmit
    cases hFind : findTab ws tabId with
    | none => simp [hFind] at hAdmit
    | some tab =>
      simp only [hFind] at hAdmit
      obtain ⟨hSess, hPlan⟩ := admitOnTab_owner hAdmit
      exact .inr ⟨tab, List.mem_of_find?_eq_some hFind, hSess, hPlan⟩

theorem takeoverBlocksExplicitMutation (callerSession : Actor) (ws : BrowserWorkspace)
    (act : Action) (tabId : TabId) (tab : TabState)
    (hMut : act.isMutating = true)
    (hTarget : act.targetTab? = some tabId)
    (hFound : findTab ws tabId = some tab)
    (hOwner : tab.session = callerSession)
    (hTakeover : tab.humanTakeover = true) :
    admitAction callerSession ws act = .refused .humanTakeover ∧
    (admitAction callerSession ws act).executed = false := by
  have hBne : (tab.session != callerSession) = false := by simp [hOwner]
  cases act with
  | openUrl _ _ => simp [Action.targetTab?] at hTarget
  | snapshot _ => simp [Action.isMutating] at hMut
  | click id _ _ | fill id _ _ _ _ | press id _ | navigateHistory id _
  | reload id | closeTab id | evaluate id _ =>
    simp [Action.targetTab?] at hTarget
    subst hTarget
    simp [admitAction, hFound, admitOnTab, hBne, hTakeover, Verdict.executed]
  | scroll id _ optRef =>
    simp [Action.targetTab?] at hTarget
    subst hTarget
    cases optRef <;> simp [admitAction, hFound, admitOnTab, hBne, hTakeover, Verdict.executed]

theorem takeoverBlocksInPlaceOpenUrl (callerSession : Actor) (ws : BrowserWorkspace)
    (url : String) (tab : TabState)
    (hDef : defaultSessionTab callerSession ws = some tab)
    (hTakeover : tab.humanTakeover = true) :
    (admitAction callerSession ws (.openUrl url false)).executed = false ∧
    (allowedUrl url = true → admitAction callerSession ws (.openUrl url false) = .refused .humanTakeover) := by
  have hOwner : tab.session = callerSession := defaultSessionTab_session hDef
  have hBne : (tab.session != callerSession) = false := by simp [hOwner]
  cases hUrl : allowedUrl url with
  | false =>
    simp [admitAction, hUrl, Verdict.executed]
  | true =>
    simp [admitAction, hDef, admitOnTab, hBne, hUrl, hTakeover, Verdict.executed]

theorem takeoverBlocksMutation :
    (∀ callerSession ws act tabId tab,
      act.isMutating = true →
      act.targetTab? = some tabId →
      findTab ws tabId = some tab →
      tab.session = callerSession →
      tab.humanTakeover = true →
      admitAction callerSession ws act = .refused .humanTakeover ∧
      (admitAction callerSession ws act).executed = false) ∧
    (∀ callerSession ws url tab,
      defaultSessionTab callerSession ws = some tab →
      tab.humanTakeover = true →
      (admitAction callerSession ws (.openUrl url false)).executed = false ∧
      (allowedUrl url = true → admitAction callerSession ws (.openUrl url false) = .refused .humanTakeover)) :=
  ⟨takeoverBlocksExplicitMutation, takeoverBlocksInPlaceOpenUrl⟩

theorem staleEpochRefused :
    (∀ callerSession ws tabId epoch ref tab,
      findTab ws tabId = some tab →
      epoch ≠ tab.snapshotEpoch →
      (admitAction callerSession ws (.click tabId epoch ref)).executed = false ∧
      (tab.session = callerSession → tab.humanTakeover = false →
        admitAction callerSession ws (.click tabId epoch ref) = .refused .staleSnapshotEpoch)) ∧
    (∀ callerSession ws tabId epoch ref text submit tab,
      findTab ws tabId = some tab →
      epoch ≠ tab.snapshotEpoch →
      (admitAction callerSession ws (.fill tabId epoch ref text submit)).executed = false ∧
      (tab.session = callerSession → tab.humanTakeover = false →
        admitAction callerSession ws (.fill tabId epoch ref text submit) = .refused .staleSnapshotEpoch)) ∧
    (∀ callerSession ws tabId epoch,
      (admitAction callerSession ws (.click tabId epoch 0)).executed = false) ∧
    (∀ callerSession ws tabId epoch text submit,
      (admitAction callerSession ws (.fill tabId epoch 0 text submit)).executed = false) := by
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro callerSession ws tabId epoch ref tab hFound hStale
    have hEpochBne : (epoch != tab.snapshotEpoch) = true := by simp [bne_iff_ne, hStale]
    simp only [admitAction, hFound, admitOnTab]
    constructor
    · by_cases hSess : (tab.session != callerSession) = true
      · simp [hSess, Verdict.executed]
      · simp only [Bool.not_eq_true] at hSess
        by_cases hTake : tab.humanTakeover = true
        · simp [hSess, hTake, Verdict.executed]
        · simp only [Bool.not_eq_true] at hTake
          simp [hSess, hTake, hEpochBne, Verdict.executed]
    · intro hSess hTake
      have hBne : (tab.session != callerSession) = false := by simp [hSess]
      simp [hBne, hTake, hEpochBne]
  · intro callerSession ws tabId epoch ref text submit tab hFound hStale
    have hEpochBne : (epoch != tab.snapshotEpoch) = true := by simp [bne_iff_ne, hStale]
    simp only [admitAction, hFound, admitOnTab]
    constructor
    · by_cases hSess : (tab.session != callerSession) = true
      · simp [hSess, Verdict.executed]
      · simp only [Bool.not_eq_true] at hSess
        by_cases hTake : tab.humanTakeover = true
        · simp [hSess, hTake, Verdict.executed]
        · simp only [Bool.not_eq_true] at hTake
          simp [hSess, hTake, hEpochBne, Verdict.executed]
    · intro hSess hTake
      have hBne : (tab.session != callerSession) = false := by simp [hSess]
      simp [hBne, hTake, hEpochBne]
  · intro callerSession ws tabId epoch
    simp only [admitAction]
    cases hFind : findTab ws tabId with
    | none => rfl
    | some tab =>
      simp only [admitOnTab]
      by_cases hSess : (tab.session != callerSession) = true
      · simp [hSess, Verdict.executed]
      · simp only [Bool.not_eq_true] at hSess
        by_cases hTake : tab.humanTakeover = true
        · simp [hSess, hTake, Verdict.executed]
        · simp only [Bool.not_eq_true] at hTake
          by_cases hEp : (epoch != tab.snapshotEpoch) = true
          · simp [hSess, hTake, hEp, Verdict.executed]
          · simp only [Bool.not_eq_true] at hEp
            simp [hSess, hTake, hEp, Verdict.executed]
  · intro callerSession ws tabId epoch text submit
    simp only [admitAction]
    cases hFind : findTab ws tabId with
    | none => rfl
    | some tab =>
      simp only [admitOnTab]
      by_cases hSess : (tab.session != callerSession) = true
      · simp [hSess, Verdict.executed]
      · simp only [Bool.not_eq_true] at hSess
        by_cases hTake : tab.humanTakeover = true
        · simp [hSess, hTake, Verdict.executed]
        · simp only [Bool.not_eq_true] at hTake
          by_cases hEp : (epoch != tab.snapshotEpoch) = true
          · simp [hSess, hTake, hEp, Verdict.executed]
          · simp only [Bool.not_eq_true] at hEp
            simp [hSess, hTake, hEp, Verdict.executed]

/-- Fresh post-step WebView state flushed synchronously from the host bridge. -/
structure TabObservation where
  url : String
  title : String
  loading : Bool
  canGoBack : Bool
  canGoForward : Bool
  domMutated : Bool := false
  deriving DecidableEq

/-- Navigation, history traversal, reload, click, submit-fill, script evaluation,
    and any step reporting `domMutated` or URL change bump `snapshotEpoch`. -/
def bumpsEpoch (act : Action) (prev : TabState) (obs : TabObservation) : Bool :=
  match act with
  | .openUrl _ _
  | .navigateHistory _ _
  | .reload _
  | .click _ _ _
  | .fill _ _ _ _ true
  | .evaluate _ _
  | .closeTab _ => true
  | .fill _ _ _ _ false
  | .press _ _
  | .scroll _ _ _
  | .snapshot _ => obs.domMutated || obs.url != prev.url

def updateTabState (tab : TabState) (act : Action) (obs : TabObservation) (agentBusy : Bool := false) : TabState :=
  let nextEpoch := if bumpsEpoch act tab obs then tab.snapshotEpoch + 1 else tab.snapshotEpoch
  { tab with
    url := obs.url
    title := obs.title
    loading := obs.loading
    canGoBack := obs.canGoBack
    canGoForward := obs.canGoForward
    snapshotEpoch := nextEpoch
    agentBusy := agentBusy }

/-- Applies an agent-driven tab state update without touching foreign tabs,
    human-takeover tabs, `ownerSelectedTab`, or `ownerFocused`. -/
def applyAgentTabUpdate (callerSession : Actor) (ws : BrowserWorkspace)
    (tabId : TabId) (act : Action) (obs : TabObservation) (agentBusy : Bool := false) : BrowserWorkspace :=
  { ws with
    tabs := ws.tabs.map fun tab =>
      if tab.id == tabId && tab.session == callerSession && !tab.humanTakeover then
        updateTabState tab act obs agentBusy
      else tab }

def applyAgentOpenTab (callerSession : Actor) (ws : BrowserWorkspace)
    (obs : TabObservation) (tabId : TabId := nextTabId ws) : BrowserWorkspace :=
  let freshTab : TabState :=
    { id := tabId
      session := callerSession
      url := obs.url
      title := obs.title
      loading := obs.loading
      canGoBack := obs.canGoBack
      canGoForward := obs.canGoForward
      snapshotEpoch := 1
      humanTakeover := false
      agentBusy := false }
  { ws with tabs := ws.tabs ++ [freshTab] }

def applyAgentCloseTab (callerSession : Actor) (ws : BrowserWorkspace) (tabId : TabId) : BrowserWorkspace :=
  { ws with
    tabs := ws.tabs.filter fun tab =>
      !(tab.id == tabId && tab.session == callerSession && !tab.humanTakeover) }

theorem ownerFocusAndSelectionPreserved :
    (∀ callerSession ws tabId act obs busy,
      (applyAgentTabUpdate callerSession ws tabId act obs busy).ownerSelectedTab = ws.ownerSelectedTab ∧
      (applyAgentTabUpdate callerSession ws tabId act obs busy).ownerFocused = ws.ownerFocused) ∧
    (∀ callerSession ws obs tabId,
      (applyAgentOpenTab callerSession ws obs tabId).ownerSelectedTab = ws.ownerSelectedTab ∧
      (applyAgentOpenTab callerSession ws obs tabId).ownerFocused = ws.ownerFocused) ∧
    (∀ callerSession ws tabId,
      (applyAgentCloseTab callerSession ws tabId).ownerSelectedTab = ws.ownerSelectedTab ∧
      (applyAgentCloseTab callerSession ws tabId).ownerFocused = ws.ownerFocused) :=
  ⟨fun _ _ _ _ _ _ => ⟨rfl, rfl⟩, fun _ _ _ _ => ⟨rfl, rfl⟩, fun _ _ _ => ⟨rfl, rfl⟩⟩

theorem historyUpdateFlushesUrlTitleAndEpoch (tab : TabState) (tabId : TabId)
    (back : Bool) (obs : TabObservation) (busy : Bool) :
    let next := updateTabState tab (.navigateHistory tabId back) obs busy
    next.url = obs.url ∧
    next.title = obs.title ∧
    next.canGoBack = obs.canGoBack ∧
    next.canGoForward = obs.canGoForward ∧
    next.snapshotEpoch = tab.snapshotEpoch + 1 :=
  ⟨rfl, rfl, rfl, rfl, rfl⟩

/-! ## 3. AX Observation Budgeting & Sensitive Field Redaction -/

structure AxNode where
  ref : Nat
  role : String
  label : String
  inViewport : Bool
  sensitive : Bool
  rawValue : Option String
  deriving DecidableEq

structure ProjectedAxNode where
  ref : Nat
  role : String
  label : String
  inViewport : Bool
  hasValue : Bool
  sensitive : Bool
  visibleValue : Option String
  deriving DecidableEq

def projectNode (n : AxNode) : ProjectedAxNode :=
  { ref := n.ref
    role := n.role
    label := n.label
    inViewport := n.inViewport
    hasValue := n.rawValue.isSome
    sensitive := n.sensitive
    visibleValue := if n.sensitive then none else n.rawValue }

def inViewportNodes (nodes : List AxNode) : List AxNode :=
  nodes.filter (fun n => n.inViewport)

def offscreenNodes (nodes : List AxNode) : List AxNode :=
  nodes.filter (fun n => !n.inViewport)

/-- Partitions `nodes` into `(inViewport, offscreen)` preserving deterministic
    top-to-bottom order within each partition, then truncates to `maxNodes`. -/
def budgetNodes (maxNodes : Nat) (nodes : List AxNode) : List ProjectedAxNode :=
  ((inViewportNodes nodes ++ offscreenNodes nodes).take maxNodes).map projectNode

theorem sensitiveValueNeverLeaked :
    (∀ n : AxNode, n.sensitive = true →
      (projectNode n).visibleValue = none ∧ (projectNode n).hasValue = n.rawValue.isSome) ∧
    (∀ maxNodes nodes p, p ∈ budgetNodes maxNodes nodes → p.sensitive = true → p.visibleValue = none) := by
  constructor
  · intro n hSens
    simp [projectNode, hSens]
  · intro maxNodes nodes p hMem hSens
    unfold budgetNodes at hMem
    obtain ⟨n, _, rfl⟩ := List.mem_map.mp hMem
    simp [projectNode] at hSens ⊢
    simp [hSens]

private theorem take_append_of_le_length {α : Type} :
    ∀ (xs ys : List α) (k : Nat),
      xs.length ≤ k → (xs ++ ys).take k = xs ++ ys.take (k - xs.length)
  | [], ys, k, _ => by simp
  | _ :: _, _, 0, h => by simp at h
  | x :: xs, ys, k + 1, h => by
    have h' : xs.length ≤ k := Nat.le_of_succ_le_succ h
    simp [take_append_of_le_length xs ys k h']

theorem viewportPrioritized (maxNodes : Nat) (nodes : List AxNode)
    (hFit : (inViewportNodes nodes).length ≤ maxNodes) :
    ((inViewportNodes nodes).map projectNode).IsPrefix (budgetNodes maxNodes nodes) ∧
    ∀ n ∈ nodes, n.inViewport = true → projectNode n ∈ budgetNodes maxNodes nodes := by
  unfold budgetNodes
  rw [take_append_of_le_length (inViewportNodes nodes) (offscreenNodes nodes) maxNodes hFit, List.map_append]
  constructor
  · exact ⟨((offscreenNodes nodes).take (maxNodes - (inViewportNodes nodes).length)).map projectNode, rfl⟩
  · intro n hMem hIn
    have hInMem : n ∈ inViewportNodes nodes := List.mem_filter.mpr ⟨hMem, hIn⟩
    exact List.mem_append_left _ (List.mem_map_of_mem hInMem)

theorem budgetBoundRespected (maxNodes : Nat) (nodes : List AxNode) :
    (budgetNodes maxNodes nodes).length ≤ maxNodes := by
  unfold budgetNodes
  rw [List.length_map]
  exact List.length_take_le maxNodes _

structure ScrollViewport where
  scrollX : Nat
  scrollY : Nat
  scrollWidth : Nat
  scrollHeight : Nat
  viewportWidth : Nat
  viewportHeight : Nat
  deriving DecidableEq

def scrollPercent (v : ScrollViewport) : Nat :=
  let maxScroll := v.scrollHeight - v.viewportHeight
  if maxScroll == 0 then 100
  else min 100 ((v.scrollY * 100) / maxScroll)

theorem scrollPercentBounded (v : ScrollViewport) : scrollPercent v ≤ 100 := by
  unfold scrollPercent
  dsimp only
  split
  · exact Nat.le_refl 100
  · exact Nat.min_le_left 100 _

/-! ## 4. Two-Phase Issue/Settle Ledger, Crash Non-Replay & WebView Platform Assumptions -/

inductive Guarded (dev : Runtime.Device) : Runtime.State → List Event → Runtime.State → Prop where
  | done : Guarded dev h [] h
  | next : Runtime.Guard dev h e → Guarded dev (e :: h) rest out → Guarded dev h (e :: rest) out

theorem guardedReach {dev h facts out} (steps : Guarded dev h facts out)
    (reach : Reach (Runtime.model dev) h) : Reach (Runtime.model dev) out := by
  induction steps with
  | done => exact reach
  | next guard _ ih => exact ih (.next reach ⟨guard, rfl⟩)

structure Ticket where
  invocation : String
  core : Actor
  request : Request
  worker : Actor
  generation : Nat
  source : Turn
  callId : String
  deriving DecidableEq

def ticketScopeValid (t : Ticket) : Bool :=
  t.request.core == t.core &&
  t.source.actor == t.worker &&
  workerAuthorized (isWorkerRequest t.request) true &&
  !t.invocation.isEmpty &&
  !t.callId.isEmpty

def ticketCall (t : Ticket) (serial : Nat) : Call :=
  ⟨t.request, serial, resourceId, t.invocation⟩

def issueFacts (t : Ticket) (serial : Nat) : List Event :=
  let c := ticketCall t serial
  [.propose c t.source, .registerCall c, .issue c]

structure LedgerRow where
  ticket : Ticket
  serial : Nat
  outcome : Option Outcome := none
  deriving DecidableEq

inductive IssueCommit (dev : Runtime.Device) (h : Runtime.State) (t : Ticket) (serial : Nat)
    (fresh permitted committed : Bool) : Runtime.State → Option LedgerRow → Prop where
  | inert : IssueCommit dev h t serial fresh permitted committed h none
  | issued : fresh = true → permitted = true → committed = true →
      ticketScopeValid t = true →
      Guarded dev h (issueFacts t serial) out →
      IssueCommit dev h t serial fresh permitted committed out (some ⟨t, serial, none⟩)

def current (t : Ticket) (generation : Nat) (owner : Option Turn) (live : Bool) : Bool :=
  generation == t.generation && owner == some t.source && t.source.actor == t.worker && live

def settle (row : LedgerRow) (invocation : String) (generation : Nat) (owner : Option Turn)
    (live committed : Bool) (outcome : Outcome) : LedgerRow :=
  if committed && current row.ticket generation owner live &&
     invocation == row.ticket.invocation && row.outcome.isNone then
    { row with outcome := some outcome }
  else row

def receiptFacts (t : Ticket) (serial : Nat) (o : Outcome) : List Event :=
  let c := ticketCall t serial
  [.deviceReply c o, .receive c o]

inductive SettleCommit (dev : Runtime.Device) (h : Runtime.State) (row : LedgerRow)
    (invocation : String) (generation : Nat) (owner : Option Turn)
    (live committed : Bool) (answer : Outcome) : Runtime.State → LedgerRow → Prop where
  | inert : SettleCommit dev h row invocation generation owner live committed answer h row
  | received : settle row invocation generation owner live committed answer ≠ row →
      Guarded dev h (receiptFacts row.ticket row.serial answer) out →
      SettleCommit dev h row invocation generation owner live committed answer out
        (settle row invocation generation owner live committed answer)

def settledMarker : Outcome :=
  .success ⟨"Browser invocation settled", [], [], []⟩

/-- Recovery classification for an invocation ledger entry across restart:
    delegates directly to `Native.recoveredTool`. An issued-but-unsettled row
    recovers as `.unknown`, never re-executing the side-effectful browser action. -/
def resume (issued settled : Bool) : Native.Recovery :=
  Native.recoveredTool issued (if settled then some settledMarker else none)

def resumeOutcome (issued : Bool) (settledOutcome : Option Outcome) : Native.Recovery :=
  Native.recoveredTool issued settledOutcome

theorem lateCallbackIgnored (row : LedgerRow) (invocation : String) (generation : Nat)
    (owner : Option Turn) (live committed : Bool) (outcome : Outcome)
    (hStale : generation ≠ row.ticket.generation ∨
              owner ≠ some row.ticket.source ∨
              row.ticket.source.actor ≠ row.ticket.worker ∨
              live = false ∨
              invocation ≠ row.ticket.invocation ∨
              committed = false ∨
              row.outcome.isSome = true) :
    settle row invocation generation owner live committed outcome = row := by
  rcases hStale with h | h | h | h | h | h | h
  · simp [settle, current, beq_iff_eq, h]
  · simp [settle, current, beq_iff_eq, h]
  · simp [settle, current, beq_iff_eq, h]
  · simp [settle, current, h]
  · simp [settle, beq_iff_eq, h]
  · simp [settle, h]
  · cases hOut : row.outcome <;> simp_all [settle]

theorem noReplayAfterRestart :
    resume true false = .unknown ∧
    (∀ settled, resume false settled = .unverified) ∧
    (∀ row : LedgerRow, row.outcome = none → resumeOutcome true row.outcome = .unknown) ∧
    (∀ t serial o c, .issue c ∉ receiptFacts t serial o) := by
  refine ⟨rfl, fun _ => rfl, ?_, ?_⟩
  · intro row hNone
    simp [resumeOutcome, hNone, Native.recoveredTool]
  · intro t serial o c
    simp [receiptFacts]

/-- Axis-aligned pixel/logical bounds for native child WebView containment checks. -/
structure ViewportRect where
  x : Int
  y : Int
  width : Nat
  height : Nat
  deriving DecidableEq

/-- A collapsed (`width = 0` or `height = 0`) child WebView draws zero pixels;
    any visible child rectangle must lie inside the host browser pane clip box. -/
def ViewportRect.within (inner outer : ViewportRect) : Bool :=
  inner.width == 0 || inner.height == 0 ||
  decide (outer.x ≤ inner.x ∧
          outer.y ≤ inner.y ∧
          inner.x + Int.ofNat inner.width ≤ outer.x + Int.ofNat outer.width ∧
          inner.y + Int.ofNat inner.height ≤ outer.y + Int.ofNat outer.height)

structure EvalEnvelope where
  returnedJson : Bool
  isolatedFromHostGlobals : Bool
  touchedHostIpcInternals : Bool
  deriving DecidableEq

/-- Observable external UI WebView bridge boundary. -/
structure WebViewBridgePort where
  historyStepCompleted : TabId → Bool → String → String → TabObservation → Prop
  evalCompleted : TabId → String → EvalEnvelope → Prop
  childBoundsSynced : TabId → ViewportRect → ViewportRect → Prop

/-- Explicit non-trivial UI WebView bridge assumptions verified by host boundary probes:
    1. `historyFlushSynchronous`: `navigateHistory` awaits completion and flushes the
       post-navigation URL and title before returning `TabObservation`.
    2. `isolatedEvaluationEnvelope`: `evaluate` runs inside an isolated JS envelope without
       touching privileged host/IPC globals.
    3. `viewportBoundsContained`: native child WebView bounds sync stays contained within
       the host pane rectangle without rectangular clip escape. -/
structure PlatformAssumptions (bridge : WebViewBridgePort) : Prop where
  historyFlushSynchronous :
    ∀ tab back actualUrl actualTitle obs,
      bridge.historyStepCompleted tab back actualUrl actualTitle obs →
      obs.url = actualUrl ∧ obs.title = actualTitle
  isolatedEvaluationEnvelope :
    ∀ tab script env,
      bridge.evalCompleted tab script env →
      env.isolatedFromHostGlobals = true ∧ env.touchedHostIpcInternals = false
  viewportBoundsContained :
    ∀ tab container rendered,
      bridge.childBoundsSynced tab container rendered →
      ViewportRect.within rendered container = true

theorem bridgeHistoryNeverLeavesStaleUrl (bridge : WebViewBridgePort)
    (assumptions : PlatformAssumptions bridge)
    (tab : TabState) (back : Bool) (actualUrl actualTitle : String)
    (obs : TabObservation) (busy : Bool)
    (hDone : bridge.historyStepCompleted tab.id back actualUrl actualTitle obs) :
    let updated := updateTabState tab (.navigateHistory tab.id back) obs busy
    updated.url = actualUrl ∧
    updated.title = actualTitle ∧
    updated.snapshotEpoch = tab.snapshotEpoch + 1 := by
  obtain ⟨hUrl, hTitle⟩ := assumptions.historyFlushSynchronous tab.id back actualUrl actualTitle obs hDone
  exact ⟨hUrl, hTitle, rfl⟩

/-! ## 5. Bundled Contract & Verification -/

structure Contract : Prop where
  resourceDistinct : resourceId ≠ 0 ∧ resourceId ≠ 1
  routerNeverAuthorized : ∀ active, workerAuthorized false active = false
  rejectsUnsafeSchemes :
    allowedUrl "" = false ∧
    allowedUrl "   " = false ∧
    allowedUrl "http://" = false ∧
    allowedUrl "https://" = false ∧
    (∀ suffix, allowedUrl ("javascript:" ++ suffix) = false) ∧
    (∀ suffix, allowedUrl ("file:" ++ suffix) = false) ∧
    (∀ suffix, allowedUrl ("data:" ++ suffix) = false) ∧
    (∀ url, hasUnsafeSchemePrefix url = true → allowedUrl url = false) ∧
    (∀ url, hasControlOrNul url = true → allowedUrl url = false) ∧
    (∀ scheme creds hostRest,
      (scheme = "http://" ∨ scheme = "https://") →
      creds.toList.all (fun c => !isAuthorityDelimiter c) = true →
      allowedUrl (scheme ++ creds ++ "@" ++ hostRest) = false)
  admitsSafeUrls :
    allowedUrl "about:blank" = true ∧
    allowedUrl "  about:blank  " = true ∧
    allowedUrl "http://example.com" = true ∧
    allowedUrl "https://example.com/path?q=1" = true
  crossSessionDenied :
    ∀ callerSession ws act tabId tab,
      act.targetTab? = some tabId →
      findTab ws tabId = some tab →
      tab.session ≠ callerSession →
      admitAction callerSession ws act = .refused .crossSession ∧
      (admitAction callerSession ws act).executed = false
  admittedScopedToCaller :
    ∀ callerSession ws act plan,
      admitAction callerSession ws act = .admitted plan →
      (∃ url, plan = .openNewTab callerSession url) ∨
      (∃ tab ∈ ws.tabs, tab.session = callerSession ∧ plan = .actOnTab tab.id act)
  takeoverBlocksMutation :
    (∀ callerSession ws act tabId tab,
      act.isMutating = true →
      act.targetTab? = some tabId →
      findTab ws tabId = some tab →
      tab.session = callerSession →
      tab.humanTakeover = true →
      admitAction callerSession ws act = .refused .humanTakeover ∧
      (admitAction callerSession ws act).executed = false) ∧
    (∀ callerSession ws url tab,
      defaultSessionTab callerSession ws = some tab →
      tab.humanTakeover = true →
      (admitAction callerSession ws (.openUrl url false)).executed = false ∧
      (allowedUrl url = true → admitAction callerSession ws (.openUrl url false) = .refused .humanTakeover))
  staleEpochRefused :
    (∀ callerSession ws tabId epoch ref tab,
      findTab ws tabId = some tab →
      epoch ≠ tab.snapshotEpoch →
      (admitAction callerSession ws (.click tabId epoch ref)).executed = false ∧
      (tab.session = callerSession → tab.humanTakeover = false →
        admitAction callerSession ws (.click tabId epoch ref) = .refused .staleSnapshotEpoch)) ∧
    (∀ callerSession ws tabId epoch ref text submit tab,
      findTab ws tabId = some tab →
      epoch ≠ tab.snapshotEpoch →
      (admitAction callerSession ws (.fill tabId epoch ref text submit)).executed = false ∧
      (tab.session = callerSession → tab.humanTakeover = false →
        admitAction callerSession ws (.fill tabId epoch ref text submit) = .refused .staleSnapshotEpoch)) ∧
    (∀ callerSession ws tabId epoch,
      (admitAction callerSession ws (.click tabId epoch 0)).executed = false) ∧
    (∀ callerSession ws tabId epoch text submit,
      (admitAction callerSession ws (.fill tabId epoch 0 text submit)).executed = false)
  ownerFocusAndSelectionPreserved :
    (∀ callerSession ws tabId act obs busy,
      (applyAgentTabUpdate callerSession ws tabId act obs busy).ownerSelectedTab = ws.ownerSelectedTab ∧
      (applyAgentTabUpdate callerSession ws tabId act obs busy).ownerFocused = ws.ownerFocused) ∧
    (∀ callerSession ws obs tabId,
      (applyAgentOpenTab callerSession ws obs tabId).ownerSelectedTab = ws.ownerSelectedTab ∧
      (applyAgentOpenTab callerSession ws obs tabId).ownerFocused = ws.ownerFocused) ∧
    (∀ callerSession ws tabId,
      (applyAgentCloseTab callerSession ws tabId).ownerSelectedTab = ws.ownerSelectedTab ∧
      (applyAgentCloseTab callerSession ws tabId).ownerFocused = ws.ownerFocused)
  sensitiveValueNeverLeaked :
    (∀ n : AxNode, n.sensitive = true →
      (projectNode n).visibleValue = none ∧ (projectNode n).hasValue = n.rawValue.isSome) ∧
    (∀ maxNodes nodes p, p ∈ budgetNodes maxNodes nodes → p.sensitive = true → p.visibleValue = none)
  viewportPrioritized :
    ∀ maxNodes nodes,
      (inViewportNodes nodes).length ≤ maxNodes →
      ((inViewportNodes nodes).map projectNode).IsPrefix (budgetNodes maxNodes nodes) ∧
      ∀ n ∈ nodes, n.inViewport = true → projectNode n ∈ budgetNodes maxNodes nodes
  budgetBoundRespected :
    ∀ maxNodes nodes, (budgetNodes maxNodes nodes).length ≤ maxNodes
  scrollPercentBounded :
    ∀ v, scrollPercent v ≤ 100
  issueAtomic :
    ∀ dev h t serial fresh permitted committed out row,
      IssueCommit dev h t serial fresh permitted committed out (some row) →
      fresh = true ∧ permitted = true ∧ committed = true ∧
      ticketScopeValid t = true ∧ isWorkerRequest t.request = true ∧
      row = ⟨t, serial, none⟩ ∧ Guarded dev h (issueFacts t serial) out
  settleAtomic :
    ∀ dev h row inv g owner live ok answer out next,
      SettleCommit dev h row inv g owner live ok answer out next → next ≠ row →
      next.ticket = row.ticket ∧ next.serial = row.serial ∧
      next.outcome = some answer ∧ ok = true ∧
      current row.ticket g owner live = true ∧ inv = row.ticket.invocation ∧
      Guarded dev h (receiptFacts row.ticket row.serial answer) out
  lateCallbackIgnored :
    ∀ row invocation generation owner live committed outcome,
      (generation ≠ row.ticket.generation ∨
       owner ≠ some row.ticket.source ∨
       row.ticket.source.actor ≠ row.ticket.worker ∨
       live = false ∨
       invocation ≠ row.ticket.invocation ∨
       committed = false ∨
       row.outcome.isSome = true) →
      settle row invocation generation owner live committed outcome = row
  noReplayAfterRestart :
    resume true false = .unknown ∧
    (∀ settled, resume false settled = .unverified) ∧
    (∀ row : LedgerRow, row.outcome = none → resumeOutcome true row.outcome = .unknown) ∧
    (∀ t serial o c, .issue c ∉ receiptFacts t serial o)
  platformBridgeGuarantees :
    ∀ bridge, PlatformAssumptions bridge →
      (∀ tab back actualUrl actualTitle obs busy,
        bridge.historyStepCompleted tab.id back actualUrl actualTitle obs →
        let updated := updateTabState tab (.navigateHistory tab.id back) obs busy
        updated.url = actualUrl ∧
        updated.title = actualTitle ∧
        updated.snapshotEpoch = tab.snapshotEpoch + 1) ∧
      (∀ tab script env,
        bridge.evalCompleted tab script env →
        env.isolatedFromHostGlobals = true ∧ env.touchedHostIpcInternals = false) ∧
      (∀ tab container rendered,
        bridge.childBoundsSynced tab container rendered →
        ViewportRect.within rendered container = true)

theorem verified : Contract where
  resourceDistinct := resourceIdDistinct
  routerNeverAuthorized := routerNeverAuthorized
  rejectsUnsafeSchemes := rejectsUnsafeSchemes
  admitsSafeUrls := admitsSafeUrls
  crossSessionDenied := crossSessionDenied
  admittedScopedToCaller := admittedActionScopedToCaller
  takeoverBlocksMutation := takeoverBlocksMutation
  staleEpochRefused := staleEpochRefused
  ownerFocusAndSelectionPreserved := ownerFocusAndSelectionPreserved
  sensitiveValueNeverLeaked := sensitiveValueNeverLeaked
  viewportPrioritized := viewportPrioritized
  budgetBoundRespected := budgetBoundRespected
  scrollPercentBounded := scrollPercentBounded
  issueAtomic := by
    intro dev h t serial fresh permitted committed out row step
    cases step with
    | issued f p c valid facts =>
      have hWorker : isWorkerRequest t.request = true := by
        unfold ticketScopeValid workerAuthorized at valid
        simp only [Bool.and_eq_true] at valid
        exact valid.1.1.2.1
      exact ⟨f, p, c, valid, hWorker, rfl, facts⟩
  settleAtomic := by
    intro dev h row inv g owner live ok answer out next step changed
    cases step with
    | inert => contradiction
    | received _ facts =>
      unfold settle at changed ⊢
      split at changed
      · rename_i yes
        simp only [yes, ↓reduceIte]
        simp only [Bool.and_eq_true, beq_iff_eq] at yes
        exact ⟨trivial, trivial, trivial, yes.1.1.1, yes.1.1.2, yes.1.2, facts⟩
      · contradiction
  lateCallbackIgnored := lateCallbackIgnored
  noReplayAfterRestart := noReplayAfterRestart
  platformBridgeGuarantees := fun bridge assumptions =>
    ⟨fun tab back actualUrl actualTitle obs busy hDone =>
      bridgeHistoryNeverLeavesStaleUrl bridge assumptions tab back actualUrl actualTitle obs busy hDone,
     assumptions.isolatedEvaluationEnvelope,
     assumptions.viewportBoundsContained⟩

end DL.AgentBrowser
