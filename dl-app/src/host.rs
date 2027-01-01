#[cfg(all(not(target_os = "android"), not(target_family = "wasm")))]
use anyhow::ensure;
use anyhow::{Context, Result};
use dl_backend::{Backend, RemoteCall, WelcomeText};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tessera_ui::{Plugin, PluginContext, PluginResult};
use tokio::sync::watch;

#[cfg(target_family = "wasm")]
pub(crate) fn web_storage_bootstrap_params() -> (String, Option<String>, bool) {
    let mut worker_url = String::from("./opfs-sync-worker.js");
    let mut opfs_root = None;
    let mut force_memory = false;
    if let Some(win) = web_sys::window() {
        if let Ok(search) = win.location().search()
            && (search.contains("in_memory=1") || search.contains("memory=1"))
        {
            force_memory = true;
        }
        if let Ok(cfg) =
            js_sys::Reflect::get(&win, &wasm_bindgen::JsValue::from_str("__DL_WEB_CONFIG__"))
            && !cfg.is_null()
            && !cfg.is_undefined()
        {
            if let Ok(val) =
                js_sys::Reflect::get(&cfg, &wasm_bindgen::JsValue::from_str("opfsWorkerUrl"))
                && let Some(s) = val.as_string()
                && !s.is_empty()
            {
                worker_url = s;
            }
            if let Ok(val) =
                js_sys::Reflect::get(&cfg, &wasm_bindgen::JsValue::from_str("opfsRootDir"))
                && let Some(s) = val.as_string()
                && !s.is_empty()
            {
                opfs_root = Some(s);
            }
            if let Ok(val) =
                js_sys::Reflect::get(&cfg, &wasm_bindgen::JsValue::from_str("inMemory"))
                && val.as_bool() == Some(true)
            {
                force_memory = true;
            }
        }
    }
    (worker_url, opfs_root, force_memory)
}

#[cfg(target_family = "wasm")]
fn wasm_terminal_options() -> dl_backend::WasmTerminalOptions {
    let mut opts = dl_backend::WasmTerminalOptions::default();
    if let Some(win) = web_sys::window()
        && let Ok(cfg) =
            js_sys::Reflect::get(&win, &wasm_bindgen::JsValue::from_str("__DL_WEB_CONFIG__"))
        && !cfg.is_null()
        && !cfg.is_undefined()
    {
        let get_str = |obj: &wasm_bindgen::JsValue, key: &str| -> Option<String> {
            js_sys::Reflect::get(obj, &wasm_bindgen::JsValue::from_str(key))
                .ok()
                .and_then(|v| v.as_string())
                .filter(|s| !s.is_empty())
        };
        if let Some(s) = get_str(&cfg, "opfsRootDir") {
            opts.opfs_root_dir = s;
        }
        if let Some(s) = get_str(&cfg, "opfsDiskWorkerUrl") {
            opts.opfs_disk_worker_url = Some(s);
        }
        if let Some(s) = get_str(&cfg, "vmHostHtmlUrl") {
            opts.vm_host_html_url = s;
        }
        if let Some(s) = get_str(&cfg, "vmWorkerUrl") {
            opts.worker_script_url = s;
        }
        if let Some(s) = get_str(&cfg, "wispRelayUrl") {
            opts.network_relay_url = Some(s);
        }
        if let Ok(enabled) =
            js_sys::Reflect::get(&cfg, &wasm_bindgen::JsValue::from_str("networkEnabled"))
            && let Some(flag) = enabled.as_bool()
        {
            opts.network_enabled = flag;
        }
        if let Ok(linux) = js_sys::Reflect::get(&cfg, &wasm_bindgen::JsValue::from_str("linux"))
            && !linux.is_null()
            && !linux.is_undefined()
        {
            if let Some(s) = get_str(&linux, "qemuJsUrl") {
                opts.qemu_js_url = s;
            }
            if let Some(s) = get_str(&linux, "qemuWasmUrl") {
                opts.qemu_wasm_url = s;
            }
            if let Some(s) = get_str(&linux, "fzstdJsUrl") {
                opts.fzstd_js_url = Some(s);
            }
            if let Some(s) = get_str(&linux, "biosUrl") {
                opts.bios_url = Some(s);
            }
            if let Some(s) = get_str(&linux, "vgaBiosUrl") {
                opts.vga_bios_url = Some(s);
            }
            if let Some(s) = get_str(&linux, "kvmVapicUrl") {
                opts.kvm_vapic_url = Some(s);
            }
            if let Some(s) = get_str(&linux, "linuxbootDmaUrl") {
                opts.linuxboot_dma_url = Some(s);
            }
            if let Some(s) = get_str(&linux, "efiVirtioUrl") {
                opts.efi_virtio_url = Some(s);
            }
            if let Some(s) = get_str(&linux, "bzimageUrl") {
                opts.bzimage_url = Some(s);
            }
            if let Some(s) = get_str(&linux, "initrdUrl") {
                opts.initrd_url = Some(s);
            }
            if let Some(s) = get_str(&linux, "ssdSeedUrl") {
                opts.ssd_seed_url = Some(s);
            }
            if let Some(s) = get_str(&linux, "dlBashUrl") {
                opts.dl_bash_url = Some(s);
            }
            if let Ok(sizes) =
                js_sys::Reflect::get(&linux, &wasm_bindgen::JsValue::from_str("sizes"))
                && !sizes.is_null()
                && !sizes.is_undefined()
            {
                for key in js_sys::Object::keys(&js_sys::Object::from(sizes.clone())).iter() {
                    if let Some(k) = key.as_string()
                        && let Ok(val) = js_sys::Reflect::get(&sizes, &key)
                        && let Some(n) = val.as_f64()
                        && n >= 0.0
                        && n.is_finite()
                    {
                        opts.asset_sizes.insert(k, n as u64);
                    }
                }
            }
        }
    }
    opts
}

#[cfg(not(target_family = "wasm"))]
fn open_backend(welcome: WelcomeText) -> Result<Backend> {
    let dir = data_dir()?;
    let in_memory = dir.is_none();
    let mut backend = Backend::open_local(dir.as_deref(), welcome)?;
    let _ = backend.configure_device_secret_store(crate::connections::device_secret_store(
        dir.clone(),
        in_memory,
    ));
    if let Err(error) =
        backend.configure_mcp_storage(crate::connections::mcp_settings::Storage::new(dir))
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

#[cfg(target_family = "wasm")]
fn open_backend(welcome: WelcomeText) -> Result<Backend> {
    let (_, _, force_memory) = web_storage_bootstrap_params();
    let mut backend = if force_memory {
        Backend::in_memory()?
    } else {
        Backend::open_web(welcome)?
    };
    let _ = backend
        .configure_device_secret_store(crate::connections::device_secret_store(None, force_memory));
    let mcp_dir = (!force_memory).then(|| PathBuf::from("web"));
    if let Err(error) =
        backend.configure_mcp_storage(crate::connections::mcp_settings::Storage::new(mcp_dir))
    {
        eprintln!("DL MCP configuration: {error:#}");
    }
    let _ = backend.configure_wasm_terminal(wasm_terminal_options());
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

#[cfg(all(not(target_os = "android"), not(target_family = "wasm")))]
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
        general_root: home.home_dir().join(".daat-locus"),
        skill_root: home.home_dir().join(".agents/skills"),
    })
}

#[cfg(target_os = "android")]
pub(crate) fn data_dir() -> Result<Option<PathBuf>> {
    Ok(Some(crate::android::data_dir()?))
}

#[cfg(all(not(target_os = "android"), not(target_family = "wasm")))]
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
    pub local_device: dl_backend::DeviceIdentity,
    pub paired_devices: Vec<dl_backend::PairedDevice>,
    pub unified_projects: Vec<dl_backend::UnifiedProject>,
    pub unified_sessions: Vec<dl_backend::UnifiedSession>,
}

fn snapshot(backend: &mut Backend) -> Result<Arc<Snapshot>> {
    let first = backend.ensure_active_session()?;
    Ok(Arc::new(Snapshot {
        first,
        projects: backend.projects(),
        sessions: backend.session_records(),
        local_device: backend.local_device(),
        paired_devices: backend.paired_devices(),
        unified_projects: backend.unified_projects(),
        unified_sessions: backend.unified_sessions(),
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
    #[cfg(target_family = "wasm")]
    pump_task: Option<tessera_ui::Task>,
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

/// Non-blocking UI-thread poller for an in-flight `(DeviceId, epoch)`-fenced `RemoteCall<T>`.
/// Holds zero `Backend` mutex lock while awaiting peer completion.
pub(crate) async fn await_remote_call<T>(call: RemoteCall<T>) -> Result<T> {
    loop {
        if let Some(outcome) = call.try_take() {
            return outcome.map_err(|err| anyhow::anyhow!("{err}"));
        }
        tessera_ui::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(not(target_family = "wasm"))]
const GITHUB_REFRESH: Duration = Duration::from_secs(300);
/// How soon a new session gets the app-wide MCP server.
const MCP_ATTACH: Duration = Duration::from_secs(2);

#[cfg(not(target_family = "wasm"))]
fn drive_backend(
    backend: &Arc<Mutex<Backend>>,
    updates: watch::Sender<ConversationRevision>,
    directory_updates: watch::Sender<Result<Arc<Snapshot>, String>>,
    initial_dir_revision: u64,
) -> Result<()> {
    let backend = Arc::downgrade(backend);
    std::thread::Builder::new()
        .name("dl-backend".into())
        .spawn(move || {
            let mut published = dl_backend::TerminalRevision::default();
            let mut preview = 0;
            let mut dir_revision = initial_dir_revision;
            let mut error = None;
            let mut polled = None::<tessera_ui::time::Instant>;
            let (github_tx, github_rx) = std::sync::mpsc::channel();
            let mut attached = tessera_ui::time::Instant::now();
            loop {
                let (messages, terminal, streamed, next_directory) = {
                    let Some(backend) = backend.upgrade() else {
                        break;
                    };
                    let Ok(mut backend) = backend.lock() else {
                        break;
                    };
                    if polled.is_none_or(|last| last.elapsed() >= GITHUB_REFRESH) {
                        polled = Some(tessera_ui::time::Instant::now());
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
                        attached = tessera_ui::time::Instant::now();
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
                    let current_dir_rev = backend.directory_revision();
                    let next_directory = if current_dir_rev != dir_revision {
                        dir_revision = current_dir_rev;
                        Some(snapshot(&mut backend).map_err(|e| format!("{e:#}")))
                    } else {
                        None
                    };
                    (
                        messages,
                        backend.terminal_revision(),
                        backend.stream_preview_revision(),
                        next_directory,
                    )
                };
                if let Some(next_directory) = next_directory {
                    let _ = directory_updates.send_replace(next_directory);
                }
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

#[cfg(target_family = "wasm")]
fn drive_backend_wasm(
    backend: &Arc<Mutex<Backend>>,
    updates: watch::Sender<ConversationRevision>,
    directory_updates: watch::Sender<Result<Arc<Snapshot>, String>>,
    initial_dir_revision: u64,
) -> tessera_ui::Task {
    let backend = Arc::downgrade(backend);
    tessera_ui::spawn_local(async move {
        let mut published = dl_backend::TerminalRevision::default();
        let mut preview = 0;
        let mut dir_revision = initial_dir_revision;
        let mut error = None;
        let mut attached = tessera_ui::time::Instant::now();
        loop {
            let (messages, terminal, streamed, next_directory) = {
                let Some(backend) = backend.upgrade() else {
                    break;
                };
                let Ok(mut backend) = backend.lock() else {
                    break;
                };
                if attached.elapsed() >= MCP_ATTACH {
                    attached = tessera_ui::time::Instant::now();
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
                let current_dir_rev = backend.directory_revision();
                let next_directory = if current_dir_rev != dir_revision {
                    dir_revision = current_dir_rev;
                    Some(snapshot(&mut backend).map_err(|e| format!("{e:#}")))
                } else {
                    None
                };
                (
                    messages,
                    backend.terminal_revision(),
                    backend.stream_preview_revision(),
                    next_directory,
                )
            };
            if let Some(next_directory) = next_directory {
                let _ = directory_updates.send_replace(next_directory);
            }
            let terminal_changed = published != terminal;
            published = terminal;
            let preview_changed = preview != streamed;
            preview = streamed;
            if messages || terminal_changed || preview_changed {
                updates.send_modify(|revision| {
                    revision.messages = revision.messages.wrapping_add(u64::from(messages));
                    revision.terminal = revision.terminal.wrapping_add(u64::from(terminal_changed));
                    revision.preview = streamed;
                });
            }
            tessera_ui::sleep(Duration::from_millis(33)).await;
        }
    })
}

#[cfg(target_family = "wasm")]
pub(crate) fn ensure_wasm_pump_started() {
    let _ = tessera_ui::with_plugin::<LocalApp, _>(LocalApp::ensure_wasm_pump);
}

impl LocalApp {
    pub fn new() -> Self {
        let conversation = watch::channel(ConversationRevision::default()).0;
        let welcome = system_welcome();
        #[cfg(all(not(target_os = "android"), not(target_family = "wasm")))]
        {
            let (updates_tx, _) = watch::channel(Err(String::from("Initializing workspace")));
            let opened = open_backend(welcome.clone()).and_then(|mut backend| {
                backend.activate()?;
                crate::connections::apply_all(&mut backend);
                let directory = snapshot(&mut backend)?;
                let initial_rev = backend.directory_revision();
                let backend = Arc::new(Mutex::new(backend));
                drive_backend(
                    &backend,
                    conversation.clone(),
                    updates_tx.clone(),
                    initial_rev,
                )?;
                Ok((backend, directory))
            });
            let initial = opened
                .as_ref()
                .map(|(_, directory)| directory.clone())
                .map_err(|e| format!("{e:#}"));
            let _ = updates_tx.send_replace(initial);
            Self {
                active: opened.is_ok(),
                backend: opened.ok().map(|(b, _)| b),
                updates: updates_tx,
                conversation,
                welcome,
            }
        }
        #[cfg(target_family = "wasm")]
        {
            let opened = open_backend(welcome.clone()).and_then(|mut backend| {
                backend.activate()?;
                crate::connections::apply_all(&mut backend);
                let directory = snapshot(&mut backend)?;
                Ok((Arc::new(Mutex::new(backend)), directory))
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
                welcome,
                pump_task: None,
            }
        }
        #[cfg(target_os = "android")]
        {
            let initial: Result<Arc<Snapshot>, String> =
                Err(String::from("Preparing Android workspace"));
            Self {
                active: false,
                backend: None,
                updates: watch::channel(initial).0,
                conversation,
                welcome,
            }
        }
    }

    #[cfg(target_family = "wasm")]
    fn ensure_wasm_pump(&mut self) {
        let already_running = self
            .pump_task
            .as_ref()
            .is_some_and(|task| !task.is_finished());
        if already_running {
            return;
        }
        let Some(backend) = &self.backend else {
            return;
        };
        let initial_rev = backend.lock().map_or(0, |b| b.directory_revision());
        self.pump_task = Some(drive_backend_wasm(
            backend,
            self.conversation.clone(),
            self.updates.clone(),
            initial_rev,
        ));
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

#[cfg(target_family = "wasm")]
pub(crate) fn restart_wasm_terminal() -> Result<()> {
    tessera_ui::with_plugin::<LocalApp, _>(|app| {
        let mut backend = app
            .backend
            .as_ref()
            .context("Backend unavailable")?
            .lock()
            .map_err(|_| anyhow::anyhow!("Backend unavailable"))?;
        backend.configure_wasm_terminal(wasm_terminal_options())?;
        app.conversation.send_modify(|rev| {
            rev.terminal = rev.terminal.wrapping_add(1);
        });
        Ok(())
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
        if dl_backend::spawn_future("dl-session-title", async move {
            let completion = title.run_async().await;
            if let Ok(mut backend) = locked_backend.lock()
                && backend
                    .finish_session_title(completion)
                    .is_ok_and(|changed| changed)
            {
                let _ = updates.send_replace(snapshot(&mut backend).map_err(|e| format!("{e:#}")));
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
            #[cfg(target_family = "wasm")]
            self.ensure_wasm_pump();
            return Ok(());
        }
        let updates_tx = self.updates.clone();
        let conversation_tx = self.conversation.clone();
        let welcome = self.welcome.clone();
        let result: Result<_> = (|| {
            #[cfg(target_os = "android")]
            crate::android::initialize(_context.android_app())?;
            let mut freshly_created = false;
            let backend = match &mut self.backend {
                Some(backend) => backend.clone(),
                slot @ None => {
                    freshly_created = true;
                    let backend = Arc::new(Mutex::new(open_backend(welcome)?));
                    slot.insert(backend).clone()
                }
            };
            let (dir, rev) = {
                let mut guard = backend
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Backend unavailable"))?;
                guard.activate()?;
                crate::connections::apply_all(&mut guard);
                let dir = snapshot(&mut guard)?;
                let rev = guard.directory_revision();
                (dir, rev)
            };
            #[cfg(not(target_family = "wasm"))]
            if freshly_created {
                drive_backend(&backend, conversation_tx, updates_tx, rev)?;
            }
            #[cfg(target_family = "wasm")]
            let _ = (freshly_created, updates_tx, conversation_tx, rev);
            Ok(dir)
        })();
        self.active = result.is_ok();
        #[cfg(target_family = "wasm")]
        if self.active {
            self.ensure_wasm_pump();
        }
        let _ = self
            .updates
            .send_replace(result.as_ref().cloned().map_err(|e| format!("{e:#}")));
        result?;
        Ok(())
    }

    fn on_suspended(&mut self, _: &PluginContext) -> PluginResult {
        #[cfg(target_family = "wasm")]
        {
            self.pump_task = None;
        }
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
        #[cfg(target_family = "wasm")]
        {
            self.pump_task = None;
        }
        if let Some(backend) = self.backend.take() {
            backend
                .lock()
                .map_err(|_| anyhow::anyhow!("Backend unavailable"))?
                .suspend()?;
        }
        Ok(())
    }
}
