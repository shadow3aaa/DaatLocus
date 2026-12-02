//! Small command-line adapter over ripgrep's public library interfaces.
use grep::{
    printer::StandardBuilder,
    regex::RegexMatcherBuilder,
    searcher::{BinaryDetection, SearcherBuilder},
};
use std::{
    ffi::OsString,
    io::{self, IsTerminal, Write},
    path::PathBuf,
};

#[derive(Default)]
struct Options {
    patterns: Vec<String>,
    paths: Vec<PathBuf>,
    globs: Vec<String>,
    fixed: bool,
    insensitive: bool,
    smart: bool,
    lines: bool,
    invert: bool,
    files: bool,
    quiet: bool,
    hidden: bool,
    no_ignore: bool,
}

fn options(mut args: impl Iterator<Item = OsString>) -> Result<Option<Options>, String> {
    let mut options = Options::default();
    let mut operands = Vec::new();
    let mut flags = true;
    while let Some(word) = args.next() {
        if !flags || word == "-" || !word.as_encoded_bytes().starts_with(b"-") {
            operands.push(word);
            continue;
        }
        match word.to_str().unwrap_or("") {
            "--" => flags = false,
            "-e" | "--regexp" | "-g" | "--glob" => {
                let operand = args
                    .next()
                    .and_then(|s| s.into_string().ok())
                    .ok_or_else(|| {
                        format!("{} requires a Unicode value", word.to_string_lossy())
                    })?;
                if word == "-e" || word == "--regexp" {
                    options.patterns.push(operand);
                } else {
                    options.globs.push(operand);
                }
            }
            "-F" | "--fixed-strings" => options.fixed = true,
            "-i" | "--ignore-case" => options.insensitive = true,
            "-S" | "--smart-case" => options.smart = true,
            "-n" | "--line-number" => options.lines = true,
            "-N" | "--no-line-number" => options.lines = false,
            "-v" | "--invert-match" => options.invert = true,
            "-l" | "--files-with-matches" => options.files = true,
            "-q" | "--quiet" => options.quiet = true,
            "--hidden" => options.hidden = true,
            "--no-ignore" => options.no_ignore = true,
            "-h" | "--help" => {
                println!(
                    "Usage: rg [OPTIONS] PATTERN [PATH ...]\nSupported: -e, -F, -i, -S, -n, -N, -v, -l, -q, --hidden, --no-ignore, -g, --\nUses ripgrep libraries, not the complete ripgrep CLI."
                );
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("dl embedded rg (grep 0.4.1)");
                return Ok(None);
            }
            _ => return Err(format!("unsupported option: {}", word.to_string_lossy())),
        }
    }
    let mut operands = operands.into_iter();
    if options.patterns.is_empty() {
        options.patterns.push(
            operands
                .next()
                .and_then(|p| p.into_string().ok())
                .ok_or_else(|| "a Unicode pattern is required".to_owned())?,
        );
    }
    options.paths.extend(operands.map(PathBuf::from));
    if options.paths.is_empty() {
        options
            .paths
            .push(if io::stdin().is_terminal() { "." } else { "-" }.into());
    }
    Ok(Some(options))
}

fn search(options: Options, out: &mut impl Write) -> Result<i32, Box<dyn std::error::Error>> {
    let matcher = RegexMatcherBuilder::new()
        .fixed_strings(options.fixed)
        .case_insensitive(options.insensitive)
        .case_smart(options.smart)
        .build_many(&options.patterns)?;
    let glob_root = std::env::current_dir()?;
    let mut globs = ignore::overrides::OverrideBuilder::new(glob_root);
    for glob in &options.globs {
        globs.add(glob)?;
    }
    let globs = globs.build()?;
    let with_path = options.paths.len() > 1 || options.paths.iter().any(|path| path.is_dir());
    let mut matched = false;
    let mut failed = false;
    for root in &options.paths {
        let input = root.as_os_str() == "-";
        let files = if input {
            Box::new(std::iter::once(Ok(root.clone())))
                as Box<dyn Iterator<Item = Result<PathBuf, ignore::Error>>>
        } else {
            let mut walk = ignore::WalkBuilder::new(root);
            walk.hidden(!options.hidden)
                .ignore(!options.no_ignore)
                .git_ignore(!options.no_ignore)
                .git_global(!options.no_ignore)
                .git_exclude(!options.no_ignore)
                .parents(!options.no_ignore)
                .overrides(globs.clone());
            Box::new(walk.build().filter_map(|entry| match entry {
                Ok(file) if file.file_type().is_some_and(|kind| kind.is_file()) => {
                    Some(Ok(file.into_path()))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            }))
        };
        for path in files {
            let path = match path {
                Ok(path) => path,
                Err(error) => {
                    eprintln!("rg: {error}");
                    failed = true;
                    continue;
                }
            };
            let searcher = &mut SearcherBuilder::new()
                .line_number(options.lines)
                .invert_match(options.invert)
                .binary_detection(if input {
                    BinaryDetection::none()
                } else {
                    BinaryDetection::quit(b'\0')
                })
                .build();
            let found = if options.quiet || options.files {
                let mut found = false;
                let sink = grep::searcher::sinks::Bytes(|_, _| {
                    found = true;
                    Ok(false)
                });
                if input {
                    searcher.search_reader(&matcher, io::stdin().lock(), sink)?;
                } else {
                    searcher.search_path(&matcher, &path, sink)?;
                }
                if options.files && !options.quiet && found {
                    writeln!(out, "{}", path.display())?;
                }
                found
            } else {
                let mut printer = StandardBuilder::new().build_no_color(&mut *out);
                if with_path {
                    let mut sink = printer.sink_with_path(&matcher, &path);
                    if input {
                        searcher.search_reader(&matcher, io::stdin().lock(), &mut sink)?;
                    } else {
                        searcher.search_path(&matcher, &path, &mut sink)?;
                    }
                    sink.has_match()
                } else {
                    let mut sink = printer.sink(&matcher);
                    if input {
                        searcher.search_reader(&matcher, io::stdin().lock(), &mut sink)?;
                    } else {
                        searcher.search_path(&matcher, &path, &mut sink)?;
                    }
                    sink.has_match()
                }
            };
            matched |= found;
            if found && options.quiet {
                return Ok(if failed { 2 } else { 0 });
            }
        }
    }
    Ok(if failed {
        2
    } else if matched {
        0
    } else {
        1
    })
}

pub(super) fn run(args: impl Iterator<Item = OsString>) -> i32 {
    let result = match options(args) {
        Ok(Some(options)) => search(options, &mut io::stdout().lock()),
        Ok(None) => return 0,
        Err(error) => Err(error.into()),
    };
    match result {
        Ok(status) => status,
        Err(error) => {
            eprintln!("rg: {error}");
            2
        }
    }
}
