//! Translation of DL.Terminal; native effects belong to the library ports.
#[cfg(target_os = "android")]
pub(crate) mod android;
#[cfg(not(target_family = "wasm"))]
mod archive;
#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod native_tests;
pub(crate) mod process;
#[cfg(target_family = "wasm")]
pub(crate) mod wasm_linux;

pub use crate::command_review::TerminalMode;

/// `DL.Terminal.WasmBootStage`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WasmBootStage {
    PreparingStorage,
    DownloadingAssets,
    DecompressingImage,
    StartingVm,
    BootingKernel,
    VerifyingRuntime,
}

/// `DL.Terminal.wasmBootStageRange`
#[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
pub const fn wasm_boot_stage_range(stage: WasmBootStage) -> (u8, u8) {
    match stage {
        WasmBootStage::PreparingStorage => (2, 10),
        WasmBootStage::DownloadingAssets => (10, 55),
        WasmBootStage::DecompressingImage => (55, 65),
        WasmBootStage::StartingVm => (65, 75),
        WasmBootStage::BootingKernel => (75, 90),
        WasmBootStage::VerifyingRuntime => (90, 99),
    }
}

/// `DL.Terminal.wasmBootPercent`
#[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
pub const fn wasm_boot_percent(stage: WasmBootStage, done: u64, total: u64) -> u8 {
    let (lo, hi) = wasm_boot_stage_range(stage);
    if total == 0 {
        return lo;
    }
    let clamped = if done < total { done } else { total };
    let span = (hi - lo) as u128;
    let pct = (lo as u128) + ((clamped as u128) * span) / (total as u128);
    if pct > 99 { 99 } else { pct as u8 }
}

/// Observable startup progress for the embedded 64-bit WASM Linux VM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WasmBootProgress {
    pub stage: WasmBootStage,
    pub percent: u8,
    pub loaded_bytes: u64,
    pub total_bytes: u64,
    pub memory_mib: u32,
    pub oom_retry: bool,
    pub first_boot_unpack: bool,
}

use crate::agent_tool::{self, Field, Shape};
use crate::kernel::{Actor, Call, Kernel, Outcome, Request, SessionBinding, SessionStatus};
#[cfg(not(target_family = "wasm"))]
use crate::time_port::{Duration, Instant};
use anyhow::{Context, Result, ensure};
#[cfg(not(target_family = "wasm"))]
use daat_locus_bash::CommandPath;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(not(target_family = "wasm"))]
use std::{
    collections::BTreeMap,
    io::{self, Read},
    path::Component,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};
use std::{
    io::Write,
    path::{Path, PathBuf},
};
use uuid::{Builder, Uuid};

pub(crate) const RESOURCE: u64 = 1;
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS terminal_workspaces (
    core INTEGER PRIMARY KEY, uuid BLOB NOT NULL UNIQUE CHECK(length(uuid)=16)
);";
#[cfg(not(target_family = "wasm"))]
const MAX_HANDLES: usize = 16;
#[cfg(not(target_family = "wasm"))]
const CHUNK: usize = 16 * 1024;
const MAX_COMMAND: usize = 16 * 1024;
#[cfg(not(target_family = "wasm"))]
const MAX_INPUT: usize = 8192;

/// Trusted host configuration, never derived from model input.
pub struct TerminalOptions {
    /// The trusted `dl-bash` executable image, installed persistently under `command_root`.
    pub bash_image: &'static [u8],
    /// Persistent application-owned directory for the installed command bundle and launches.
    pub command_root: PathBuf,
    /// Parent of the workspaces of Sessions without a project folder.
    pub general_root: PathBuf,
    pub skill_root: PathBuf,
}

#[cfg(target_os = "android")]
pub struct AndroidTerminalOptions {
    pub launcher: PathBuf,
    pub rootfs: PathBuf,
    pub home: PathBuf,
    pub skill_root: PathBuf,
    pub bash_image: &'static [u8],
    pub command_root: PathBuf,
    pub general_root: PathBuf,
}

/// DL.Terminal.workspace: each active Session has one writable root.
#[cfg(not(target_family = "wasm"))]
pub(crate) struct Host {
    bundle: Arc<CommandPath>,
    general_root: PathBuf,
    skill_root: PathBuf,
    private: Option<PathBuf>,
    #[cfg(target_os = "android")]
    guest: Option<android::Guest>,
}

#[cfg(target_family = "wasm")]
pub(crate) struct Host {
    guest: wasm_linux::Guest,
}

impl Host {
    pub(crate) fn active(kernel: &Kernel, core: Actor) -> bool {
        Self::binding(kernel, core).is_some()
    }

    fn binding(kernel: &Kernel, core: Actor) -> Option<SessionBinding> {
        kernel
            .session_records
            .get(&core)
            .filter(|s| s.status == SessionStatus::Active)
            .map(|s| s.binding)
    }

    fn assigned(db: &Connection, core: Actor) -> Result<Option<[u8; 16]>> {
        Ok(db
            .query_row(
                "SELECT uuid FROM terminal_workspaces WHERE core=?1",
                [core],
                |r| r.get(0),
            )
            .optional()?)
    }
}

#[cfg(not(target_family = "wasm"))]
impl Host {
    pub fn new(options: TerminalOptions, private: Option<&Path>) -> Result<Self> {
        std::fs::create_dir_all(&options.general_root)?;
        let general_root = options.general_root.canonicalize()?;
        let private = private.map(Path::canonicalize).transpose()?;
        let bundle = Arc::new(CommandPath::install(
            &options.command_root,
            options.bash_image,
        )?);
        Ok(Self {
            bundle,
            general_root,
            skill_root: options
                .skill_root
                .canonicalize()
                .unwrap_or(options.skill_root),
            private,
            #[cfg(target_os = "android")]
            guest: None,
        })
    }

    #[cfg(target_os = "android")]
    pub fn new_android(options: AndroidTerminalOptions, private: Option<&Path>) -> Result<Self> {
        std::fs::create_dir_all(&options.general_root)?;
        let general_root = options.general_root.canonicalize()?;
        let private = private.map(Path::canonicalize).transpose()?;
        let bundle = Arc::new(CommandPath::install(
            &options.command_root,
            options.bash_image,
        )?);
        let guest = android::Guest::new(options.launcher, options.rootfs, options.home)?;
        guest.verify(&bundle)?;
        Ok(Self {
            bundle,
            general_root,
            skill_root: options
                .skill_root
                .canonicalize()
                .unwrap_or(options.skill_root),
            private,
            guest: Some(guest),
        })
    }

    pub(crate) fn ready(&self) -> bool {
        true
    }

    pub(crate) fn probe_pending(&self) -> bool {
        false
    }

    pub(crate) fn poll_probe(&mut self) -> bool {
        false
    }

    fn folder(kernel: &Kernel, id: u64) -> Result<PathBuf> {
        let project = kernel
            .projects
            .get(&id)
            .context("Terminal project is unavailable")?;
        Ok(Path::new(&project.folder).canonicalize()?)
    }

    fn bound_directory(&self, id: [u8; 16]) -> Result<PathBuf> {
        let root = self
            .general_root
            .join(format!("workspace-{}", Uuid::from_bytes(id)));
        ensure!(
            root.canonicalize()? == root && root.is_dir(),
            "Terminal workspace directory binding changed"
        );
        Ok(root)
    }

    /// Observe an existing binding without reserving a path or creating files.
    pub(crate) fn workspace(
        &self,
        db: &Connection,
        kernel: &Kernel,
        core: Actor,
    ) -> Option<PathBuf> {
        match Self::binding(kernel, core)? {
            SessionBinding::Folder(id) => Self::folder(kernel, id).ok(),
            SessionBinding::Unbound => self.bound_directory(Self::assigned(db, core).ok()??).ok(),
        }
    }

    pub(crate) fn skill_sources(
        &self,
        kernel: &Kernel,
        core: Actor,
    ) -> Vec<(PathBuf, String, PathBuf)> {
        let home = self
            .skill_root
            .parent()
            .and_then(Path::parent)
            .unwrap_or(&self.skill_root)
            .to_owned();
        let mut sources = vec![(
            self.skill_root.clone(),
            if cfg!(target_os = "android") {
                "/root/.agents/skills".to_owned()
            } else {
                self.skill_root.to_string_lossy().into_owned()
            },
            home,
        )];
        if let Some(SessionBinding::Folder(id)) = Self::binding(kernel, core)
            && let Ok(root) = Self::folder(kernel, id)
        {
            let manifest_root = root.join(".agents/skills");
            let bash_root = if cfg!(target_os = "android") {
                "/workspace/.agents/skills".to_owned()
            } else {
                manifest_root.to_string_lossy().into_owned()
            };
            sources.push((manifest_root, bash_root, root));
        }
        sources
    }

    fn prepare_workspace(&self, db: &Connection, kernel: &Kernel, core: Actor) -> Result<PathBuf> {
        match Self::binding(kernel, core).context("Terminal Session is not active")? {
            SessionBinding::Folder(id) => return Self::folder(kernel, id),
            SessionBinding::Unbound => (),
        }
        if let Some(id) = Self::assigned(db, core)? {
            return self.bound_directory(id);
        }
        ensure!(
            self.general_root.canonicalize()? == self.general_root,
            "Terminal workspace parent binding changed"
        );
        for _ in 0..8 {
            let mut random = [0; 16];
            getrandom::fill(&mut random)
                .map_err(|_| anyhow::anyhow!("Terminal workspace randomness unavailable"))?;
            let id = Builder::from_random_bytes(random).into_uuid();
            let root = self.general_root.join(format!("workspace-{id}"));
            match std::fs::create_dir(&root) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
            let root = self.bound_directory(*id.as_bytes())?;
            if let Err(error) = db.execute(
                "INSERT INTO terminal_workspaces(core,uuid) VALUES (?1,?2)",
                params![core, id.as_bytes().as_slice()],
            ) {
                let _ = std::fs::remove_dir(&root);
                return Err(error.into());
            }
            return Ok(root);
        }
        anyhow::bail!("Could not allocate a fresh terminal workspace")
    }

    pub fn allows(&self, kernel: &Kernel, core: Actor) -> bool {
        match Self::binding(kernel, core) {
            Some(SessionBinding::Folder(id)) => Self::folder(kernel, id).is_ok(),
            Some(SessionBinding::Unbound) => true,
            None => false,
        }
    }

    /// Resolve (and for a general Session create) the root at launch time.
    pub(crate) fn access(&self, db: &Connection, kernel: &Kernel, core: Actor) -> Result<Access> {
        let root = self.prepare_workspace(db, kernel, core)?;
        Ok(Access {
            workspace: root,
            bundle: self.bundle.clone(),
            spool_dir: self.private.clone(),
            #[cfg(target_os = "android")]
            guest: self.guest.clone(),
        })
    }
}

#[cfg(target_family = "wasm")]
impl Host {
    pub fn new(_options: TerminalOptions, _private: Option<&Path>) -> Result<Self> {
        anyhow::bail!(
            "Host filesystem terminal runtime is unsupported on WASM; call configure_wasm_terminal"
        )
    }

    pub fn new_wasm(options: wasm_linux::WasmTerminalOptions) -> Result<Self> {
        let guest = wasm_linux::Guest::start(options)?;
        Ok(Self { guest })
    }

    pub(crate) fn wasm_guest(&self) -> &wasm_linux::Guest {
        &self.guest
    }

    pub(crate) fn wasm_state(&self) -> wasm_linux::WasmGuestState {
        self.guest.status()
    }

    pub(crate) fn open_tool_port(&self, commands: &[String]) -> Result<wasm_linux::WasmToolPort> {
        self.guest.open_tool_port(commands)
    }

    pub(crate) fn ready(&self) -> bool {
        self.guest.ready()
    }

    pub(crate) fn probe_pending(&self) -> bool {
        self.guest.probe_pending()
    }

    pub(crate) fn poll_probe(&mut self) -> bool {
        self.guest.poll_probe()
    }

    pub(crate) fn list_home_dirs(
        &self,
        rel_path: &str,
    ) -> wasm_linux::WasmReplyFuture<Vec<String>> {
        self.guest.list_home_dirs(rel_path)
    }

    pub(crate) fn create_home_dir(&self, rel_path: &str) -> wasm_linux::WasmReplyFuture<()> {
        self.guest.create_home_dir(rel_path)
    }

    fn folder(kernel: &Kernel, id: u64) -> Result<PathBuf> {
        let project = kernel
            .projects
            .get(&id)
            .context("Terminal project is unavailable")?;
        wasm_linux::validate_workspace_spec(&project.folder).map(PathBuf::from)
    }

    fn bound_directory(&self, id: [u8; 16]) -> Result<PathBuf> {
        let name = format!("workspace-{}", Uuid::from_bytes(id));
        ensure!(
            crate::web_vfs::workspace_exists(&name),
            "Terminal workspace directory binding changed"
        );
        Ok(PathBuf::from(name))
    }

    pub(crate) fn workspace(
        &self,
        db: &Connection,
        kernel: &Kernel,
        core: Actor,
    ) -> Option<PathBuf> {
        match Self::binding(kernel, core)? {
            SessionBinding::Folder(id) => Self::folder(kernel, id).ok(),
            SessionBinding::Unbound => self.bound_directory(Self::assigned(db, core).ok()??).ok(),
        }
    }

    pub(crate) fn skill_sources(
        &self,
        _kernel: &Kernel,
        _core: Actor,
    ) -> Vec<(PathBuf, String, PathBuf)> {
        Vec::new()
    }

    fn prepare_workspace(&self, db: &Connection, kernel: &Kernel, core: Actor) -> Result<PathBuf> {
        match Self::binding(kernel, core).context("Terminal Session is not active")? {
            SessionBinding::Folder(id) => return Self::folder(kernel, id),
            SessionBinding::Unbound => (),
        }
        if let Some(id) = Self::assigned(db, core)? {
            return self.bound_directory(id);
        }
        for _ in 0..8 {
            let mut random = [0; 16];
            getrandom::fill(&mut random)
                .map_err(|_| anyhow::anyhow!("Terminal workspace randomness unavailable"))?;
            let id = Builder::from_random_bytes(random).into_uuid();
            let name = format!("workspace-{id}");
            match crate::web_vfs::reserve_workspace_dir_sync(&name) {
                Ok(true) => (),
                Ok(false) => continue,
                Err(error) => anyhow::bail!("Could not create OPFS terminal workspace: {error}"),
            }
            if let Err(error) = db.execute(
                "INSERT INTO terminal_workspaces(core,uuid) VALUES (?1,?2)",
                params![core, id.as_bytes().as_slice()],
            ) {
                crate::web_vfs::rollback_uncommitted_workspace_dir(&name);
                return Err(error.into());
            }
            return Ok(PathBuf::from(name));
        }
        anyhow::bail!("Could not allocate a fresh terminal workspace")
    }

    pub fn allows(&self, kernel: &Kernel, core: Actor) -> bool {
        if !self.ready() {
            return false;
        }
        match Self::binding(kernel, core) {
            Some(SessionBinding::Folder(id)) => Self::folder(kernel, id).is_ok(),
            Some(SessionBinding::Unbound) => true,
            None => false,
        }
    }

    pub(crate) fn access(&self, db: &Connection, kernel: &Kernel, core: Actor) -> Result<Access> {
        ensure!(
            self.guest.ready(),
            "WASM Linux terminal runtime is unavailable"
        );
        let root = self.prepare_workspace(db, kernel, core)?;
        let workspace = root
            .to_str()
            .context("Invalid WASM workspace directory identifier")?
            .to_owned();
        Ok(Access {
            workspace,
            guest: self.guest.clone(),
        })
    }
}

/// One launch scope: a canonical workspace root plus the bundled shell runtime.
#[cfg(not(target_family = "wasm"))]
pub(crate) struct Access {
    workspace: PathBuf,
    bundle: Arc<CommandPath>,
    spool_dir: Option<PathBuf>,
    #[cfg(target_os = "android")]
    guest: Option<android::Guest>,
}

#[cfg(target_family = "wasm")]
pub(crate) struct Access {
    workspace: String,
    guest: wasm_linux::Guest,
}

#[cfg(not(target_family = "wasm"))]
impl Access {
    pub(crate) fn with_tool_port(mut self, port: &crate::bash_tools::Port) -> Result<Self> {
        self.bundle = Arc::new(self.bundle.scoped(port.names())?);
        Ok(self)
    }

    fn invocation(&self, args: Exec, port: Option<&Path>) -> Result<process::Invocation> {
        ensure!(
            !args.cmd.is_empty() && args.cmd.len() <= MAX_COMMAND && !args.cmd.contains('\0'),
            "Terminal command is empty, too long or contains NUL"
        );
        let current = self.workspace.canonicalize()?;
        ensure!(
            current == self.workspace,
            "Terminal workspace binding changed"
        );
        #[cfg(target_os = "android")]
        let workdir = if self.guest.is_some() {
            args.workdir
                .map(|path| -> Result<_> {
                    if path == self.workspace || path.starts_with(&self.workspace) {
                        Ok(path)
                    } else if let Ok(relative) = path.strip_prefix("/workspace") {
                        Ok(current.join(relative))
                    } else {
                        ensure!(
                            !path.is_absolute(),
                            "Use /workspace or a relative working directory"
                        );
                        Ok(path)
                    }
                })
                .transpose()?
        } else {
            args.workdir
        };
        #[cfg(not(target_os = "android"))]
        let workdir = args.workdir;
        let directory = match workdir {
            None => current,
            Some(path) if path.is_absolute() => path.canonicalize()?,
            Some(path) => {
                ensure!(
                    !matches!(
                        path.components().next(),
                        Some(Component::Prefix(_) | Component::RootDir)
                    ),
                    "Terminal working directory must be absolute or relative to the Session workspace"
                );
                current.join(path).canonicalize()?
            }
        };
        ensure!(
            directory.is_dir(),
            "Terminal working directory is not a directory"
        );
        let mut argv = if cfg!(windows) && args.tty {
            CommandPath::pty_args(args.cmd, true)
        } else {
            CommandPath::command_args(args.cmd, true)
        };
        #[cfg(target_os = "android")]
        if let Some(guest) = &self.guest {
            return guest.invocation(&self.workspace, &directory, &self.bundle, port, argv);
        }
        if let Some(port) = port {
            argv.extend([
                "--dl-tool-port".into(),
                port.to_str().context("Invalid tool port path")?.into(),
            ]);
        }
        Ok(process::Invocation {
            executable: self.bundle.shell(),
            directory,
            args: argv,
        })
    }
}

#[cfg(target_family = "wasm")]
impl Access {
    pub(crate) fn with_tool_port(self, _port: &crate::bash_tools::Port) -> Result<Self> {
        Ok(self)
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
    pub(crate) fn is_bash(&self) -> bool {
        self.name == "bash"
    }

    pub(crate) fn output_read(&self) -> Option<(&str, u64)> {
        if self.name != "write_stdin" {
            return None;
        }
        Some((
            self.arguments["output_id"].as_str()?,
            self.arguments["output_cursor"].as_u64()?,
        ))
    }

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
                && self.arguments["chars"] == other.arguments["chars"]
                && self.arguments["output_id"] == other.arguments["output_id"]
                && self.arguments["output_cursor"] == other.arguments["output_cursor"];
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
        tool.validate(&self.arguments)?;
        Ok(tool)
    }
}

struct Registration {
    name: &'static str,
    description: &'static str,
    fields: &'static [Field],
    #[cfg(not(target_family = "wasm"))]
    handler: fn(&mut Terminal, &Access, Owner, &Call, Value) -> Result<Wait>,
}

impl Registration {
    fn validate(&self, args: &Value) -> Result<()> {
        agent_tool::validate(self.fields, args)?;
        if self.name == "write_stdin" {
            let has = |key| args.get(key).is_some();
            let archive = has("output_id")
                && has("output_cursor")
                && !(has("session_id") || has("chars") || has("yield_time_ms"));
            let live =
                has("session_id") && has("chars") && !(has("output_id") || has("output_cursor"));
            ensure!(
                archive || live,
                "Use output_id and output_cursor to read, or session_id and chars to interact; do not mix them"
            );
        }
        Ok(())
    }
}

const TOOLS: &[Registration] = &[
    Registration {
        name: "bash",
        description: "Bash 5.3-compatible (Rubash). Each call starts a new shell in the current terminal mode. Set tty=true for a PTY. If a session_id is returned, poll it with write_stdin and empty chars. Commands are limited to 16384 bytes; split larger file writes across multiple calls.",
        fields: &[
            Field("cmd", true, Shape::Text(MAX_COMMAND)),
            Field("workdir", false, Shape::Text(16384)),
            Field("tty", false, Shape::Bool),
            Field("yield_time_ms", false, Shape::Natural),
        ],
        #[cfg(not(target_family = "wasm"))]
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
        description: "Use session_id and chars to send up to 8192 bytes to an owned PTY or poll with empty chars. A pending or failed write may already have sent bytes; poll, do not resend it. For read-only output paging, pass only output_id and output_cursor (0 or the last next_output_cursor). This reads immediately, even after exit, without writing or waiting.",
        fields: &[
            Field("session_id", false, Shape::Text(41)),
            Field("chars", false, Shape::Text(8192)),
            Field("yield_time_ms", false, Shape::Natural),
            Field("output_id", false, Shape::Text(36)),
            Field("output_cursor", false, Shape::Natural),
        ],
        #[cfg(not(target_family = "wasm"))]
        handler: |terminal, _, owner, _, args| {
            terminal.interact(owner, serde_json::from_value(args)?)
        },
    },
];

const DEFAULT_WAIT_MS: u64 = 1000;
const MAX_WAIT_MS: u64 = 5000;

pub(crate) fn catalog() -> Vec<(&'static str, String, Value)> {
    TOOLS
        .iter()
        .map(|tool| {
            let mut schema = agent_tool::parameters(tool.fields);
            if tool.name == "bash" {
                schema["properties"]["workdir"]["description"] = json!(
                    "Optional launch directory. Defaults to the Session workspace; relative paths resolve from it. Choose an existing directory. This does not change write permissions."
                );
            } else if tool.name == "write_stdin" {
                schema["anyOf"] = json!([
                    {"required":["output_id", "output_cursor"]},
                    {"required":["session_id", "chars"]}
                ]);
            }
            (
                tool.name,
                format!(
                    "{} yield_time_ms controls how long this call waits before returning (default {DEFAULT_WAIT_MS} ms, capped at {MAX_WAIT_MS} ms); it is not a process timeout.",
                    tool.description,
                ),
                schema,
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
    agent_tool::project_parameters(registration.fields, &mut arguments)?;
    registration.validate(&arguments)?;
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

#[cfg(not(target_family = "wasm"))]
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TerminalOutputPage {
    pub output_id: String,
    pub output: String,
    pub output_cursor: u64,
    pub next_output_cursor: u64,
    pub output_bytes: u64,
    pub has_more_output: bool,
    pub state: TerminalStatus,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub output_incomplete: bool,
    pub missing_output_bytes: u64,
    pub output_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A cheap change detector; it carries no command output or caller data.
#[derive(Default, PartialEq, Eq)]
pub struct TerminalRevision(Vec<(u64, TerminalStatus, u64)>);

// ============================================================================
// Native OS Process Terminal Supervisor (`#[cfg(not(target_family = "wasm"))]`)
// ============================================================================

#[cfg(not(target_family = "wasm"))]
#[derive(Serialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "error")]
enum InputStatus {
    Pending,
    Sent,
    Failed(String),
}

#[cfg(not(target_family = "wasm"))]
struct Log {
    status: TerminalStatus,
    exit: Option<process::Exit>,
    stream: archive::Stream,
    incomplete: bool,
    error: Option<String>,
    input: Option<InputStatus>,
}

#[cfg(not(target_family = "wasm"))]
impl Log {
    fn new(spool: archive::Spool) -> Self {
        Self {
            status: TerminalStatus::Starting,
            exit: None,
            stream: archive::Stream::new(spool),
            incomplete: false,
            error: None,
            input: None,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        if self.status.finished() {
            return;
        }
        self.stream.append(bytes);
    }

    fn page(&self, id: &str, cursor: u64) -> Result<TerminalOutputPage> {
        let total = self.stream.len;
        ensure!(
            cursor <= total,
            "Terminal output cursor is beyond the recorded bytes"
        );
        let end = total.min(cursor.saturating_add(CHUNK as u64));
        let mut bytes = self
            .stream
            .read(cursor, end)
            .context("Could not read terminal archive")?;
        // Keep a pending UTF-8 prefix for the next page (or the next poll).
        // Invalid bytes are still available exactly in the diagnostic export.
        if (end < total || !self.status.finished())
            && let Some(start) = (bytes.len().saturating_sub(3)..bytes.len())
                .rev()
                .find(|&i| bytes[i] & 0xc0 != 0x80)
            && std::str::from_utf8(&bytes[start..]).is_err_and(|e| e.error_len().is_none())
        {
            bytes.truncate(start);
        }
        let next = cursor + bytes.len() as u64;
        let (exit_code, signal) = self.exit_fields();
        Ok(TerminalOutputPage {
            output_id: id.into(),
            output: String::from_utf8_lossy(&bytes).into_owned(),
            output_cursor: cursor,
            next_output_cursor: next,
            output_bytes: total,
            has_more_output: next > cursor && next < total,
            state: self.status,
            exit_code,
            signal,
            output_incomplete: self.incomplete(),
            missing_output_bytes: self.stream.missing,
            output_error: self.stream.error.clone(),
            error: self.error.clone(),
        })
    }

    fn exit_fields(&self) -> (Option<i32>, Option<i32>) {
        match self.exit {
            Some(process::Exit::Code(code)) => (Some(code), None),
            Some(process::Exit::Signal(signal)) => (None, Some(signal)),
            None => (None, None),
        }
    }

    fn incomplete(&self) -> bool {
        self.incomplete || self.stream.error.is_some() || self.status == TerminalStatus::Draining
    }

    fn model_result(
        &self,
        session_id: &str,
        page: TerminalOutputPage,
        submitted_input: bool,
    ) -> Outcome {
        let mut reply = json!(page);
        if self.status.live() {
            reply["session_id"] = json!(session_id);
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

#[cfg(not(target_family = "wasm"))]
struct Shared {
    log: Arc<Mutex<Log>>,
    stop: AtomicBool,
}

#[cfg(not(target_family = "wasm"))]
impl Shared {
    fn log(&self) -> std::sync::MutexGuard<'_, Log> {
        self.log.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(not(target_family = "wasm"))]
struct Entry {
    owner: Owner,
    serial: u64,
    launched_by: Request,
    workspace: PathBuf,
    shared: Arc<Shared>,
    output_id: String,
    revoked: bool,
    model_cursor: u64,
    interaction: Weak<()>,
    input: Option<mpsc::SyncSender<Vec<u8>>>,
}

#[cfg(not(target_family = "wasm"))]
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

#[cfg(not(target_family = "wasm"))]
pub(crate) struct Wait {
    pub(crate) id: String,
    owner: Owner,
    until: Instant,
    poll: bool,
    submitted_input: bool,
    _lease: Arc<()>,
}

#[cfg(not(target_family = "wasm"))]
#[derive(Default)]
pub(crate) struct Terminal {
    handles: BTreeMap<String, Entry>,
    next: u64,
    spool: Option<archive::Spool>,
    archives: BTreeMap<String, Archived>,
}

#[cfg(not(target_family = "wasm"))]
struct Archived {
    owner: Owner,
    serial: u64,
    log: Arc<Mutex<Log>>,
}

#[cfg(not(target_family = "wasm"))]
fn deadline(ms: Option<u64>) -> Instant {
    Instant::now() + Duration::from_millis(ms.unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS))
}

#[cfg(not(target_family = "wasm"))]
impl Terminal {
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
        port: Option<&crate::bash_tools::Port>,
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
                        Some(port.path()),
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
        let invocation = access.invocation(args, port)?;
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
        let mut random = [0; 16];
        getrandom::fill(&mut random)
            .map_err(|_| anyhow::anyhow!("Terminal archive randomness unavailable"))?;
        let output_id = Builder::from_random_bytes(random).into_uuid().to_string();
        ensure!(
            !self.archives.contains_key(&output_id),
            "Terminal archive ID collision"
        );
        if self.spool.is_none() {
            self.spool = Some(archive::Spool::new(access.spool_dir.as_deref())?);
        }
        let spool = self.spool.as_ref().unwrap().clone();
        let log = Arc::new(Mutex::new(Log::new(spool)));
        let shared = Arc::new(Shared {
            log: log.clone(),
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
        thread::Builder::new()
            .name("dl-terminal".into())
            .spawn(move || {
                if let Err(error) = supervise(child_state.clone(), invocation, bundle, receiver) {
                    let mut log = child_state.log();
                    log.status = TerminalStatus::Failed;
                    log.error = Some(format!("{error:#}"));
                    log.incomplete = true;
                }
            })?;
        self.archives.insert(
            output_id.clone(),
            Archived {
                owner,
                serial: self.next,
                log,
            },
        );
        let mut entry = Entry {
            owner,
            serial: self.next,
            launched_by: request.clone(),
            workspace: access.workspace.clone(),
            shared,
            output_id,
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
                && log.stream.len > entry.model_cursor
                && !matches!(log.input, Some(InputStatus::Pending)))
        {
            let page = match log.page(&entry.output_id, entry.model_cursor) {
                Ok(page) => page,
                Err(err) => {
                    let repair = json!({"output_id":entry.output_id,"output_cursor":entry.model_cursor,
                        "output_incomplete":true,"error":err.to_string(),"state":log.status});
                    return Ok(Some(Outcome::Failure(repair.to_string().into())));
                }
            };
            entry.model_cursor = page.next_output_cursor;
            let result = log.model_result(&wait.id, page, wait.submitted_input);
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

    pub(crate) fn stop_session(&mut self, core: Actor) {
        self.fence(|owner, _, _| owner.core != core);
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
                    (entry.serial, log.status, log.stream.len)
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
                let page = log.page("", 0);
                let output_incomplete = log.incomplete() || page.is_err();
                let (output, omitted_bytes) = page.map_or_else(
                    |_| (String::new(), log.stream.len),
                    |p| (p.output, log.stream.len - p.next_output_cursor),
                );
                let (exit_code, signal) = log.exit_fields();
                TerminalOutput {
                    generation: e.owner.generation,
                    serial: e.serial,
                    status: log.status,
                    output,
                    omitted_bytes,
                    exit_code,
                    signal,
                    output_incomplete,
                    error: log.error.clone().or_else(|| log.stream.error.clone()),
                }
            })
            .collect::<Vec<_>>();
        snapshots.sort_unstable_by_key(|e| e.serial);
        snapshots
    }

    pub(crate) fn read_worker(
        &self,
        owner: Owner,
        id: &str,
        cursor: u64,
    ) -> Result<TerminalOutputPage> {
        let archive = self
            .archives
            .get(id)
            .filter(|e| e.owner == owner)
            .context("Unknown terminal output")?;
        archive
            .log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .page(id, cursor)
    }

    pub(crate) fn read_owner(
        &self,
        core: Actor,
        id: &str,
        cursor: u64,
    ) -> Result<TerminalOutputPage> {
        let archive = self
            .archives
            .get(id)
            .filter(|e| e.owner.core == core)
            .context("Unknown terminal output")?;
        archive
            .log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .page(id, cursor)
    }

    pub(crate) fn export(&self, core: Actor, mut writer: impl Write) -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let mut streams: Vec<_> = self
            .archives
            .iter()
            .filter(|(_, e)| e.owner.core == core)
            .collect();
        streams.sort_unstable_by_key(|(_, e)| e.serial);
        writer.write_all(b"[")?;
        for (i, (id, archive)) in streams.into_iter().enumerate() {
            if i != 0 {
                writer.write_all(b",")?;
            }
            writer.write_all(b"{\"metadata\":")?;
            let log = archive.log.lock().unwrap_or_else(|e| e.into_inner());
            let (code, signal) = log.exit_fields();
            let total = log.stream.len;
            serde_json::to_writer(
                &mut writer,
                &json!({"output_id":id,"serial":archive.serial,
                "generation":archive.owner.generation,"worker":archive.owner.actor,
                "status":log.status,"exit_code":code,"signal":signal,"output_bytes":total,
                "output_incomplete":log.incomplete(),"missing_output_bytes":log.stream.missing,
                "output_error":log.stream.error,"error":log.error}),
            )?;
            drop(log);
            // A record has a metadata object and an ordered array of raw pages.
            // Streaming takes a fixed-size buffer, not an entire command output.
            writer.write_all(b",\"output_base64\":[")?;
            let mut start = 0;
            let mut read_error = None;
            while start < total {
                let end = total.min(start.saturating_add(CHUNK as u64));
                let bytes = archive
                    .log
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .stream
                    .read(start, end);
                let bytes = match bytes {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        read_error = Some(error.to_string());
                        break;
                    }
                };
                if start != 0 {
                    writer.write_all(b",")?;
                }
                serde_json::to_writer(&mut writer, &STANDARD.encode(bytes))?;
                start = end;
            }
            writer.write_all(b"],\"export\":")?;
            serde_json::to_writer(
                &mut writer,
                &json!({"exported_bytes":start,"read_error":read_error}),
            )?;
            writer.write_all(b"}")?;
        }
        writer.write_all(b"]")?;
        Ok(())
    }
}

#[cfg(not(target_family = "wasm"))]
impl Drop for Terminal {
    fn drop(&mut self) {
        self.stop_all();
    }
}

#[cfg(not(target_family = "wasm"))]
fn drain(
    mut pipe: process::Output,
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

#[cfg(not(target_family = "wasm"))]
fn writer(
    mut pipe: process::Input,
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

#[cfg(not(target_family = "wasm"))]
fn supervise(
    shared: Arc<Shared>,
    invocation: process::Invocation,
    bundle: Arc<CommandPath>,
    input: Option<mpsc::Receiver<Vec<u8>>>,
) -> Result<()> {
    ensure!(
        !shared.stop.load(Ordering::Acquire),
        "Terminal startup cancelled"
    );
    let transport = match (input.is_some(), cfg!(windows)) {
        (true, true) => process::Transport::BrokerPipes,
        (true, false) => process::Transport::Pty,
        (false, _) => process::Transport::Pipes,
    };
    let bridged = transport == process::Transport::BrokerPipes;
    let mut child =
        process::Child::spawn(&invocation, transport).context("Direct terminal startup failed")?;
    let mut readers = vec![drain(
        child.take_stdout().context("Terminal stdout unavailable")?,
        shared.clone(),
        bundle.clone(),
    )?];
    let broker = Arc::new(BrokerState::default());
    if transport != process::Transport::Pty {
        let stderr = child.take_stderr().context("Terminal stderr unavailable")?;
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
                .context("Terminal PTY input unavailable")?,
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
                "The ConPTY broker did not report shell exit"
            } else {
                "ConPTY startup was not confirmed"
            }
            .into(),
        );
    } else {
        log.status = TerminalStatus::Exited;
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
#[derive(Default)]
struct BrokerState {
    started: AtomicBool,
    drained: AtomicBool,
}

#[cfg(not(target_family = "wasm"))]
fn broker_control(
    pipe: process::Output,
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
                    log.exit = Some(process::Exit::Code(code));
                    log.status = TerminalStatus::Draining;
                } else if log.exit.is_some() && record == CommandPath::PTY_DRAINED {
                    state.drained.store(true, Ordering::Release);
                } else {
                    log.append(&line);
                }
            }
        })
}

// ============================================================================
// WASM Linux VM Terminal Adapter (`#[cfg(target_family = "wasm")]`)
// ============================================================================

#[cfg(target_family = "wasm")]
pub(crate) type Wait = wasm_linux::WasmWait;

#[cfg(target_family = "wasm")]
#[derive(Default)]
pub(crate) struct Terminal {
    guest: Option<wasm_linux::Guest>,
}

#[cfg(target_family = "wasm")]
impl Terminal {
    pub(crate) fn attach_wasm_guest(&mut self, guest: wasm_linux::Guest) {
        if let Some(prev) = self.guest.replace(guest) {
            prev.stop_all();
        }
    }

    pub(crate) fn invoke_issued(
        &mut self,
        access: &Access,
        issued: crate::store::IssuedTerminal,
        port: Option<&crate::bash_tools::Port>,
    ) -> (Call, Result<Wait>) {
        if self.guest.is_none() {
            self.guest = Some(access.guest.clone());
        }
        let (call, owner) = issued.into_parts();
        let result = serde_json::from_str::<Invocation>(&call.action)
            .context("Invalid committed terminal invocation")
            .and_then(|invocation| {
                invocation.validate()?;
                if let Some(port) = port {
                    ensure!(
                        invocation.name == "bash",
                        "A tool port requires a new Bash process"
                    );
                    let args: Exec = serde_json::from_value(invocation.arguments)?;
                    let workdir = args
                        .workdir
                        .as_deref()
                        .map(|p| {
                            p.to_str()
                                .context("Terminal working directory must be UTF-8")
                        })
                        .transpose()?;
                    access.guest.exec(
                        owner,
                        &call.request,
                        &access.workspace,
                        args.cmd,
                        workdir,
                        args.tty,
                        args.yield_time_ms,
                        Some(port.wasm_port()),
                    )
                } else if invocation.name == "bash" {
                    let args: Exec = serde_json::from_value(invocation.arguments)?;
                    let workdir = args
                        .workdir
                        .as_deref()
                        .map(|p| {
                            p.to_str()
                                .context("Terminal working directory must be UTF-8")
                        })
                        .transpose()?;
                    access.guest.exec(
                        owner,
                        &call.request,
                        &access.workspace,
                        args.cmd,
                        workdir,
                        args.tty,
                        args.yield_time_ms,
                        None,
                    )
                } else {
                    let args: WriteStdin = serde_json::from_value(invocation.arguments)?;
                    access
                        .guest
                        .interact(owner, args.session_id, args.chars, args.yield_time_ms)
                }
            });
        (call, result)
    }

    pub fn poll(&mut self, wait: &Wait) -> Result<Option<Outcome>> {
        let guest = self
            .guest
            .as_ref()
            .context("WASM Linux terminal runtime is unavailable")?;
        guest.poll(wait)
    }

    pub fn fence(&mut self, keep: impl Fn(Owner, &Request, &Path) -> bool) {
        if let Some(guest) = &self.guest {
            guest.fence(|owner, request, ws| keep(owner, request, Path::new(ws)));
        }
    }

    pub fn stop_all(&mut self) {
        if let Some(guest) = &self.guest {
            guest.stop_all();
        }
    }

    pub(crate) fn stop_session(&mut self, core: Actor) {
        if let Some(guest) = &self.guest {
            guest.stop_session(core);
        }
    }

    pub fn needs_fence(&self) -> bool {
        self.guest.as_ref().is_some_and(|g| g.needs_fence())
    }

    pub(crate) fn port_state(&self, id: &str) -> Option<bool> {
        self.guest.as_ref().and_then(|g| g.port_state(id))
    }

    pub fn revision(&self) -> TerminalRevision {
        TerminalRevision(
            self.guest
                .as_ref()
                .map(|g| g.revision_tuples())
                .unwrap_or_default(),
        )
    }

    pub fn output(&self, core: Actor) -> Vec<TerminalOutput> {
        self.guest
            .as_ref()
            .map(|g| g.output(core))
            .unwrap_or_default()
    }

    pub(crate) fn read_worker(
        &self,
        owner: Owner,
        id: &str,
        cursor: u64,
    ) -> Result<TerminalOutputPage> {
        let guest = self
            .guest
            .as_ref()
            .context("WASM Linux terminal runtime is unavailable")?;
        guest.read_worker(owner, id, cursor)
    }

    pub(crate) fn read_owner(
        &self,
        core: Actor,
        id: &str,
        cursor: u64,
    ) -> Result<TerminalOutputPage> {
        let guest = self
            .guest
            .as_ref()
            .context("WASM Linux terminal runtime is unavailable")?;
        guest.read_owner(core, id, cursor)
    }

    pub(crate) fn export(&self, core: Actor, writer: impl Write) -> Result<()> {
        if let Some(guest) = &self.guest {
            guest.export(core, writer)
        } else {
            let mut writer = writer;
            writer.write_all(b"[]")?;
            Ok(())
        }
    }
}

#[cfg(target_family = "wasm")]
impl Drop for Terminal {
    fn drop(&mut self) {
        self.stop_all();
    }
}
