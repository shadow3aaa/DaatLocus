#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use daat_locus_bash::CommandPath;
use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

fn invoke(shell: &Path, path: &std::ffi::OsStr, cwd: &Path, argv: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(shell)
        .args(argv)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn rubash_resolves_native_bundle_across_exec_and_pipelines() {
    // PlatformAssumptions.resolvesBundleFirst. Run a real Rubash process with
    // no system tools on PATH. The probe crosses the platform's executable
    // alias, shell reentry, argument and pipe boundaries, not a mock lookup.
    let bundle =
        CommandPath::publish(&std::fs::read(env!("CARGO_BIN_EXE_dl-bash")).unwrap()).unwrap();
    let path = bundle.prepend(None).unwrap();
    let work = tempfile::Builder::new()
        .prefix("dl shell space ")
        .tempdir()
        .unwrap();
    std::fs::write(work.path().join("input.txt"), "skip\nmarker\n").unwrap();
    let command = r#"
        command cat input.txt | rg -F marker || exit 40
        sh -c 'command env --version' || exit 41
        "$BASH" -c 'printf "<%s>\n" "$1"' embedded 'argument with spaces' || exit 42
        command cat input.txt | command head -n 1 || exit 43
        exit 23
    "#;
    let result = invoke(&bundle.shell(), &path, work.path(), &["-c", command], b"");
    let out = String::from_utf8_lossy(&result.stdout).replace("\r\n", "\n");
    assert_eq!(
        result.status.code(),
        Some(23),
        "{out}\n{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        out.contains("marker\n")
            && out.contains("uutils")
            && out.contains("<argument with spaces>\n"),
        "{out}"
    );

    // A streaming caller uses the same shell with stdin, not a different
    // one-shot evaluator. Losing the input or exit status refutes this port.
    let result = invoke(
        &bundle.shell(),
        &path,
        work.path(),
        &[],
        b"read word\nmarker\nprintf '%s\\n' \"$word\"\nexit 13\n",
    );
    assert_eq!(
        result.status.code(),
        Some(13),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&result.stdout).replace("\r\n", "\n"),
        "marker\n"
    );
}
