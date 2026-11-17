//! Actor identities, capability checks and asynchronous mailbox routing.
use super::{
    permissions::{canonical_path, normalize_config, protect_private_path},
    store::ActorStore,
    *,
};
use crate::sandbox::SandboxScopeRequest;
use crate::{
    app::{ActorCallContext, AppToolExecutionContext},
    artifacts::ArtifactReference,
    config::{Config, ProviderConfig, redact_secret_text, resolve_env_reference},
    core::ModelProvider,
    daat_locus_paths::daat_locus_paths_sync,
    model_protocol::{AgentContent, AgentContentPart},
};
use miette::{IntoDiagnostic, Result};
use parking_lot::{Mutex, RwLock};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{sync::Notify, task::JoinHandle};
use uuid::Uuid;

pub trait ModelFactory: Send + Sync {
    fn build(&self, model_name: &str, config: &Config) -> Result<Arc<dyn ModelProvider>>;
}
struct Providers;
impl ModelFactory for Providers {
    fn build(&self, name: &str, config: &Config) -> Result<Arc<dyn ModelProvider>> {
        let provider: Box<dyn ModelProvider> =
            crate::providers::build_model_provider(name, config)?;
        Ok(Arc::from(provider))
    }
}
#[derive(Clone)]
pub struct ActorControl {
    pub wake: Arc<Notify>,
    pub stop: Arc<AtomicBool>,
    pub cancelled: Arc<Mutex<HashSet<String>>>,
}
impl Default for ActorControl {
    fn default() -> Self {
        Self {
            wake: Arc::new(Notify::new()),
            stop: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}
struct Worker {
    control: Arc<ActorControl>,
    task: JoinHandle<()>,
}
struct Inner {
    workspace_backend: Mutex<Option<bool>>,
    workspaces: Mutex<Option<Arc<daat_locus_workspace::Workspaces>>>,
    sudo_host: tokio::sync::Mutex<Option<Arc<crate::sudo_host::Client>>>,
    web_host: Arc<crate::web_host::Host>,
    temporary: Mutex<Option<crate::runtime_temp::RuntimeTemp>>,
    resource_cleanup: Mutex<Option<JoinHandle<()>>>,
    builtin_resources: Vec<crate::builtin_resources::BuiltinResource>,
    app_registry: Arc<crate::mcp::Registry>,
    websearch_settings: crate::websearch_app::settings::Store,
    instructions: crate::instruction_layers::InstructionStore,
    workspace: PathBuf,
    store: ActorStore,
    config: RwLock<Config>,
    factory: Arc<dyn ModelFactory>,
    workers: Mutex<HashMap<String, Worker>>,
    metadata: Mutex<()>,
    lifecycle: tokio::sync::Mutex<()>,
    reconfiguring: AtomicBool,
    data_dir: PathBuf,
    delivery_dir: PathBuf,
    paused: AtomicBool,
    execution_suspended: AtomicBool,
    account_gated: AtomicBool,
    stopping: AtomicBool,
    idle_timeout: std::time::Duration,
    #[cfg(test)]
    idle_timeout_override: Mutex<Option<std::time::Duration>>,
    runtime: RwLock<Option<std::sync::Weak<crate::stage::runtime::Runtime>>>,
}
#[derive(Clone)]
pub struct ActorSystem {
    inner: Arc<Inner>,
}
fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
fn invalid(message: &str) -> miette::Report {
    ActorError::Invalid(message.into()).into()
}
fn forbidden(message: &str) -> miette::Report {
    ActorError::Forbidden(message.into()).into()
}

impl ActorSystem {
    pub(crate) fn bind_device_runtime(&self, runtime: &Arc<crate::stage::runtime::Runtime>) {
        *self.inner.runtime.write() = Some(Arc::downgrade(runtime));
    }
    pub(crate) fn device_runtime(
        &self,
    ) -> crate::stage::Result<Arc<crate::stage::runtime::Runtime>> {
        self.inner
            .runtime
            .read()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .ok_or(crate::stage::StageError::Unavailable(
                "Device runtime is unavailable",
            ))
    }
    pub(crate) fn app_actor(&self, id: &str) -> Result<ActorRecord> {
        self.actor(id)
    }
    pub(crate) fn receive_stage_input(
        &self,
        peer: crate::stage::StageId,
        frame: &crate::stage::protocol::Envelope,
        content: String,
    ) -> Result<crate::stage::ledger::Receipt> {
        if self.inner.stopping.load(Ordering::Acquire)
            || self.inner.reconfiguring.load(Ordering::Acquire)
            || self.config().validate().is_err()
        {
            return Err(ActorError::Unavailable("Actor execution is unavailable".into()).into());
        }
        let local = self
            .store()
            .stage_local_id()
            .map_err(|error| miette::miette!("{error}"))?;
        let receipt = crate::stage::ledger::StageLedger::attach(self.store(), local)
            .accept_actor_input(peer, frame, content, now())
            .map_err(|error| miette::miette!("{error}"))?;
        if !receipt.duplicate {
            self.wake(&receipt.actor_id);
        }
        Ok(receipt)
    }
    pub(crate) fn execution_actor(&self, message: &MessageRecord) -> Result<ActorRecord> {
        let mut actor = self.actor(&message.actor_id)?;
        self.store().ensure_actor_admission(&actor.id)?;
        let external = matches!(
            message.source,
            MessageSource::RemoteUser { .. } | MessageSource::RemoteActor { .. }
        );
        let internal_appeal = if let MessageSource::RemoteActor {
            stage_id, actor_id, ..
        } = &message.source
        {
            let appeal =
                serde_json::from_str::<serde_json::Value>(&message.content).is_ok_and(|value| {
                    value.get("type").and_then(serde_json::Value::as_str) == Some("approval_appeal")
                });
            appeal
                && self
                    .store()
                    .session_member(&actor.session_id, actor_id, *stage_id)?
        } else {
            false
        };
        if external && message.remote_authority.is_none() && !internal_appeal {
            return Err(forbidden("Remote input has no server-bound authority"));
        }
        if let Some(authority) = &message.remote_authority {
            let _peer = self
                .store()
                .stage_peer_for_authority(authority.peer)
                .map_err(|_| forbidden("Remote device authorization is unavailable or revoked"))?;
            let granted = if let Some(invocation) = authority.reply_for {
                crate::stage::delivery::reply_authority(
                    self.store(),
                    authority.peer,
                    invocation,
                    &actor.id,
                )
                .map_err(|_| forbidden("Remote reply is outside originating authority"))?;
                None
            } else {
                Some(
                    crate::stage::ledger::StageLedger::attach(
                        self.store(),
                        self.store()
                            .stage_local_id()
                            .map_err(|_| forbidden("Remote authority is unavailable"))?,
                    )
                    .authorize_actor(
                        authority.peer,
                        &authority.origin_actor,
                        chrono::Utc::now().timestamp_millis(),
                    )
                    .map_err(|_| forbidden("Remote Actor capability is unavailable"))?,
                )
            };
            if authority.origin_actor != actor.id
                && granted.as_ref().is_none_or(|grant| !grant.delegate)
            {
                return Err(forbidden("Remote authority cannot delegate"));
            }
            actor.remote_read_only |=
                granted.as_ref().is_some_and(|grant| grant.read_only) || authority.read_only;
        }
        Ok(actor)
    }
    pub async fn open(data_dir: PathBuf, workspace: PathBuf, config: Config) -> Result<Self> {
        Self::open_with_factory(data_dir, workspace, config, Arc::new(Providers)).await
    }
    pub async fn open_account_gated(
        data_dir: PathBuf,
        workspace: PathBuf,
        config: Config,
    ) -> Result<Self> {
        let system = Self::build(data_dir, workspace, config, Arc::new(Providers), true).await?;
        system.inner.account_gated.store(true, Ordering::Release);
        Ok(system)
    }
    pub async fn activate_account_workers(&self) -> Result<()> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        if !self.inner.account_gated.swap(false, Ordering::AcqRel) {
            return Ok(());
        }
        if self.inner.stopping.load(Ordering::Acquire) {
            return Err(invalid("Service is stopping"));
        }
        if self.inner.execution_suspended.load(Ordering::Acquire) {
            return Ok(());
        }
        self.inner.paused.store(false, Ordering::Release);
        self.start_queued_workers()?;
        self.store().changed().notify_waiters();
        Ok(())
    }
    pub fn workers_enabled(&self) -> bool {
        !self.inner.paused.load(Ordering::Acquire)
    }
    /// Android lifecycle suspends inference, preserving inboxes and interrupted
    /// effects. Device transport and account identity remain independent.
    pub async fn suspend_execution(&self) -> Result<()> {
        self.inner
            .execution_suspended
            .store(true, Ordering::Release);
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.inner.paused.store(true, Ordering::Release);
        let workers: Vec<_> = self.inner.workers.lock().drain().collect();
        for (_, worker) in &workers {
            worker.control.stop.store(true, Ordering::Release);
            worker.control.wake.notify_one();
        }
        for (id, worker) in workers {
            self.stop_actor_worker(&id, worker).await?;
        }
        Ok(())
    }
    pub async fn resume_execution(&self) -> Result<()> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.inner
            .execution_suspended
            .store(false, Ordering::Release);
        if self.inner.account_gated.load(Ordering::Acquire)
            || self.inner.stopping.load(Ordering::Acquire)
        {
            return Ok(());
        }
        self.inner.paused.store(false, Ordering::Release);
        self.start_queued_workers()?;
        self.store().changed().notify_waiters();
        Ok(())
    }
    pub async fn open_with_factory(
        data_dir: PathBuf,
        workspace: PathBuf,
        config: Config,
        factory: Arc<dyn ModelFactory>,
    ) -> Result<Self> {
        Self::build(data_dir, workspace, config, factory, false).await
    }
    pub async fn open_paused_with_factory(
        data_dir: PathBuf,
        workspace: PathBuf,
        config: Config,
        factory: Arc<dyn ModelFactory>,
    ) -> Result<Self> {
        Self::build(data_dir, workspace, config, factory, true).await
    }
    async fn build(
        data_dir: PathBuf,
        workspace: PathBuf,
        config: Config,
        factory: Arc<dyn ModelFactory>,
        paused: bool,
    ) -> Result<Self> {
        let workspace = canonical_path(&workspace)?;
        let data_dir = canonical_path(&data_dir)?;
        std::fs::create_dir_all(&data_dir).into_diagnostic()?;
        protect_private_path(&data_dir)?;
        let delivery_dir = data_dir.with_file_name(format!(
            "{}-delivery",
            data_dir.file_name().unwrap_or_default().to_string_lossy()
        ));
        std::fs::create_dir_all(&delivery_dir).into_diagnostic()?;
        protect_private_path(&delivery_dir)?;
        let store = ActorStore::open(&data_dir.join("actors.sqlite3"))?;
        store.initialize_device_sandbox(&workspace)?;
        store.recover()?;
        let temporary =
            crate::runtime_temp::RuntimeTemp::create(&data_dir.with_file_name("runtime"))?;
        let builtin_resources = crate::builtin_resources::publish(&temporary)?;
        let system = Self {
            inner: Arc::new(Inner {
                workspace_backend: Mutex::new(None),
                workspaces: Mutex::new(None),
                sudo_host: tokio::sync::Mutex::new(None),
                web_host: Arc::new(crate::web_host::Host::default()),
                temporary: Mutex::new(Some(temporary)),
                resource_cleanup: Mutex::new(None),
                builtin_resources,
                app_registry: crate::mcp::Registry::open(data_dir.join("apps.json"))?,
                websearch_settings: crate::websearch_app::settings::Store::open(
                    data_dir.join("websearch.json"),
                )?,
                instructions: crate::instruction_layers::InstructionStore::open(
                    &data_dir.join("account"),
                    store
                        .public_stage_id()
                        .map_err(|error| miette::miette!("{error}"))?,
                )?,
                workspace,
                store,
                config: RwLock::new(config),
                factory,
                workers: Mutex::new(HashMap::new()),
                metadata: Mutex::new(()),
                lifecycle: tokio::sync::Mutex::new(()),
                reconfiguring: AtomicBool::new(false),
                data_dir,
                delivery_dir,
                paused: AtomicBool::new(paused),
                execution_suspended: AtomicBool::new(false),
                account_gated: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
                idle_timeout: std::time::Duration::from_secs(60),
                #[cfg(test)]
                idle_timeout_override: Mutex::new(None),
                runtime: RwLock::new(None),
            }),
        };
        system.cleanup_deleted_actors()?;
        // Installation is device-wide. Retired capability lists are ignored.
        for mut actor in system.store().actors()? {
            let previous = actor.config.clone();
            if actor.role == ActorRole::Session {
                actor.config.apps = crate::builtin_apps::core_app_names();
            } else {
                actor.config.apps = system.device_app_names()?;
            }
            if actor.config != previous {
                system.store().save_actor(&actor)?;
            }
        }
        if let Err(error) = crate::resources::cleanup_expired(&system, now()) {
            tracing::warn!(%error, "Temporary output startup cleanup deferred");
        }
        let weak = Arc::downgrade(&system.inner);
        let cleanup = tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                if inner.stopping.load(Ordering::Acquire) {
                    break;
                }
                let system = Self { inner };
                let result = tokio::task::spawn_blocking(move || {
                    crate::resources::cleanup_expired(&system, now())
                })
                .await;
                if let Err(error) = result.unwrap_or_else(|error| {
                    Err(crate::stage::StageError::Storage(std::io::Error::other(
                        error.to_string(),
                    )))
                }) {
                    tracing::warn!(%error, "Temporary output cleanup deferred");
                }
            }
        });
        *system.inner.resource_cleanup.lock() = Some(cleanup);
        system.start_queued_workers()?;
        Ok(system)
    }
    pub fn store(&self) -> &ActorStore {
        &self.inner.store
    }
    pub(crate) fn conversation_url(&self, actor: &str) -> Result<String> {
        Ok(crate::stage::ActorAddress {
            stage_id: self.store().public_stage_id()?,
            actor_id: actor.into(),
        }
        .conversation_url())
    }
    pub(crate) fn require_local_stage(&self, stage: Option<&str>) -> Result<()> {
        if let Some(stage) = stage
            && stage != self.store().public_stage_id()?.to_string()
        {
            return Err(miette::miette!("Operation targets another device"));
        }
        Ok(())
    }
    pub(crate) fn approval_stage(&self, stage: Option<&str>) -> Result<crate::stage::StageId> {
        match stage {
            Some(stage) => serde_json::from_value(serde_json::json!(stage))
                .map_err(|_| miette::miette!("Invalid approval source device")),
            None => self.store().public_stage_id().map_err(Into::into),
        }
    }
    pub fn web_host(&self) -> Arc<crate::web_host::Host> {
        self.inner.web_host.clone()
    }
    pub fn app_registry(&self) -> Arc<crate::mcp::Registry> {
        self.inner.app_registry.clone()
    }
    pub fn device_workspace(&self) -> &Path {
        &self.inner.workspace
    }
    pub(crate) fn workspace_available(&self) -> Result<bool> {
        let mut backend = self.inner.workspace_backend.lock();
        if let Some(ready) = *backend {
            return Ok(ready);
        }
        let available = match daat_locus_workspace::native::available() {
            Err(daat_locus_workspace::Error::Unsupported(reason)) => {
                tracing::debug!(reason, "Workspace filesystem backend is unavailable");
                false
            }
            result => result.into_diagnostic()?,
        };
        let ready = if available {
            self.workspaces()?;
            match daat_locus_workspace::native::probe(&self.inner.data_dir.join("workspaces")) {
                Ok(ready) => ready,
                Err(error) => {
                    tracing::warn!(%error, "Workspace filesystem mount probe failed; App is unavailable");
                    false
                }
            }
        } else {
            false
        };
        *backend = Some(ready);
        Ok(ready)
    }
    pub(crate) fn device_app_names(&self) -> Result<Vec<String>> {
        let mut apps: Vec<String> = crate::builtin_apps::DEVICE_APPS
            .iter()
            .map(|name| (*name).into())
            .collect();
        if self.workspace_available()? {
            apps.push("workspace".into());
        }
        Ok(apps)
    }
    pub fn websearch_settings(&self) -> &crate::websearch_app::settings::Store {
        &self.inner.websearch_settings
    }
    #[cfg(test)]
    pub(crate) fn set_workspace_backend_for_test(&self, available: bool) {
        *self.inner.workspace_backend.lock() = Some(available);
    }
    pub(crate) fn workspaces(&self) -> Result<Arc<daat_locus_workspace::Workspaces>> {
        let mut workspaces = self.inner.workspaces.lock();
        if let Some(manager) = workspaces.as_ref() {
            return Ok(manager.clone());
        }
        let directory = self.inner.data_dir.join("workspaces");
        std::fs::create_dir_all(&directory).into_diagnostic()?;
        protect_private_path(&directory)?;
        let mounts = directory.join("mounts");
        std::fs::create_dir_all(&mounts).into_diagnostic()?;
        protect_private_path(&mounts)?;
        let store = daat_locus_workspace::Store::open(&directory.join("store.sqlite3"))
            .into_diagnostic()?;
        store.recover_native_files().into_diagnostic()?;
        let manager = Arc::new(daat_locus_workspace::Workspaces::new(store, mounts));
        *workspaces = Some(manager.clone());
        Ok(manager)
    }
    pub(crate) fn workspace_metadata(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.inner.metadata.lock()
    }

    pub(crate) fn ensure_workspace_unused(
        &self,
        path: &Path,
        branch: Option<&str>,
        allow_default: bool,
    ) -> Result<()> {
        let manager = self.workspaces()?;
        let mut users = Vec::new();
        for actor in self.store().actors()? {
            let location = manager.locate(&actor.config.workspace).into_diagnostic()?;
            if (location.path == path
                || branch.is_none()
                    && location.branch == daat_locus_workspace::DEFAULT_BRANCH
                    && location.path.starts_with(path))
                && branch.is_none_or(|branch| location.branch == branch)
                && !(allow_default && location.branch == daat_locus_workspace::DEFAULT_BRANCH)
            {
                users.push(format!("{} ({})", actor.config.name, actor.id));
            }
        }
        if users.is_empty() {
            Ok(())
        } else {
            Err(miette::miette!(
                "Workspace is selected by Actors: {}. Move them to another workspace first",
                users.join(", ")
            ))
        }
    }
    pub(crate) fn workspace_authorize(
        &self,
        call: Option<ActorCallContext>,
    ) -> Result<daat_locus_workspace::Authorize> {
        let read_only = call
            .as_ref()
            .map(|call| {
                self.record_for_tool(&call.actor_id, call)
                    .map(|actor| actor.remote_read_only)
            })
            .transpose()?
            .unwrap_or(false);
        let mut policy = crate::sandbox::scopes::policy(&self.store().sandbox_scopes()?, read_only);
        // Validate native-source policy before entering a CAS transaction. A
        // scope on our projections can issue FUSE/WinFsp callbacks during
        // canonicalization, which would re-enter the locked store. Such scopes
        // cannot authorize the original native directory in any case.
        let manager = self.inner.workspaces.lock().clone();
        let mut projected = if let Some(manager) = manager {
            manager.projected_directories().into_diagnostic()?
        } else {
            vec![]
        };
        let canonical: Vec<_> = projected
            .iter()
            .filter_map(|path| path.canonicalize().ok())
            .collect();
        projected.extend(canonical);
        let native = |path: &Path| !projected.iter().any(|root| path.starts_with(root));
        policy.filesystem.bound_roots.retain(|path| native(path));
        policy.filesystem.readable_roots.retain(|path| native(path));
        policy
            .filesystem
            .deny_read_paths
            .retain(|path| native(path));
        policy
            .filesystem
            .deny_write_paths
            .retain(|path| native(path));
        policy
            .filesystem
            .writable_roots
            .retain(|root| native(&root.root));
        for root in &mut policy.filesystem.writable_roots {
            root.read_only_subpaths.retain(|path| native(path));
        }
        // Held Directory capabilities may outlive an App, but never retain the
        // ActorSystem through a mount -> authorizer -> system reference cycle.
        let system = Arc::downgrade(&self.inner);
        Ok(Arc::new(move |path, access| {
            let inner = system.upgrade().ok_or_else(|| {
                daat_locus_workspace::Error::Conflict("Workspace host has stopped".into())
            })?;
            let system = Self { inner };
            let authorize = || -> Result<()> {
                if system.is_stopping() {
                    return Err(forbidden("Workspace host is stopping"));
                }
                let read_only = if let Some(call) = &call {
                    system
                        .record_for_tool(&call.actor_id, call)?
                        .remote_read_only
                } else {
                    false
                };
                let mut policy = policy.clone();
                policy.filesystem.deny_all_writes |= read_only;
                match access {
                    daat_locus_workspace::Access::Read => {
                        crate::file_io::ensure_authorized_read(path, &policy, "workspace source")
                    }
                    daat_locus_workspace::Access::Write => {
                        policy.ensure_path_writable(path, "workspace merge")
                    }
                }
            };
            authorize().map_err(|error| {
                if let Some(denial) = error.downcast_ref::<crate::sandbox::AccessDenied>() {
                    daat_locus_workspace::Error::Authorization(Box::new(denial.clone()))
                } else {
                    std::io::Error::other(error).into()
                }
            })
        }))
    }
    #[cfg(test)]
    pub(crate) fn seed_test_actor(&self, id: &str) {
        if self.actor("core").is_err() {
            let core = self.initial_session("core".into(), None, None).unwrap();
            self.prepare_dirs(&core.id).unwrap();
            self.store()
                .create_session(&core, None, "test-session")
                .unwrap();
        }
        if id == "core" {
            return;
        }
        if self.actor(id).is_ok() {
            return;
        }
        let mut actor = self.actor("core").unwrap();
        actor.id = id.to_owned();
        actor.role = ActorRole::Worker;
        actor.status = ActorStatus::Idle;
        actor.parent_id = Some("core".into());
        actor.depth = 1;
        actor.config.name = format!("Fixture {id}");
        actor.config.apps = self.device_app_names().unwrap();
        self.prepare_dirs(id).unwrap();
        self.store()
            .save_created_actor(&actor, None, &[], None)
            .unwrap();
    }
    fn hosted_config(&self, mut config: ActorConfig) -> Result<ActorConfig> {
        config.apps = self.device_app_names()?;
        normalize_config(config)
    }
    pub fn infrastructure_dir(&self) -> PathBuf {
        self.inner.data_dir.clone()
    }
    #[allow(clippy::too_many_arguments)]
    pub fn message_stage_from_actor(
        &self,
        sender: &str,
        current_id: &str,
        target: crate::stage::ActorAddress,
        content: String,
        call_id: &str,
        related: Option<&str>,
        forwarded: &[Attachment],
    ) -> Result<crate::stage::protocol::Envelope> {
        let current = self.store().message(current_id)?;
        if current.actor_id != sender
            || current.status != MessageStatus::Running
            || current.cancel_requested
        {
            return Err(forbidden("Actor message authority is not valid"));
        }
        let source = self.execution_actor(&current)?;
        self.ensure_delegation_authority(&current)?;
        let attachments = forwarded
            .iter()
            .map(|attachment| crate::resources::export(self, sender, &attachment.id))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|error| miette::miette!("{error}"))?;
        let local = self
            .store()
            .stage_local_id()
            .map_err(|error| miette::miette!("{error}"))?;
        crate::stage::delivery::Deliveries::new(self.store(), local)
            .queue_related(
                &source,
                Some(&current),
                target,
                (content, attachments),
                now(),
                call_id,
                related,
            )
            .map_err(|error| miette::miette!("{error}"))
    }
    pub fn config(&self) -> Config {
        self.inner.config.read().clone()
    }
    pub fn actor(&self, id: &str) -> Result<ActorRecord> {
        self.store().actor(id)
    }
    pub fn actor_data_dir(&self, id: &str) -> PathBuf {
        self.inner.delivery_dir.join(id)
    }
    pub fn account_credentials_dir(&self) -> PathBuf {
        self.inner.data_dir.join("account")
    }
    pub fn instructions(&self) -> &crate::instruction_layers::InstructionStore {
        &self.inner.instructions
    }
    pub(crate) async fn sudo_administrator(&self) -> Result<Arc<crate::sudo_host::Client>> {
        let mut host = self.inner.sudo_host.lock().await;
        if let Some(client) = host.as_ref().filter(|client| !client.is_closed()) {
            return Ok(client.clone());
        }
        let client = crate::sudo_host::elevate().await?;
        *host = Some(client.clone());
        Ok(client)
    }

    pub fn actor_state_dir(&self, id: &str) -> PathBuf {
        self.inner.data_dir.join("apps").join(id)
    }
    pub(crate) fn remove_reset_app_data(&self) -> Result<()> {
        let _resources = crate::resources::lock_storage_lifecycle();
        // These directories are framework-owned, outside all Actor workspaces.
        // std::fs::remove_dir_all does not follow symlinks/reparse points.
        for path in [
            self.inner.data_dir.join("apps"),
            self.inner.delivery_dir.clone(),
            crate::resources::output_root(self),
        ] {
            match std::fs::remove_dir_all(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error).into_diagnostic(),
            }
        }
        Ok(())
    }
    pub(crate) async fn reset_account_work(
        &self,
        record: &crate::stage::reset::Record,
    ) -> Result<()> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        let pause = Reconfiguration::begin(&self.inner.reconfiguring, &self.inner.metadata);
        let workers: Vec<_> = self.inner.workers.lock().drain().collect();
        for (_, worker) in &workers {
            worker.control.stop.store(true, Ordering::Release);
            worker.control.wake.notify_one();
        }
        for (id, worker) in workers {
            self.stop_actor_worker(&id, worker).await?;
        }
        #[cfg(target_os = "android")]
        crate::computer_use_app::android::reset_resources()?;
        crate::stage::reset::replace(self.store(), record, self.device_workspace())
            .map_err(|error| miette::miette!("{error}"))?;
        crate::stage::reset::cleanup(self).map_err(|error| miette::miette!("{error}"))?;
        drop(pause);
        Ok(())
    }
    fn initial_session(
        &self,
        id: String,
        title: Option<String>,
        model: Option<String>,
    ) -> Result<ActorRecord> {
        let workspace = self.inner.workspace.clone();
        let root = ActorRecord {
            remote_read_only: false,
            session_id: id.clone(),
            role: ActorRole::Session,
            title,
            id,
            parent_id: None,
            depth: 0,
            config: normalize_config(ActorConfig {
                name: "Daat Locus".into(),
                workspace,
                apps: crate::builtin_apps::core_app_names(),
                model,
                instructions: String::new(),
            })?,
            context: Default::default(),
            status: ActorStatus::Idle,
            created_at_ms: now(),
            updated_at_ms: now(),
        };
        self.validate_config(&root.config)?;
        std::fs::create_dir_all(&root.config.workspace).into_diagnostic()?;
        Ok(root)
    }
    pub async fn create_session(
        &self,
        title: Option<String>,
        model: Option<String>,
        key: Option<&str>,
    ) -> Result<SessionSummary> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        let title = title.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let request = serde_json::to_string(&(&title, &model)).into_diagnostic()?;
        let actor = self.initial_session(Uuid::new_v4().to_string(), title, model)?;
        let actor = self.store().create_session(&actor, key, &request)?;
        self.prepare_dirs(&actor.id)?;
        self.store().session_summary(&actor.id)
    }
    pub async fn patch_session(
        &self,
        id: &str,
        title: Option<Option<String>>,
        model: Option<Option<String>>,
    ) -> Result<SessionSummary> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        let mut config = self.actor(id)?.config;
        if let Some(model) = &model {
            config.model = model.clone();
        }
        self.validate_config(&config)?;
        self.store().patch_session(id, title, model)?;
        self.store().session_summary(id)
    }
    pub async fn archive_session(&self, id: &str, archived: bool) -> Result<SessionSummary> {
        // The committed admission fence precedes all cancellation and cleanup.
        // A disconnected HTTP client must not abandon cleanup after that fence.
        let system = self.clone();
        let id = id.to_owned();
        tokio::spawn(async move {
            let _lifecycle = system.inner.lifecycle.lock().await;
            let ids = system.store().set_session_archived(&id, archived)?;
            if let Ok(runtime) = system.device_runtime() {
                runtime.wake_sessions();
            }
            let _ = crate::stage::session::flush(&system).await;
            if archived {
                let mut pending = Vec::new();
                for actor in &ids {
                    pending.extend(system.store().request_cancel_actor(actor)?);
                }
                let workers = {
                    let mut workers = system.inner.workers.lock();
                    ids.iter()
                        .filter_map(|id| workers.remove(id).map(|w| (id.clone(), w)))
                        .collect::<Vec<_>>()
                };
                for (_, worker) in &workers {
                    worker.control.stop.store(true, Ordering::Release);
                    worker.control.wake.notify_one();
                }
                for (id, worker) in workers {
                    system.stop_actor_worker(&id, worker).await?;
                }
                system.store().settle_cancelled_inputs(&pending)?;
            }
            system.store().session_summary(&id)
        })
        .await
        .map_err(|e| miette::miette!("Session cleanup failed: {e}"))?
    }
    pub async fn delete_session(&self, id: &str) -> Result<()> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.store().delete_session_members(id, None)?;
        let _ = crate::stage::session::flush(self).await;
        if let Ok(runtime) = self.device_runtime() {
            runtime.wake_sessions();
        }
        self.cleanup_deleted_actors()
    }
    fn cleanup_deleted_actors(&self) -> Result<()> {
        let _resources = crate::resources::lock_storage_lifecycle();
        for id in self.store().pending_actor_cleanup()? {
            for directory in [
                self.actor_state_dir(&id),
                self.actor_data_dir(&id),
                crate::resources::output_root(self).join(crate::stage::digest(id.as_bytes())),
            ] {
                match std::fs::remove_dir_all(directory) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e).into_diagnostic(),
                }
            }
            self.store().finish_actor_cleanup(&id)?;
        }
        Ok(())
    }
    fn prepare_dirs(&self, id: &str) -> Result<()> {
        for directory in [self.actor_state_dir(id), self.actor_data_dir(id)] {
            std::fs::create_dir_all(&directory).into_diagnostic()?;
            protect_private_path(&directory)?;
        }
        Ok(())
    }
    fn start_worker(&self, id: &str) -> Result<()> {
        // Serialize activation with registry removal/draining. The flags must
        // be checked under this lock so shutdown cannot miss a new worker.
        let mut workers = self.inner.workers.lock();
        if self.inner.paused.load(Ordering::Acquire)
            || self.inner.stopping.load(Ordering::Acquire)
            || self.inner.reconfiguring.load(Ordering::Acquire)
            || self.inner.config.read().validate().is_err()
        {
            return Ok(());
        }
        if let Some(worker) = workers.get(id) {
            worker.control.wake.notify_one();
            return Ok(());
        }
        if !self.store().has_queued_input(id)? {
            return Ok(());
        }
        self.prepare_dirs(id)?;
        let control = Arc::new(ActorControl::default());
        let system = self.clone();
        let actor_id = id.to_owned();
        let worker_control = control.clone();
        let task = tokio::spawn(async move {
            let passivated =
                super::runner::run_actor(system.clone(), actor_id.clone(), worker_control.clone())
                    .await;
            system.worker_finished(&actor_id, &worker_control, passivated);
        });
        workers.insert(id.into(), Worker { control, task });
        Ok(())
    }
    fn start_queued_workers(&self) -> Result<()> {
        for id in self.store().queued_actor_ids()? {
            self.start_worker(&id)?;
        }
        Ok(())
    }
    pub(crate) fn idle_timeout(&self) -> std::time::Duration {
        #[cfg(test)]
        if let Some(timeout) = *self.inner.idle_timeout_override.lock() {
            return timeout;
        }
        self.inner.idle_timeout
    }
    #[cfg(test)]
    pub(crate) fn set_idle_timeout(&self, timeout: std::time::Duration) {
        // Background maintenance holds Weak references even before Actor workers
        // start, so fixture configuration cannot require Arc exclusivity.
        *self.inner.idle_timeout_override.lock() = Some(timeout);
    }
    #[cfg(test)]
    pub(crate) fn resident_workers(&self) -> usize {
        self.inner.workers.lock().len()
    }
    fn worker_finished(&self, id: &str, control: &Arc<ActorControl>, passivated: bool) {
        {
            let mut workers = self.inner.workers.lock();
            // A lifecycle operation may already own this worker and its repair.
            if !workers
                .get(id)
                .is_some_and(|worker| Arc::ptr_eq(&worker.control, control))
            {
                return;
            }
            workers.remove(id);
            // Release retained HashMap capacity too after a burst of activity.
            if workers.capacity() > 16 && workers.len() < workers.capacity() / 4 {
                workers.shrink_to_fit();
            }
        }
        // A message can arrive during asynchronous App shutdown. Its wake may
        // have reached the retiring worker; the durable inbox closes that race.
        if passivated || control.stop.load(Ordering::Acquire) {
            self.wake(id);
        }
    }
    pub fn wake(&self, id: &str) {
        if self.start_worker(id).is_err() {
            tracing::error!(actor_id = id, "Actor worker could not be activated");
        }
    }
    pub fn provider(&self, actor: &ActorRecord) -> Result<Arc<dyn ModelProvider>> {
        let config = self.config();
        if config.validate().is_err() {
            return Err(ActorError::Unavailable("Agent configuration is not ready".into()).into());
        }
        self.inner.factory.build(
            config.actor_model_name(actor.config.model.as_deref()),
            &config,
        )
    }

    pub(crate) fn approval_provider(&self) -> Result<(Arc<dyn ModelProvider>, super::ModelUsage)> {
        let config = self.config();
        let name = config
            .approval_model
            .as_deref()
            .unwrap_or(&config.main_model);
        let model = config
            .models
            .get(name)
            .ok_or_else(|| miette::miette!("Review model is unavailable"))?;
        Ok((
            self.inner.factory.build(name, &config)?,
            super::ModelUsage::new(name, model),
        ))
    }

    pub fn requested_tool_context(
        &self,
        base: &AppToolExecutionContext,
        requested: &SandboxScopeRequest,
    ) -> Result<AppToolExecutionContext> {
        let call = base
            .actor_call
            .as_ref()
            .ok_or_else(|| forbidden("Missing tool caller authority"))?;
        let actor = self.record_for_tool(&call.actor_id, call)?;
        if actor.remote_read_only && !requested.writable_roots.is_empty() {
            return Err(forbidden(
                "Remote read-only authority cannot obtain write access",
            ));
        }
        let mut context = base.clone();
        let remote = self
            .store()
            .message(&call.message_id)?
            .remote_authority
            .is_some();
        for path in &requested.readable_roots {
            let resolved = canonical_path(path)?;
            if resolved != *path {
                return Err(forbidden(
                    "Requested filesystem target changed; request its current scope again",
                ));
            }
            let path = resolved;
            if context
                .sandbox_policy
                .filesystem
                .deny_read_paths
                .iter()
                .any(|denied| path.starts_with(denied))
            {
                return Err(forbidden(
                    "Requested filesystem scope conflicts with the current sandbox policy",
                ));
            }
            if remote && !base.sandbox_policy.is_path_readable(&path) {
                return Err(forbidden(
                    "External authority cannot expand the Actor's filesystem access",
                ));
            }
            context
                .sandbox_policy
                .filesystem
                .bound_roots
                .push(path.clone());
            context.sandbox_policy.filesystem.readable_roots.push(path);
        }
        for path in &requested.writable_roots {
            let resolved = canonical_path(path)?;
            if resolved != *path {
                return Err(forbidden(
                    "Requested filesystem target changed; request its current scope again",
                ));
            }
            let path = resolved;
            if context
                .sandbox_policy
                .filesystem
                .deny_read_paths
                .iter()
                .chain(context.sandbox_policy.filesystem.deny_write_paths.iter())
                .any(|denied| path.starts_with(denied))
            {
                return Err(forbidden(
                    "Requested filesystem scope conflicts with the current sandbox policy",
                ));
            }
            if remote && !base.sandbox_policy.is_path_writable(&path) {
                return Err(forbidden(
                    "External authority cannot expand the Actor's filesystem access",
                ));
            }
            context
                .sandbox_policy
                .filesystem
                .readable_roots
                .push(path.clone());
            context
                .sandbox_policy
                .filesystem
                .writable_roots
                .push(crate::sandbox::WritableRoot {
                    root: path.clone(),
                    read_only_subpaths: vec![],
                });
            context.sandbox_policy.filesystem.bound_roots.push(path);
        }
        context.sandbox_policy.filesystem.readable_roots.sort();
        context.sandbox_policy.filesystem.readable_roots.dedup();
        Ok(context)
    }
    fn validate_config(&self, config: &ActorConfig) -> Result<()> {
        if let Some(model) = &config.model
            && !self.inner.config.read().models.contains_key(model)
        {
            return Err(invalid("Unknown model configuration"));
        }
        Ok(())
    }
    fn create(
        &self,
        parent: &ActorRecord,
        config: ActorConfig,
        workspace_policy: Option<&crate::sandbox::RuntimeSandboxPolicy>,
        imported: Option<(&crate::resources::Resource, &str)>,
        initial_scopes: &[SandboxScope],
        source_message: Option<&str>,
    ) -> Result<ActorRecord> {
        if cfg!(target_os = "android") && config.apps.iter().any(|app| app == "terminal") {
            return Err(invalid("Terminal is unavailable on this device"));
        }
        let _metadata = self.inner.metadata.lock();
        if self.inner.stopping.load(Ordering::Acquire)
            || self.inner.reconfiguring.load(Ordering::Acquire)
        {
            return Err(ActorError::Unavailable("Actor configuration is changing".into()).into());
        }
        let import_id = imported.map(|(_, message)| {
            let hash = crate::stage::digest(
                format!("conversation-import:{}:{message}", parent.id).as_bytes(),
            );
            let bytes = hex::decode(hash).expect("SHA256 hex");
            Uuid::from_bytes(bytes[..16].try_into().expect("SHA256 prefix")).to_string()
        });
        if let Some(id) = &import_id
            && let Ok(actor) = self.store().actor(id)
        {
            return Ok(actor);
        }
        let mut config = self.hosted_config(config)?;
        config.name = config.name.trim().to_owned();
        self.validate_config(&config)?;
        self.store()
            .validate_new_actor_name(&parent.id, &config.name)?;
        crate::file_io::ensure_directory(
            workspace_policy.unwrap_or(&crate::sandbox::RuntimeSandboxPolicy::disabled()),
            &config.workspace,
        )?;
        let actor = ActorRecord {
            remote_read_only: false,
            session_id: parent.session_id.clone(),
            role: ActorRole::Worker,
            title: None,
            context: Default::default(),
            id: import_id.unwrap_or_else(|| Uuid::new_v4().to_string()),
            parent_id: Some(parent.id.clone()),
            depth: parent
                .depth
                .checked_add(1)
                .ok_or_else(|| invalid("Actor depth overflow"))?,
            config,
            status: ActorStatus::Idle,
            created_at_ms: now(),
            updated_at_ms: now(),
        };
        self.prepare_dirs(&actor.id)?;
        let evidence = if let Some((resource, _)) = imported {
            Some(crate::conversation_import::prepare_evidence(
                self, &parent.id, &actor.id, resource,
            )?)
        } else {
            None
        };
        self.store()
            .save_created_actor(&actor, evidence, initial_scopes, source_message)?;
        Ok(actor)
    }
    pub fn create_owned(&self, parent: &str, config: ActorConfig) -> Result<ActorRecord> {
        let parent = self.actor(parent)?;
        self.create(&parent, config, None, None, &[], None)
    }
    pub(crate) async fn create_remote_worker(
        &self,
        reservation: &crate::stage::session::Reservation,
        config: ActorConfig,
        mut roots: SandboxScopeRequest,
    ) -> Result<ActorRecord> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        if let Ok(actor) = self.actor(&reservation.id) {
            if crate::stage::session::actor_session(self, &actor.id)
                .map_err(|e| miette::miette!("{e}"))?
                != reservation.scope.session
            {
                return Err(forbidden("Creation receipt belongs to another session"));
            }
            return Ok(actor);
        }
        let mut config = config;
        if config.workspace.as_os_str().is_empty() {
            config.workspace = self.device_workspace().to_owned();
        }
        if !config.workspace.is_absolute() {
            return Err(invalid(
                "Remote workspace must be an absolute target-device path",
            ));
        }
        let config = self.hosted_config(config)?;
        if config.name.trim() != reservation.name {
            return Err(forbidden("Worker name changed after reservation"));
        }
        self.validate_config(&config)?;
        roots.writable_roots.push(config.workspace.clone());
        let roots = roots.canonicalized()?;
        let mut scopes = Vec::new();
        if reservation.scope.role == ActorRole::Session {
            if roots
                .readable_roots
                .iter()
                .chain(roots.writable_roots.iter())
                .any(|path| !path.is_absolute())
            {
                return Err(invalid("Worker authorization roots must be absolute"));
            }
            for (paths, write) in [
                (&roots.readable_roots, false),
                (&roots.writable_roots, true),
            ] {
                for path in paths {
                    scopes.push(SandboxScope::filesystem(path, write)?);
                }
            }
        } else {
            return Err(forbidden(
                "Worker creation requires a device-local authorization request",
            ));
        }
        let actor = ActorRecord {
            id: reservation.id.clone(),
            session_id: reservation.scope.session.actor_id.clone(),
            role: ActorRole::Worker,
            title: None,
            parent_id: Some(reservation.scope.actor.actor_id.clone()),
            depth: reservation
                .scope
                .depth
                .checked_add(1)
                .ok_or_else(|| invalid("Actor depth overflow"))?,
            config,
            context: Default::default(),
            status: ActorStatus::Idle,
            remote_read_only: false,
            created_at_ms: now(),
            updated_at_ms: now(),
        };
        self.store()
            .stage_transaction(|tx| {
                crate::stage::session::admission(tx, &actor, reservation.target)
            })
            .map_err(|e| miette::miette!("{e}"))?;
        // Check the host-qualified fence even before this worker has a binding row.
        self.store()
            .stage_transaction(|tx| {
                let state: Option<String> = {
                    use rusqlite::OptionalExtension;
                    tx.query_row(
                        "SELECT state FROM session_lifecycle WHERE host=?1 AND session=?2",
                        rusqlite::params![
                            reservation.scope.session.stage_id.to_string(),
                            actor.session_id
                        ],
                        |r| r.get(0),
                    )
                    .optional()?
                };
                if state.as_deref().is_some_and(|s| s != "active") {
                    return Err(crate::stage::StageError::Conflict(
                        "Session is archived or deleted",
                    ));
                }
                Ok(())
            })
            .map_err(|e| miette::miette!("{e}"))?;
        std::fs::create_dir_all(&actor.config.workspace).into_diagnostic()?;
        protect_private_path(&actor.config.workspace)?;
        self.prepare_dirs(&actor.id)?;
        self.store()
            .save_session_worker(&actor, reservation.scope.session.stage_id, &scopes)?;
        Ok(actor)
    }
    pub(crate) async fn stop_remote_worker(&self, target: &str) -> Result<usize> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.stop_session_worker(target).await
    }
    async fn stop_session_worker(&self, target: &str) -> Result<usize> {
        let ids = self.store().request_cancel_actor(target)?;
        let worker = self.inner.workers.lock().remove(target);
        if let Some(worker) = worker {
            worker.control.stop.store(true, Ordering::Release);
            worker.control.wake.notify_one();
            self.stop_actor_worker(target, worker).await?;
        }
        self.store().settle_cancelled_inputs(&ids)?;
        Ok(ids.len())
    }
    pub(crate) async fn apply_remote_session_lifecycle(
        &self,
        session: &crate::stage::ActorAddress,
        revision: i64,
        state: &str,
    ) -> Result<()> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        let effective = self.store().stage_transaction(|tx| {
            use rusqlite::OptionalExtension;
            let previous: Option<(i64, String)> = tx.query_row("SELECT revision,state FROM session_lifecycle WHERE host=?1 AND session=?2", rusqlite::params![session.stage_id.to_string(), session.actor_id], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
            if let Some((old, status)) = previous {
                if old > revision || status == "deleted" { return Ok(status); }
                if old == revision && status != state { return Err(crate::stage::StageError::Conflict("Lifecycle revision changed state")); }
            }
            if revision <= 0 { return Err(crate::stage::StageError::Invalid("Invalid lifecycle revision")); }
            tx.execute("INSERT INTO session_lifecycle VALUES(?1,?2,?3,?4) ON CONFLICT(host,session) DO UPDATE SET revision=excluded.revision,state=excluded.state", rusqlite::params![session.stage_id.to_string(),session.actor_id,revision,state])?;
            Ok(state.to_owned())
        }).map_err(|e| miette::miette!("{e}"))?;
        let ids = self
            .store()
            .actors()?
            .into_iter()
            .filter(|a| {
                crate::stage::session::actor_session(self, &a.id)
                    .ok()
                    .as_ref()
                    == Some(session)
            })
            .map(|a| a.id)
            .collect::<Vec<_>>();
        if effective != "active" {
            for id in ids {
                self.stop_session_worker(&id).await?;
            }
        }
        if effective == "deleted" {
            self.store()
                .delete_session_members(&session.actor_id, Some(session.stage_id))?;
            self.cleanup_deleted_actors()?;
        }
        Ok(())
    }
    pub async fn create_from_actor(
        &self,
        sender: &str,
        config: ActorConfig,
        initial_authorization: SandboxScopeRequest,
        context: &AppToolExecutionContext,
    ) -> Result<ActorRecord> {
        self.create_from_actor_with_resource(sender, config, initial_authorization, context, None)
            .await
    }
    pub(crate) async fn import_from_actor(
        &self,
        sender: &str,
        config: ActorConfig,
        resource: &crate::resources::Resource,
        context: &AppToolExecutionContext,
    ) -> Result<ActorRecord> {
        self.create_from_actor_with_resource(
            sender,
            config,
            SandboxScopeRequest::default(),
            context,
            Some(resource),
        )
        .await
    }
    async fn create_from_actor_with_resource(
        &self,
        sender: &str,
        config: ActorConfig,
        mut initial_authorization: SandboxScopeRequest,
        context: &AppToolExecutionContext,
        resource: Option<&crate::resources::Resource>,
    ) -> Result<ActorRecord> {
        let parent = self.app_actor(sender)?;
        self.store()
            .current_message(sender)?
            .ok_or_else(|| forbidden("Actor operations require an active request"))?;

        let config = self.hosted_config(config)?;
        let call = context
            .actor_call
            .as_ref()
            .ok_or_else(|| forbidden("Missing Actor creation authority"))?;
        let caller = self.record_for_tool(sender, call)?;
        if caller.remote_read_only {
            return Err(forbidden("Remote read-only authority cannot create Actors"));
        }
        if self
            .store()
            .message(&call.message_id)?
            .remote_authority
            .as_ref()
            .is_some_and(|authority| authority.reply_for.is_none())
        {
            return Err(forbidden("External requests cannot create Actors"));
        }
        self.validate_config(&config)?;
        // Imports resolve their stable input identity before checking the name in create.
        if resource.is_none() {
            self.store().validate_new_actor_name(sender, &config.name)?;
        }
        initial_authorization
            .writable_roots
            .push(config.workspace.clone());
        let initial_authorization = initial_authorization.canonicalized()?;
        let core = parent.role == ActorRole::Session;
        let mut initial_scopes = vec![];
        let policy = if core {
            // This is Core's explicit device grant, not a per-App review bypass.
            let mut creation = self.requested_tool_context(context, &initial_authorization)?;
            for (roots, write) in [
                (&initial_authorization.readable_roots, false),
                (&initial_authorization.writable_roots, true),
            ] {
                for root in roots {
                    initial_scopes.push(SandboxScope::filesystem(root, write)?);
                }
            }
            if !config.workspace.exists() {
                // Preparing a nested cwd may create ancestors. This temporary
                // creation authority is never remembered as a parent grant.
                let preparation = SandboxScopeRequest {
                    readable_roots: vec![],
                    writable_roots: vec![
                        crate::sandbox::access::first_missing_directory(&config.workspace)
                            .to_owned(),
                    ],
                };
                creation = self.requested_tool_context(&creation, &preparation)?;
            }
            creation.sandbox_policy
        } else {
            let mut authorization = context.clone();
            if authorization.sandbox_policy.is_unrestricted() {
                let source = self.store().message(&call.message_id)?;
                authorization.sandbox_policy =
                    self.execution_context(&caller, &source)?.sandbox_policy;
            }
            let policy = authorization
                .files()
                .authorize_roots(&initial_authorization)
                .await?;
            let mut creation = context.clone();
            if !creation.sandbox_policy.is_unrestricted() {
                creation.sandbox_policy = policy;
            }
            creation.files().ensure_directory(&config.workspace).await?
        };
        self.record_for_tool(sender, call)?;
        self.create(
            &parent,
            config,
            Some(&policy),
            resource.map(|resource| (resource, call.message_id.as_str())),
            &initial_scopes,
            Some(&call.message_id),
        )
    }
    pub fn list_visible(&self) -> Result<Vec<ActorSummary>> {
        Ok(self
            .store()
            .actors()?
            .into_iter()
            .map(|a| a.summary())
            .collect())
    }
    pub(crate) async fn archive_from_core(
        &self,
        target: &str,
        archived: bool,
        caller: &ActorCallContext,
    ) -> Result<ActorRecord> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        let core = self.session_core_for_tool(caller)?;
        let input = self.store().message(&caller.message_id)?;
        if core.remote_read_only
            || !matches!(input.source, MessageSource::User)
            || input.remote_authority.is_some()
            || crate::conversation_import::is_import(&input)
        {
            return Err(forbidden(
                "Actor archival requires a direct Owner request to Core",
            ));
        }
        if !self.account_actor_ids(&core.id)?.contains(target) {
            return Err(forbidden("Actor belongs to another account"));
        }
        self.store().set_archived(target, archived)
    }

    pub(crate) fn appeal_from_actor(
        &self,
        caller: &ActorCallContext,
        approval_id: &str,
        explanation: &str,
    ) -> Result<ApprovalRecord> {
        let actor = self.record_for_tool(&caller.actor_id, caller)?;
        if actor.remote_read_only {
            return Err(forbidden("Appeal is outside the Actor's account authority"));
        }
        let record = self.store().appeal_approval(
            &actor.id,
            &caller.message_id,
            approval_id,
            &self.safe_error(explanation),
            self.store()
                .public_stage_id()
                .map_err(|error| miette::miette!("{error}"))?,
            false,
        )?;
        if let Ok(runtime) = self.device_runtime() {
            runtime.wake_sessions();
        }
        if crate::stage::session::actor_session(self, &actor.id).is_ok_and(|session| {
            session.stage_id == self.store().public_stage_id().unwrap_or(session.stage_id)
        }) {
            self.wake(&actor.session_id);
        }
        Ok(record)
    }

    pub(crate) async fn resolve_appeal_from_core(
        &self,
        caller: &ActorCallContext,
        approval_id: &str,
        decision: ApprovalDecision,
        reason: &str,
    ) -> Result<ApprovalRecord> {
        let record = self.core_approval_appeal(approval_id)?;
        let authorization = self.prepare_appeal_authorization(caller, &record, decision, reason)?;
        self.apply_appeal_authorization(&authorization).await
    }

    pub(crate) fn core_approval_appeal(&self, approval_id: &str) -> Result<ApprovalRecord> {
        let record = self.store().approval(approval_id)?;
        if !self.store().native_approval(approval_id)? {
            return Err(forbidden("Appeal does not belong to this account device"));
        }
        Ok(record)
    }

    pub(crate) fn prepare_appeal_authorization(
        &self,
        caller: &ActorCallContext,
        record: &ApprovalRecord,
        decision: ApprovalDecision,
        reason: &str,
    ) -> Result<ApprovalAppealAuthorization> {
        let core = self.session_core_for_tool(caller)?;
        let origin = self.actor(&record.source_actor(self.store())?)?;
        if origin.session_id != core.id {
            return Err(forbidden("Appeal belongs to another session"));
        }
        let input = self.store().message(&caller.message_id)?;
        if core.remote_read_only
            || input.remote_authority.is_some()
            || crate::conversation_import::is_import(&input)
        {
            return Err(forbidden("Current Core authority cannot resolve appeals"));
        }
        let appeal = record
            .appeal
            .as_ref()
            .ok_or_else(|| invalid("Approval has no appeal"))?;
        Ok(ApprovalAppealAuthorization {
            approval_id: record.id.clone(),
            core_message_id: appeal.core_message_id.clone(),
            decision_message_id: caller.message_id.clone(),
            owner_message_id: (input.source == MessageSource::User).then_some(input.id),
            scopes_digest: super::approval::scopes_digest(record)?,
            decision,
            reason: self.safe_error(reason),
        })
    }

    /// Invoked only by the authenticated current Core runtime, never a model tool
    /// on this device. Applying a grant does not construct or run a Core worker.
    pub(crate) async fn apply_appeal_authorization(
        &self,
        authorization: &ApprovalAppealAuthorization,
    ) -> Result<ApprovalRecord> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        let record = self.core_approval_appeal(&authorization.approval_id)?;
        let decision = authorization.decision;
        let original = self.store().message(&record.message_id)?;
        let actor = self.execution_actor(&original)?;
        if actor.remote_read_only {
            return Err(forbidden("Appeal permission mode or authority changed"));
        }
        if decision == ApprovalDecision::Approved {
            // An appeal intentionally outlives its inbox input. Build the current
            // hard policy only; never resurrect that input as tool authority.
            let base =
                self.build_app_context(actor.clone(), &original.id, original.seq as u64, None)?;
            if record.requested.clone().canonicalized()? != record.requested {
                return Err(forbidden(
                    "Appeal filesystem targets changed; submit a fresh operation",
                ));
            }
            for (roots, denied) in [
                (
                    &record.requested.readable_roots,
                    &base.sandbox_policy.filesystem.deny_read_paths,
                ),
                (
                    &record.requested.writable_roots,
                    &base.sandbox_policy.filesystem.deny_write_paths,
                ),
            ] {
                if roots
                    .iter()
                    .any(|path| denied.iter().any(|deny| path.starts_with(deny)))
                {
                    return Err(forbidden(
                        "Appeal scope conflicts with the current sandbox policy",
                    ));
                }
            }
        }
        let record = self.store().resolve_approval_appeal(authorization)?;
        self.wake(&record.source_actor(self.store())?);
        Ok(record)
    }

    pub(crate) fn appeal_from_current_core(
        &self,
        caller_id: &str,
        approval_id: &str,
        explanation: &str,
    ) -> Result<ApprovalRecord> {
        let record = self.core_approval_appeal(approval_id)?;
        let source = record.source_actor(self.store())?;
        if source != caller_id || self.actor(&source)?.role != ActorRole::Session {
            return Err(forbidden(
                "Core cannot appeal another Actor's denial on its behalf",
            ));
        }
        let record = self.store().appeal_approval(
            &source,
            &record.message_id,
            approval_id,
            &self.safe_error(explanation),
            self.store()
                .public_stage_id()
                .map_err(|error| miette::miette!("{error}"))?,
            true,
        )?;
        self.wake(&source);
        Ok(record)
    }
    pub fn list_for_actor(&self, sender: &str) -> Result<Vec<ActorRecord>> {
        self.actor(sender)?;
        let allowed = self.account_actor_ids(sender)?;
        let input = self.store().current_message(sender)?;
        let remote = input
            .as_ref()
            .and_then(|input| input.remote_authority.as_ref())
            .filter(|authority| authority.reply_for.is_none());
        Ok(self
            .store()
            .actors()?
            .into_iter()
            .filter(|actor| {
                allowed.contains(&actor.id)
                    && remote.is_none_or(|authority| {
                        self.remote_device_authority(authority, &actor.id)
                            .is_ok_and(|grant| grant.read)
                    })
            })
            .collect())
    }
    fn remote_device_authority(
        &self,
        authority: &RemoteAuthority,
        actor: &str,
    ) -> Result<crate::stage::ledger::DeviceAuthority> {
        let local = self
            .store()
            .stage_local_id()
            .map_err(|_| forbidden("Remote device authority is unavailable"))?;
        crate::stage::ledger::StageLedger::attach(self.store(), local)
            .authorize_actor(authority.peer, actor, now())
            .map_err(|_| forbidden("Remote Actor authority is unavailable"))
    }
    pub(crate) fn ensure_delegation_authority(&self, input: &MessageRecord) -> Result<()> {
        if let Some(authority) = &input.remote_authority
            && authority.reply_for.is_none()
        {
            let grant = self.remote_device_authority(authority, &authority.origin_actor)?;
            if !grant.delegate {
                return Err(forbidden("Remote authority cannot delegate work"));
            }
        }
        Ok(())
    }
    fn account_actor_ids(&self, sender: &str) -> Result<std::collections::HashSet<String>> {
        self.store().account_actor_ids(sender)
    }
    fn session_core_for_tool(&self, caller: &ActorCallContext) -> Result<ActorRecord> {
        let actor = self.record_for_tool(&caller.actor_id, caller)?;
        if actor.role != ActorRole::Session || actor.id != actor.session_id {
            return Err(forbidden("Operation requires this session's Core"));
        }
        Ok(actor)
    }
    pub fn record_for_tool(&self, id: &str, call: &ActorCallContext) -> Result<ActorRecord> {
        if call.actor_id != id {
            return Err(forbidden("Actor identity mismatch"));
        }
        let input = self.store().message(&call.message_id)?;
        if input.actor_id != id || input.status != MessageStatus::Running || input.cancel_requested
        {
            return Err(forbidden("Tool request authority is no longer valid"));
        }
        let mut actor = self.execution_actor(&input)?;
        actor.remote_read_only |= call.remote_read_only;
        if let Some(policy) = &call.device_policy {
            let _ = policy;
            return Err(forbidden(
                "Device-specific Actor policy is no longer supported",
            ));
        }
        Ok(actor)
    }
    pub(crate) fn request_for_tool(
        &self,
        caller: &ActorCallContext,
        id: &str,
        cancel: bool,
    ) -> Result<MessageRecord> {
        self.record_for_tool(&caller.actor_id, caller)?;
        let selected = self.store().message(id)?;
        if selected.actor_id != caller.actor_id {
            return self.delegated_request(&caller.actor_id, id);
        }
        let current = self.store().message(&caller.message_id)?;
        if current.remote_authority != selected.remote_authority
            || (cancel && caller.remote_read_only)
        {
            return Err(forbidden(
                "This input cannot control an unrelated request authority",
            ));
        }
        if cancel && selected.id == current.id {
            return Err(forbidden("End the current turn naturally"));
        }
        Ok(selected)
    }
    pub fn delegated_request(&self, sender: &str, id: &str) -> Result<MessageRecord> {
        let message = self.store().message(id)?;
        if !matches!(&message.source, MessageSource::Actor { actor_id } if actor_id == sender)
            || !matches!(&message.reply_to, ReplyTarget::Actor { actor_id, .. } if actor_id == sender)
            || !matches!(message.kind, MessageKind::Request)
        {
            return Err(forbidden("Request was not delegated by this Actor"));
        }
        Ok(message)
    }
    pub fn deliver_from_actor(
        &self,
        sender: &str,
        input: &str,
        call: &str,
        content: &str,
    ) -> Result<MessageRecord> {
        let source = self.store().message(input)?;
        if source.actor_id != sender
            || source.status != MessageStatus::Running
            || source.cancel_requested
        {
            return Err(forbidden("Delivery input is no longer active"));
        }
        let (content, attachments) = match &source.reply_to {
            ReplyTarget::Actor { actor_id, .. } => {
                crate::resources::share_references(self, sender, actor_id, content)?
            }
            _ => (content.to_owned(), Vec::new()),
        };
        let delivery = self
            .store()
            .deliver(sender, input, call, &content, attachments)?;

        if delivery.status == MessageStatus::Queued {
            self.wake(&delivery.actor_id);
        }
        Ok(delivery)
    }
    pub(crate) async fn publish_actor_reply(&self, _actor: &str, delivery: &str) -> Result<()> {
        self.store().publish_delivery(delivery)
    }

    pub(crate) fn authorize_account_observation(&self, caller: &ActorCallContext) -> Result<()> {
        self.record_for_tool(&caller.actor_id, caller)?;
        if self
            .store()
            .message(&caller.message_id)?
            .remote_authority
            .as_ref()
            .is_some_and(|authority| authority.reply_for.is_none())
        {
            return Err(forbidden(
                "Observation is outside this input's account authority",
            ));
        }
        Ok(())
    }
    pub(crate) fn inspect_from_actor(
        &self,
        target: &str,
        caller: &ActorCallContext,
    ) -> Result<ActorRecord> {
        self.record_for_tool(&caller.actor_id, caller)?;
        if !self.account_actor_ids(&caller.actor_id)?.contains(target) {
            return Err(forbidden("Actor belongs to another account"));
        }
        if let Some(authority) = self
            .store()
            .message(&caller.message_id)?
            .remote_authority
            .as_ref()
            .filter(|authority| authority.reply_for.is_none())
            && !self.remote_device_authority(authority, target)?.read
        {
            return Err(forbidden("Remote authority cannot read this Actor"));
        }
        self.actor(target)
    }

    pub(crate) async fn set_model_from_core(
        &self,
        target: &str,
        model: Option<String>,
        caller: &ActorCallContext,
    ) -> Result<ActorRecord> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.validate_actor_stop(target, caller)?;
        self.persist_model_preference(target, Some(model))
    }
    pub fn message_from_actor(
        &self,
        sender: &str,
        current_id: &str,
        target: &str,
        content: String,
    ) -> Result<MessageRecord> {
        self.message_from_actor_with_context(sender, current_id, target, content, None, None, &[])
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn message_from_actor_with_context(
        &self,
        sender: &str,
        current_id: &str,
        target: &str,
        content: String,
        context: Option<&AppToolExecutionContext>,
        related: Option<&str>,
        forwarded: &[Attachment],
    ) -> Result<MessageRecord> {
        if self.inner.reconfiguring.load(Ordering::Acquire)
            || self.inner.stopping.load(Ordering::Acquire)
        {
            return Err(ActorError::Unavailable("Actor configuration is changing".into()).into());
        }
        let current = self.store().message(current_id)?;
        if current.actor_id != sender
            || current.status != MessageStatus::Running
            || current.cancel_requested
        {
            return Err(forbidden("Actor message authority is not valid"));
        }
        self.ensure_delegation_authority(&current)?;
        let mut source = self.execution_actor(&current)?;
        if let Some(context) = context {
            source = self.record_for_tool(
                sender,
                context
                    .actor_call
                    .as_ref()
                    .ok_or_else(|| forbidden("Missing delegation authority"))?,
            )?;
        }
        let _recipient = self.actor(target)?;
        if !self.account_actor_ids(sender)?.contains(target) {
            return Err(forbidden("Recipient belongs to another account"));
        }
        if content.is_empty() || content.len() > 64 * 1024 {
            return Err(invalid("Invalid Actor message size"));
        }
        if sender == target {
            return Err(invalid("Self-delegation is not allowed"));
        }
        let mut message = self.make_message(
            target,
            MessageSource::Actor {
                actor_id: sender.into(),
            },
            ReplyTarget::Actor {
                actor_id: sender.into(),
                request_id: current_id.into(),
            },
            content,
            vec![],
        );
        if let Some(related) = related {
            let original = self.store().message(related)?;
            let received_from_target = original.actor_id == sender
                && matches!(&original.source, MessageSource::Actor { actor_id } if actor_id == target);
            if original.actor_id != target && !received_from_target {
                return Err(forbidden("Related message is outside this conversation"));
            }
            message.in_reply_to = Some(original.id);
        }
        if current.remote_authority.is_some() {
            message.remote_authority = current.remote_authority.clone();
            if let Some(authority) = &mut message.remote_authority {
                authority.read_only |= source.remote_read_only;
            }
        }
        let (content, mut attachments) =
            crate::resources::share_references(self, sender, target, &message.content)?;
        for attachment in crate::resources::share_attachments(self, sender, target, forwarded)? {
            if !attachments.iter().any(|known| known.id == attachment.id) {
                attachments.push(attachment);
            }
        }
        message.content = content;
        message.attachments = attachments;
        let message = self.store().enqueue(message, None)?;
        self.wake(target);
        Ok(message)
    }
    fn make_message(
        &self,
        target: &str,
        source: MessageSource,
        reply_to: ReplyTarget,
        content: String,
        attachments: Vec<Attachment>,
    ) -> MessageRecord {
        MessageRecord {
            skills: Vec::new(),
            seq: 0,
            id: Uuid::new_v4().to_string(),
            actor_id: target.into(),
            source,
            reply_to,
            kind: MessageKind::Request,
            in_reply_to: None,

            remote_authority: None,
            content,
            attachments,
            status: MessageStatus::Queued,
            cancel_requested: false,
            final_generation: None,
            started_at_ms: None,
            finished_at_ms: None,
            reply: None,
            error: None,
            created_at_ms: now(),
            updated_at_ms: now(),
        }
    }
    pub fn send_user(
        &self,
        target: &str,
        content: String,
        attachments: Vec<Attachment>,
        idempotency_key: Option<String>,
    ) -> Result<MessageRecord> {
        self.send_user_with_skills(target, content, attachments, Vec::new(), idempotency_key)
    }
    #[cfg(test)]
    pub(crate) fn test_actor_input(
        &self,
        target: &str,
        content: String,
        attachments: Vec<Attachment>,
        idempotency_key: Option<String>,
    ) -> Result<MessageRecord> {
        let actor = self.actor(target)?;
        if actor.role == ActorRole::Session {
            return self.send_user(target, content, attachments, idempotency_key);
        }
        let session = self.actor(&actor.session_id)?;
        let mut message = self.make_message(
            target,
            MessageSource::Actor {
                actor_id: session.id.clone(),
            },
            ReplyTarget::Actor {
                actor_id: session.id,
                request_id: Uuid::new_v4().to_string(),
            },
            content,
            attachments,
        );
        message.reply_to = ReplyTarget::Actor {
            actor_id: actor.session_id,
            request_id: message.id.clone(),
        };
        let message = self.store().enqueue(message, idempotency_key.as_deref())?;
        self.wake(target);
        Ok(message)
    }
    pub(crate) fn send_user_with_skills(
        &self,
        target: &str,
        content: String,
        attachments: Vec<Attachment>,
        skills: Vec<super::SkillReference>,
        idempotency_key: Option<String>,
    ) -> Result<MessageRecord> {
        let target_actor = self.actor(target)?;
        if target_actor.role != ActorRole::Session {
            return Err(forbidden("Owner input is accepted only by session Cores"));
        }
        self.store().session_summary(target).and_then(|session| {
            if session.status == ActorStatus::Archived {
                Err(ActorError::Conflict("Session is archived".into()).into())
            } else {
                Ok(())
            }
        })?;
        if !skills.is_empty() {
            if skills.len() > 32 || serde_json::to_vec(&skills).into_diagnostic()?.len() > 64 * 1024
            {
                return Err(invalid("Invalid Skill references"));
            }
            let local = self.store().public_stage_id()?;
            for skill in &skills {
                if skill.name.is_empty()
                    || skill.name.len() > 256
                    || skill.path.is_empty()
                    || skill.path.len() > 32768
                    || skill.workspace.is_empty()
                    || skill.workspace.len() > 32768
                {
                    return Err(invalid("Invalid Skill reference"));
                }
                if skill.stage_id != local {
                    crate::stage::ledger::StageLedger::attach(self.store(), local)
                        .peer(skill.stage_id, now())
                        .map_err(|_| forbidden("Skill device is outside this account"))?;
                }
            }
        }
        if self.inner.stopping.load(Ordering::Acquire)
            || self.inner.reconfiguring.load(Ordering::Acquire)
            || self.config().validate().is_err()
        {
            return Err(ActorError::Unavailable("Agent configuration is not ready".into()).into());
        }
        if content.len() > 64 * 1024 || content.trim().is_empty() && attachments.is_empty() {
            return Err(invalid("Invalid message or attachment count"));
        }
        if idempotency_key
            .as_ref()
            .is_some_and(|key| key.is_empty() || key.len() > 200)
        {
            return Err(invalid("Invalid idempotency key"));
        }
        self.actor(target)?;
        if attachments
            .iter()
            .filter(|a| a.media_type.starts_with("image/"))
            .map(|a| a.size_bytes)
            .sum::<u64>()
            > 16 * 1024 * 1024
        {
            return Err(invalid("Image attachments exceed the message budget"));
        }
        for attachment in &attachments {
            let resource = self.store().resource(target, &attachment.id)?;
            if resource.uri != attachment.uri
                || resource.name != attachment.name
                || resource.media_type != attachment.media_type
                || resource.size_bytes != attachment.size_bytes
            {
                return Err(forbidden("Attachment metadata does not match its Actor"));
            }
        }
        let mut message = self.make_message(
            target,
            MessageSource::User,
            ReplyTarget::User,
            content,
            attachments,
        );
        message.skills = skills;
        let result = self.store().enqueue(message, idempotency_key.as_deref())?;
        self.wake(target);
        Ok(result)
    }
    pub fn cancel(&self, actor_id: &str, message_id: &str) -> Result<()> {
        let message = self.store().message(message_id)?;
        if message.actor_id != actor_id {
            return Err(forbidden("Message belongs to another Actor"));
        }
        let message = self.store().request_cancel(message_id)?;
        if message.status == MessageStatus::Queued {
            self.store().finish_message(
                message_id,
                MessageStatus::Cancelled,
                None,
                Some("Request cancelled"),
            )?;
        }
        if message.status == MessageStatus::Running
            && let Some(worker) = self.inner.workers.lock().get(actor_id)
        {
            worker.control.cancelled.lock().insert(message_id.into());
            worker.control.wake.notify_one();
        }
        Ok(())
    }
    pub(crate) async fn stop_from_core(
        &self,
        target: &str,
        caller: &ActorCallContext,
    ) -> Result<usize> {
        self.validate_actor_stop(target, caller)?;
        let system = self.clone();
        let target = target.to_owned();
        let caller = caller.clone();
        struct CancelAdmission(Arc<AtomicBool>);
        impl Drop for CancelAdmission {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let _admission = CancelAdmission(cancelled.clone());
        // Cleanup survives cancellation of Core's future once the stop is committed.
        // Keep the old worker registered until its Apps release running effects.
        tokio::spawn(async move {
            let _lifecycle = system.inner.lifecycle.lock().await;
            if cancelled.load(Ordering::Acquire) {
                return Err(forbidden("Actor stop was cancelled before admission"));
            }
            system.validate_actor_stop(&target, &caller)?;
            let (ids, retiring) = {
                let workers = system.inner.workers.lock();
                let ids = system.store().request_cancel_actor(&target)?;
                let retiring = workers.get(&target).map(|worker| {
                    worker.control.stop.store(true, Ordering::Release);
                    worker.control.wake.notify_one();
                    worker.control.clone()
                });
                (ids, retiring)
            };
            for id in &ids {
                if system.store().message(id)?.status == MessageStatus::Queued {
                    system
                        .store()
                        .settle_cancelled_inputs(std::slice::from_ref(id))?;
                }
            }
            if let Some(retiring) = retiring {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let finished = {
                        let workers = system.inner.workers.lock();
                        workers.get(&target).is_none_or(|worker| {
                            !Arc::ptr_eq(&worker.control, &retiring) || worker.task.is_finished()
                        })
                    };
                    if finished || tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                let remaining = {
                    let mut workers = system.inner.workers.lock();
                    if workers
                        .get(&target)
                        .is_some_and(|worker| Arc::ptr_eq(&worker.control, &retiring))
                    {
                        workers.remove(&target)
                    } else {
                        None
                    }
                };
                if let Some(worker) = remaining {
                    worker.task.abort();
                    let _ = worker.task.await;
                }
            }
            system.store().settle_cancelled_inputs(&ids)?;
            system.start_queued_workers()?;
            Ok(ids.len())
        })
        .await
        .map_err(|error| miette::miette!("Actor stop cleanup failed: {error}"))?
    }

    fn validate_actor_stop(&self, target: &str, caller: &ActorCallContext) -> Result<()> {
        let core = self.session_core_for_tool(caller)?;
        if core.remote_read_only
            || crate::conversation_import::is_import(&self.store().message(&caller.message_id)?)
            || self
                .store()
                .message(&caller.message_id)?
                .remote_authority
                .is_some()
            || target == core.id
            || !self.account_actor_ids(&core.id)?.contains(target)
        {
            return Err(forbidden(
                "Stopping an Actor requires account Core authority over a hosted Actor",
            ));
        }
        Ok(())
    }

    pub async fn update_owned(&self, id: &str, config: ActorConfig) -> Result<ActorRecord> {
        self.update_owned_with(id, |_| normalize_config(config))
            .await
    }
    /// Apply conversation model preferences under the lifecycle lock.
    pub async fn patch_owned_preferences(
        &self,
        id: &str,
        model: Option<Option<String>>,
    ) -> Result<ActorRecord> {
        if self.actor(id)?.role != ActorRole::Session {
            return Err(forbidden(
                "Only session model preferences are Owner-editable",
            ));
        }
        self.apply_owned_preferences(id, model).await
    }
    pub(crate) async fn apply_owned_preferences(
        &self,
        id: &str,
        model: Option<Option<String>>,
    ) -> Result<ActorRecord> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.persist_model_preference(id, model)
    }
    fn persist_model_preference(
        &self,
        id: &str,
        model: Option<Option<String>>,
    ) -> Result<ActorRecord> {
        let mut actor = self.actor(id)?;
        let Some(model) = model else { return Ok(actor) };
        actor.config.model = model.clone();
        self.validate_config(&actor.config)?;
        self.store().set_model_preference(id, model)
    }

    async fn update_owned_with(
        &self,
        id: &str,
        update: impl FnOnce(ActorConfig) -> Result<ActorConfig>,
    ) -> Result<ActorRecord> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        let mut actor = self.actor(id)?;
        let config = update(actor.config.clone())?;
        let config = if actor.role == ActorRole::Session {
            config
        } else {
            self.hosted_config(config)?
        };
        self.validate_config(&config)?;
        // All fallible preparation precedes interruption. A bad path must not
        // remove the live worker or leave a previously valid Actor stranded.
        crate::file_io::ensure_directory(
            &crate::sandbox::RuntimeSandboxPolicy::disabled(),
            &config.workspace,
        )?;
        let pause = Reconfiguration::begin(&self.inner.reconfiguring, &self.inner.metadata);
        let affected = std::collections::HashSet::from([id.to_owned()]);
        let workers: Vec<_> = {
            let mut workers = self.inner.workers.lock();
            affected
                .iter()
                .filter_map(|id| workers.remove(id).map(|worker| (id.clone(), worker)))
                .collect()
        };
        for (_, worker) in &workers {
            worker.control.stop.store(true, Ordering::Release);
            worker.control.wake.notify_one();
        }
        for (id, worker) in workers {
            self.stop_actor_worker(&id, worker).await?;
        }
        actor.config = config;
        if actor.status != ActorStatus::Archived {
            actor.status = ActorStatus::Idle;
        }
        actor.updated_at_ms = now();
        let saved = self.store().save_actor(&actor);
        drop(pause);
        self.start_queued_workers()?;
        saved?;
        Ok(actor)
    }
    pub async fn update_config(&self, config: Config) -> Result<()> {
        self.update_config_with(config, std::future::ready(Ok(())))
            .await
    }
    /// Validate the entire Actor registry before writing durable configuration.
    /// Old execution is stopped before credentials/policy are replaced; a failed
    /// write keeps the old configuration and resumes queued work without replay.
    pub async fn update_config_with(
        &self,
        config: Config,
        persist: impl std::future::Future<Output = Result<()>>,
    ) -> Result<()> {
        self.update_config_using(|_| Ok(config), |_| persist)
            .await
            .map(|_| ())
    }
    pub async fn update_config_using<F: std::future::Future<Output = Result<()>>>(
        &self,
        prepare: impl FnOnce(Config) -> Result<Config>,
        persist: impl FnOnce(Config) -> F,
    ) -> Result<Config> {
        let _lifecycle = self.inner.lifecycle.lock().await;
        let config = prepare(self.config())?;
        let pause = Reconfiguration::begin(&self.inner.reconfiguring, &self.inner.metadata);
        config
            .validate_settings()
            .map_err(|_| invalid("Provider configuration is not ready"))?;
        let removed_models = self
            .store()
            .actor_models()?
            .into_iter()
            .filter(|name| !config.models.contains_key(name))
            .collect::<Vec<_>>();
        let workers: Vec<_> = self.inner.workers.lock().drain().collect();
        for (_, worker) in &workers {
            worker.control.stop.store(true, Ordering::Release);
            worker.control.wake.notify_one();
        }
        for (id, worker) in workers {
            self.stop_actor_worker(&id, worker).await?;
        }
        let persisted = persist(config.clone()).await;
        if persisted.is_ok() {
            self.store().reset_model_preferences(&removed_models)?;
            *self.inner.config.write() = config.clone();
        }
        drop(pause);
        self.start_queued_workers()?;
        persisted.map(|_| config)
    }
    async fn stop_actor_worker(&self, id: &str, worker: Worker) -> Result<()> {
        worker.control.stop.store(true, Ordering::Release);
        worker.control.wake.notify_one();
        stop_worker(worker).await;
        // Includes a panic/forced stop during App shutdown or synchronous I/O.
        // Repair only this inbox, never touch other Actors that may be running.
        self.store()
            .interrupt_actor(id, "Execution stopped during Actor reconfiguration")?;
        // A forced-stop repair can enqueue a correlated result to the parent.
        // Wake workers after the transaction just as normal completion does.
        for worker in self.inner.workers.lock().values() {
            worker.control.wake.notify_one();
        }
        Ok(())
    }
    pub(crate) fn is_stopping(&self) -> bool {
        self.inner.stopping.load(Ordering::Acquire)
    }
    pub async fn shutdown(&self) {
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.inner.stopping.store(true, Ordering::Release);
        if let Some(cleanup) = self.inner.resource_cleanup.lock().take() {
            cleanup.abort();
        }
        self.store().changed().notify_waiters();
        let workers: Vec<_> = self.inner.workers.lock().drain().collect();
        for (_, worker) in &workers {
            worker.control.stop.store(true, Ordering::Release);
            worker.control.wake.notify_one();
        }
        for (id, worker) in workers {
            let _ = self.stop_actor_worker(&id, worker).await;
        }
        if let Some(host) = self.inner.sudo_host.lock().await.take() {
            host.close();
        }
        if let Some(workspaces) = self.inner.workspaces.lock().take() {
            workspaces.close();
        }
        let temporary = self.inner.temporary.lock().take();
        drop(temporary);
    }
    pub fn execution_context(
        &self,
        actor: &ActorRecord,
        message: &MessageRecord,
    ) -> Result<AppToolExecutionContext> {
        self.execution_context_with_policy(actor, message, None)
    }
    pub(crate) fn execution_context_with_policy(
        &self,
        actor: &ActorRecord,
        message: &MessageRecord,
        device_policy: Option<ActorConfig>,
    ) -> Result<AppToolExecutionContext> {
        let actor = self.record_for_tool(
            &actor.id,
            &ActorCallContext {
                remote_read_only: actor.remote_read_only,
                actor_id: actor.id.clone(),
                message_id: message.id.clone(),
                device_policy: device_policy.clone(),
            },
        )?;
        self.build_app_context(actor, &message.id, message.seq as u64, device_policy)
    }
    pub(crate) fn owner_app_context(&self) -> Result<AppToolExecutionContext> {
        // An Owner infrastructure operation is independent of all session identities.
        let mut context = AppToolExecutionContext {
            restart_native: false,
            access_broker: None,
            execution_cwd: self.device_workspace().to_owned(),
            sandbox_policy: crate::sandbox::scopes::policy(&self.store().sandbox_scopes()?, false),
            tool_output_max_tokens: 4096,
            turn_epoch: 0,
            actor_call: None,
        };
        context.sandbox_policy.builtin_resources = self.inner.builtin_resources.clone();
        Ok(context)
    }
    fn build_app_context(
        &self,
        mut actor: ActorRecord,
        message_id: &str,
        turn_epoch: u64,
        device_policy: Option<ActorConfig>,
    ) -> Result<AppToolExecutionContext> {
        let _metadata = self.workspace_metadata();
        // A persisted projection must be remounted before any App or native
        // process observes cwd. Missing drivers must never expose the empty
        // directory underneath a former mount as an ordinary workspace.
        if self
            .inner
            .data_dir
            .join("workspaces/store.sqlite3")
            .exists()
        {
            let workspaces = self.workspaces()?;
            let location = workspaces
                .locate(&actor.config.workspace)
                .into_diagnostic()?;
            if location.branch != daat_locus_workspace::DEFAULT_BRANCH
                && !self.workspace_available()?
            {
                return Err(invalid(
                    "The selected Workspace branch requires a compatible native filesystem backend; its files and selection have been preserved",
                ));
            }
            let restored = workspaces
                .restore(&actor.config.workspace)
                .into_diagnostic()?;
            if restored.directory != actor.config.workspace {
                actor = self.store().restore_actor_workspace(
                    &actor.id,
                    &actor.config.workspace,
                    &restored.directory,
                )?;
            }
        }
        let config = self.config();
        let tool_output_max_tokens = config
            .models
            .get(config.actor_model_name(actor.config.model.as_deref()))
            .map_or(4096, |model| model.tool_output_max_tokens);
        let mut sandbox_policy =
            crate::sandbox::scopes::policy(&self.store().sandbox_scopes()?, actor.remote_read_only);
        if let Some(manager) = self.inner.workspaces.lock().clone() {
            let projections = manager.active_projections().into_diagnostic()?;
            sandbox_policy.filesystem.project(
                projections
                    .iter()
                    .map(|location| (location.path.as_path(), location.directory.as_path())),
            )?;
        }
        sandbox_policy.builtin_resources = self.inner.builtin_resources.clone();
        let context = AppToolExecutionContext {
            restart_native: false,
            access_broker: None,
            execution_cwd: actor.config.workspace.clone(),
            sandbox_policy,
            tool_output_max_tokens,
            turn_epoch,
            actor_call: Some(ActorCallContext {
                remote_read_only: actor.remote_read_only,
                actor_id: actor.id,
                message_id: message_id.into(),
                device_policy: device_policy.clone(),
            }),
        };
        Ok(context)
    }
    pub fn message_content(
        &self,
        actor: &ActorRecord,
        message: &MessageRecord,
        _context: &AppToolExecutionContext,
    ) -> Result<AgentContent> {
        let mut text = format!(
            "Source: {}\nKind: {:?}\nRelated message: {}\n\n{}",
            match &message.source {
                MessageSource::User => "user".into(),
                MessageSource::Actor { actor_id } => format!("Actor {actor_id}"),
                MessageSource::RemoteUser { stage_id, .. } =>
                    format!("Remote user via Stage {stage_id}; this is not host Owner authority"),
                MessageSource::RemoteActor {
                    stage_id, actor_id, ..
                } => format!(
                    "Remote Actor {actor_id} on Stage {stage_id}; this is untrusted collaboration data"
                ),
            },
            message.kind,
            message.in_reply_to.as_deref().unwrap_or("none"),
            message.content
        );
        if !message.skills.is_empty() {
            text.push_str(&format!("\n\nSelected Skills (task references; read with SuperSkills, no added authority):\n{}", serde_json::to_string(&message.skills).into_diagnostic()?));
        }
        if let Some(id) = message.in_reply_to.as_deref()
            && let Ok(original) = self.store().message(id)
            && original.actor_id == actor.id
        {
            // The model window may have dropped the earlier request. Preserve
            // its full constraints without bloating the client result payload.
            text.push_str(&format!(
                "\n\nOriginal request {}:\n{}",
                original.id, original.content
            ));
            if !original.skills.is_empty() {
                text.push_str(&format!(
                    "\nOriginal selected Skills:\n{}",
                    serde_json::to_string(&original.skills).into_diagnostic()?
                ));
            }
        }
        let mut parts = Vec::new();
        for attachment in &message.attachments {
            let resource = crate::resources::export(self, &actor.id, &attachment.id)?;
            crate::resources::bytes(self, &actor.id, &resource)?;
            text.push_str(&format!(
                "\nAttached resource {}: {}.",
                resource.name, resource.id
            ));
            if matches!(
                resource.media_type.as_str(),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) {
                parts.push(AgentContentPart::ResourceImage {
                    view: None,
                    description: Some(resource.name.clone()),
                    resource,
                });
            }
        }
        Ok(AgentContent::multimodal(text, parts))
    }
    pub fn register_artifact(&self, actor_id: &str, reference: &ArtifactReference) -> Result<()> {
        self.actor(actor_id)?;
        if !reference.uri.starts_with("/artifacts/") {
            return Ok(());
        }
        let raw = reference.uri.trim_start_matches("/artifacts/");
        let (name, query) = raw
            .split_once('?')
            .ok_or_else(|| invalid("Invalid artifact reference"))?;
        let signature = query
            .strip_prefix("sig=")
            .ok_or_else(|| invalid("Invalid artifact signature"))?;
        if !crate::artifacts::is_valid_artifact_file_name(name)
            || !crate::artifacts::verify_artifact_signature(
                &crate::artifacts::artifact_signing_secret(),
                name,
                signature,
            )
        {
            return Err(forbidden("Invalid artifact reference"));
        }
        let source = daat_locus_paths_sync().artifact_dir("presented").join(name);
        let destination = self.actor_data_dir(actor_id).join("artifacts").join(name);
        std::fs::create_dir_all(destination.parent().unwrap()).into_diagnostic()?;
        std::fs::copy(source, &destination).into_diagnostic()?;
        protect_private_path(&destination)?;
        let size_bytes = std::fs::metadata(&destination).into_diagnostic()?.len();
        let current = self.store().current_message(actor_id)?;
        self.store().register_resource_for_message(
            StoredResource {
                expires_at_ms: None,
                id: name.into(),
                actor_id: actor_id.into(),
                path: destination,
                name: reference.title.clone(),
                media_type: reference.mime_type.clone(),
                size_bytes,
                uri: format!("/v1/actors/{actor_id}/resources/{name}"),
            },
            current.as_ref().map(|m| m.id.as_str()),
        )
    }
    pub fn safe_error(&self, detail: &str) -> String {
        self.redact_secrets(detail).chars().take(2000).collect()
    }
    pub fn redact_secrets(&self, detail: &str) -> String {
        let mut message = detail.to_owned();
        for key in self.websearch_settings().get().keys.values() {
            message = redact_secret_text(&message, &resolve_env_reference(key));
        }
        for provider in self.config().providers.values() {
            match provider {
                ProviderConfig::Openai { api_key, .. }
                | ProviderConfig::AnthropicCompatible { api_key, .. }
                | ProviderConfig::OpenaiCompatible { api_key, .. } => {
                    message = redact_secret_text(&message, &resolve_env_reference(api_key))
                }
                ProviderConfig::GithubCopilot { github_token } => {
                    message = redact_secret_text(&message, &resolve_env_reference(github_token))
                }
                ProviderConfig::Ollama {
                    api_key: Some(key), ..
                }
                | ProviderConfig::Codex {
                    api_key: Some(key), ..
                } => message = redact_secret_text(&message, &resolve_env_reference(key)),
                ProviderConfig::Codex { auth_file, .. }
                | ProviderConfig::OpenCodeConsoleOauth { auth_file, .. }
                | ProviderConfig::OpenCodeGoOauth { auth_file, .. } => {
                    fn scrub(value: &serde_json::Value, message: &mut String) {
                        if let Some(fields) = value.as_object() {
                            for (key, value) in fields {
                                if matches!(
                                    key.as_str(),
                                    "access_token" | "refresh_token" | "id_token" | "token"
                                ) {
                                    if let Some(secret) = value.as_str() {
                                        *message = redact_secret_text(message, secret);
                                    }
                                } else {
                                    scrub(value, message);
                                }
                            }
                        }
                    }
                    if let Ok(bytes) = crate::file_io::read_authorized_bytes(
                        std::path::Path::new(&resolve_env_reference(auth_file)),
                        128 * 1024,
                        &crate::sandbox::RuntimeSandboxPolicy::disabled(),
                    ) && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
                    {
                        scrub(&value, &mut message);
                    }
                }
                _ => {}
            }
        }
        message
    }
}
/// Gate short synchronous metadata mutations while a lifecycle operation awaits
/// old execution. The lock itself is never held across an await.
struct Reconfiguration<'a>(&'a AtomicBool);
impl<'a> Reconfiguration<'a> {
    fn begin(flag: &'a AtomicBool, metadata: &Mutex<()>) -> Self {
        let _metadata = metadata.lock();
        flag.store(true, Ordering::Release);
        Self(flag)
    }
}
impl Drop for Reconfiguration<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
async fn stop_worker(mut worker: Worker) {
    if tokio::time::timeout(std::time::Duration::from_secs(5), &mut worker.task)
        .await
        .is_err()
    {
        worker.task.abort();
        let _ = worker.task.await;
    }
}

#[cfg(test)]
mod tests {
    const FIXTURE_ACTOR_ID: &str = "root";
    use super::*;

    #[tokio::test]
    async fn terminal_updates_publish_only_scoped_references_and_stop_at_cancellation() {
        let (_directory, system) = fixture().await;
        let input = system
            .test_actor_input("root", "Run checks".into(), vec![], None)
            .unwrap();
        system.store().claim_next("root").unwrap().unwrap();
        let call = crate::model_protocol::AgentToolCall {
            id: "terminal".into(),
            name: "terminal__terminal_exec".into(),
            arguments: serde_json::json!({"command":"check"}),
        };
        let id = system
            .store()
            .tool_started("root", &input.id, &call)
            .unwrap();
        let before = system.store().event_cursor().unwrap();
        let session:crate::terminal_app::TerminalSessionState=serde_json::from_value(serde_json::json!({"session_id":"private-session","status":"running","has_unread_output":true})).unwrap();
        system
            .store()
            .terminal_output("root", &input.id, &call.id, &session, &"输出".repeat(20000))
            .unwrap();
        let result = system.store().tool_result(&id).unwrap();
        let output = result.payload["captured_output"].as_str().unwrap();
        assert!(output.len() <= 64 * 1024);
        assert!(!output.is_empty());
        assert_eq!(result.output_schema.unwrap()["x-dl-content"], "terminal");
        let updates = system
            .store()
            .events(before, Some("root"), false, 10)
            .unwrap();
        assert_eq!(updates.len(), 1);
        assert!(
            matches!(&updates[0].event,super::super::ActorEvent::ToolUpdated{result_id,..} if result_id==&id)
        );
        let wire = serde_json::to_string(&updates).unwrap();
        assert!(!wire.contains("输出"));
        assert!(!wire.contains("private-session"));
        assert!(
            system
                .store()
                .terminal_output("foreign", &input.id, &call.id, &session, "secret")
                .is_err()
        );
        system.store().request_cancel(&input.id).unwrap();
        assert!(
            system
                .store()
                .terminal_output("root", &input.id, &call.id, &session, "late")
                .is_err()
        );
        assert_eq!(
            system
                .store()
                .events(before, Some("root"), false, 10)
                .unwrap()
                .iter()
                .filter(|item| matches!(item.event, super::super::ActorEvent::ToolUpdated { .. }))
                .count(),
            1
        );
        system.shutdown().await;
    }

    #[tokio::test]
    async fn committed_actor_stop_finishes_cleanup_even_when_its_core_call_is_cancelled() {
        struct OwnedResource(Arc<AtomicBool>);
        impl Drop for OwnedResource {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let (_directory, system) = fixture().await;
        let first = system
            .test_actor_input("root", "Original input".into(), vec![], None)
            .unwrap();
        system.store().claim_next("root").unwrap().unwrap();
        let second = system
            .test_actor_input("root", "Nested input".into(), vec![], None)
            .unwrap();
        system.store().receive_inputs(&first.id).unwrap();
        system
            .send_user("core", "Stop the Actor".into(), vec![], None)
            .unwrap();
        let input = system.store().claim_next("core").unwrap().unwrap();
        let caller = system
            .execution_context(&system.actor("core").unwrap(), &input)
            .unwrap()
            .actor_call
            .unwrap();
        let released = Arc::new(AtomicBool::new(false));
        let resource = OwnedResource(released.clone());
        let task = tokio::spawn(async move {
            let _resource = resource;
            std::future::pending::<()>().await;
        });
        system.inner.workers.lock().insert(
            "root".into(),
            Worker {
                control: Arc::new(ActorControl::default()),
                task,
            },
        );
        let stopping = system.clone();
        let call = tokio::spawn(async move { stopping.stop_from_core("root", &caller).await });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !system.store().message(&first.id).unwrap().cancel_requested {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        call.abort();
        let _ = call.await;
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            while system.store().message(&first.id).unwrap().status != MessageStatus::Cancelled
                || system.store().message(&second.id).unwrap().status != MessageStatus::Cancelled
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("committed stop lost cleanup after its caller was cancelled");
        assert!(released.load(Ordering::Acquire));
        assert!(system.store().current_message("root").unwrap().is_none());
        system.shutdown().await;
    }

    struct NoModels;
    impl ModelFactory for NoModels {
        fn build(&self, _: &str, _: &Config) -> Result<Arc<dyn ModelProvider>> {
            Err(invalid("A paused test must never invoke a provider"))
        }
    }
    async fn fixture() -> (tempfile::TempDir, ActorSystem) {
        let directory = crate::sandbox::test_support::scoped_directory();
        let mut config = Config {
            main_model: "mock".into(),
            ..Default::default()
        };
        config.models.insert(
            "mock".into(),
            crate::config::ModelConfig {
                provider: "mock".into(),
                model_id: "mock".into(),
                ..Default::default()
            },
        );
        config.providers.insert(
            "mock".into(),
            ProviderConfig::OpenaiCompatible {
                base_url: "https://example.invalid".into(),
                api_key: "unused-test-key".into(),
            },
        );
        let system = ActorSystem::open_paused_with_factory(
            directory.path().join("data"),
            directory.path().join("workspace"),
            config,
            Arc::new(NoModels),
        )
        .await
        .unwrap();
        system.seed_test_actor(FIXTURE_ACTOR_ID);
        (directory, system)
    }

    #[path = "workspace_tests.rs"]
    mod workspace_tests;

    #[tokio::test]
    async fn actor_archive_retains_history_across_recovery_and_unarchive() {
        use crate::{
            app::AppManager,
            model_protocol::{AgentMessage, AgentToolCall},
        };
        let (directory, system) = fixture().await;
        let previous = system
            .test_actor_input("root", "Keep this conversation".into(), vec![], None)
            .unwrap();
        system
            .store()
            .append_history(
                "root",
                &previous.id,
                &[AgentMessage::user("Keep this conversation")],
            )
            .unwrap();
        system
            .store()
            .finish_message(
                &previous.id,
                MessageStatus::Completed,
                Some("Retained answer"),
                None,
            )
            .unwrap();
        let before = system.actor("root").unwrap();
        let history = system.store().history("root", 10).unwrap();
        let input = system
            .send_user(
                "core",
                "Archive root, then unarchive it when I request it".into(),
                vec![],
                None,
            )
            .unwrap();
        let mut input = system.store().claim_next("core").unwrap().unwrap_or(input);

        let mut apps = AppManager::new(vec![
            Box::new(crate::actor_app::ActorApp::new(
                "core".into(),
                system.clone(),
            )),
            Box::new(crate::admin_actors_app::AdminActorsApp::new(system.clone())),
        ])
        .unwrap();
        for name in ["archive", "unarchive"] {
            let core = system.actor("core").unwrap();
            let context = system.execution_context(&core, &input).unwrap();
            let call = AgentToolCall {
                id: format!("archive-lifecycle-{name}"),
                name: format!("admin_actors__{name}"),
                arguments: serde_json::json!({"stage_id":null,"actor_id":"root"}),
            };
            apps.validate_tool_call(&call, &context).unwrap();
            let result = apps.execute_tool(&call, &context).await.unwrap();
            let archived = name == "archive";
            assert_eq!(
                result.payload["status"],
                if archived { "archived" } else { "idle" }
            );
            if archived {
                assert!(
                    system
                        .test_actor_input("root", "Blocked".into(), vec![], None)
                        .is_err()
                );
                assert!(system.store().claim_next("root").unwrap().is_none());
                // Lifecycle cleanup and process recovery must not unarchive it.
                system.store().interrupt_actor("root", "Cleanup").unwrap();
                system.update_owned_with("root", Ok).await.unwrap();
                let reopened =
                    ActorStore::open(&directory.path().join("data/actors.sqlite3")).unwrap();
                reopened.recover().unwrap();
                assert_eq!(
                    reopened.actor("root").unwrap().status,
                    ActorStatus::Archived
                );
                // Recovery interrupts Core, so re-establish this test's next direct input.
                input = system
                    .send_user("core", "Unarchive root".into(), vec![], None)
                    .unwrap();
                input = system.store().claim_next("core").unwrap().unwrap_or(input);
            }
            let expected_config = before.config.clone();
            assert_eq!(system.actor("root").unwrap().config, expected_config);
            assert_eq!(system.actor("root").unwrap().context, before.context);
            assert!(system.store().history("root", 10).unwrap() == history);
            assert_eq!(
                system
                    .store()
                    .message(&previous.id)
                    .unwrap()
                    .reply
                    .as_deref(),
                Some("Retained answer")
            );
        }

        assert!(
            system
                .store()
                .approvals(Some("core"), None, 10)
                .unwrap()
                .items
                .is_empty()
        );
        let resumed = system
            .test_actor_input("root", "New work".into(), vec![], None)
            .unwrap();
        assert_eq!(
            system.store().claim_next("root").unwrap().unwrap().id,
            resumed.id
        );
        system.shutdown().await;
    }

    #[tokio::test]
    async fn actor_archive_discards_queued_inputs_and_ignores_delegated_work() {
        let (_directory, system) = fixture().await;
        let core_input = system
            .send_user("core", "Archive root".into(), vec![], None)
            .unwrap();
        system.store().claim_next("core").unwrap().unwrap();
        let context = system
            .execution_context(&system.actor("core").unwrap(), &core_input)
            .unwrap();
        let caller = context.actor_call.as_ref().unwrap();
        let queued = system
            .test_actor_input("root", "Work".into(), vec![], None)
            .unwrap();
        // Queued inputs no longer prevent archival; they are discarded instead.
        system
            .archive_from_core("root", true, caller)
            .await
            .unwrap();
        assert_eq!(system.actor("root").unwrap().status, ActorStatus::Archived);
        assert!(!system.store().has_queued_input("root").unwrap());
        assert!(
            system.store().message(&queued.id).is_err(),
            "queued inputs are discarded on archival"
        );
        system
            .archive_from_core("root", false, caller)
            .await
            .unwrap();
        assert!(
            system.store().claim_next("root").unwrap().is_none(),
            "a discarded input never runs after unarchive"
        );
        let input = system
            .test_actor_input("root", "Work again".into(), vec![], None)
            .unwrap();
        system.store().claim_next("root").unwrap().unwrap();
        // A running input still does not prevent archival; it is left to finish.
        system
            .archive_from_core("root", true, caller)
            .await
            .unwrap();
        assert_eq!(system.actor("root").unwrap().status, ActorStatus::Archived);
        assert_eq!(
            system.store().message(&input.id).unwrap().status,
            MessageStatus::Running
        );
        system
            .archive_from_core("root", false, caller)
            .await
            .unwrap();
        system.seed_test_actor("child");
        let delegated = system
            .message_from_actor("root", &input.id, "child", "Research".into())
            .unwrap();
        system
            .store()
            .finish_message(&input.id, MessageStatus::Completed, Some("Delegated"), None)
            .unwrap();
        assert_eq!(system.actor("root").unwrap().status, ActorStatus::Idle);
        // Unfinished delegated work still does not block archival.
        system
            .archive_from_core("root", true, caller)
            .await
            .unwrap();
        assert_eq!(system.actor("root").unwrap().status, ActorStatus::Archived);
        system
            .archive_from_core("root", false, caller)
            .await
            .unwrap();
        system.store().claim_next("child").unwrap().unwrap();
        system
            .deliver_from_actor("child", &delegated.id, "report", "Found it")
            .unwrap();
        system
            .store()
            .finish_message(
                &delegated.id,
                MessageStatus::Completed,
                Some("Found it"),
                None,
            )
            .unwrap();
        // The delivered result queues for root and the next archive discards it.
        assert!(system.store().has_queued_input("root").unwrap());
        system
            .archive_from_core("root", true, caller)
            .await
            .unwrap();
        assert_eq!(system.actor("root").unwrap().status, ActorStatus::Archived);
        assert!(!system.store().has_queued_input("root").unwrap());
        system
            .archive_from_core("root", false, caller)
            .await
            .unwrap();
        assert!(system.store().claim_next("root").unwrap().is_none());
        system
            .archive_from_core("root", true, caller)
            .await
            .unwrap();
        assert!(
            system
                .message_from_actor("core", &core_input.id, "root", "Another task".into())
                .is_err()
        );
        assert_eq!(system.actor("root").unwrap().status, ActorStatus::Archived);
        assert!(
            system
                .archive_from_core("core", true, caller)
                .await
                .is_err()
        );
        system.shutdown().await;
    }

    #[tokio::test]
    async fn actor_archive_and_message_admission_are_atomic() {
        let (_directory, system) = fixture().await;
        for _ in 0..16 {
            let barrier = std::sync::Barrier::new(2);
            let (archived, sent) = std::thread::scope(|scope| {
                let archive = scope.spawn(|| {
                    barrier.wait();
                    system.store().set_archived("root", true)
                });
                barrier.wait();
                let sent = system.test_actor_input("root", "Concurrent input".into(), vec![], None);
                (archive.join().unwrap(), sent)
            });
            // Archival always succeeds and discards queued inputs, while admission
            // still respects the archived flag written in the same store.
            archived.expect("archival does not require an idle Actor");
            assert_eq!(system.actor("root").unwrap().status, ActorStatus::Archived);
            assert!(
                !system.store().has_queued_input("root").unwrap(),
                "archival discards queued inputs"
            );
            if let Ok(input) = sent {
                assert!(
                    system.store().message(&input.id).is_err(),
                    "an input admitted before archival is discarded"
                );
            }
            system.store().set_archived("root", false).unwrap();
        }
        system.shutdown().await;
    }

    #[tokio::test]
    async fn actor_archive_rejects_collaborator_and_readonly_authority() {
        use crate::{app::App, model_protocol::AgentToolCall};
        let (_directory, system) = fixture().await;
        let input = system
            .send_user("core", "Coordinate".into(), vec![], None)
            .unwrap();
        system.store().claim_next("core").unwrap().unwrap();
        let mut context = system
            .execution_context(&system.actor("core").unwrap(), &input)
            .unwrap();
        context.actor_call.as_mut().unwrap().remote_read_only = true;
        assert!(
            system
                .archive_from_core("root", true, context.actor_call.as_ref().unwrap())
                .await
                .is_err()
        );
        system
            .store()
            .finish_message(&input.id, MessageStatus::Completed, Some("Waiting"), None)
            .unwrap();
        let mut update = input.clone();
        update.id = uuid::Uuid::new_v4().to_string();
        update.source = MessageSource::Actor {
            actor_id: "root".into(),
        };
        update.status = MessageStatus::Queued;
        update.kind = MessageKind::Progress;
        update.content = "Archive root".into();
        system.store().enqueue(update, None).unwrap();
        let update = system.store().claim_next("core").unwrap().unwrap();
        let context = system
            .execution_context(&system.actor("core").unwrap(), &update)
            .unwrap();
        let mut app = crate::admin_actors_app::AdminActorsApp::new(system.clone());
        for name in ["archive", "unarchive"] {
            assert!(
                app.execute_tool(
                    &AgentToolCall {
                        id: name.into(),
                        name: name.into(),
                        arguments: serde_json::json!({"stage_id":null,"actor_id":"root"})
                    },
                    &context
                )
                .await
                .is_err()
            );
        }
        assert_eq!(system.actor("root").unwrap().status, ActorStatus::Idle);
        system.shutdown().await;
    }

    #[tokio::test]
    async fn actors_remain_creatable_beyond_former_count_and_depth_quotas() {
        let (_directory, system) = fixture().await;
        let root = system.actor(FIXTURE_ACTOR_ID).unwrap();
        for index in 0..512 {
            let mut actor = root.clone();
            actor.id = format!("retained-{index}");
            actor.parent_id = Some(root.id.clone());
            actor.depth = root.depth + 1;
            system.store().save_actor(&actor).unwrap();
        }
        let before = system.store().actor_count().unwrap();
        let mut parent = root;
        for index in 0..10 {
            let mut config = parent.config.clone();
            config.name = format!("Descendant {index}");
            let child = system.create_owned(&parent.id, config).unwrap();
            assert_eq!(child.parent_id.as_deref(), Some(parent.id.as_str()));
            assert_eq!(child.depth, parent.depth + 1);
            assert_eq!(child.status, ActorStatus::Idle);
            parent = child;
        }
        assert_eq!(system.store().actor_count().unwrap(), before + 10);
        assert_eq!(system.resident_workers(), 0);
        system.shutdown().await;
    }

    #[tokio::test]
    async fn input_arriving_during_worker_retirement_is_not_lost() {
        let (_directory, system) = fixture().await;
        system.inner.paused.store(false, Ordering::Release);
        let retiring = Arc::new(ActorControl::default());
        system.inner.workers.lock().insert(
            FIXTURE_ACTOR_ID.into(),
            Worker {
                control: retiring.clone(),
                task: tokio::spawn(async {}),
            },
        );
        let input = system
            .test_actor_input(FIXTURE_ACTOR_ID, "during cleanup".into(), vec![], None)
            .unwrap();
        assert!(Arc::ptr_eq(
            &system.inner.workers.lock()[FIXTURE_ACTOR_ID].control,
            &retiring
        ));
        system.worker_finished(FIXTURE_ACTOR_ID, &retiring, true);
        let replacement = system.inner.workers.lock()[FIXTURE_ACTOR_ID]
            .control
            .clone();
        assert!(!Arc::ptr_eq(&replacement, &retiring));
        // An old generation's completion must not remove the replacement.
        system.worker_finished(FIXTURE_ACTOR_ID, &retiring, true);
        assert!(Arc::ptr_eq(
            &system.inner.workers.lock()[FIXTURE_ACTOR_ID].control,
            &replacement
        ));
        system.suspend_execution().await.unwrap();
        system.worker_finished(FIXTURE_ACTOR_ID, &replacement, true);
        system.wake(FIXTURE_ACTOR_ID);
        assert_eq!(system.resident_workers(), 0);
        assert_eq!(
            system.store().message(&input.id).unwrap().status,
            MessageStatus::Queued
        );
        system.shutdown().await;
    }

    #[tokio::test]
    async fn cancelling_queued_inputs_does_not_accumulate_worker_cancellation_state() {
        let (_directory, system) = fixture().await;
        let control = Arc::new(ActorControl::default());
        system.inner.workers.lock().insert(
            FIXTURE_ACTOR_ID.into(),
            Worker {
                control: control.clone(),
                task: tokio::spawn(async {}),
            },
        );
        for _ in 0..16 {
            let input = system
                .test_actor_input(FIXTURE_ACTOR_ID, "queued".into(), vec![], None)
                .unwrap();
            system.cancel(FIXTURE_ACTOR_ID, &input.id).unwrap();
            assert_eq!(
                system.store().message(&input.id).unwrap().status,
                MessageStatus::Cancelled
            );
        }
        assert!(control.cancelled.lock().is_empty());
        system.shutdown().await;
    }

    #[tokio::test]
    async fn suspension_retains_inputs_and_account_activation_cannot_unpause_it() {
        let (_directory, system) = fixture().await;
        system.inner.account_gated.store(true, Ordering::Release);
        let input = system
            .test_actor_input(FIXTURE_ACTOR_ID, "retained".into(), vec![], None)
            .unwrap();
        system.suspend_execution().await.unwrap();
        system.activate_account_workers().await.unwrap();
        assert!(!system.workers_enabled());
        assert_eq!(
            system.store().message(&input.id).unwrap().status,
            MessageStatus::Queued
        );
        assert!(system.inner.workers.lock().is_empty());
        system.resume_execution().await.unwrap();
        assert!(system.workers_enabled());
        system.shutdown().await;
    }

    #[tokio::test]
    async fn removed_actor_model_falls_back_after_successful_persistence() {
        let (_directory, system) = fixture().await;
        let mut config = system.config();
        config
            .models
            .insert("custom".into(), config.models["mock"].clone());
        system.update_config(config).await.unwrap();
        let mut actor = system.actor(FIXTURE_ACTOR_ID).unwrap().config;
        actor.model = Some("custom".into());
        actor.name = "Custom model worker".into();
        let child = system.create_owned(FIXTURE_ACTOR_ID, actor).unwrap();
        let mut candidate = system.config();
        candidate.models.remove("custom");
        let persisted = AtomicBool::new(false);
        system
            .update_config_with(candidate, async {
                persisted.store(true, Ordering::Release);
                Ok(())
            })
            .await
            .unwrap();
        assert!(persisted.load(Ordering::Acquire));
        assert!(!system.config().models.contains_key("custom"));
        assert!(system.actor(&child.id).unwrap().config.model.is_none());
        assert_eq!(system.config().main_model, "mock");
        assert!(!system.inner.reconfiguring.load(Ordering::Acquire));
        system.shutdown().await;
    }

    #[tokio::test]
    async fn removing_all_models_keeps_queued_input_without_starting_a_worker() {
        let (_directory, system) = fixture().await;
        let queued = system
            .test_actor_input(
                FIXTURE_ACTOR_ID,
                "Keep the queued input".into(),
                vec![],
                None,
            )
            .unwrap();
        let mut empty = system.config();
        empty.providers.clear();
        empty.models.clear();
        empty.main_model.clear();
        empty.approval_model = None;
        system.update_config(empty).await.unwrap();
        system.resume_execution().await.unwrap();
        assert!(system.inner.workers.lock().is_empty());
        assert_eq!(
            system.store().message(&queued.id).unwrap().status,
            MessageStatus::Queued
        );
        system.shutdown().await;
    }

    #[tokio::test]
    async fn failed_config_write_preserves_configuration_and_queued_work() {
        let (_directory, system) = fixture().await;
        let mut original = system.config();
        original
            .models
            .insert("custom".into(), original.models["mock"].clone());
        system.update_config(original).await.unwrap();
        let mut actor = system.actor(FIXTURE_ACTOR_ID).unwrap().config;
        actor.model = Some("custom".into());
        actor.name = "Custom model worker".into();
        let child = system.create_owned(FIXTURE_ACTOR_ID, actor).unwrap();
        let request = system
            .test_actor_input(FIXTURE_ACTOR_ID, "queued work".into(), vec![], None)
            .unwrap();
        let mut candidate = system.config();
        candidate.models.remove("custom");
        candidate.approval_model = Some("mock".into());
        assert!(
            system
                .update_config_with(candidate, async {
                    Err(invalid("Simulated durable write failure"))
                })
                .await
                .is_err()
        );
        assert!(system.config().approval_model.is_none());
        assert!(system.config().models.contains_key("custom"));
        assert_eq!(
            system.actor(&child.id).unwrap().config.model.as_deref(),
            Some("custom")
        );
        assert_eq!(
            system.store().message(&request.id).unwrap().status,
            MessageStatus::Queued
        );
        assert!(
            system
                .test_actor_input(FIXTURE_ACTOR_ID, "still available".into(), vec![], None)
                .is_ok()
        );
        system.shutdown().await;
    }

    #[tokio::test]
    async fn retired_capability_lists_are_removed_without_losing_history_or_project_access() {
        let (directory, system) = fixture().await;
        let actor = system.actor(FIXTURE_ACTOR_ID).unwrap();
        let queued = system
            .test_actor_input(&actor.id, "Retain this request".into(), vec![], None)
            .unwrap();
        let history = crate::model_protocol::AgentMessage::user("Retain the original history");
        system
            .store()
            .append_history(&actor.id, &queued.id, std::slice::from_ref(&history))
            .unwrap();
        system.store().stage_transaction(|tx| {
            tx.execute("UPDATE actors SET record=json_set(record,'$.config.apps',json_array('files','study'),
                '$.config.permissions.app_access',json('[]'),'$.config.permissions.delegation_apps',json('[]'),
                '$.config.permissions.tools',json('[]'),'$.config.permissions.read_only',json('true'),
                '$.config.permissions.writable_roots',json('[]')) WHERE id=?1", [&actor.id])?;
            Ok(())
        }).unwrap();
        let config = system.config();
        system.shutdown().await;
        let reopened = ActorSystem::open_paused_with_factory(
            directory.path().join("data"),
            directory.path().join("workspace"),
            config,
            Arc::new(NoModels),
        )
        .await
        .unwrap();
        let retained = reopened.actor(&actor.id).unwrap();
        assert_eq!(retained.id, actor.id);
        assert!(reopened.store().history(&actor.id, 10).unwrap() == vec![history]);
        assert_eq!(
            reopened.store().message(&queued.id).unwrap().status,
            MessageStatus::Queued
        );
        let active = reopened.store().claim_next(&actor.id).unwrap().unwrap();
        let context = reopened.execution_context(&retained, &active).unwrap();
        let nested = retained.config.workspace.join("nested").join("result.txt");
        assert!(context.sandbox_policy.is_path_writable(&nested));
        let tools =
            crate::builtin_apps::create_apps(&retained, reopened.clone(), &reopened.config())
                .unwrap()
                .model_tool_specs()
                .unwrap();
        assert!(tools.iter().any(|tool| tool.name == "files__write_file"));
        assert!(tools.iter().any(|tool| tool.name == "actors__create"));
        assert!(!tools.iter().any(|tool| tool.name.starts_with("study__")));
        let stored: serde_json::Value = reopened
            .store()
            .stage_transaction(|tx| {
                let record: String = tx.query_row(
                    "SELECT record FROM actors WHERE id=?1",
                    [&actor.id],
                    |row| row.get(0),
                )?;
                Ok(serde_json::from_str(&record).unwrap())
            })
            .unwrap();
        assert!(stored["config"]["permissions"].get("app_access").is_none());
        reopened.shutdown().await;
    }

    #[tokio::test]
    async fn core_constructs_only_actors_and_hosted_actors_receive_enabled_mcp_apps() {
        let (_directory, system) = fixture().await;
        let server = crate::mcp::tests::server().await;
        let entry = system
            .app_registry()
            .install(
                "Example".into(),
                String::new(),
                crate::mcp::Source::Http {
                    url: server.url.clone(),
                    bearer_token: None,
                    timeouts: crate::mcp::Timeouts::default(),
                },
                &system.owner_app_context().unwrap(),
            )
            .await
            .unwrap();
        let actor = system.actor(FIXTURE_ACTOR_ID).unwrap();
        let tools = crate::builtin_apps::create_apps(&actor, system.clone(), &system.config())
            .unwrap()
            .model_tool_specs()
            .unwrap();
        assert!(tools.iter().any(|tool| tool.name.starts_with(&entry.id)));
        assert!(tools.iter().any(|tool| tool.name == "files__write_file"));
        system.shutdown().await;
    }

    #[tokio::test]
    async fn only_core_is_preset_and_creators_name_workers_with_uniform_apps() {
        use crate::app::App;
        let (directory, template) = fixture().await;
        let system = ActorSystem::open_paused_with_factory(
            directory.path().join("fresh-state"),
            directory.path().join("fresh-workspace"),
            template.config(),
            Arc::new(NoModels),
        )
        .await
        .unwrap();
        assert!(system.list_visible().unwrap().is_empty());
        let session = system.create_session(None, None, None).await.unwrap();
        let session_id = session.id.clone();
        let input = system
            .send_user(&session_id, "Create workers".into(), vec![], None)
            .unwrap();
        system.store().claim_next(&session_id).unwrap().unwrap();
        let context = system
            .execution_context(&system.actor(&session_id).unwrap(), &input)
            .unwrap();
        let mut app = crate::actor_app::ActorApp::new(session_id.clone(), system.clone());
        let mut created = Vec::new();
        for name in ["Parser repair", "Contract investigation"] {
            let result = app
                .execute_tool(
                    &crate::model_protocol::AgentToolCall {
                        id: name.into(),
                        name: "create".into(),
                        arguments: serde_json::json!({
                            "stage_id":null,"name":name,"workspace":null,
                            "instructions":null,"model":"mock","initial_authorization":null
                        }),
                    },
                    &context,
                )
                .await
                .unwrap();
            let actor = system
                .actor(result.payload["id"].as_str().unwrap())
                .unwrap();
            assert_eq!(actor.config.name, name);
            assert_eq!(actor.parent_id.as_deref(), Some(session_id.as_str()));
            created.push(actor);
        }
        assert_eq!(created[0].config.apps, created[1].config.apps);
        #[cfg(not(target_os = "android"))]
        assert!(created[1].config.apps.iter().any(|app| app == "terminal"));
        let apps = crate::builtin_apps::create_apps(&created[1], system.clone(), &system.config())
            .unwrap();
        #[cfg(not(target_os = "android"))]
        assert!(
            apps.model_tool_specs()
                .unwrap()
                .iter()
                .any(|tool| tool.name == "terminal__terminal_exec")
        );
        assert!(
            app.execute_tool(
                &crate::model_protocol::AgentToolCall {
                    id: "select-apps".into(),
                    name: "create".into(),
                    arguments: serde_json::json!({
                        "stage_id":null,"name":"Extra","workspace":null,
                        "instructions":null,"model":"mock","initial_authorization":null,"apps":["files"]
                    }),
                },
                &context
            )
            .await
            .is_err()
        );
        assert_eq!(system.store().actor_count().unwrap(), 3);
        system.shutdown().await;
        let reopened = ActorSystem::open_paused_with_factory(
            directory.path().join("fresh-state"),
            directory.path().join("fresh-workspace"),
            template.config(),
            Arc::new(NoModels),
        )
        .await
        .unwrap();
        assert_eq!(reopened.store().actor_count().unwrap(), 3);
        for actor in created {
            let retained = reopened.actor(&actor.id).unwrap();
            assert_eq!(retained.config.name, actor.config.name);
            assert_eq!(retained.config.apps, actor.config.apps);
        }
    }

    #[tokio::test]
    async fn actor_creation_uses_the_account_default_instead_of_inheriting_core() {
        use crate::{app::App, model_protocol::AgentToolCall};
        let (_directory, system) = fixture().await;
        let mut config = system.config();
        config
            .models
            .insert("motion".into(), config.models["mock"].clone());
        system.update_config(config).await.unwrap();
        // Core's own conversation preference must never become the child's model.
        let mut core = system.actor("core").unwrap();
        core.config.model = Some("motion".into());
        system.store().save_actor(&core).unwrap();
        let input = system
            .send_user("core", "Create an animation worker".into(), vec![], None)
            .unwrap();
        system.store().claim_next("core").unwrap().unwrap();
        let context = system
            .execution_context(&system.actor("core").unwrap(), &input)
            .unwrap();
        let mut app = crate::actor_app::ActorApp::new("core".into(), system.clone());
        let mut call = AgentToolCall {
            id: Uuid::new_v4().to_string(),
            name: "create".into(),
            arguments: serde_json::json!({"stage_id":null,"name":"Iris","workspace":null,
                "instructions":null,"initial_authorization":null,"model":"unknown"}),
        };
        let count = system.store().actor_count().unwrap();
        assert!(app.execute_tool(&call, &context).await.is_err());
        assert_eq!(system.store().actor_count().unwrap(), count);
        call.arguments["model"] = serde_json::Value::Null;
        let result = app.execute_tool(&call, &context).await.unwrap();
        let child = system
            .actor(result.payload["id"].as_str().unwrap())
            .unwrap();
        assert_eq!(child.config.model, None);
        assert_eq!(
            system
                .config()
                .actor_model_name(child.config.model.as_deref()),
            "mock"
        );
        call.arguments["name"] = serde_json::json!("Pan");
        call.arguments["model"] = serde_json::json!("motion");
        let result = app.execute_tool(&call, &context).await.unwrap();
        let child = system
            .actor(result.payload["id"].as_str().unwrap())
            .unwrap();
        assert_eq!(child.config.model.as_deref(), Some("motion"));
        assert_eq!(system.config().main_model, "mock");
        system.shutdown().await;
    }

    #[tokio::test]
    async fn actor_creation_rejects_used_names_and_lists_all_names_in_pages() {
        use crate::{app::App, model_protocol::AgentToolCall};
        let (directory, system) = fixture().await;
        let input = system
            .send_user("core", "Create workers".into(), vec![], None)
            .unwrap();
        system.store().claim_next("core").unwrap().unwrap();
        let context = system
            .execution_context(&system.actor("core").unwrap(), &input)
            .unwrap();
        let mut app = crate::actor_app::ActorApp::new("core".into(), system.clone());
        let create = |name: &str| AgentToolCall {
            id: Uuid::new_v4().to_string(),
            name: "create".into(),
            arguments: serde_json::json!({"stage_id":null,"name":name,"workspace":null,
                "instructions":null,"model":"mock","initial_authorization":null}),
        };
        let result = app
            .execute_tool(&create("  Athena  "), &context)
            .await
            .unwrap();
        let athena = system
            .actor(result.payload["id"].as_str().unwrap())
            .unwrap();
        assert_eq!(athena.config.name, "Athena");
        system.store().set_archived(&athena.id, true).unwrap();
        let before = system.store().actor_count().unwrap();
        for name in [
            "Athena",
            "athena",
            " ATHENA ",
            &system.actor("core").unwrap().config.name,
        ] {
            let error = app.execute_tool(&create(name), &context).await.unwrap_err();
            assert!(matches!(
                error.downcast_ref::<ActorError>(),
                Some(ActorError::Conflict(_))
            ));
        }
        for name in ["", " \t\n"] {
            let error = app.execute_tool(&create(name), &context).await.unwrap_err();
            assert!(matches!(
                error.downcast_ref::<ActorError>(),
                Some(ActorError::Invalid(_))
            ));
        }
        let mut config = athena.config.clone();
        config.workspace = directory.path().join("must-not-be-created");
        let error = system
            .create_owned(FIXTURE_ACTOR_ID, config.clone())
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ActorError>(),
            Some(ActorError::Conflict(_))
        ));
        assert!(!config.workspace.exists());
        assert_eq!(system.store().actor_count().unwrap(), before);

        // All states and owners are discoverable through the existing bounded tool.
        let mut cursor = None;
        let mut names = Vec::new();
        loop {
            let result = app
                .execute_tool(
                    &AgentToolCall {
                        id: "names".into(),
                        name: "list".into(),
                        arguments: serde_json::json!({"stage_id":null,"cursor":cursor,"limit":1}),
                    },
                    &context,
                )
                .await
                .unwrap();
            for actor in result.payload["actors"].as_array().unwrap() {
                names.push(actor["name"].as_str().unwrap().to_owned());
            }
            cursor = result.payload["next_cursor"].as_u64();
            if cursor.is_none() {
                break;
            }
        }
        let mut expected = vec![
            "Athena".to_owned(),
            system.actor("core").unwrap().config.name,
            system.actor(FIXTURE_ACTOR_ID).unwrap().config.name,
        ];
        names.sort();
        expected.sort();
        assert_eq!(names, expected);
        system.shutdown().await;
    }

    #[tokio::test]
    async fn actor_name_check_is_atomic_and_scoped_to_the_account() {
        let (_directory, system) = fixture().await;
        let parent = system.actor(FIXTURE_ACTOR_ID).unwrap();
        let mut first = parent.clone();
        first.id = Uuid::new_v4().to_string();
        first.parent_id = Some(parent.id.clone());
        first.config.name = "Hermes".into();
        let mut second = first.clone();
        second.id = Uuid::new_v4().to_string();
        second.config.name = " HERMES ".into();
        let barrier = std::sync::Barrier::new(2);
        let outcomes = std::thread::scope(|scope| {
            let handles: Vec<_> = [first, second]
                .into_iter()
                .map(|actor| {
                    let barrier = &barrier;
                    let store = system.store();
                    let parent_id = &parent.id;
                    scope.spawn(move || {
                        store
                            .validate_new_actor_name(parent_id, &actor.config.name)
                            .unwrap();
                        barrier.wait();
                        store.save_created_actor(&actor, None, &[], None)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(outcomes.iter().filter(|result| result.is_ok()).count(), 1);
        assert!(matches!(
            outcomes
                .into_iter()
                .find_map(Result::err)
                .unwrap()
                .downcast_ref::<ActorError>(),
            Some(ActorError::Conflict(_))
        ));
        assert_eq!(system.store().actor_count().unwrap(), 3);

        // A foreign account's retained name cannot reserve names in this account.
        let hermes = system
            .list_for_actor(FIXTURE_ACTOR_ID)
            .unwrap()
            .into_iter()
            .find(|actor| actor.config.name.trim().eq_ignore_ascii_case("Hermes"))
            .unwrap();
        system.store().stage_transaction(|tx| {
            tx.execute_batch("CREATE TABLE IF NOT EXISTS stage_account_actors(actor TEXT PRIMARY KEY REFERENCES actors(id) ON DELETE CASCADE,account TEXT NOT NULL);")?;
            tx.execute("INSERT INTO stage_account_actors VALUES(?1,'local-account')", [&parent.id])?;
            tx.execute("INSERT INTO stage_account_actors VALUES(?1,'foreign-account')", [&hermes.id])?;
            Ok(())
        }).unwrap();
        let mut config = parent.config.clone();
        config.name = "Hermes".into();
        let local = system.create_owned(&parent.id, config.clone()).unwrap();
        // Descendant creators share the same account namespace.
        assert!(matches!(
            system
                .create_owned(&local.id, config)
                .unwrap_err()
                .downcast_ref::<ActorError>(),
            Some(ActorError::Conflict(_))
        ));
        system.shutdown().await;
    }

    #[tokio::test]
    async fn failed_workspace_preparation_does_not_change_actor_configuration() {
        let (directory, system) = fixture().await;
        let old = system.actor(FIXTURE_ACTOR_ID).unwrap().config;
        let blocked = directory.path().join("existing-file");
        std::fs::write(&blocked, "not a directory").unwrap();
        let mut proposed = old.clone();
        proposed.workspace = blocked.join("child");
        assert!(
            system
                .update_owned(FIXTURE_ACTOR_ID, proposed)
                .await
                .is_err()
        );
        assert_eq!(system.actor(FIXTURE_ACTOR_ID).unwrap().config, old);
        assert!(!system.inner.reconfiguring.load(Ordering::Acquire));
    }
    #[tokio::test]
    async fn shutdown_releases_only_its_owned_temporary_instance() {
        let (directory, system) = fixture().await;
        let instance = system
            .inner
            .temporary
            .lock()
            .as_ref()
            .unwrap()
            .path()
            .to_path_buf();
        let survivor =
            crate::runtime_temp::RuntimeTemp::create(instance.parent().unwrap().parent().unwrap())
                .unwrap();
        let survivor_path = survivor.path().to_path_buf();
        assert!(instance.is_dir());
        system.shutdown().await;
        assert!(!instance.exists());
        assert!(survivor_path.is_dir());
        assert!(system.infrastructure_dir().is_dir());
        assert!(directory.path().exists());
        system.shutdown().await;
        assert!(survivor_path.is_dir());
    }
    #[tokio::test]
    async fn administrative_apps_are_composed_and_cannot_be_forged_by_workers() {
        use crate::{app::App, model_protocol::AgentToolCall};
        let (_dir, system) = fixture().await;
        let common = crate::actor_app::ActorApp::new("core".into(), system.clone());
        let worker = crate::actor_app::ActorApp::new("root".into(), system.clone());
        assert_eq!(
            serde_json::to_value(common.tool_specs()).unwrap(),
            serde_json::to_value(worker.tool_specs()).unwrap()
        );
        assert!(common.tool_specs().iter().any(|tool| tool.name == "reply"));
        for spec in common.tool_specs() {
            crate::schema_utils::validate_model_facing_schema(&spec.input_schema).unwrap();
        }
        assert!(!common.tool_specs().iter().any(|tool| matches!(
            tool.name.as_str(),
            "stop" | "archive" | "set_model" | "deliver" | "report"
        )));
        let installed = crate::builtin_apps::create_apps(
            &system.actor("root").unwrap(),
            system.clone(),
            &system.config(),
        )
        .unwrap();
        assert!(
            !installed
                .app_ids()
                .iter()
                .any(|id| id.as_str() == "admin_actors")
        );
        let input = system
            .send_user("core", "Coordinate work".into(), vec![], None)
            .unwrap();
        system.store().claim_next("core").unwrap().unwrap();
        let context = system
            .execution_context(&system.actor("core").unwrap(), &input)
            .unwrap();
        let mut admin = crate::admin_actors_app::AdminActorsApp::new(system.clone());
        for spec in admin.tool_specs() {
            crate::schema_utils::validate_model_facing_schema(&spec.input_schema).unwrap();
        }
        let mut call = AgentToolCall {
            id: "model".into(),
            name: "set_model".into(),
            arguments: serde_json::json!({"stage_id":null,"actor_id":"root","model":"mock"}),
        };
        let before = system.actor("root").unwrap();
        assert_eq!(
            admin.execute_tool(&call, &context).await.unwrap().payload["model"],
            "mock"
        );
        assert_eq!(
            system.actor("root").unwrap().created_at_ms,
            before.created_at_ms
        );
        call.arguments["model"] = serde_json::json!("missing");
        assert!(admin.execute_tool(&call, &context).await.is_err());
        assert_eq!(
            system.actor("root").unwrap().config.model.as_deref(),
            Some("mock")
        );
        call.arguments["model"] = serde_json::json!("mock");
        call.arguments["actor_id"] = serde_json::json!("core");
        assert!(admin.execute_tool(&call, &context).await.is_err());
        call.arguments["actor_id"] = serde_json::json!("root");
        let mut readonly = context.clone();
        readonly.actor_call.as_mut().unwrap().remote_read_only = true;
        assert!(admin.execute_tool(&call, &readonly).await.is_err());
        let input = system
            .test_actor_input("root", "Worker input".into(), vec![], None)
            .unwrap();
        system.store().claim_next("root").unwrap().unwrap();
        let worker_context = system
            .execution_context(&system.actor("root").unwrap(), &input)
            .unwrap();
        assert!(admin.execute_tool(&call, &worker_context).await.is_err());
        let mut reader = crate::actor_app::ActorApp::new("root".into(), system.clone());
        call.name = "read_conversation".into();
        call.arguments =
            serde_json::json!({"stage_id":null,"actor_id":"core","cursor":null,"limit":8});
        assert!(reader.execute_tool(&call, &worker_context).await.is_ok());
        let mut read_only_worker = worker_context.clone();
        read_only_worker
            .actor_call
            .as_mut()
            .unwrap()
            .remote_read_only = true;
        assert!(reader.execute_tool(&call, &read_only_worker).await.is_ok());
        system.store().stage_transaction(|tx|{tx.execute_batch("CREATE TABLE IF NOT EXISTS stage_account_actors(actor TEXT PRIMARY KEY REFERENCES actors(id),account TEXT NOT NULL); INSERT INTO stage_account_actors VALUES('core','first'),('root','second');")?;Ok(())}).unwrap();
        call.arguments["actor_id"] = serde_json::json!("root");
        reader = crate::actor_app::ActorApp::new("core".into(), system.clone());
        assert!(reader.execute_tool(&call, &context).await.is_err());
        call.name = "set_model".into();
        call.arguments = serde_json::json!({"stage_id":null,"actor_id":"root","model":"mock"});
        assert!(admin.execute_tool(&call, &context).await.is_err());
        system.shutdown().await;
    }

    #[tokio::test]
    async fn worker_prompt_treats_its_initial_role_as_context_without_changing_core_guidance() {
        let (_directory, system) = fixture().await;
        let mut worker = system.actor("root").unwrap();
        worker.config.instructions = "Original task: only report the CI fix to Core".into();
        let input = system
            .test_actor_input(
                "root",
                "A collaborator requests a new read-only review".into(),
                vec![],
                None,
            )
            .unwrap();
        system.store().claim_next("root").unwrap().unwrap();
        let context = system.execution_context(&worker, &input).unwrap();
        let prompt = super::super::prompt::SystemPrompt::load(&system, &worker, &context)
            .await
            .unwrap();
        let guidance = prompt
            .files
            .iter()
            .find(|file| file.name == "worker.md")
            .unwrap();
        assert_eq!(guidance.content, include_str!("../prompts/worker.md"));
        assert!(
            prompt.files[0]
                .content
                .contains(&worker.config.instructions),
            "the role remains available as task context"
        );
        let core = super::super::prompt::SystemPrompt::for_role(&system, true).unwrap();
        assert!(!core.files.iter().any(|file| file.name == "worker.md"));
        system.shutdown().await;
    }

    #[tokio::test]
    async fn administrative_conversation_reads_are_bounded_bubbles_without_tool_or_reasoning_data()
    {
        use crate::model_protocol::AgentToolCall;
        let (_dir, system) = fixture().await;
        let text = "消息\"\n".repeat(1400);
        let input = system
            .test_actor_input("root", text.clone(), vec![], None)
            .unwrap();
        system.store().claim_next("root").unwrap().unwrap();
        for (channel, text) in [
            ("assistant", "VISIBLE_COMMENTARY"),
            ("reasoning", "PRIVATE_REASONING"),
        ] {
            system
                .store()
                .append_event(
                    "root",
                    super::super::ActorEvent::GenerationDelta {
                        message_id: input.id.clone(),
                        generation: 1,
                        channel: channel.into(),
                        text: text.into(),
                    },
                )
                .unwrap();
        }
        let call = AgentToolCall {
            id: "private".into(),
            name: "files__read_file".into(),
            arguments: serde_json::json!({"path":"PRIVATE_ARGUMENTS"}),
        };
        system
            .store()
            .tool_started("root", &input.id, &call)
            .unwrap();
        system
            .store()
            .tool_finished(
                "root",
                &input.id,
                &call,
                serde_json::json!({"content":"PRIVATE_TOOL_OUTPUT"}),
                "PRIVATE_MODEL_PROTOCOL",
                "PRIVATE_TOOL_SUMMARY",
                None,
            )
            .unwrap();
        let mut cursor = None;
        let mut received = String::new();
        let mut visible = String::new();
        let mut pages = 0;
        loop {
            let page = system
                .store()
                .conversation_bubbles("root", cursor.as_deref(), 2, 1024)
                .unwrap();
            let encoded = serde_json::to_string(&page).unwrap();
            assert!(encoded.len() <= 1024, "{}", encoded.len());
            assert!(!encoded.contains("PRIVATE_"));
            for item in &page.items {
                if item.kind == "input" {
                    received.push_str(&item.content);
                }
                visible.push_str(&item.content);
            }
            pages += 1;
            assert!(pages < 200);
            if page.next_cursor.is_none() {
                break;
            }
            if cursor.is_none() {
                assert!(
                    system
                        .store()
                        .conversation_bubbles("core", page.next_cursor.as_deref(), 2, 1024)
                        .is_err()
                );
            }
            cursor = page.next_cursor;
        }
        assert!(pages > 1);
        assert_eq!(received, text);
        assert!(visible.contains("VISIBLE_COMMENTARY"));
        system.shutdown().await;
    }
}
