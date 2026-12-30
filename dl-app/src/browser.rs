//! Responsive MD3 Browser UI, `BrowserModel`, `BrowserDeckLayout`, focus isolation helpers,
//! Human-Agent shared control, `@page` extraction, and UI-thread `BrowserBridge` worker.
//!
//! All async orchestration on the UI session uses `tessera_ui::spawn_local` and
//! `tessera_ui::sleep` (never `tokio::time`), keeping `dl-app` clean across desktop,
//! Android, iOS, and `wasm32-unknown-unknown`.

#[cfg(not(target_family = "wasm"))]
use crate::browser_ax::{
    ActScript, INIT_SCRIPT, JsActPayload, JsEvalPayload, JsFlushPayload, JsMarkdownPayload,
    JsSnapshotPayload, decode_eval_json, snapshot_script,
};
use crate::{
    app::{bottom_sheet_content, bottom_sheet_partial_height},
    host::with_backend,
    res::I18N,
};
#[cfg(not(target_family = "wasm"))]
use dl_backend::native_browser::{
    DEFAULT_MAX_AX_NODES, HudObservation, ScrollViewport, apply_agent_tab_update, budget_nodes,
    format_untrusted_hud,
};
use dl_backend::{
    Actor,
    native_browser::{
        Action, AdmittedPlan, BrowserCall, BrowserChannelPort, BrowserCommand, BrowserStepOutput,
        BrowserUiEndpoint, BrowserWorkspace, RefusalReason, SnapshotEpoch, TabId, TabObservation,
        TabState, Verdict, ViewportRect, admit_call, allowed_url, apply_agent_close_tab,
        apply_agent_open_tab, apply_agent_select_tab, find_tab, next_tab_id, normalize_url,
    },
};
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
#[cfg(target_family = "wasm")]
use tessera_components::modifier::ModifierExt as _;
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment, MainAxisAlignment},
    boxed::boxed,
    column::column,
    md3::{
        bottom_sheet::{BottomSheetController, bottom_sheet},
        button::{ButtonSize, ButtonVariant, button},
        icon::icon,
        icon_button::icon_button,
        lazy_list::{lazy_column, lazy_row},
        list_item::{ListItemDefaults, list_item},
        material_icons::{filled, outlined},
        menus::{MenuController, MenuPlacement, menu_anchor, menu_item},
        progress::linear_progress_indicator,
        surface::surface,
        text::text,
        text_field::{TextFieldLineLimit, text_field},
        text_input::TextInputController,
        theme::MaterialTheme,
    },
    row::row,
    shape_def::Shape,
    spacer::spacer,
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_ui::{
    AxisConstraint, Callback, CallbackWith, Color, ComputedData, Constraint, CursorEventContent,
    Dp, EntryPoint, FocusState, LayoutCoordinates, LayoutPolicy, LayoutResult, MeasurementError,
    Model, ModelInit, Modifier, PointerEventPass, PointerInputScope, PressKeyEventType, Px,
    PxPosition, PxSize, RenderSlot, State, Task,
    accesskit::Role,
    key,
    layout::{MeasureScope, layout},
    modifier::FocusModifierExt as _,
    remember, remember_with_key, spawn_local,
    system_back::{SystemBackEvent, system_back_handler},
    tessera, use_context,
};

#[cfg(not(target_family = "wasm"))]
use tessera_webview::{
    IpcPolicy, NavigationPolicy, WebViewController, WebViewEvent, WebViewOptions, WebViewPackage,
    WebViewSource, webview,
};

const DEFAULT_SPLIT_RATIO: f32 = 0.48;
const MIN_SPLIT_RATIO: f32 = 0.28;
const MAX_SPLIT_RATIO: f32 = 0.72;
const FALLBACK_HIDDEN_WIDTH_PX: i32 = 1024;
const FALLBACK_HIDDEN_HEIGHT_PX: i32 = 768;

/// Registers [`WebViewPackage`] on native targets; no-op on `wasm32`.
pub fn register_package(entry: EntryPoint) -> EntryPoint {
    #[cfg(not(target_family = "wasm"))]
    {
        entry.package(WebViewPackage)
    }
    #[cfg(target_family = "wasm")]
    {
        entry
    }
}

/// Safe, immutable per-tab [`WebViewOptions`]:
/// `ipc = IpcPolicy::Disabled`, `navigation = NavigationPolicy::Web`,
/// `incognito = false`, and `devtools = false` across all targets (including Android).
#[cfg(not(target_family = "wasm"))]
pub fn safe_webview_options() -> WebViewOptions {
    WebViewOptions {
        navigation: NavigationPolicy::Web,
        ipc: IpcPolicy::Disabled,
        initialization_scripts: vec![INIT_SCRIPT.to_owned()],
        user_agent: None,
        javascript: true,
        devtools: false,
        incognito: false,
        background: [255, 255, 255, 255],
    }
}

/// Captured `@page` attachment produced by `Attach Page to Chat`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachedPage {
    pub session: Actor,
    pub tab_id: TabId,
    pub title: String,
    pub url: String,
    pub attachment_id: u64,
    pub display_name: String,
    pub markdown: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MountedTab {
    tab_id: TabId,
    session: Actor,
    /// Immutable initial URL passed to `webview(...)` so subsequent re-renders never
    /// reset `declared_source` or clear pending evaluations.
    initial_url: String,
    #[cfg(not(target_family = "wasm"))]
    controller: WebViewController,
    #[cfg(not(target_family = "wasm"))]
    options: WebViewOptions,
    ready: bool,
    load_revision: u64,
    last_error: Option<String>,
}

impl MountedTab {
    fn new(tab_id: TabId, session: Actor, initial_url: String) -> Self {
        Self {
            tab_id,
            session,
            initial_url,
            #[cfg(not(target_family = "wasm"))]
            controller: WebViewController::new(),
            #[cfg(not(target_family = "wasm"))]
            options: safe_webview_options(),
            ready: cfg!(target_family = "wasm"),
            load_revision: 0,
            last_error: None,
        }
    }
}

#[derive(Clone)]
pub struct BrowserBridge {
    port: Arc<BrowserChannelPort>,
    endpoint: BrowserUiEndpoint,
}

impl BrowserBridge {
    pub fn port(&self) -> Arc<BrowserChannelPort> {
        self.port.clone()
    }
}

/// Session-spanning UI model for the embedded Browser workspace and `BrowserBridge`.
pub struct BrowserModel {
    bridge: BrowserBridge,
    workspace: State<BrowserWorkspace>,
    mounts: State<BTreeMap<TabId, MountedTab>>,
    open_sessions: State<BTreeMap<Actor, bool>>,
    user_selected_tabs: State<BTreeMap<Actor, TabId>>,
    split_ratio: State<f32>,
    omnibox_revisions: State<BTreeMap<(Actor, TabId), (String, u64)>>,
    pending_attachments: State<BTreeMap<Actor, Vec<AttachedPage>>>,
    banners: State<BTreeMap<Actor, String>>,
    deck_bounds: State<ViewportRect>,
    worker_task: State<Option<Task>>,
}

impl ModelInit for BrowserModel {
    fn init() -> Self {
        let browser_available = !cfg!(target_family = "wasm");
        let (port, endpoint) = BrowserChannelPort::pair(browser_available);
        Self {
            bridge: BrowserBridge { port, endpoint },
            workspace: State::new(BrowserWorkspace::default()),
            mounts: State::new(BTreeMap::new()),
            open_sessions: State::new(BTreeMap::new()),
            user_selected_tabs: State::new(BTreeMap::new()),
            split_ratio: State::new(DEFAULT_SPLIT_RATIO),
            omnibox_revisions: State::new(BTreeMap::new()),
            pending_attachments: State::new(BTreeMap::new()),
            banners: State::new(BTreeMap::new()),
            deck_bounds: State::new(ViewportRect::default()),
            worker_task: State::new(None),
        }
    }
}

// ============================================================================
// Public Model & Focus Isolation Helpers
// ============================================================================

/// Ensures the UI-thread `BrowserBridge` worker loop is running (`tessera_ui::spawn_local`).
pub fn ensure_bridge_worker(model: Model<BrowserModel>) {
    let already_running = model.with(|m| {
        m.worker_task
            .with(|slot| slot.as_ref().is_some_and(|t| !t.is_finished()))
    });
    if already_running {
        return;
    }
    let task = spawn_local(drive_browser_bridge(model));
    model.with(|m| m.worker_task.set(Some(task)));
}

/// Whether the browser pane/view is currently visible for session `core`.
pub fn is_browser_open(model: Model<BrowserModel>, core: Actor) -> bool {
    model.with(|m| {
        m.open_sessions
            .with(|map| map.get(&core).copied().unwrap_or(false))
    })
}

/// Opens or closes the browser pane/view for session `core` without unmounting existing tabs.
pub fn set_browser_open(model: Model<BrowserModel>, core: Actor, open: bool) {
    ensure_bridge_worker(model);
    model.with(|m| {
        m.open_sessions.with_mut(|map| {
            map.insert(core, open);
        });
    });
    if open && session_tabs(model, core).is_empty() {
        open_user_tab(model, core, "about:blank");
    }
}

/// Toggles browser visibility for session `core`.
pub fn toggle_browser(model: Model<BrowserModel>, core: Actor) {
    let next = !is_browser_open(model, core);
    set_browser_open(model, core, next);
}

/// Returns all tabs owned by session `core` in creation/tab order.
pub fn session_tabs(model: Model<BrowserModel>, core: Actor) -> Vec<TabState> {
    model.with(|m| {
        m.workspace.with(|ws| {
            ws.tabs
                .iter()
                .filter(|t| t.session == core)
                .cloned()
                .collect()
        })
    })
}

/// Returns the user's currently displayed [`TabState`] in session `core` (falling back to
/// the session's first/latest tab if the user has not explicitly picked one yet).
pub fn active_session_tab(model: Model<BrowserModel>, core: Actor) -> Option<TabState> {
    let tabs = session_tabs(model, core);
    if tabs.is_empty() {
        return None;
    }
    let explicit = model.with(|m| m.user_selected_tabs.with(|map| map.get(&core).copied()));
    if let Some(id) = explicit
        && let Some(found) = tabs.iter().find(|t| t.id == id)
    {
        return Some(found.clone());
    }
    tabs.last().cloned()
}

/// Drains `@page` attachments queued for session `core`'s Composer draft.
pub fn take_pending_page_attachments(model: Model<BrowserModel>, core: Actor) -> Vec<AttachedPage> {
    model.with(|m| {
        m.pending_attachments
            .with_mut(|map| map.remove(&core).unwrap_or_default())
    })
}

/// Blurs `document.activeElement` across all ready WebViews so native child views release key focus.
pub fn blur_all_webviews(model: Model<BrowserModel>) {
    #[cfg(not(target_family = "wasm"))]
    {
        let controllers: Vec<WebViewController> = model.with(|m| {
            m.mounts.with(|mounts| {
                mounts
                    .values()
                    .filter(|entry| entry.ready)
                    .map(|entry| entry.controller)
                    .collect()
            })
        });
        let script = ActScript::blur_active();
        for controller in controllers {
            let _ = controller.evaluate_script(script.clone());
        }
    }
    #[cfg(target_family = "wasm")]
    let _ = model;
}

/// Reclaims OS window keyboard focus for Tessera host inputs (Composer / Omnibox) and blurs
/// any focused element inside mounted WebViews.
pub fn reclaim_host_focus(model: Model<BrowserModel>) {
    tessera_platform::window::with_desktop(|desktop| desktop.window().focus_window());
    blur_all_webviews(model);
    model.with(|m| {
        m.workspace.with_mut(|ws| {
            ws.owner_focused = true;
        });
        publish_workspace_snapshot(m);
    });
}

/// Wraps a host input [`Modifier`] (such as Composer or Omnibox `text_field`) so gaining focus
/// automatically reclaims window focus and blurs WebView `activeElement`.
pub fn host_input_focus_modifier(model: Model<BrowserModel>, modifier: Modifier) -> Modifier {
    modifier.on_focus_changed(move |state: FocusState| {
        if state.has_focus() {
            reclaim_host_focus(model);
        }
    })
}

/// Resolves human omnibox text into a validated URL (`http://`, `https://`, or `about:blank`),
/// converting search phrases into DuckDuckGo HTTPS search queries.
pub fn resolve_omnibox_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(direct) = normalize_url(trimmed) {
        return Some(direct);
    }
    // Reject explicit dangerous schemes rather than turning `javascript:...` into a search!
    if dl_backend::native_browser::has_unsafe_scheme_prefix(trimmed) {
        return None;
    }
    let looks_like_host = !trimmed.contains(' ')
        && (trimmed.starts_with("localhost")
            || trimmed.starts_with("127.0.0.1")
            || trimmed.starts_with("[::1]")
            || (trimmed.contains('.') && !trimmed.ends_with('.')));
    if looks_like_host {
        let candidate = if trimmed.starts_with("localhost")
            || trimmed.starts_with("127.0.0.1")
            || trimmed.starts_with("[::1]")
        {
            format!("http://{trimmed}")
        } else {
            format!("https://{trimmed}")
        };
        if let Some(valid) = normalize_url(&candidate) {
            return Some(valid);
        }
    }
    let mut encoded = String::new();
    for byte in trimmed.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(*byte as char);
            }
            b' ' => encoded.push('+'),
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    normalize_url(&format!("https://duckduckgo.com/?q={encoded}"))
}

fn publish_workspace_snapshot(m: &BrowserModel) {
    m.bridge.endpoint.publish_workspace(m.workspace.get());
}

fn bump_omnibox_for_tab(model: Model<BrowserModel>, core: Actor, tab_id: TabId, url: &str) {
    model.with(|m| {
        m.omnibox_revisions.with_mut(|map| {
            let entry = map
                .entry((core, tab_id))
                .or_insert_with(|| (String::new(), 0));
            if entry.0 != url {
                entry.0 = url.to_owned();
                entry.1 = entry.1.wrapping_add(1);
            }
        });
    });
}

/// Opens a new user-initiated tab in `core` and selects it for the user.
pub fn open_user_tab(model: Model<BrowserModel>, core: Actor, url_or_query: &str) -> Option<TabId> {
    let url = resolve_omnibox_input(url_or_query).unwrap_or_else(|| "about:blank".to_owned());
    let tab_id = model.with(|m| {
        let id = m.workspace.with(next_tab_id);
        let tab = TabState {
            id,
            session: core,
            url: url.clone(),
            title: String::new(),
            loading: url != "about:blank",
            can_go_back: false,
            can_go_forward: false,
            snapshot_epoch: 1,
            human_takeover: false,
            agent_busy: false,
        };
        m.mounts.with_mut(|mounts| {
            mounts.insert(id, MountedTab::new(id, core, url.clone()));
        });
        m.workspace.with_mut(|ws| {
            ws.tabs.push(tab);
            ws.owner_selected_tab = Some(id);
        });
        m.user_selected_tabs.with_mut(|sel| {
            sel.insert(core, id);
        });
        m.open_sessions.with_mut(|open| {
            open.insert(core, true);
        });
        publish_workspace_snapshot(m);
        id
    });
    bump_omnibox_for_tab(model, core, tab_id, &url);
    Some(tab_id)
}

fn select_user_tab(model: Model<BrowserModel>, core: Actor, tab_id: TabId) {
    model.with(|m| {
        m.user_selected_tabs.with_mut(|sel| {
            sel.insert(core, tab_id);
        });
        m.workspace.with_mut(|ws| {
            ws.owner_selected_tab = Some(tab_id);
        });
        publish_workspace_snapshot(m);
    });
}

fn close_user_tab(model: Model<BrowserModel>, core: Actor, tab_id: TabId) {
    model.with(|m| {
        m.workspace.with_mut(|ws| {
            ws.tabs.retain(|t| !(t.id == tab_id && t.session == core));
            if ws.owner_selected_tab == Some(tab_id) {
                ws.owner_selected_tab = ws
                    .tabs
                    .iter()
                    .rev()
                    .find(|t| t.session == core)
                    .map(|t| t.id);
            }
        });
        m.mounts.with_mut(|mounts| {
            mounts.remove(&tab_id);
        });
        let replacement = m.workspace.with(|ws| {
            ws.tabs
                .iter()
                .rev()
                .find(|t| t.session == core)
                .map(|t| t.id)
        });
        m.user_selected_tabs.with_mut(|sel| match replacement {
            Some(next) => {
                sel.insert(core, next);
            }
            None => {
                sel.remove(&core);
            }
        });
        publish_workspace_snapshot(m);
    });
}

fn set_human_takeover(model: Model<BrowserModel>, core: Actor, tab_id: TabId, takeover: bool) {
    model.with(|m| {
        m.workspace.with_mut(|ws| {
            if let Some(tab) = ws
                .tabs
                .iter_mut()
                .find(|t| t.id == tab_id && t.session == core)
            {
                tab.human_takeover = takeover;
                if !takeover {
                    // Fence pre-takeover agent refs because the user may have mutated the DOM.
                    tab.snapshot_epoch = tab.snapshot_epoch.saturating_add(1);
                }
            }
        });
        publish_workspace_snapshot(m);
    });
}

fn navigate_user_tab(model: Model<BrowserModel>, core: Actor, tab_id: TabId, raw_input: &str) {
    let Some(url) = resolve_omnibox_input(raw_input) else {
        model.with(|m| {
            m.banners.with_mut(|b| {
                b.insert(
                    core,
                    "Only http://, https://, and about:blank destinations are allowed.".into(),
                );
            });
        });
        return;
    };
    model.with(|m| {
        m.banners.with_mut(|b| {
            b.remove(&core);
        });
        m.workspace.with_mut(|ws| {
            if let Some(tab) = ws
                .tabs
                .iter_mut()
                .find(|t| t.id == tab_id && t.session == core)
            {
                tab.url = url.clone();
                tab.loading = url != "about:blank";
                tab.snapshot_epoch = tab.snapshot_epoch.saturating_add(1);
            }
        });
        publish_workspace_snapshot(m);
    });
    bump_omnibox_for_tab(model, core, tab_id, &url);
    #[cfg(not(target_family = "wasm"))]
    {
        if let Some(controller) = model.with(|m| {
            m.mounts
                .with(|mounts| mounts.get(&tab_id).map(|e| e.controller))
        }) {
            let _ = controller.load_url(url);
        }
    }
}

/// Extracts the active tab's page Markdown (`@page`), registers it via `Backend::attach_text`,
/// and notifies `on_attached` (plus queues it on [`BrowserModel`]).
pub fn attach_active_page_to_chat(
    model: Model<BrowserModel>,
    core: Actor,
    on_attached: Option<CallbackWith<AttachedPage>>,
) {
    let Some(tab) = active_session_tab(model, core) else {
        return;
    };
    spawn_local(async move {
        let (title, url, markdown) = extract_tab_markdown(model, tab.id, &tab).await;
        let display_title = if title.trim().is_empty() {
            url.clone()
        } else {
            title.clone()
        };
        let formatted = format!(
            "# @page: {}\nURL: {}\n\n{}",
            display_title.trim(),
            url.trim(),
            markdown.trim()
        );
        let Ok(attachment_id) = with_backend(|b| b.attach_text(&formatted)) else {
            return;
        };
        let display_name = I18N.format(
            "browser-attach-page-name",
            [("title", display_title.clone().into())],
        );
        let attached = AttachedPage {
            session: core,
            tab_id: tab.id,
            title: display_title,
            url,
            attachment_id,
            display_name,
            markdown: formatted,
        };
        model.with(|m| {
            m.pending_attachments.with_mut(|map| {
                map.entry(core).or_default().push(attached.clone());
            });
            m.banners.with_mut(|b| {
                b.insert(core, I18N.text("browser-attached-notice"));
            });
        });
        if let Some(cb) = on_attached {
            cb.call(attached);
        }
    })
    .detach();
}

async fn extract_tab_markdown(
    model: Model<BrowserModel>,
    tab_id: TabId,
    fallback_tab: &TabState,
) -> (String, String, String) {
    #[cfg(not(target_family = "wasm"))]
    {
        let controller = model.with(|m| {
            m.mounts.with(|mounts| {
                mounts
                    .get(&tab_id)
                    .filter(|e| e.ready)
                    .map(|e| e.controller)
            })
        });
        if let Some(controller) = controller
            && let Ok(raw) = controller.evaluate(ActScript::extract_markdown()).await
            && let Ok(payload) = decode_eval_json::<JsMarkdownPayload>(&raw)
            && payload.ok
        {
            let title = if payload.title.is_empty() {
                fallback_tab.title.clone()
            } else {
                payload.title
            };
            let url = if payload.url.is_empty() {
                fallback_tab.url.clone()
            } else {
                payload.url
            };
            let body = if payload.markdown.is_empty() {
                format!("(Page at {url})")
            } else {
                payload.markdown
            };
            return (title, url, body);
        }
    }
    #[cfg(target_family = "wasm")]
    let _ = (model, tab_id);

    (
        fallback_tab.title.clone(),
        fallback_tab.url.clone(),
        format!("(Page reference: {})", fallback_tab.url),
    )
}

// ============================================================================
// UI-Thread BrowserBridge Worker (`spawn_local` + `tessera_ui::sleep` ONLY)
// ============================================================================

async fn drive_browser_bridge(model: Model<BrowserModel>) {
    let endpoint = model.with(|m| m.bridge.endpoint.clone());
    loop {
        while let Some(command) = endpoint.next_command() {
            if endpoint.is_cancelled(command.ticket_id) {
                continue;
            }
            let output = execute_agent_command(model, &command).await;
            let snapshot = model.with(|m| m.workspace.get());
            endpoint.complete(command.ticket_id, output, Some(snapshot));
        }
        tessera_ui::sleep(Duration::from_millis(25)).await;
    }
}

fn set_tab_agent_busy(model: Model<BrowserModel>, session: Actor, tab_id: TabId, busy: bool) {
    model.with(|m| {
        m.workspace.with_mut(|ws| {
            if let Some(tab) = ws
                .tabs
                .iter_mut()
                .find(|t| t.id == tab_id && t.session == session)
            {
                tab.agent_busy = busy;
            }
        });
        publish_workspace_snapshot(m);
    });
}

async fn execute_agent_command(
    model: Model<BrowserModel>,
    command: &BrowserCommand,
) -> BrowserStepOutput {
    let caller_session = command.session;

    // Non-DOM session tab listing & selection: never touches foreign tabs or user focus/selection.
    if matches!(command.call, BrowserCall::Tabs) {
        let tabs = session_tabs(model, caller_session);
        let mut hud = format!("Session tabs: {}\n", tabs.len());
        for t in &tabs {
            hud.push_str(&format!(
                "- Tab #{} | Epoch: {} | Takeover: {} | URL: {}\n",
                t.id, t.snapshot_epoch, t.human_takeover, t.url
            ));
        }
        return BrowserStepOutput::Tabs { tabs, hud };
    }

    if let BrowserCall::SelectTab { tab_id } = command.call {
        let ws = model.with(|m| m.workspace.get());
        match admit_call(caller_session, &ws, &command.call) {
            Verdict::Refused(reason) => {
                return BrowserStepOutput::Refused {
                    reason,
                    message: reason.explain().to_owned(),
                    tab: find_tab(&ws, tab_id)
                        .filter(|t| t.session == caller_session)
                        .cloned(),
                };
            }
            Verdict::Admitted(_) => {
                let updated_tab = model.with(|m| {
                    let next_ws =
                        apply_agent_select_tab(caller_session, &m.workspace.get(), tab_id);
                    let tab = find_tab(&next_ws, tab_id).cloned();
                    m.workspace.set(next_ws);
                    publish_workspace_snapshot(m);
                    tab
                });
                let Some(tab) = updated_tab else {
                    return BrowserStepOutput::Refused {
                        reason: RefusalReason::TabNotFound,
                        message: RefusalReason::TabNotFound.explain().to_owned(),
                        tab: None,
                    };
                };
                let hud = format!(
                    "Selected Tab #{} as active agent tab (Epoch: {}, URL: {}).",
                    tab.id, tab.snapshot_epoch, tab.url
                );
                return BrowserStepOutput::Executed {
                    hud,
                    payload: json!({"selected_tab_id": tab.id, "epoch": tab.snapshot_epoch}),
                    tab,
                };
            }
        }
    }

    let ws_before = model.with(|m| m.workspace.get());
    let verdict = admit_call(caller_session, &ws_before, &command.call);
    let plan = match verdict {
        Verdict::Admitted(plan) => plan,
        Verdict::Refused(reason) => {
            let tab_hint = match &command.call {
                BrowserCall::Snapshot { tab_id }
                | BrowserCall::Click { tab_id, .. }
                | BrowserCall::Fill { tab_id, .. }
                | BrowserCall::Press { tab_id, .. }
                | BrowserCall::Scroll { tab_id, .. }
                | BrowserCall::Back { tab_id }
                | BrowserCall::Forward { tab_id }
                | BrowserCall::Reload { tab_id }
                | BrowserCall::Evaluate { tab_id, .. } => tab_id
                    .and_then(|id| find_tab(&ws_before, id))
                    .filter(|t| t.session == caller_session)
                    .cloned(),
                BrowserCall::CloseTab { tab_id } => find_tab(&ws_before, *tab_id)
                    .filter(|t| t.session == caller_session)
                    .cloned(),
                BrowserCall::Open { tab_id, .. } => tab_id
                    .and_then(|id| find_tab(&ws_before, id))
                    .filter(|t| t.session == caller_session)
                    .cloned(),
                BrowserCall::Tabs | BrowserCall::SelectTab { .. } => None,
            };
            return BrowserStepOutput::Refused {
                reason,
                message: reason.explain().to_owned(),
                tab: tab_hint,
            };
        }
    };

    match plan {
        AdmittedPlan::OpenNewTab {
            session,
            normalized_url,
        } => execute_agent_open_new_tab(model, session, &normalized_url).await,
        AdmittedPlan::ActOnTab { tab, action } => {
            execute_agent_act_on_tab(model, caller_session, tab, &action).await
        }
    }
}

async fn execute_agent_open_new_tab(
    model: Model<BrowserModel>,
    caller_session: Actor,
    normalized_url: &str,
) -> BrowserStepOutput {
    if !allowed_url(normalized_url) {
        return BrowserStepOutput::Refused {
            reason: RefusalReason::UnsafeUrl,
            message: RefusalReason::UnsafeUrl.explain().to_owned(),
            tab: None,
        };
    }

    // Create tab and mount entry WITHOUT modifying `owner_selected_tab`, `user_selected_tabs`,
    // or `owner_focused` (`DL.AgentBrowser.ownerFocusAndSelectionPreserved`).
    let tab_id = model.with(|m| {
        let current_ws = m.workspace.get();
        let id = next_tab_id(&current_ws);
        m.mounts.with_mut(|mounts| {
            mounts.insert(
                id,
                MountedTab::new(id, caller_session, normalized_url.to_owned()),
            );
        });
        let initial_obs = TabObservation {
            url: normalized_url.to_owned(),
            title: String::new(),
            loading: normalized_url != "about:blank",
            can_go_back: false,
            can_go_forward: false,
            dom_mutated: true,
        };
        let mut next_ws = apply_agent_open_tab(caller_session, &current_ws, &initial_obs, Some(id));
        if let Some(created) = next_ws.tabs.iter_mut().find(|t| t.id == id) {
            created.agent_busy = true;
        }
        m.workspace.set(next_ws);
        publish_workspace_snapshot(m);
        id
    });
    bump_omnibox_for_tab(model, caller_session, tab_id, normalized_url);

    // Wait for native WebView mount + initial load settle, then capture epoch=1 AX snapshot.
    wait_for_tab_ready_and_load(model, tab_id, 0, Duration::from_millis(4500)).await;
    let settled = capture_tab_snapshot(model, caller_session, tab_id, 1, None).await;
    set_tab_agent_busy(model, caller_session, tab_id, false);
    settled
}

async fn execute_agent_act_on_tab(
    model: Model<BrowserModel>,
    caller_session: Actor,
    tab_id: TabId,
    action: &Action,
) -> BrowserStepOutput {
    if let Action::CloseTab { tab } = action {
        let closed_tab = model.with(|m| {
            let ws = m.workspace.get();
            let existing = find_tab(&ws, *tab).cloned();
            let next_ws = apply_agent_close_tab(caller_session, &ws, *tab);
            m.workspace.set(next_ws);
            m.mounts.with_mut(|mounts| {
                mounts.remove(tab);
            });
            publish_workspace_snapshot(m);
            existing
        });
        let Some(mut closed) = closed_tab else {
            return BrowserStepOutput::Refused {
                reason: RefusalReason::TabNotFound,
                message: RefusalReason::TabNotFound.explain().to_owned(),
                tab: None,
            };
        };
        closed.snapshot_epoch = closed.snapshot_epoch.saturating_add(1);
        let hud = format!("Closed Tab #{}.", closed.id);
        return BrowserStepOutput::Executed {
            tab: closed,
            hud,
            payload: json!({"closed": true}),
        };
    }

    #[cfg(target_family = "wasm")]
    {
        let _ = (model, caller_session, tab_id, action);
        return BrowserStepOutput::Failed {
            message: "Cross-origin WebView DOM automation is unavailable in a web browser tab."
                .into(),
        };
    }

    #[cfg(not(target_family = "wasm"))]
    {
        set_tab_agent_busy(model, caller_session, tab_id, true);
        wait_for_tab_ready(model, tab_id, Duration::from_millis(2500)).await;

        let Some((controller, prev_rev, prev_tab)) = model.with(|m| {
            let mount = m.mounts.with(|mounts| mounts.get(&tab_id).cloned())?;
            let tab = m
                .workspace
                .with(|ws| find_tab(ws, tab_id).cloned())
                .filter(|t| t.session == caller_session)?;
            Some((mount.controller, mount.load_revision, tab))
        }) else {
            set_tab_agent_busy(model, caller_session, tab_id, false);
            return BrowserStepOutput::Refused {
                reason: RefusalReason::TabNotFound,
                message: RefusalReason::TabNotFound.explain().to_owned(),
                tab: None,
            };
        };

        // Re-verify human takeover immediately before touching the live WebView.
        if action.is_mutating() && prev_tab.human_takeover {
            set_tab_agent_busy(model, caller_session, tab_id, false);
            return BrowserStepOutput::Refused {
                reason: RefusalReason::HumanTakeover,
                message: RefusalReason::HumanTakeover.explain().to_owned(),
                tab: Some(prev_tab),
            };
        }

        let result = match action {
            Action::Snapshot { .. } => {
                capture_tab_snapshot(model, caller_session, tab_id, prev_tab.snapshot_epoch, None)
                    .await
            }
            Action::OpenUrl { url, .. } => {
                let Some(normalized) = normalize_url(url) else {
                    set_tab_agent_busy(model, caller_session, tab_id, false);
                    return BrowserStepOutput::Refused {
                        reason: RefusalReason::UnsafeUrl,
                        message: RefusalReason::UnsafeUrl.explain().to_owned(),
                        tab: Some(prev_tab),
                    };
                };
                if let Err(err) = controller.load_url(normalized.clone()) {
                    set_tab_agent_busy(model, caller_session, tab_id, false);
                    return BrowserStepOutput::Failed {
                        message: format!("Failed to load URL in WebView: {err}"),
                    };
                }
                bump_omnibox_for_tab(model, caller_session, tab_id, &normalized);
                wait_for_tab_ready_and_load(model, tab_id, prev_rev, Duration::from_millis(4500))
                    .await;
                flush_and_update_after_action(model, caller_session, tab_id, action, true, None)
                    .await
            }
            Action::NavigateHistory { back, .. } => {
                let nav_res = if *back {
                    controller.go_back()
                } else {
                    controller.go_forward()
                };
                if let Err(err) = nav_res {
                    set_tab_agent_busy(model, caller_session, tab_id, false);
                    return BrowserStepOutput::Failed {
                        message: format!("History navigation failed: {err}"),
                    };
                }
                wait_for_history_flush(
                    model,
                    tab_id,
                    controller,
                    prev_rev,
                    &prev_tab.url,
                    Duration::from_millis(2500),
                )
                .await;
                flush_and_update_after_action(model, caller_session, tab_id, action, true, None)
                    .await
            }
            Action::Reload { .. } => {
                if let Err(err) = controller.reload() {
                    set_tab_agent_busy(model, caller_session, tab_id, false);
                    return BrowserStepOutput::Failed {
                        message: format!("Page reload failed: {err}"),
                    };
                }
                wait_for_tab_ready_and_load(model, tab_id, prev_rev, Duration::from_millis(4000))
                    .await;
                flush_and_update_after_action(model, caller_session, tab_id, action, true, None)
                    .await
            }
            Action::Click { epoch, ref_id, .. } => {
                match controller.evaluate(ActScript::click(*epoch, *ref_id)).await {
                    Err(err) => BrowserStepOutput::Failed {
                        message: format!("Click evaluation failed: {err}"),
                    },
                    Ok(raw) => match decode_eval_json::<JsActPayload>(&raw) {
                        Err(err) => BrowserStepOutput::Failed {
                            message: format!("Invalid click response: {err}"),
                        },
                        Ok(payload) if !payload.ok => {
                            if let Some(reason) = payload.refusal_reason() {
                                BrowserStepOutput::Refused {
                                    reason,
                                    message: reason.explain().to_owned(),
                                    tab: Some(prev_tab),
                                }
                            } else {
                                BrowserStepOutput::Failed {
                                    message: payload
                                        .error
                                        .unwrap_or_else(|| "Click failed in page".into()),
                                }
                            }
                        }
                        Ok(payload) => {
                            if let Some(blank) = payload.blank_url.as_deref()
                                && let Some(safe_blank) = normalize_url(blank)
                            {
                                let _ = controller.load_url(safe_blank);
                            }
                            tessera_ui::sleep(Duration::from_millis(120)).await;
                            flush_and_update_after_action(
                                model,
                                caller_session,
                                tab_id,
                                action,
                                payload.dom_mutated,
                                None,
                            )
                            .await
                        }
                    },
                }
            }
            Action::Fill {
                epoch,
                ref_id,
                text,
                submit,
                ..
            } => {
                match controller
                    .evaluate(ActScript::fill(*epoch, *ref_id, text, *submit))
                    .await
                {
                    Err(err) => BrowserStepOutput::Failed {
                        message: format!("Fill evaluation failed: {err}"),
                    },
                    Ok(raw) => match decode_eval_json::<JsActPayload>(&raw) {
                        Err(err) => BrowserStepOutput::Failed {
                            message: format!("Invalid fill response: {err}"),
                        },
                        Ok(payload) if !payload.ok => {
                            if let Some(reason) = payload.refusal_reason() {
                                BrowserStepOutput::Refused {
                                    reason,
                                    message: reason.explain().to_owned(),
                                    tab: Some(prev_tab),
                                }
                            } else {
                                BrowserStepOutput::Failed {
                                    message: payload
                                        .error
                                        .unwrap_or_else(|| "Fill failed in page".into()),
                                }
                            }
                        }
                        Ok(payload) => {
                            if *submit {
                                tessera_ui::sleep(Duration::from_millis(150)).await;
                            }
                            flush_and_update_after_action(
                                model,
                                caller_session,
                                tab_id,
                                action,
                                payload.dom_mutated,
                                None,
                            )
                            .await
                        }
                    },
                }
            }
            Action::Press { key, .. } => match controller.evaluate(ActScript::press(key)).await {
                Err(err) => BrowserStepOutput::Failed {
                    message: format!("Key press evaluation failed: {err}"),
                },
                Ok(raw) => match decode_eval_json::<JsActPayload>(&raw) {
                    Err(err) => BrowserStepOutput::Failed {
                        message: format!("Invalid key press response: {err}"),
                    },
                    Ok(payload) if !payload.ok => BrowserStepOutput::Failed {
                        message: payload
                            .error
                            .unwrap_or_else(|| "Key press failed in page".into()),
                    },
                    Ok(payload) => {
                        tessera_ui::sleep(Duration::from_millis(60)).await;
                        flush_and_update_after_action(
                            model,
                            caller_session,
                            tab_id,
                            action,
                            payload.dom_mutated,
                            None,
                        )
                        .await
                    }
                },
            },
            Action::Scroll { dy, ref_id, .. } => {
                match controller.evaluate(ActScript::scroll(*dy, *ref_id)).await {
                    Err(err) => BrowserStepOutput::Failed {
                        message: format!("Scroll evaluation failed: {err}"),
                    },
                    Ok(raw) => match decode_eval_json::<JsActPayload>(&raw) {
                        Err(err) => BrowserStepOutput::Failed {
                            message: format!("Invalid scroll response: {err}"),
                        },
                        Ok(payload) if !payload.ok => {
                            if let Some(reason) = payload.refusal_reason() {
                                BrowserStepOutput::Refused {
                                    reason,
                                    message: reason.explain().to_owned(),
                                    tab: Some(prev_tab),
                                }
                            } else {
                                BrowserStepOutput::Failed {
                                    message: payload
                                        .error
                                        .unwrap_or_else(|| "Scroll failed in page".into()),
                                }
                            }
                        }
                        Ok(payload) => {
                            flush_and_update_after_action(
                                model,
                                caller_session,
                                tab_id,
                                action,
                                payload.dom_mutated,
                                None,
                            )
                            .await
                        }
                    },
                }
            }
            Action::Evaluate { script, .. } => {
                match controller.evaluate(ActScript::evaluate(script)).await {
                    Err(err) => BrowserStepOutput::Failed {
                        message: format!("Script evaluation failed: {err}"),
                    },
                    Ok(raw) => match decode_eval_json::<JsEvalPayload>(&raw) {
                        Err(err) => BrowserStepOutput::Failed {
                            message: format!("Invalid script evaluation response: {err}"),
                        },
                        Ok(payload) if !payload.ok => BrowserStepOutput::Failed {
                            message: payload
                                .error
                                .unwrap_or_else(|| "JavaScript exception during evaluate".into()),
                        },
                        Ok(payload) => {
                            let eval_text = payload.result.unwrap_or_default();
                            flush_and_update_after_action(
                                model,
                                caller_session,
                                tab_id,
                                action,
                                true,
                                Some(eval_text),
                            )
                            .await
                        }
                    },
                }
            }
            Action::CloseTab { .. } => unreachable!("handled before native dispatch"),
        };

        set_tab_agent_busy(model, caller_session, tab_id, false);
        result
    }
}

#[cfg(not(target_family = "wasm"))]
async fn wait_for_tab_ready(model: Model<BrowserModel>, tab_id: TabId, max_wait: Duration) {
    let steps = (max_wait.as_millis() / 30).max(1);
    for _ in 0..steps {
        let ready = model.with(|m| {
            m.mounts.with(|mounts| {
                mounts
                    .get(&tab_id)
                    .is_some_and(|e| e.ready || e.controller.is_ready())
            })
        });
        if ready {
            return;
        }
        tessera_ui::sleep(Duration::from_millis(30)).await;
    }
}

async fn wait_for_tab_ready_and_load(
    model: Model<BrowserModel>,
    tab_id: TabId,
    prev_revision: u64,
    max_wait: Duration,
) {
    #[cfg(target_family = "wasm")]
    {
        let _ = (model, tab_id, prev_revision, max_wait);
        return;
    }
    #[cfg(not(target_family = "wasm"))]
    {
        wait_for_tab_ready(model, tab_id, Duration::from_millis(1500)).await;
        let steps = (max_wait.as_millis() / 40).max(1);
        for _ in 0..steps {
            let done = model.with(|m| {
                let rev_advanced = m.mounts.with(|mounts| {
                    mounts
                        .get(&tab_id)
                        .is_some_and(|e| e.load_revision > prev_revision)
                });
                let not_loading = m
                    .workspace
                    .with(|ws| find_tab(ws, tab_id).is_some_and(|t| !t.loading));
                rev_advanced && not_loading
            });
            if done {
                return;
            }
            tessera_ui::sleep(Duration::from_millis(40)).await;
        }
    }
}

/// Satisfies `PlatformAssumptions.historyFlushSynchronous`: waits for history traversal to settle
/// and verifies `document.readyState` + synchronous `location.href` / `document.title` before
/// updating `TabState`.
#[cfg(not(target_family = "wasm"))]
async fn wait_for_history_flush(
    model: Model<BrowserModel>,
    tab_id: TabId,
    controller: WebViewController,
    prev_revision: u64,
    prev_url: &str,
    max_wait: Duration,
) {
    let steps = (max_wait.as_millis() / 40).max(1);
    for _ in 0..steps {
        tessera_ui::sleep(Duration::from_millis(40)).await;
        let rev_advanced = model.with(|m| {
            m.mounts.with(|mounts| {
                mounts
                    .get(&tab_id)
                    .is_some_and(|e| e.load_revision > prev_revision)
            })
        });
        let native_url = controller.url().unwrap_or_default();
        if (rev_advanced || (!native_url.is_empty() && native_url != prev_url))
            && let Ok(raw) = controller.evaluate(ActScript::flush_state()).await
            && let Ok(flushed) = decode_eval_json::<JsFlushPayload>(&raw)
            && flushed.ok
            && matches!(flushed.ready_state.as_str(), "interactive" | "complete")
        {
            return;
        }
    }
}

#[cfg(not(target_family = "wasm"))]
async fn flush_and_update_after_action(
    model: Model<BrowserModel>,
    caller_session: Actor,
    tab_id: TabId,
    action: &Action,
    dom_mutated: bool,
    eval_output: Option<String>,
) -> BrowserStepOutput {
    let Some(controller) = model.with(|m| {
        m.mounts
            .with(|mounts| mounts.get(&tab_id).map(|e| e.controller))
    }) else {
        return BrowserStepOutput::Refused {
            reason: RefusalReason::TabNotFound,
            message: RefusalReason::TabNotFound.explain().to_owned(),
            tab: None,
        };
    };

    let flushed = match controller.evaluate(ActScript::flush_state()).await {
        Ok(raw) => decode_eval_json::<JsFlushPayload>(&raw).ok(),
        Err(_) => None,
    };

    let actual_url = flushed
        .as_ref()
        .filter(|f| f.ok && !f.url.is_empty())
        .map(|f| f.url.clone())
        .or_else(|| controller.url().ok())
        .unwrap_or_else(|| "about:blank".into());
    let actual_title = flushed
        .as_ref()
        .filter(|f| f.ok)
        .map(|f| f.title.clone())
        .unwrap_or_default();
    let loading = flushed
        .as_ref()
        .is_some_and(|f| f.ok && f.ready_state == "loading");
    let can_go_back = controller.can_go_back().unwrap_or(false);
    let can_go_forward = controller.can_go_forward().unwrap_or(false);

    let obs = TabObservation {
        url: actual_url.clone(),
        title: actual_title,
        loading,
        can_go_back,
        can_go_forward,
        dom_mutated,
    };

    let next_epoch = model.with(|m| {
        let next_ws = apply_agent_tab_update(
            caller_session,
            &m.workspace.get(),
            tab_id,
            action,
            &obs,
            false,
        );
        let epoch = find_tab(&next_ws, tab_id)
            .map(|t| t.snapshot_epoch)
            .unwrap_or(1);
        m.workspace.set(next_ws);
        publish_workspace_snapshot(m);
        epoch
    });
    bump_omnibox_for_tab(model, caller_session, tab_id, &actual_url);

    capture_tab_snapshot(model, caller_session, tab_id, next_epoch, eval_output).await
}

async fn capture_tab_snapshot(
    model: Model<BrowserModel>,
    caller_session: Actor,
    tab_id: TabId,
    target_epoch: SnapshotEpoch,
    eval_output: Option<String>,
) -> BrowserStepOutput {
    #[cfg(target_family = "wasm")]
    {
        let _ = (model, caller_session, tab_id, target_epoch, eval_output);
        return BrowserStepOutput::Failed {
            message: "Cross-origin WebView DOM automation is unavailable in a web browser tab."
                .into(),
        };
    }

    #[cfg(not(target_family = "wasm"))]
    {
        let Some(controller) = model.with(|m| {
            m.mounts
                .with(|mounts| mounts.get(&tab_id).map(|e| e.controller))
        }) else {
            return BrowserStepOutput::Refused {
                reason: RefusalReason::TabNotFound,
                message: RefusalReason::TabNotFound.explain().to_owned(),
                tab: None,
            };
        };

        let snap = match controller.evaluate(snapshot_script(target_epoch)).await {
            Ok(raw) => decode_eval_json::<JsSnapshotPayload>(&raw).ok(),
            Err(_) => None,
        };

        let can_go_back = controller.can_go_back().unwrap_or(false);
        let can_go_forward = controller.can_go_forward().unwrap_or(false);
        let fallback_url = controller
            .url()
            .unwrap_or_else(|_| "about:blank".to_owned());

        let (url, title, scroll, raw_nodes, console) = match snap {
            Some(p) if p.ok => (
                if p.url.is_empty() {
                    fallback_url
                } else {
                    p.url
                },
                p.title,
                p.scroll,
                p.nodes,
                p.console,
            ),
            _ => (
                fallback_url,
                String::new(),
                ScrollViewport::default(),
                Vec::new(),
                Vec::new(),
            ),
        };

        let updated_tab = model.with(|m| {
            let mut out = None;
            m.workspace.with_mut(|ws| {
                if let Some(t) = ws
                    .tabs
                    .iter_mut()
                    .find(|t| t.id == tab_id && t.session == caller_session)
                {
                    t.url = url.clone();
                    if !title.is_empty() || t.title.is_empty() {
                        t.title = title.clone();
                    }
                    t.can_go_back = can_go_back;
                    t.can_go_forward = can_go_forward;
                    t.snapshot_epoch = target_epoch;
                    t.agent_busy = false;
                    out = Some(t.clone());
                }
            });
            publish_workspace_snapshot(m);
            out
        });

        let Some(tab) = updated_tab else {
            return BrowserStepOutput::Refused {
                reason: RefusalReason::TabNotFound,
                message: RefusalReason::TabNotFound.explain().to_owned(),
                tab: None,
            };
        };

        let total_nodes = raw_nodes.len();
        let projected = budget_nodes(DEFAULT_MAX_AX_NODES, &raw_nodes);
        let hud = format_untrusted_hud(&HudObservation {
            tab: &tab,
            scroll: &scroll,
            total_nodes,
            projected_nodes: &projected,
            console_errors: &console,
            evaluation: eval_output.as_deref(),
        });

        let payload = json!({
            "scroll": scroll,
            "total_elements": total_nodes,
            "shown_elements": projected.len(),
            "elements": projected,
            "console_errors": console,
            "evaluation": eval_output,
        });

        BrowserStepOutput::Executed { tab, hud, payload }
    }
}

// ============================================================================
// BrowserDeckLayout: Zero-Unmount Background Tab & Closed-View Retention
// ============================================================================

/// Custom [`LayoutPolicy`] that measures every mounted tab WebView while ONLY calling
/// `place_child` on the single visible active tab when `visible == true`.
///
/// Keeping background tabs and closed browser views composed without `place_child`
/// preserves native WebView state, history, cookies, and JS contexts with 0ms show/hide
/// latency while drawing zero pixels outside the rectangular host clip box
/// (`PlatformAssumptions.viewportBoundsContained`).
#[derive(Clone, PartialEq, Eq)]
pub struct BrowserDeckLayout {
    pub visible: bool,
    pub active_index: Option<usize>,
    pub child_count: usize,
}

impl LayoutPolicy for BrowserDeckLayout {
    fn measure(&self, scope: &mut MeasureScope<'_>) -> Result<LayoutResult, MeasurementError> {
        let mut result = LayoutResult::default();
        let parent = scope.parent_constraint();
        let container_width = if self.visible {
            parent.width().clamp(Px::ZERO)
        } else {
            Px::ZERO
        };
        let container_height = if self.visible {
            parent.height().clamp(Px::ZERO)
        } else {
            Px::ZERO
        };

        let measure_w = if container_width > Px::ZERO {
            container_width
        } else {
            Px(FALLBACK_HIDDEN_WIDTH_PX)
        };
        let measure_h = if container_height > Px::ZERO {
            container_height
        } else {
            Px(FALLBACK_HIDDEN_HEIGHT_PX)
        };
        let child_constraint = Constraint::new(
            AxisConstraint::exact(measure_w),
            AxisConstraint::exact(measure_h),
        );

        let children = scope.children();
        for (idx, &child) in children.iter().enumerate() {
            child.measure(scope, &child_constraint)?;
            if self.visible
                && self.active_index == Some(idx)
                && container_width > Px::ZERO
                && container_height > Px::ZERO
            {
                result.place_child(child, PxPosition::ZERO);
            }
        }

        Ok(result.with_size(ComputedData {
            width: container_width,
            height: container_height,
        }))
    }
}

#[tessera]
fn browser_viewport_deck(model: Model<BrowserModel>, visible: bool, core: Option<Actor>) {
    #[cfg(not(target_family = "wasm"))]
    model.with(|m| {
        let current_urls: BTreeMap<TabId, String> = m
            .workspace
            .with(|ws| ws.tabs.iter().map(|t| (t.id, t.url.clone())).collect());
        m.mounts.with_mut(|mounts| {
            for (id, entry) in mounts.iter_mut() {
                if entry.ready && !entry.controller.is_ready() {
                    if let Some(url) = current_urls.get(id) {
                        entry.initial_url = url.clone();
                    }
                    entry.ready = false;
                }
            }
        });
    });

    let mounts_snapshot: Vec<MountedTab> =
        model.with(|m| m.mounts.with(|mounts| mounts.values().cloned().collect()));
    let active_tab = core.and_then(|c| active_session_tab(model, c).map(|t| (c, t.id)));
    let active_index = active_tab.and_then(|(c, id)| {
        mounts_snapshot
            .iter()
            .position(|entry| entry.tab_id == id && entry.session == c)
    });

    let deck_modifier = if visible {
        Modifier::new()
            .fill_max_size()
            .clip_to_bounds()
            .on_layout_coordinates(move |coords: LayoutCoordinates| {
                let b = coords.window_bounds();
                model.with(|m| {
                    m.deck_bounds.set_if_changed(ViewportRect {
                        x: b.x.floor() as i64,
                        y: b.y.floor() as i64,
                        width: b.width.max(0.0).ceil() as u64,
                        height: b.height.max(0.0).ceil() as u64,
                    });
                });
            })
    } else {
        Modifier::new().size(Dp::ZERO, Dp::ZERO).clip_to_bounds()
    };

    layout(BrowserDeckLayout {
        visible,
        active_index,
        child_count: mounts_snapshot.len(),
    })
    .modifier(deck_modifier)
    .child(move || {
        for entry in &mounts_snapshot {
            let tab_id = entry.tab_id;
            let tab_session = entry.session;
            let initial_url = entry.initial_url.clone();
            #[cfg(not(target_family = "wasm"))]
            let controller = entry.controller;
            #[cfg(not(target_family = "wasm"))]
            let options = entry.options.clone();

            key(tab_id, move || {
                #[cfg(not(target_family = "wasm"))]
                {
                    webview(WebViewSource::url(initial_url.clone()))
                        .controller(controller)
                        .options(options.clone())
                        .on_event(move |event: WebViewEvent| {
                            handle_webview_event(model, tab_session, tab_id, controller, event);
                        })
                        .modifier(Modifier::new().fill_max_size());
                }
                #[cfg(target_family = "wasm")]
                {
                    let _ = (model, tab_session, initial_url);
                    wasm_preview_fallback(tab_id);
                }
            });
        }
    });
}

#[cfg(not(target_family = "wasm"))]
fn handle_webview_event(
    model: Model<BrowserModel>,
    tab_session: Actor,
    tab_id: TabId,
    controller: WebViewController,
    event: WebViewEvent,
) {
    match event {
        WebViewEvent::Ready => {
            model.with(|m| {
                m.mounts.with_mut(|mounts| {
                    if let Some(entry) = mounts.get_mut(&tab_id) {
                        entry.ready = true;
                    }
                });
            });
        }
        WebViewEvent::LoadStarted { url } => {
            let back = controller.can_go_back().unwrap_or(false);
            let fwd = controller.can_go_forward().unwrap_or(false);
            model.with(|m| {
                m.workspace.with_mut(|ws| {
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !url.is_empty() {
                            tab.url = url.clone();
                        }
                        tab.loading = true;
                        tab.can_go_back = back;
                        tab.can_go_forward = fwd;
                    }
                });
                publish_workspace_snapshot(m);
            });
            if !url.is_empty() {
                bump_omnibox_for_tab(model, tab_session, tab_id, &url);
            }
        }
        WebViewEvent::LoadFinished { url } => {
            let back = controller.can_go_back().unwrap_or(false);
            let fwd = controller.can_go_forward().unwrap_or(false);
            model.with(|m| {
                m.mounts.with_mut(|mounts| {
                    if let Some(entry) = mounts.get_mut(&tab_id) {
                        entry.ready = true;
                        entry.load_revision = entry.load_revision.wrapping_add(1);
                        entry.last_error = None;
                    }
                });
                m.workspace.with_mut(|ws| {
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        if !url.is_empty() {
                            tab.url = url.clone();
                        }
                        tab.loading = false;
                        tab.can_go_back = back;
                        tab.can_go_forward = fwd;
                    }
                });
                publish_workspace_snapshot(m);
            });
            if !url.is_empty() {
                bump_omnibox_for_tab(model, tab_session, tab_id, &url);
            }
        }
        WebViewEvent::TitleChanged { title } => {
            model.with(|m| {
                m.workspace.with_mut(|ws| {
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        tab.title = title.clone();
                    }
                });
                publish_workspace_snapshot(m);
            });
        }
        WebViewEvent::NewWindowRequested { url } => {
            if let Some(safe_url) = normalize_url(&url) {
                // Popup requested by page: open a scoped tab in the same session without stealing
                // focus if an Agent triggered it in the background.
                let is_user_viewing = model.with(|m| {
                    m.user_selected_tabs
                        .with(|sel| sel.get(&tab_session).copied() == Some(tab_id))
                });
                if is_user_viewing {
                    let _ = open_user_tab(model, tab_session, &safe_url);
                } else {
                    let _ = controller.load_url(safe_url);
                }
            }
        }
        WebViewEvent::NavigationBlocked { url } => {
            model.with(|m| {
                m.banners.with_mut(|b| {
                    b.insert(tab_session, format!("Blocked unsafe navigation: {url}"));
                });
            });
        }
        WebViewEvent::Error { error } => {
            model.with(|m| {
                m.mounts.with_mut(|mounts| {
                    if let Some(entry) = mounts.get_mut(&tab_id) {
                        entry.last_error = Some(error.to_string());
                    }
                });
                m.workspace.with_mut(|ws| {
                    if let Some(tab) = ws.tabs.iter_mut().find(|t| t.id == tab_id) {
                        tab.loading = false;
                    }
                });
                publish_workspace_snapshot(m);
            });
        }
        WebViewEvent::Message { .. } | WebViewEvent::DownloadRequested { .. } => {}
    }
}

#[cfg(target_family = "wasm")]
#[tessera]
fn wasm_preview_fallback(model: Model<BrowserModel>, tab_id: TabId) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let tab = model.with(|m| m.workspace.with(|ws| find_tab(ws, tab_id).cloned()));
    boxed()
        .modifier(
            Modifier::new()
                .fill_max_size()
                .background(theme.color_scheme.surface_container_lowest)
                .padding_all(Dp(24.0)),
        )
        .alignment(Alignment::Center)
        .children(move || {
            let url = tab
                .as_ref()
                .map(|t| t.url.clone())
                .unwrap_or_else(|| "about:blank".into());
            column()
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    icon()
                        .painter(outlined::LANGUAGE_SVG)
                        .size(Dp(36.0))
                        .tint(theme.color_scheme.primary);
                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    text(url)
                        .style(theme.typography.title_medium)
                        .color(theme.color_scheme.on_surface);
                    spacer().modifier(Modifier::new().height(Dp(8.0)));
                    text(I18N.text("browser-wasm-preview-note"))
                        .style(theme.typography.body_medium)
                        .color(theme.color_scheme.on_surface_variant);
                });
        });
}

// ============================================================================
// Responsive MD3 Browser Chrome (Desktop Split & Mobile Full-Workspace)
// ============================================================================

/// Compact toolbar toggle button to open or hide the session Browser panel.
#[tessera]
pub fn browser_toggle_button(model: Model<BrowserModel>, core: Actor) {
    ensure_bridge_worker(model);
    let open = is_browser_open(model, core);
    let tabs = session_tabs(model, core);
    let count = tabs.len();
    let agent_busy = tabs.iter().any(|t| t.agent_busy);
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let label = I18N.text(if open {
        "browser-toggle-close"
    } else {
        "browser-toggle-open"
    });

    if count > 0 || agent_busy {
        surface()
            .modifier(Modifier::new().height(Dp(36.0)))
            .shape(Shape::CAPSULE)
            .style(
                (if open {
                    theme.color_scheme.secondary_container
                } else {
                    theme.color_scheme.surface_container_high
                })
                .into(),
            )
            .clip_content(true)
            .accessibility_role(Role::Button)
            .accessibility_label(label)
            .on_click(move || toggle_browser(model, core))
            .child(move || {
                row()
                    .modifier(Modifier::new().padding_symmetric(Dp(12.0), Dp(6.0)))
                    .cross_axis_alignment(CrossAxisAlignment::Center)
                    .children(move || {
                        icon()
                            .painter(if agent_busy {
                                filled::SMART_TOY_SVG
                            } else {
                                outlined::LANGUAGE_SVG
                            })
                            .size(Dp(18.0))
                            .tint(if open {
                                theme.color_scheme.on_secondary_container
                            } else {
                                theme.color_scheme.on_surface_variant
                            });
                        spacer().modifier(Modifier::new().width(Dp(6.0)));
                        text(
                            I18N.format(
                                "browser-tabs-button",
                                [("count", count.to_string().into())],
                            ),
                        )
                        .style(theme.typography.label_large)
                        .color(if open {
                            theme.color_scheme.on_secondary_container
                        } else {
                            theme.color_scheme.on_surface
                        })
                        .single_line(true);
                    });
            });
    } else {
        icon_button()
            .standard()
            .round()
            .icon(outlined::LANGUAGE_SVG)
            .accessibility_label(label)
            .on_click(move || toggle_browser(model, core));
    }
}

/// Mount-once bridge host component attaching [`BrowserModel`]'s [`BrowserHostPort`] to `Backend`.
#[tessera]
pub fn browser_bridge_host(
    model: Model<BrowserModel>,
    on_attach: Option<CallbackWith<Arc<BrowserChannelPort>>>,
) {
    ensure_bridge_worker(model);
    let attached = remember(|| false);
    if !attached.get() {
        attached.set(true);
        if let Some(cb) = on_attach {
            cb.call(model.with(|m| m.bridge.port()));
        }
    }
}

/// Adaptive workspace container hosting Chat alongside the responsive Browser split/view while
/// keeping `browser_viewport_deck` at one invariant composition slot across desktop/mobile resizes,
/// open/close toggles, and local/remote session switches so `WebViewController` leases never collide.
#[tessera]
pub fn browser_workspace(
    model: Model<BrowserModel>,
    wide: bool,
    core: Option<Actor>,
    chat: Option<RenderSlot>,
    on_attach_page: Option<CallbackWith<AttachedPage>>,
) {
    ensure_bridge_worker(model);
    let open = core.is_some_and(|c| is_browser_open(model, c));
    let ratio = model
        .with(|m| m.split_ratio.get())
        .clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
    let container_width = remember(|| 1200.0_f32);
    let chat_slot = chat.unwrap_or_else(RenderSlot::empty);

    row()
        .modifier(
            Modifier::new()
                .fill_max_size()
                .on_layout_size_changed(move |size: PxSize| {
                    let w = size.width.to_f32();
                    if w > 1.0 {
                        container_width.set_if_changed(w);
                    }
                }),
        )
        .children(move || {
            let chat_slot = chat_slot.clone();
            key("chat_pane", move || {
                if wide || !open {
                    boxed()
                        .modifier(
                            Modifier::new()
                                .weight(if wide && open { 1.0 - ratio } else { 1.0 })
                                .fill_max_height(),
                        )
                        .children(move || chat_slot.render());
                }
            });

            key("split_divider", move || {
                if wide && open {
                    browser_split_divider(container_width.get());
                }
            });

            key("browser_host", move || {
                let host_modifier = if open {
                    Modifier::new()
                        .weight(if wide { ratio } else { 1.0 })
                        .fill_max_height()
                } else {
                    Modifier::new().size(Dp::ZERO, Dp::ZERO)
                };
                boxed().modifier(host_modifier).children(move || {
                    browser_pane(wide, open)
                        .core_optional(core)
                        .on_attach_page_optional(on_attach_page)
                        .on_close(move || {
                            if let Some(c) = core {
                                set_browser_open(model, c, false);
                            }
                        });
                });
            });
        });
}

/// Draggable vertical split divider for desktop (`wide == true`) chat + browser workspace.
#[tessera]
pub fn browser_split_divider(model: Model<BrowserModel>, total_width_px: f32) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let split_ratio = model.with(|m| m.split_ratio);
    let width_px = total_width_px.max(320.0);

    boxed()
        .modifier(
            Modifier::new()
                .width(Dp(12.0))
                .fill_max_height()
                .pointer_input_once(move |scope| {
                    divider_drag_gestures(scope, split_ratio, width_px)
                }),
        )
        .alignment(Alignment::Center)
        .children(move || {
            surface()
                .modifier(Modifier::new().width(Dp(4.0)).height(Dp(48.0)))
                .shape(Shape::CAPSULE)
                .style(theme.color_scheme.outline_variant.into())
                .clip_content(true)
                .accessibility_label(I18N.text("browser-divider-label"))
                .child(|| {});
        });
}

async fn divider_drag_gestures(
    mut scope: PointerInputScope,
    split_ratio: State<f32>,
    total_width_px: f32,
) {
    let mut active_drag: Option<(tessera_ui::PointerId, f32, f32)> = None;
    loop {
        let event = scope.await_pointer_event(PointerEventPass::Main).await;
        if event.is_cancelled() {
            return;
        }
        let inside = event.is_pointer_inside();
        let win_x = event.window_cursor_position.map(|p| p.x);
        for mut change in event.changes.iter().cloned() {
            let x = win_x.or_else(|| change.position().map(|p| p.x));
            match change.content {
                CursorEventContent::Pressed(PressKeyEventType::Left)
                    if inside && !change.is_consumed() =>
                {
                    if let Some(start_x) = x {
                        active_drag = Some((change.pointer_id, start_x, split_ratio.get()));
                        change.consume();
                    }
                }
                CursorEventContent::Moved(_)
                    if active_drag.is_some_and(|(id, _, _)| id == change.pointer_id) =>
                {
                    if let (Some((_, start_x, start_ratio)), Some(curr_x)) = (active_drag, x) {
                        let delta_ratio = (curr_x - start_x) / total_width_px.max(320.0);
                        let next =
                            (start_ratio - delta_ratio).clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
                        split_ratio.set_if_changed(next);
                        change.consume();
                    }
                }
                CursorEventContent::Released(PressKeyEventType::Left)
                    if active_drag.is_some_and(|(id, _, _)| id == change.pointer_id) =>
                {
                    active_drag = None;
                    change.consume();
                }
                CursorEventContent::Cancelled(_) => {
                    active_drag = None;
                }
                _ => {}
            }
        }
    }
}

/// Responsive MD3 Browser pane (`wide == true` desktop chrome; `wide == false` mobile full-workspace).
///
/// Outer `surface()` explicitly sets `.clip_content(false)` so native child WebViews are never
/// hidden by shaped rounded-corner clips; inner [`BrowserDeckLayout`] uses rectangular
/// `.clip_to_bounds()` exclusively, and `key("webview_deck")` keeps a single composition slot
/// across all responsive, open/closed, and session-switch states.
#[tessera]
pub fn browser_pane(
    model: Model<BrowserModel>,
    wide: bool,
    open: bool,
    core: Option<Actor>,
    on_attach_page: Option<CallbackWith<AttachedPage>>,
    on_close: Option<Callback>,
) {
    ensure_bridge_worker(model);
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let close_cb = match on_close {
        Some(cb) => cb,
        None => Callback::new(move || {
            if let Some(c) = core {
                set_browser_open(model, c, false);
            }
        }),
    };
    let tabs = core.map(|c| session_tabs(model, c)).unwrap_or_default();
    let active = core.and_then(|c| active_session_tab(model, c));
    let tab_sheet = remember(|| BottomSheetController::new(false));
    let has_active = active.is_some();
    let tab_count = tabs.len();

    let tabs_top = tabs.clone();
    let active_top = active.clone();
    let active_bottom = active.clone();
    let tabs_overlay = tabs.clone();
    let active_overlay = active.clone();

    key("pane_surface", move || {
        let surface_modifier = if open {
            Modifier::new().fill_max_size()
        } else {
            Modifier::new().size(Dp::ZERO, Dp::ZERO)
        };
        surface()
            .modifier(surface_modifier)
            .shape(if wide {
                Shape::rounded_rectangle(Dp(16.0))
            } else {
                Shape::RECTANGLE
            })
            .style(
                (if wide {
                    theme.color_scheme.surface_container_low
                } else {
                    theme.color_scheme.surface
                })
                .into(),
            )
            .clip_content(false)
            .block_input(false)
            .child(move || {
                let col_modifier = if open {
                    Modifier::new().fill_max_size()
                } else {
                    Modifier::new().size(Dp::ZERO, Dp::ZERO)
                };
                let tabs_top = tabs_top.clone();
                let active_top = active_top.clone();
                let active_bottom = active_bottom.clone();
                column().modifier(col_modifier).children(move || {
                    let tabs_top = tabs_top.clone();
                    let active_top = active_top.clone();
                    key("top_chrome", move || {
                        if open && let Some(c) = core {
                            if wide {
                                desktop_top_chrome(c, tabs_top, close_cb)
                                    .active_optional(active_top)
                                    .on_attach_page_optional(on_attach_page);
                            } else {
                                mobile_top_chrome(c, close_cb).active_optional(active_top);
                            }
                        }
                    });

                    key("viewport_slot", move || {
                        let slot_modifier = if open {
                            Modifier::new().weight(1.0).fill_max_width()
                        } else {
                            Modifier::new().size(Dp::ZERO, Dp::ZERO)
                        };
                        boxed().modifier(slot_modifier).children(move || {
                            key("webview_deck", move || {
                                browser_viewport_deck(open && has_active).core_optional(core);
                            });
                            key("empty_placeholder", move || {
                                if open
                                    && !has_active
                                    && let Some(c) = core
                                {
                                    empty_browser_placeholder(c);
                                }
                            });
                        });
                    });

                    let active_bottom = active_bottom.clone();
                    key("bottom_chrome", move || {
                        if open
                            && !wide
                            && let Some(c) = core
                        {
                            mobile_bottom_chrome(c, tab_sheet, tab_count)
                                .active_optional(active_bottom)
                                .on_attach_page_optional(on_attach_page);
                        }
                    });
                });
            });
    });

    key("mobile_overlays", move || {
        if open
            && !wide
            && let Some(c) = core
        {
            mobile_browser_overlays(c, close_cb, tab_sheet, tabs_overlay.clone())
                .active_optional(active_overlay.clone());
        }
    });
}

#[tessera]
fn desktop_top_chrome(
    core: Actor,
    tabs: Vec<TabState>,
    close_pane: Callback,
    active: Option<TabState>,
    on_attach_page: Option<CallbackWith<AttachedPage>>,
) {
    column()
        .modifier(Modifier::new().fill_max_width())
        .children(move || {
            desktop_tab_strip(core, tabs.clone(), close_pane)
                .active_id_optional(active.as_ref().map(|t| t.id));
            desktop_omnibox_bar(core)
                .active_optional(active.clone())
                .on_attach_page_optional(on_attach_page);
            loading_and_takeover_strip(core).active_optional(active.clone());
        });
}

#[tessera]
fn desktop_tab_strip(
    model: Model<BrowserModel>,
    core: Actor,
    tabs: Vec<TabState>,
    close_pane: Callback,
    active_id: Option<TabId>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    row()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(Dp(8.0), Dp(6.0)),
        )
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            let tabs_for_list = tabs.clone();
            let keys_for_list = tabs.clone();
            lazy_row()
                .modifier(Modifier::new().weight(1.0).height(Dp(36.0)))
                .item_spacing(Dp(6.0))
                .items_with_key(
                    tabs_for_list.len(),
                    move |i| keys_for_list[i].id,
                    move |i| {
                        let tab = tabs_for_list[i].clone();
                        let tab_id = tab.id;
                        let is_selected = active_id == Some(tab_id);
                        let raw_title = if tab.title.trim().is_empty() {
                            if tab.url == "about:blank" || tab.url.is_empty() {
                                I18N.text("browser-untitled-tab")
                            } else {
                                tab.url.clone()
                            }
                        } else {
                            tab.title.clone()
                        };
                        let close_label =
                            I18N.format("browser-close-tab", [("title", raw_title.clone().into())]);
                        let pill_bg = if is_selected {
                            theme.color_scheme.secondary_container
                        } else {
                            theme.color_scheme.surface_container_high
                        };
                        let pill_fg = if is_selected {
                            theme.color_scheme.on_secondary_container
                        } else {
                            theme.color_scheme.on_surface_variant
                        };
                        surface()
                            .modifier(Modifier::new().height(Dp(34.0)))
                            .shape(Shape::CAPSULE)
                            .style(pill_bg.into())
                            .clip_content(true)
                            .accessibility_role(Role::Tab)
                            .accessibility_label(raw_title.clone())
                            .on_click(move || select_user_tab(model, core, tab_id))
                            .child(move || {
                                let title_display = if raw_title.chars().count() > 22 {
                                    let short: String = raw_title.chars().take(21).collect();
                                    format!("{short}…")
                                } else {
                                    raw_title.clone()
                                };
                                row()
                                    .modifier(Modifier::new().padding_symmetric(Dp(12.0), Dp(4.0)))
                                    .cross_axis_alignment(CrossAxisAlignment::Center)
                                    .children(move || {
                                        if tab.human_takeover {
                                            icon()
                                                .painter(filled::PAN_TOOL_SVG)
                                                .size(Dp(14.0))
                                                .tint(theme.color_scheme.tertiary);
                                            spacer().modifier(Modifier::new().width(Dp(6.0)));
                                        } else if tab.agent_busy {
                                            icon()
                                                .painter(filled::SMART_TOY_SVG)
                                                .size(Dp(14.0))
                                                .tint(theme.color_scheme.primary);
                                            spacer().modifier(Modifier::new().width(Dp(6.0)));
                                        }
                                        text(title_display)
                                            .style(theme.typography.label_medium)
                                            .color(pill_fg)
                                            .single_line(true);
                                        spacer().modifier(Modifier::new().width(Dp(4.0)));
                                        icon_button()
                                            .standard()
                                            .round()
                                            .modifier(Modifier::new().size(Dp(24.0), Dp(24.0)))
                                            .icon(filled::CLOSE_SVG)
                                            .content_color(pill_fg)
                                            .accessibility_label(close_label.clone())
                                            .on_click(move || close_user_tab(model, core, tab_id));
                                    });
                            });
                    },
                );

            spacer().modifier(Modifier::new().width(Dp(4.0)));
            icon_button()
                .standard()
                .round()
                .icon(filled::ADD_SVG)
                .accessibility_label(I18N.text("browser-new-tab"))
                .on_click(move || {
                    open_user_tab(model, core, "about:blank");
                });
            icon_button()
                .standard()
                .round()
                .icon(filled::CLOSE_SVG)
                .accessibility_label(I18N.text("browser-toggle-close"))
                .on_click_shared(close_pane);
        });
}

#[tessera]
fn desktop_omnibox_bar(
    model: Model<BrowserModel>,
    core: Actor,
    active: Option<TabState>,
    on_attach_page: Option<CallbackWith<AttachedPage>>,
) {
    let tab_id = active.as_ref().map(|t| t.id).unwrap_or(0);
    let current_url = active.as_ref().map(|t| t.url.clone()).unwrap_or_default();
    let can_back = active.as_ref().is_some_and(|t| t.can_go_back);
    let can_forward = active.as_ref().is_some_and(|t| t.can_go_forward);
    let has_tab = active.is_some();
    let takeover = active.as_ref().is_some_and(|t| t.human_takeover);

    row()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(Dp(8.0), Dp(4.0)),
        )
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            icon_button()
                .standard()
                .round()
                .icon(filled::ARROW_BACK_SVG)
                .enabled(can_back)
                .accessibility_label(I18N.text("browser-back"))
                .on_click(move || user_go_back(model, tab_id));
            icon_button()
                .standard()
                .round()
                .icon(filled::ARROW_FORWARD_SVG)
                .enabled(can_forward)
                .accessibility_label(I18N.text("browser-forward"))
                .on_click(move || user_go_forward(model, tab_id));
            icon_button()
                .standard()
                .round()
                .icon(filled::REFRESH_SVG)
                .enabled(has_tab)
                .accessibility_label(I18N.text("browser-reload"))
                .on_click(move || user_reload(model, tab_id));

            spacer().modifier(Modifier::new().width(Dp(4.0)));
            boxed()
                .modifier(Modifier::new().weight(1.0))
                .children(move || {
                    omnibox_capsule(core, tab_id, current_url.clone());
                });
            spacer().modifier(Modifier::new().width(Dp(4.0)));

            icon_button()
                .standard()
                .round()
                .icon(filled::NOTE_ADD_SVG)
                .enabled(has_tab)
                .accessibility_label(I18N.text("browser-attach-page"))
                .on_click(move || attach_active_page_to_chat(model, core, on_attach_page));

            browser_overflow_menu(
                core,
                tab_id,
                has_tab,
                takeover,
                active.as_ref().map(|t| t.url.clone()).unwrap_or_default(),
            );
        });
}

#[tessera]
fn omnibox_capsule(model: Model<BrowserModel>, core: Actor, tab_id: TabId, synced_url: String) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let (_, rev) = model.with(|m| {
        m.omnibox_revisions.with(|map| {
            map.get(&(core, tab_id))
                .cloned()
                .unwrap_or_else(|| (synced_url.clone(), 0))
        })
    });
    let display_initial = if synced_url == "about:blank" {
        String::new()
    } else {
        synced_url.clone()
    };
    let input = remember_with_key((core, tab_id, rev), || {
        let mut c = TextInputController::new(
            theme.typography.body_medium.font_size,
            theme.typography.body_medium.line_height,
        );
        c.set_text(&display_initial);
        c
    });

    surface()
        .modifier(Modifier::new().fill_max_width().height(Dp(40.0)))
        .shape(Shape::CAPSULE)
        .style(theme.color_scheme.surface_container_highest.into())
        .clip_content(true)
        .child(move || {
            row()
                .modifier(
                    Modifier::new()
                        .fill_max_size()
                        .padding_symmetric(Dp(12.0), Dp::ZERO),
                )
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    let is_https = synced_url.starts_with("https://");
                    icon()
                        .painter(if is_https {
                            filled::LOCK_SVG
                        } else {
                            outlined::LANGUAGE_SVG
                        })
                        .size(Dp(16.0))
                        .tint(theme.color_scheme.on_surface_variant);
                    spacer().modifier(Modifier::new().width(Dp(8.0)));
                    key((core, tab_id, rev), move || {
                        let field_mod =
                            host_input_focus_modifier(model, Modifier::new().weight(1.0));
                        text_field()
                            .modifier(field_mod)
                            .controller(input)
                            .min_width(Dp::ZERO)
                            .min_height(Dp(36.0))
                            .padding(Dp(4.0))
                            .line_limit(TextFieldLineLimit::SingleLine)
                            .placeholder(I18N.text("browser-omnibox-placeholder"))
                            .accessibility_label(I18N.text("browser-omnibox-label"))
                            .show_indicator(false)
                            .background_color(Color::TRANSPARENT)
                            .focus_background_color(Color::TRANSPARENT)
                            .border_width(Dp::ZERO)
                            .focus_border_width(Dp::ZERO)
                            .style(theme.typography.body_medium)
                            .on_submit(move || {
                                let entered = input.with(TextInputController::text);
                                if tab_id == 0 {
                                    open_user_tab(model, core, &entered);
                                } else {
                                    navigate_user_tab(model, core, tab_id, &entered);
                                }
                            })
                            .on_change(|v| v);
                    });
                });
        });
}

#[tessera]
fn browser_overflow_menu(
    model: Model<BrowserModel>,
    core: Actor,
    tab_id: TabId,
    has_tab: bool,
    takeover: bool,
    current_url: String,
) {
    let menu = remember(MenuController::new);
    let anchor = remember(LayoutCoordinates::default);

    menu_anchor()
        .controller(menu)
        .window_anchor(anchor)
        .placement(MenuPlacement::BelowEnd)
        .anchor_content(move || {
            icon_button()
                .standard()
                .round()
                .icon(filled::MORE_VERT_SVG)
                .modifier(Modifier::new().on_layout_coordinates(move |c| {
                    anchor.set_if_changed(c);
                }))
                .accessibility_label(I18N.text("browser-more-options"))
                .on_click(move || menu.with_mut(MenuController::toggle));
        })
        .menu_content(move |scope| {
            menu_item()
                .menu(scope)
                .label(I18N.text(if takeover {
                    "browser-hand-back"
                } else {
                    "browser-take-over"
                }))
                .enabled(has_tab)
                .on_click(move || {
                    menu.with_mut(MenuController::close);
                    set_human_takeover(model, core, tab_id, !takeover);
                });
            menu_item()
                .menu(scope)
                .label(I18N.text("browser-new-tab"))
                .on_click(move || {
                    menu.with_mut(MenuController::close);
                    open_user_tab(model, core, "about:blank");
                });
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            {
                let ext_url = current_url.clone();
                let can_open_ext =
                    has_tab && (ext_url.starts_with("https://") || ext_url.starts_with("http://"));
                menu_item()
                    .menu(scope)
                    .label(I18N.text("browser-open-external"))
                    .enabled(can_open_ext)
                    .on_click(move || {
                        menu.with_mut(MenuController::close);
                        if allowed_url(&ext_url) && ext_url != "about:blank" {
                            let _ = open::that_detached(&ext_url);
                        }
                    });
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
            let _ = &current_url;
        });
}

#[tessera]
fn loading_and_takeover_strip(model: Model<BrowserModel>, core: Actor, active: Option<TabState>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let loading = active.as_ref().is_some_and(|t| t.loading || t.agent_busy);
    let banner_msg = model.with(|m| m.banners.with(|b| b.get(&core).cloned()));

    if loading {
        linear_progress_indicator()
            .modifier(Modifier::new().fill_max_width().height(Dp(2.0)))
            .draw_stop_indicator(false)
            .accessibility_label(I18N.text("browser-loading"));
    } else {
        spacer().modifier(Modifier::new().height(Dp(2.0)));
    }

    if let Some(tab) = active {
        let tab_id = tab.id;
        if tab.human_takeover {
            surface()
                .modifier(
                    Modifier::new()
                        .fill_max_width()
                        .padding_symmetric(Dp(8.0), Dp(4.0)),
                )
                .shape(theme.shapes.small)
                .style(theme.color_scheme.tertiary_container.into())
                .clip_content(true)
                .child(move || {
                    row()
                        .modifier(
                            Modifier::new()
                                .fill_max_width()
                                .padding_symmetric(Dp(12.0), Dp(6.0)),
                        )
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            icon()
                                .painter(filled::PAN_TOOL_SVG)
                                .size(Dp(16.0))
                                .tint(theme.color_scheme.on_tertiary_container);
                            spacer().modifier(Modifier::new().width(Dp(8.0)));
                            text(I18N.text("browser-takeover-active"))
                                .modifier(Modifier::new().weight(1.0))
                                .style(theme.typography.label_medium)
                                .color(theme.color_scheme.on_tertiary_container);
                            button()
                                .variant(ButtonVariant::Tonal)
                                .size(ButtonSize::ExtraSmall)
                                .on_click(move || set_human_takeover(model, core, tab_id, false))
                                .child(|| text(I18N.text("browser-hand-back")));
                        });
                });
        } else if tab.agent_busy {
            surface()
                .modifier(
                    Modifier::new()
                        .fill_max_width()
                        .padding_symmetric(Dp(8.0), Dp(4.0)),
                )
                .shape(theme.shapes.small)
                .style(theme.color_scheme.secondary_container.into())
                .clip_content(true)
                .child(move || {
                    row()
                        .modifier(
                            Modifier::new()
                                .fill_max_width()
                                .padding_symmetric(Dp(12.0), Dp(6.0)),
                        )
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            icon()
                                .painter(filled::SMART_TOY_SVG)
                                .size(Dp(16.0))
                                .tint(theme.color_scheme.on_secondary_container);
                            spacer().modifier(Modifier::new().width(Dp(8.0)));
                            text(I18N.text("browser-agent-active"))
                                .modifier(Modifier::new().weight(1.0))
                                .style(theme.typography.label_medium)
                                .color(theme.color_scheme.on_secondary_container);
                            button()
                                .variant(ButtonVariant::Tonal)
                                .size(ButtonSize::ExtraSmall)
                                .on_click(move || set_human_takeover(model, core, tab_id, true))
                                .child(|| text(I18N.text("browser-take-over")));
                        });
                });
        }
    }

    if let Some(msg) = banner_msg {
        surface()
            .modifier(
                Modifier::new()
                    .fill_max_width()
                    .padding_symmetric(Dp(8.0), Dp(2.0)),
            )
            .shape(theme.shapes.extra_small)
            .style(theme.color_scheme.surface_container_high.into())
            .clip_content(true)
            .child(move || {
                row()
                    .modifier(
                        Modifier::new()
                            .fill_max_width()
                            .padding_symmetric(Dp(10.0), Dp(4.0)),
                    )
                    .cross_axis_alignment(CrossAxisAlignment::Center)
                    .children(move || {
                        text(msg.clone())
                            .modifier(Modifier::new().weight(1.0))
                            .style(theme.typography.body_small)
                            .color(theme.color_scheme.on_surface_variant)
                            .single_line(true);
                        icon_button()
                            .standard()
                            .round()
                            .modifier(Modifier::new().size(Dp(24.0), Dp(24.0)))
                            .icon(filled::CLOSE_SVG)
                            .accessibility_label(I18N.text("drawer-cancel"))
                            .on_click(move || {
                                model.with(|m| {
                                    m.banners.with_mut(|b| {
                                        b.remove(&core);
                                    });
                                });
                            });
                    });
            });
    }
}

#[tessera]
fn mobile_top_chrome(
    model: Model<BrowserModel>,
    core: Actor,
    return_to_chat: Callback,
    active: Option<TabState>,
) {
    let active_id = active.as_ref().map(|t| t.id).unwrap_or(0);
    let active_url = active.as_ref().map(|t| t.url.clone()).unwrap_or_default();
    let has_tab = active.is_some();

    column()
        .modifier(Modifier::new().fill_max_width())
        .children(move || {
            let omnibox_url = active_url.clone();
            row()
                .modifier(
                    Modifier::new()
                        .fill_max_width()
                        .padding_symmetric(Dp(6.0), Dp(6.0)),
                )
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    icon_button()
                        .standard()
                        .round()
                        .icon(filled::CHEVRON_LEFT_SVG)
                        .accessibility_label(I18N.text("browser-return-to-chat"))
                        .on_click_shared(return_to_chat);
                    boxed()
                        .modifier(Modifier::new().weight(1.0))
                        .children(move || {
                            omnibox_capsule(core, active_id, omnibox_url.clone());
                        });
                    icon_button()
                        .standard()
                        .round()
                        .icon(filled::REFRESH_SVG)
                        .enabled(has_tab)
                        .accessibility_label(I18N.text("browser-reload"))
                        .on_click(move || user_reload(model, active_id));
                });

            loading_and_takeover_strip(core).active_optional(active.clone());
        });
}

#[tessera]
fn mobile_bottom_chrome(
    model: Model<BrowserModel>,
    core: Actor,
    tab_sheet: State<BottomSheetController>,
    tab_count: usize,
    active: Option<TabState>,
    on_attach_page: Option<CallbackWith<AttachedPage>>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let active_id = active.as_ref().map(|t| t.id).unwrap_or(0);
    let can_back = active.as_ref().is_some_and(|t| t.can_go_back);
    let can_forward = active.as_ref().is_some_and(|t| t.can_go_forward);
    let takeover = active.as_ref().is_some_and(|t| t.human_takeover);
    let has_tab = active.is_some();

    surface()
        .modifier(Modifier::new().fill_max_width())
        .shape(Shape::RECTANGLE)
        .style(theme.color_scheme.surface_container.into())
        .clip_content(true)
        .child(move || {
            row()
                .modifier(
                    Modifier::new()
                        .fill_max_width()
                        .padding_symmetric(Dp(8.0), Dp(4.0)),
                )
                .main_axis_alignment(MainAxisAlignment::SpaceBetween)
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    icon_button()
                        .standard()
                        .round()
                        .icon(filled::ARROW_BACK_SVG)
                        .enabled(can_back)
                        .accessibility_label(I18N.text("browser-back"))
                        .on_click(move || user_go_back(model, active_id));
                    icon_button()
                        .standard()
                        .round()
                        .icon(filled::ARROW_FORWARD_SVG)
                        .enabled(can_forward)
                        .accessibility_label(I18N.text("browser-forward"))
                        .on_click(move || user_go_forward(model, active_id));
                    icon_button()
                        .standard()
                        .round()
                        .icon(filled::NOTE_ADD_SVG)
                        .enabled(has_tab)
                        .accessibility_label(I18N.text("browser-attach-page"))
                        .on_click(move || {
                            attach_active_page_to_chat(model, core, on_attach_page);
                        });
                    button()
                        .variant(ButtonVariant::Tonal)
                        .size(ButtonSize::Small)
                        .accessibility_label(I18N.format(
                            "browser-tabs-button",
                            [("count", tab_count.to_string().into())],
                        ))
                        .on_click(move || tab_sheet.with_mut(BottomSheetController::open))
                        .child(move || {
                            text(I18N.format(
                                "browser-tabs-button",
                                [("count", tab_count.to_string().into())],
                            ))
                        });
                    icon_button()
                        .standard()
                        .round()
                        .icon(if takeover {
                            filled::PLAY_ARROW_SVG
                        } else {
                            filled::PAN_TOOL_SVG
                        })
                        .enabled(has_tab)
                        .accessibility_label(I18N.text(if takeover {
                            "browser-hand-back"
                        } else {
                            "browser-take-over"
                        }))
                        .on_click(move || {
                            set_human_takeover(model, core, active_id, !takeover);
                        });
                });
        });
}

#[tessera]
fn mobile_browser_overlays(
    model: Model<BrowserModel>,
    core: Actor,
    return_to_chat: Callback,
    tab_sheet: State<BottomSheetController>,
    tabs: Vec<TabState>,
    active: Option<TabState>,
) {
    let sheet_open = tab_sheet.with(BottomSheetController::is_open);
    let active_opt_id = active.as_ref().map(|t| t.id);
    let active_id = active_opt_id.unwrap_or(0);
    let can_back = active.as_ref().is_some_and(|t| t.can_go_back);

    // System back handler: WebView history `go_back()` first, then return to Chat!
    let back_return = return_to_chat;
    system_back_handler(!sheet_open).on_back(move |event: SystemBackEvent| {
        if event == SystemBackEvent::Committed {
            if can_back && active_id != 0 {
                user_go_back(model, active_id);
            } else {
                back_return.call();
            }
        }
    });

    mobile_tab_switcher_sheet(core, tab_sheet, tabs).active_id_optional(active_opt_id);
}

#[tessera]
fn mobile_tab_switcher_sheet(
    model: Model<BrowserModel>,
    core: Actor,
    sheet: State<BottomSheetController>,
    tabs: Vec<TabState>,
    active_id: Option<TabId>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    bottom_sheet(sheet)
        .accessibility_label(I18N.text("browser-tabs-sheet-title"))
        .partial_height(bottom_sheet_partial_height(Dp(380.0)))
        .bottom_sheet_content(move || {
            let tabs_list = tabs.clone();
            let keys_list = tabs.clone();
            column()
                .modifier(
                    bottom_sheet_content(Modifier::new().fill_max_width())
                        .padding_symmetric(Dp(16.0), Dp(8.0)),
                )
                .children(move || {
                    row()
                        .modifier(Modifier::new().fill_max_width())
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            text(I18N.text("browser-tabs-sheet-title"))
                                .modifier(Modifier::new().weight(1.0))
                                .style(theme.typography.title_medium)
                                .color(theme.color_scheme.on_surface);
                            button()
                                .variant(ButtonVariant::Tonal)
                                .size(ButtonSize::Small)
                                .on_click(move || {
                                    open_user_tab(model, core, "about:blank");
                                    sheet.with_mut(BottomSheetController::close);
                                })
                                .child(|| text(I18N.text("browser-new-tab")));
                        });
                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    let list = lazy_column()
                        .modifier(Modifier::new().fill_max_width().height(Dp(260.0)))
                        .estimated_item_size(ListItemDefaults::MIN_HEIGHT_TWO_LINE);
                    list.items_with_key(
                        tabs_list.len(),
                        move |i| keys_list[i].id,
                        move |i| {
                            let tab = tabs_list[i].clone();
                            let tab_id = tab.id;
                            let selected = active_id == Some(tab_id);
                            let headline = if tab.title.trim().is_empty() {
                                I18N.text("browser-untitled-tab")
                            } else {
                                tab.title.clone()
                            };
                            let close_lbl = I18N
                                .format("browser-close-tab", [("title", headline.clone().into())]);
                            list_item()
                                .modifier(Modifier::new().fill_max_width())
                                .selected(selected)
                                .headline(headline)
                                .supporting_text(tab.url.clone())
                                .trailing(move || {
                                    icon_button()
                                        .standard()
                                        .round()
                                        .icon(filled::CLOSE_SVG)
                                        .accessibility_label(close_lbl.clone())
                                        .on_click(move || close_user_tab(model, core, tab_id));
                                })
                                .on_click(move || {
                                    select_user_tab(model, core, tab_id);
                                    sheet.with_mut(BottomSheetController::close);
                                });
                        },
                    );
                });
        });
}

#[tessera]
fn empty_browser_placeholder(model: Model<BrowserModel>, core: Actor) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    boxed()
        .modifier(Modifier::new().fill_max_size().padding_all(Dp(24.0)))
        .alignment(Alignment::Center)
        .children(move || {
            column()
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    icon()
                        .painter(outlined::TRAVEL_EXPLORE_SVG)
                        .size(Dp(40.0))
                        .tint(theme.color_scheme.primary);
                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    text(I18N.text("browser-empty-title"))
                        .style(theme.typography.title_medium)
                        .color(theme.color_scheme.on_surface);
                    spacer().modifier(Modifier::new().height(Dp(6.0)));
                    text(I18N.text("browser-empty-description"))
                        .style(theme.typography.body_medium)
                        .color(theme.color_scheme.on_surface_variant);
                    spacer().modifier(Modifier::new().height(Dp(16.0)));
                    button()
                        .variant(ButtonVariant::Tonal)
                        .on_click(move || {
                            open_user_tab(model, core, "about:blank");
                        })
                        .child(|| text(I18N.text("browser-new-tab")));
                });
        });
}

fn user_go_back(model: Model<BrowserModel>, tab_id: TabId) {
    if tab_id == 0 {
        return;
    }
    #[cfg(not(target_family = "wasm"))]
    if let Some(controller) = model.with(|m| {
        m.mounts
            .with(|mounts| mounts.get(&tab_id).map(|e| e.controller))
    }) {
        let _ = controller.go_back();
    }
    #[cfg(target_family = "wasm")]
    let _ = (model, tab_id);
}

fn user_go_forward(model: Model<BrowserModel>, tab_id: TabId) {
    if tab_id == 0 {
        return;
    }
    #[cfg(not(target_family = "wasm"))]
    if let Some(controller) = model.with(|m| {
        m.mounts
            .with(|mounts| mounts.get(&tab_id).map(|e| e.controller))
    }) {
        let _ = controller.go_forward();
    }
    #[cfg(target_family = "wasm")]
    let _ = (model, tab_id);
}

fn user_reload(model: Model<BrowserModel>, tab_id: TabId) {
    if tab_id == 0 {
        return;
    }
    #[cfg(not(target_family = "wasm"))]
    if let Some(controller) = model.with(|m| {
        m.mounts
            .with(|mounts| mounts.get(&tab_id).map(|e| e.controller))
    }) {
        let _ = controller.reload();
    }
    #[cfg(target_family = "wasm")]
    let _ = (model, tab_id);
}
