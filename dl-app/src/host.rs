use anyhow::{Context, Result, ensure};
use dl_backend::{Backend, WelcomeText};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tessera_ui::{Plugin, PluginContext, PluginResult};
use tokio::sync::watch;

fn open_backend(welcome: WelcomeText) -> Result<Backend> {
    let mut backend = Backend::open_local(data_dir()?.as_deref(), welcome)?;
    if let Err(error) =
        backend.configure_mcp_storage(crate::connections::mcp_settings::Storage::new(data_dir()?))
    {
        eprintln!("DL MCP configuration: {error:#}");
    }
    // The terminal is part of every Session. Only a target without the
    // bundled shell leaves it unavailable; that never blocks the app.
    #[cfg(target_os = "android")]
    let terminal = crate::android::terminal_options()
        .and_then(|options| backend.configure_android_terminal(options));
    #[cfg(not(target_os = "android"))]
    let terminal = terminal_options().and_then(|options| backend.configure_terminal(options));
    #[cfg(target_os = "android")]
    crate::android::report_terminal(&terminal);
    #[cfg(not(target_os = "android"))]
    if let Err(error) = terminal {
        eprintln!("DL terminal unavailable: {error:#}");
    }
    Ok(backend)
}

fn system_welcome() -> WelcomeText {
    use tessera_i18n::langid;

    let locale = if sys_locale::get_locale()
        .as_deref()
        .and_then(|tag| tag.split(['-', '_']).next())
        .is_some_and(|language| language.eq_ignore_ascii_case("zh"))
    {
        langid!("zh-CN")
    } else {
        langid!("en-US")
    };
    // The host opens storage before registering the UI localization package.
    let catalog = crate::res::i18n().locale(locale);
    WelcomeText {
        title: catalog.text("welcome-session-title"),
        question: catalog.text("welcome-session-question"),
        answer: catalog.text("welcome-session-answer"),
    }
}

#[cfg(not(target_os = "android"))]
fn terminal_options() -> Result<dl_backend::TerminalOptions> {
    // Built and embedded by build.rs for this target and profile.
    const BASH: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/dl-bash"));
    let home = directories::BaseDirs::new().context("找不到用户目录")?;
    // Keep the persistent command runtime outside OS shared temp directories and
    // independent of DL_DATA_DIR (so memory-mode launches touch no profile path).
    let command_root = directories::ProjectDirs::from("org", "DaatLocus", "DL")
        .map(|d| d.data_local_dir().with_file_name("dl-command-runtime"))
        .unwrap_or_else(|| home.home_dir().join(".daat-locus-runtime"));
    Ok(dl_backend::TerminalOptions {
        bash_image: BASH,
        command_root,
        runtime_reads: runtime_reads(),
        general_root: home.home_dir().join(".daat-locus"),
        skill_root: home.home_dir().join(".agents/skills"),
    })
}

/// Read-only runtime paths needed by the shell and user skills.
#[cfg(not(target_os = "android"))]
fn runtime_reads() -> Vec<PathBuf> {
    #[cfg(target_os = "linux")]
    let paths = ["/lib", "/lib64", "/usr/lib", "/usr/lib64"].map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let paths = ["/usr/lib", "/System/Library"].map(PathBuf::from);
    #[cfg(windows)]
    let paths = std::env::var_os("SystemRoot").map(PathBuf::from);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let paths: [PathBuf; 0] = [];
    let mut reads: Vec<_> = paths
        .into_iter()
        .filter_map(|path| path.canonicalize().ok())
        .collect();
    if let Some(home) = directories::BaseDirs::new() {
        let skills = home.home_dir().join(".agents/skills");
        if let Ok(path) = skills.canonicalize() {
            reads.push(path);
        }
    }
    reads.sort();
    reads.dedup();
    reads
}

#[cfg(target_os = "android")]
pub(crate) fn data_dir() -> Result<Option<PathBuf>> {
    Ok(Some(crate::android::data_dir()?))
}

#[cfg(not(target_os = "android"))]
pub(crate) fn data_dir() -> Result<Option<PathBuf>> {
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
    welcome: WelcomeText,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ConversationRevision {
    pub messages: u64,
    pub terminal: u64,
    pub preview: u64,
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

const GITHUB_REFRESH: Duration = Duration::from_secs(300);
/// How soon a new session gets the app-wide MCP server.
const MCP_ATTACH: Duration = Duration::from_secs(2);

fn drive_backend(
    backend: &Arc<Mutex<Backend>>,
    updates: watch::Sender<ConversationRevision>,
) -> Result<()> {
    let backend = Arc::downgrade(backend);
    std::thread::Builder::new()
        .name("dl-backend".into())
        .spawn(move || {
            let mut published = dl_backend::TerminalRevision::default();
            let mut preview = 0;
            let mut error = None;
            let mut polled = None::<std::time::Instant>;
            let (github_tx, github_rx) = std::sync::mpsc::channel();
            let mut attached = std::time::Instant::now();
            loop {
                let (messages, terminal, streamed) = {
                    let Some(backend) = backend.upgrade() else {
                        break;
                    };
                    let Ok(mut backend) = backend.lock() else {
                        break;
                    };
                    if polled.is_none_or(|last| last.elapsed() >= GITHUB_REFRESH) {
                        polled = Some(std::time::Instant::now());
                        let tx = github_tx.clone();
                        let _ = std::thread::Builder::new()
                            .name("dl-github-refresh".into())
                            .spawn(move || {
                                let _ = tx.send(crate::connections::refresh_github_token());
                            });
                    }
                    match github_rx.try_recv() {
                        Ok(Ok(Some(refresh))) => {
                            if let Err(error) =
                                crate::connections::apply_github_refresh(&mut backend, refresh)
                            {
                                eprintln!("DL GitHub authorization: {error:#}");
                            }
                        }
                        Ok(Err(error)) => eprintln!("DL GitHub authorization: {error:#}"),
                        _ => {}
                    }
                    if attached.elapsed() >= MCP_ATTACH {
                        attached = std::time::Instant::now();
                        backend.ensure_configured_mcp();
                    }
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
                    (
                        messages,
                        backend.terminal_revision(),
                        backend.stream_preview_revision(),
                    )
                };
                let terminal_changed = published != terminal;
                published = terminal;
                let preview_changed = preview != streamed;
                preview = streamed;
                if messages || terminal_changed || preview_changed {
                    updates.send_modify(|revision| {
                        revision.messages = revision.messages.wrapping_add(u64::from(messages));
                        revision.terminal =
                            revision.terminal.wrapping_add(u64::from(terminal_changed));
                        revision.preview = streamed;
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
        let welcome = system_welcome();
        #[cfg(not(target_os = "android"))]
        let opened = open_backend(welcome.clone()).and_then(|mut backend| {
            backend.activate()?;
            crate::connections::apply_all(&mut backend);
            let directory = snapshot(&mut backend)?;
            let backend = Arc::new(Mutex::new(backend));
            drive_backend(&backend, conversation.clone())?;
            Ok((backend, directory))
        });
        #[cfg(target_os = "android")]
        let opened: Result<(Arc<Mutex<Backend>>, Arc<Snapshot>)> =
            Err(anyhow::anyhow!("Preparing Android workspace"));
        let initial = opened
            .as_ref()
            .map(|(_, directory)| directory.clone())
            .map_err(|e| format!("{e:#}"));
        Self {
            active: opened.is_ok(),
            backend: opened.ok().map(|(b, _)| b),
            updates: watch::channel(initial).0,
            conversation,
            welcome,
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
    fn on_resumed(&mut self, _context: &PluginContext) -> PluginResult {
        if self.active {
            return Ok(());
        }
        let result: Result<_> = (|| {
            #[cfg(target_os = "android")]
            crate::android::initialize(_context.android_app())?;
            let backend = match &mut self.backend {
                Some(backend) => backend,
                slot @ None => {
                    let backend = Arc::new(Mutex::new(open_backend(self.welcome.clone())?));
                    drive_backend(&backend, self.conversation.clone())?;
                    slot.insert(backend)
                }
            };
            let mut backend = backend
                .lock()
                .map_err(|_| anyhow::anyhow!("Backend unavailable"))?;
            backend.activate()?;
            crate::connections::apply_all(&mut backend);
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
