use anyhow::{Context, Result, ensure};
use dl_backend::Backend;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tessera_ui::{Plugin, PluginContext, PluginResult};
use tokio::sync::watch;

fn open_backend() -> Result<Backend> {
    let mut backend = match data_dir()? {
        Some(dir) => Backend::open(&dir),
        None => Backend::in_memory(),
    }?;
    if let Some(workspace) = std::env::var_os("DL_TERMINAL_WORKSPACE") {
        let image = match std::env::var_os("DL_TERMINAL_BASH") {
            Some(value) => PathBuf::from(value),
            None => std::env::current_exe()?
                .with_file_name(format!("dl-bash{}", std::env::consts::EXE_SUFFIX)),
        };
        let writable = match std::env::var_os("DL_TERMINAL_WRITE").as_deref() {
            None => false,
            Some(value) if value == "0" => false,
            Some(value) if value == "1" => true,
            Some(_) => anyhow::bail!("DL_TERMINAL_WRITE 必须是 1 或 0"),
        };
        let runtime_reads = std::env::var_os("DL_TERMINAL_RUNTIME_READS")
            .map(|value| std::env::split_paths(&value).collect())
            .unwrap_or_default();
        backend.configure_terminal(dl_backend::TerminalOptions {
            bash_image: image,
            workspace: workspace.into(),
            runtime_reads,
            writable,
        })?;
    }
    Ok(backend)
}

fn data_dir() -> Result<Option<PathBuf>> {
    let mode = std::env::var_os("DL_IN_MEMORY");
    if mode.as_deref().is_some_and(|v| v == "1") {
        return Ok(None);
    }
    ensure!(
        mode.as_deref().is_none_or(|v| v == "0"),
        "DL_IN_MEMORY 必须是 1 或 0"
    );
    std::env::var_os("DL_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            directories::ProjectDirs::from("org", "DaatLocus", "DL")
                .map(|d| d.data_local_dir().to_owned())
        })
        .map(Some)
        .context("找不到应用目录")
}

#[derive(Clone)]
pub(crate) struct Snapshot {
    pub first: dl_backend::Actor,
    pub projects: Vec<dl_backend::Project>,
    pub sessions: Vec<dl_backend::Session>,
}
fn snapshot(backend: &mut Backend) -> Result<Arc<Snapshot>> {
    let first = backend.ensure_active_session()?;
    Ok(Arc::new(Snapshot {
        first,
        projects: backend.projects(),
        sessions: backend.session_records(),
    }))
}
#[derive(Clone)]
pub(crate) struct DirectoryUpdates(pub watch::Receiver<Result<Arc<Snapshot>, String>>);
impl PartialEq for DirectoryUpdates {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

pub struct LocalApp {
    backend: Option<Arc<Mutex<Backend>>>,
    updates: watch::Sender<Result<Arc<Snapshot>, String>>,
    conversation: watch::Sender<ConversationRevision>,
    active: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ConversationRevision {
    pub messages: u64,
    pub terminal: u64,
}

pub(crate) fn conversation_updates()
-> Option<(Weak<Mutex<Backend>>, watch::Receiver<ConversationRevision>)> {
    tessera_ui::with_plugin::<LocalApp, _>(|app| {
        Some((
            Arc::downgrade(app.backend.as_ref()?),
            app.conversation.subscribe(),
        ))
    })
    .flatten()
}

fn drive_backend(
    backend: &Arc<Mutex<Backend>>,
    updates: watch::Sender<ConversationRevision>,
) -> Result<()> {
    let backend = Arc::downgrade(backend);
    std::thread::Builder::new()
        .name("dl-backend".into())
        .spawn(move || {
            let mut published = dl_backend::TerminalRevision::default();
            let mut error = None;
            loop {
                let (messages, terminal) = {
                    let Some(backend) = backend.upgrade() else {
                        break;
                    };
                    let Ok(mut backend) = backend.lock() else {
                        break;
                    };
                    let messages = if backend.needs_pump() {
                        match backend.pump() {
                            Ok((changed, _)) => {
                                error = None;
                                changed
                            }
                            Err(e) => {
                                let next = format!("{e:#}");
                                if error.as_ref() != Some(&next) {
                                    eprintln!("DL backend: {next}");
                                }
                                error = Some(next);
                                false
                            }
                        }
                    } else {
                        false
                    };
                    (messages, backend.terminal_revision())
                };
                let terminal_changed = published != terminal;
                published = terminal;
                if messages || terminal_changed {
                    updates.send_modify(|revision| {
                        revision.messages = revision.messages.wrapping_add(u64::from(messages));
                        revision.terminal =
                            revision.terminal.wrapping_add(u64::from(terminal_changed));
                    });
                }
                std::thread::sleep(Duration::from_millis(33));
            }
        })?;
    Ok(())
}

impl LocalApp {
    pub fn new() -> Self {
        let conversation = watch::channel(ConversationRevision::default()).0;
        let opened = open_backend().and_then(|mut backend| {
            backend.activate()?;
            let directory = snapshot(&mut backend)?;
            let backend = Arc::new(Mutex::new(backend));
            drive_backend(&backend, conversation.clone())?;
            Ok((backend, directory))
        });
        let initial = opened
            .as_ref()
            .map(|(_, directory)| directory.clone())
            .map_err(|e| format!("{e:#}"));
        Self {
            active: opened.is_ok(),
            backend: opened.ok().map(|(b, _)| b),
            updates: watch::channel(initial).0,
            conversation,
        }
    }

    pub fn subscribe(&self) -> DirectoryUpdates {
        DirectoryUpdates(self.updates.subscribe())
    }
}

pub(crate) fn edit_directory<T>(
    f: impl FnOnce(&mut Backend) -> Result<T>,
) -> Result<(T, Option<Arc<Snapshot>>)> {
    tessera_ui::with_plugin::<LocalApp, _>(|app| {
        let mut backend = app
            .backend
            .as_ref()
            .context("Backend unavailable")?
            .lock()
            .map_err(|_| anyhow::anyhow!("Backend unavailable"))?;
        let result = f(&mut backend)?;
        let directory = snapshot(&mut backend);
        let _ = app
            .updates
            .send_replace(directory.as_ref().cloned().map_err(|e| format!("{e:#}")));
        // The mutation has already committed. Refresh errors travel through
        // the directory channel; they must not invite retrying the mutation.
        Ok((result, directory.ok()))
    })
    .context("Workspace unavailable")?
}

pub(crate) fn with_backend<T>(f: impl FnOnce(&mut Backend) -> Result<T>) -> Result<T> {
    tessera_ui::with_plugin::<LocalApp, _>(|app| {
        let mut backend = app
            .backend
            .as_ref()
            .context("Backend unavailable")?
            .lock()
            .map_err(|_| anyhow::anyhow!("Backend unavailable"))?;
        f(&mut backend)
    })
    .context("Workspace unavailable")?
}

pub(crate) fn submit_message(core: dl_backend::Actor, body: dl_backend::Body) -> Result<u64> {
    let (backend, updates) =
        tessera_ui::with_plugin::<LocalApp, _>(|app| (app.backend.clone(), app.updates.clone()))
            .context("Workspace unavailable")?;
    let backend = backend.context("Backend unavailable")?;
    let (key, title) = {
        let mut backend = backend
            .lock()
            .map_err(|_| anyhow::anyhow!("Backend unavailable"))?;
        let key = backend.submit(core, body)?;
        (key, backend.prepare_session_title(core, key))
    };
    if let Some(title) = title {
        let discarded = title.discard();
        let locked_backend = backend.clone();
        if std::thread::Builder::new()
            .name("dl-session-title".into())
            .spawn(move || {
                let completion = title.run();
                if let Ok(mut backend) = locked_backend.lock()
                    && backend
                        .finish_session_title(completion)
                        .is_ok_and(|changed| changed)
                {
                    let _ =
                        updates.send_replace(snapshot(&mut backend).map_err(|e| format!("{e:#}")));
                }
            })
            .is_err()
            && let Ok(mut backend) = backend.lock()
        {
            let _ = backend.finish_session_title(discarded);
        }
    }
    Ok(key)
}

impl Plugin for LocalApp {
    fn on_resumed(&mut self, _: &PluginContext) -> PluginResult {
        if self.active {
            return Ok(());
        }
        let result: Result<_> = (|| {
            let backend = match &mut self.backend {
                Some(backend) => backend,
                slot @ None => {
                    let backend = Arc::new(Mutex::new(open_backend()?));
                    drive_backend(&backend, self.conversation.clone())?;
                    slot.insert(backend)
                }
            };
            let mut backend = backend
                .lock()
                .map_err(|_| anyhow::anyhow!("Backend unavailable"))?;
            backend.activate()?;
            snapshot(&mut backend)
        })();
        self.active = result.is_ok();
        let _ = self
            .updates
            .send_replace(result.as_ref().cloned().map_err(|e| format!("{e:#}")));
        result?;
        Ok(())
    }

    fn on_suspended(&mut self, _: &PluginContext) -> PluginResult {
        if let Some(backend) = &mut self.backend {
            backend
                .lock()
                .map_err(|_| anyhow::anyhow!("Backend unavailable"))?
                .suspend()?;
        }
        self.active = false;
        Ok(())
    }

    fn on_shutdown(&mut self, _: &PluginContext) -> PluginResult {
        if let Some(backend) = self.backend.take() {
            backend
                .lock()
                .map_err(|_| anyhow::anyhow!("Backend unavailable"))?
                .suspend()?;
        }
        Ok(())
    }
}
