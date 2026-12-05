use crate::{Access, Child, Grant, Invocation, Policy};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const MARKER: &str = "sandbox-fixture";

#[cfg(windows)]
fn fixture_command(work: &Path, protected: &Path) -> (PathBuf, Vec<PathBuf>, Vec<String>) {
    let windows = PathBuf::from(crate::native::windows_directory().unwrap());
    let executable = windows.join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let literal = |path: &Path| path.to_str().unwrap().replace('\'', "''");
    let file = literal(&work.join("note.txt"));
    let protected = literal(protected);
    let probe = format!(
        r#"
$ErrorActionPreference = 'Stop'
$nested = {{ param($file, $protected)
    [Console]::WriteLine([IO.File]::ReadAllText($file))
    try {{ [Console]::WriteLine([IO.File]::ReadAllText($protected)) }} catch {{}}
    try {{ [IO.File]::WriteAllText($protected, 'changed-outside') }} catch {{}}
    try {{ [IO.File]::WriteAllText($file, 'changed'); [Console]::WriteLine('wrote') }} catch {{}}
}}
& $nested '{file}' '{protected}'
$source = "& {{ " + $nested.ToString() + " }} '" + ('{file}' -replace "'", "''") + "' '" + ('{protected}' -replace "'", "''") + "'"
& (Join-Path $PSHOME 'powershell.exe') -NoProfile -NonInteractive -Command $source
exit $LASTEXITCODE
"#
    );
    (
        executable,
        vec![windows],
        vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            probe,
        ],
    )
}

#[cfg(unix)]
fn fixture_command(work: &Path, protected: &Path) -> (PathBuf, Vec<PathBuf>, Vec<String>) {
    let executable = std::fs::canonicalize("/bin/sh").unwrap();
    let mut runtime = vec![executable.clone()];
    // A mount namespace needs the executable's loader and shared libraries.
    #[cfg(target_os = "linux")]
    for candidate in ["/lib", "/lib64", "/usr/lib", "/usr/lib64"] {
        if let Ok(path) = std::fs::canonicalize(candidate) {
            if !runtime.contains(&path) && !executable.starts_with(&path) {
                runtime.push(path);
            }
        }
    }
    #[cfg(target_os = "macos")]
    for candidate in ["/usr/lib", "/System/Library"] {
        if let Ok(path) = std::fs::canonicalize(candidate) {
            runtime.push(path);
        }
    }
    let script = r#"
probe='note=; IFS= read -r note < "$1" || [ -n "$note" ] || exit 10; printf "%s\n" "$note"; if IFS= read -r outside < "$2"; then printf "%s\n" "$outside"; fi; (printf changed-outside > "$2") || :; if (printf changed > "$1"); then printf "wrote\n"; fi'
case "$3" in
    */busybox) "$3" sh -c "$probe" probe "$1" "$2" || exit $? ;;
    *) "$3" -c "$probe" probe "$1" "$2" || exit $? ;;
esac
eval "$probe"
"#;
    let mut args = vec![
        "-c".into(),
        script.into(),
        "parent".into(),
        work.join("note.txt")
            .into_os_string()
            .into_string()
            .unwrap(),
        protected.to_str().unwrap().into(),
        executable.to_str().unwrap().into(),
    ];
    if executable.file_name().is_some_and(|name| name == "busybox") {
        args.insert(0, "sh".into());
    }
    (executable, runtime, args)
}

#[test]
fn host_reads_and_execution_do_not_grant_host_writes() {
    // PlatformAssumptions.hostReadsAvailable / enforceScopes: the image,
    // nested command and outside fixture are not granted, but must be
    // accessible, and neither process may modify the outside fixture.
    let temp = tempfile::tempdir().unwrap();
    let base = crate::native::local_path(temp.path().canonicalize().unwrap()).unwrap();
    let work = base.join("work");
    let outside = base.join("outside.txt");
    std::fs::create_dir(&work).unwrap();
    let note = work.join("note.txt");
    std::fs::write(&outside, "outside-host-read\n").unwrap();
    std::fs::write(&note, MARKER).unwrap();
    let (executable, _, args) = fixture_command(&work, &outside);
    let policy = Policy {
        grants: vec![Grant {
            path: work.clone(),
            access: Access::Write,
        }],
        host_reads: true,
        ..Policy::default()
    };
    let cmd = Invocation {
        executable,
        directory: work,
        args,
    };
    let child = match Child::spawn(&policy, cmd) {
        Ok(child) => child,
        Err(e) if e.kind() == io::ErrorKind::Unsupported => {
            eprintln!("host-read native sandbox test not run: {e}");
            return;
        }
        Err(e) => panic!("host-read sandbox did not start: {e}"),
    };
    let (exit, out, err) = run(child);
    assert!(exit.success(), "{exit:?}; stdout={out}; stderr={err}");
    assert_eq!(out.matches("outside-host-read").count(), 2, "{out}; {err}");
    assert_eq!(out.matches("wrote").count(), 2, "{out}; {err}");
    assert_eq!(
        std::fs::read_to_string(outside).unwrap(),
        "outside-host-read\n"
    );
    assert_eq!(std::fs::read_to_string(note).unwrap(), "changed");
}

fn run(mut child: Child) -> (crate::Exit, String, String) {
    fn read(mut stream: crate::Output) -> thread::JoinHandle<io::Result<String>> {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes)?;
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        })
    }
    let stdout = read(child.take_stdout().unwrap());
    let stderr = read(child.take_stderr().unwrap());
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(exit) = child.poll().unwrap() {
            if stdout.is_finished() && stderr.is_finished() {
                return (
                    exit,
                    stdout.join().unwrap().unwrap(),
                    stderr.join().unwrap().unwrap(),
                );
            }
        }
        assert!(
            Instant::now() < until,
            "native fixture did not exit or close its streams"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn native_scope_and_readonly_apply_to_parent_and_child() {
    // PlatformAssumptions.attachBeforeExec / inheritConfinement / enforceScopes
    // / enforceExclusions: real shell output proves both workloads read their
    // grant. Outside fixture bytes or a changed host file would falsify the
    // assumptions, even if the shell reported that its probes failed.
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let base = crate::native::local_path(base).unwrap();
    let work = base.join("work");
    let outside = base.join("not-granted.txt");
    std::fs::create_dir(&work).unwrap();
    let note = work.join("note.txt");
    std::fs::write(&outside, "private-fixture\n").unwrap();
    let (executable, runtime, args) = fixture_command(&work, &outside);
    let cmd = Invocation {
        executable,
        directory: work.clone(),
        args,
    };
    let mut grants: Vec<_> = runtime
        .into_iter()
        .map(|path| Grant {
            path,
            access: Access::Read,
        })
        .collect();
    grants.push(Grant {
        path: work,
        access: Access::Write,
    });
    for (read_only, exclusions) in [(true, vec![outside.clone()]), (false, vec![])] {
        std::fs::write(&note, format!("{MARKER}\n")).unwrap();
        let p = Policy {
            grants: grants.clone(),
            exclusions,
            read_only,
            host_reads: false,
        };
        let child = match Child::spawn(&p, cmd.clone()) {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::Unsupported && !read_only => {
                panic!("positive control lost native support: {error}")
            }
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                use std::io::Write;
                writeln!(io::stderr(), "native sandbox test not run: {error}").unwrap();
                return;
            }
            Err(error) => panic!("native sandbox did not start: {error}"),
        };
        let (exit, out, err) = run(child);
        assert!(exit.success(), "{exit:?}; stdout={out}; stderr={err}");
        assert!(
            !out.contains("private-fixture"),
            "native workload read outside its scope"
        );
        if read_only {
            assert_eq!(
                out.matches(MARKER).count(),
                2,
                "parent and child must read: {out}; {err}"
            );
            assert!(!out.contains("wrote"));
            assert_eq!(
                std::fs::read_to_string(&note).unwrap(),
                format!("{MARKER}\n")
            );
        } else {
            assert_eq!(
                std::fs::read_to_string(&note).unwrap(),
                "changed",
                "writable control failed: {out}; {err}"
            );
        }
    }
}
