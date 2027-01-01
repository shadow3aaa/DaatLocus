import DL.AgentWebFetch
import DL.AgentWebSearch

namespace DL.CommandRuntime

inductive Host where | windows | unix
  deriving DecidableEq

inductive Applet where
  | shell (posix : Bool)
  | utility (name : String)
  | find | xargs | search | grep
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
   ("rg", .search), ("grep", .grep), ("find", .find), ("xargs", .xargs)] ++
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

/-- Bash tool commands are published per launch and dispatched through the
    launch-private tool port rather than the fixed applet catalog. MCP command
    names are dynamic, so every `mcp__` alias routes to the port too; the
    backend still checks whether the command is offered on that launch. -/
def toolCommands : List String :=
  ["tools", "github", "mcp", AgentWebSearch.alias, AgentWebFetch.alias]

def toolPort (name : String) : Option String :=
  if toolCommands.contains name || name.startsWith "mcp__" then some name else none

/-- Publication stages the trusted executable in a fresh private directory,
    then creates one native directory entry per catalog name. A failure
    publishes no handle. The caller keeps the directory owned while in use. -/
def entries (host : Host) : List String := catalog.map (fun entry => filename host entry.1)

def commandPath (bundle : String) (inherited : List String) : List String := bundle :: inherited

inductive BundleAction where
  | reuseInstalled
  | installFromStaging
  deriving DecidableEq

def bundleSubdir (digest : String) : String := "bundles/bundle-" ++ digest
def launchesSubdir : String := "launches"

/-- A persistent bundle keyed by its executable digest is reused when its
    primary binary and published catalog entries are intact; missing or
    mismatched state reinstalls via a sibling staging directory under the
    application-owned command root rather than OS shared temp storage. -/
def selectBundleAction (primaryIntact catalogIntact : Bool) : BundleAction :=
  if primaryIntact && catalogIntact then .reuseInstalled else .installFromStaging

/-- A bundled invocation or a child from the same bundle installs aliases
    after reading shell options and before reading user code. In particular,
    plain `grep` must not select Rubash's separate inline pipeline filter.
    Alias targets are absolute paths to the named bundle applet, not a new
    occurrence of the alias in the shell source. -/
def shellAliases (bundled sameBundleChild toolPort : Bool) : List (String × String) :=
  (if bundled || sameBundleChild then [("grep", "grep")] else []) ++
  (if bundled && toolPort then [("head", "head"), ("cat", "cat"), ("wc", "wc")] else [])

/-- Opt-in in-process file utilities for high-fork-cost environments (e.g.
    WASM Linux). Defaults to `false` on native hosts; `shellAliases` still
    overrides `grep` and tool-port-observed stages regardless of this flag. -/
def inProcessFileBuiltins (fastMode : Bool) : Bool := fastMode

theorem defaultDisablesFileBuiltins : inProcessFileBuiltins false = false := rfl

theorem toolPortOverridesCat : (shellAliases true false true).lookup "cat" = some "cat" := by
  decide +kernel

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
  | tool (name : String) (args : List String)
  | unknown
  deriving DecidableEq

def route (host : Host) (basename : String) (args : List String) : Route :=
  let name := normalize host basename
  match toolPort name with
  | some tool => .tool tool args
  | none =>
    match lookup name with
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

namespace Grep

inductive Dialect where | basic | extended | fixed
  deriving DecidableEq

def dialect : Char → Option Dialect
  | 'G' => some .basic
  | 'E' => some .extended
  | 'F' => some .fixed
  | _ => none

def selectDialect (current : Option Dialect) (next : Dialect) : Option Dialect :=
  if current = none ∨ current = some next then some next else none

/-- A bare invocation reads stdin, not cwd; recursion explicitly changes
    that default. A lone dash still names stdin even with recursion enabled. -/
def inputs (recursive : Bool) (paths : List String) : List String :=
  if paths.isEmpty then [if recursive then "." else "-"] else paths

def withFilename (flag : Option Bool) (walksDirectory : Bool) (count : Nat) : Bool :=
  flag.getD (walksDirectory || count > 1)

inductive Output where | quiet | files (withMatch : Bool) | count | lines
  deriving DecidableEq

def output (quiet : Bool) (files : Option Bool) (count : Bool) : Output :=
  if quiet then .quiet else match files with
  | some withMatch => .files withMatch
  | none => if count then .count else .lines

def exit (quiet failed selected : Bool) : Nat :=
  if quiet && selected then 0 else searchExit failed selected

def accepts (invert matched : Bool) : Bool := invert != matched

/-- BRE treats bare grouping, alternation, intervals, plus and question as
    literal. The escaped forms are operators (GNU BRE extensions included). -/
def breSpecial : Char → Bool
  | '(' | ')' | '+' | '?' | '|' | '{' | '}' => true
  | _ => false

def regexToken (mode : Dialect) (escaped : Bool) (c : Char) : String :=
  if mode = .basic ∧ breSpecial c = true then
    (if escaped then "" else "\\") ++ String.singleton c
  else (if escaped then "\\" else "") ++ String.singleton c

theorem modeConflict {a b : Dialect} (h : a ≠ b) : selectDialect (some a) b = none := by
  simp [selectDialect, h]

theorem normalError (selected : Bool) : exit false true selected = 2 := by
  simp [exit, searchExit]

theorem quietSelection (failed : Bool) : exit true failed true = 0 := rfl

theorem quietOutput (files : Option Bool) (count : Bool) : output true files count = .quiet := rfl

theorem basicAlternation : regexToken .basic false '|' = "\\|" ∧ regexToken .basic true '|' = "|" := by
  simp only [regexToken, breSpecial, and_self, ite_eq_left, Bool.false_eq_true, ite_false]
  decide +kernel

/- The applet has its own CLI: clustered short options, argument-taking
   options terminate a cluster, `--` terminates flags, and `-e`/`-f` supply
   newline-delimited pattern alternatives (an empty pattern file selects
   nothing). The default is BRE; ERE and fixed mode are explicit. The
   ripgrep library supplies the matcher/searcher, not the rg CLI or GNU regex
   engine: no PCRE, backreferences, or locale-specific collation. Binary
   inputs can be treated as text or skipped; no flag grants filesystem access.
   Recursive walking ignores neither dotfiles nor ignore files, filters paths
   by explicit globs only, and follows descendant symlinks only with `-R`.
   Quiet takes precedence over file listing, which takes precedence over
   counts and line output. `-L` still uses selected lines for the exit status,
   not whether a filename was printed. Each unreadable data input is reported (unless `-s`)
   without preventing later inputs from being searched. -/

end Grep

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
  /-- A real aliased grep stage receives its clustered flags and pipe input
      intact and emits selected lines to the next native stage. -/
  relaysGrepPipeline : Prop
  grepPipeline : relaysGrepPipeline

structure FeatureSpec : Prop where
  publishedDispatch : ∀ host entry, entry ∈ catalog →
    dispatch host (filename host entry.1) = some entry.2
  noUnknownFallback : ∀ host name args, dispatch host name = none →
    toolPort (normalize host name) = none → route host name args = .unknown
  prependsBundle : ∀ dir inherited, commandPath dir inherited = dir :: inherited
  ordinaryAppletArgs : ∀ host name args applet, dispatch host name = some applet →
    (∀ posix, applet ≠ .shell posix) → toolPort (normalize host name) = none →
    route host name args = .applet applet args
  toolRoutes : ∀ host name args tool, toolPort (normalize host name) = some tool →
    route host name args = .tool tool args
  webFetchRoutes : ∀ host args,
    route host (filename host AgentWebFetch.alias) args =
      .tool AgentWebFetch.alias args
  webSearchRoutes : ∀ host args,
    route host (filename host AgentWebSearch.alias) args =
      .tool AgentWebSearch.alias args
  toolsRoute : ∀ host args,
    route host (filename host "tools") args = .tool "tools" args
  resolvesNative : ∀ host (port : PlatformAssumptions host) entry, entry ∈ catalog →
    port.observed (filename host entry.1) entry.2
  preservesNativeStreams : ∀ host (port : PlatformAssumptions host),
    port.sharesStdinCursor ∧ port.preservesChildArgv
  grepRoutesIndependently : ∀ host args, route host (filename host "grep") args = .applet .grep args
  grepAlias : ∀ bundled child toolPort, bundled || child →
    (shellAliases bundled child toolPort).lookup "grep" = some "grep"
  grepNativePipeline : ∀ host (port : PlatformAssumptions host), port.relaysGrepPipeline
  grepModesExclusive : ∀ a b, a ≠ b → Grep.selectDialect (some a) b = none
  grepStdinDefault : Grep.inputs false [] = ["-"]
  grepQuietWins : ∀ failed, Grep.exit true failed true = 0
  failedSearchStatus : ∀ matched, searchExit true matched = 2
  bundleReusedWhenIntact : selectBundleAction true true = .reuseInstalled
  missingPrimaryReinstalls : ∀ catalog, selectBundleAction false catalog = .installFromStaging
  missingCatalogReinstalls : ∀ primary, selectBundleAction primary false = .installFromStaging
  bundleDisjointFromLaunches : ∀ digest, bundleSubdir digest ≠ launchesSubdir
  defaultFileBuiltinsOff : inProcessFileBuiltins false = false
  toolPortKeepsCatAlias : (shellAliases true false true).lookup "cat" = some "cat"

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
  · intro host name args missing noTool
    cases h : lookup (normalize host name) <;> simp_all [route, dispatch]
  · intros; rfl
  · intro host name args applet found notShell noTool
    simp only [dispatch] at found
    simp only [route, noTool]
    rw [found]
    cases applet <;> simp_all
  · intro host name args tool found
    simp [route, found]
  · intro host args
    have port : toolPort AgentWebFetch.alias = some AgentWebFetch.alias := by decide +kernel
    cases host
    · have norm : normalize .windows (filename .windows AgentWebFetch.alias) =
          AgentWebFetch.alias := by decide +kernel
      simp [route, norm, port]
    · simp [route, normalize, filename, port]
  · intro host args
    have port : toolPort AgentWebSearch.alias = some AgentWebSearch.alias := by decide +kernel
    cases host
    · have norm : normalize .windows (filename .windows AgentWebSearch.alias) =
          AgentWebSearch.alias := by decide +kernel
      simp [route, norm, port]
    · simp [route, normalize, filename, port]
  · intro host args
    have port : toolPort "tools" = some "tools" := by decide +kernel
    cases host
    · have norm : normalize .windows (filename .windows "tools") = "tools" := by
        decide +kernel
      simp [route, norm, port]
    · simp [route, normalize, filename, port]
  · intro host port entry member; exact port.resolvesBundleFirst entry member
  · intro host port; exact ⟨port.sharedStdin, port.childArgv⟩
  · intro host args
    have noTool : toolPort "grep" = none := by decide +kernel
    have grepApp : lookup "grep" = some .grep := by decide +kernel
    cases host
    · have norm : normalize .windows (filename .windows "grep") = "grep" := by
        decide +kernel
      simp [route, norm, noTool, grepApp]
    · simp [route, normalize, filename, noTool, grepApp]
  · intro bundled child toolPort h
    simp [shellAliases, h]
  · intro host port; exact port.grepPipeline
  · intro a b h; exact Grep.modeConflict h
  · rfl
  · exact Grep.quietSelection
  · intros; rfl
  · rfl
  · intro catalog; cases catalog <;> rfl
  · intro primary; cases primary <;> rfl
  · intro digest h
    have := congrArg (fun s => s.toList.head?) h
    simp [bundleSubdir, launchesSubdir] at this
  · exact defaultDisablesFileBuiltins
  · exact toolPortOverridesCat

end DL.CommandRuntime
