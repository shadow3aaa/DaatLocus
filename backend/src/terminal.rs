//! Translation of DL.Terminal; native effects belong to the library ports.
#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod native_tests;

use crate::agent_tool::{self, Field, Shape};
use crate::{
    kernel::{Actor, Call, Kernel, Outcome, Request, SessionBinding, SessionStatus},
    sandbox,
};
use anyhow::{Context, Result, ensure};
use daat_locus_bash::CommandPath;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub(crate) const RESOURCE: u64 = 1;
pub(crate) const MAX_CALLS: usize = 16;
const MAX_HANDLES: usize = 16;
const TAIL: usize = 64 * 1024;
const CHUNK: usize = 16 * 1024;
const MAX_INPUT: usize = 8192;

/// Trusted host configuration, never derived from model input.
pub struct TerminalOptions {
    pub bash_image: PathBuf,
    pub workspace: PathBuf,
    pub runtime_reads: Vec<PathBuf>,
    pub writable: bool,
}

pub(crate) struct Access {
    workspace: PathBuf,
    bundle: Arc<CommandPath>,
    policy: sandbox::Policy,
}

impl Access {
    pub(crate) fn workspace(&self) -> Option<&str> {
        self.workspace.to_str()
    }

    pub(crate) fn supports(&self, scope: &crate::PermissionScope, generation: u64) -> bool {
        use crate::{PermissionOperation::*, PermissionResource::*};
        let Some(path) = self.workspace() else {
            return false;
        };
        let generation = |id: &str| {
            id.split_once(':').is_some_and(|(g, n)| {
                g.parse::<u64>().ok() == Some(generation) && n.parse::<u64>().is_ok_and(|n| n > 0)
            })
        };
        match (&scope.resource, scope.operation) {
            (Workspace(p), RunReadOnly) => p == path && self.policy.read_only,
            (Workspace(p), RunWritable) => p == path && !self.policy.read_only,
            (
                Process {
                    workspace,
                    session_id,
                },
                Poll | Input,
            ) => workspace == path && generation(session_id),
            _ => false,
        }
    }

    pub(crate) fn required(&self, invocation: &Invocation) -> Result<crate::PermissionScope> {
        use crate::{PermissionOperation::*, PermissionResource::*, PermissionScope};
        invocation.validate()?;
        let workspace = self
            .workspace()
            .context("Terminal workspace is not UTF-8")?
            .to_owned();
        match invocation.name.as_str() {
            "exec_command" => Ok(PermissionScope {
                resource: Workspace(workspace),
                operation: if self.policy.read_only {
                    RunReadOnly
                } else {
                    RunWritable
                },
            }),
            "write_stdin" => {
                let args: WriteStdin = serde_json::from_value(invocation.arguments.clone())?;
                Ok(PermissionScope {
                    resource: Process {
                        workspace,
                        session_id: args.session_id,
                    },
                    operation: if args.chars.is_empty() { Poll } else { Input },
                })
            }
            _ => anyhow::bail!("Unknown terminal tool"),
        }
    }

    pub(crate) fn launch_operation(&self) -> crate::PermissionOperation {
        if self.policy.read_only {
            crate::PermissionOperation::RunReadOnly
        } else {
            crate::PermissionOperation::RunWritable
        }
    }

    pub fn new(options: TerminalOptions, private: Option<&Path>) -> Result<Self> {
        let workspace = options.workspace.canonicalize()?;
        ensure!(
            workspace.is_dir() && workspace.parent().is_some(),
            "Terminal requires a non-root workspace directory"
        );
        let private = private.map(Path::canonicalize).transpose()?;
        let bundle = Arc::new(CommandPath::publish(&options.bash_image.canonicalize()?)?);
        let mut paths = vec![workspace.clone(), bundle.directory().canonicalize()?];
        for read in options.runtime_reads {
            ensure!(
                read.is_absolute(),
                "Terminal runtime paths must be absolute"
            );
            paths.push(read.canonicalize()?);
        }
        for (index, path) in paths.iter().enumerate() {
            let overlaps = |other: &Path| path.starts_with(other) || other.starts_with(path);
            ensure!(
                path.parent().is_some() && !paths[index + 1..].iter().any(|p| overlaps(p)),
                "Terminal workspace, runtime and command bundle must be disjoint and cannot be volume roots"
            );
            ensure!(
                !private.as_deref().is_some_and(overlaps),
                "Terminal scope intersects backend private storage"
            );
        }
        let grants = paths
            .into_iter()
            .enumerate()
            .map(|(index, path)| sandbox::Grant {
                path,
                access: if options.writable && index == 0 {
                    sandbox::Access::Write
                } else {
                    sandbox::Access::Read
                },
            })
            .collect();
        Ok(Self {
            workspace,
            bundle,
            policy: sandbox::Policy {
                grants,
                exclusions: vec![],
                read_only: !options.writable,
            },
        })
    }

    pub fn allows(&self, kernel: &Kernel, core: Actor) -> bool {
        let Some(session) = kernel.session_records.get(&core) else {
            return false;
        };
        if session.status != SessionStatus::Active {
            return false;
        }
        let SessionBinding::Folder(id) = session.binding else {
            return false;
        };
        kernel
            .projects
            .get(&id)
            .and_then(|p| Path::new(&p.folder).canonicalize().ok())
            .is_some_and(|path| path == self.workspace)
    }

    fn invocation(&self, args: Exec) -> Result<sandbox::Invocation> {
        ensure!(
            !args.cmd.is_empty() && args.cmd.len() <= 8192 && !args.cmd.contains('\0'),
            "Terminal command is empty, too long or contains NUL"
        );
        let current = self.workspace.canonicalize()?;
        ensure!(
            current == self.workspace,
            "Terminal workspace binding changed"
        );
        let directory = self
            .workspace
            .join(args.workdir.unwrap_or_default())
            .canonicalize()?;
        ensure!(
            directory.is_dir() && directory.starts_with(&self.workspace),
            "Terminal working directory is outside the authorized workspace"
        );
        let argv = if cfg!(windows) && args.tty {
            CommandPath::pty_args(args.cmd)
        } else {
            CommandPath::command_args(args.cmd)
        };
        Ok(sandbox::Invocation {
            executable: self.bundle.shell(),
            directory,
            args: argv,
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Exec {
    cmd: String,
    workdir: Option<PathBuf>,
    yield_time_ms: Option<u64>,
    #[serde(default)]
    tty: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteStdin {
    session_id: String,
    chars: String,
    yield_time_ms: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Invocation {
    name: String,
    #[serde(default = "terminal_tool_revision")]
    revision: u64,
    pub(crate) arguments: Value,
}

pub(crate) const fn terminal_tool_revision() -> u64 {
    1
}

impl Invocation {
    fn validate(&self) -> Result<&'static Registration> {
        ensure!(
            self.revision == terminal_tool_revision(),
            "Terminal tool revision is no longer active"
        );
        let tool = TOOLS
            .iter()
            .find(|tool| tool.name == self.name)
            .context("Unknown terminal tool")?;
        agent_tool::validate(tool.fields, &self.arguments)?;
        Ok(tool)
    }
}

struct Registration {
    name: &'static str,
    description: &'static str,
    fields: &'static [Field],
    handler: fn(&mut Terminal, &Access, Owner, &Call, Value) -> Result<Wait>,
}

const TOOLS: &[Registration] = &[
    Registration {
        name: "exec_command",
        description: "Start a new sandboxed Rubash process. Default: project directory, pipes and closed stdin. Set tty=true for a PTY. Wait up to yield_time_ms (default 1000, max 5000); this does not stop the process. If still running, use the returned session_id with write_stdin.",
        fields: &[
            Field("cmd", true, Shape::Text(8192)),
            Field("workdir", false, Shape::Text(16384)),
            Field("tty", false, Shape::Bool),
            Field("yield_time_ms", false, Shape::Natural),
        ],
        handler: |terminal, access, owner, call, args| {
            terminal.exec(access, owner, &call.request, serde_json::from_value(args)?)
        },
    },
    Registration {
        name: "write_stdin",
        description: "Send up to 8192 bytes to an owned PTY process, or pass empty chars to poll any owned process. A pending or failed write may already have sent bytes; poll, do not resend it. Never starts a process.",
        fields: &[
            Field("session_id", true, Shape::Text(41)),
            Field("chars", true, Shape::Text(8192)),
            Field("yield_time_ms", false, Shape::Natural),
        ],
        handler: |terminal, _, owner, _, args| {
            terminal.interact(owner, serde_json::from_value(args)?)
        },
    },
];

pub(crate) fn catalog() -> Vec<(&'static str, &'static str, Value)> {
    TOOLS
        .iter()
        .map(|tool| {
            (
                tool.name,
                tool.description,
                agent_tool::parameters(tool.fields),
            )
        })
        .collect()
}

pub(crate) fn resolve_call(alias: &str, arguments: Value) -> Result<Invocation> {
    let registration = TOOLS
        .iter()
        .enumerate()
        .find_map(|(i, tool)| (alias == format!("dl_tool_{i}")).then_some(tool))
        .context("Tool alias was not offered")?;
    agent_tool::validate(registration.fields, &arguments)?;
    Ok(Invocation {
        name: registration.name.into(),
        revision: terminal_tool_revision(),
        arguments,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Owner {
    pub generation: u64,
    pub core: Actor,
    pub actor: Actor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalStatus {
    Starting,
    Running,
    Draining,
    Exited,
    Failed,
}

impl TerminalStatus {
    fn finished(self) -> bool {
        matches!(self, Self::Exited | Self::Failed)
    }
    fn live(self) -> bool {
        matches!(self, Self::Starting | Self::Running)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalOutput {
    pub generation: u64,
    pub serial: u64,
    pub status: TerminalStatus,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub output: String,
    pub omitted_bytes: u64,
    pub output_incomplete: bool,
    pub error: Option<String>,
}

/// A cheap change detector; it carries no command output or caller data.
#[derive(Default, PartialEq, Eq)]
pub struct TerminalRevision(Vec<(u64, TerminalStatus, u64)>);

#[derive(Serialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "error")]
enum InputStatus {
    Pending,
    Sent,
    Failed(String),
}

struct Log {
    status: TerminalStatus,
    exit: Option<sandbox::Exit>,
    next: u64,
    tail: VecDeque<u8>,
    incomplete: bool,
    error: Option<String>,
    input: Option<InputStatus>,
}

impl Log {
    fn new() -> Self {
        Self {
            status: TerminalStatus::Starting,
            exit: None,
            next: 0,
            tail: VecDeque::new(),
            incomplete: false,
            error: None,
            input: None,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if self.status.finished() {
            return;
        }
        self.next += bytes.len() as u64;
        self.tail.extend(bytes);
        self.tail.drain(..self.tail.len().saturating_sub(TAIL));
    }

    fn output(&self, cursor: u64, limit: usize) -> (String, u64) {
        let first = self.next - self.tail.len() as u64;
        let start = first
            .max(cursor)
            .max(self.next.saturating_sub(limit as u64));
        let bytes: Vec<_> = self
            .tail
            .iter()
            .skip((start - first) as usize)
            .copied()
            .collect();
        (String::from_utf8_lossy(&bytes).into_owned(), start - cursor)
    }

    fn exit_fields(&self) -> (Option<i32>, Option<i32>) {
        match self.exit {
            Some(sandbox::Exit::Code(code)) => (Some(code), None),
            Some(sandbox::Exit::Signal(signal)) => (None, Some(signal)),
            None => (None, None),
        }
    }

    fn incomplete(&self) -> bool {
        self.incomplete || self.status == TerminalStatus::Draining
    }

    fn model_result(&self, session_id: &str, cursor: u64) -> Outcome {
        let (output, omitted) = self.output(cursor, CHUNK);
        let (code, signal) = self.exit_fields();
        let mut reply = json!({"state":self.status, "output":output, "omitted_bytes":omitted,
            "output_incomplete":self.incomplete()});
        if self.status.live() {
            reply["session_id"] = json!(session_id);
        }
        if let Some(code) = code {
            reply["exit_code"] = json!(code);
        }
        if let Some(signal) = signal {
            reply["signal"] = json!(signal);
        }
        if let Some(error) = &self.error {
            reply["error"] = json!(error);
        }
        if let Some(input) = &self.input {
            reply["input"] = json!(input);
        }
        if self.status == TerminalStatus::Failed {
            Outcome::Failure(reply.to_string().into())
        } else {
            Outcome::Success(reply.to_string().into())
        }
    }
}

struct Shared {
    log: Mutex<Log>,
    stop: AtomicBool,
}
impl Shared {
    fn log(&self) -> std::sync::MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct Entry {
    owner: Owner,
    serial: u64,
    launched_by: Request,
    shared: Arc<Shared>,
    revoked: bool,
    model_cursor: u64,
    interaction: Weak<()>,
    input: Option<mpsc::SyncSender<Vec<u8>>>,
}

impl Entry {
    fn retireable(&self) -> bool {
        self.interaction.strong_count() == 0
            && self.shared.log().status.finished()
            && Arc::strong_count(&self.shared) == 1
    }

    fn wait(&mut self, id: String, until: Instant, poll: bool) -> Wait {
        let lease = Arc::new(());
        self.interaction = Arc::downgrade(&lease);
        Wait {
            id,
            owner: self.owner,
            until,
            poll,
            _lease: lease,
        }
    }
}

pub(crate) struct Wait {
    id: String,
    owner: Owner,
    until: Instant,
    poll: bool,
    _lease: Arc<()>,
}

#[derive(Default)]
pub(crate) struct Terminal {
    handles: BTreeMap<String, Entry>,
    next: u64,
}

fn deadline(ms: Option<u64>) -> Instant {
    Instant::now() + Duration::from_millis(ms.unwrap_or(1000).min(5000))
}

impl Terminal {
    pub(crate) fn invoke_device(
        &mut self,
        access: &Access,
        epoch: u64,
        request: &Request,
        invocation: &Invocation,
    ) -> Result<Wait> {
        ensure!(
            access.policy.read_only
                && invocation.name == "exec_command"
                && invocation.arguments["tty"] == false,
            "Device profile requires a read-only pipe invocation"
        );
        invocation.validate()?;
        let owner = Owner {
            generation: epoch,
            core: request.core,
            actor: request.core,
        };
        self.exec(
            access,
            owner,
            request,
            serde_json::from_value(invocation.arguments.clone())?,
        )
    }

    pub(crate) fn poll_device(&mut self, wait: &Wait) -> Result<Option<Value>> {
        let entry = self.owned(&wait.id, wait.owner)?;
        let log = entry.shared.log();
        if !log.status.finished() {
            return Ok(None);
        }
        let (output, omitted) = log.output(0, 1024);
        let (code, signal) = log.exit_fields();
        Ok(Some(
            json!({"state":log.status,"exit_code":code,"signal":signal,
            "output":output,"omitted_bytes":omitted,"output_incomplete":log.incomplete()}),
        ))
    }

    pub(crate) fn owns_session(&self, owner: Owner, id: &str, input: bool) -> bool {
        self.handles.get(id).is_some_and(|entry| {
            !entry.revoked && entry.owner == owner && (!input || entry.input.is_some())
        })
    }

    fn owned(&mut self, id: &str, owner: Owner) -> Result<&mut Entry> {
        self.handles
            .get_mut(id)
            .filter(|entry| !entry.revoked && entry.owner == owner)
            .context("Unknown terminal session")
    }

    pub(crate) fn invoke_issued(
        &mut self,
        access: &Access,
        issued: crate::store::IssuedTerminal,
    ) -> (Call, Result<Wait>) {
        let (call, owner) = issued.into_parts();
        let result = serde_json::from_str::<Invocation>(&call.action)
            .context("Invalid committed terminal invocation")
            .and_then(|invocation| self.invoke(access, owner, &call, invocation));
        (call, result)
    }

    fn invoke(
        &mut self,
        access: &Access,
        owner: Owner,
        call: &Call,
        invocation: Invocation,
    ) -> Result<Wait> {
        let tool = invocation.validate()?;
        (tool.handler)(self, access, owner, call, invocation.arguments)
    }

    fn exec(
        &mut self,
        access: &Access,
        owner: Owner,
        request: &Request,
        args: Exec,
    ) -> Result<Wait> {
        let until = deadline(args.yield_time_ms);
        let tty = args.tty;
        let invocation = access.invocation(args)?;
        if self.handles.len() >= MAX_HANDLES {
            let stale = self
                .handles
                .iter()
                .filter(|(_, e)| e.retireable())
                .min_by_key(|(_, e)| e.serial)
                .map(|(id, _)| id.clone())
                .context("Terminal process capacity is exhausted")?;
            self.handles.remove(&stale);
        }
        self.next = self
            .next
            .checked_add(1)
            .context("Terminal session IDs exhausted")?;
        let id = format!("{}:{}", owner.generation, self.next);
        let shared = Arc::new(Shared {
            log: Mutex::new(Log::new()),
            stop: AtomicBool::new(false),
        });
        let (input, receiver) = if tty {
            let (tx, rx) = mpsc::sync_channel(1);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        let child_state = shared.clone();
        let bundle = access.bundle.clone();
        let policy = access.policy.clone();
        thread::Builder::new()
            .name("dl-terminal".into())
            .spawn(move || {
                if let Err(error) =
                    supervise(child_state.clone(), &policy, invocation, bundle, receiver)
                {
                    let mut log = child_state.log();
                    log.status = TerminalStatus::Failed;
                    log.error = Some(format!("{error:#}"));
                    log.incomplete = true;
                }
            })?;
        let mut entry = Entry {
            owner,
            serial: self.next,
            launched_by: request.clone(),
            shared,
            revoked: false,
            model_cursor: 0,
            interaction: Weak::new(),
            input,
        };
        let wait = entry.wait(id.clone(), until, false);
        self.handles.insert(id, entry);
        Ok(wait)
    }

    fn interact(&mut self, owner: Owner, args: WriteStdin) -> Result<Wait> {
        let until = deadline(args.yield_time_ms);
        let entry = self.owned(&args.session_id, owner)?;
        ensure!(
            entry.interaction.strong_count() == 0,
            "Terminal session already has a pending call"
        );
        if !args.chars.is_empty() {
            ensure!(
                args.chars.len() <= MAX_INPUT,
                "Terminal input exceeds 8192 bytes"
            );
            let mut log = entry.shared.log();
            ensure!(
                log.status.live(),
                "Terminal process is no longer accepting input"
            );
            let stdin = entry
                .input
                .as_ref()
                .context("Terminal stdin is closed; start with tty=true to provide input")?;
            ensure!(
                !matches!(log.input, Some(InputStatus::Pending)),
                "A terminal write is pending; poll with empty chars"
            );
            stdin
                .try_send(args.chars.into_bytes())
                .context("Terminal input transport is unavailable")?;
            log.input = Some(InputStatus::Pending);
        }
        Ok(entry.wait(args.session_id, until, true))
    }

    pub fn poll(&mut self, wait: &Wait) -> Result<Option<Outcome>> {
        let entry = self.owned(&wait.id, wait.owner)?;
        let log = entry.shared.log();
        if log.status.finished()
            || Instant::now() >= wait.until
            || (log.status == TerminalStatus::Running
                && wait.poll
                && log.next > entry.model_cursor
                && !matches!(log.input, Some(InputStatus::Pending)))
        {
            let result = log.model_result(&wait.id, entry.model_cursor);
            entry.model_cursor = log.next;
            return Ok(Some(result));
        }
        Ok(None)
    }

    pub fn fence(&mut self, keep: impl Fn(Owner, &Request) -> bool) {
        self.handles.retain(|_, entry| {
            if !entry.revoked && !keep(entry.owner, &entry.launched_by) {
                entry.revoked = true;
                entry.input = None;
                entry.shared.stop.store(true, Ordering::Release);
            }
            !entry.revoked || !entry.retireable()
        });
    }

    pub fn stop_all(&mut self) {
        self.fence(|_, _| false);
    }

    pub(crate) fn stop_device(&mut self) {
        self.stop_all();
        // Let the supervisor observe the stop before the daemon executable
        // exits. This budget is not an acknowledgement of child termination.
        let until = Instant::now() + Duration::from_secs(2);
        while self
            .handles
            .values()
            .any(|entry| !entry.shared.log().status.finished())
            && Instant::now() < until
        {
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn needs_fence(&self) -> bool {
        self.handles
            .values()
            .any(|entry| entry.revoked || !entry.shared.log().status.finished())
    }

    pub fn revision(&self) -> TerminalRevision {
        TerminalRevision(
            self.handles
                .values()
                .filter(|entry| !entry.revoked)
                .map(|entry| {
                    let log = entry.shared.log();
                    (entry.serial, log.status, log.next)
                })
                .collect(),
        )
    }

    pub fn output(&self, core: Actor) -> Vec<TerminalOutput> {
        let mut snapshots = self
            .handles
            .values()
            .filter(|e| !e.revoked && e.owner.core == core)
            .map(|e| {
                let log = e.shared.log();
                let (output, omitted_bytes) = log.output(0, TAIL);
                let (exit_code, signal) = log.exit_fields();
                TerminalOutput {
                    generation: e.owner.generation,
                    serial: e.serial,
                    status: log.status,
                    output,
                    omitted_bytes,
                    exit_code,
                    signal,
                    output_incomplete: log.incomplete(),
                    error: log.error.clone(),
                }
            })
            .collect::<Vec<_>>();
        snapshots.sort_unstable_by_key(|e| e.serial);
        snapshots
    }
}

pub(crate) fn device_invocation(cmd: String) -> Result<Invocation> {
    ensure!(
        !cmd.is_empty() && !cmd.contains('\0'),
        "Empty or invalid locally approved command"
    );
    resolve_call("dl_tool_0", json!({"cmd":cmd,"tty":false}))
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn drain(
    mut pipe: sandbox::Output,
    shared: Arc<Shared>,
    bundle: Arc<CommandPath>,
) -> io::Result<thread::JoinHandle<io::Result<()>>> {
    thread::Builder::new()
        .name("dl-terminal-output".into())
        .spawn(move || {
            let _bundle = bundle;
            let mut bytes = [0; 4096];
            loop {
                let n = pipe.read(&mut bytes)?;
                if n == 0 {
                    return Ok(());
                }
                let mut log = shared.log();
                if log.status.finished() {
                    return Ok(());
                }
                log.append(&bytes[..n]);
            }
        })
}

fn writer(
    mut pipe: sandbox::Input,
    rx: mpsc::Receiver<Vec<u8>>,
    shared: Arc<Shared>,
    bundle: Arc<CommandPath>,
) -> io::Result<()> {
    thread::Builder::new()
        .name("dl-terminal-input".into())
        .spawn(move || {
            let _bundle = bundle;
            loop {
                if shared.stop.load(Ordering::Acquire) || !shared.log().status.live() {
                    break;
                }
                let bytes = match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(bytes) => bytes,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                if shared.stop.load(Ordering::Acquire) || !shared.log().status.live() {
                    break;
                }
                let sent = pipe.write_all(&bytes).and_then(|()| pipe.flush());
                let failed = sent.is_err();
                let mut log = shared.log();
                if matches!(log.input, Some(InputStatus::Pending)) {
                    log.input = Some(match sent {
                        Ok(()) => InputStatus::Sent,
                        Err(error) => InputStatus::Failed(format!(
                            "Input may have been partially sent: {error}"
                        )),
                    });
                }
                if failed {
                    break;
                }
            }
            let mut log = shared.log();
            if matches!(log.input, Some(InputStatus::Pending)) {
                log.input = Some(InputStatus::Failed(
                    "Terminal input closed; delivery is unknown".into(),
                ));
            }
        })?;
    Ok(())
}

fn supervise(
    shared: Arc<Shared>,
    policy: &sandbox::Policy,
    invocation: sandbox::Invocation,
    bundle: Arc<CommandPath>,
    input: Option<mpsc::Receiver<Vec<u8>>>,
) -> Result<()> {
    ensure!(
        !shared.stop.load(Ordering::Acquire),
        "Terminal startup cancelled"
    );
    let transport = match (input.is_some(), cfg!(windows)) {
        (true, true) => sandbox::Transport::BrokerPipes,
        (true, false) => sandbox::Transport::Pty,
        (false, _) => sandbox::Transport::Pipes,
    };
    let bridged = transport == sandbox::Transport::BrokerPipes;
    let mut child = sandbox::Child::spawn_with_transport(policy, invocation, transport)
        .context("Native sandbox refused terminal startup")?;
    let mut readers = vec![drain(
        child.take_stdout().context("Sandbox stdout unavailable")?,
        shared.clone(),
        bundle.clone(),
    )?];
    let broker = Arc::new(BrokerState::default());
    if transport != sandbox::Transport::Pty {
        let stderr = child.take_stderr().context("Sandbox stderr unavailable")?;
        readers.push(if bridged {
            broker_control(stderr, shared.clone(), broker.clone())?
        } else {
            drain(stderr, shared.clone(), bundle.clone())?
        });
    }
    if let Some(input) = input {
        writer(
            child
                .take_stdin()
                .context("Sandbox PTY input unavailable")?,
            input,
            shared.clone(),
            bundle,
        )?;
    }
    if !bridged {
        shared.log().status = TerminalStatus::Running;
    }
    let exit = loop {
        if let Some(exit) = child.poll()? {
            break exit;
        }
        if shared.stop.load(Ordering::Acquire) {
            child.cancel()?;
        }
        thread::sleep(Duration::from_millis(20));
    };
    {
        let mut log = shared.log();
        log.status = TerminalStatus::Draining;
        if !bridged {
            log.exit = Some(exit);
        }
    }
    let deadline = Instant::now() + Duration::from_millis(150);
    while !readers.iter().all(thread::JoinHandle::is_finished) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let mut incomplete = false;
    for reader in readers {
        incomplete |= !reader.is_finished() || !matches!(reader.join(), Ok(Ok(())));
    }
    let mut log = shared.log();
    log.incomplete = incomplete || (bridged && !broker.drained.load(Ordering::Acquire));
    if matches!(log.input, Some(InputStatus::Pending)) {
        log.input = Some(InputStatus::Failed(
            "Terminal exited before input delivery was confirmed".into(),
        ));
    }
    if bridged && log.exit.is_none() {
        log.status = TerminalStatus::Failed;
        log.error = Some(
            if broker.started.load(Ordering::Acquire) {
                "The sandboxed ConPTY broker did not report shell exit"
            } else {
                "Sandboxed ConPTY startup was not confirmed"
            }
            .into(),
        );
    } else {
        log.status = TerminalStatus::Exited;
    }
    Ok(())
}

#[derive(Default)]
struct BrokerState {
    started: AtomicBool,
    drained: AtomicBool,
}

fn broker_control(
    pipe: sandbox::Output,
    shared: Arc<Shared>,
    state: Arc<BrokerState>,
) -> io::Result<thread::JoinHandle<io::Result<()>>> {
    use io::{BufRead, BufReader};
    thread::Builder::new()
        .name("dl-terminal-broker".into())
        .spawn(move || {
            let mut pipe = BufReader::new(pipe);
            loop {
                let mut line = Vec::new();
                if pipe.by_ref().take(4096).read_until(b'\n', &mut line)? == 0 {
                    return Ok(());
                }
                let record = std::str::from_utf8(&line)
                    .unwrap_or_default()
                    .trim_end_matches(['\r', '\n']);
                let mut log = shared.log();
                if log.status.finished() {
                    return Ok(());
                }
                if record == CommandPath::PTY_STARTED {
                    state.started.store(true, Ordering::Release);
                    if log.status == TerminalStatus::Starting {
                        log.status = TerminalStatus::Running;
                    }
                } else if state.started.load(Ordering::Acquire)
                    && let Some(code) = record
                        .strip_prefix(CommandPath::PTY_EXIT)
                        .and_then(|s| s.parse().ok())
                {
                    log.exit = Some(sandbox::Exit::Code(code));
                    log.status = TerminalStatus::Draining;
                } else if log.exit.is_some() && record == CommandPath::PTY_DRAINED {
                    state.drained.store(true, Ordering::Release);
                } else {
                    log.append(&line);
                }
            }
        })
}
