use rubash::{Executor, invocation::ShellInvocation, script_driver as driver};
use std::{
    env,
    ffi::OsString,
    io::{self, IsTerminal},
    sync::atomic::Ordering,
};

#[cfg(windows)]
#[path = "conpty.rs"]
mod conpty;

pub(super) fn run(mut args: Vec<OsString>, posix: bool) -> i32 {
    let mode = args.get(1).and_then(|arg| arg.to_str());
    let internal = matches!(
        mode,
        Some("--dl-command-bundle" | "--dl-command-pty" | "--dl-command-pty-child")
    );
    let pty_child = cfg!(windows) && mode == Some("--dl-command-pty-child");
    let tool_port =
        if internal && (5..=6).contains(&args.len()) && args[args.len() - 2] == "--dl-tool-port" {
            let path = args.pop().unwrap();
            args.pop();
            Some(path)
        } else {
            None
        };
    let host_path = internal && args.len() == 4 && args[3] == crate::HOST_PATH_ARG;
    if host_path {
        args.pop();
    }
    #[cfg(windows)]
    if args.get(1).is_some_and(|arg| arg == "--dl-command-pty") {
        return match conpty::run(&args, tool_port.as_deref(), host_path) {
            Ok(code) => code,
            Err(error) => {
                eprintln!("bash: ConPTY unavailable: {error}");
                126
            }
        };
    }
    #[cfg(windows)]
    let args = if pty_child {
        if conpty::bind_standard_console().is_err()
            || !(io::stdin().is_terminal()
                && io::stdout().is_terminal()
                && io::stderr().is_terminal())
        {
            return conpty::ATTACH_FAILED;
        }
        let mut args = args;
        args[1] = "--dl-command-bundle".into();
        args
    } else {
        args
    };
    #[cfg(target_os = "linux")]
    {
        let mut rlim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if unsafe { libc::getrlimit(libc::RLIMIT_STACK, &mut rlim) } == 0 {
            const MIN_STACK: libc::rlim_t = 16 * 1024 * 1024;
            const TARGET_STACK: libc::rlim_t = 32 * 1024 * 1024;
            if rlim.rlim_cur < MIN_STACK && rlim.rlim_cur != libc::RLIM_INFINITY {
                let desired = if rlim.rlim_max == libc::RLIM_INFINITY {
                    TARGET_STACK
                } else {
                    TARGET_STACK.min(rlim.rlim_max)
                };
                if desired > rlim.rlim_cur {
                    rlim.rlim_cur = desired;
                    if unsafe { libc::setrlimit(libc::RLIMIT_STACK, &rlim) } != 0 {
                        let _ = unsafe { libc::getrlimit(libc::RLIMIT_STACK, &mut rlim) };
                    }
                }
            }
            if rlim.rlim_cur == libc::RLIM_INFINITY || rlim.rlim_cur >= MIN_STACK {
                return evaluate(args, posix, tool_port, host_path, pty_child);
            }
        }
    }
    #[cfg(target_pointer_width = "32")]
    const STACK_SIZE: usize = 16 * 1024 * 1024;
    #[cfg(not(target_pointer_width = "32"))]
    const STACK_SIZE: usize = 128 * 1024 * 1024;
    let result = std::thread::Builder::new()
        .name("dl-rubash".into())
        .stack_size(STACK_SIZE)
        .spawn(move || evaluate(args, posix, tool_port, host_path, pty_child));
    match result {
        Ok(thread) => thread.join().unwrap_or(1),
        Err(error) => {
            eprintln!("bash: {error}");
            1
        }
    }
}

fn evaluate(
    args: Vec<OsString>,
    posix: bool,
    tool_port: Option<OsString>,
    host_path: bool,
    pty_child: bool,
) -> i32 {
    let Ok(mut words) = args
        .into_iter()
        .map(OsString::into_string)
        .collect::<Result<Vec<_>, _>>()
    else {
        eprintln!("bash: arguments must be Unicode");
        return 2;
    };
    let bundle_source = if words
        .get(1)
        .is_some_and(|word| word == "--dl-command-bundle")
    {
        if words.len() != 3 {
            eprintln!("bash: expected exactly one bundled command operand");
            return 2;
        }
        Some(std::mem::replace(&mut words[2], ":".into()))
    } else {
        None
    };
    let bundled = bundle_source.is_some();
    if bundled {
        words[1] = "-c".into();
    }
    rubash::locale::init_locale();
    rubash::invocation::materialize_command_file(&mut words);
    driver::consume_background_wrapper_handshake(&mut words);
    let mut invocation = match ShellInvocation::parse(&words[1..]) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("bash: {error}");
            return 2;
        }
    };
    if let Some(source) = bundle_source {
        invocation.command = Some(source);
    }
    if invocation.login
        || invocation.rc_file.is_some()
        || invocation.pretty_print
        || invocation.dump_strings
    {
        eprintln!("bash: login, custom startup files and source-dump modes are not supported");
        return 2;
    }
    invocation.posix |= posix;
    let interactive = invocation.command.is_none()
        && invocation.script.is_none()
        && (invocation.interactive || (io::stdin().is_terminal() && io::stderr().is_terminal()));
    invocation.interactive |= interactive;

    let mut executor = Executor::new_process_exit();
    // DL.CommandRuntime.inProcessFileBuiltins: disabled by default on native hosts;
    // opt-in via DL_FAST_INPROCESS_BUILTINS=1 in high-fork-cost environments.
    let fast_file_builtins =
        env::var_os("DL_FAST_INPROCESS_BUILTINS").is_some_and(|v| !v.is_empty() && v != "0");
    executor.set_external_file_builtins_enabled(fast_file_builtins);
    // A private mount namespace need not mount procfs. The trusted launcher
    // supplies the absolute argv[0], and nested invocations can use $BASH.
    let image = match env::current_exe().or_else(|error| {
        let argv0 = std::path::PathBuf::from(&words[0]);
        if argv0.is_absolute() {
            return Ok(argv0);
        }
        env::var_os("DL_BUNDLED_SHELL")
            .map(std::path::PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or(error)
    }) {
        Ok(image) => image,
        Err(error) => {
            eprintln!("bash: could not locate the embedded shell: {error}");
            return 126;
        }
    };
    executor.set_compatible_shell_path(&image);
    let same_bundle_child = env::var_os("DL_BUNDLED_SHELL")
        .map(std::path::PathBuf::from)
        .is_some_and(|path| path.is_absolute() && path.parent() == image.parent());
    let shell = rubash::executor::shell_pwd_display_path(&image.to_string_lossy());
    executor.export_env("SHELL", &shell);
    executor.export_env("BASH", &shell);
    if pty_child {
        executor.export_env("TERM", "xterm");
    }
    if bundled {
        let directory = image.parent().and_then(|path| path.to_str());
        let Some(directory) = directory else {
            return 126;
        };
        let path = rubash::executor::shell_pwd_display_path(directory);
        let inherited = host_path.then(|| env::var_os("PATH")).flatten();
        let path =
            match crate::prepend_directory(path.as_ref(), inherited.as_deref()).and_then(|path| {
                path.into_string()
                    .map_err(|_| io::Error::other("PATH must be Unicode"))
            }) {
                Ok(path) => path,
                Err(error) => {
                    eprintln!("bash: {error}");
                    return 126;
                }
            };
        executor.export_env("PATH", &path);
        executor.export_env("DL_BUNDLED_SHELL", &image.to_string_lossy());
    }
    if let Some(path) = tool_port.as_deref() {
        executor.export_env(crate::tool_port::ENV, &path.to_string_lossy());
    }
    if let Err(error) = invocation.apply_to_executor(&mut executor) {
        eprintln!("bash: {error}");
        return 2;
    }
    executor.inherit_process_stdin();
    if bundled || same_bundle_child {
        // Rubash can inline `grep` in pipelines instead of looking it up on
        // PATH. Expand it to the absolute path of the bundled grep applet.
        let directory = image.parent().unwrap();
        let mut aliases = String::new();
        let mut applets = vec!["grep"];
        if bundled && tool_port.is_some() {
            // Run these actual applets so their tool-pipeline stages are observable.
            applets.extend(["head", "cat", "wc"]);
        }
        for name in applets {
            let applet = directory.join(crate::filename(name));
            let path = rubash::executor::shell_pwd_display_path(&applet.to_string_lossy());
            let shell_quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
            aliases.push_str(&format!(
                "alias {name}={}\n",
                shell_quote(&shell_quote(&path))
            ));
        }
        executor.set_shopt_option("expand_aliases", true);
        driver::run_script_with_history(&mut executor, &aliases, None);
    }

    let status = if let Some(source) = invocation.command {
        executor.set_command_string_mode(true);
        let respawned = rubash::executor::RESPAWNED_CHILD.load(Ordering::Relaxed);
        let source = if respawned {
            source
        } else {
            driver::command_string_entry_text(&source)
        };
        let offset = if respawned {
            executor
                .get_env("__RUBASH_LINE_OFFSET")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0)
        } else {
            0
        };
        if driver::script_uses_history(&source)
            || driver::script_uses_aliases(&source, executor.alias_expansion_enabled())
        {
            driver::run_script_with_history_at_line_offset(&mut executor, &source, offset, None)
        } else {
            driver::run_source_with_line_offset(&mut executor, &source, false, offset, None, None)
        }
    } else if let Some(file) = invocation.script {
        match driver::read_script_bytes(&executor.resolve_shell_path(&file)) {
            Ok(source) => driver::run_script_with_history(&mut executor, &source, None),
            Err(error) => {
                eprintln!("bash: {file}: {error}");
                return if error.kind() == io::ErrorKind::NotFound {
                    127
                } else {
                    126
                };
            }
        }
    } else if interactive {
        driver::run_interactive_stdin(&mut executor)
    } else {
        driver::run_stdin_script(&mut executor)
    };
    driver::finish_shell(&mut executor, status, interactive)
}
