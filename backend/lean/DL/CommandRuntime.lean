namespace DL.CommandRuntime

inductive Host where | windows | unix
  deriving DecidableEq

inductive Applet where
  | shell (posix : Bool)
  | utility (name : String)
  | find | xargs | search
  deriving DecidableEq

/-- The portable uutils set. `[` shares the `test` implementation but keeps
    its own argv[0]. No lookup consults a system shell. -/
def utilities : List String := [
  "arch", "b2sum", "base32", "base64", "basename", "basenc", "cat", "cksum", "comm",
  "cp", "csplit", "cut", "date", "dd", "df", "dir", "dircolors", "dirname", "du", "echo",
  "env", "expand", "expr", "factor", "false", "fmt", "fold", "head", "hostid", "hostname",
  "join", "kill", "link", "ln", "ls", "md5sum", "mkdir", "mktemp", "more", "mv", "nice",
  "nl", "nohup", "nproc", "numfmt", "od", "paste", "pathchk", "pr", "printenv", "printf",
  "ptx", "pwd", "readlink", "realpath", "rm", "rmdir", "seq", "sha1sum", "sha224sum",
  "sha256sum", "sha384sum", "sha512sum", "shred", "shuf", "sleep", "sort", "split", "sum",
  "sync", "tac", "tail", "tee", "test", "timeout", "touch", "tr", "true", "truncate", "tsort",
  "tty", "uname", "unexpand", "uniq", "unlink", "uptime", "vdir", "wc", "whoami", "yes", "["]

def catalog : List (String × Applet) :=
  [("dl-bash", .shell false), ("bash", .shell false), ("sh", .shell true),
   ("rg", .search), ("grep", .search), ("find", .find), ("xargs", .xargs)] ++
  utilities.map fun name => (name, .utility name)

def lookup (name : String) : Option Applet :=
  (catalog.find? (fun entry => entry.1 == name)).map Prod.snd

def filename : Host → String → String
  | .windows, name => name ++ ".exe"
  | .unix, name => name

def normalize : Host → String → String
  | .unix, name => name
  | .windows, name =>
    let lower := name.toLower
    if lower.endsWith ".exe" then (lower.dropEnd 4).toString else lower

def dispatch (host : Host) (basename : String) : Option Applet := lookup (normalize host basename)

/-- Publication stages the trusted executable in a fresh private directory,
    then creates one native directory entry per catalog name. A failure
    publishes no handle. The caller keeps the directory owned while in use. -/
def entries (host : Host) : List String := catalog.map (fun entry => filename host entry.1)

def commandPath (bundle : String) (inherited : List String) : List String := bundle :: inherited

/-- A bundled invocation or a child from the same bundle installs aliases
    after reading shell options and before reading user code. In particular,
    plain `grep` must not select Rubash's separate inline pipeline filter. The
    native `grep` entry remains for callers not using shell alias expansion. -/
def shellAliases (bundled sameBundleChild toolPort : Bool) : List (String × String) :=
  (if bundled || sameBundleChild then [("grep", "rg")] else []) ++
  (if bundled && toolPort then [("head", "head"), ("cat", "cat"), ("wc", "wc")] else [])

inductive ShellSource where | command | script | stdin
  deriving DecidableEq

/-- Rubash parses full shell argv. Modes are chosen by parsed operands, not by
    tokenizing the command string in the host. No login/rc file is sourced by
    this wrapper. In-process Rubash file-utility emulation is disabled. -/
def shellSource (hasCommand hasScript : Bool) : ShellSource :=
  if hasCommand then .command else if hasScript then .script else .stdin

/- Stdin is interactive only for `-i` or terminal stdin and stderr. Login,
   custom rc, string dumping and pretty-print invocations are refused by this
   host rather than partially applied. The native PATH remains caller-owned;
   the launcher exposes the environment update without spawning anything. -/
def interactiveStdin (requested terminalIn terminalErr : Bool) : Bool :=
  requested || (terminalIn && terminalErr)

def pipelineApplet (first : String) : Option String :=
  if first == "--internal-yes" then some "yes"
  else if first == "--internal-head" then some "head"
  else if first == "--internal-wc" then some "wc"
  else none

inductive Route where
  | shell (posix : Bool) (args : List String)
  | applet (kind : Applet) (args : List String)
  | unknown
  deriving DecidableEq

def route (host : Host) (basename : String) (args : List String) : Route :=
  match dispatch host basename with
  | some (.shell posix) =>
    match args with
    | first :: rest => match pipelineApplet first with
      | some utility => .applet (.utility utility) rest
      | none => .shell posix args
    | [] => .shell posix []
  | some applet => .applet applet args
  | none => .unknown

/-- Search uses the ripgrep matcher, printer and ignore-walker libraries, not
    the upstream CLI parser. Search paths default to cwd on a terminal and to
    stdin otherwise; explicit paths are kept as supplied. -/
def searchInputs (terminal : Bool) (paths : List String) : List String :=
  if paths.isEmpty then [if terminal then "." else "-"] else paths

def searchFlags : List String := ["-e", "--regexp", "-F", "--fixed-strings", "-i", "--ignore-case",
  "-S", "--smart-case", "-n", "--line-number", "-N", "--no-line-number", "-v", "--invert-match",
  "-l", "--files-with-matches", "-q", "--quiet", "--hidden", "--no-ignore", "-g", "--glob",
  "--", "-h", "--help", "-V", "--version"]

/- Search uses a union of patterns, case-sensitive by default, and the ignore
   walker's ordinary ignore/binary conventions (stdin is searched as text).
   Unsupported flags are errors; no system search program is substituted.
   File labels are shown for directory searches or multiple input paths. -/
def searchExit (failed matched : Bool) : Nat :=
  if failed then 2 else if matched then 0 else 1

/-- Nontrivial boundaries: on each deployed desktop OS, Rubash's external
    command lookup selects the executable PATH entries, including child shell
    invocations and pipelines. The shell and applets preserve distinct stdio
    streams and observable exit codes. These are not Bash or OS proofs. -/
structure PlatformAssumptions (host : Host) where
  observed : String → Applet → Prop
  resolvesBundleFirst : ∀ entry, entry ∈ catalog → observed (filename host entry.1) entry.2
  /-- With piped input, Rubash's command reader and the shell's `read` builtin
      share the input cursor. An invocation cannot infer this from argv. -/
  sharesStdinCursor : Prop
  sharedStdin : sharesStdinCursor
  /-- A Rubash child reentering `$BASH` retains argv boundaries, including spaces. -/
  preservesChildArgv : Prop
  childArgv : preservesChildArgv
  /-- Rubash's alias expansion selects these exact bundled paths in pipelines
      rather than running a same-named in-process filter. -/
  expandsPipelineAliases : Prop
  pipelineAliases : expandsPipelineAliases

structure FeatureSpec : Prop where
  publishedDispatch : ∀ host entry, entry ∈ catalog →
    dispatch host (filename host entry.1) = some entry.2
  noUnknownFallback : ∀ host name args, dispatch host name = none → route host name args = .unknown
  prependsBundle : ∀ dir inherited, commandPath dir inherited = dir :: inherited
  ordinaryAppletArgs : ∀ host name args applet, dispatch host name = some applet →
    (∀ posix, applet ≠ .shell posix) → route host name args = .applet applet args
  resolvesNative : ∀ host (port : PlatformAssumptions host) entry, entry ∈ catalog →
    port.observed (filename host entry.1) entry.2
  preservesNativeStreams : ∀ host (port : PlatformAssumptions host),
    port.sharesStdinCursor ∧ port.preservesChildArgv
  grepRoutesToSearch : ∀ host args, route host (filename host "grep") args = .applet .search args
  grepAlias : ∀ bundled child toolPort, bundled || child →
    (shellAliases bundled child toolPort).lookup "grep" = some "rg"
  failedSearchStatus : ∀ matched, searchExit true matched = 2

theorem verified : FeatureSpec := by
  constructor
  · have each : catalog.all (fun e => dispatch .windows (filename .windows e.1) == some e.2 &&
        dispatch .unix (filename .unix e.1) == some e.2) = true := by decide +kernel
    intro host entry member
    have pair := (List.all_eq_true.mp each) entry member
    simp only [Bool.and_eq_true, beq_iff_eq] at pair
    cases host
    · exact pair.1
    · exact pair.2
  · intro host name args h; simp [route, h]
  · intros; rfl
  · intro host name args applet h notShell
    cases applet <;> simp_all [route]
  · intro host port entry member; exact port.resolvesBundleFirst entry member
  · intro host port; exact ⟨port.sharedStdin, port.childArgv⟩
  · intro host args
    have win : dispatch .windows "grep.exe" = some .search := by decide +kernel
    cases host
    · simp [route, filename, win]
    · rfl
  · intro bundled child toolPort h
    simp [shellAliases, h]
  · intros; rfl

end DL.CommandRuntime
