use crate::{
    app::{bottom_sheet_content, bottom_sheet_partial_height, content_insets, safe_dialog},
    host::with_backend,
    res::{I18N, provider_marks},
    settings::{SETTINGS_TOOLBAR_SCROLL_TAIL, settings_group_rows, settings_panel},
};
use dl_backend::{
    AppConfig, DeviceChallenge, Model, ModelUpdate, PollState, ProbeCheck, ProbeStatus, Provider,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, mpsc},
    time::Duration,
};
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment, MainAxisAlignment},
    boxed::boxed,
    column::column,
    flow_row::flow_row,
    image::image,
    image_vector::TintMode,
    md3::{
        bottom_sheet::{BottomSheetController, bottom_sheet},
        button::{ButtonVariant, button},
        button_groups::{ButtonGroupsController, ButtonGroupsStyle, button_groups},
        card::card,
        dialog::basic_dialog,
        icon::icon,
        icon_button::icon_button,
        lazy_list::{LazyListController, lazy_column},
        list_item::{ListItemColors, ListItemDefaults, ListItemVerticalAlignment, list_item},
        loading_indicator::loading_indicator,
        material_icons::{filled, outlined},
        menus::{MenuController, MenuPlacement, menu_anchor, menu_item},
        modifier::ModifierExt as _,
        scrollable::{ScrollBarBehavior, ScrollableController},
        search::{SearchBarController, docked_search_bar},
        surface::surface,
        text::text,
        text_field::text_field,
        theme::MaterialTheme,
        toolbar::{ToolbarColorStyle, floating_toolbar},
    },
    painter::Painter,
    row::row,
    shape_def::Shape,
    spacer::spacer,
};
use tessera_foundation::modifier::{ModifierExt as _, Padding, SemanticsArgs};
use tessera_ui::time::{SystemTime, UNIX_EPOCH};
use tessera_ui::{
    Callback, CallbackWith, Color, Constraint, Dp, FloatRect, Insets, LayoutModifier,
    LayoutModifierChild, LayoutModifierInput, LayoutResult, MeasurementError, Modifier, PxPosition,
    RenderSlot, RenderSlotWith, State,
    accesskit::Role,
    launch,
    modifier::ModifierCapabilityExt as _,
    popup::{PopupPositionInput, PopupPositionPolicy, popup},
    remember, tessera, use_context,
};
use tokio::sync::watch;

#[path = "provider_models.rs"]
pub(crate) mod models;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    OpenAi,
    Compatible,
    Anthropic,
    Gemini,
    Copilot,
    LegacyCodexKey,
    Codex,
    Zen,
    Go,
}

impl Kind {
    // Keep legacy API-key configurations editable, but don't offer them for new providers.
    const ADDABLE: [Self; 8] = [
        Self::OpenAi,
        Self::Compatible,
        Self::Anthropic,
        Self::Gemini,
        Self::Copilot,
        Self::Codex,
        Self::Zen,
        Self::Go,
    ];

    fn label(self) -> String {
        match self {
            Self::OpenAi => "OpenAI".into(),
            Self::Compatible => I18N.text("providers-openai-compatible"),
            Self::Anthropic => I18N.text("providers-anthropic-compatible"),
            Self::Gemini => I18N.text("providers-gemini-compatible"),
            Self::Copilot => "GitHub Copilot".into(),
            Self::LegacyCodexKey | Self::Codex => "Codex".into(),
            Self::Zen => "OpenCode Zen".into(),
            Self::Go => "OpenCode Go".into(),
        }
    }

    fn oauth(self) -> bool {
        self.login_kind().is_some()
    }
    fn url(self) -> bool {
        !self.oauth()
    }
    fn login_kind(self) -> Option<dl_backend::AuthProviderKind> {
        use dl_backend::AuthProviderKind as Auth;
        match self {
            Self::Copilot => Some(Auth::GithubCopilot),
            Self::Codex => Some(Auth::Codex),
            Self::Zen => Some(Auth::OpenCodeZen),
            Self::Go => Some(Auth::OpenCodeGo),
            _ => None,
        }
    }
    fn requires_url(self) -> bool {
        matches!(self, Self::Compatible | Self::Anthropic | Self::Gemini)
    }
}

impl From<&Provider> for Kind {
    fn from(provider: &Provider) -> Self {
        match provider {
            Provider::Openai { .. } => Self::OpenAi,
            Provider::OpenaiCompatible { .. } => Self::Compatible,
            Provider::AnthropicCompatible { .. } => Self::Anthropic,
            Provider::GeminiCompatible { .. } => Self::Gemini,
            Provider::GithubCopilot { .. } => Self::Copilot,
            Provider::Codex {
                api_key: Some(_), ..
            } => Self::LegacyCodexKey,
            Provider::Codex { .. } => Self::Codex,
            Provider::OpenCodeZen { .. } => Self::Zen,
            Provider::OpenCodeGo { .. } => Self::Go,
        }
    }
}

#[derive(Clone)]
struct Draft {
    original: Option<String>,
    name: String,
    kind: Kind,
    base: String,
    secret: String,
    authorized: bool,
    authorization: Option<dl_backend::ProviderAuthorization>,
    models: BTreeMap<String, Model>,
    dirty: bool,
}

impl Draft {
    fn new(kind: Kind) -> Self {
        Self {
            original: None,
            name: kind.label(),
            kind,
            base: String::new(),
            secret: String::new(),
            authorized: false,
            authorization: None,
            models: BTreeMap::new(),
            dirty: false,
        }
    }

    fn from_config(name: String, config: &AppConfig, authorized: bool) -> Option<Self> {
        let provider = config.providers.get(&name)?;
        let kind = Kind::from(provider);
        let base = match provider {
            Provider::Openai { base_url, .. }
            | Provider::Codex {
                api_key: Some(_),
                base_url,
                ..
            } => base_url.as_deref(),
            Provider::OpenaiCompatible { base_url, .. }
            | Provider::AnthropicCompatible { base_url, .. }
            | Provider::GeminiCompatible { base_url, .. } => Some(base_url.as_str()),
            _ => None,
        };
        Some(Self {
            original: Some(name.clone()),
            kind,
            base: base.unwrap_or_default().to_owned(),
            secret: provider.token().unwrap_or_default(),
            authorized,
            authorization: None,
            models: config
                .models
                .iter()
                .filter(|(_, m)| m.provider == name)
                .map(|(id, m)| (id.clone(), m.clone()))
                .collect(),
            name,
            dirty: false,
        })
    }

    fn provider(&self, old: Option<&Provider>) -> Provider {
        let base = self.base.trim().to_owned();
        let key = self.secret.trim().to_owned();
        let optional_base = || (!base.is_empty()).then(|| base.clone());
        match self.kind {
            Kind::OpenAi => Provider::Openai {
                base_url: optional_base(),
                api_key: key,
            },
            Kind::Compatible => Provider::OpenaiCompatible {
                base_url: base,
                api_key: key,
            },
            Kind::Anthropic => Provider::AnthropicCompatible {
                base_url: base,
                api_key: key,
            },
            Kind::Gemini => Provider::GeminiCompatible {
                base_url: base,
                api_key: key,
            },
            Kind::Copilot => match old {
                // Saved OAuth bindings and legacy credentials are not editable fields.
                Some(provider @ Provider::GithubCopilot { .. }) => provider.clone(),
                _ => Provider::GithubCopilot {
                    github_token: String::new(),
                    auth_file: String::new(),
                },
            },
            Kind::LegacyCodexKey => Provider::Codex {
                base_url: optional_base(),
                api_key: Some(key),
                auth_file: None,
            },
            Kind::Codex => Provider::Codex {
                base_url: None,
                api_key: None,
                auth_file: match old {
                    Some(Provider::Codex { auth_file, .. }) => auth_file.clone(),
                    _ => None,
                },
            },
            Kind::Zen => Provider::OpenCodeZen {
                auth_file: match old {
                    Some(Provider::OpenCodeZen { auth_file, .. }) => auth_file.clone(),
                    _ => String::new(),
                },
            },
            Kind::Go => Provider::OpenCodeGo {
                auth_file: match old {
                    Some(Provider::OpenCodeGo { auth_file, .. }) => auth_file.clone(),
                    _ => String::new(),
                },
            },
        }
    }
}

#[derive(Clone, PartialEq)]
enum Overlay {
    Delete(String),
    Clear,
    Discard(Option<Callback>),
    Probe,
}

#[derive(Clone)]
enum AuthProgress {
    Starting,
    Waiting(DeviceChallenge),
    Finished(MessageKey, bool),
    Authorized(dl_backend::ProviderAuthorization),
}

#[derive(Clone)]
struct AuthJob {
    serial: u64,
    progress: watch::Receiver<AuthProgress>,
    actions: mpsc::Sender<AuthAction>,
}

enum AuthAction {
    Confirm,
    Cancel,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct ProviderPage {
    config: State<Option<AppConfig>>,
    draft: State<Option<Draft>>,
    search: State<SearchBarController>,
    list: State<LazyListController>,
    sheet: State<BottomSheetController>,
    overlay: State<Option<Overlay>>,
    note: State<Option<(&'static str, bool)>>,
    models_tab: State<bool>,
    model_ui: models::ModelUi,
    auth: State<Option<AuthJob>>,
    auth_serial: State<u64>,
    challenge: State<Option<DeviceChallenge>>,
    auth_confirmed: State<bool>,
    auth_notice: State<Option<(MessageKey, bool)>>,
}

impl ProviderPage {
    pub(crate) fn back(self) -> bool {
        if let Some(job) = self.auth.get() {
            let _ = job.actions.send(AuthAction::Cancel);
            return true;
        }
        if let Some(draft) = self.draft.get() {
            if draft.dirty {
                self.overlay.set(Some(Overlay::Discard(None)));
            } else {
                self.close_editor();
            }
            true
        } else {
            false
        }
    }

    /// Whether a provider editor is open, a level below the provider list.
    pub(crate) fn editing(self) -> bool {
        self.draft.with(Option::is_some)
    }

    pub(crate) fn guard_navigation(self, next: Callback) -> bool {
        if let Some(job) = self.auth.get() {
            let _ = job.actions.send(AuthAction::Cancel);
            return true;
        }
        if self
            .draft
            .with(|draft| draft.as_ref().is_some_and(|d| d.dirty))
        {
            self.overlay.set(Some(Overlay::Discard(Some(next))));
            return true;
        }
        false
    }

    fn close_editor(self) {
        self.model_ui.reset();
        self.draft.set(None);
        self.overlay.set(None);
        self.note.set(None);
        self.auth_notice.set(None);
    }

    fn open(self, draft: Draft) {
        self.model_ui.reset();
        self.draft.set(Some(draft));
        self.models_tab.set(false);
        self.note.set(None);
        self.auth_notice.set(None);
    }

    fn edit(self, f: impl FnOnce(&mut Draft)) {
        self.draft.with_mut(|value| {
            if let Some(draft) = value {
                f(draft);
                draft.dirty = true;
            }
        });
        self.note.set(None);
    }

    fn add_models(self, ids: &[String]) -> bool {
        let Some(original) = self
            .draft
            .with(|d| d.as_ref().and_then(|d| d.original.clone()))
        else {
            return false;
        };
        let presets = self
            .model_ui
            .state
            .with(|picker| picker.opencode_presets(ids));
        match with_backend(|backend| {
            Ok(backend
                .add_provider_models(&original, ids, &presets)?
                .clone())
        }) {
            Ok(config) => {
                self.draft.with_mut(|draft| {
                    if let Some(draft) = draft {
                        draft.models = config
                            .models
                            .iter()
                            .filter(|(_, model)| model.provider == original)
                            .map(|(key, model)| (key.clone(), model.clone()))
                            .collect();
                    }
                });
                self.config.set(Some(config));
                self.note.set(None);
                true
            }
            Err(_) => {
                self.note.set(Some(("model-save-error", true)));
                false
            }
        }
    }

    fn edit_model(self, key: &str, update: ModelUpdate) -> bool {
        let Some(provider) = self
            .draft
            .with(|d| d.as_ref().and_then(|d| d.original.clone()))
        else {
            return false;
        };
        let Ok(config) = with_backend(|backend| {
            Ok(backend.edit_provider_model(&provider, key, update)?.clone())
        }) else {
            return false;
        };
        self.draft.with_mut(|draft| {
            if let (Some(draft), Some(model)) = (draft, config.models.get(key)) {
                draft.models.insert(key.into(), model.clone());
            }
        });
        self.config.set(Some(config));
        self.note.set(None);
        true
    }

    fn save(self) {
        let Some(draft) = self.draft.get() else {
            return;
        };
        let name = draft.name.trim().to_owned();
        if name.is_empty()
            || name
                .chars()
                .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
            || name.ends_with('.')
        {
            self.note.set(Some(("providers-invalid-name", true)));
            return;
        }
        if draft.kind.requires_url() && draft.base.trim().is_empty() {
            self.note.set(Some(("providers-url-required", true)));
            return;
        }
        if draft.kind == Kind::LegacyCodexKey && draft.secret.trim().is_empty() {
            self.note.set(Some(("providers-key-required", true)));
            return;
        }
        let result = with_backend(|backend| {
            let mut config = backend.config().clone();
            let original = draft.original.as_deref();
            let folded_name = name.to_lowercase();
            if config
                .providers
                .keys()
                .any(|key| Some(key.as_str()) != original && key.to_lowercase() == folded_name)
            {
                return Ok(Err("providers-duplicate"));
            }
            // The binding belongs to the saved provider name.
            if original != Some(name.as_str())
                && original.is_some_and(|key| backend.provider_has_authorization(key))
            {
                return Ok(Err("providers-auth-name-locked"));
            }
            let old = original.and_then(|original| config.providers.remove(original));
            let provider = draft.provider(old.as_ref());
            config.providers.insert(name.clone(), provider);
            config
                .models
                .retain(|_, model| Some(model.provider.as_str()) != original);
            for (id, model) in &draft.models {
                let mut model = model.clone();
                model.provider.clone_from(&name);
                let id = if config.models.contains_key(id) {
                    let base = format!("{name}/{}", model.model_id);
                    (1..)
                        .map(|n| {
                            if n == 1 {
                                base.clone()
                            } else {
                                format!("{base}-{n}")
                            }
                        })
                        .find(|key| !config.models.contains_key(key))
                        .unwrap()
                } else {
                    id.clone()
                };
                config.models.insert(id, model);
            }
            if backend.config().models.is_empty()
                && let Some(first) = config.models.keys().next()
            {
                config.main_model.clone_from(first);
            }
            if let Some(authorization) = &draft.authorization {
                backend.save_config_with_login(config, &name, authorization)?;
            } else {
                backend.save_config(config)?;
            }
            Ok(Ok((
                backend.config().clone(),
                backend.provider_has_authorization(&name),
            )))
        });
        match result {
            Ok(Ok((config, authorized))) => {
                self.draft
                    .set(Draft::from_config(name, &config, authorized));
                self.config.set(Some(config));
                self.note.set(None);
            }
            Ok(Err(key)) => self.note.set(Some((key, true))),
            Err(_) => self.note.set(Some(("providers-save-error", true))),
        }
    }

    fn delete(self, name: &str) {
        let result = with_backend(|backend| {
            let mut config = backend.config().clone();
            if config
                .models
                .get(&config.main_model)
                .is_some_and(|model| model.provider == name)
            {
                return Ok(Err("providers-main-protected"));
            }
            config.providers.remove(name);
            config.models.retain(|_, model| model.provider != name);
            backend.save_config(config)?;
            Ok(Ok(backend.config().clone()))
        });
        self.overlay.set(None);
        match result {
            Ok(Ok(config)) => {
                self.config.set(Some(config));
                if self
                    .draft
                    .with(|draft| draft.as_ref().and_then(|d| d.original.as_deref()) == Some(name))
                {
                    self.close_editor();
                }
                self.note.set(Some(("providers-deleted", false)));
            }
            Ok(Err(key)) => self.note.set(Some((key, true))),
            Err(_) => self.note.set(Some(("providers-save-error", true))),
        }
    }

    fn clear(self) {
        let result = with_backend(|backend| {
            let mut config = backend.config().clone();
            config.providers.clear();
            config.models.clear();
            config.main_model.clear();
            backend.save_config(config)?;
            Ok(backend.config().clone())
        });
        self.overlay.set(None);
        match result {
            Ok(config) => {
                self.config.set(Some(config));
                self.search.with_mut(|search| search.set_query(""));
                self.note.set(Some(("providers-cleared", false)));
            }
            Err(_) => self.note.set(Some(("providers-save-error", true))),
        }
    }

    fn start_auth(self) {
        if self.auth.with(Option::is_some) {
            return;
        }
        let Some(kind) = self.draft.with(|draft| draft.as_ref()?.kind.login_kind()) else {
            return;
        };
        let (send, progress) = watch::channel(AuthProgress::Starting);
        let (actions, input) = mpsc::channel();
        let serial = self.auth_serial.get().wrapping_add(1);
        self.auth_serial.set(serial);
        self.auth_notice.set(None);
        self.auth_confirmed.set(false);
        self.auth.set(Some(AuthJob {
            serial,
            progress,
            actions,
        }));
        let send_err = send.clone();
        if dl_backend::spawn_future("dl-provider-auth", async move {
            let finish = |label, error| {
                send.send_replace(AuthProgress::Finished(label, error));
            };
            let Ok(mut login) = dl_backend::ProviderLogin::start_async(kind).await else {
                finish("providers-auth-error", true);
                return;
            };
            send.send_replace(AuthProgress::Waiting(login.challenge().clone()));
            let millis = u64::try_from(login.challenge().expires_at_ms).unwrap_or_default();
            let expires = Duration::from_millis(millis);
            loop {
                match input.try_recv() {
                    Ok(AuthAction::Confirm) => break,
                    Ok(AuthAction::Cancel) | Err(mpsc::TryRecvError::Disconnected) => {
                        finish("providers-auth-cancelled", false);
                        return;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                }
                let now_epoch = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default();
                if now_epoch >= expires {
                    finish("providers-auth-expired", true);
                    return;
                }
                dl_backend::sleep_async(Duration::from_millis(200)).await;
            }
            loop {
                let result = login.poll_async().await;
                if !matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                    finish("providers-auth-cancelled", false);
                    break;
                }
                match result {
                    Ok((PollState::Pending | PollState::SlowDown, _)) => {
                        dl_backend::sleep_async(Duration::from_secs(1)).await;
                        if !matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                            finish("providers-auth-cancelled", false);
                            break;
                        }
                        continue;
                    }
                    Ok((PollState::Ready, Some(authorization))) => {
                        send.send_replace(AuthProgress::Authorized(authorization));
                    }
                    Ok((PollState::Denied, _)) => finish("providers-auth-denied", true),
                    Ok((PollState::Expired, _)) => finish("providers-auth-expired", true),
                    _ => finish("providers-auth-error", true),
                }
                break;
            }
        })
        .is_err()
        {
            send_err.send_replace(AuthProgress::Finished("providers-auth-error", true));
        }
    }

    /// Reuse the sign-in of an installed Codex CLI (`$CODEX_HOME/auth.json`,
    /// else `~/.codex/auth.json`).
    fn import_codex(self, name: &str) {
        #[cfg(not(target_family = "wasm"))]
        let source = std::env::var_os("CODEX_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| directories::BaseDirs::new().map(|d| d.home_dir().join(".codex")))
            .map(|dir| dir.join("auth.json"));
        #[cfg(target_family = "wasm")]
        let source: Option<std::path::PathBuf> = None;
        let result = source
            .ok_or_else(|| anyhow::anyhow!("no home directory"))
            .and_then(|source| {
                with_backend(|backend| {
                    backend.import_codex_auth(name, &source)?;
                    Ok(backend.config().clone())
                })
            });
        match result {
            Ok(config) => {
                self.config.set(Some(config));
                self.draft.with_mut(|draft| {
                    if let Some(draft) = draft {
                        draft.authorized = true;
                    }
                });
                self.auth_notice
                    .set(Some(("providers-auth-imported", false)));
            }
            Err(_) => self
                .auth_notice
                .set(Some(("providers-auth-import-failed", true))),
        }
    }

    fn accept_auth(self, authorization: dl_backend::ProviderAuthorization) -> bool {
        let Some(draft) = self.draft.get() else {
            return false;
        };
        if let Some(name) = draft.original {
            let Ok(config) = with_backend(|backend| {
                backend.bind_provider_login(&name, &authorization)?;
                Ok(backend.config().clone())
            }) else {
                return false;
            };
            self.config.set(Some(config));
            self.draft.with_mut(|draft| {
                if let Some(draft) = draft {
                    draft.authorized = true;
                }
            });
        } else {
            self.draft.with_mut(|draft| {
                if let Some(draft) = draft {
                    draft.authorization = Some(authorization);
                }
            });
        }
        true
    }
}

#[tessera]
pub(crate) fn provider_scope(content: RenderSlotWith<ProviderPage>) {
    let page = ProviderPage {
        config: remember(|| with_backend(|backend| Ok(backend.config().clone())).ok()),
        draft: remember(|| None),
        search: remember(SearchBarController::default),
        list: remember(LazyListController::new),
        sheet: remember(|| BottomSheetController::new(false)),
        overlay: remember(|| None),
        note: remember(|| None),
        models_tab: remember(|| false),
        model_ui: models::ModelUi {
            sheet: remember(|| BottomSheetController::new(false)),
            state: remember(models::Picker::default),
            editor: remember(|| None),
        },
        auth: remember(|| None),
        auth_serial: remember(|| 0),
        challenge: remember(|| None),
        auth_confirmed: remember(|| false),
        auth_notice: remember(|| None),
    };
    if let Some(job) = page.auth.get() {
        let mut receiver = job.progress;
        launch(job.serial, async move {
            loop {
                let progress = receiver.borrow_and_update().clone();
                match progress {
                    AuthProgress::Starting => {}
                    AuthProgress::Waiting(challenge) => page.challenge.set(Some(challenge)),
                    AuthProgress::Finished(label, error) => {
                        page.challenge.set(None);
                        page.auth.set(None);
                        page.auth_notice.set(Some((label, error)));
                        break;
                    }
                    AuthProgress::Authorized(authorization) => {
                        let ok = page.accept_auth(authorization);
                        page.challenge.set(None);
                        page.auth.set(None);
                        page.auth_notice
                            .set((!ok).then_some(("providers-auth-error", true)));
                        break;
                    }
                }
                if receiver.changed().await.is_err() {
                    break;
                }
            }
        });
    }
    content.render(page);
}

#[tessera]
pub(crate) fn provider_panel(page: ProviderPage, back: Option<Callback>, standalone: Option<bool>) {
    if let Some(draft) = page.draft.get() {
        let title = if draft.name.trim().is_empty() {
            draft.kind.label()
        } else {
            draft.name.clone()
        };
        let models = page.models_tab.get();
        let kind = draft.kind;
        settings_panel(title, move || {
            if models {
                models::model_page(page);
            } else {
                configuration(page);
            }
        })
        .back_optional(back)
        .standalone_optional(standalone)
        .window_chrome(true)
        .bounded(models)
        .title_icon(move |size: Dp| provider_type_mark(kind).size(size))
        .tools(move || editor_tabs(page))
        .floating_toolbar(move || {
            if models {
                models::model_toolbar(page);
            } else {
                editor_toolbar(page);
            }
        });
        if models {
            models::model_sheet(page);
            models::edit_sheet(page);
        }
    } else {
        settings_panel(I18N.text("settings-providers"), move || provider_list(page))
            .back_optional(back)
            .standalone_optional(standalone)
            .window_chrome(true)
            .bounded(true)
            .tools(move || provider_search(page))
            .floating_toolbar(move || provider_toolbar(page));
    }
    provider_type_sheet(page);
    if let Some(overlay) = page.overlay.get() {
        provider_dialog(page, overlay);
    }
}

#[tessera]
fn provider_search(page: ProviderPage) {
    docked_search_bar()
        .modifier(Modifier::new().fill_max_width())
        .placeholder(I18N.text("providers-search"))
        .controller(page.search)
        .leading_icon(|| {
            icon().painter(filled::SEARCH_SVG);
        })
        .on_active_change(move |active| {
            if active {
                // Results already live in the provider list below.
                page.search.with_mut(SearchBarController::close);
            }
        });
}

#[tessera]
fn provider_toolbar(page: ProviderPage) {
    let can_clear = page.config.with(|config| {
        config
            .as_ref()
            .is_some_and(|config| !config.providers.is_empty())
    });
    floating_toolbar()
        .accessibility_label(I18N.text("providers-toolbar"))
        .color_style(ToolbarColorStyle::Vibrant)
        .content(move || {
            icon_button()
                .standard()
                .icon(filled::DELETE_SWEEP_SVG)
                .accessibility_label(I18N.text("providers-clear"))
                .enabled(can_clear)
                .on_click(move || page.overlay.set(Some(Overlay::Clear)));
            button()
                .leading_icon(|| {
                    icon().painter(filled::ADD_SVG);
                })
                .on_click(move || page.sheet.with_mut(BottomSheetController::open))
                .child(|| text(I18N.text("providers-add")));
        });
}

#[tessera]
fn provider_list(page: ProviderPage) {
    column()
        .modifier(Modifier::new().fill_max_size().padding(Padding::new(
            Dp::ZERO,
            Dp(12.0),
            Dp::ZERO,
            Dp::ZERO,
        )))
        .children(move || {
            notice(page.note);
            let Some(config) = page.config.get() else {
                empty_state("providers-load-error");
                return;
            };
            let query = page
                .search
                .with(|search| search.query().trim().to_lowercase());
            let mut counts = BTreeMap::<String, usize>::new();
            for model in config.models.values() {
                *counts.entry(model.provider.clone()).or_default() += 1;
            }
            let rows = Arc::new(
                config
                    .providers
                    .iter()
                    .filter(|(name, _)| name.to_lowercase().contains(&query))
                    .map(|(name, provider)| {
                        (
                            name.clone(),
                            Kind::from(provider),
                            counts.get(name).copied().unwrap_or(0),
                        )
                    })
                    .collect::<Vec<_>>(),
            );
            if rows.is_empty() {
                empty_state(if config.providers.is_empty() {
                    "providers-empty"
                } else {
                    "providers-no-results"
                });
            } else {
                let keys = rows.clone();
                lazy_column()
                    .modifier(Modifier::new().fill_max_width().weight(1.0))
                    .controller(page.list)
                    .scrollbar_behavior(ScrollBarBehavior::Hidden)
                    .item_spacing(Dp(8.0))
                    .estimated_item_size(Dp(80.0))
                    .items_with_key_shared(
                        rows.len(),
                        move |i| keys[i].0.clone(),
                        move |i: usize| {
                            let (name, kind, count) = &rows[i];
                            provider_row(page, name.clone(), *kind, *count);
                        },
                    )
                    .items_with_key_shared(1, |_| (), |_| space(SETTINGS_TOOLBAR_SCROLL_TAIL));
            }
        });
}

#[tessera]
fn provider_row(page: ProviderPage, name: String, kind: Kind, count: usize) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let target = name.clone();
    list_item()
        .modifier(Modifier::new().fill_max_width())
        .min_height(Dp(80.0))
        .content_padding(Padding::new(Dp(16.0), Dp(16.0), Dp(16.0), Dp(16.0)))
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .shape(theme.shapes.large)
        .colors(ListItemColors {
            container_color: theme.color_scheme.surface_container_lowest,
            ..ListItemDefaults::colors(&theme.color_scheme)
        })
        .headline(name.clone())
        .leading(move || provider_type_mark(kind).size(Dp(44.0)))
        .supporting_content(move || model_count(count))
        .trailing(move || row_menu(page, target.clone()))
        .on_click(move || {
            if let Ok(Some(draft)) = with_backend(|backend| {
                Ok(Draft::from_config(
                    name.clone(),
                    backend.config(),
                    backend.provider_has_authorization(&name),
                ))
            }) {
                page.open(draft);
            }
        });
}

#[tessera]
fn model_count(count: usize) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    surface()
        .shape(theme.shapes.small)
        .style(theme.color_scheme.secondary_container.into())
        .block_input(false)
        .child(move || {
            text(I18N.format("providers-model-count", [("count", (count as i64).into())]))
                .modifier(Modifier::new().padding_symmetric(Dp(8.0), Dp(2.0)))
                .style(theme.typography.label_medium)
                .color(theme.color_scheme.on_secondary_container);
        });
}

#[tessera]
fn row_menu(page: ProviderPage, name: String) {
    let controller = remember(MenuController::new);
    menu_anchor()
        .controller(controller)
        .placement(MenuPlacement::BelowEnd)
        .anchor_content(move || {
            icon_button()
                .standard()
                .icon(filled::MORE_VERT_SVG)
                .accessibility_label(I18N.text("providers-actions"))
                .on_click(move || controller.with_mut(MenuController::open));
        })
        .menu_content(move |menu| {
            let name = name.clone();
            menu_item()
                .menu(menu)
                .label(I18N.text("providers-delete"))
                .leading_icon(filled::DELETE_SVG)
                .on_click(move || page.overlay.set(Some(Overlay::Delete(name.clone()))));
        });
}

#[tessera]
fn provider_type_sheet(page: ProviderPage) {
    bottom_sheet(page.sheet)
        .accessibility_label(I18N.text("providers-add-title"))
        .partial_height(bottom_sheet_partial_height(Dp(608.0)))
        .bottom_sheet_content(move || {
            let scroll = remember(ScrollableController::new);
            column()
                .modifier(
                    // Share the sheet's height with its drag handle.
                    bottom_sheet_content(Modifier::new().weight(1.0).fill_max_width())
                        .padding_symmetric(Dp(20.0), Dp(12.0)),
                )
                .children(move || {
                    let theme = use_context::<MaterialTheme>().unwrap().get();
                    text(I18N.text("providers-add-title")).style(theme.typography.title_large);
                    space(Dp(12.0));
                    column()
                        .modifier(
                            Modifier::new()
                                .weight(1.0)
                                .fill_max_width()
                                .vertical_scroll(scroll),
                        )
                        .children(move || provider_type_rows(page));
                });
        });
}

#[tessera]
fn provider_type_rows(page: ProviderPage) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let colors = ListItemColors {
        container_color: theme.color_scheme.surface_container_high,
        headline_color: theme.color_scheme.on_surface,
        ..ListItemDefaults::colors(&theme.color_scheme)
    };
    let mut rows = Vec::with_capacity(Kind::ADDABLE.len());
    for kind in Kind::ADDABLE {
        let colors = colors.clone();
        rows.push(RenderSlotWith::new(move |shape: Shape| {
            list_item()
                .modifier(Modifier::new().fill_max_width())
                .min_height(Dp(60.0))
                .content_padding(Padding::symmetric(Dp(16.0), Dp(8.0)))
                .vertical_alignment(ListItemVerticalAlignment::Center)
                .shape(shape)
                .colors(colors.clone())
                .headline(kind.label())
                .leading(move || provider_type_mark(kind))
                .trailing(|| icon().painter(outlined::CHEVRON_RIGHT_SVG).size(Dp(24.0)))
                .on_click(move || {
                    page.sheet.with_mut(BottomSheetController::close);
                    page.open(Draft::new(kind));
                });
        }));
    }
    settings_group_rows(rows);
}

#[tessera]
fn provider_type_mark(kind: Kind, size: Option<Dp>) {
    use crate::res::provider_marks::*;
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let background = scheme.secondary_container;
    let foreground = scheme.on_secondary_container;
    let (asset, tint, tint_mode) = match kind {
        Kind::OpenAi | Kind::Compatible | Kind::LegacyCodexKey | Kind::Codex => {
            (OPENAI_SVG, foreground, TintMode::Solid)
        }
        Kind::Copilot => (COPILOT_SVG, foreground, TintMode::Solid),
        Kind::Anthropic => (CLAUDE_SVG, Color::WHITE, TintMode::Multiply),
        Kind::Gemini => (
            crate::res::model_marks::GEMINI_PNG,
            Color::WHITE,
            TintMode::Multiply,
        ),
        Kind::Zen | Kind::Go => {
            let asset = if background.r < foreground.r {
                OPENCODE_DARK_SVG
            } else {
                OPENCODE_LIGHT_SVG
            };
            (asset, Color::WHITE, TintMode::Multiply)
        }
    };
    let size = size.unwrap_or(Dp(36.0));
    surface()
        .modifier(Modifier::new().size(size, size))
        .shape(Shape::Ellipse)
        .style(background.into())
        .content_alignment(Alignment::Center)
        .block_input(false)
        .child(move || {
            icon()
                .painter(asset)
                .size(Dp(size.0 * 2.0 / 3.0))
                .tint(tint)
                .tint_mode(tint_mode)
        });
}

#[tessera]
fn editor_tabs(page: ProviderPage) {
    let group = remember(|| {
        let mut group = ButtonGroupsController::new();
        group.set_selected(usize::from(page.models_tab.get()), true);
        group
    });
    button_groups()
        .style(ButtonGroupsStyle::Connected)
        .variant(ButtonVariant::Filled)
        .controller(group)
        .selection_required(true)
        .modifier(Modifier::new().fill_max_width())
        .child(
            || text(I18N.text("providers-config")),
            move |selected| {
                if selected {
                    page.models_tab.set(false);
                }
            },
        )
        .child(
            || text(I18N.text("providers-models")),
            move |selected| {
                if selected {
                    page.models_tab.set(true);
                }
            },
        );
}

#[tessera]
fn configuration(page: ProviderPage) {
    let Some(draft) = page.draft.get() else {
        return;
    };
    space(Dp(12.0));
    field(
        "providers-name",
        draft.name,
        CallbackWith::new(move |v: String| page.edit(|d| d.name = v)),
    );
    if draft.kind.url() {
        field(
            "workspace-base-url",
            draft.base,
            CallbackWith::new(move |v: String| page.edit(|d| d.base = v)),
        );
    }
    if draft.kind.oauth() {
        authorization(page);
        if draft.kind == Kind::Codex
            && let Some(name) = draft.original.clone()
            && page.auth.with(Option::is_none)
        {
            space(Dp(8.0));
            button()
                .variant(ButtonVariant::Text)
                .leading_icon(|| icon().painter(outlined::DOWNLOAD_SVG))
                .on_click(move || page.import_codex(&name))
                .child(|| text(I18N.text("providers-auth-import-codex")));
        }
    } else {
        field(
            "workspace-api-key",
            draft.secret,
            CallbackWith::new(move |v: String| page.edit(|d| d.secret = v)),
        )
        .secret(true);
    }
    notice(page.note);
}

#[tessera]
fn field(label: MessageKey, initial: String, update: CallbackWith<String>, secret: Option<bool>) {
    text_field()
        .outlined()
        .modifier(Modifier::new().fill_max_width())
        .label(I18N.text(label))
        .initial_text(initial)
        .obfuscation_char_optional(secret.unwrap_or(false).then_some('•'))
        .on_change(move |value: String| {
            update.call(value.clone());
            value
        });
    space(Dp(12.0));
}

#[tessera]
fn editor_toolbar(page: ProviderPage) {
    let Some(draft) = page.draft.get() else {
        return;
    };
    let idle = page.auth.with(Option::is_none);
    let save = draft.original.is_none() || draft.dirty;
    let original = draft.original;
    floating_toolbar()
        .accessibility_label(I18N.text("providers-toolbar"))
        .color_style(ToolbarColorStyle::Vibrant)
        .content(move || {
            icon_button()
                .standard()
                .icon(filled::LINK_SVG)
                .accessibility_label(I18N.text("providers-probe"))
                .enabled(idle)
                .on_click(move || page.overlay.set(Some(Overlay::Probe)));
            let original = original.clone();
            icon_button()
                .standard()
                .icon(outlined::DELETE_SVG)
                .accessibility_label(I18N.text("providers-delete"))
                .enabled(idle && original.is_some())
                .on_click(move || {
                    if let Some(name) = &original {
                        page.overlay.set(Some(Overlay::Delete(name.clone())));
                    }
                });
            button()
                .enabled(save)
                .leading_icon(|| icon().painter(filled::SAVE_SVG))
                .on_click(move || page.save())
                .child(|| text(I18N.text("providers-save")));
        });
}

#[tessera]
fn provider_dialog(page: ProviderPage, overlay: Overlay) {
    let detail = remember(|| None::<ProbeCheck>);
    let close = Callback::new(move || {
        if detail.with(Option::is_some) {
            detail.set(None);
        } else {
            page.overlay.set(None);
        }
    });
    safe_dialog(close).content(move || match &overlay {
        Overlay::Probe => {
            probe_dialog(page, close, detail);
        }
        Overlay::Delete(name) => {
            let protected = page.config.with(|config| {
                config.as_ref().is_some_and(|config| {
                    config
                        .models
                        .get(&config.main_model)
                        .is_some_and(|m| m.provider == *name)
                })
            });
            let count = page.config.with(|config| {
                config.as_ref().map_or(0, |config| {
                    config
                        .models
                        .values()
                        .filter(|m| m.provider == *name)
                        .count()
                })
            });
            let target = name.clone();
            confirm(
                "providers-delete",
                if protected {
                    I18N.text("providers-main-protected")
                } else {
                    I18N.format(
                        "providers-delete-body",
                        [
                            ("name", name.clone().into()),
                            ("count", (count as i64).into()),
                        ],
                    )
                },
                close,
                Callback::new(move || page.delete(&target)),
            )
            .allowed(!protected);
        }
        Overlay::Clear => {
            confirm(
                "providers-clear-confirm",
                I18N.text("providers-clear-body"),
                close,
                Callback::new(move || page.clear()),
            )
            .title("providers-clear-title");
        }
        Overlay::Discard(destination) => {
            let destination = *destination;
            confirm(
                "providers-discard",
                I18N.text("providers-discard-body"),
                close,
                Callback::new(move || {
                    page.close_editor();
                    if let Some(next) = destination {
                        next.call();
                    }
                }),
            );
        }
    });
}

#[derive(Clone, Default)]
struct ProbeProgress {
    results: [Option<ProbeStatus>; 3],
    running: bool,
}

fn probe_failure(reason: String) -> ProbeStatus {
    ProbeStatus::Failed {
        reason,
        response: None,
    }
}

fn probe_check_label(check: ProbeCheck) -> MessageKey {
    match check {
        ProbeCheck::Plain => "providers-probe-plain",
        ProbeCheck::Stream => "providers-probe-stream",
        ProbeCheck::Tool => "providers-probe-tool",
    }
}

#[tessera]
fn probe_dialog(page: ProviderPage, close: Callback, detail: State<Option<ProbeCheck>>) {
    let Some(draft) = page.draft.get() else {
        return;
    };
    let models = Arc::new(
        draft
            .models
            .values()
            .map(|m| m.model_id.clone())
            .collect::<Vec<_>>(),
    );
    let selected = remember(|| (models.len() == 1).then_some(0));
    let menu = remember(MenuController::new);
    let serial = remember(|| 0_u64);
    let job = remember(|| None::<watch::Receiver<ProbeProgress>>);
    let progress = remember(ProbeProgress::default);
    if let Some(mut receiver) = job.get() {
        launch(serial.get(), async move {
            loop {
                let update = receiver.borrow_and_update().clone();
                progress.set(update.clone());
                if !update.running {
                    break;
                }
                if receiver.changed().await.is_err() {
                    progress.set(ProbeProgress {
                        running: false,
                        results: update.results.map(|status| {
                            status.or_else(|| {
                                Some(probe_failure(I18N.text("model-error-worker-stopped")))
                            })
                        }),
                    });
                    break;
                }
            }
            job.set(None);
        });
    }
    let run = Callback::new(move || {
        if job.with(Option::is_some) {
            return;
        }
        let Some(draft) = page.draft.get() else {
            return;
        };
        let Some(model) = selected
            .get()
            .and_then(|i| draft.models.values().nth(i).cloned())
        else {
            return;
        };
        detail.set(None);
        let probe = match with_backend(|backend| {
            let saved = draft.original.as_deref();
            let old = saved.and_then(|name| backend.config().providers.get(name));
            backend.prepare_provider_probe(draft.provider(old), saved, model)
        }) {
            Ok(probe) => probe,
            Err(error) => {
                progress.set(ProbeProgress {
                    results: std::array::from_fn(|_| Some(probe_failure(format!("{error:#}")))),
                    running: false,
                });
                return;
            }
        };
        let next = ProbeProgress {
            running: true,
            ..Default::default()
        };
        let (send, receive) = watch::channel(next.clone());
        let mut current = next.clone();
        let worker = dl_backend::spawn_future("dl-provider-probe", async move {
            probe
                .run_async(|check, status| {
                    current.results[check as usize] = Some(status);
                    send.send(current.clone()).is_ok()
                })
                .await;
            current.running = false;
            let _ = send.send(current);
        });
        if let Err(error) = worker {
            progress.set(ProbeProgress {
                results: std::array::from_fn(|_| Some(probe_failure(error.to_string()))),
                running: false,
            });
        } else {
            serial.with_mut(|n| *n = n.wrapping_add(1));
            progress.set(next);
            job.set(Some(receive));
        }
    });
    let current = progress.get();
    let selected_label = selected.get().and_then(|i| models.get(i)).cloned();
    let enabled = selected_label.is_some() && !current.running;
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    basic_dialog()
        .headline(I18N.text("providers-probe"))
        .content(move || {
            let running = current.running;
            let results = current.results.clone();
            let label = selected_label.clone();
            let models = models.clone();
            let scheme = scheme.clone();
            column()
                .modifier(Modifier::new().fill_max_width())
                .children(move || {
                    if models.is_empty() {
                        text(I18N.text("providers-probe-no-models"));
                    } else {
                        let label = label.clone();
                        let models = models.clone();
                        menu_anchor()
                            .controller(menu)
                            .placement(MenuPlacement::BelowStart)
                            .anchor_content(move || {
                                let label = label.clone();
                                button()
                                    .variant(ButtonVariant::Tonal)
                                    .enabled(!running)
                                    .trailing_icon(|| icon().painter(filled::EXPAND_MORE_SVG))
                                    .accessibility_label(I18N.text("providers-probe-model"))
                                    .on_click(move || menu.with_mut(MenuController::open))
                                    .child(move || {
                                        text(
                                            label.clone().unwrap_or_else(|| {
                                                I18N.text("providers-probe-model")
                                            }),
                                        )
                                        .single_line(true)
                                    });
                            })
                            .menu_content(move |handle| {
                                for (i, model) in models.iter().enumerate() {
                                    menu_item().menu(handle).label(model.clone()).on_click(
                                        move || {
                                            detail.set(None);
                                            selected.set(Some(i));
                                            progress.set(ProbeProgress::default());
                                        },
                                    );
                                }
                            });
                    }
                    space(Dp(16.0));
                    for (i, check) in ProbeCheck::ALL.into_iter().enumerate() {
                        let label = probe_check_label(check);
                        let result = results[i].clone();
                        let active = running && results[..i].iter().all(Option::is_some);
                        let scheme = scheme.clone();
                        row()
                            .modifier(Modifier::new().fill_max_width().size_in(
                                None,
                                None,
                                Some(Dp(48.0)),
                                None,
                            ))
                            .cross_axis_alignment(CrossAxisAlignment::Center)
                            .children(move || {
                                text(I18N.text(label)).single_line(true);
                                let result = result.clone();
                                let scheme = scheme.clone();
                                boxed()
                                    .modifier(Modifier::new().weight(1.0).padding(Padding::new(
                                        Dp(12.0),
                                        Dp::ZERO,
                                        Dp::ZERO,
                                        Dp::ZERO,
                                    )))
                                    .alignment(Alignment::CenterEnd)
                                    .children(move || match &result {
                                        Some(
                                            result @ (ProbeStatus::Passed(_)
                                            | ProbeStatus::Failed { .. }),
                                        ) => {
                                            let (summary, color) =
                                                if matches!(result, ProbeStatus::Passed(_)) {
                                                    ("providers-probe-passed", scheme.primary)
                                                } else {
                                                    ("providers-probe-failed", scheme.error)
                                                };
                                            probe_result_anchor(
                                                check,
                                                summary,
                                                color,
                                                result.clone(),
                                                detail,
                                            );
                                        }
                                        None if active => {
                                            loading_indicator()
                                                .contained(false)
                                                .modifier(Modifier::new().size(Dp(32.0), Dp(32.0)))
                                                .accessibility_label(probe_status_label(
                                                    check,
                                                    "providers-probe-running",
                                                ));
                                        }
                                        other => {
                                            let summary = if other.is_some() {
                                                "providers-probe-unsupported"
                                            } else {
                                                "providers-probe-pending"
                                            };
                                            text(I18N.text(summary))
                                                .single_line(true)
                                                .color(scheme.on_surface_variant);
                                        }
                                    });
                            });
                    }
                });
        })
        .dismiss_button(move || {
            button()
                .variant(ButtonVariant::Text)
                .on_click_shared(close)
                .child(|| text(I18N.text("drawer-cancel")));
        })
        .confirm_button(move || {
            button()
                .variant(ButtonVariant::Text)
                .enabled(enabled)
                .on_click_shared(run)
                .child(|| text(I18N.text("providers-probe-run")));
        });
}

fn probe_status_label(check: ProbeCheck, status: MessageKey) -> String {
    I18N.format(
        "providers-probe-result",
        [
            ("check", I18N.text(probe_check_label(check)).into()),
            ("status", I18N.text(status).into()),
        ],
    )
}

#[tessera]
fn probe_result_anchor(
    check: ProbeCheck,
    summary: MessageKey,
    color: Color,
    status: ProbeStatus,
    detail: State<Option<ProbeCheck>>,
) {
    let expanded = detail.get() == Some(check);
    boxed().children(move || {
        button()
            .variant(ButtonVariant::Text)
            .content_color(color)
            .modifier(Modifier::new().semantics(SemanticsArgs {
                expanded: Some(expanded),
                ..Default::default()
            }))
            .accessibility_label(probe_status_label(check, summary))
            .on_click(move || detail.set((!expanded).then_some(check)))
            .child(move || text(I18N.text(summary)).single_line(true));
        if expanded {
            probe_response_popup(
                check,
                status.clone(),
                Callback::new(move || {
                    if detail.get() == Some(check) {
                        detail.set(None);
                    }
                }),
            );
        }
    });
}

#[derive(Clone, Copy, PartialEq)]
struct ProbeResponsePlacement(Insets);

impl LayoutModifier for ProbeResponsePlacement {
    fn measure(
        &self,
        input: &LayoutModifierInput<'_>,
        child: &mut dyn LayoutModifierChild,
    ) -> Result<LayoutResult, MeasurementError> {
        let insets = self.0;
        let parent = input.layout_input.parent_constraint();
        let safe = Constraint::new(
            parent.width() - (insets.left.to_px() + insets.right.to_px()),
            parent.height() - (insets.top.to_px() + insets.bottom.to_px()),
        );
        let size = child.measure(&safe)?;
        child.place(PxPosition::ZERO);
        Ok(LayoutResult::new(size))
    }
}

impl PopupPositionPolicy for ProbeResponsePlacement {
    fn position(&self, input: &PopupPositionInput) -> PxPosition {
        let insets = self.0;
        let left = insets.left.to_px().to_f32();
        let top = insets.top.to_px().to_f32();
        let bounds = FloatRect {
            x: input.bounds.x + left,
            y: input.bounds.y + top,
            width: (input.bounds.width - left - insets.right.to_px().to_f32()).max(0.0),
            height: (input.bounds.height - top - insets.bottom.to_px().to_f32()).max(0.0),
        };
        let anchor = input
            .visible_anchor
            .unwrap_or_else(|| input.anchor.window_bounds());
        let width = input.popup_size.width.to_f32();
        let height = input.popup_size.height.to_f32();
        let gap = Dp(8.0).to_pixels_f32();
        let left = anchor.x - gap - width;
        let right = anchor.x + anchor.width + gap;
        let above = anchor.y - gap - height;
        let below = anchor.y + anchor.height + gap;
        let (x, y) = if left >= bounds.x + gap || right + width <= bounds.x + bounds.width - gap {
            (
                if left >= bounds.x + gap { left } else { right },
                anchor.y + (anchor.height - height) / 2.0,
            )
        } else {
            let room_above = anchor.y - bounds.y;
            let room_below = bounds.y + bounds.height - anchor.y - anchor.height;
            let y = if below + height <= bounds.y + bounds.height - gap || room_below >= room_above
            {
                below
            } else {
                above
            };
            (anchor.x + anchor.width - width, y)
        };
        let bounded = |position: f32, start: f32, available: f32, size: f32| {
            let slack = (available - size).max(0.0);
            let margin = gap.min(slack / 2.0);
            position.clamp(start + margin, start + slack - margin)
        };
        PxPosition::from_f32_xy(
            bounded(x, bounds.x, bounds.width, width),
            bounded(y, bounds.y, bounds.height, height),
        )
    }
}

#[tessera]
fn probe_response_popup(check: ProbeCheck, status: ProbeStatus, close: Callback) {
    let (reason, response) = match status {
        ProbeStatus::Passed(response) => (None, Some(response)),
        ProbeStatus::Failed { reason, response } => (Some(reason), response),
        ProbeStatus::Unsupported => return,
    };
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scroll = remember(ScrollableController::new);
    let title = I18N.format(
        "providers-probe-response",
        [("check", I18N.text(probe_check_label(check)).into())],
    );
    let safe = content_insets();
    let placement = ProbeResponsePlacement(safe.map(|insets| insets.get()).unwrap_or_default());
    popup(placement).on_dismiss_request(close).child(move || {
        let reason = reason.clone();
        let response = response.clone();
        let title = title.clone();
        let modifier = Modifier::new();
        let modifier = if safe.is_some() {
            modifier.push_layout(placement)
        } else {
            modifier
        };
        surface()
            .modifier(modifier.width(Dp(360.0)).semantics(SemanticsArgs {
                role: Some(Role::Group),
                label: Some(title.clone()),
                ..Default::default()
            }))
            .shape(theme.shapes.medium)
            .style(theme.color_scheme.surface_container_high.into())
            .elevation(Dp(4.0))
            .block_input(true)
            .child(move || {
                let title = title.clone();
                let reason = reason.clone();
                let response = response.clone();
                column()
                    .modifier(Modifier::new().fill_max_width().padding(Padding::new(
                        Dp(16.0),
                        Dp(0.0),
                        Dp(8.0),
                        Dp(12.0),
                    )))
                    .children(move || {
                        let title = title.clone();
                        row()
                            .modifier(Modifier::new().fill_max_width())
                            .cross_axis_alignment(CrossAxisAlignment::Center)
                            .children(move || {
                                text(title.clone())
                                    .style(theme.typography.title_small)
                                    .modifier(Modifier::new().weight(1.0));
                                icon_button()
                                    .standard()
                                    .icon(filled::CLOSE_SVG)
                                    .accessibility_label(
                                        I18N.text("providers-probe-close-response"),
                                    )
                                    .on_click_shared(close);
                            });
                        let reason = reason.clone();
                        let response = response.clone();
                        column()
                            .modifier(
                                Modifier::new()
                                    .fill_max_width()
                                    .size_in(None, None, None, Some(Dp(216.0)))
                                    .vertical_scroll(scroll),
                            )
                            .children(move || {
                                if let Some(response) = &response {
                                    text(format!("HTTP {}", response.status))
                                        .style(theme.typography.title_small);
                                    space(Dp(8.0));
                                }
                                if let Some(reason) = &reason {
                                    text(reason.clone()).color(theme.color_scheme.error);
                                    space(Dp(8.0));
                                }
                                if let Some(response) = &response {
                                    if response.body.trim().is_empty() {
                                        text(I18N.text("providers-probe-empty-response"));
                                    } else {
                                        text(response.body.to_string())
                                            .style(theme.typography.body_small);
                                    }
                                    if response.truncated {
                                        space(Dp(8.0));
                                        text(I18N.text("providers-probe-truncated-response"))
                                            .color(theme.color_scheme.on_surface_variant);
                                    }
                                } else {
                                    text(I18N.text("providers-probe-no-response"));
                                }
                            });
                    });
            });
    });
}

#[tessera]
fn confirm(
    label: MessageKey,
    body: String,
    close: Callback,
    apply: Callback,
    allowed: Option<bool>,
    title: Option<MessageKey>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let view = basic_dialog()
        .headline(I18N.text(title.unwrap_or(label)))
        .content(move || text(body.clone()))
        .dismiss_button(move || {
            button()
                .variant(ButtonVariant::Text)
                .on_click_shared(close)
                .child(|| text(I18N.text("drawer-cancel")));
        });
    if allowed.unwrap_or(true) {
        view.confirm_button(move || {
            button()
                .variant(ButtonVariant::Text)
                .content_color(theme.color_scheme.error)
                .on_click_shared(apply)
                .child(move || text(I18N.text(label)));
        });
    }
}

#[tessera]
fn authorization(page: ProviderPage) {
    let Some(draft) = page.draft.get() else {
        return;
    };
    let configured = draft.authorized || draft.authorization.is_some();
    let job = page.auth.get();
    let challenge = page.challenge.get();
    let confirmed = page.auth_confirmed.get();
    let action = if configured {
        "providers-auth-sign-in-again"
    } else {
        "providers-auth-sign-in"
    };
    let status = if job.is_some() {
        (
            if confirmed {
                "providers-auth-checking"
            } else if challenge.is_some() {
                "providers-auth-waiting"
            } else {
                "providers-auth-starting"
            },
            false,
        )
    } else {
        page.auth_notice.get().unwrap_or((
            if draft.authorization.is_some() {
                "providers-auth-draft-ready"
            } else if configured {
                "providers-auth-configured"
            } else {
                "providers-auth-needed"
            },
            false,
        ))
    };
    let kind = draft.kind;
    let start = Callback::new(move || page.start_auth());
    let (cancel, confirm) = if let Some(job) = job {
        let actions = job.actions.clone();
        let cancel = Callback::new(move || {
            let _ = actions.send(AuthAction::Cancel);
        });
        let confirm = Callback::new(move || {
            if !page.auth_confirmed.get() && job.actions.send(AuthAction::Confirm).is_ok() {
                page.auth_confirmed.set(true);
            }
        });
        (Some(cancel), Some(confirm))
    } else {
        (None, None)
    };
    authorization_card(I18N.text("providers-auth-card"), move || {
        authorization_display((I18N.text(status.0), status.1))
            .code_optional(challenge.as_ref().map(|value| value.user_code.clone()));
        authorization_actions(action, start, confirmed)
            .cancel_optional(cancel)
            .confirm_optional(confirm)
            .challenge_optional(challenge.clone());
    })
    .heading_content(move || {
        if matches!(kind, Kind::Codex | Kind::Copilot) {
            raster_auth_cover(kind);
        } else {
            opencode_cover();
        }
    });
    space(Dp(12.0));
}

#[tessera]
pub(crate) fn authorization_card(
    label: String,
    body: RenderSlot,
    heading_content: Option<RenderSlot>,
) {
    card()
        .elevated()
        .modifier(Modifier::new().fill_max_width().semantics(SemanticsArgs {
            role: Some(Role::Group),
            label: Some(label),
            ..Default::default()
        }))
        .content(move || {
            column()
                .modifier(Modifier::new().fill_max_width())
                .children(move || {
                    if let Some(heading) = heading_content {
                        heading.render();
                    }
                    body.render();
                });
        });
}

const AUTH_COVER_HEIGHT: Dp = Dp(152.0);

#[tessera]
pub(crate) fn github_auth_cover() {
    // The unmodified white lockup from https://github.com/logos.
    surface()
        .modifier(Modifier::new().fill_max_width().height(AUTH_COVER_HEIGHT))
        .shape(Shape::RECTANGLE)
        .style(Color::from_rgb_u8(13, 17, 23).into())
        .block_input(false)
        .child(move || {
            boxed()
                .modifier(Modifier::new().fill_max_size())
                .alignment(Alignment::Center)
                .children(move || {
                    image()
                        .painter(provider_marks::GITHUB_LOCKUP_WHITE_PNG)
                        .modifier(Modifier::new().size(Dp(208.0), Dp(47.5)));
                });
        });
}

#[tessera]
fn raster_auth_cover(kind: Kind) {
    let art = if kind == Kind::Copilot {
        provider_marks::COPILOT_AUTH_COVER_JPG
    } else {
        provider_marks::CODEX_AUTH_COVER_JPG
    };
    authorization_cover(art.into());
}

#[tessera]
fn authorization_cover(art: Painter) {
    boxed()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .height(AUTH_COVER_HEIGHT)
                .clip_to_bounds(),
        )
        .alignment(Alignment::Center)
        .children(move || {
            // Center-crop the 1200×304 artwork on narrow cards without distorting it.
            image()
                .painter(art.clone())
                .modifier(Modifier::new().required_size(Dp(600.0), AUTH_COVER_HEIGHT));
        });
}

#[tessera]
fn opencode_cover() {
    boxed()
        .modifier(Modifier::new().fill_max_width().height(AUTH_COVER_HEIGHT))
        .alignment(Alignment::CenterStart)
        .children(move || {
            image()
                .painter(provider_marks::OPENCODE_CONSOLE_COVER_SVG)
                .modifier(Modifier::new().fill_max_size());
            image()
                .painter(provider_marks::OPENCODE_WORDMARK_DARK_SVG)
                .modifier(
                    Modifier::new()
                        .padding(Padding::new(Dp(24.0), Dp(0.0), Dp(0.0), Dp(0.0)))
                        .size(Dp(156.0), Dp(28.0)),
                );
        });
}

#[tessera]
pub(crate) fn authorization_display(
    status: (String, bool),
    code: Option<String>,
    title: Option<String>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    column()
        .modifier(Modifier::new().fill_max_width().padding(Padding::new(
            Dp(16.0),
            Dp(16.0),
            Dp(16.0),
            Dp(4.0),
        )))
        .cross_axis_alignment(CrossAxisAlignment::Start)
        .children(move || {
            if let Some(title) = &title {
                text(title.clone()).style(theme.typography.headline_small);
                space(Dp(4.0));
            }
            let line = text(status.0.clone()).style(if title.is_some() {
                theme.typography.body_medium
            } else {
                theme.typography.title_medium
            });
            if status.1 {
                line.color(theme.color_scheme.error)
                    .modifier(Modifier::new().semantics(SemanticsArgs {
                        role: Some(Role::Alert),
                        ..Default::default()
                    }));
            }
            if let Some(code) = &code {
                space(Dp(4.0));
                let code = code.clone();
                let copy = code.clone();
                button()
                    .variant(ButtonVariant::Text)
                    .content_padding(Padding::all(Dp::ZERO))
                    .accessibility_label(
                        I18N.format("providers-auth-copy-code", [("code", code.clone().into())]),
                    )
                    .on_click(move || tessera_platform::clipboard::set_text(&copy))
                    .child(move || text(code.clone()).style(theme.typography.headline_large));
            }
        });
}

#[tessera]
fn authorization_actions(
    action: MessageKey,
    start: Callback,
    confirmed: bool,
    cancel: Option<Callback>,
    confirm: Option<Callback>,
    challenge: Option<DeviceChallenge>,
) {
    authorization_buttons(move || {
        let Some(cancel) = cancel else {
            button()
                .variant(ButtonVariant::Filled)
                .on_click_shared(start)
                .child(move || text(I18N.text(action)));
            return;
        };
        button()
            .variant(ButtonVariant::Text)
            .on_click_shared(cancel)
            .child(|| text(I18N.text("providers-auth-cancel")));
        let address = challenge.as_ref().map(|c| c.verification_url.clone());
        let open_address = address.clone();
        button()
            .variant(ButtonVariant::Outlined)
            .enabled(open_address.is_some())
            .on_click(move || {
                if let Some(address) = &open_address {
                    let _ = crate::connections::open_external_url(address);
                }
            })
            .child(|| text(I18N.text("providers-auth-open-url")));
        button()
            .variant(ButtonVariant::Outlined)
            .enabled(address.is_some())
            .on_click(move || {
                if let Some(address) = &address {
                    tessera_platform::clipboard::set_text(address);
                }
            })
            .child(|| text(I18N.text("providers-auth-copy-url")));
        button()
            .variant(ButtonVariant::Filled)
            .enabled(challenge.is_some() && !confirmed)
            .on_click_optional(confirm)
            .child(|| text(I18N.text("providers-auth-confirm")));
    });
}

#[tessera]
pub(crate) fn authorization_buttons(content: RenderSlot) {
    flow_row()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(Dp(16.0), Dp(8.0)),
        )
        .main_axis_alignment(MainAxisAlignment::Start)
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .item_spacing(Dp(8.0))
        .line_spacing(Dp(4.0))
        .children(move || content.render());
}

#[tessera]
fn empty_state(label: MessageKey) {
    boxed()
        .modifier(Modifier::new().fill_max_width().weight(1.0))
        .alignment(Alignment::Center)
        .children(move || feedback(label, false));
}

#[tessera]
fn notice(note: State<Option<(&'static str, bool)>>) {
    if let Some((label, error)) = note.get() {
        feedback(label, error);
    }
}

#[tessera]
fn feedback(label: MessageKey, error: bool) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let item =
        text(I18N.text(label)).modifier(Modifier::new().padding_symmetric(Dp::ZERO, Dp(8.0)));
    if error {
        item.color(theme.color_scheme.error)
            .modifier(Modifier::new().semantics(SemanticsArgs {
                role: Some(Role::Alert),
                ..Default::default()
            }));
    } else {
        item.color(theme.color_scheme.on_surface_variant);
    }
}

#[tessera]
fn space(height: Dp) {
    spacer().modifier(Modifier::new().height(height));
}

type MessageKey = &'static str;
