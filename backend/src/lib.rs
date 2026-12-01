mod config;
mod fork;
mod frontend_settings;
mod header_template;
mod kernel;
mod model_discovery;
mod model_request;
mod opencode_identity;
mod prompts;
mod provider_auth;
mod provider_probe;
mod reasoning;
mod runner;
pub mod sandbox;
mod store;
mod user_profile;

use anyhow::{Context, Result, ensure};
pub use config::{
    AppConfig, Locale, Model, ModelApi, ModelDetails, ModelUpdate, Provider, ReasoningBudget,
};
pub use fork::{ForkPoint, InheritedTurn};
pub use frontend_settings::{FrontendSettings, FrontendSettingsUpdate, ThemeMode};
pub use header_template::{SESSION as HEADER_TEMPLATE_SESSION, TOKENS as HEADER_TEMPLATE_TOKENS};
pub use kernel::{
    Actor, Body, Destination, Job, Notice, Outcome, Phase, Project, ProjectId, Request, Session,
    SessionBinding, SessionStatus,
};
use kernel::{Event, Resources};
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
    Reasoning(ReasoningBudget),
    AutoTitle(bool),
}

pub struct Backend {
    store: Store,
    runner: Runner,
    cursor: u64,
    accepts: BTreeMap<u64, (Request, Body)>,
    auth: BTreeMap<String, AuthSlot>,
    pending_titles: BTreeMap<Actor, u64>,
}

impl Backend {
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        Self::from_store(Store::open(&dir.join("dl.sqlite"))?)
    }
    /// A private workspace with the same executor and store schema. Its data
    /// and settings live for the lifetime of this handle only.
    pub fn in_memory() -> Result<Self> {
        Self::from_store(Store::memory()?)
    }
    fn from_store(store: Store) -> Result<Self> {
        let cursor = store.cursor()?;
        Ok(Self {
            store,
            runner: Runner::default(),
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
        self.store.suspend();
        self.store.checkpoint()
    }
    pub fn config(&self) -> &AppConfig {
        &self.store.config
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
            ModelDefaultUpdate::Reasoning(budget) => next.fast_reasoning = budget,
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
            .filter(|c| &c.request == r)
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
    pub fn cancel(&mut self, r: Request) -> Result<()> {
        self.dispatch(Event::CancelIntent(r.clone()))?;
        self.dispatch(Event::Cancel(r.clone()))?;
        self.dispatch(Event::CancelAck(r.clone()))?;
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
    pub fn needs_pump(&self) -> bool {
        let s = &self.store;
        s.foreground
            && (s.feed_len().is_ok_and(|n| self.cursor < n)
                || s.kernel
                    .queues
                    .values()
                    .any(|q| q.pending() || q.active.is_some())
                || s.kernel.jobs.iter().any(|(r, j)| match &j.phase {
                    Phase::Running => true,
                    Phase::Waiting(why) => j
                        .wait
                        .as_ref()
                        .is_some_and(|(t, _)| s.boundary().satisfied(r, *t, why)),
                    _ => false,
                }))
    }
    pub fn pump(&mut self) -> Result<(bool, Vec<(Request, Body)>)> {
        if !self.store.foreground {
            return Ok((false, vec![]));
        }
        let n = self.store.kernel.length;
        let start = self.cursor;
        if let Some(r) = self
            .store
            .kernel
            .intents
            .iter()
            .find(|r| self.task(r).is_some_and(|j| j.phase.live()))
            .cloned()
        {
            self.dispatch(Event::Cancel(r.clone()))?;
            self.dispatch(Event::CancelAck(r))?;
        }
        self.runner.pump(&mut self.store)?;
        let mut accepted = vec![];
        for id in self.store.project(self.cursor)? {
            if let Some(a) = self.accepts.remove(&id) {
                accepted.push(a);
            }
            self.cursor += 1;
        }
        Ok((
            n != self.store.kernel.length || start != self.cursor,
            accepted,
        ))
    }
}
