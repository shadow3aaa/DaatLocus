pub mod agent_routing;
mod agent_tool;
mod assistant_history;
mod bash_tools;
mod command_memory;
mod command_review;
mod config;
mod context_compaction;
pub mod device_federation;
mod dispatch_route;
mod fork;
mod frontend_settings;
mod github;
mod header_template;
pub mod http_port;
mod kernel;
mod mcp;
mod model_discovery;
mod model_request;
pub mod native_browser;
mod native_channel;
mod native_delegate;
mod native_note;
mod native_read;
mod native_router;
mod native_router_read;
mod native_terminal;
mod notice;
mod opencode_identity;
pub mod peer_transport;
mod prompts;
mod provider_auth;
mod provider_probe;
mod reasoning;
mod runner;
mod skills;
mod spawn_port;
mod store;
mod stream_preview;
mod team;
mod terminal;
mod threads;
mod time_port;
pub mod timer;
mod trace;
mod user_profile;
mod web_fetch;
mod web_search;
#[cfg(target_family = "wasm")]
pub mod web_vfs;

use anyhow::{Context, Result, ensure};
pub use command_memory::{CommandRule, MemoryScope};
pub use command_review::{CommandReviewDecision, PendingCommandReview};
pub use config::{
    AppConfig, Locale, Model, ModelApi, ModelDetails, ModelUpdate, Provider, ReasoningBudget,
    WebSearchProvider, WebSearchSettings,
};
pub use device_federation::{
    DeviceId, DeviceIdentity, DeviceSecretStore, ExportedTranscript, PairedDevice, PairingInvite,
    Reachability, RelayConfig, SessionRef, UnifiedProject, UnifiedSession,
};
pub use fork::{ForkPoint, InheritedTurn, TurnKey};
pub use frontend_settings::{FrontendSettings, FrontendSettingsUpdate, ThemeMode};
pub use github::api::{GithubApiMethod, GithubApiRequest};
pub use github::automation::{GithubEventSettings, GithubEventTask, GithubPullFilter};
pub use github::read::{GithubReadOperation, GithubReadScope, GithubReadState};
pub use github::{GithubIngressOptions, GithubIngressReport, GithubPollStatus};
pub use header_template::{SESSION as HEADER_TEMPLATE_SESSION, TOKENS as HEADER_TEMPLATE_TOKENS};
pub use http_port::BrowserRelayConfig;
pub use kernel::{
    Actor, Body, Destination, Job, Notice, Outcome, Phase, Project, ProjectId, Request, Session,
    SessionBinding, SessionStatus,
};
use kernel::{Event, Resources};
pub use mcp::{
    McpCall, McpCallStatus, McpCatalog, McpConfig, McpConfigStore, McpConfigView, McpHttpOptions,
    McpReceipt, McpStdioOptions, McpTool,
};
pub use model_discovery::{
    CatalogError, CatalogStage, CatalogTransport, DiscoveredModel, ModelCapability, ModelDiscovery,
};
pub use peer_transport::{ForkExecution, RemoteCall, RemoteCallState, SessionAction};
pub use prompts::{PromptKind, PromptSettings};
pub use provider_auth::{
    AuthRealm, AuthSlot, Credential, DeviceChallenge, PollState, ProviderAuthorization,
    ProviderKind as AuthProviderKind, ProviderLogin, ProviderWire, ResolvedAuth, StoredCredential,
};
pub use provider_probe::{ProbeCheck, ProbeResponse, ProbeStatus, ProviderProbe};
use runner::Runner;
pub use runner::{ProviderRetry, TitleCompletion, TitleRequest};
pub use spawn_port::{PlatformSend, spawn_future, spawn_named};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};
use store::Store;
pub use store::WelcomeText;
#[cfg(target_os = "android")]
pub use terminal::AndroidTerminalOptions;
#[cfg(target_family = "wasm")]
pub use terminal::wasm_linux::{WasmGuestState, WasmGuestWitness, WasmTerminalOptions};
pub use terminal::{
    TerminalMode, TerminalOptions, TerminalOutput, TerminalOutputPage, TerminalRevision,
    TerminalStatus, WasmBootProgress, WasmBootStage,
};
pub use threads::{
    ThreadId, ThreadLink, ThreadMessage, ThreadMessageId, ThreadObject, ThreadPrincipal,
    ThreadTopic, Threads, WorkerInboxResult,
};
pub use time_port::sleep_async;
pub use trace::{TraceCall, TraceStep};
pub use user_profile::{
    AvatarPreset, PreparedAvatar, ProfileAvatar, ProfileChange, UserProfile, UserProfileUpdate,
};

/// Positions in the committed conversation. Ordinals refer to the projected
/// task bodies (including edits), not to the fact's original text.
pub enum ConversationMessage {
    Owner(u64, usize),
    Reply(u64, usize),
}

/// The read-only identity preset shown for OpenCode Zen/Go models. The values
/// are the same templates the transport expands, including `{{session}}` and
/// `{{request}}`.
pub fn open_code_identity_headers() -> Vec<(String, String)> {
    opencode_identity::HEADERS
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageEditMode {
    /// Change future model context without interrupting work already in flight.
    EditOnly,
    /// Replace the active suffix and queue a fresh request from the edited message.
    EditAndRedo,
}

/// A single in-process executor. Only this library can dispatch kernel events.
pub enum ModelDefaultUpdate {
    Chat(String),
    Fast(Option<String>),
    Worker(Option<String>),
    FastReasoning(Option<ReasoningBudget>),
    WorkerReasoning(Option<ReasoningBudget>),
    ChatReasoning(Option<ReasoningBudget>),
    AutoTitle(bool),
}

enum PendingForkJob {
    ImportLocal {
        export_call: RemoteCall<ExportedTranscript>,
        target_binding: SessionBinding,
        title: Option<String>,
        resolver: Option<peer_transport::RemoteCallResolver<SessionRef>>,
    },
    ForwardRemote {
        export_call: RemoteCall<ExportedTranscript>,
        target_peer: DeviceId,
        target_epoch: u64,
        target_binding: SessionBinding,
        title: Option<String>,
        import_call: Option<RemoteCall<SessionRef>>,
        resolver: Option<peer_transport::RemoteCallResolver<SessionRef>>,
    },
}

impl PendingForkJob {
    fn ready_to_advance(&self, dir: &device_federation::DeviceDirectory) -> bool {
        match self {
            Self::ImportLocal {
                export_call,
                resolver,
                ..
            } => resolver.is_some() && export_call.is_finished(),
            Self::ForwardRemote {
                export_call,
                target_peer,
                target_epoch,
                import_call,
                resolver,
                ..
            } => {
                if resolver.is_none() {
                    return false;
                }
                if dir.peer_reachability(target_peer)
                    != (Reachability::Online {
                        epoch: *target_epoch,
                    })
                {
                    return true;
                }
                match import_call {
                    None => export_call.is_finished(),
                    Some(call) => call.is_finished(),
                }
            }
        }
    }

    fn cancel_on_suspend(&mut self) {
        let resolver = match self {
            Self::ImportLocal { resolver, .. } | Self::ForwardRemote { resolver, .. } => {
                resolver.take()
            }
        };
        if let Some(resolver) = resolver {
            resolver.resolve(Err("Cross-device fork cancelled on suspend".into()));
        }
    }
}

type DirectorySummaryKey = (Actor, String, SessionBinding, SessionStatus, bool);

pub struct Backend {
    store: Store,
    runner: Runner,
    mcp_stdio: mcp::Stdio,
    github: github::Github,
    cursor: u64,
    accepts: BTreeMap<u64, (Request, Body)>,
    auth: BTreeMap<String, AuthSlot>,
    pending_titles: BTreeMap<Actor, u64>,
    device_secrets: Box<dyn DeviceSecretStore>,
    local_device: DeviceIdentity,
    relay_config: RelayConfig,
    browser_relay_config: BrowserRelayConfig,
    device_directory: device_federation::DeviceDirectory,
    peer_transport: peer_transport::PeerTransportHandle,
    viewed_session: Option<SessionRef>,
    peer_subscribers: BTreeMap<Actor, BTreeSet<(DeviceId, u64)>>,
    pending_forks: Vec<PendingForkJob>,
    directory_revision: u64,
    local_dir_seq: u64,
    local_detail_seq: u64,
    last_broadcast_projects: Vec<Project>,
    last_broadcast_summaries: Vec<DirectorySummaryKey>,
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.peer_transport.shutdown();
    }
}

/// Searchable skill metadata exposed to the front-end. The manifest body is
/// intentionally not read by this projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: String,
}

fn to_remote_turn_key(key: TurnKey) -> device_federation::RemoteTurnKey {
    match key {
        TurnKey::Inherited(k) => device_federation::RemoteTurnKey::Inherited(k),
        TurnKey::Local(k) => device_federation::RemoteTurnKey::Local(k),
    }
}

fn from_remote_turn_key(key: device_federation::RemoteTurnKey) -> TurnKey {
    match key {
        device_federation::RemoteTurnKey::Inherited(k) => TurnKey::Inherited(k),
        device_federation::RemoteTurnKey::Local(k) => TurnKey::Local(k),
    }
}

fn to_remote_fork_point(point: ForkPoint) -> device_federation::RemoteForkPoint {
    match point {
        ForkPoint::Owner { key, ordinal } => device_federation::RemoteForkPoint::Owner {
            key: to_remote_turn_key(key),
            ordinal,
        },
        ForkPoint::Agent { key, ordinal } => device_federation::RemoteForkPoint::Agent {
            key: to_remote_turn_key(key),
            ordinal,
        },
    }
}

fn from_remote_fork_point(point: device_federation::RemoteForkPoint) -> ForkPoint {
    match point {
        device_federation::RemoteForkPoint::Owner { key, ordinal } => ForkPoint::Owner {
            key: from_remote_turn_key(key),
            ordinal,
        },
        device_federation::RemoteForkPoint::Agent { key, ordinal } => ForkPoint::Agent {
            key: from_remote_turn_key(key),
            ordinal,
        },
    }
}

fn to_remote_terminal_mode(mode: TerminalMode) -> device_federation::RemoteTerminalMode {
    match mode {
        TerminalMode::Automatic => device_federation::RemoteTerminalMode::Automatic,
        TerminalMode::Confirm => device_federation::RemoteTerminalMode::Confirm,
        TerminalMode::FullAccess => device_federation::RemoteTerminalMode::FullAccess,
    }
}

fn from_remote_terminal_mode(mode: device_federation::RemoteTerminalMode) -> TerminalMode {
    match mode {
        device_federation::RemoteTerminalMode::Automatic => TerminalMode::Automatic,
        device_federation::RemoteTerminalMode::Confirm => TerminalMode::Confirm,
        device_federation::RemoteTerminalMode::FullAccess => TerminalMode::FullAccess,
    }
}

fn to_remote_command_decision(
    decision: CommandReviewDecision,
) -> device_federation::RemoteCommandDecision {
    match decision {
        CommandReviewDecision::ApproveOnce => device_federation::RemoteCommandDecision::ApproveOnce,
        CommandReviewDecision::ApproveRemember => {
            device_federation::RemoteCommandDecision::ApproveRemember
        }
        CommandReviewDecision::Deny => device_federation::RemoteCommandDecision::Deny,
    }
}

fn from_remote_command_decision(
    decision: device_federation::RemoteCommandDecision,
) -> CommandReviewDecision {
    match decision {
        device_federation::RemoteCommandDecision::ApproveOnce => CommandReviewDecision::ApproveOnce,
        device_federation::RemoteCommandDecision::ApproveRemember => {
            CommandReviewDecision::ApproveRemember
        }
        device_federation::RemoteCommandDecision::Deny => CommandReviewDecision::Deny,
    }
}

impl Backend {
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_local(Some(dir), WelcomeText::default())
    }

    /// Open a local workspace. A missing directory selects a private in-memory
    /// workspace. The example text is only used when creating a fresh store.
    pub fn open_local(dir: Option<&Path>, welcome: WelcomeText) -> Result<Self> {
        #[cfg(not(target_family = "wasm"))]
        {
            if let Some(dir) = dir {
                std::fs::create_dir_all(dir)?;
                let store = Store::open(&dir.join("dl.sqlite"), welcome)?;
                let secrets = Box::new(device_federation::FileDeviceSecretStore::in_workspace_dir(
                    dir,
                ));
                Self::from_store(store, secrets)
            } else {
                let store = Store::memory(welcome)?;
                let secrets = Box::new(device_federation::EphemeralDeviceSecretStore::new());
                Self::from_store(store, secrets)
            }
        }
        #[cfg(target_family = "wasm")]
        {
            let store = if dir.is_some() {
                Store::open_web(welcome)?
            } else {
                Store::memory(welcome)?
            };
            let secrets = Box::new(device_federation::EphemeralDeviceSecretStore::new());
            Self::from_store(store, secrets)
        }
    }

    /// Open the browser workspace backed by OPFS + IndexedDB (or private RAM fallback).
    #[cfg(target_family = "wasm")]
    pub fn open_web(welcome: WelcomeText) -> Result<Self> {
        let store = Store::open_web(welcome)?;
        let secrets = Box::new(device_federation::EphemeralDeviceSecretStore::new());
        Self::from_store(store, secrets)
    }

    /// A private workspace with the same executor and store schema. Its data
    /// and settings live for the lifetime of this handle only.
    pub fn in_memory() -> Result<Self> {
        Self::open_local(None, WelcomeText::default())
    }

    fn from_store(store: Store, device_secrets: Box<dyn DeviceSecretStore>) -> Result<Self> {
        let cursor = store.cursor()?;
        let (local_device, relay_config, device_directory) = device_federation::load_directory(
            store.mcp_db(),
            device_secrets.as_ref(),
            "",
            DeviceIdentity::default_platform(),
            device_federation::now_ms(),
        )?;
        let browser_relay_config = device_federation::load_browser_relay_config(store.mcp_db())?;
        http_port::set_active_browser_relay_config(browser_relay_config.clone());
        let paired_list: Vec<PairedDevice> = device_directory.paired.values().cloned().collect();
        let peer_transport = peer_transport::PeerTransportHandle::new(
            local_device.clone(),
            relay_config.clone(),
            paired_list,
            store.foreground,
        );
        let mut backend = Self {
            store,
            runner: Runner::default(),
            mcp_stdio: mcp::Stdio::default(),
            github: github::Github::default(),
            cursor,
            accepts: BTreeMap::new(),
            auth: BTreeMap::new(),
            pending_titles: BTreeMap::new(),
            device_secrets,
            local_device,
            relay_config,
            browser_relay_config,
            device_directory,
            peer_transport,
            viewed_session: None,
            peer_subscribers: BTreeMap::new(),
            pending_forks: Vec::new(),
            directory_revision: 1,
            local_dir_seq: 0,
            local_detail_seq: 0,
            last_broadcast_projects: Vec::new(),
            last_broadcast_summaries: Vec::new(),
        };
        backend.sync_local_directory_broadcast(true);
        Ok(backend)
    }

    fn bump_directory_revision(&mut self) {
        self.directory_revision = self.directory_revision.wrapping_add(1);
    }

    pub fn directory_revision(&self) -> u64 {
        self.directory_revision
    }

    pub fn activate(&mut self) -> Result<()> {
        self.store.activate()?;
        self.store.reconcile()?;
        self.peer_transport.set_foreground(true);
        self.sync_local_directory_broadcast(true);
        Ok(())
    }

    pub fn suspend(&mut self) -> Result<()> {
        self.pending_titles.clear();
        self.peer_subscribers.clear();
        for job in &mut self.pending_forks {
            job.cancel_on_suspend();
        }
        self.pending_forks.clear();
        self.peer_transport.set_foreground(false);
        self.device_directory.disconnect_all();
        self.bump_directory_revision();
        self.runner.stop_terminals();
        mcp::recover(self.store.mcp_db())?;
        self.mcp_stdio.clear_peers();
        self.github = github::Github::default();
        self.store.suspend();
        self.store.checkpoint()
    }

    pub fn config(&self) -> &AppConfig {
        &self.store.config
    }

    /// Trusted host port for one installed stdio peer per Session. A new
    /// connection retires the old pipe and approvals; no calls are restored.
    pub fn connect_mcp_stdio(&mut self, core: Actor, options: McpStdioOptions) -> Result<u64> {
        self.mcp_stdio.connect(&self.store, core, options)
    }

    pub fn disconnect_mcp_stdio(&mut self, core: Actor) -> Result<()> {
        self.disconnect_mcp(core)
    }

    pub fn mcp_stdio_catalog(&self, core: Actor) -> Option<McpCatalog> {
        self.mcp_catalog(core)
    }

    /// Replace the Session's current MCP peer with a configured Streamable HTTP endpoint.
    /// No server event stream is opened independently of a request.
    pub fn connect_mcp_http(&mut self, core: Actor, options: McpHttpOptions) -> Result<u64> {
        self.mcp_stdio.connect_http(&self.store, core, options)
    }

    pub fn disconnect_mcp(&mut self, core: Actor) -> Result<()> {
        self.mcp_stdio.disconnect(&self.store, core)
    }

    pub fn configure_mcp_storage(&mut self, storage: impl McpConfigStore + 'static) -> Result<()> {
        self.mcp_stdio.set_settings(Box::new(storage))
    }

    pub fn mcp_config(&self) -> Option<McpConfigView> {
        self.mcp_stdio.configured().map(McpConfig::view)
    }

    pub fn set_mcp_config(&mut self, config: Option<McpConfig>) -> Result<()> {
        self.mcp_stdio.replace_config(&self.store, config)
    }

    pub fn edit_mcp_config(
        &mut self,
        edit: impl FnOnce(Option<&McpConfig>) -> McpConfig,
    ) -> Result<()> {
        let config = edit(self.mcp_stdio.configured());
        self.set_mcp_config(Some(config))
    }

    pub fn ensure_configured_mcp(&mut self) {
        self.mcp_stdio.ensure_configured(&self.store);
    }

    /// Only complete catalogs in the supported schema profile are returned.
    pub fn mcp_catalog(&self, core: Actor) -> Option<McpCatalog> {
        self.mcp_stdio.catalog(&self.store, core)
    }

    /// One Worker MCP call and its receipt, if recorded in this Session.
    pub fn mcp_call(&self, core: Actor, id: u64) -> Result<Option<McpCall>> {
        mcp::call(&self.store, core, id)
    }

    /// Discover the metadata for skills available to this Session. Skill bodies
    /// remain unopened; returned paths match the AgentSkills Bash namespace.
    pub fn skills(&self, core: Actor) -> Result<Vec<Skill>> {
        ensure!(
            self.store.active_session(core),
            "Skill target Session is not active"
        );
        let sources = self
            .store
            .terminal
            .as_ref()
            .map(|host| host.skill_sources(&self.store.kernel, core))
            .unwrap_or_default();
        Ok(skills::scan(&sources)?
            .into_iter()
            .map(|(id, entry)| Skill {
                id,
                name: entry.name,
                description: entry.description,
            })
            .collect())
    }

    /// Interrupt requests, retire this Session's runtime Agents, and close its
    /// terminal processes while preserving the durable session and history.
    pub fn reload_session_actors(&mut self, core: Actor) -> Result<()> {
        ensure!(
            self.store.active_session(core),
            "Reload target Session is not active"
        );
        let result = self.stop_session(core);
        self.runner.stop_session_terminals(core);
        result
    }

    /// Install the trusted command runtime. Every active Session then gets its
    /// own workspace.
    pub fn configure_terminal(&mut self, options: TerminalOptions) -> Result<()> {
        self.store.configure_terminal(options)?;
        self.runner.stop_terminals();
        Ok(())
    }

    #[cfg(target_os = "android")]
    pub fn configure_android_terminal(&mut self, options: AndroidTerminalOptions) -> Result<()> {
        self.store.configure_android_terminal(options)?;
        self.runner.stop_terminals();
        Ok(())
    }

    #[cfg(target_family = "wasm")]
    pub fn configure_wasm_terminal(&mut self, options: WasmTerminalOptions) -> Result<()> {
        let guest = self.store.configure_wasm_terminal(options)?;
        self.runner.attach_wasm_terminal(guest);
        self.runner.stop_terminals();
        Ok(())
    }

    #[cfg(target_family = "wasm")]
    pub fn wasm_terminal_state(&self) -> Option<WasmGuestState> {
        self.store.terminal.as_ref().map(terminal::Host::wasm_state)
    }

    #[cfg(target_family = "wasm")]
    pub fn wasm_list_home_dirs(
        &self,
        rel_path: &str,
    ) -> Result<terminal::wasm_linux::WasmReplyFuture<Vec<String>>> {
        let host = self
            .store
            .terminal
            .as_ref()
            .context("WASM Linux terminal runtime is not configured")?;
        Ok(host.list_home_dirs(rel_path))
    }

    #[cfg(target_family = "wasm")]
    pub fn wasm_create_home_dir(
        &self,
        rel_path: &str,
    ) -> Result<terminal::wasm_linux::WasmReplyFuture<()>> {
        let host = self
            .store
            .terminal
            .as_ref()
            .context("WASM Linux terminal runtime is not configured")?;
        Ok(host.create_home_dir(rel_path))
    }

    pub fn terminal_available(&self) -> bool {
        self.store.terminal_available()
    }

    pub fn terminal_mode(&self, core: Actor) -> Result<TerminalMode> {
        self.store.terminal_mode(core)
    }

    /// Save this Session's terminal mode through a trusted local owner action.
    pub fn set_terminal_mode(&mut self, core: Actor, mode: TerminalMode) -> Result<()> {
        self.store.set_terminal_mode(core, mode)
    }

    /// List pending Owner command confirmations in `Confirm` mode for `core`.
    pub fn pending_command_reviews(&self, core: Actor) -> Result<Vec<PendingCommandReview>> {
        self.store.pending_command_reviews(core)
    }

    /// Trusted Owner decision on a pending command review. Mutates only the
    /// command-review / command-memory ledgers; execution resumes on the woken Worker turn.
    pub fn review_command(
        &mut self,
        core: Actor,
        id: u64,
        decision: CommandReviewDecision,
    ) -> Result<bool> {
        self.store.review_command(core, id, decision)
    }

    pub fn attach_browser_port(&mut self, port: Arc<dyn native_browser::BrowserHostPort>) {
        let available = port.browser_available();
        self.runner.browser_host.attach(port);
        self.store.set_browser_available(available);
    }

    pub fn detach_browser_port(&mut self) {
        self.runner.browser_host.detach();
        self.store.set_browser_available(false);
    }

    pub fn browser_available(&self) -> bool {
        self.runner.browser_host.is_available()
    }

    /// Retire a Worker in this Session. Existing effects are not rolled back;
    /// native processes receive a stop request only after durability succeeds.
    pub fn delete_worker(&mut self, core: Actor, worker: Actor) -> Result<bool> {
        if !self.store.delete_worker(core, worker)? {
            return Ok(false);
        }
        self.runner.retire_worker(core, worker);
        Ok(true)
    }

    /// Bounded previews of recent terminal handles for this conversation.
    pub fn terminal_output(&self, core: Actor) -> Vec<TerminalOutput> {
        if self.store.foreground
            && self.store.terminal_available()
            && self
                .store
                .terminal
                .as_ref()
                .is_some_and(|_| terminal::Host::active(&self.store.kernel, core))
        {
            self.runner.terminal_output(core)
        } else {
            Vec::new()
        }
    }

    /// Read one page of an existing archive, including after process exit.
    pub fn read_terminal_output(
        &self,
        core: Actor,
        id: &str,
        cursor: u64,
    ) -> Result<TerminalOutputPage> {
        anyhow::ensure!(
            self.store.foreground && self.store.active_session(core),
            "Terminal output is unavailable"
        );
        self.runner.read_terminal_output(core, id, cursor)
    }

    pub fn terminal_revision(&self) -> TerminalRevision {
        if self.store.foreground {
            self.runner.terminal_revision()
        } else {
            TerminalRevision::default()
        }
    }

    /// The answer text received so far for a running main-agent request
    /// (DL.StreamPreview.visible). It is never stored; the committed answer
    /// replaces it.
    pub fn stream_preview(&self, request: &Request) -> Option<(String, String)> {
        self.runner
            .previews
            .lock()
            .ok()
            .and_then(|previews| previews.visible(request))
    }

    /// The request's recorded steps: reasoning, its duration, and each tool
    /// call with its result once settled (DL.AgentTrace).
    pub fn trace(&self, request: &Request) -> Result<Vec<TraceStep>> {
        trace::steps(&self.store, request)
    }

    /// Diagnostic data for one session. The local UI chooses where
    /// to save it. This does not export the database, settings, or attachments.
    pub fn session_diagnostics(&self, core: Actor) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.write_session_diagnostics(core, &mut bytes)?;
        Ok(bytes)
    }

    /// Stream a diagnostic without buffering complete terminal logs in memory.
    pub fn write_session_diagnostics(
        &self,
        core: Actor,
        writer: impl std::io::Write,
    ) -> Result<()> {
        trace::diagnostics(self, core, writer)
    }

    /// Short display title supplied when this Worker task was delegated.
    pub fn worker_task_title(&self, request: &Request) -> Result<Option<String>> {
        native_delegate::title(self.store.mcp_db(), request)
    }

    /// Changes whenever any stream preview changes.
    pub fn stream_preview_revision(&self) -> u64 {
        self.runner
            .previews
            .lock()
            .map_or(0, |previews| previews.revision())
    }

    /// Read offline metadata for this model using the saved provider's catalog.
    pub fn bundled_model(&self, provider: &str, id: &str) -> Option<DiscoveredModel> {
        self.config()
            .providers
            .get(provider)
            .map(|source| model_discovery::bundled_model(source, id))
    }

    pub fn save_config(&mut self, c: AppConfig) -> Result<()> {
        self.store.save_config(c)?;
        if !self.config().auto_title {
            self.pending_titles.clear();
        }
        Ok(())
    }

    pub fn update_model_defaults(&mut self, change: ModelDefaultUpdate) -> Result<&AppConfig> {
        let mut next = self.config().clone();
        match change {
            ModelDefaultUpdate::Chat(key) => {
                ensure!(
                    next.configured_model(&key).is_some(),
                    "Chat model is not configured"
                );
                next.main_model = key;
            }
            ModelDefaultUpdate::Fast(key) => {
                ensure!(
                    key.as_ref()
                        .is_none_or(|key| next.configured_model(key).is_some()),
                    "Fast model is not configured"
                );
                next.fast_model = key;
            }
            ModelDefaultUpdate::Worker(key) => {
                anyhow::ensure!(
                    key.as_ref()
                        .is_none_or(|key| next.configured_model(key).is_some()),
                    "Unknown worker model"
                );
                next.worker_model = key;
            }
            ModelDefaultUpdate::FastReasoning(budget) => next.fast_reasoning = budget,
            ModelDefaultUpdate::WorkerReasoning(budget) => next.worker_reasoning = budget,
            ModelDefaultUpdate::ChatReasoning(budget) => next.chat_reasoning = budget,
            ModelDefaultUpdate::AutoTitle(enabled) => next.auto_title = enabled,
        }
        self.save_config(next)?;
        Ok(self.config())
    }

    /// Saves one prompt override without changing the other prompt settings.
    pub fn update_prompt(
        &mut self,
        kind: PromptKind,
        value: Option<String>,
    ) -> Result<&PromptSettings> {
        let mut next = self.config().clone();
        next.prompts.update(kind, value);
        self.save_config(next)?;
        Ok(&self.config().prompts)
    }

    /// Whether this provider has a bound account, without exposing credentials.
    pub fn provider_has_authorization(&self, name: &str) -> bool {
        self.config()
            .providers
            .get(name)
            .is_some_and(|provider| self.store.oauth_binding(name, provider.kind()).is_some())
    }

    /// Add IDs to a saved provider without accepting any provider field edits.
    pub fn add_provider_models(
        &mut self,
        provider: &str,
        ids: &[String],
        presets: &BTreeMap<String, ModelApi>,
    ) -> Result<&AppConfig> {
        let mut candidate = self.config().clone();
        if candidate.add_provider_models(provider, ids, presets)? {
            self.save_config(candidate)?;
        }
        Ok(self.config())
    }

    /// Commit edits to one saved model; identity and provider settings are not part of this patch.
    pub fn edit_provider_model(
        &mut self,
        provider: &str,
        key: &str,
        update: ModelUpdate,
    ) -> Result<&AppConfig> {
        let mut candidate = self.config().clone();
        candidate.edit_provider_model(provider, key, update)?;
        self.save_config(candidate)?;
        Ok(self.config())
    }

    /// Capture a diagnostic job without holding the backend lock during I/O.
    pub fn prepare_provider_probe(
        &self,
        provider: Provider,
        saved_name: Option<&str>,
        model: Model,
    ) -> Result<ProviderProbe> {
        let oauth = saved_name.and_then(|name| self.store.oauth_binding(name, provider.kind()));
        let session = provider
            .open_code_plan()
            .is_some()
            .then(|| self.store.fresh_inference_session())
            .transpose()?;
        Ok(ProviderProbe::new(provider, oauth, model, session))
    }

    /// Capture the draft and its saved account reference, without network I/O.
    pub fn prepare_model_discovery(
        &self,
        provider: Provider,
        saved_name: Option<&str>,
    ) -> ModelDiscovery {
        let oauth = saved_name.and_then(|name| self.store.oauth_binding(name, provider.kind()));
        ModelDiscovery::new(provider, oauth)
    }

    /// Returns the application-wide preferences for this backend instance.
    pub fn frontend_settings(&self) -> FrontendSettings {
        self.store.frontend_settings
    }

    /// Updates the supplied preferences atomically without dispatching a session event.
    pub fn update_frontend_settings(
        &mut self,
        patch: FrontendSettingsUpdate,
    ) -> Result<FrontendSettings> {
        self.store.update_frontend_settings(patch)
    }

    /// Returns the local display profile. An unset field has no stored fallback.
    pub fn user_profile(&self) -> UserProfile {
        self.store.user_profile.clone()
    }

    /// Validates the patch and returns the committed profile. On failure neither field changes.
    pub fn update_user_profile(&mut self, patch: UserProfileUpdate<'_>) -> Result<UserProfile> {
        self.store.update_user_profile(patch)
    }

    /// Returns the explicit provider route used by a configured provider.
    pub fn provider_kind(&self, name: &str) -> Result<&'static str> {
        self.store.config.provider_kind(name)
    }

    pub fn configure_provider_auth_file(&mut self, name: &str, auth_file: String) -> Result<()> {
        let mut config = self.store.config.clone();
        config.configure_auth_file(name, auth_file)?;
        self.store.save_config(config)
    }

    fn auth_kind(&self, name: &str) -> Result<AuthProviderKind> {
        Ok(match self.store.config.provider_kind(name)? {
            "openai" => AuthProviderKind::Openai,
            "openai-compatible" => AuthProviderKind::OpenaiCompatible,
            "anthropic" => AuthProviderKind::Anthropic,
            "gemini" => AuthProviderKind::Gemini,
            "github-copilot" => AuthProviderKind::GithubCopilot,
            "codex-api-key" => AuthProviderKind::CodexApiKey,
            "codex" => AuthProviderKind::Codex,
            "opencode-zen" => AuthProviderKind::OpenCodeZen,
            "opencode-go" => AuthProviderKind::OpenCodeGo,
            _ => anyhow::bail!("unknown provider kind"),
        })
    }

    pub fn start_provider_auth(&mut self, name: &str) -> Result<DeviceChallenge> {
        let kind = self.auth_kind(name)?;
        let challenge = provider_auth::start_device(kind)?;
        let slot = self.auth.entry(name.to_owned()).or_default();
        provider_auth::start(slot, challenge.clone());
        Ok(challenge)
    }

    pub fn poll_provider_auth(&mut self, name: &str) -> Result<PollState> {
        let kind = self.auth_kind(name)?;
        let slot = self
            .auth
            .get_mut(name)
            .context("provider auth has not started")?;
        let challenge = slot
            .challenge
            .clone()
            .context("provider auth has no active challenge")?;
        if challenge.next_poll_at_ms > provider_auth::now_millis() {
            return Ok(PollState::Pending);
        }
        if challenge.expires_at_ms > 0 && challenge.expires_at_ms <= provider_auth::now_millis() {
            provider_auth::cancel(slot);
            return Ok(PollState::Expired);
        }
        let (state, credential) = provider_auth::poll_device(kind, &challenge)?;
        if matches!(state, PollState::Pending | PollState::SlowDown) {
            if let Some(active) = slot.challenge.as_mut() {
                let extra = if state == PollState::SlowDown { 5 } else { 0 };
                active.interval_secs = active.interval_secs.saturating_add(extra);
                active.next_poll_at_ms = provider_auth::now_millis()
                    .saturating_add((active.interval_secs as i64) * 1000);
            }
        }
        let revision = slot.revision;
        if state == PollState::Ready
            && kind.device_oauth()
            && let Some(value) = credential.clone()
        {
            let config = self.store.config.clone();
            self.store.save_oauth_binding(
                config,
                name,
                kind,
                StoredCredential {
                    provider: name.to_owned(),
                    credential: value,
                    imported_from: None,
                    external_refresh: false,
                },
            )?;
        }
        provider_auth::finish(slot, revision, state, credential);
        Ok(state)
    }

    /// Sign-in to an existing provider changes only its authorization binding.
    pub fn bind_provider_login(
        &mut self,
        name: &str,
        authorization: &ProviderAuthorization,
    ) -> Result<()> {
        self.save_config_with_login(self.config().clone(), name, authorization)
    }

    /// Attach a new provider's completed login in the same configuration save.
    pub fn save_config_with_login(
        &mut self,
        config: AppConfig,
        name: &str,
        authorization: &ProviderAuthorization,
    ) -> Result<()> {
        self.store.save_oauth_binding(
            config,
            name,
            authorization.kind,
            StoredCredential {
                provider: name.to_owned(),
                credential: (*authorization.credential).clone(),
                imported_from: None,
                external_refresh: false,
            },
        )
    }

    pub fn cancel_provider_auth(&mut self, name: &str) -> Result<()> {
        if let Some(slot) = self.auth.get_mut(name) {
            provider_auth::cancel(slot);
        }
        Ok(())
    }

    pub fn import_codex_auth(&mut self, name: &str, source: &Path) -> Result<()> {
        anyhow::ensure!(
            self.auth_kind(name)? == AuthProviderKind::Codex,
            "only Codex OAuth supports external import"
        );
        let value = provider_auth::import_external(source, name.to_owned(), None)?;
        let config = self.store.config.clone();
        self.store
            .save_oauth_binding(config, name, AuthProviderKind::Codex, value)
    }

    pub fn sessions(&self) -> &BTreeSet<Actor> {
        &self.store.kernel.sessions
    }

    pub fn session_records(&self) -> Vec<Session> {
        self.store
            .kernel
            .session_records
            .values()
            .cloned()
            .collect()
    }

    /// ActiveSession.obtainCore: the directory is keyed by increasing Core id.
    pub fn ensure_active_session(&mut self) -> Result<Actor> {
        if let Some(row) = self
            .store
            .kernel
            .session_records
            .values()
            .find(|row| row.status == SessionStatus::Active)
        {
            Ok(row.core)
        } else {
            self.new_session(SessionBinding::Unbound)
        }
    }

    pub fn projects(&self) -> Vec<Project> {
        self.store.kernel.projects.values().cloned().collect()
    }

    pub fn session_folder(&self, core: Actor) -> Option<&str> {
        let kernel = &self.store.kernel;
        match kernel.session_records.get(&core)?.binding {
            SessionBinding::Unbound => None,
            SessionBinding::Folder(id) => Some(&kernel.projects.get(&id)?.folder),
        }
    }

    /// Session-scoped thread operations for the trusted local coordinator.
    pub fn threads(&mut self, core: Actor) -> Threads<'_> {
        self.store.threads(core)
    }

    pub fn agent_router(&mut self, core: Actor) -> agent_routing::Router<'_> {
        self.store.agent_router(core)
    }

    /// Opt in to one stable repository per connection. The binding is durable;
    /// supply its credentials again after suspending or restarting the backend.
    pub fn configure_github_ingress(
        &mut self,
        core: Actor,
        connection: u64,
        options: GithubIngressOptions,
    ) -> Result<()> {
        self.github
            .configure(&mut self.store, core, connection, options)
    }

    /// Stop future ingress without removing already committed Trigger history.
    pub fn disconnect_github_ingress(&mut self, core: Actor, connection: u64) {
        self.github.disconnect(core, connection);
    }

    /// Read one page of up to 20 PRs in descending update order. The next
    /// pump commits its Trigger dispositions and next-page cursor together.
    /// After the final page, a new poll starts a fresh sweep.
    pub fn start_github_poll(&mut self, core: Actor, connection: u64) -> Result<()> {
        self.github.start_poll(&mut self.store, core, connection)
    }

    pub fn github_poll_status(&self, core: Actor, connection: u64) -> Option<GithubPollStatus> {
        self.github.status(core, connection)
    }

    pub fn set_github_account(&mut self, token: Option<&str>) -> Result<()> {
        anyhow::ensure!(
            self.store.foreground,
            "GitHub account requires a local writer"
        );
        self.github.set_account(token)
    }

    pub fn github_event_tasks(&self) -> Result<Vec<GithubEventTask>> {
        github::automation::list(self.store.mcp_db())
    }

    pub fn save_github_event_task(
        &mut self,
        id: Option<u64>,
        core: Actor,
        settings: GithubEventSettings,
    ) -> Result<()> {
        github::automation::save(&self.store, id, core, settings)
    }

    pub fn pause_github_event_task(&mut self, id: u64, paused: bool) -> Result<bool> {
        github::automation::pause(&self.store, id, paused)
    }

    pub fn remove_github_event_task(&mut self, id: u64) -> Result<bool> {
        github::automation::remove(&self.store, id)
    }

    /// Indexed session inbox of successfully delivered Conversation notices.
    pub fn conversation_notices(
        &self,
        core: Actor,
        after: Option<agent_routing::ActionKey>,
        limit: u32,
    ) -> Result<Vec<agent_routing::ConversationNotice>> {
        self.store.conversation_notices(core, after, limit)
    }

    /// Apply the first pending local Router action under a current host generation.
    pub fn apply_router_local(
        &mut self,
        generation: u64,
        key: agent_routing::ActionKey,
    ) -> Result<Option<agent_routing::LocalResult>> {
        self.store.apply_router_local(generation, key)
    }

    /// The original committed task, including tasks superseded by a redo.
    pub fn task(&self, r: &Request) -> Option<&Job> {
        self.store.kernel.jobs.get(r)
    }

    /// Create a session with the visible transcript through `point`, inclusive.
    /// The copied messages are history only; no jobs are scheduled by a fork.
    pub fn fork_session(&mut self, source: Actor, point: ForkPoint) -> Result<Actor> {
        let fresh = self
            .store
            .fork_session(self.store.generation, source, point)?;
        self.bump_directory_revision();
        self.sync_local_directory_broadcast(false);
        Ok(fresh)
    }

    /// Export a portable fork transcript through `point` with inline attachment text
    /// and zero cross-device `ThreadLink` references (`DL.Runtime.CrossDeviceFork.exportTranscript`).
    pub fn export_fork_transcript(
        &self,
        source: Actor,
        point: ForkPoint,
    ) -> Result<ExportedTranscript> {
        self.store.export_fork_transcript(source, point)
    }

    /// Atomically import an exported fork transcript into a fresh active Session
    /// (`DL.Runtime.CrossDeviceFork.importCommit`).
    pub fn import_fork_transcript(
        &mut self,
        transcript: ExportedTranscript,
        binding: SessionBinding,
        title: Option<String>,
    ) -> Result<Actor> {
        let fresh =
            self.store
                .import_fork_transcript(self.store.generation, transcript, binding, title)?;
        self.bump_directory_revision();
        self.sync_local_directory_broadcast(false);
        Ok(fresh)
    }

    /// Frozen turns to display before the session's own tasks, in conversation order.
    pub fn inherited_turns(&self, core: Actor) -> Result<Vec<InheritedTurn>> {
        self.store.inherited_through(core, i64::MAX as u64)
    }

    pub fn conversation_order(&self, core: Actor) -> Result<Vec<ConversationMessage>> {
        self.store.conversation_order(core)
    }

    pub fn follow_target(&self, core: Actor) -> Option<Request> {
        agent_routing::latest_interactive_root(self.store.mcp_db(), &self.store.kernel, core)
            .ok()
            .flatten()
    }

    /// Volatile Provider retry status for a live task, if it is waiting on a
    /// retryable failure or retrying the provider request.
    pub fn provider_retry(&self, r: &Request) -> Option<ProviderRetry> {
        self.runner.provider_retry(r)
    }

    /// Active conversation tasks with the latest Owner text revisions applied.
    pub fn tasks(&self, core: Actor) -> Vec<(Request, Job, Option<Destination>)> {
        let k = &self.store.kernel;
        k.jobs
            .iter()
            .filter(|(r, _)| r.core == core && !k.superseded(r))
            .map(|(r, j)| {
                let mut projected = j.clone();
                k.apply_revised_text(r, 0, &mut projected.body);
                for (i, body) in projected.inbox.iter_mut().enumerate() {
                    k.apply_revised_text(r, i + 1, body);
                }
                (r.clone(), projected, k.destination(r))
            })
            .collect()
    }

    pub fn notes(&self, r: &Request) -> Vec<(String, Option<Outcome>)> {
        let k = &self.store.kernel;
        k.registered
            .iter()
            .filter(|c| &c.request == r && c.resource == 0)
            .map(|c| (c.action.clone(), k.confirmed.get(c).cloned()))
            .collect()
    }

    pub fn notes_authorized(&self) -> bool {
        self.store.kernel.policy_rev % 2 == 1
    }

    fn dispatch(&mut self, e: Event) -> Result<()> {
        self.store.dispatch(self.store.generation, e)
    }

    pub fn toggle_notes(&mut self) -> Result<()> {
        self.dispatch(Event::AuthorityUpdate)
    }

    pub fn new_session(&mut self, binding: SessionBinding) -> Result<Actor> {
        let a = self
            .store
            .kernel
            .highest
            .checked_add(1)
            .context("Session IDs exhausted")?;
        self.dispatch(Event::NewSession(a, binding))?;
        self.bump_directory_revision();
        self.sync_local_directory_broadcast(false);
        Ok(a)
    }

    pub fn rename_session(&mut self, core: Actor, title: String) -> Result<()> {
        self.dispatch(Event::RenameSession(core, title))?;
        self.pending_titles.remove(&core);
        self.bump_directory_revision();
        self.sync_local_directory_broadcast(false);
        Ok(())
    }

    pub fn move_session(&mut self, core: Actor, binding: SessionBinding) -> Result<()> {
        self.dispatch(Event::MoveSession(core, binding))?;
        self.bump_directory_revision();
        self.sync_local_directory_broadcast(false);
        Ok(())
    }

    pub fn archive_session(&mut self, core: Actor) -> Result<()> {
        self.dispatch(Event::ArchiveSession(core))?;
        self.pending_titles.remove(&core);
        self.bump_directory_revision();
        self.sync_local_directory_broadcast(false);
        Ok(())
    }

    pub fn restore_session(&mut self, core: Actor) -> Result<()> {
        self.dispatch(Event::RestoreSession(core))?;
        self.bump_directory_revision();
        self.sync_local_directory_broadcast(false);
        Ok(())
    }

    pub fn create_project(&mut self, name: String, folder: String) -> Result<ProjectId> {
        let id = self
            .store
            .kernel
            .highest_project
            .checked_add(1)
            .context("Project IDs exhausted")?;
        self.dispatch(Event::CreateProject(id, name, folder))?;
        self.bump_directory_revision();
        self.sync_local_directory_broadcast(false);
        Ok(id)
    }

    pub fn rename_project(&mut self, id: ProjectId, name: String) -> Result<()> {
        self.dispatch(Event::RenameProject(id, name))?;
        self.bump_directory_revision();
        self.sync_local_directory_broadcast(false);
        Ok(())
    }

    pub fn submit(&mut self, a: Actor, b: Body) -> Result<u64> {
        let key = self.store.kernel.length;
        let r = Request::root(a, key);
        self.dispatch(Event::Accept(a, key, b.clone(), r.clone()))?;
        self.accepts.insert(self.store.kernel.length, (r, b));
        self.sync_local_directory_broadcast(false);
        Ok(key)
    }

    /// Capture an optional title request for the just-submitted first message.
    /// The caller runs the network job without holding the backend lock.
    pub fn prepare_session_title(&mut self, core: Actor, key: u64) -> Option<TitleRequest> {
        let s = &self.store;
        let request = Request::root(core, key);
        if !s.config.auto_title
            || !s.foreground
            || self.pending_titles.len() >= 4
            || self.pending_titles.contains_key(&core)
            || s.kernel
                .jobs
                .range(Request::root(core, 0)..request.clone())
                .next()
                .is_some()
        {
            return None;
        }
        let row = s.kernel.session_records.get(&core)?;
        if row.status != SessionStatus::Active || row.title != format!("Session {core}") {
            return None;
        }
        let text: String = s
            .kernel
            .jobs
            .get(&request)?
            .body
            .text
            .trim()
            .chars()
            .take(1200)
            .collect();
        if text.is_empty() {
            return None;
        }
        let (provider, model) = s.config.fast()?;
        let kind = provider.kind();
        let ticket = TitleRequest {
            generation: s.generation,
            core,
            key,
            text,
            system_prompt: s.config.prompts.system_prompt(PromptKind::Title),
            provider: provider.clone(),
            model: model.clone(),
            oauth: s.oauth_binding(&model.provider, kind),
            session: if provider.open_code_plan().is_some() {
                Some(s.fresh_inference_session().ok()?)
            } else {
                None
            },
            budget: s.config.fast_reasoning,
        };
        self.pending_titles.insert(core, key);
        Some(ticket)
    }

    pub fn finish_session_title(&mut self, completion: TitleCompletion) -> Result<bool> {
        let TitleCompletion {
            generation,
            core,
            key,
            title,
        } = completion;
        if self.pending_titles.get(&core) != Some(&key) {
            return Ok(false);
        }
        self.pending_titles.remove(&core);
        let s = &self.store;
        if generation != s.generation
            || !s.foreground
            || !s.config.auto_title
            || !s.kernel.session_records.get(&core).is_some_and(|row| {
                row.status == SessionStatus::Active && row.title == format!("Session {core}")
            })
        {
            return Ok(false);
        }
        let Some(title) = title else {
            return Ok(false);
        };
        self.rename_session(core, title)?;
        Ok(true)
    }

    /// Edit the Owner message at `ordinal` (zero for the root input, then
    /// one-based follow-ups). Returns the root of the resulting conversation turn.
    pub fn edit_message(
        &mut self,
        core: Actor,
        key: u64,
        ordinal: usize,
        text: String,
        mode: MessageEditMode,
    ) -> Result<Request> {
        let request = match mode {
            MessageEditMode::EditOnly => {
                self.dispatch(Event::ReviseMessage(core, key, ordinal, text))?;
                Request::root(core, key)
            }
            MessageEditMode::EditAndRedo => {
                let r = self
                    .store
                    .redo_message(self.store.generation, core, key, ordinal, text)?;
                let accepted = self.store.kernel.jobs[&r].body.clone();
                self.accepts.insert(r.key + 1, (r.clone(), accepted));
                r
            }
        };
        if self.pending_titles.get(&core).is_some_and(|pending| {
            *pending == key && (ordinal == 0 || mode == MessageEditMode::EditAndRedo)
        }) {
            self.pending_titles.remove(&core);
        }
        self.sync_local_directory_broadcast(false);
        Ok(request)
    }

    pub fn follow(&mut self, r: Request, b: Body) -> Result<()> {
        let actor = self.task(&r).context("Task not found")?.actor;
        self.dispatch(Event::Follow(r, actor, b))
    }

    /// Stop this logical request. An offline intent remains pending; neither
    /// an intent nor a cancellation acknowledgement means a process exited.
    pub fn cancel(&mut self, r: Request) -> Result<()> {
        ensure!(
            self.store.active_session(r.core),
            "Stop target Session is not active"
        );
        if self
            .task(&r)
            .is_some_and(|job| job.phase == Phase::Cancelled)
        {
            return Ok(());
        }
        self.dispatch(Event::CancelIntent(r.clone()))?;
        if !self.store.kernel.online() {
            return Ok(());
        }
        self.complete_cancel(&r)
    }

    fn stoppable(&self, core: Actor) -> impl Iterator<Item = &Request> {
        let k = &self.store.kernel;
        k.jobs
            .range(Request::root(core, 0)..)
            .take_while(move |(r, _)| r.core == core)
            .filter(move |(r, job)| job.phase.live() && !k.superseded(r) && !k.intents.contains(r))
            .map(|(r, _)| r)
    }

    pub fn can_stop_session(&self, core: Actor) -> bool {
        self.store.active_session(core) && self.stoppable(core).next().is_some()
    }

    /// Explicit Owner cancellation; cooperative mail delivery never calls it.
    pub fn stop_session(&mut self, core: Actor) -> Result<()> {
        ensure!(
            self.store.active_session(core),
            "Stop target Session is not active"
        );
        let jobs = self.stoppable(core).cloned().collect::<Vec<_>>();
        let mut error = None;
        for r in jobs {
            if let Err(e) = self.cancel(r) {
                error.get_or_insert(e);
            }
        }
        self.sync_local_directory_broadcast(false);
        error.map_or(Ok(()), Err)
    }

    fn complete_cancel(&mut self, r: &Request) -> Result<()> {
        self.store.complete_cancel(r)?;
        self.mcp_stdio.cancel_request(&self.store, r);
        self.runner.stop_cancelled_terminals(&self.store.kernel);
        if r.children.is_empty() && self.pending_titles.get(&r.core) == Some(&r.key) {
            self.pending_titles.remove(&r.core);
        }
        Ok(())
    }

    pub fn attach_text(&mut self, text: &str) -> Result<u64> {
        self.store.attach_text(text)
    }

    pub fn attachment(&self, r: &Request, follow: Option<usize>, id: u64) -> Result<String> {
        let job = self.task(r).context("Task not found")?;
        let body = match follow {
            Some(n) => job.inbox.get(n).context("Follow-up not found")?,
            None => &job.body,
        };
        ensure!(
            body.attachments.contains(&id),
            "Attachment does not belong to this message"
        );
        self.store.attachment(id)
    }

    /// Read an attachment scoped to an inherited or local message at `point`
    /// (`DL.Runtime.Fork.previewInheritedAttachment`).
    pub fn turn_attachment(&self, core: Actor, point: ForkPoint, id: u64) -> Result<String> {
        self.store.turn_attachment(core, point, id)
    }

    pub fn create_timer(&mut self, core: Actor, schedule: timer::Schedule) -> Result<u64> {
        ensure!(self.store.foreground, "Inactive execution writer");
        self.store.create_timer(core, schedule)
    }

    /// Cancels future occurrences; does not retract events already admitted by the Gate.
    pub fn cancel_timer(&mut self, core: Actor, id: u64) -> Result<bool> {
        ensure!(self.store.foreground, "Inactive execution writer");
        self.store.cancel_timer(core, id)
    }

    pub fn pause_timer(&mut self, core: Actor, id: u64, paused: bool) -> Result<bool> {
        anyhow::ensure!(
            self.store.foreground && self.store.active_session(core),
            "Timer requires an active Session"
        );
        timer::set_manual_pause(self.store.mcp_db(), core, id, paused)
    }

    pub fn edit_timer(
        &mut self,
        old_core: Actor,
        id: u64,
        core: Actor,
        schedule: timer::Schedule,
    ) -> Result<()> {
        anyhow::ensure!(
            self.store.foreground
                && self.store.active_session(old_core)
                && self.store.active_session(core),
            "Timer requires active Sessions"
        );
        anyhow::ensure!(
            timer::edit(self.store.mcp_db(), old_core, id, core, schedule)?,
            "Timer no longer exists"
        );
        Ok(())
    }

    pub fn session_reasoning(&self, core: Actor) -> Option<ReasoningBudget> {
        self.store
            .session_reasoning
            .get(&core)
            .copied()
            .unwrap_or(self.store.config.chat_reasoning)
    }

    pub fn set_session_reasoning(
        &mut self,
        core: Actor,
        budget: Option<ReasoningBudget>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.store.foreground && self.store.active_session(core),
            "Chat reasoning requires an active Session"
        );
        if self.store.config.chat_reasoning == budget {
            self.store.session_reasoning.remove(&core);
        } else {
            self.store.session_reasoning.insert(core, budget);
        }
        Ok(())
    }

    /// Schedules of every Session that can still fire, soonest first.
    pub fn all_timers(&self) -> Result<Vec<timer::TimerEntry>> {
        timer::list_all(self.store.mcp_db())
    }

    // ========================================================================
    // Multi-Device Federation, Pairing, Directory & Remote Session Commands
    // ========================================================================

    pub fn configure_device_secret_store(
        &mut self,
        store: Box<dyn DeviceSecretStore>,
    ) -> Result<()> {
        let old_id = self.local_device.device_id.clone();
        let old_name = self.local_device.display_name.clone();
        let old_was_auto_name = old_name == format!("Device {}", old_id.short_badge());
        let current_platform = self.local_device.platform.clone();
        let (mut identity, relay_config, mut directory) = device_federation::load_directory(
            self.store.mcp_db(),
            store.as_ref(),
            if old_was_auto_name { "" } else { &old_name },
            &current_platform,
            device_federation::now_ms(),
        )?;
        if old_was_auto_name && identity.device_id != old_id {
            let fresh_default = format!("Device {}", identity.device_id.short_badge());
            if identity.display_name != fresh_default {
                let _ = device_federation::update_device_display_name(
                    self.store.mcp_db(),
                    &mut identity,
                    &fresh_default,
                );
                directory.local_name.clone_from(&identity.display_name);
            }
        }
        let paired_list: Vec<PairedDevice> = directory.paired.values().cloned().collect();
        self.device_secrets = store;
        self.local_device = identity.clone();
        self.relay_config = relay_config.clone();
        self.device_directory = directory;
        self.peer_transport.update_identity(identity);
        for peer in paired_list {
            self.peer_transport.upsert_paired_device(peer);
        }
        self.peer_transport.update_relay_config(relay_config);
        self.bump_directory_revision();
        self.sync_local_directory_broadcast(true);
        Ok(())
    }

    pub fn local_device(&self) -> DeviceIdentity {
        self.local_device.clone()
    }

    pub fn set_local_device_name(&mut self, name: String) -> Result<DeviceIdentity> {
        device_federation::update_device_display_name(
            self.store.mcp_db(),
            &mut self.local_device,
            &name,
        )?;
        self.device_directory
            .local_name
            .clone_from(&self.local_device.display_name);
        self.peer_transport
            .update_identity(self.local_device.clone());
        self.bump_directory_revision();
        Ok(self.local_device.clone())
    }

    pub fn local_session_ref(&self, core: Actor) -> SessionRef {
        SessionRef::new(self.local_device.device_id.clone(), core)
    }

    pub fn relay_config(&self) -> RelayConfig {
        self.relay_config.clone()
    }

    pub fn set_relay_config(&mut self, config: RelayConfig) -> Result<()> {
        device_federation::save_relay_config(self.store.mcp_db(), &config)?;
        let disabling = !config.enabled && self.relay_config.enabled;
        self.relay_config = config.clone();
        self.peer_transport.update_relay_config(config);
        if disabling {
            self.peer_subscribers.clear();
            self.device_directory.disconnect_all();
        }
        self.bump_directory_revision();
        Ok(())
    }

    pub fn browser_relay_config(&self) -> BrowserRelayConfig {
        self.browser_relay_config.clone()
    }

    pub fn set_browser_relay_config(&mut self, config: BrowserRelayConfig) -> Result<()> {
        let normalized = BrowserRelayConfig {
            enabled: config.enabled,
            custom_url: config
                .custom_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        };
        device_federation::save_browser_relay_config(self.store.mcp_db(), &normalized)?;
        http_port::set_active_browser_relay_config(normalized.clone());
        self.browser_relay_config = normalized;
        Ok(())
    }

    pub fn paired_devices(&self) -> Vec<PairedDevice> {
        self.device_directory.paired.values().cloned().collect()
    }

    pub fn create_pairing_invite(&mut self, ttl_secs: u64) -> Result<PairingInvite> {
        let ttl_ms = ttl_secs
            .max(1)
            .checked_mul(1_000)
            .context("Pairing invite TTL overflowed")?;
        let invite = PairingInvite::generate(
            &self.local_device,
            self.relay_config.relay_url.clone(),
            self.relay_config.advertise_direct_url.clone(),
            device_federation::now_ms(),
            ttl_ms,
        )?;
        self.peer_transport.register_pairing_invite(invite.clone());
        Ok(invite)
    }

    pub fn accept_pairing_invite(&mut self, invite_uri: &str) -> Result<RemoteCall<PairedDevice>> {
        let now = device_federation::now_ms();
        let invite = PairingInvite::parse_uri(invite_uri, now)?;
        self.peer_transport.pair_with_invite(invite)
    }

    pub fn remove_paired_device(&mut self, device_id: &DeviceId) -> Result<bool> {
        let removed_db = device_federation::remove_paired_device(self.store.mcp_db(), device_id)?;
        let removed_mem = self.device_directory.unpair(device_id);
        self.peer_transport.remove_paired_device(device_id);
        for subs in self.peer_subscribers.values_mut() {
            subs.retain(|(pid, _)| pid != device_id);
        }
        if self
            .viewed_session
            .as_ref()
            .is_some_and(|s| &s.owner == device_id)
        {
            self.viewed_session = None;
        }
        if removed_db || removed_mem {
            self.bump_directory_revision();
        }
        Ok(removed_db || removed_mem)
    }

    fn local_session_has_live_work(&self, core: Actor) -> bool {
        self.store.active_session(core)
            && self
                .store
                .kernel
                .jobs
                .range(Request::root(core, 0)..)
                .take_while(|(r, _)| r.core == core)
                .any(|(r, j)| !self.store.kernel.superseded(r) && j.phase.live())
    }

    pub fn unified_sessions(&self) -> Vec<UnifiedSession> {
        let projects = self.projects();
        let sessions = self.session_records();
        self.device_directory
            .unified_sessions(&projects, &sessions, |core| {
                self.local_session_has_live_work(core)
            })
    }

    pub fn unified_projects(&self) -> Vec<UnifiedProject> {
        self.device_directory.unified_projects(&self.projects())
    }

    pub fn projects_on(&self, device_id: &DeviceId) -> Vec<Project> {
        if device_id == &self.local_device.device_id {
            return self.projects();
        }
        self.device_directory
            .replicas
            .get(device_id)
            .map(|replica| replica.projects.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn set_viewed_session(&mut self, session: Option<SessionRef>) {
        if self.viewed_session == session {
            return;
        }
        if let Some(prev) = self.viewed_session.take()
            && prev.owner != self.local_device.device_id
            && let Some(epoch) = self.device_directory.unsubscribe_remote_session(&prev)
        {
            let _ = self
                .peer_transport
                .unsubscribe_session(&prev.owner, epoch, prev.core);
        }
        self.viewed_session = session.clone();
        if let Some(target) = session
            && target.owner != self.local_device.device_id
            && let Some(epoch) = self.device_directory.subscribe_remote_session(&target)
        {
            let _ = self
                .peer_transport
                .subscribe_session(&target.owner, epoch, target.core);
        }
    }

    pub fn viewed_session(&self) -> Option<&SessionRef> {
        self.viewed_session.as_ref()
    }

    pub fn remote_session_detail(
        &self,
        target: &SessionRef,
    ) -> Option<&device_federation::RemoteSessionDetail> {
        self.device_directory.visible_remote_detail(target)
    }

    pub fn remote_stream_previews(
        &self,
        target: &SessionRef,
    ) -> Option<&BTreeMap<Request, (String, String)>> {
        self.device_directory.visible_remote_previews(target)
    }

    pub fn session_reachability(&self, target: &SessionRef) -> Reachability {
        self.device_directory.peer_reachability(&target.owner)
    }

    pub fn session_model_ready(&self, target: &SessionRef) -> bool {
        if target.owner == self.local_device.device_id {
            self.config().main().is_some()
        } else {
            self.device_directory.remote_interactive_allowed(target)
        }
    }

    fn route_target(&self, target: &SessionRef) -> Result<device_federation::RouteDecision> {
        use device_federation::RouteDecision;
        match self.device_directory.route_session_command(target) {
            decision @ (RouteDecision::ExecuteLocal { .. }
            | RouteDecision::ForwardRemote { .. }) => Ok(decision),
            RouteDecision::RejectOffline { .. } => anyhow::bail!("Target device is offline"),
            RouteDecision::RejectUnknownDevice { .. } => {
                anyhow::bail!("Target device is not paired")
            }
        }
    }

    pub fn submit_to_session(
        &mut self,
        target: &SessionRef,
        body: Body,
    ) -> Result<SessionAction<u64>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { core } => {
                Ok(SessionAction::Immediate(self.submit(core, body)?))
            }
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(
                self.peer_transport
                    .submit_prompt(&peer_id, epoch, core, body),
            )),
            _ => unreachable!(),
        }
    }

    pub fn follow_in_session(
        &mut self,
        target: &SessionRef,
        request: Request,
        body: Body,
    ) -> Result<SessionAction<()>> {
        use device_federation::RouteDecision;
        ensure!(
            request.core == target.core,
            "Request does not belong to target Session"
        );
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { .. } => {
                self.follow(request, body)?;
                Ok(SessionAction::Immediate(()))
            }
            RouteDecision::ForwardRemote { peer_id, epoch, .. } => Ok(SessionAction::Remote(
                self.peer_transport
                    .follow_prompt(&peer_id, epoch, request, body),
            )),
            _ => unreachable!(),
        }
    }

    pub fn attach_text_in_session(
        &mut self,
        target: &SessionRef,
        text: &str,
    ) -> Result<SessionAction<u64>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { .. } => {
                Ok(SessionAction::Immediate(self.attach_text(text)?))
            }
            RouteDecision::ForwardRemote { peer_id, epoch, .. } => Ok(SessionAction::Remote(
                self.peer_transport
                    .attach_text(&peer_id, epoch, text.to_owned()),
            )),
            _ => unreachable!(),
        }
    }

    pub fn edit_session_message(
        &mut self,
        target: &SessionRef,
        key: u64,
        ordinal: usize,
        text: String,
        mode: MessageEditMode,
    ) -> Result<SessionAction<Request>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { core } => Ok(SessionAction::Immediate(
                self.edit_message(core, key, ordinal, text, mode)?,
            )),
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(self.peer_transport.edit_message(
                &peer_id,
                epoch,
                core,
                key,
                ordinal,
                text,
                mode.into(),
            ))),
            _ => unreachable!(),
        }
    }

    pub fn stop_target_session(&mut self, target: &SessionRef) -> Result<SessionAction<()>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { core } => {
                self.stop_session(core)?;
                Ok(SessionAction::Immediate(()))
            }
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(
                self.peer_transport.stop_session(&peer_id, epoch, core),
            )),
            _ => unreachable!(),
        }
    }

    pub fn cancel_in_session(
        &mut self,
        target: &SessionRef,
        request: Request,
    ) -> Result<SessionAction<()>> {
        use device_federation::RouteDecision;
        ensure!(
            request.core == target.core,
            "Request does not belong to target Session"
        );
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { .. } => {
                self.cancel(request)?;
                Ok(SessionAction::Immediate(()))
            }
            RouteDecision::ForwardRemote { peer_id, epoch, .. } => Ok(SessionAction::Remote(
                self.peer_transport.cancel_request(&peer_id, epoch, request),
            )),
            _ => unreachable!(),
        }
    }

    pub fn review_session_command(
        &mut self,
        target: &SessionRef,
        id: u64,
        decision: CommandReviewDecision,
    ) -> Result<SessionAction<bool>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { core } => Ok(SessionAction::Immediate(
                self.review_command(core, id, decision)?,
            )),
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(self.peer_transport.review_command(
                &peer_id,
                epoch,
                core,
                id,
                to_remote_command_decision(decision),
            ))),
            _ => unreachable!(),
        }
    }

    pub fn set_session_terminal_mode(
        &mut self,
        target: &SessionRef,
        mode: TerminalMode,
    ) -> Result<SessionAction<()>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { core } => {
                self.set_terminal_mode(core, mode)?;
                Ok(SessionAction::Immediate(()))
            }
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(
                self.peer_transport.set_terminal_mode(
                    &peer_id,
                    epoch,
                    core,
                    to_remote_terminal_mode(mode),
                ),
            )),
            _ => unreachable!(),
        }
    }

    pub fn rename_target_session(
        &mut self,
        target: &SessionRef,
        title: String,
    ) -> Result<SessionAction<()>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { core } => {
                self.rename_session(core, title)?;
                Ok(SessionAction::Immediate(()))
            }
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(
                self.peer_transport
                    .rename_session(&peer_id, epoch, core, title),
            )),
            _ => unreachable!(),
        }
    }

    pub fn move_target_session(
        &mut self,
        target: &SessionRef,
        binding: SessionBinding,
    ) -> Result<SessionAction<()>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { core } => {
                self.move_session(core, binding)?;
                Ok(SessionAction::Immediate(()))
            }
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(
                self.peer_transport
                    .move_session(&peer_id, epoch, core, binding),
            )),
            _ => unreachable!(),
        }
    }

    pub fn archive_target_session(&mut self, target: &SessionRef) -> Result<SessionAction<()>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { core } => {
                self.archive_session(core)?;
                Ok(SessionAction::Immediate(()))
            }
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(
                self.peer_transport.archive_session(&peer_id, epoch, core),
            )),
            _ => unreachable!(),
        }
    }

    pub fn restore_target_session(&mut self, target: &SessionRef) -> Result<SessionAction<()>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { core } => {
                self.restore_session(core)?;
                Ok(SessionAction::Immediate(()))
            }
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(
                self.peer_transport.restore_session(&peer_id, epoch, core),
            )),
            _ => unreachable!(),
        }
    }

    pub fn read_session_terminal_output(
        &self,
        target: &SessionRef,
        id: &str,
        cursor: u64,
    ) -> Result<SessionAction<TerminalOutputPage>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { core } => Ok(SessionAction::Immediate(
                self.read_terminal_output(core, id, cursor)?,
            )),
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(
                self.peer_transport.read_terminal_output(
                    &peer_id,
                    epoch,
                    core,
                    id.to_owned(),
                    cursor,
                ),
            )),
            _ => unreachable!(),
        }
    }

    pub fn read_session_turn_attachment(
        &self,
        target: &SessionRef,
        point: ForkPoint,
        id: u64,
    ) -> Result<SessionAction<String>> {
        use device_federation::RouteDecision;
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { core } => Ok(SessionAction::Immediate(
                self.turn_attachment(core, point, id)?,
            )),
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(self.peer_transport.read_attachment(
                &peer_id,
                epoch,
                core,
                device_federation::RemoteAttachmentSource::Inherited {
                    point: to_remote_fork_point(point),
                },
                id,
            ))),
            _ => unreachable!(),
        }
    }

    pub fn read_session_task_attachment(
        &self,
        target: &SessionRef,
        request: &Request,
        follow: Option<usize>,
        id: u64,
    ) -> Result<SessionAction<String>> {
        use device_federation::RouteDecision;
        ensure!(
            request.core == target.core,
            "Request does not belong to target Session"
        );
        match self.route_target(target)? {
            RouteDecision::ExecuteLocal { .. } => Ok(SessionAction::Immediate(
                self.attachment(request, follow, id)?,
            )),
            RouteDecision::ForwardRemote {
                peer_id,
                epoch,
                core,
            } => Ok(SessionAction::Remote(self.peer_transport.read_attachment(
                &peer_id,
                epoch,
                core,
                device_federation::RemoteAttachmentSource::Task {
                    request: request.clone(),
                    follow,
                },
                id,
            ))),
            _ => unreachable!(),
        }
    }

    /// Execute a local or cross-device fork from `(source, point)` onto
    /// `(target_device, target_binding)` with an optional overridden title.
    pub fn prepare_fork(
        &mut self,
        source: &SessionRef,
        point: ForkPoint,
        target_device: &DeviceId,
        target_binding: SessionBinding,
        title: Option<String>,
    ) -> Result<ForkExecution> {
        use device_federation::RouteDecision;
        let local_id = self.local_device.device_id.clone();
        let target_probe = SessionRef::new(target_device.clone(), 0);

        match (
            self.route_target(source)?,
            self.route_target(&target_probe)?,
        ) {
            (RouteDecision::ExecuteLocal { core }, RouteDecision::ExecuteLocal { .. }) => {
                let transcript = self.export_fork_transcript(core, point)?;
                let fresh = self.import_fork_transcript(transcript, target_binding, title)?;
                Ok(ForkExecution::Immediate(SessionRef::new(local_id, fresh)))
            }
            (
                RouteDecision::ExecuteLocal { core },
                RouteDecision::ForwardRemote {
                    peer_id,
                    epoch: target_epoch,
                    ..
                },
            ) => {
                let mut transcript = self.export_fork_transcript(core, point)?;
                if let Some(custom) = title.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()) {
                    transcript.title = custom;
                }
                let call = self.peer_transport.import_fork(
                    &peer_id,
                    target_epoch,
                    target_binding,
                    transcript,
                );
                Ok(ForkExecution::Remote(call))
            }
            (
                RouteDecision::ForwardRemote {
                    peer_id: src_peer,
                    epoch: src_epoch,
                    core: src_core,
                },
                RouteDecision::ExecuteLocal { .. },
            ) => {
                if let SessionBinding::Folder(project_id) = target_binding {
                    ensure!(
                        self.store.kernel.projects.contains_key(&project_id),
                        "Target project folder not found"
                    );
                }
                let export_call = self.peer_transport.export_fork(
                    &src_peer,
                    src_epoch,
                    src_core,
                    to_remote_fork_point(point),
                );
                let (call, resolver) =
                    RemoteCall::pending(src_peer, src_epoch, export_call.call_id());
                self.pending_forks.push(PendingForkJob::ImportLocal {
                    export_call,
                    target_binding,
                    title,
                    resolver: Some(resolver),
                });
                Ok(ForkExecution::Remote(call))
            }
            (
                RouteDecision::ForwardRemote {
                    peer_id: src_peer,
                    epoch: src_epoch,
                    core: src_core,
                },
                RouteDecision::ForwardRemote {
                    peer_id: dst_peer,
                    epoch: dst_epoch,
                    ..
                },
            ) => {
                let export_call = self.peer_transport.export_fork(
                    &src_peer,
                    src_epoch,
                    src_core,
                    to_remote_fork_point(point),
                );
                let (call, resolver) =
                    RemoteCall::pending(dst_peer.clone(), dst_epoch, export_call.call_id());
                self.pending_forks.push(PendingForkJob::ForwardRemote {
                    export_call,
                    target_peer: dst_peer,
                    target_epoch: dst_epoch,
                    target_binding,
                    title,
                    import_call: None,
                    resolver: Some(resolver),
                });
                Ok(ForkExecution::Remote(call))
            }
            _ => unreachable!(),
        }
    }

    fn local_directory_snapshot(
        &mut self,
    ) -> (
        Vec<Project>,
        Vec<DirectorySummaryKey>,
        Vec<device_federation::RemoteSessionSummary>,
    ) {
        let projects = self.projects();
        let sessions = self.session_records();
        self.local_dir_seq = self.local_dir_seq.saturating_add(1);
        let seq = self.local_dir_seq;
        let mut keys = Vec::with_capacity(sessions.len());
        let mut summaries = Vec::with_capacity(sessions.len());
        for session in sessions {
            let live = self.local_session_has_live_work(session.core);
            keys.push((
                session.core,
                session.title.clone(),
                session.binding,
                session.status,
                live,
            ));
            summaries.push(device_federation::RemoteSessionSummary {
                session,
                has_live_work: live,
                updated_seq: seq,
            });
        }
        (projects, keys, summaries)
    }

    fn sync_local_directory_broadcast(&mut self, force: bool) -> bool {
        let projects = self.projects();
        let sessions = self.session_records();
        let keys: Vec<DirectorySummaryKey> = sessions
            .iter()
            .map(|s| {
                (
                    s.core,
                    s.title.clone(),
                    s.binding,
                    s.status,
                    self.local_session_has_live_work(s.core),
                )
            })
            .collect();
        if !force
            && projects == self.last_broadcast_projects
            && keys == self.last_broadcast_summaries
        {
            return false;
        }
        let (projects, keys, summaries) = self.local_directory_snapshot();
        self.last_broadcast_projects.clone_from(&projects);
        self.last_broadcast_summaries = keys;
        self.peer_transport.broadcast_directory(projects, summaries);
        if !force {
            self.bump_directory_revision();
        }
        true
    }

    fn push_local_directory_to(&mut self, peer: &DeviceId, epoch: u64) {
        let (projects, keys, summaries) = self.local_directory_snapshot();
        self.last_broadcast_projects.clone_from(&projects);
        self.last_broadcast_summaries = keys;
        let _ = self
            .peer_transport
            .push_directory(peer, epoch, None, projects, summaries);
    }

    fn build_local_session_detail(
        &mut self,
        core: Actor,
    ) -> Result<Option<device_federation::RemoteSessionDetail>> {
        let Some(session) = self.store.kernel.session_records.get(&core).cloned() else {
            return Ok(None);
        };
        self.local_detail_seq = self.local_detail_seq.saturating_add(1);
        let detail_seq = self.local_detail_seq;
        let inherited_turns = self.inherited_turns(core)?;
        let conversation_order = self
            .conversation_order(core)?
            .iter()
            .map(device_federation::RemoteConversationMessage::from)
            .collect();
        let tasks = self.tasks(core);
        let mut worker_titles = BTreeMap::new();
        let mut traces = BTreeMap::new();
        let mut stream_previews = BTreeMap::new();
        for (req, _, _) in &tasks {
            if !req.children.is_empty()
                && let Ok(Some(title)) = self.worker_task_title(req)
            {
                worker_titles.insert(req.clone(), title);
            }
            if let Ok(steps) = self.trace(req)
                && !steps.is_empty()
            {
                traces.insert(req.clone(), steps);
            }
            if let Some(preview) = self.stream_preview(req) {
                stream_previews.insert(req.clone(), preview);
            }
        }
        let follow_target = self.follow_target(core);
        let can_stop = self.can_stop_session(core);
        let terminal_mode = to_remote_terminal_mode(self.terminal_mode(core)?);
        let pending_command_reviews = self
            .pending_command_reviews(core)?
            .into_iter()
            .map(|r| device_federation::RemotePendingCommandReview {
                id: r.id,
                session: r.session,
                worker: r.worker,
                request: Request::root(core, 0),
                call_id: format!("review-{}", r.id),
                cmd: r.cmd,
                workdir: r.workdir,
                reason: Some(r.reason),
                pending_owner: true,
            })
            .collect();
        let terminal_outputs = self.terminal_output(core);
        Ok(Some(device_federation::RemoteSessionDetail {
            core,
            detail_seq,
            session,
            inherited_turns,
            conversation_order,
            tasks,
            worker_titles,
            follow_target,
            can_stop,
            terminal_mode,
            pending_command_reviews,
            traces,
            terminal_outputs,
            stream_previews,
        }))
    }

    fn handle_peer_rpc_request(
        &mut self,
        peer: &DeviceId,
        epoch: u64,
        request: peer_transport::PeerRpcRequest,
    ) -> std::result::Result<peer_transport::PeerRpcResponse, String> {
        use peer_transport::{PeerRpcRequest as Req, PeerRpcResponse as Resp};
        match request {
            Req::SubscribeSession { core } => {
                self.peer_subscribers
                    .entry(core)
                    .or_default()
                    .insert((peer.clone(), epoch));
                let detail = self
                    .build_local_session_detail(core)
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Resp::Subscribed {
                    core,
                    detail: detail.map(Box::new),
                })
            }
            Req::UnsubscribeSession { core } => {
                if let Some(subs) = self.peer_subscribers.get_mut(&core) {
                    subs.remove(&(peer.clone(), epoch));
                    if subs.is_empty() {
                        self.peer_subscribers.remove(&core);
                    }
                }
                Ok(Resp::Ack)
            }
            Req::SubmitPrompt { core, body } => {
                let key = self.submit(core, body).map_err(|e| format!("{e:#}"))?;
                Ok(Resp::Submitted { key })
            }
            Req::FollowPrompt { request, body } => {
                self.follow(request, body).map_err(|e| format!("{e:#}"))?;
                Ok(Resp::Ack)
            }
            Req::AttachText { text } => {
                let id = self.attach_text(&text).map_err(|e| format!("{e:#}"))?;
                Ok(Resp::AttachedText { id })
            }
            Req::EditMessage {
                core,
                key,
                ordinal,
                text,
                mode,
            } => {
                let request = self
                    .edit_message(core, key, ordinal, text, mode.into())
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Resp::EditedMessage { request })
            }
            Req::StopSession { core } => {
                self.stop_session(core).map_err(|e| format!("{e:#}"))?;
                Ok(Resp::Ack)
            }
            Req::CancelRequest { request } => {
                self.cancel(request).map_err(|e| format!("{e:#}"))?;
                Ok(Resp::Ack)
            }
            Req::ReviewCommand {
                core,
                review_id,
                decision,
            } => {
                let applied = self
                    .review_command(core, review_id, from_remote_command_decision(decision))
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Resp::CommandReviewed { applied })
            }
            Req::SetTerminalMode { core, mode } => {
                self.set_terminal_mode(core, from_remote_terminal_mode(mode))
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Resp::Ack)
            }
            Req::RenameSession { core, title } => {
                self.rename_session(core, title)
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Resp::Ack)
            }
            Req::MoveSession { core, binding } => {
                self.move_session(core, binding)
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Resp::Ack)
            }
            Req::ArchiveSession { core } => {
                self.archive_session(core).map_err(|e| format!("{e:#}"))?;
                Ok(Resp::Ack)
            }
            Req::RestoreSession { core } => {
                self.restore_session(core).map_err(|e| format!("{e:#}"))?;
                Ok(Resp::Ack)
            }
            Req::ReadAttachment {
                core,
                source,
                attachment_id,
            } => {
                let text = match source {
                    device_federation::RemoteAttachmentSource::Inherited { point } => {
                        self.turn_attachment(core, from_remote_fork_point(point), attachment_id)
                    }
                    device_federation::RemoteAttachmentSource::Task { request, follow } => {
                        if request.core != core {
                            return Err("Attachment request does not match Session".into());
                        }
                        self.attachment(&request, follow, attachment_id)
                    }
                }
                .map_err(|e| format!("{e:#}"))?;
                Ok(Resp::AttachmentContent { text })
            }
            Req::ReadTerminalOutput {
                core,
                output_id,
                cursor,
            } => {
                let page = self
                    .read_terminal_output(core, &output_id, cursor)
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Resp::TerminalOutputPage { page })
            }
            Req::ExportFork { source, point } => {
                let transcript = self
                    .export_fork_transcript(source, from_remote_fork_point(point))
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Resp::ForkExported { transcript })
            }
            Req::ImportFork {
                binding,
                transcript,
            } => {
                let core = self
                    .import_fork_transcript(transcript, binding, None)
                    .map_err(|e| format!("{e:#}"))?;
                Ok(Resp::ForkImported { core })
            }
        }
    }

    fn pump_peer_transport(&mut self) -> Result<bool> {
        use peer_transport::PeerInbound;
        let mut changed = false;
        for event in self.peer_transport.drain_inbound() {
            match event {
                PeerInbound::DevicePaired { peer } => {
                    device_federation::upsert_paired_device(self.store.mcp_db(), &peer)?;
                    self.device_directory.register_paired(peer.clone())?;
                    self.peer_transport.upsert_paired_device(peer);
                    self.bump_directory_revision();
                    changed = true;
                }
                PeerInbound::PeerConnecting { peer } => {
                    if self.device_directory.mark_connecting(&peer) {
                        self.bump_directory_revision();
                        changed = true;
                    }
                }
                PeerInbound::PeerConnected { peer, epoch } => {
                    let now = device_federation::now_ms();
                    let _ = device_federation::touch_paired_device(self.store.mcp_db(), &peer, now);
                    if let Some(paired) = self.device_directory.paired.get_mut(&peer) {
                        paired.last_seen_ms = Some(now);
                    }
                    if self.device_directory.connect_peer_with_epoch(&peer, epoch) {
                        self.bump_directory_revision();
                        self.push_local_directory_to(&peer, epoch);
                        if let Some(viewed) = self.viewed_session.clone()
                            && viewed.owner == peer
                            && self
                                .device_directory
                                .subscribe_remote_session(&viewed)
                                .is_some()
                        {
                            let _ =
                                self.peer_transport
                                    .subscribe_session(&peer, epoch, viewed.core);
                        }
                        changed = true;
                    }
                }
                PeerInbound::PeerDisconnected { peer, epoch, .. } => {
                    for subs in self.peer_subscribers.values_mut() {
                        subs.remove(&(peer.clone(), epoch));
                    }
                    self.peer_subscribers.retain(|_, subs| !subs.is_empty());
                    if self.device_directory.disconnect_peer(&peer, Some(epoch)) {
                        self.bump_directory_revision();
                        changed = true;
                    }
                }
                PeerInbound::DirectoryPush {
                    peer,
                    epoch,
                    seq,
                    projects,
                    summaries,
                } => {
                    if self
                        .device_directory
                        .accept_directory(&peer, epoch, seq, projects, summaries)
                    {
                        self.bump_directory_revision();
                        changed = true;
                    }
                }
                PeerInbound::SessionDetailPush {
                    peer,
                    epoch,
                    seq,
                    detail,
                } => {
                    if self
                        .device_directory
                        .accept_session_detail(&peer, epoch, seq, *detail)
                    {
                        self.bump_directory_revision();
                        changed = true;
                    }
                }
                PeerInbound::RpcRequest {
                    peer,
                    epoch,
                    call_id,
                    request,
                } => {
                    let result = self.handle_peer_rpc_request(&peer, epoch, request);
                    if result.is_ok() {
                        changed = true;
                    }
                    let _ = self
                        .peer_transport
                        .send_rpc_response(&peer, epoch, call_id, result);
                }
            }
        }
        Ok(changed)
    }

    fn pump_pending_forks(&mut self) -> bool {
        if self.pending_forks.is_empty() {
            return false;
        }
        let mut changed = false;
        let local_id = self.local_device.device_id.clone();
        let jobs = std::mem::take(&mut self.pending_forks);
        let mut remaining = Vec::with_capacity(jobs.len());

        for mut job in jobs {
            match &mut job {
                PendingForkJob::ImportLocal {
                    export_call,
                    target_binding,
                    title,
                    resolver,
                } => match export_call.poll() {
                    RemoteCallState::Pending => remaining.push(job),
                    RemoteCallState::Failed(err) => {
                        if let Some(res) = resolver.take() {
                            res.resolve(Err(err));
                        }
                        changed = true;
                    }
                    RemoteCallState::Ready(transcript) => {
                        let imported =
                            self.import_fork_transcript(transcript, *target_binding, title.take());
                        if let Some(res) = resolver.take() {
                            match imported {
                                Ok(core) => {
                                    res.resolve(Ok(SessionRef::new(local_id.clone(), core)))
                                }
                                Err(err) => res.resolve(Err(format!("{err:#}"))),
                            }
                        }
                        changed = true;
                    }
                },
                PendingForkJob::ForwardRemote {
                    export_call,
                    target_peer,
                    target_epoch,
                    target_binding,
                    title,
                    import_call,
                    resolver,
                } => {
                    if self.device_directory.peer_reachability(target_peer)
                        != (Reachability::Online {
                            epoch: *target_epoch,
                        })
                    {
                        if let Some(res) = resolver.take() {
                            res.resolve(Err("Target device disconnected during fork".into()));
                        }
                        changed = true;
                        continue;
                    }
                    if let Some(imp) = import_call {
                        match imp.poll() {
                            RemoteCallState::Pending => remaining.push(job),
                            RemoteCallState::Ready(new_ref) => {
                                if let Some(res) = resolver.take() {
                                    res.resolve(Ok(new_ref));
                                }
                                changed = true;
                            }
                            RemoteCallState::Failed(err) => {
                                if let Some(res) = resolver.take() {
                                    res.resolve(Err(err));
                                }
                                changed = true;
                            }
                        }
                    } else {
                        match export_call.poll() {
                            RemoteCallState::Pending => remaining.push(job),
                            RemoteCallState::Failed(err) => {
                                if let Some(res) = resolver.take() {
                                    res.resolve(Err(err));
                                }
                                changed = true;
                            }
                            RemoteCallState::Ready(mut transcript) => {
                                if let Some(custom) = title
                                    .take()
                                    .map(|t| t.trim().to_owned())
                                    .filter(|t| !t.is_empty())
                                {
                                    transcript.title = custom;
                                }
                                *import_call = Some(self.peer_transport.import_fork(
                                    target_peer,
                                    *target_epoch,
                                    *target_binding,
                                    transcript,
                                ));
                                remaining.push(job);
                                changed = true;
                            }
                        }
                    }
                }
            }
        }
        self.pending_forks = remaining;
        changed
    }

    fn push_subscribed_session_details(&mut self) {
        if self.peer_subscribers.is_empty() {
            return;
        }
        let entries: Vec<(Actor, Vec<(DeviceId, u64)>)> = self
            .peer_subscribers
            .iter()
            .map(|(&core, subs)| (core, subs.iter().cloned().collect()))
            .collect();
        for (core, targets) in entries {
            let Ok(Some(detail)) = self.build_local_session_detail(core) else {
                continue;
            };
            for (peer, epoch) in targets {
                let _ = self
                    .peer_transport
                    .push_session_detail(&peer, epoch, None, detail.clone());
            }
        }
    }

    pub fn needs_pump(&self) -> bool {
        let s = &self.store;
        s.foreground
            && (self.runner.terminals_need_fence()
                || s.terminal_mode_changed
                || s.terminal.as_ref().is_some_and(|host| host.probe_pending())
                || s.timer_due()
                || self.peer_transport.needs_pump()
                || self
                    .pending_forks
                    .iter()
                    .any(|job| job.ready_to_advance(&self.device_directory))
                || self.mcp_stdio.needs_pump()
                || self.github.needs_pump()
                || self.github.automations_due(s)
                || self.runner.idle_needs_pump(s)
                || self.runner.team_needs_pump(s)
                || s.next_router_local(None).is_ok_and(|head| head.is_some())
                || s.feed_len().is_ok_and(|n| self.cursor < n)
                || s.kernel.queues.iter().any(|(actor, q)| {
                    s.active_actor(*actor)
                        && (q.active.is_some() || (s.kernel.online() && q.pending()))
                })
                || (s.kernel.online()
                    && s.kernel.workers.iter().any(|(worker, core)| {
                        s.active_session(*core) && s.worker_retire_ready(*worker)
                    }))
                || (s.kernel.online()
                    && s.kernel.jobs.iter().any(|(r, j)| {
                        s.active_session(r.core)
                            && match &j.phase {
                                Phase::Running => true,
                                Phase::Waiting(why) => j
                                    .wait
                                    .as_ref()
                                    .is_some_and(|(t, _)| s.boundary().satisfied(r, *t, why)),
                                _ => false,
                            }
                    })))
    }

    pub fn pump(&mut self) -> Result<(bool, Vec<(Request, Body)>)> {
        if !self.store.foreground {
            return Ok((false, vec![]));
        }
        let n = self.store.kernel.length;
        let peer_changed = self.pump_peer_transport()?;
        let start = self.cursor;
        if self.store.kernel.online()
            && let Some(r) = self
                .store
                .kernel
                .intents
                .iter()
                .find(|r| self.task(r).is_some_and(|j| j.phase.live()))
                .cloned()
        {
            self.complete_cancel(&r)?;
        }
        let mcp_changed = self.mcp_stdio.pump(&self.store);
        let github_changed = self.github.pump(&mut self.store)?;
        let timers_changed = self.store.pump_timers()?;
        let retry_revision = self.runner.retry_revision();
        let timeline_changed =
            self.runner
                .pump(&mut self.store, &mut self.mcp_stdio, &mut self.github)?;
        let retry_changed = retry_revision != self.runner.retry_revision();
        let mcp_changed = mcp_changed?;
        let fork_changed = self.pump_pending_forks();
        let mut accepted = vec![];
        for id in self.store.project(self.cursor)? {
            if let Some(a) = self.accepts.remove(&id) {
                accepted.push(a);
            }
            self.cursor += 1;
        }
        let terminal_mode_changed = std::mem::take(&mut self.store.terminal_mode_changed);
        let local_changed = mcp_changed
            || terminal_mode_changed
            || timeline_changed
            || retry_changed
            || github_changed
            || timers_changed
            || fork_changed
            || n != self.store.kernel.length
            || start != self.cursor;
        let dir_broadcasted = self.sync_local_directory_broadcast(false);
        if local_changed || dir_broadcasted {
            self.push_subscribed_session_details();
        }
        Ok((local_changed || peer_changed || dir_broadcasted, accepted))
    }
}
