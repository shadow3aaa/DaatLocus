//! DL.CommandRuntime.Grep: grep CLI semantics over the shared search libraries.
use globset::{GlobBuilder, GlobMatcher};
use grep::{
    matcher::LineTerminator,
    printer::{StandardBuilder, SummaryBuilder, SummaryKind},
    regex::{RegexMatcher, RegexMatcherBuilder},
    searcher::{BinaryDetection, SearcherBuilder, Sink},
};
use std::{
    ffi::OsString,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const HELP: &str = "Usage: grep [OPTIONS] PATTERN [FILE ...]
  -G, -E, -F       basic (default), extended, or fixed-string patterns
  -e PAT, -f FILE  add patterns; repeat to combine alternatives
  -i -v -w -x      ignore case, invert, whole word, whole line
  -n -H -h -o      line numbers, show/hide filenames, only matching text
  -c -l -L -q -s   count, list matching/nonmatching files, quiet, suppress file errors
  -r -R            recurse; -R also follows symlinks inside directories
  --include=GLOB --exclude=GLOB --exclude-dir=GLOB
  -A N -B N -C N   after, before, or both kinds of context
  -m N             limit selected lines per input
  -a -I            treat binary data as text, or skip (default)
  --help --version
Without files, reads stdin (or searches . with -r/-R). -- ends options.
Uses the Rust regex engine; no PCRE, backreferences, or locale collation.";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Dialect {
    #[default]
    Basic,
    Extended,
    Fixed,
}

enum Pattern {
    Inline(String),
    File(PathBuf),
}

#[derive(Default)]
struct Options {
    dialect: Option<Dialect>,
    patterns: Vec<Pattern>,
    paths: Vec<PathBuf>,
    insensitive: bool,
    invert: bool,
    word: bool,
    whole_line: bool,
    numbered: bool,
    filename: Option<bool>,
    only: bool,
    count: bool,
    list: Option<bool>,
    quiet: bool,
    silent: bool,
    recurse: Option<bool>,
    file_rules: Vec<(bool, GlobMatcher)>,
    excluded_dirs: Vec<GlobMatcher>,
    before: usize,
    after: usize,
    max: Option<u64>,
    binary_as_text: bool,
}

enum Command {
    Help,
    Version,
    Search(Box<Options>),
}

#[derive(Clone, Copy)]
enum Flag {
    Short(char),
    BinaryFiles,
    Include,
    Exclude,
    ExcludeDir,
}

impl Flag {
    fn takes_value(self) -> bool {
        !matches!(self, Self::Short(c) if !matches!(c, 'e' | 'f' | 'A' | 'B' | 'C' | 'm'))
    }
}

fn unicode(value: OsString) -> Result<String, String> {
    value
        .into_string()
        .map_err(|_| "expected a Unicode pattern or option value".into())
}

fn parse(args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let mut args = args;
    let mut opts = Options::default();
    let mut operands = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--" {
            operands.extend(args);
            break;
        }
        if arg == "-" || !arg.as_encoded_bytes().starts_with(b"-") {
            operands.push(arg);
            continue;
        }
        let arg = unicode(arg)?;
        if let Some(long) = arg.strip_prefix("--") {
            let (name, attached) = long
                .split_once('=')
                .map_or((long, None), |(a, b)| (a, Some(b)));
            let flag = match name {
                "binary-files" => Flag::BinaryFiles,
                "include" => Flag::Include,
                "exclude" => Flag::Exclude,
                "exclude-dir" => Flag::ExcludeDir,
                "help" if attached.is_none() => return Ok(Command::Help),
                "version" if attached.is_none() => return Ok(Command::Version),
                _ => Flag::Short(match name {
                    "basic-regexp" => 'G',
                    "extended-regexp" => 'E',
                    "fixed-strings" => 'F',
                    "regexp" => 'e',
                    "file" => 'f',
                    "ignore-case" => 'i',
                    "invert-match" => 'v',
                    "word-regexp" => 'w',
                    "line-regexp" => 'x',
                    "line-number" => 'n',
                    "with-filename" => 'H',
                    "no-filename" => 'h',
                    "only-matching" => 'o',
                    "count" => 'c',
                    "files-with-matches" => 'l',
                    "files-without-match" => 'L',
                    "quiet" | "silent" => 'q',
                    "no-messages" => 's',
                    "recursive" => 'r',
                    "dereference-recursive" => 'R',
                    "after-context" => 'A',
                    "before-context" => 'B',
                    "context" => 'C',
                    "max-count" => 'm',
                    "text" => 'a',
                    _ => return Err(format!("unsupported option: --{name}")),
                }),
            };
            let value = option_value(flag, attached, &mut args, &format!("--{name}"))?;
            opts.flag(flag, value)?;
        } else {
            let cluster = &arg[1..];
            for (i, c) in cluster.char_indices() {
                let flag = Flag::Short(c);
                if flag.takes_value() {
                    let rest = &cluster[i + c.len_utf8()..];
                    let value = option_value(
                        flag,
                        (!rest.is_empty()).then_some(rest),
                        &mut args,
                        &format!("-{c}"),
                    )?;
                    opts.flag(flag, value)?;
                    break;
                }
                opts.flag(flag, None)?;
            }
        }
    }
    let mut operands = operands.into_iter();
    if opts.patterns.is_empty() {
        let first = operands
            .next()
            .ok_or("a pattern is required (see grep --help)")?;
        opts.patterns.push(Pattern::Inline(unicode(first)?));
    }
    opts.paths = operands.map(PathBuf::from).collect();
    if opts.paths.is_empty() {
        opts.paths
            .push(if opts.recurse.is_some() { "." } else { "-" }.into());
    }
    Ok(Command::Search(Box::new(opts)))
}

fn option_value(
    flag: Flag,
    attached: Option<&str>,
    args: &mut impl Iterator<Item = OsString>,
    name: &str,
) -> Result<Option<OsString>, String> {
    if flag.takes_value() {
        attached
            .map(OsString::from)
            .or_else(|| args.next())
            .map(Some)
            .ok_or_else(|| format!("{name} requires a value"))
    } else if attached.is_some() {
        Err(format!("{name} does not take a value"))
    } else {
        Ok(None)
    }
}

fn number<T: std::str::FromStr>(value: OsString) -> Result<T, String> {
    let value = unicode(value)?;
    value
        .parse()
        .map_err(|_| format!("invalid nonnegative number: {value}"))
}

impl Options {
    fn flag(&mut self, flag: Flag, value: Option<OsString>) -> Result<(), String> {
        let value = || value.ok_or_else(|| "option requires a value".to_owned());
        let flag = match flag {
            Flag::Short(c) => c,
            Flag::BinaryFiles => {
                self.binary_as_text = match unicode(value()?)?.as_str() {
                    "text" => true,
                    "without-match" => false,
                    _ => return Err("expected --binary-files=text or without-match".into()),
                };
                return Ok(());
            }
            Flag::Include | Flag::Exclude | Flag::ExcludeDir => {
                let glob = GlobBuilder::new(&unicode(value()?)?)
                    .literal_separator(true)
                    .build()
                    .map_err(|e| e.to_string())?
                    .compile_matcher();
                if matches!(flag, Flag::ExcludeDir) {
                    self.excluded_dirs.push(glob);
                } else {
                    self.file_rules.push((matches!(flag, Flag::Include), glob));
                }
                return Ok(());
            }
        };
        match flag {
            'G' | 'E' | 'F' => {
                let next = match flag {
                    'E' => Dialect::Extended,
                    'F' => Dialect::Fixed,
                    _ => Dialect::Basic,
                };
                if self.dialect.is_some_and(|current| current != next) {
                    return Err("conflicting matcher modes (-G, -E, -F)".into());
                }
                self.dialect = Some(next);
            }
            'e' => self.patterns.push(Pattern::Inline(unicode(value()?)?)),
            'f' => self.patterns.push(Pattern::File(value()?.into())),
            'i' => self.insensitive = true,
            'v' => self.invert = true,
            'w' => self.word = true,
            'x' => self.whole_line = true,
            'n' => self.numbered = true,
            'H' | 'h' => self.filename = Some(flag == 'H'),
            'o' => self.only = true,
            'c' => self.count = true,
            'l' | 'L' => self.list = Some(flag == 'l'),
            'q' => self.quiet = true,
            's' => self.silent = true,
            'r' | 'R' => self.recurse = Some(flag == 'R'),
            'A' => self.after = number(value()?)?,
            'B' => self.before = number(value()?)?,
            'C' => {
                self.before = number(value()?)?;
                self.after = self.before;
            }
            'm' => self.max = Some(number(value()?)?),
            'a' | 'I' => self.binary_as_text = flag == 'a',
            _ => return Err(format!("unsupported option: -{flag}")),
        }
        Ok(())
    }

    fn matcher(&self) -> Result<RegexMatcher, String> {
        let dialect = self.dialect.unwrap_or_default();
        let mut patterns = Vec::new();
        for source in &self.patterns {
            match source {
                Pattern::Inline(text) => patterns.extend(text.split('\n').map(str::to_owned)),
                Pattern::File(path) => {
                    let text = if path == Path::new("-") {
                        let mut text = String::new();
                        io::stdin().lock().read_to_string(&mut text).map(|_| text)
                    } else {
                        fs::read_to_string(path)
                    };
                    let text = text.map_err(|e| format!("{}: {e}", path.display()))?;
                    patterns.extend(text.lines().map(str::to_owned));
                }
            }
        }
        if dialect != Dialect::Fixed {
            for pattern in &mut patterns {
                *pattern = regex_pattern(pattern, dialect)?;
            }
        }
        let mut builder = RegexMatcherBuilder::new();
        builder
            .fixed_strings(dialect == Dialect::Fixed)
            .case_insensitive(self.insensitive)
            .word(self.word && !self.whole_line)
            .whole_line(self.whole_line)
            .multi_line(true)
            .line_terminator(Some(b'\n'))
            .crlf(cfg!(windows));
        // Zero patterns are not the same as one empty pattern, including
        // when case folding switches the library to its regex parser.
        if patterns.is_empty() {
            return builder
                .fixed_strings(false)
                .build("[a&&b]")
                .map_err(|e| e.to_string());
        }
        builder.build_many(&patterns).map_err(|e| e.to_string())
    }

    fn accepts_file(&self, path: &Path) -> bool {
        self.file_rules
            .iter()
            .rev()
            .find_map(|(include, glob)| {
                glob.is_match(path.file_name().unwrap_or_default())
                    .then_some(*include)
            })
            .unwrap_or_else(|| self.file_rules.first().is_none_or(|(include, _)| !include))
    }
}

/// Translate BRE metacharacters and the POSIX bracket conventions, without
/// evaluating input as shell code or substituting a system regex command.
fn regex_pattern(pattern: &str, dialect: Dialect) -> Result<String, String> {
    let basic = dialect == Dialect::Basic;
    let mut rest = pattern;
    let mut out = String::new();
    let mut branch_start = true;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '[' => {
                out.push('[');
                if let Some(tail) = rest.strip_prefix('^') {
                    out.push('^');
                    rest = tail;
                }
                if let Some(tail) = rest.strip_prefix(']') {
                    out.push_str(r"\]");
                    rest = tail;
                }
                loop {
                    if rest.starts_with("[:") {
                        let end = rest.find(":]").ok_or("unclosed character class")? + 2;
                        out.push_str(&rest[..end]);
                        rest = &rest[end..];
                        continue;
                    }
                    if rest.starts_with("[.") || rest.starts_with("[=") {
                        return Err("collating and equivalence classes are not supported".into());
                    }
                    let ch = rest.chars().next().ok_or("unclosed bracket expression")?;
                    rest = &rest[ch.len_utf8()..];
                    if matches!(ch, '[' | '\\' | '&' | '~') {
                        out.push('\\');
                    }
                    out.push(ch);
                    if ch == ']' {
                        break;
                    }
                }
            }
            '\\' => {
                let ch = rest.chars().next().ok_or("trailing backslash in pattern")?;
                rest = &rest[ch.len_utf8()..];
                match ch {
                    '0'..='9' => return Err("backreferences are not supported".into()),
                    '<' => out.push_str(r"\b{start}"),
                    '>' => out.push_str(r"\b{end}"),
                    '(' | ')' | '+' | '?' | '|' | '{' | '}' if basic => out.push(ch),
                    _ => {
                        out.push('\\');
                        out.push(ch);
                    }
                }
                branch_start = basic && matches!(ch, '(' | '|');
                continue;
            }
            '(' if !basic && rest.starts_with('?') => {
                return Err("non-POSIX group syntax is not supported".into());
            }
            '(' | ')' | '+' | '?' | '|' | '{' | '}' if basic => {
                out.push('\\');
                out.push(c);
            }
            '^' | '*' if basic && (c == '^') != branch_start => {
                out.push('\\');
                out.push(c);
            }
            '$' if basic
                && !rest.is_empty()
                && !rest.starts_with(r"\)")
                && !rest.starts_with(r"\|") =>
            {
                out.push_str(r"\$")
            }
            _ => out.push(c),
        }
        branch_start = !basic && matches!(c, '(' | '|');
    }
    Ok(out)
}

fn search_one<S: Sink<Error = io::Error>>(
    searcher: &mut grep::searcher::Searcher,
    matcher: &RegexMatcher,
    path: &Path,
    sink: &mut S,
) -> io::Result<()> {
    if path == Path::new("-") {
        searcher.search_reader(matcher, io::stdin().lock(), sink)
    } else {
        searcher.search_path(matcher, path, sink)
    }
}

fn search(opts: Options, out: &mut impl Write) -> Result<i32, String> {
    let matcher = opts.matcher()?;
    let with_path = opts.filename.unwrap_or_else(|| {
        opts.paths.len() > 1
            || (opts.recurse.is_some()
                && opts
                    .paths
                    .iter()
                    .any(|path| path != Path::new("-") && path.is_dir()))
    });
    let summary = if opts.quiet {
        Some(SummaryKind::QuietWithMatch)
    } else if let Some(with_match) = opts.list {
        Some(if with_match {
            SummaryKind::PathWithMatch
        } else {
            SummaryKind::PathWithoutMatch
        })
    } else if opts.count {
        Some(SummaryKind::Count)
    } else if opts.only && opts.invert {
        Some(SummaryKind::QuietWithMatch)
    } else {
        None
    };
    let context = summary.is_none() && !opts.only;
    let mut searcher = SearcherBuilder::new()
        .line_terminator(if cfg!(windows) {
            LineTerminator::crlf()
        } else {
            LineTerminator::byte(b'\n')
        })
        .line_number(opts.numbered)
        .invert_match(opts.invert)
        .max_matches(opts.max)
        .before_context(if context { opts.before } else { 0 })
        .after_context(if context { opts.after } else { 0 })
        .binary_detection(if opts.binary_as_text {
            BinaryDetection::none()
        } else {
            BinaryDetection::quit(b'\0')
        })
        .build();
    let mut failed = false;
    let mut matched = false;
    for root in &opts.paths {
        let inputs: Box<dyn Iterator<Item = Result<PathBuf, _>>> = if let Some(follow) =
            opts.recurse
            && root != Path::new("-")
            && root.is_dir()
        {
            let exclusions = opts.excluded_dirs.clone();
            Box::new(
                ignore::WalkBuilder::new(root)
                    .standard_filters(false)
                    .follow_links(follow)
                    .filter_entry(move |entry| {
                        entry.depth() == 0
                            || !entry.file_type().is_some_and(|ty| ty.is_dir())
                            || !exclusions
                                .iter()
                                .any(|glob| glob.is_match(entry.file_name()))
                    })
                    .build()
                    .filter_map(|entry| match entry {
                        Ok(entry) if entry.file_type().is_some_and(|ty| ty.is_file()) => {
                            Some(Ok(entry.into_path()))
                        }
                        Ok(_) => None,
                        Err(e) => Some(Err(e)),
                    }),
            )
        } else {
            Box::new(std::iter::once(Ok(root.clone())))
        };
        for input in inputs {
            let outcome = (|| -> Result<bool, Box<dyn std::error::Error>> {
                let path = input?;
                let stdin = path == Path::new("-");
                if !stdin && !opts.accepts_file(&path) {
                    return Ok(false);
                }
                let label = if stdin {
                    Path::new("(standard input)")
                } else {
                    &path
                };
                if !stdin && path.is_dir() {
                    return Err(format!("{}: is a directory", path.display()).into());
                }
                let found = if let Some(kind) = summary {
                    let mut printer = SummaryBuilder::new()
                        .kind(kind)
                        .path(with_path)
                        .exclude_zero(false)
                        .build_no_color(&mut *out);
                    let mut sink = printer.sink_with_path(&matcher, label);
                    search_one(&mut searcher, &matcher, &path, &mut sink)?;
                    // The library's -L sink reports whether it printed a file;
                    // grep's status still describes whether it selected a line.
                    sink.has_match() != matches!(kind, SummaryKind::PathWithoutMatch)
                } else {
                    let mut printer = StandardBuilder::new()
                        .path(with_path)
                        .only_matching(opts.only)
                        .build_no_color(&mut *out);
                    let mut sink = printer.sink_with_path(&matcher, label);
                    search_one(&mut searcher, &matcher, &path, &mut sink)?;
                    sink.has_match()
                };
                Ok(found)
            })();
            match outcome {
                Ok(true) if opts.quiet => return Ok(0),
                Ok(found) => matched |= found,
                Err(error) => {
                    failed = true;
                    if !opts.silent {
                        eprintln!("grep: {error}");
                    }
                }
            }
        }
    }
    Ok(if failed { 2 } else { i32::from(!matched) })
}

pub(super) fn run(args: impl Iterator<Item = OsString>) -> i32 {
    let result = match parse(args) {
        Ok(Command::Help) => {
            println!("{HELP}");
            return 0;
        }
        Ok(Command::Version) => {
            println!("dl embedded grep {}", env!("CARGO_PKG_VERSION"));
            return 0;
        }
        Ok(Command::Search(opts)) => search(*opts, &mut io::stdout().lock()),
        Err(error) => Err(error),
    };
    result.unwrap_or_else(|error| {
        eprintln!("grep: {error}");
        2
    })
}
