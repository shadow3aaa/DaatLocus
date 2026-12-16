use super::{ProviderPage, empty_state, notice, space, with_backend};
use crate::{
    app::{bottom_sheet_content, bottom_sheet_partial_height},
    res::{I18N, model_marks as marks, provider_marks},
    settings::SETTINGS_TOOLBAR_SCROLL_TAIL,
};
use dl_backend::{
    CatalogError, CatalogStage, CatalogTransport, DiscoveredModel, ModelApi, ModelCapability,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, OnceLock},
};
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    column::column,
    flow_row::flow_row,
    image_vector::TintMode,
    md3::{
        bottom_sheet::{BottomSheetController, bottom_sheet},
        button::{ButtonVariant, button},
        icon::icon,
        icon_button::icon_button,
        lazy_list::{LazyListController, lazy_column},
        list_item::{
            ListItemColors, ListItemDefaults, ListItemPosition, ListItemSelectionMode,
            ListItemVerticalAlignment, list_item,
        },
        material_icons::{filled, outlined},
        modifier::ModifierExt as _,
        scrollable::ScrollableController,
        surface::surface,
        text::text,
        text_field::text_field,
        theme::MaterialTheme,
        toolbar::{ToolbarColorStyle, floating_toolbar},
    },
    row::row,
    shape_def::Shape,
};
use tessera_foundation::modifier::{ModifierExt as _, Padding};
use tessera_ui::{
    Asset, Callback, Color, Dp, Modifier, State, accesskit::Role, launch, remember, tessera,
    use_context,
};
use tokio::sync::watch;

#[path = "model_editor.rs"]
mod editor;
pub(super) use editor::{EditDraft, edit_sheet};

type Catalog = Arc<BTreeMap<String, DiscoveredModel>>;
#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadError {
    Catalog(CatalogError),
    BackendUnavailable,
    WorkerStart,
    WorkerStopped,
}

impl LoadError {
    fn message(self) -> String {
        use CatalogError::*;
        let Self::Catalog(error) = self else {
            return I18N.text(match self {
                Self::BackendUnavailable => "model-error-backend",
                Self::WorkerStart => "model-error-worker-start",
                Self::WorkerStopped => "model-error-worker-stopped",
                Self::Catalog(_) => unreachable!(),
            });
        };
        I18N.text(match error {
            MissingEndpoint => "model-error-missing-endpoint",
            InvalidEndpoint => "model-error-invalid-endpoint",
            MissingCodexLogin => "model-error-codex-login",
            MissingCopilotToken => "model-error-copilot-token",
            UnusableCodexCredential => "model-error-codex-credential",
            InvalidCopilotTokenResponse => "model-error-copilot-response",
            BodyTooLarge => "model-error-body-limit",
            InvalidJson => "model-error-json",
            MissingCursor => "model-error-missing-cursor",
            RepeatedCursor => "model-error-repeated-cursor",
            MissingModelList(field) => {
                return I18N.format("model-error-missing-list", [("field", field.into())]);
            }
            Http(stage, status) => {
                let key = match (stage, status) {
                    (CatalogStage::Authorization, _) => "model-error-token-http",
                    (_, 401) => "model-error-http-401",
                    (_, 403) => "model-error-http-403",
                    (_, 404) => "model-error-http-404",
                    (_, 429) => "model-error-http-429",
                    _ => "model-error-http",
                };
                return I18N.format(key, [("status", i64::from(status).into())]);
            }
            Transport(stage, cause) => {
                let detail = I18N.text(match cause {
                    CatalogTransport::Timeout => "model-error-timeout",
                    CatalogTransport::HostNotFound => "model-error-dns",
                    CatalogTransport::Refused => "model-error-refused",
                    CatalogTransport::Disconnected => "model-error-disconnected",
                    CatalogTransport::Tls => "model-error-tls",
                    CatalogTransport::Redirect => "model-error-redirect",
                    CatalogTransport::InvalidHttp => "model-error-protocol",
                    CatalogTransport::Other => "model-error-network",
                });
                return if stage == CatalogStage::Authorization {
                    I18N.format("model-error-token-transport", [("cause", detail.into())])
                } else {
                    detail
                };
            }
        })
    }
}

type Reply = Result<Catalog, LoadError>;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Manual,
    Catalog,
}

#[derive(Clone, Default)]
pub(super) struct Picker {
    serial: u64,
    mode: Mode,
    query: String,
    catalog: Option<Catalog>,
    receiver: Option<watch::Receiver<Option<Reply>>>,
    error: Option<LoadError>,
    manual: String,
}

impl Picker {
    pub(super) fn opencode_presets(&self, ids: &[String]) -> BTreeMap<String, ModelApi> {
        let Some(catalog) = &self.catalog else {
            return BTreeMap::new();
        };
        ids.iter()
            .filter_map(|id| {
                catalog
                    .get(id)?
                    .opencode_preset
                    .map(|api| (id.clone(), api))
            })
            .collect()
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct ModelUi {
    pub(super) sheet: State<BottomSheetController>,
    pub(super) state: State<Picker>,
    pub(super) editor: State<Option<EditDraft>>,
}

impl ModelUi {
    pub(super) fn reset(self) {
        self.close();
        self.editor.set(None);
        self.state.with_mut(|s| {
            *s = Picker {
                serial: s.serial,
                ..Default::default()
            }
        });
    }

    fn close(self) {
        self.sheet.with_mut(BottomSheetController::close);
        self.state.with_mut(|s| {
            s.receiver = None;
        });
    }

    fn open(self, page: ProviderPage, mode: Mode) {
        page.note.set(None);
        self.state.with_mut(|s| {
            s.mode = mode;
            s.query.clear();
            s.manual.clear();
            s.error = None;
        });
        self.sheet.with_mut(BottomSheetController::open);
        if mode == Mode::Catalog {
            self.refresh(page);
        }
    }

    fn refresh(self, page: ProviderPage) {
        if self.state.with(|s| s.receiver.is_some()) {
            return;
        }
        let Some(draft) = page.draft.get() else {
            return;
        };
        let Ok(discovery) = with_backend(|backend| {
            let saved = draft.original.as_deref();
            let provider = saved
                .and_then(|name| backend.config().providers.get(name))
                .cloned()
                .unwrap_or_else(|| draft.provider(None));
            Ok(backend.prepare_model_discovery(provider, saved))
        }) else {
            self.state
                .with_mut(|s| s.error = Some(LoadError::BackendUnavailable));
            return;
        };
        let (tx, rx) = watch::channel(None);
        let worker = std::thread::Builder::new()
            .name("dl-model-catalog".into())
            .spawn(move || {
                let result = discovery
                    .run()
                    .map(|entries| {
                        Arc::new(entries.into_iter().map(|e| (e.id.clone(), e)).collect())
                    })
                    .map_err(LoadError::Catalog);
                let _ = tx.send(Some(result));
            });
        self.state.with_mut(|s| {
            s.serial = s.serial.wrapping_add(1);
            s.error = worker.is_err().then_some(LoadError::WorkerStart);
            s.receiver = worker.ok().map(|_| rx);
        });
    }
}

#[tessera]
pub(super) fn model_toolbar(page: ProviderPage) {
    let idle = page.auth.with(Option::is_none);
    let saved = page
        .draft
        .with(|d| d.as_ref().is_some_and(|d| d.original.is_some()));
    let ui = page.model_ui;
    floating_toolbar()
        .color_style(ToolbarColorStyle::Vibrant)
        .accessibility_label(I18N.text("model-toolbar"))
        .content(move || {
            icon_button()
                .standard()
                .icon(filled::SEARCH_SVG)
                .enabled(idle)
                .accessibility_label(I18N.text("model-discover"))
                .on_click(move || ui.open(page, Mode::Catalog));
            button()
                .enabled(idle && saved)
                .leading_icon(|| icon().painter(filled::ADD_SVG))
                .on_click(move || ui.open(page, Mode::Manual))
                .child(|| text(I18N.text("model-add")));
        });
}

#[tessera]
pub(super) fn model_page(page: ProviderPage) {
    let Some(draft) = page.draft.get() else {
        return;
    };
    let ui = page.model_ui;
    let catalog = ui.state.with(|s| s.catalog.clone());
    let saved = draft.original.is_some();
    let entries = Arc::new(
        draft
            .models
            .into_iter()
            .map(|(key, model)| {
                let id = model.model_id;
                let mut entry = catalog
                    .as_ref()
                    .and_then(|c| c.get(&id).cloned())
                    .unwrap_or(DiscoveredModel {
                        id,
                        name: None,
                        family: None,
                        capabilities: Vec::new(),
                        context_window: None,
                        max_output_tokens: None,
                        opencode_preset: None,
                    });
                entry.name = model.details.name;
                if let Some(caps) = model.details.capabilities {
                    entry.capabilities = caps;
                }
                (key, entry)
            })
            .collect::<Vec<_>>(),
    );
    column()
        .modifier(Modifier::new().fill_max_size().padding(Padding::new(
            Dp::ZERO,
            Dp(12.0),
            Dp::ZERO,
            Dp::ZERO,
        )))
        .children(move || {
            notice(page.note);
            if !saved {
                text(I18N.text("model-save-provider-first"));
            }
            if entries.is_empty() {
                empty_state("model-configured-empty");
            } else {
                connected_models(entries.clone()).edit(page);
            }
        });
}

#[tessera]
pub(super) fn model_sheet(page: ProviderPage) {
    let ui = page.model_ui;
    let (serial, mode, receiver) = ui.state.with(|s| (s.serial, s.mode, s.receiver.clone()));
    if let Some(mut rx) = receiver {
        launch(serial, async move {
            let result = loop {
                let received = rx.borrow_and_update().clone();
                if let Some(result) = received {
                    break result;
                }
                if rx.changed().await.is_err() {
                    break Err(LoadError::WorkerStopped);
                }
            };
            ui.state.with_mut(|s| {
                if s.serial != serial || s.receiver.is_none() {
                    return;
                }
                s.receiver = None;
                match result {
                    Ok(catalog) => s.catalog = Some(catalog),
                    Err(error) => s.error = Some(error),
                }
            });
        });
    }
    let title = if mode == Mode::Catalog {
        "model-available"
    } else {
        "model-add"
    };
    let close = Callback::new(move || ui.close());
    let sheet = bottom_sheet(ui.sheet);
    if mode == Mode::Manual {
        sheet.partial_height(bottom_sheet_partial_height(Dp(252.0)));
    }
    sheet
        .on_close_request_shared(close)
        .accessibility_label(I18N.text(title))
        .bottom_sheet_content(move || match mode {
            Mode::Manual => {
                manual_content(page, close);
            }
            Mode::Catalog => {
                catalog_content(page);
            }
        });
}

#[tessera]
fn manual_content(page: ProviderPage, close: Callback) {
    let ui = page.model_ui;
    let scroll = remember(ScrollableController::new);
    let input = ui.state.with(|s| s.manual.clone());
    let id = input.trim();
    let duplicate = page.draft.with(|d| {
        d.as_ref()
            .is_some_and(|d| d.models.values().any(|m| m.model_id == id))
    });
    let allowed = !id.is_empty() && !id.chars().any(char::is_control) && !duplicate;
    let id = id.to_owned();
    let theme = use_context::<MaterialTheme>().unwrap().get();
    column()
        .modifier(
            bottom_sheet_content(Modifier::new().weight(1.0).fill_max_width())
                .vertical_scroll(scroll)
                .padding_symmetric(Dp(20.0), Dp(12.0)),
        )
        .children(move || {
            text(I18N.text("model-add")).style(theme.typography.title_large);
            space(Dp(16.0));
            text_field()
                .outlined()
                .modifier(Modifier::new().fill_max_width())
                .label(I18N.text("model-id"))
                .initial_text(input.clone())
                .on_change(move |v: String| {
                    ui.state.with_mut(|s| s.manual.clone_from(&v));
                    v
                });
            if duplicate {
                text(I18N.text("model-already-added")).color(theme.color_scheme.error);
            }
            if page.note.with(|n| n.is_some_and(|(_, error)| error)) {
                notice(page.note);
            }
            space(Dp(12.0));
            let id = id.clone();
            row()
                .modifier(Modifier::new().fill_max_width())
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    boxed().modifier(Modifier::new().weight(1.0));
                    button()
                        .variant(ButtonVariant::Text)
                        .on_click_shared(close)
                        .child(|| text(I18N.text("drawer-cancel")));
                    let id = id.clone();
                    button()
                        .enabled(allowed)
                        .on_click(move || {
                            if page.add_models(std::slice::from_ref(&id)) {
                                ui.close();
                            }
                        })
                        .child(|| text(I18N.text("providers-add")));
                });
        });
}

#[derive(Clone, PartialEq)]
struct Selection {
    page: ProviderPage,
    added: Arc<BTreeSet<String>>,
    enabled: bool,
}

#[tessera]
fn catalog_content(page: ProviderPage) {
    let ui = page.model_ui;
    let list = remember(LazyListController::new);
    let (raw, catalog, error, loading) = ui.state.with(|s| {
        (
            s.query.clone(),
            s.catalog.clone(),
            s.error,
            s.receiver.is_some(),
        )
    });
    let saved = page
        .draft
        .with(|d| d.as_ref().is_some_and(|d| d.original.is_some()));
    let filter = raw.trim().to_lowercase();
    let added = page.draft.with(|d| {
        d.as_ref()
            .into_iter()
            .flat_map(|d| d.models.values())
            .map(|m| m.model_id.clone())
            .collect::<BTreeSet<_>>()
    });
    let entries = Arc::new(
        catalog
            .iter()
            .flat_map(|c| c.values())
            .filter(|e| {
                filter.is_empty()
                    || e.id.to_lowercase().contains(&filter)
                    || e.name
                        .as_ref()
                        .is_some_and(|n| n.to_lowercase().contains(&filter))
            })
            .map(|model| (model.id.clone(), model.clone()))
            .collect::<Vec<_>>(),
    );
    let visible = Arc::new(
        entries
            .iter()
            .filter(|(_, model)| !added.contains(&model.id))
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>(),
    );
    let no_models = catalog.as_ref().is_none_or(|c| c.is_empty());
    let selection = Selection {
        page,
        added: Arc::new(added),
        enabled: saved && !loading,
    };
    let theme = use_context::<MaterialTheme>().unwrap().get();
    column()
        .modifier(
            // The sheet's own column lays out its drag handle first.
            bottom_sheet_content(Modifier::new().weight(1.0).fill_max_width())
                .padding_symmetric(Dp(20.0), Dp(12.0)),
        )
        .children(move || {
            let visible = visible.clone();
            row()
                .modifier(Modifier::new().fill_max_width())
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    text(I18N.text("model-available"))
                        .style(theme.typography.title_large)
                        .modifier(Modifier::new().weight(1.0));
                    icon_button()
                        .standard()
                        .icon(filled::REFRESH_SVG)
                        .enabled(!loading)
                        .accessibility_label(I18N.text("model-refresh"))
                        .on_click(move || ui.refresh(page));
                    let visible = visible.clone();
                    let count = visible.len();
                    button()
                        .variant(ButtonVariant::Text)
                        .enabled(count > 0 && !loading && saved)
                        .on_click(move || {
                            page.add_models(&visible);
                        })
                        .child(move || {
                            text(
                                I18N.format("model-select-all", [("count", (count as i64).into())]),
                            );
                        });
                });
            if loading {
                text(I18N.text("model-loading")).color(theme.color_scheme.on_surface_variant);
            } else if let Some(error) = error {
                text(error.message()).color(theme.color_scheme.error);
            }
            if !saved {
                text(I18N.text("model-save-provider-first"));
            } else if page.note.with(|n| n.is_some_and(|(_, error)| error)) {
                notice(page.note);
            }
            space(Dp(8.0));
            if entries.is_empty() {
                boxed()
                    .modifier(Modifier::new().fill_max_width().weight(1.0))
                    .alignment(Alignment::Center)
                    .children(move || {
                        if !loading && error.is_none() {
                            empty_state(if no_models {
                                "model-list-empty"
                            } else {
                                "model-no-results"
                            });
                        }
                    });
            } else {
                connected_models(entries.clone())
                    .selection(selection.clone())
                    .controller(list);
            }
            space(Dp(8.0));
            text_field()
                .outlined()
                .modifier(Modifier::new().fill_max_width())
                .label(I18N.text("model-search"))
                .initial_text(raw.clone())
                .on_change(move |v: String| {
                    ui.state.with_mut(|s| s.query.clone_from(&v));
                    list.with_mut(|l| l.scroll_to_item(0, Dp::ZERO));
                    v
                });
        });
}

#[tessera]
fn connected_models(
    entries: Arc<Vec<(String, DiscoveredModel)>>,
    selection: Option<Selection>,
    controller: Option<State<LazyListController>>,
    edit: Option<ProviderPage>,
) {
    let len = entries.len();
    let keys = entries.clone();
    let list = lazy_column()
        .modifier(Modifier::new().fill_max_width().weight(1.0))
        .controller_optional(controller)
        .item_spacing(Dp(2.0))
        .estimated_item_size(Dp(72.0))
        .items_with_key_shared(
            len,
            move |i| keys[i].0.clone(),
            move |i: usize| {
                let position = match (i, len) {
                    (_, 1) => ListItemPosition::Single,
                    (0, _) => ListItemPosition::First,
                    (i, len) if i + 1 == len => ListItemPosition::Last,
                    _ => ListItemPosition::Middle,
                };
                let (key, model) = &entries[i];
                model_row(model.clone(), position)
                    .selection_optional(selection.clone())
                    .edit_optional(edit.map(|page| (page, key.clone())));
            },
        );
    if edit.is_some() {
        list.items_with_key_shared(1, |_| (), |_| space(SETTINGS_TOOLBAR_SCROLL_TAIL));
    }
}

#[tessera]
fn model_row(
    model: DiscoveredModel,
    position: ListItemPosition,
    selection: Option<Selection>,
    edit: Option<(ProviderPage, String)>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let art = brand(&model);
    let initial = model
        .id
        .chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default();
    let caps = model.capabilities;
    let row = list_item()
        .position(position)
        .modifier(Modifier::new().fill_max_width())
        .min_height(Dp(68.0))
        .content_padding(Padding::symmetric(Dp(14.0), Dp(8.0)))
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .colors(ListItemColors {
            container_color: theme.color_scheme.surface_container_high,
            ..ListItemDefaults::colors(&theme.color_scheme)
        })
        .headline(if edit.is_some() {
            model.name.clone().unwrap_or_else(|| model.id.clone())
        } else {
            model.id.clone()
        })
        .leading(move || model_mark(initial.clone()).art_optional(art));
    if selection.is_some() || !caps.is_empty() {
        let caps = caps.clone();
        row.supporting_content(move || capability_chips(caps.clone()));
    }
    if let Some((page, key)) = edit {
        row.trailing(|| icon().painter(outlined::CHEVRON_RIGHT_SVG))
            .on_click(move || editor::open(page, &key, &caps));
    }
    if let Some(selection) = selection {
        let installed = selection.added.contains(&model.id);
        let checked = installed;
        row.selection_mode(ListItemSelectionMode::Multiple)
            .selected(checked)
            .accessibility_description_optional(installed.then(|| I18N.text("model-already-added")))
            .trailing(move || {
                let scheme = theme.color_scheme.clone();
                surface()
                    .modifier(Modifier::new().size(Dp(42.0), Dp(42.0)))
                    .shape(Shape::Ellipse)
                    .style(if checked {
                        scheme.primary.into()
                    } else {
                        scheme.secondary_container.into()
                    })
                    .content_alignment(Alignment::Center)
                    .block_input(false)
                    .child(move || {
                        icon()
                            .painter(if checked {
                                filled::CHECK_SVG
                            } else {
                                filled::ADD_SVG
                            })
                            .tint(if checked {
                                scheme.on_primary
                            } else {
                                scheme.on_secondary_container
                            })
                    });
            });
        if !installed && selection.enabled {
            let page = selection.page;
            let id = model.id;
            row.on_selection_change(move |selected| {
                if selected {
                    page.add_models(std::slice::from_ref(&id));
                }
            });
        }
    }
}

#[tessera]
fn capability_chips(caps: Vec<ModelCapability>) {
    use ModelCapability::*;
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let surface = scheme.surface;
    let dark = 0.2126 * surface.r + 0.7152 * surface.g + 0.0722 * surface.b < 0.5;
    let [modalities, tools, reasoning] = capability_colors(dark);
    let input = [TextInput, ImageInput, AudioInput, VideoInput]
        .into_iter()
        .filter(|cap| caps.contains(cap))
        .collect::<Vec<_>>();
    let output = [TextOutput, ImageOutput, AudioOutput, Embeddings]
        .into_iter()
        .filter(|cap| caps.contains(cap))
        .collect::<Vec<_>>();
    flow_row()
        .item_spacing(Dp(4.0))
        .line_spacing(Dp(4.0))
        .modifier(Modifier::new().padding(Padding::new(Dp::ZERO, Dp(4.0), Dp::ZERO, Dp::ZERO)))
        .children(move || {
            if caps.is_empty() {
                glyph_chip(
                    vec![outlined::HELP_OUTLINE_SVG],
                    I18N.text("model-cap-unknown"),
                    (scheme.surface_container_highest, scheme.on_surface_variant),
                );
            }
            if !input.is_empty() || !output.is_empty() {
                let mut glyphs = input
                    .iter()
                    .map(|&cap| capability_mark(cap).1)
                    .collect::<Vec<_>>();
                if !input.is_empty() && !output.is_empty() {
                    glyphs.push(outlined::CHEVRON_RIGHT_SVG);
                }
                glyphs.extend(output.iter().map(|&cap| capability_mark(cap).1));
                let label = input
                    .iter()
                    .chain(&output)
                    .map(|&cap| I18N.text(capability_mark(cap).0))
                    .collect::<Vec<_>>()
                    .join(", ");
                glyph_chip(glyphs, label, modalities);
            }
            for (cap, colors) in [(Tools, tools), (Reasoning, reasoning)] {
                if caps.contains(&cap) {
                    let (label, glyph) = capability_mark(cap);
                    glyph_chip(vec![glyph], I18N.text(label), colors);
                }
            }
        });
}

fn capability_mark(cap: ModelCapability) -> (&'static str, Asset) {
    use ModelCapability::*;
    match cap {
        TextInput => ("model-cap-text-in", outlined::TEXT_FIELDS_SVG),
        ImageInput => ("model-cap-image-in", outlined::IMAGE_SVG),
        AudioInput => ("model-cap-audio-in", outlined::GRAPHIC_EQ_SVG),
        VideoInput => ("model-cap-video-in", outlined::VIDEOCAM_SVG),
        TextOutput => ("model-cap-text-out", outlined::TEXT_FIELDS_SVG),
        ImageOutput => ("model-cap-image-out", outlined::IMAGE_SVG),
        AudioOutput => ("model-cap-audio-out", outlined::GRAPHIC_EQ_SVG),
        Embeddings => ("model-cap-embeddings", outlined::GRAIN_SVG),
        Tools => ("model-cap-tools", outlined::HANDYMAN_SVG),
        Reasoning => ("model-cap-reasoning", outlined::PSYCHOLOGY_SVG),
    }
}

fn capability_colors(dark: bool) -> [(Color, Color); 3] {
    static LIGHT: OnceLock<[(Color, Color); 3]> = OnceLock::new();
    static DARK: OnceLock<[(Color, Color); 3]> = OnceLock::new();
    *if dark { &DARK } else { &LIGHT }.get_or_init(|| {
        [(65, 136, 76), (155, 105, 21), (43, 115, 159)].map(|(r, g, b)| {
            let scheme = MaterialTheme::from_seed(Color::from_rgb_u8(r, g, b), dark).color_scheme;
            (scheme.primary_container, scheme.on_primary_container)
        })
    })
}

#[tessera]
fn glyph_chip(glyphs: Vec<Asset>, label: String, colors: (Color, Color)) {
    // Informational chips are not controls and do not take keyboard focus.
    surface()
        .shape(Shape::rounded_rectangle(Dp(12.0)))
        .style(colors.0.into())
        .block_input(false)
        .accessibility_role(Role::Label)
        .accessibility_label(label)
        .child(move || {
            let glyphs = glyphs.clone();
            row()
                .modifier(Modifier::new().padding_symmetric(Dp(7.0), Dp(3.0)))
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    for &glyph in &glyphs {
                        icon().painter(glyph).size(Dp(16.0)).tint(colors.1);
                    }
                });
        });
}

pub(crate) fn brand(model: &DiscoveredModel) -> Option<(Asset, bool)> {
    let has = |aliases: &[&str]| {
        [
            &model.id,
            model.name.as_ref().unwrap_or(&model.id),
            model.family.as_ref().unwrap_or(&model.id),
        ]
        .into_iter()
        .any(|name| {
            name.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|part| aliases.iter().any(|alias| part.eq_ignore_ascii_case(alias)))
        })
    };
    Some(if has(&["claude", "anthropic"]) {
        (provider_marks::CLAUDE_SVG, true)
    } else if has(&["gemini"]) {
        (marks::GEMINI_PNG, true)
    } else if has(&["gemma", "google"]) {
        (marks::GOOGLE_SVG, false)
    } else if has(&["deepseek"]) {
        (marks::DEEPSEEK_SVG, false)
    } else if has(&["glm", "zai", "zhipu", "chatglm"]) {
        (marks::ZAI_SVG, false)
    } else if has(&["qwen", "qwen2", "qwen3", "qwq", "alibaba"]) {
        (marks::ALIBABA_SVG, false)
    } else if has(&["kimi", "moonshot", "moonshotai"]) {
        (marks::MOONSHOTAI_SVG, false)
    } else if has(&[
        "mistral",
        "mixtral",
        "codestral",
        "ministral",
        "pixtral",
        "devstral",
        "magistral",
    ]) {
        (marks::MISTRAL_SVG, false)
    } else if has(&["llama", "meta"]) {
        (marks::META_SVG, false)
    } else if has(&["grok", "xai"]) {
        (marks::XAI_SVG, false)
    } else if has(&["minimax", "abab"]) {
        (marks::MINIMAX_SVG, false)
    } else if has(&["mimo", "xiaomi"]) {
        (marks::XIAOMI_SVG, false)
    } else if has(&[
        "gpt", "chatgpt", "openai", "codex", "o1", "o3", "o4", "dall", "whisper",
    ]) {
        (provider_marks::OPENAI_SVG, false)
    } else {
        return None;
    })
}

#[tessera]
fn model_mark(art: Option<(Asset, bool)>, initial: String) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    surface()
        .modifier(Modifier::new().size(Dp(36.0), Dp(36.0)))
        .shape(Shape::Ellipse)
        .style(scheme.secondary_container.into())
        .block_input(false)
        .content_alignment(Alignment::Center)
        .child(move || {
            if let Some((asset, colored)) = art {
                icon()
                    .painter(asset)
                    .size(Dp(25.0))
                    .tint(if colored {
                        Color::WHITE
                    } else {
                        scheme.on_secondary_container
                    })
                    .tint_mode(if colored {
                        TintMode::Multiply
                    } else {
                        TintMode::Solid
                    });
            } else {
                text(initial.clone())
                    .style(theme.typography.title_medium)
                    .color(scheme.on_secondary_container);
            }
        });
}
