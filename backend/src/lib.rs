pub mod agent_routing;
mod agent_tool;
mod assistant_history;
mod bash_tools;
pub mod calendar;
mod config;
mod context_compaction;
mod deployment;
pub mod device_daemon;
mod dispatch_route;
mod fork;
mod frontend_settings;
mod github;
mod header_template;
mod kernel;
mod mcp;
mod model_discovery;
mod model_request;
mod native_channel;
mod native_delegate;
mod native_note;
mod native_permission;
mod native_read;
mod native_router;
mod native_router_read;
mod native_terminal;
mod native_timer;
mod notice;
mod permission;
pub mod portable_execution;
mod stream_preview;
mod trace;
pub use permission::{PermissionApplication, PermissionResource, PermissionScope};
mod opencode_identity;
mod prompts;
mod provider_auth;
mod provider_probe;
mod reasoning;
pub mod remote_authority;
mod runner;
pub mod sandbox;
mod store;
pub use store::WelcomeText;
mod team;
pub mod telegram;
mod terminal;
mod threads;
pub mod timer;
mod user_profile;
pub mod watchdog;

use anyhow::{Context, Result, ensure};
pub use config::{
    AppConfig, Locale, Model, ModelApi, ModelDetails, ModelUpdate, Provider, ReasoningBudget,
};
pub use deployment::{ExecutionController, ExecutionLease};
pub use fork::{ForkPoint, InheritedTurn};
pub use frontend_settings::{FrontendSettings, FrontendSettingsUpdate, ThemeMode};
pub use github::api::{GithubApiMethod, GithubApiRequest};
pub use github::automation::{GithubEventSettings, GithubEventTask, GithubPullFilter};
pub use github::comment::{GithubCommentProgress, GithubCommentTarget};
pub use github::read::{GithubReadOperation, GithubReadScope, GithubReadState};
pub use github::write::{
    GithubIssueState, GithubMergeMethod, GithubWriteDraft, GithubWriteOperation, GithubWritePage,
    GithubWriteReceipt, GithubWriteStatus, GithubWriteView,
};
pub use github::{GithubIngressOptions, GithubIngressReport, GithubPollStatus};
pub use header_template::{SESSION as HEADER_TEMPLATE_SESSION, TOKENS as HEADER_TEMPLATE_TOKENS};
pub use kernel::{
    Actor, Body, Destination, Job, Notice, Outcome, Phase, Project, ProjectId, Request, Session,
    SessionBinding, SessionStatus,
};
use kernel::{Event, Resources};
pub use mcp::{
    McpCall, McpCallStatus, McpCatalog, McpHttpOptions, McpReceipt, McpStdioOptions, McpTool,
};
pub use model_discovery::{
    CatalogError, CatalogStage, CatalogTransport, DiscoveredModel, ModelCapability, ModelDiscovery,
};
pub use prompts::{PromptKind, PromptSettings};
pub use provider_auth::{
    AuthRealm, AuthSlot, Credential, DeviceChallenge, PollState, ProviderAuthorization,
    ProviderKind as AuthProviderKind, ProviderLogin, ProviderWire, ResolvedAuth, StoredCredential,
};
pub use provider_probe::{ProbeCheck, ProbeResponse, ProbeStatus, ProviderProbe};
use runner::Runner;
pub use runner::{TitleCompletion, TitleRequest};
use std::{collections::BTreeMap, path::Path};
use store::Store;
pub use terminal::{
    TerminalOptions, TerminalOutput, TerminalOutputPage, TerminalRevision, TerminalStatus,
};
pub use threads::{
    ThreadId, ThreadLink, ThreadMessage, ThreadMessageId, ThreadObject, ThreadPrincipal,
    ThreadTopic, Threads, WorkerInboxResult,
};
pub use trace::{TraceCall, TraceStep};
pub use user_profile::{
    AvatarPreset, PreparedAvatar, ProfileAvatar, ProfileChange, UserProfile, UserProfileUpdate,
};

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

pub struct Backend {
    store: Store,
    runner: Runner,
    mcp_stdio: mcp::Stdio,
    github: github::Github,
    calendar: calendar::Calendar,
    cursor: u64,
    accepts: BTreeMap<u64, (Request, Body)>,
    auth: BTreeMap<String, AuthSlot>,
    pending_titles: BTreeMap<Actor, u64>,
}

/// A pre-commit failure returns the still-owning backend. It has not
/// requested process termination and can continue executing.
pub struct ExecutionHandoffError {
    backend: Box<Backend>,
    cause: anyhow::Error,
}

impl ExecutionHandoffError {
    pub fn into_parts(self) -> (Backend, anyhow::Error) {
        (*self.backend, self.cause)
    }
}

impl std::fmt::Debug for ExecutionHandoffError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionHandoffError")
            .field("cause", &self.cause)
            .finish_non_exhaustive()
    }
}

impl Backend {
    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_local(Some(dir), WelcomeText::default())
    }

    /// Open a local workspace. A missing directory selects a private in-memory
    /// workspace. The example text is only used when creating a fresh store.
    pub fn open_local(dir: Option<&Path>, welcome: WelcomeText) -> Result<Self> {
        let store = if let Some(dir) = dir {
            std::fs::create_dir_all(dir)?;
            Store::open(&dir.join("dl.sqlite"), welcome)?
        } else {
            Store::memory(welcome)?
        };
        Self::from_store(store)
    }

    /// Open the same durable execution authority, initially inactive.
    /// Does not load source-side configuration, workspace files, process
    /// handles or credentials. Configure the target's ports before activation.
    pub fn open_execution(dir: &Path, lease: &ExecutionLease) -> Result<Self> {
        Self::from_store(Store::open_execution(&dir.join("dl.sqlite"), lease)?)
    }

    pub fn execution_controller(&self) -> ExecutionController {
        self.store.execution_controller()
    }

    /// Prepare a capability the target can retain before attempting handoff.
    /// No state changes and the target cannot open before a successful commit.
    pub fn prepare_execution_handoff(&self, target: ExecutionController) -> Result<ExecutionLease> {
        self.store.prepare_execution_handoff(target)
    }

    /// Commit the new lease and recovery before requesting old local processes
    /// to stop. Consumes this writer on success, without waiting for or claiming
    /// process exit. On failure it returns the unfenced writer with the error.
    pub fn handoff_execution(
        mut self,
        lease: &ExecutionLease,
    ) -> std::result::Result<(), ExecutionHandoffError> {
        if let Err(cause) = self.store.fence_execution(lease) {
            return Err(ExecutionHandoffError {
                backend: Box::new(self),
                cause,
            });
        }
        self.stop_handoff_ports();
        Ok(())
    }

    fn stop_handoff_ports(&mut self) {
        self.runner.stop_terminals();
        // Drop the transport handles (requesting stdio child stop) before
        // releasing the exclusive SQLite writer on return.
        self.mcp_stdio = mcp::Stdio::default();
        self.calendar = calendar::Calendar::default();
    }

    /// Durable source fence, then stop requests. No provider or device port
    /// on the old handle can continue advancing after the seal.
    fn seal_portable_execution(&mut self, offer: &portable_execution::Offer) -> Result<()> {
        self.store.seal_portable_execution(offer)?;
        self.stop_handoff_ports();
        self.runner = Runner::default();
        self.github = github::Github::default();
        self.auth.clear();
        self.pending_titles.clear();
        self.accepts.clear();
        Ok(())
    }

    /// Seal the live local writer for a destination prepared on another
    /// host. On success this drops the writer so export can open the ledger;
    /// a stop request is not proof of child termination.
    pub fn seal_execution_for_transfer(
        mut self,
        offer: &portable_execution::Offer,
    ) -> std::result::Result<(), ExecutionHandoffError> {
        self.seal_portable_execution(offer)
            .map_err(|cause| ExecutionHandoffError {
                backend: Box::new(self),
                cause,
            })
    }
    /// A private workspace with the same executor and store schema. Its data
    /// and settings live for the lifetime of this handle only.
    pub fn in_memory() -> Result<Self> {
        Self::open_local(None, WelcomeText::default())
    }
    fn from_store(store: Store) -> Result<Self> {
        let cursor = store.cursor()?;
        Ok(Self {
            store,
            runner: Runner::default(),
            mcp_stdio: mcp::Stdio::default(),
            github: github::Github::default(),
            calendar: calendar::Calendar::default(),
            cursor,
            accepts: BTreeMap::new(),
            auth: BTreeMap::new(),
            pending_titles: BTreeMap::new(),
        })
    }
    pub fn activate(&mut self) -> Result<()> {
        self.store.activate()?;
        self.store.reconcile()
    }
    pub fn suspend(&mut self) -> Result<()> {
        self.pending_titles.clear();
        self.runner.stop_terminals();
        mcp::recover(self.store.mcp_db())?;
        self.mcp_stdio = mcp::Stdio::default();
        self.github = github::Github::default();
        self.calendar = calendar::Calendar::default();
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

    /// Only complete catalogs in the supported schema profile are returned.
    pub fn mcp_catalog(&self, core: Actor) -> Option<McpCatalog> {
        self.mcp_stdio.catalog(&self.store, core)
    }

    /// One Worker MCP call and its receipt, if recorded in this Session.
    pub fn mcp_call(&self, core: Actor, id: u64) -> Result<Option<McpCall>> {
        mcp::call(&self.store, core, id)
    }

    /// Install the trusted command runtime. Every active Session then gets its
    /// own sandboxed workspace (DL.Terminal.workspace); there is no mode.
    pub fn configure_terminal(&mut self, options: TerminalOptions) -> Result<()> {
        self.store.configure_terminal(options)?;
        self.runner.stop_terminals();
        Ok(())
    }

    /// Read pending and resolved Worker applications in this Session, by ID.
    pub fn worker_permission_reviews(
        &self,
        core: Actor,
        after: u64,
        limit: u32,
    ) -> Result<Vec<PermissionApplication>> {
        self.store.permission_reviews(core, after, limit)
    }

    /// Trusted Owner decision. No task is resumed and no tool is issued here.
    pub fn review_worker_permission(
        &mut self,
        core: Actor,
        id: u64,
        approve: bool,
    ) -> Result<Option<bool>> {
        self.store.review_permission(core, id, approve)
    }

    /// Persistent override for automatic write review, enabled by default in each Session.
    /// When enabled, requests may send their scope and reason to the
    /// configured main model. Disabling fences in-flight review but does not
    /// revoke existing grants. No review runs a tool or resumes a task.
    pub fn set_worker_auto_review(&mut self, core: Actor, enabled: bool) -> Result<()> {
        self.store.set_auto_review(core, enabled)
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
            && self
                .store
                .terminal
                .as_ref()
                .is_some_and(|a| a.allows(&self.store.kernel, core))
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

    /// Diagnostic data for one in-memory session. The local UI chooses where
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
    pub fn sessions(&self) -> &std::collections::BTreeSet<Actor> {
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

    /// Receive the original, unmodified HTTP body and GitHub event/signature
    /// headers. The host chooses the configured Session and connection by route,
    /// never from payload fields. This is a library ingress, not a web server.
    pub fn ingest_github_webhook(
        &mut self,
        core: Actor,
        connection: u64,
        event: &str,
        signature: &str,
        body: &[u8],
    ) -> Result<GithubIngressReport> {
        self.github
            .webhook(&mut self.store, core, connection, event, signature, body)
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
            self.store.foreground
                && matches!(self.execution_controller(), ExecutionController::Local(_)),
            "GitHub account requires a local writer"
        );
        self.github.set_account(token)
    }

    pub fn github_write_drafts(&self, core: Actor) -> Result<Vec<GithubWriteDraft>> {
        let mut drafts = self
            .github_write_draft_page(core, GithubWriteView::Pending, None)?
            .drafts;
        if drafts.len() < 32 {
            drafts.extend(
                self.github_write_draft_page(core, GithubWriteView::History, None)?
                    .drafts
                    .into_iter()
                    .take(32 - drafts.len()),
            );
        }
        drafts.sort_unstable_by_key(|d| d.id);
        Ok(drafts)
    }

    /// Read a descending page of pending or historical proposals using an exclusive ID cursor.
    pub fn github_write_draft_page(
        &self,
        core: Actor,
        view: GithubWriteView,
        before: Option<u64>,
    ) -> Result<GithubWritePage> {
        self.github.write_drafts(&self.store, core, view, before)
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

    /// Explicit local owner action. Only the exact, still-current draft may be sent.
    pub fn review_github_write(
        &mut self,
        core: Actor,
        draft: &GithubWriteDraft,
        approve: bool,
    ) -> Result<bool> {
        self.github.review_write(&self.store, core, draft, approve)
    }

    /// Approve the exact text and PR identity for a pending comment at the
    /// head of this Session's outbox. This never starts a network request.
    pub fn approve_github_comment(
        &mut self,
        core: Actor,
        key: agent_routing::ActionKey,
        target: GithubCommentTarget,
        text: &str,
    ) -> Result<bool> {
        self.github
            .approve_comment(&mut self.store, core, key, target, text)
    }

    /// Explicit host command. Starts a read-only preflight; only a later
    /// durable issue commit permits one POST. Recovery does not resend it.
    pub fn start_github_comment(
        &mut self,
        core: Actor,
        key: agent_routing::ActionKey,
    ) -> Result<bool> {
        self.github.start_comment(&mut self.store, core, key)
    }

    /// Volatile progress. Read `Router::notice_delivery` for the durable outcome.
    pub fn github_comment_progress(
        &self,
        core: Actor,
        key: agent_routing::ActionKey,
    ) -> Option<GithubCommentProgress> {
        self.github.comment_progress(core, key)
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
        self.store
            .fork_session(self.store.generation, source, point)
    }
    /// Frozen turns to display before the session's own tasks, in conversation order.
    pub fn inherited_turns(&self, core: Actor) -> Result<Vec<InheritedTurn>> {
        self.store.inherited_through(core, i64::MAX as u64)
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
        Ok(a)
    }
    pub fn rename_session(&mut self, core: Actor, title: String) -> Result<()> {
        self.dispatch(Event::RenameSession(core, title))?;
        self.pending_titles.remove(&core);
        Ok(())
    }
    pub fn move_session(&mut self, core: Actor, binding: SessionBinding) -> Result<()> {
        self.dispatch(Event::MoveSession(core, binding))
    }
    pub fn archive_session(&mut self, core: Actor) -> Result<()> {
        self.dispatch(Event::ArchiveSession(core))?;
        self.pending_titles.remove(&core);
        Ok(())
    }
    pub fn restore_session(&mut self, core: Actor) -> Result<()> {
        self.dispatch(Event::RestoreSession(core))
    }
    pub fn create_project(&mut self, name: String, folder: String) -> Result<ProjectId> {
        let id = self
            .store
            .kernel
            .highest_project
            .checked_add(1)
            .context("Project IDs exhausted")?;
        self.dispatch(Event::CreateProject(id, name, folder))?;
        Ok(id)
    }
    pub fn rename_project(&mut self, id: ProjectId, name: String) -> Result<()> {
        self.dispatch(Event::RenameProject(id, name))
    }
    pub fn submit(&mut self, a: Actor, b: Body) -> Result<u64> {
        let key = self.store.kernel.length;
        let r = Request::root(a, key);
        self.dispatch(Event::Accept(a, key, b.clone(), r.clone()))?;
        self.accepts.insert(self.store.kernel.length, (r, b));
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
    pub fn configure_calendar(
        &mut self,
        core: Actor,
        connection: u64,
        options: Option<calendar::Options>,
    ) -> Result<()> {
        ensure!(self.store.foreground, "Inactive execution writer");
        self.calendar
            .configure(&mut self.store, core, connection, options)
    }

    pub fn calendar_status(&self, core: Actor, connection: u64) -> Option<calendar::Status> {
        self.calendar.status(core, connection)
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

    /// Schedules of this Session that can still fire, soonest first.
    pub fn timers(&self, core: Actor) -> Result<Vec<timer::ScheduledTimer>> {
        timer::list(self.store.mcp_db(), core)
    }

    /// Schedules of every Session that can still fire, soonest first.
    pub fn all_timers(&self) -> Result<Vec<timer::TimerEntry>> {
        timer::list_all(self.store.mcp_db())
    }

    /// Whether automatic review is opted in for one sandbox operation.
    pub fn worker_auto_review(&self, core: Actor) -> Result<bool> {
        permission::auto_review_enabled(self.store.mcp_db(), core)
    }

    pub fn needs_pump(&self) -> bool {
        let s = &self.store;
        s.foreground
            && (self.runner.terminals_need_fence()
                || (s.kernel.online() && s.device_expiry_due())
                || s.timer_due()
                || self.mcp_stdio.needs_pump()
                || self.github.needs_pump()
                || self.github.automations_due(s)
                || self.calendar.needs_pump(s)
                || self.runner.idle_needs_pump(s)
                || self.runner.team_needs_pump(s)
                || s.next_router_local(None).is_ok_and(|head| head.is_some())
                || s.feed_len().is_ok_and(|n| self.cursor < n)
                || s.kernel.queues.iter().any(|(actor, q)| {
                    q.active.is_some()
                        || (s.kernel.online()
                            && q.pending()
                            && (s.kernel.workers.contains_key(actor) || s.active_session(*actor)))
                })
                || (s.kernel.online()
                    && s.kernel.jobs.iter().any(|(r, j)| {
                        (!r.children.is_empty() || s.active_session(r.core))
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
        self.pump_execution(false)
    }

    fn pump_execution(&mut self, remote_advance: bool) -> Result<(bool, Vec<(Request, Body)>)> {
        if !self.store.foreground {
            return Ok((false, vec![]));
        }
        let n = self.store.kernel.length;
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
        let calendar_changed = !remote_advance && self.calendar.pump(&mut self.store, false)?;
        let devices_changed = self.store.kernel.online() && self.store.retire_due_devices()?;
        // Remote authorities have their own bounded producer, independent of Advance.
        let timers_changed = !remote_advance && self.store.pump_timers(false)?;
        let timeline_changed = self.runner.pump(
            &mut self.store,
            &mut self.mcp_stdio,
            &mut self.github,
            remote_advance,
        )?;
        let mcp_changed = mcp_changed?;
        let mut accepted = vec![];
        for id in self.store.project(self.cursor)? {
            if let Some(a) = self.accepts.remove(&id) {
                accepted.push(a);
            }
            self.cursor += 1;
        }
        Ok((
            mcp_changed
                || timeline_changed
                || github_changed
                || calendar_changed
                || devices_changed
                || timers_changed
                || n != self.store.kernel.length
                || start != self.cursor,
            accepted,
        ))
    }
}
