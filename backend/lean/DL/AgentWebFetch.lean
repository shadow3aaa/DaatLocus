namespace DL.AgentWebFetch

def alias : String := "webfetch"

/-- Requested output form. HTML input is converted only for markdown/text. -/
inductive Format where
  | markdown | text | html
  deriving DecidableEq

def maxUrlBytes : Nat := 8192
def defaultTimeout : Nat := 30
def maxTimeout : Nat := 120
def maxResponseBytes : Nat := 5 * 1024 * 1024

structure Request where
  url : String
  format : Format := .markdown
  timeout : Nat := defaultTimeout
  deriving DecidableEq

def authority (url : String) : Option String :=
  if url.startsWith "https://" then some ((url.drop 8).toString)
  else if url.startsWith "http://" then some ((url.drop 7).toString)
  else none

/-- Only HTTP(S) URLs with a nonempty authority under the input bounds are
    admitted. No file or data scheme can be interpreted as a local read. -/
def validUrl (url : String) : Bool :=
  match authority url with
  | none => false
  | some rest =>
    !rest.isEmpty && !rest.startsWith "/" &&
      url.utf8ByteSize ≤ maxUrlBytes &&
      url.toList.all (fun c => c.toNat > 32 && c.toNat != 127)

def validTimeout (timeout : Nat) : Bool :=
  1 ≤ timeout && timeout ≤ maxTimeout

def admits (request : Request) : Bool :=
  validUrl request.url && validTimeout request.timeout

/-- Preparation precedes and gates transport. An invalid request never
    produces an adapter request. -/
def requested (request : Request) : Option Request :=
  if admits request then some request else none

structure Response where
  status : Nat
  mime : String
  body : String

def okStatus (status : Nat) : Bool :=
  200 ≤ status && status < 300

def fits (body : String) : Bool :=
  body.utf8ByteSize ≤ maxResponseBytes

def isHtml (mime : String) : Bool :=
  mime == "text/html" || mime == "application/xhtml+xml"

def textualMime (mime : String) : Bool :=
  mime.isEmpty || mime.startsWith "text/" || isHtml mime ||
    mime == "application/xml" || mime == "application/json" ||
    mime == "application/javascript" || mime == "application/x-javascript" ||
    mime == "application/x-www-form-urlencoded" ||
    mime.endsWith "+xml" || mime.endsWith "+json"

/-- Native HTML conversion supplies the two text projections. It is pure and
    receives only the already-bounded response body. -/
structure Converter where
  htmlToMarkdown : String → String
  htmlToText : String → String

def render (converter : Converter) (request : Request) (response : Response) : String :=
  if request.format == .html then response.body
  else if isHtml response.mime then
    match request.format with
    | .markdown => converter.htmlToMarkdown response.body
    | .text => converter.htmlToText response.body
    | .html => response.body
  else response.body

inductive Error where
  | invalidRequest | transport | httpStatus | tooLarge | unsupportedContent
  deriving DecidableEq

inductive Result where
  | ok (content : String)
  | error (reason : Error)
  deriving DecidableEq

/-- Admission is checked before transport; transport must return a response.
    Only successful, bounded, textual responses are rendered. -/
def evaluate (converter : Converter) (request : Request) (network : Option Response) : Result :=
  if !admits request then .error .invalidRequest
  else match network with
  | none => .error .transport
  | some response =>
    if !okStatus response.status then .error .httpStatus
    else if !fits response.body then .error .tooLarge
    else if !textualMime response.mime then .error .unsupportedContent
    else .ok (render converter request response)

structure Contract : Prop where
  invalidNoRequest : ∀ request, admits request = false → requested request = none
  validRequest : ∀ request, admits request = true → requested request = some request
  rejectsInvalid : ∀ converter request network, admits request = false →
    evaluate converter request network = .error .invalidRequest
  noResponse : ∀ converter request, admits request = true →
    evaluate converter request none = .error .transport
  rejectsHttpStatus : ∀ converter request response, admits request = true →
    okStatus response.status = false →
    evaluate converter request (some response) = .error .httpStatus
  rejectsOversize : ∀ converter request response, admits request = true →
    okStatus response.status = true → fits response.body = false →
    evaluate converter request (some response) = .error .tooLarge
  rejectsUnsupportedContent : ∀ converter request response, admits request = true →
    okStatus response.status = true → fits response.body = true →
    textualMime response.mime = false →
    evaluate converter request (some response) = .error .unsupportedContent
  htmlVerbatim : ∀ converter request response, admits request = true →
    okStatus response.status = true → fits response.body = true →
    textualMime response.mime = true → request.format = .html →
    evaluate converter request (some response) = .ok response.body
  markdownRendersHtml : ∀ converter request response, admits request = true →
    okStatus response.status = true → fits response.body = true →
    textualMime response.mime = true → request.format = .markdown →
    isHtml response.mime = true →
    evaluate converter request (some response) = .ok (converter.htmlToMarkdown response.body)
  textRendersHtml : ∀ converter request response, admits request = true →
    okStatus response.status = true → fits response.body = true →
    textualMime response.mime = true → request.format = .text →
    isHtml response.mime = true →
    evaluate converter request (some response) = .ok (converter.htmlToText response.body)
  nonHtmlVerbatim : ∀ converter request response, admits request = true →
    okStatus response.status = true → fits response.body = true →
    textualMime response.mime = true → request.format ≠ .html →
    isHtml response.mime = false →
    evaluate converter request (some response) = .ok response.body

theorem verified : Contract where
  invalidNoRequest := by intro request h; simp [requested, h]
  validRequest := by intro request h; simp [requested, h]
  rejectsInvalid := by intro converter request network h; simp [evaluate, h]
  noResponse := by intro converter request h; simp [evaluate, h]
  rejectsHttpStatus := by
    intro converter request response admitted status
    simp [evaluate, admitted, status]
  rejectsOversize := by
    intro converter request response admitted status size
    simp [evaluate, admitted, status, size]
  rejectsUnsupportedContent := by
    intro converter request response admitted status size mime
    simp [evaluate, admitted, status, size, mime]
  htmlVerbatim := by
    intro converter request response admitted status size mime format
    simp [evaluate, admitted, status, size, mime, render, format]
  markdownRendersHtml := by
    intro converter request response admitted status size mime format html
    simp [evaluate, admitted, status, size, mime, render, format, html]
  textRendersHtml := by
    intro converter request response admitted status size mime format html
    simp [evaluate, admitted, status, size, mime, render, format, html]
  nonHtmlVerbatim := by
    intro converter request response admitted status size mime format html
    simp [evaluate, admitted, status, size, mime, render, format, html]

end DL.AgentWebFetch
