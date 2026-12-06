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
    /// The trusted `dl-bash` executable image, published privately per Host.
    pub bash_image: &'static [u8],
    pub runtime_reads: Vec<PathBuf>,
    /// Parent of the workspaces of Sessions without a project folder.
    pub general_root: PathBuf,
}

/// DL.Terminal.workspace: each active Session has one writable root.
/// Reviewed extra writes belong only to the requesting Worker.
pub(crate) struct Host {
    bundle: Arc<CommandPath>,
    runtime_reads: Vec<PathBuf>,
    general_root: PathBuf,
    private: Option<PathBuf>,
}

impl Host {
    pub fn new(options: TerminalOptions, private: Option<&Path>) -> Result<Self> {
        std::fs::create_dir_all(&options.general_root)?;
        let general_root = options.general_root.canonicalize()?;
        let private = private.map(Path::canonicalize).transpose()?;
        let bundle = Arc::new(CommandPath::publish(options.bash_image)?);
        let runtime_reads = canonical_reads(options.runtime_reads)?;
        let mut fixed = vec![general_root.clone(), bundle.directory().canonicalize()?];
        fixed.extend(runtime_reads.iter().cloned());
        disjoint(&fixed, private.as_deref())?;
        Ok(Self {
            bundle,
            runtime_reads,
            general_root,
            private,
        })
    }

    /// The Session's root, without creating it; `None` unless active.
    pub(crate) fn workspace(&self, kernel: &Kernel, core: Actor) -> Option<PathBuf> {
        let session = kernel
            .session_records
            .get(&core)
            .filter(|s| s.status == SessionStatus::Active)?;
        match session.binding {
            SessionBinding::Folder(id) => kernel
                .projects
                .get(&id)
                .and_then(|p| Path::new(&p.folder).canonicalize().ok()),
            SessionBinding::Unbound => {
                let root = self.general_root.join(format!("workspace-{core}"));
                Some(root.canonicalize().unwrap_or(root))
            }
        }
    }

    pub fn allows(&self, kernel: &Kernel, core: Actor) -> bool {
        self.workspace(kernel, core).is_some()
    }

    /// AgentPermission ceiling for an extra sandbox scope: an existing
    /// canonical absolute path that is not a volume root and stays clear of
    /// the bundle, runtime, private storage and other Sessions' workspaces.
    pub(crate) fn admits(&self, scope: &crate::PermissionScope) -> bool {
        let crate::PermissionResource::Path(path) = &scope.resource;
        let path = Path::new(path);
        if !path.is_absolute() || path.parent().is_none() {
            return false;
        }
        let Ok(canonical) = path.canonicalize() else {
            return false;
        };
        let overlaps = |other: &Path| canonical.starts_with(other) || other.starts_with(&canonical);
        canonical == path
            && !overlaps(&self.general_root)
            && !overlaps(self.bundle.directory())
            && !self.runtime_reads.iter().any(|read| overlaps(read))
            && !self.private.as_deref().is_some_and(overlaps)
    }

    /// Resolve (and for a general Session create) the root at launch time,
    /// adding the launching Worker's reviewed scopes.
    pub(crate) fn access(
        &self,
        kernel: &Kernel,
        core: Actor,
        extra: &[crate::PermissionScope],
    ) -> Result<Access> {
        let root = self
            .workspace(kernel, core)
            .context("Terminal Session is not active")?;
        std::fs::create_dir_all(&root)?;
        let extra = extra
            .iter()
            .map(|scope| {
                let crate::PermissionResource::Path(path) = &scope.resource;
                sandbox::Grant {
                    path: PathBuf::from(path),
                    access: sandbox::Access::Write,
                }
            })
            .collect();
        Access::build(
            self.bundle.clone(),
            root.canonicalize()?,
            &self.runtime_reads,
            extra,
            self.private.as_deref(),
            true,
        )
    }
}

fn canonical_reads(reads: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    reads
        .into_iter()
        .map(|read| {
            ensure!(
                read.is_absolute(),
                "Terminal runtime paths must be absolute"
            );
            Ok(read.canonicalize()?)
        })
        .collect()
}

fn disjoint(paths: &[PathBuf], private: Option<&Path>) -> Result<()> {
    for (index, path) in paths.iter().enumerate() {
        let overlaps = |other: &Path| path.starts_with(other) || other.starts_with(path);
        ensure!(
            path.parent().is_some() && !paths[index + 1..].iter().any(|p| overlaps(p)),
            "Terminal workspace, runtime and command bundle must be disjoint and cannot be volume roots"
        );
        ensure!(
            !private.is_some_and(overlaps),
            "Terminal scope intersects backend private storage"
        );
    }
    Ok(())
}

/// One launch scope: a canonical root plus the read-only bundle and runtime.
pub(crate) struct Access {
    workspace: PathBuf,
    bundle: Arc<CommandPath>,
    policy: sandbox::Policy,
}

impl Access {
    pub(crate) fn with_tool_port(mut self, port: &crate::bash_tools::Port) -> Result<Self> {
        self.bundle = Arc::new(self.bundle.scoped(&port.names())?);
        self.policy.grants.push(sandbox::Grant {
            path: self.bundle.directory().canonicalize()?,
            access: sandbox::Access::Read,
        });
        self.policy.grants.push(sandbox::Grant {
            path: port.input_path(),
            access: sandbox::Access::Write,
        });
        Ok(self)
    }
    /// The device daemon's host-configured profile stays read-only.
    pub(crate) fn device(
        bash_image: &Path,
        workspace: &Path,
        runtime_reads: Vec<PathBuf>,
    ) -> Result<Self> {
        let bundle = Arc::new(CommandPath::publish(&std::fs::read(bash_image)?)?);
        Self::build(
            bundle,
            workspace.canonicalize()?,
            &canonical_reads(runtime_reads)?,
            Vec::new(),
            None,
            false,
        )
    }

    fn build(
        bundle: Arc<CommandPath>,
        workspace: PathBuf,
        runtime_reads: &[PathBuf],
        extra: Vec<sandbox::Grant>,
        private: Option<&Path>,
        writable: bool,
    ) -> Result<Self> {
        ensure!(
            workspace.is_dir() && workspace.parent().is_some(),
            "Terminal requires a non-root workspace directory"
        );
        let mut paths = vec![workspace.clone(), bundle.directory().canonicalize()?];
        paths.extend(runtime_reads.iter().cloned());
        paths.extend(extra.iter().map(|grant| grant.path.clone()));
        disjoint(&paths, private)?;
        let fixed = paths.len() - extra.len();
        let mut grants: Vec<_> = paths
            .into_iter()
            .take(fixed)
            .enumerate()
            .map(|(index, path)| sandbox::Grant {
                path,
                access: if writable && index == 0 {
                    sandbox::Access::Write
                } else {
                    sandbox::Access::Read
                },
            })
            .collect();
        grants.extend(extra);
        Ok(Self {
            workspace,
            bundle,
            policy: sandbox::Policy {
                grants,
                exclusions: vec![],
                read_only: !writable,
                host_reads: writable,
            },
        })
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
            "Terminal working directory is outside the Session workspace"
        );
        let argv = if cfg!(windows) && args.tty {
            CommandPath::pty_args(args.cmd, self.policy.host_reads)
        } else {
            CommandPath::command_args(args.cmd, self.policy.host_reads)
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

impl Invocation {
    pub(crate) fn same_operation(&self, other: &Self) -> bool {
        if self.name != other.name {
            return false;
        }
        if self.name == "bash" {
            let parse = |call: &Self| serde_json::from_value::<Exec>(call.arguments.clone()).ok();
            if let (Some(a), Some(b)) = (parse(self), parse(other)) {
                return a.cmd == b.cmd
                    && a.workdir.unwrap_or_default() == b.workdir.unwrap_or_default();
            }
        } else if self.name == "write_stdin" {
            return self.arguments["session_id"] == other.arguments["session_id"]
                && self.arguments["chars"] == other.arguments["chars"];
        }
        self.arguments == other.arguments
    }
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
        name: "bash",
        description: "Bash 5.3-compatible (Rubash). Each call starts a new sandboxed shell. Set tty=true for a PTY. If a session_id is returned, poll it with write_stdin and empty chars.",
        fields: &[
            Field("cmd", true, Shape::Text(8192)),
            Field("workdir", false, Shape::Text(16384)),
            Field("tty", false, Shape::Bool),
            Field("yield_time_ms", false, Shape::Natural),
        ],
        handler: |terminal, access, owner, call, args| {
            terminal.exec(
                access,
                owner,
                &call.request,
                serde_json::from_value(args)?,
                None,
            )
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

pub(crate) fn catalog() -> Vec<(&'static str, String, Value)> {
    TOOLS
        .iter()
        .map(|tool| {
            (
                tool.name,
                format!(
                    "{} yield_time_ms controls how long this call waits before returning (default {DEFAULT_WAIT_MS} ms, capped at {MAX_WAIT_MS} ms); it is not a process timeout.",
                    tool.description,
                ),
                agent_tool::parameters(tool.fields),
            )
        })
        .collect()
}

pub(crate) fn resolve_call(alias: &str, mut arguments: Value) -> Result<Invocation> {
    let registration = TOOLS
        .iter()
        .find(|tool| alias == tool.name)
        .context("Tool alias was not offered")?;
    if alias == "bash" {
        let fields = arguments
            .as_object_mut()
            .context("Tool arguments must be an object")?;
        if let Some(command) = fields.remove("command") {
            if let Some(cmd) = fields.get("cmd") {
                ensure!(
                    cmd.as_str()
                        .is_some_and(|text| command.as_str() == Some(text)),
                    "Conflicting tool arguments: cmd and command must be identical strings"
                );
            } else {
                fields.insert("cmd".into(), command);
            }
        }
    }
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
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

    fn model_result(&self, session_id: &str, cursor: u64, submitted_input: bool) -> Outcome {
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
        if self.status == TerminalStatus::Failed
            || (submitted_input && matches!(self.input, Some(InputStatus::Failed(_))))
        {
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
    workspace: PathBuf,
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

    fn wait(&mut self, id: String, until: Instant, poll: bool, submitted_input: bool) -> Wait {
        let lease = Arc::new(());
        self.interaction = Arc::downgrade(&lease);
        Wait {
            id,
            owner: self.owner,
            until,
            poll,
            submitted_input,
            _lease: lease,
        }
    }
}

pub(crate) struct Wait {
    pub(crate) id: String,
    owner: Owner,
    until: Instant,
    poll: bool,
    submitted_input: bool,
    _lease: Arc<()>,
}

#[derive(Default)]
pub(crate) struct Terminal {
    handles: BTreeMap<String, Entry>,
    next: u64,
}

const DEFAULT_WAIT_MS: u64 = 1000;
const MAX_WAIT_MS: u64 = 5000;

fn deadline(ms: Option<u64>) -> Instant {
    Instant::now() + Duration::from_millis(ms.unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS))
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
                && invocation.name == "bash"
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
            None,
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
        port: Option<&Path>,
    ) -> (Call, Result<Wait>) {
        let (call, owner) = issued.into_parts();
        let result = serde_json::from_str::<Invocation>(&call.action)
            .context("Invalid committed terminal invocation")
            .and_then(|invocation| {
                if let Some(port) = port {
                    ensure!(
                        invocation.name == "bash",
                        "A tool port requires a new Bash process"
                    );
                    invocation.validate()?;
                    self.exec(
                        access,
                        owner,
                        &call.request,
                        serde_json::from_value(invocation.arguments)?,
                        Some(port),
                    )
                } else {
                    self.invoke(access, owner, &call, invocation)
                }
            });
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
        port: Option<&Path>,
    ) -> Result<Wait> {
        let until = deadline(args.yield_time_ms);
        let tty = args.tty;
        let mut invocation = access.invocation(args)?;
        if let Some(port) = port {
            invocation.args.extend([
                "--dl-tool-port".into(),
                port.to_str().context("Invalid tool port path")?.into(),
            ]);
        }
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
            workspace: access.workspace.clone(),
            shared,
            revoked: false,
            model_cursor: 0,
            interaction: Weak::new(),
            input,
        };
        let wait = entry.wait(id.clone(), until, false, false);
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
        let submitted_input = !args.chars.is_empty();
        if submitted_input {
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
        Ok(entry.wait(args.session_id, until, true, submitted_input))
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
            let result = log.model_result(&wait.id, entry.model_cursor, wait.submitted_input);
            entry.model_cursor = log.next;
            return Ok(Some(result));
        }
        Ok(None)
    }

    /// `keep` sees the root each handle was launched in, so moving a Session
    /// to another root fences its earlier processes.
    pub fn fence(&mut self, keep: impl Fn(Owner, &Request, &Path) -> bool) {
        self.handles.retain(|_, entry| {
            if !entry.revoked && !keep(entry.owner, &entry.launched_by, &entry.workspace) {
                entry.revoked = true;
                entry.input = None;
                entry.shared.stop.store(true, Ordering::Release);
            }
            !entry.revoked || !entry.retireable()
        });
    }

    pub fn stop_all(&mut self) {
        self.fence(|_, _, _| false);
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

    pub(crate) fn port_state(&self, id: &str) -> Option<bool> {
        self.handles
            .get(id)
            .filter(|e| !e.revoked)
            .map(|e| e.shared.log().status.live())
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
    resolve_call("bash", json!({"cmd":cmd,"tty":false}))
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
