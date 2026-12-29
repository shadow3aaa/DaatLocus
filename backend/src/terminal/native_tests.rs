use super::process::{Child, Exit, Invocation, Transport};
use daat_locus_bash::CommandPath;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(15);
const BURST_CHUNK: usize = 16 * 1024;

struct DirectFixture {
    bundle: CommandPath,
    work: PathBuf,
    _root: tempfile::TempDir,
}

struct RunningWorkload {
    child: Child,
    bridged: bool,
    output: Arc<Mutex<Vec<u8>>>,
    broker_state: Arc<Mutex<BrokerObservation>>,
    readers: Vec<thread::JoinHandle<std::io::Result<()>>>,
    stdin: Option<super::process::Input>,
}

#[derive(Default)]
struct BrokerObservation {
    started: bool,
    exit: Option<Exit>,
    drained: bool,
}

impl DirectFixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("project");
        let cwd = work.join("nested cwd");
        fs::create_dir_all(&cwd).unwrap();
        fs::write(cwd.join("input.txt"), "inside-fixture\n").unwrap();
        fs::write(root.path().join("outside.txt"), "outside-fixture\n").unwrap();
        let bash_image = std::env::var_os("DL_TEST_BASH_IMAGE")
            .expect("Set DL_TEST_BASH_IMAGE to a freshly built dl-bash executable");
        let bundle = CommandPath::install(
            &root.path().join("command-runtime"),
            &fs::read(bash_image).unwrap(),
        )
        .unwrap();
        Self {
            bundle,
            work: work.canonicalize().unwrap(),
            _root: root,
        }
    }

    fn spawn(&self, cmd: &str, relative_workdir: Option<&str>, tty: bool) -> RunningWorkload {
        let directory = match relative_workdir {
            Some(rel) => self.work.join(rel).canonicalize().unwrap(),
            None => self.work.clone(),
        };
        let (transport, args) = match (tty, cfg!(windows)) {
            (true, true) => (
                Transport::BrokerPipes,
                CommandPath::pty_args(cmd.to_owned(), true),
            ),
            (true, false) => (
                Transport::Pty,
                CommandPath::command_args(cmd.to_owned(), true),
            ),
            (false, _) => (
                Transport::Pipes,
                CommandPath::command_args(cmd.to_owned(), true),
            ),
        };
        let bridged = transport == Transport::BrokerPipes;
        let invocation = Invocation {
            executable: self.bundle.shell().canonicalize().unwrap(),
            directory,
            args,
        };
        let mut child = Child::spawn(&invocation, transport).unwrap();
        let output = Arc::new(Mutex::new(Vec::new()));
        let broker_state = Arc::new(Mutex::new(BrokerObservation::default()));
        let mut readers = vec![spawn_drain(
            child.take_stdout().expect("direct stdout unavailable"),
            output.clone(),
        )];
        if transport == Transport::Pty {
            assert!(
                child.take_stderr().is_none(),
                "Unix PTY transport must not synthesize a separate stderr pipe"
            );
        } else {
            let stderr = child.take_stderr().expect("direct stderr unavailable");
            readers.push(if bridged {
                spawn_broker_control(stderr, output.clone(), broker_state.clone())
            } else {
                spawn_drain(stderr, output.clone())
            });
        }
        let stdin = if tty {
            Some(child.take_stdin().expect("interactive stdin unavailable"))
        } else {
            assert!(
                child.take_stdin().is_none(),
                "Non-TTY pipes transport must keep stdin closed"
            );
            None
        };
        RunningWorkload {
            child,
            bridged,
            output,
            broker_state,
            readers,
            stdin,
        }
    }
}

impl RunningWorkload {
    fn output_text(&self) -> String {
        let bytes = self.output.lock().unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn wait_for_output(&mut self, needle: &str) {
        observe(|| {
            if self.output_text().contains(needle) {
                return Some(());
            }
            if let Some(exit) = self.child.poll().unwrap() {
                panic!(
                    "Native workload exited ({exit:?}) before emitting {needle:?}: {}",
                    self.output_text()
                );
            }
            None
        });
    }

    fn write_input(&mut self, text: &str) {
        let stdin = self
            .stdin
            .as_mut()
            .expect("interactive stdin already closed");
        stdin.write_all(text.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }

    fn finish(mut self) -> (Exit, String) {
        let raw_exit = observe(|| self.child.poll().unwrap());
        drop(self.stdin.take());
        for reader in self.readers {
            let until = Instant::now() + OBSERVATION_TIMEOUT;
            while !reader.is_finished() {
                assert!(
                    Instant::now() < until,
                    "Timed out draining native output stream after child exit"
                );
                thread::sleep(Duration::from_millis(5));
            }
            reader.join().unwrap().unwrap();
        }
        let exit = if self.bridged {
            let state = self.broker_state.lock().unwrap();
            assert!(state.started, "ConPTY broker did not confirm startup");
            assert!(
                state.drained,
                "ConPTY broker did not confirm complete drain"
            );
            state.exit.expect("ConPTY broker did not report shell exit")
        } else {
            raw_exit
        };
        let bytes = Arc::try_unwrap(self.output)
            .ok()
            .expect("all output drainers finished")
            .into_inner()
            .unwrap();
        (exit, String::from_utf8(bytes).expect("valid UTF-8 output"))
    }
}

fn spawn_drain(
    mut pipe: super::process::Output,
    output: Arc<Mutex<Vec<u8>>>,
) -> thread::JoinHandle<std::io::Result<()>> {
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            let n = pipe.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            output.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    })
}

fn spawn_broker_control(
    pipe: super::process::Output,
    output: Arc<Mutex<Vec<u8>>>,
    state: Arc<Mutex<BrokerObservation>>,
) -> thread::JoinHandle<std::io::Result<()>> {
    thread::spawn(move || {
        let mut pipe = BufReader::new(pipe);
        loop {
            let mut line = Vec::new();
            if pipe.by_ref().take(4096).read_until(b'\n', &mut line)? == 0 {
                return Ok(());
            }
            let record = std::str::from_utf8(&line)
                .unwrap_or_default()
                .trim_end_matches(['\r', '\n']);
            let mut obs = state.lock().unwrap();
            if record == CommandPath::PTY_STARTED {
                obs.started = true;
            } else if obs.started
                && let Some(code) = record
                    .strip_prefix(CommandPath::PTY_EXIT)
                    .and_then(|s| s.parse().ok())
            {
                obs.exit = Some(Exit::Code(code));
            } else if obs.exit.is_some() && record == CommandPath::PTY_DRAINED {
                obs.drained = true;
            } else {
                drop(obs);
                output.lock().unwrap().extend_from_slice(&line);
            }
        }
    })
}

fn observe<T>(mut poll: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + OBSERVATION_TIMEOUT;
    loop {
        if let Some(value) = poll() {
            return value;
        }
        assert!(
            Instant::now() < until,
            "Timed out observing the direct native terminal boundary"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "requires native PTY/pipe transports, a built DL_TEST_BASH_IMAGE, and Git on the host PATH"]
fn host_path_resolves_external_commands_in_both_transports() {
    // DL.Terminal.HostCommandAssumption.hostCommandRuns: observe the direct
    // process supervisor (`super::process::Child::spawn`), forwarded
    // `command_env()` PATH, and `dl-bash` nested shell + pipeline across both
    // non-TTY pipes and interactive PTY transports. The bundle does not provide
    // git; failure to resolve or execute git in either transport refutes it.
    let fixture = DirectFixture::new();
    let command = r#""$BASH" -c 'set -o pipefail; command git --version | command head -n 1'"#;
    for tty in [false, true] {
        let (exit, output) = fixture.spawn(command, None, tty).finish();
        assert_eq!(exit, Exit::Code(0), "tty={tty}: {output}");
        assert!(output.contains("git version "), "tty={tty}: {output}");
    }
}

#[test]
#[ignore = "requires native PTY transport and a built DL_TEST_BASH_IMAGE; no mock or fallback"]
fn direct_pty_relays_native_input_and_bundle_output() {
    // DL.Terminal.PlatformAssumptions.{bundleVisible,nativeTty,liveRelay,inputRelay,exitTruthful}
    // at the combined direct native PTY (Unix PTY / Windows ConPTY broker) and
    // embedded `dl-bash` boundary. Refuted by buffering output emitted before
    // stdin input (`liveRelay`), losing or failing to cook CR-terminated input
    // (`inputRelay`), failing `tty -s` (`nativeTty`), failing embedded applets
    // (`bundleVisible`), or misreporting exit status (`exitTruthful`).
    let fixture = DirectFixture::new();
    let command = r#"
        printf 'ready-for-native-input\n'
        IFS= read -r word || exit 40
        test "$word" = relay-fixture || exit 41
        command tty -s || exit 42
        command cat input.txt | command rg -F inside-fixture || exit 43
        printf 'skip\nGREPlive\n' | grep -iEn 'greplive|other' | command head -n 1 || exit 47
        command cat ../../outside.txt || exit 44
        printf written > created.txt || exit 46
        printf 'native-input:%s\n' "$word"
    "#;
    let mut workload = fixture.spawn(command, Some("nested cwd"), true);
    workload.wait_for_output("ready-for-native-input");
    workload.write_input("relay-fixture\r");
    let (exit, output) = workload.finish();
    assert_eq!(exit, Exit::Code(0), "{output}");
    assert!(
        output.contains("inside-fixture")
            && output.contains("2:GREPlive")
            && output.contains("native-input:relay-fixture")
            && output.contains("outside-fixture"),
        "{output}"
    );
    assert_eq!(
        fs::read_to_string(Path::new(&fixture.work).join("nested cwd/created.txt")).unwrap(),
        "written"
    );
}

#[test]
#[ignore = "requires native pipe transport and a built DL_TEST_BASH_IMAGE"]
fn native_pipe_drain_relays_a_large_burst_without_claiming_false_eof() {
    // DL.Terminal.PlatformAssumptions.drainTruthful: observe the real OS stdout
    // pipe, direct `super::process::Child` exit detection, and concurrent host
    // EOF drain over a multi-chunk UTF-8 burst. Claiming complete drain when
    // the captured bytes differ from the emitted payload refutes the premise.
    let fixture = DirectFixture::new();
    let data = format!(
        "{}{}\n",
        "x".repeat(BURST_CHUNK - 1),
        "终端 output\n".repeat(8192)
    );
    fs::write(fixture.work.join("long-output"), data.as_bytes()).unwrap();
    let (exit, observed) = fixture
        .spawn("command cat long-output", None, false)
        .finish();
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(observed.len(), data.len());
    assert!(
        observed == data,
        "native pipe drain did not capture the exact burst"
    );
}
