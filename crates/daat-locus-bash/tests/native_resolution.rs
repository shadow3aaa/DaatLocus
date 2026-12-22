#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use daat_locus_bash::{CommandPath, tool_port};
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
fn scoped_tool_commands_pass_real_pipe_io_and_report_pipeline_order() {
    // AgentTool.Bash.Platform.stageStreams: exercise Rubash's platform-specific
    // process resolver and pipeline, not mock shell execution.
    use std::{
        fs::OpenOptions,
        time::{Duration, Instant},
    };
    let runtime = tempfile::tempdir().unwrap();
    let image = std::fs::read(env!("CARGO_BIN_EXE_dl-bash")).unwrap();
    let bundle = CommandPath::install(runtime.path(), &image).unwrap();
    let reused = CommandPath::install(runtime.path(), &image).unwrap();
    assert_eq!(bundle.directory(), reused.directory());
    let scoped = bundle.scoped(&["mcp__echo".into()]).unwrap();
    assert!(
        scoped
            .directory()
            .canonicalize()
            .unwrap()
            .starts_with(runtime.path().canonicalize().unwrap().join("launches"))
    );
    let work = tempfile::tempdir().unwrap();
    let input = work.path().join(tool_port::REQUEST);
    std::fs::File::create(&input).unwrap();
    let mut output = OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(work.path().join(tool_port::RESPONSE))
        .unwrap();
    let script = r#"if false; then mcp__echo '{"skipped":true}'; fi
printf '%s\n' '{"hello":true}' | mcp__echo - | grep -iEn 'ANSWER|other' | head -n 1"#;
    let child = Command::new(scoped.shell())
        .args(CommandPath::command_args(script.into(), true))
        .arg("--dl-tool-port")
        .arg(work.path())
        .current_dir(work.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut requests = tool_port::Reader::new(std::fs::File::open(input).unwrap());
    let mut order = Vec::new();
    let mut finished = 0;
    while (finished < 2 || order.len() < 3) && Instant::now() < deadline {
        if let Some(frame) = requests.next::<tool_port::Frame>().unwrap() {
            match frame.operation {
                tool_port::Operation::Invoke { name, input, .. } => {
                    assert_eq!(input.as_deref().map(str::trim), Some(r#"{"hello":true}"#));
                    order.push(name);
                    tool_port::append(
                        &mut output,
                        &tool_port::Reply {
                            id: frame.id,
                            status: 0,
                            text: "answer\nfiltered".into(),
                        },
                    )
                    .unwrap();
                }
                tool_port::Operation::Start { name, .. } => order.push(name),
                tool_port::Operation::Finish { status } => {
                    assert_eq!(status, 0);
                    finished += 1;
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    assert_eq!(
        finished, 2,
        "A native pipeline stage did not finish: {order:?}"
    );
    let result = child.wait_with_output().unwrap();
    // CommandRuntime.PlatformAssumptions.relaysGrepPipeline: a real grep
    // process must receive the cluster and piped text; inline Rubash grep or
    // the old rg alias would give a missing stage or different output.
    assert_eq!(order, ["mcp__echo", "grep", "head"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), "1:answer");
}

#[test]
fn rubash_resolves_native_bundle_across_exec_and_pipelines() {
    // PlatformAssumptions.resolvesBundleFirst. Run a real Rubash process with
    // no system tools on PATH. The probe crosses the platform's executable
    // alias, shell reentry, argument and pipe boundaries, not a mock lookup.
    let runtime = tempfile::tempdir().unwrap();
    let image = std::fs::read(env!("CARGO_BIN_EXE_dl-bash")).unwrap();
    let bundle = CommandPath::install(runtime.path(), &image).unwrap();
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
        command grep -c marker input.txt || exit 44
        "$BASH" -c 'printf "x\nMaRkEr\n" | grep -iEn "marker|other"' || exit 45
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
            && out.contains("<argument with spaces>\n")
            && out.contains("\n1\n2:MaRkEr\n"),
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
