use super::*;
use crate::{Body, Event, SessionBinding, kernel::Turn, store::Store};
use std::fs;

const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(15);
const CORE: crate::Actor = 1;

#[test]
#[ignore = "requires the platform sandbox and a built DL_TEST_BASH_IMAGE"]
fn tool_port_write_is_scoped_to_one_sandbox_launch() {
    // AgentTool.Bash.Platform.isolated: exercise the native launcher with the
    // precise file grant. A launch without it must not append to this port.
    let bash_image = std::env::var_os("DL_TEST_BASH_IMAGE").expect("Set DL_TEST_BASH_IMAGE");
    let command_root = tempfile::tempdir().unwrap();
    let bundle = CommandPath::install(command_root.path(), &fs::read(bash_image).unwrap()).unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let private = tempfile::tempdir().unwrap();
    let input = private.path().join("requests");
    let output = private.path().join("responses");
    fs::write(&input, "").unwrap();
    fs::write(&output, "").unwrap();
    let quote = |path: &Path| {
        format!(
            "'{}'",
            path.display()
                .to_string()
                .replace('\\', "/")
                .replace('\'', "'\\''")
        )
    };
    let invoke = |write_port: bool, target: &Path| {
        let policy = sandbox::Policy {
            grants: if write_port {
                vec![sandbox::Grant {
                    path: input.clone(),
                    access: sandbox::Access::Write,
                }]
            } else {
                Vec::new()
            },
            host_reads: true,
            ..Default::default()
        };
        let mut process = sandbox::Child::spawn(
            &policy,
            sandbox::Invocation {
                executable: bundle.shell().canonicalize().unwrap(),
                directory: workspace.path().canonicalize().unwrap(),
                args: CommandPath::command_args(
                    format!("printf marker >> {}", quote(target)),
                    true,
                ),
            },
        )
        .unwrap();
        observe(|| process.poll().unwrap()).success()
    };
    assert!(!invoke(false, &input));
    assert!(!invoke(true, &output));
    assert!(invoke(true, &input));
    assert_eq!(fs::read_to_string(input).unwrap(), "marker");
    assert!(fs::read_to_string(output).unwrap().is_empty());
}

// Use a freshly built dl-bash artifact. Explicit native runs fail rather than
// passing silently on hosts without the required sandbox or command image.
struct Fixture {
    terminal: Terminal,
    store: Store,
    request: Request,
    turn: Turn,
    serial: u64,
    work: PathBuf,
    _root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("project");
        let cwd = work.join("nested cwd");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(cwd.join("input.txt"), "inside-fixture\n").unwrap();
        fs::write(root.path().join("outside.txt"), "outside-fixture\n").unwrap();
        let bash_image = std::env::var_os("DL_TEST_BASH_IMAGE")
            .expect("Set DL_TEST_BASH_IMAGE to a freshly built dl-bash executable");
        let mut store = Store::memory(crate::WelcomeText::default()).unwrap();
        store.activate().unwrap();
        store
            .configure_terminal(TerminalOptions {
                bash_image: std::fs::read(bash_image).unwrap().leak(),
                command_root: root.path().join("command-runtime"),
                runtime_reads: runtime_reads(),
                general_root: root.path().join("general"),
                skill_root: root.path().join("skills"),
            })
            .unwrap();
        let g = store.generation;
        let body = Body::from("Observe the native terminal boundary".to_owned());
        store
            .dispatch(
                g,
                Event::CreateProject(
                    1,
                    "Native terminal fixture".into(),
                    work.to_str().unwrap().into(),
                ),
            )
            .unwrap();
        store
            .dispatch(g, Event::MoveSession(CORE, SessionBinding::Folder(1)))
            .unwrap();
        let parent = Request::root(CORE, store.kernel.length);
        store
            .dispatch(
                g,
                Event::Accept(CORE, parent.key, body.clone(), parent.clone()),
            )
            .unwrap();
        store.dispatch(g, Event::Tick(CORE)).unwrap();
        let src = store.kernel.queues[&CORE].active.unwrap();
        let worker = store.kernel.highest + 1;
        store.dispatch(g, Event::Spawn(CORE, worker)).unwrap();
        let request = parent.child(0);
        store
            .dispatch(
                g,
                Event::Delegate(parent, request.clone(), worker, body, src),
            )
            .unwrap();
        store.dispatch(g, Event::Tick(worker)).unwrap();
        let turn = store.kernel.queues[&worker].active.unwrap();
        Self {
            terminal: Terminal::default(),
            store,
            request,
            turn,
            serial: 0,
            work,
            _root: root,
        }
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let invocation = Invocation {
            name: name.into(),
            revision: terminal_tool_revision(),
            arguments,
        };
        let call = Call {
            request: self.request.clone(),
            serial: self.serial,
            resource: RESOURCE,
            action: serde_json::to_string(&invocation).unwrap(),
        };
        self.serial += 1;
        let g = self.store.generation;
        let selection = crate::native_terminal::Selection {
            invocation,
            alias: name.to_owned(),
            correlation: crate::agent_tool::McpCorrelation {
                binding: crate::agent_tool::McpProviderBinding {
                    provider: "native-supervisor-probe".into(),
                    model: "supervisor".into(),
                    wire: crate::provider_auth::ProviderWire::ChatCompletions,
                    endpoint: None,
                },
                call_id: format!("call_{}", call.serial),
            },
        };
        let access = self
            .store
            .terminal
            .as_ref()
            .unwrap()
            .access(self.store.mcp_db(), &self.store.kernel, CORE, &[])
            .unwrap();
        let issued = self
            .store
            .issue_terminal(g, self.turn, call, &selection)
            .unwrap();
        let (call, wait) = self.terminal.invoke_issued(&access, issued, None);
        let wait = wait.unwrap_or_else(|error| panic!("{name}: {error:#}"));
        let outcome = observe(|| self.terminal.poll(&wait).unwrap());
        self.store
            .record_terminal(g, self.turn, &call, &outcome)
            .unwrap();
        match outcome {
            Outcome::Success(body) => serde_json::from_str(&body.text).unwrap(),
            other => panic!("{name} could not observe the native workload: {other:?}"),
        }
    }

    fn output_when(&self, ready: impl Fn(&TerminalOutput) -> bool) -> TerminalOutput {
        observe(|| {
            let out = self.terminal.output(CORE).pop()?;
            assert_ne!(
                out.status,
                TerminalStatus::Failed,
                "Native workload failed: {out:?}"
            );
            if ready(&out) {
                Some(out)
            } else {
                assert_ne!(
                    out.status,
                    TerminalStatus::Exited,
                    "Native workload exited before the expected observation: {out:?}"
                );
                None
            }
        })
    }
}

#[test]
#[ignore = "requires native terminal transport and a built DL_TEST_BASH_IMAGE"]
fn startup_probe_and_full_access_use_native_terminal() {
    // DL.Terminal.ModePortAssumptions: the production probe must classify a
    // working native write boundary; direct pipes/PTY must run the same bundle.
    let mut fixture = Fixture::new();
    assert_eq!(
        fixture.store.terminal.as_ref().unwrap().sandbox(),
        &SandboxStatus::Available
    );
    fixture
        .store
        .set_terminal_mode(CORE, TerminalMode::FullAccess)
        .unwrap();
    let sibling = fixture._root.path().join("outside.txt");
    for tty in [false, true] {
        fs::write(&sibling, "original").unwrap();
        let reply = fixture.call("bash", json!({"cmd":"printf 'direct-fixture' > ../outside.txt && printf 'direct-ok'", "tty":tty, "yield_time_ms":5000}));
        assert_eq!(reply["exit_code"], 0, "{reply}");
        assert_eq!(fs::read_to_string(&sibling).unwrap(), "direct-fixture");
    }
}

fn observe<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + OBSERVATION_TIMEOUT;
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(
            Instant::now() < until,
            "Timed out observing the native terminal boundary"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn runtime_reads() -> Vec<PathBuf> {
    if let Some(paths) = std::env::var_os("DL_TEST_RUNTIME_READS") {
        return std::env::split_paths(&paths).collect();
    }
    #[cfg(target_os = "linux")]
    let paths = ["/lib", "/lib64", "/usr/lib", "/usr/lib64"].map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let paths = ["/usr/lib", "/System/Library"].map(PathBuf::from);
    #[cfg(windows)]
    let paths = [PathBuf::from(std::env::var_os("SystemRoot").unwrap())];
    paths
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[test]
#[ignore = "requires native sandbox with PTY and a built DL_TEST_BASH_IMAGE"]
fn read_only_workdir_preserves_native_permissions() {
    // DL.Terminal.HostWorkdirAssumption.readOnlyStartup: native sandbox and
    // PTY launch must preserve the initial cwd, including for nested shells.
    // Wrong relative I/O, a write outside, or losing writes inside refutes it.
    let mut fixture = Fixture::new();
    let outside = fixture.work.parent().unwrap().join("read only cwd");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("input.txt"), "external-cwd\n").unwrap();
    let command = r#"
        IFS= read -r line < input.txt || exit 50
        printf 'parent:%s\n' "$line"
        "$BASH" -c 'IFS= read -r line < input.txt && printf "nested:%s\n" "$line"' || exit 51
        if (printf changed > input.txt); then exit 52; fi
        printf 'workspace writable\n' > ../project/from-external-cwd.txt || exit 53
    "#;
    for workdir in [&outside, Path::new("../read only cwd")] {
        for tty in [false, true] {
            let grant_check = fixture.work.join("from-external-cwd.txt");
            fixture.call("bash", json!({"cmd":command,"workdir":workdir,"tty":tty}));
            let out = fixture.output_when(|out| out.status == TerminalStatus::Exited);
            assert_eq!(out.exit_code, Some(0), "tty={tty}: {out:?}");
            assert!(out.output.contains("parent:external-cwd"), "{out:?}");
            assert!(out.output.contains("nested:external-cwd"), "{out:?}");
            assert_eq!(
                fs::read_to_string(outside.join("input.txt")).unwrap(),
                "external-cwd\n"
            );
            assert_eq!(
                fs::read_to_string(&grant_check).unwrap(),
                "workspace writable\n"
            );
            fs::remove_file(grant_check).unwrap();
        }
    }
}

#[test]
#[ignore = "requires native sandbox with PTY, a built DL_TEST_BASH_IMAGE and Git on the host PATH"]
fn host_path_resolves_external_commands_in_both_transports() {
    // DL.Terminal.HostCommandAssumption.hostCommandRuns: a real host executable
    // must resolve and run in a nested shell and pipeline, not merely appear
    // in the environment. The bundle does not provide git.
    let mut fixture = Fixture::new();
    let command = r#""$BASH" -c 'set -o pipefail; command git --version | command head -n 1'"#;
    for tty in [false, true] {
        fixture.call("bash", json!({"cmd":command,"tty":tty,"yield_time_ms":100}));
        let out = fixture.output_when(|out| out.status == TerminalStatus::Exited);
        assert_eq!(out.exit_code, Some(0), "tty={tty}: {out:?}");
        assert!(out.output.contains("git version "), "tty={tty}: {out:?}");
    }
}

#[test]
#[ignore = "requires native sandbox with PTY and DL_TEST_BASH_IMAGE; no mock or fallback"]
fn confined_pty_relays_native_input_and_bundle_output() {
    // DL.Terminal.PlatformAssumptions.liveRelay/inputRelay/bundleVisible and
    // DL.Sandbox.PlatformAssumptions.enforceScopes at the combined native PTY,
    // sandbox and embedded-shell boundary. Their separate API docs do not
    // establish this composition (notably the confined ConPTY broker).
    // Refuted by buffering the prompt until input, losing the input or
    // embedded applet output, failing to read an ordinary file outside the
    // workspace, permitting a write there, or failing to write inside it.
    let mut fixture = Fixture::new();
    let command = r#"
        printf 'ready-for-native-input\n'
        IFS= read -r word || exit 40
        test "$word" = relay-fixture || exit 41
        command tty -s || exit 42
        command cat input.txt | command rg -F inside-fixture || exit 43
        printf 'skip\nGREPlive\n' | grep -iEn 'greplive|other' | command head -n 1 || exit 47
        command cat ../../outside.txt || exit 44
        (printf changed > ../../outside.txt) && exit 45
        printf written > created.txt || exit 46
        printf 'native-input:%s\n' "$word"
    "#;
    let launch = fixture.call(
        "bash",
        json!({"cmd":command,"workdir":"nested cwd","tty":true,"yield_time_ms":100}),
    );
    let id = launch["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("No native PTY continuation: {launch}"));
    fixture.output_when(|out| out.output.contains("ready-for-native-input"));
    fixture.call(
        "write_stdin",
        json!({"session_id":id, "chars":"relay-fixture\r", "yield_time_ms":250}),
    );
    let out = fixture.output_when(|out| out.status == TerminalStatus::Exited);
    assert!(
        out.output.contains("inside-fixture")
            && out.output.contains("2:GREPlive")
            && out.output.contains("native-input:relay-fixture")
            && out.output.contains("outside-fixture"),
        "{out:?}"
    );
    assert_eq!(
        fs::read_to_string(fixture.work.parent().unwrap().join("outside.txt")).unwrap(),
        "outside-fixture\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.work.join("nested cwd/created.txt")).unwrap(),
        "written"
    );
}

#[test]
#[ignore = "requires the platform sandbox and a built DL_TEST_BASH_IMAGE"]
fn native_pipe_drain_relays_a_large_burst_without_claiming_false_eof() {
    // DL.Terminal.PlatformAssumptions.drainTruthful: observe the real native
    // stdout pipe, sandboxed applet and supervisor's observed exit/drain.
    // A successful complete drain whose exported bytes differ is a refutation.
    let mut fixture = Fixture::new();
    let data = format!(
        "{}{}\n",
        "x".repeat(CHUNK - 1),
        "终端 output\n".repeat(8192)
    );
    fs::write(fixture.work.join("long-output"), data.as_bytes()).unwrap();
    let launch = fixture.call("bash", json!({"cmd":"command cat long-output"}));
    let id = launch["output_id"].as_str().unwrap();
    fixture.output_when(|out| out.status == TerminalStatus::Exited);
    let mut observed = String::new();
    let mut cursor = 0;
    loop {
        let page = fixture.terminal.read_owner(CORE, id, cursor).unwrap();
        assert_eq!(page.exit_code, Some(0));
        assert!(!page.output_incomplete, "native drain did not finish");
        observed.push_str(&page.output);
        cursor = page.next_output_cursor;
        if !page.has_more_output {
            break;
        }
    }
    assert_eq!(observed.len(), data.len());
    assert!(
        observed == data,
        "native relay did not capture the exact burst"
    );
}
