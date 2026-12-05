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
    let tool_port = if args.get(3).is_some_and(|arg| arg == "--dl-tool-port") && args.len() == 5 {
        let path = args.pop().unwrap();
        args.pop();
        Some(path)
    } else {
        None
    };
    #[cfg(windows)]
    if args.get(1).is_some_and(|arg| arg == "--dl-command-pty") {
        return match conpty::run(&args, tool_port.as_deref()) {
            Ok(code) => code,
            Err(error) => {
                eprintln!("bash: ConPTY unavailable: {error}");
                126
            }
        };
    }
    #[cfg(windows)]
    let args = if args
        .get(1)
        .is_some_and(|arg| arg == "--dl-command-pty-child")
    {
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
    let result = std::thread::Builder::new()
        .name("dl-rubash".into())
        .stack_size(128 * 1024 * 1024)
        .spawn(move || evaluate(args, posix, tool_port));
    match result {
        Ok(thread) => thread.join().unwrap_or(1),
        Err(error) => {
            eprintln!("bash: {error}");
            1
        }
    }
}

fn evaluate(args: Vec<OsString>, posix: bool, tool_port: Option<OsString>) -> i32 {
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
    rubash::builtins::kill::consume_background_wrapper_handshake(&mut words);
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
    executor.set_external_file_builtins_enabled(false);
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
    let shell = rubash::executor::shell_pwd_display_path(&image.to_string_lossy());
    executor.export_env("SHELL", &shell);
    executor.export_env("BASH", &shell);
    if bundled {
        let directory = image.parent().and_then(|path| path.to_str());
        let Some(directory) = directory else {
            return 126;
        };
        let path = rubash::executor::shell_pwd_display_path(directory);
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
    if tool_port.is_some() && bundled {
        // Rubash inlines line filters in some pipelines, bypassing their
        // observable applets. Use the same bundled utilities in tool shells.
        let directory = image.parent().unwrap();
        let mut aliases = String::new();
        for name in ["head", "cat", "wc"] {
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
