use crate::{
    appearance::{Appearance, chat_style},
    browser::{BrowserModel, host_input_focus_modifier, take_pending_page_attachments},
    host::{submit_message, with_backend},
    res::I18N,
    settings::default_models,
};
use dl_backend::{Actor, Body, FrontendSettings, TerminalMode, WasmBootProgress, WasmBootStage};
use std::collections::BTreeMap;
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment, MainAxisAlignment},
    boxed::boxed,
    column::column,
    md3::{
        bottom_sheet::BottomSheetController,
        chip::chip,
        divider::horizontal_divider,
        icon_button::icon_button,
        lazy_list::lazy_row,
        material_icons::filled,
        menus::{MenuController, MenuPlacement, menu_anchor, menu_item},
        progress::{circular_progress_indicator, linear_progress_indicator},
        surface::surface,
        text::text,
        text_field::{TextFieldDefaults, TextFieldLineLimit, text_field},
        theme::MaterialTheme,
    },
    painter::Painter,
    row::row,
    spacer::spacer,
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_ui::modifier::{FocusModifierExt as _, ModifierCapabilityExt as _};
use tessera_ui::{
    AxisConstraint, CallbackWith, Color, Dp, KeyboardInput, KeyboardInputModifierNode,
    LayoutCoordinates, Model, ModelInit, Modifier, State, key, remember, remember_with_key,
    tessera, use_context,
    winit::{
        event::ElementState,
        keyboard::{Key, NamedKey},
    },
};

#[derive(Clone, Default, PartialEq)]
struct Draft {
    text: String,
    files: Vec<(u64, String)>,
    revision: u64,
    error: Option<String>,
}

struct ComposerModel {
    drafts: State<BTreeMap<Actor, Draft>>,
}
impl ModelInit for ComposerModel {
    fn init() -> Self {
        Self {
            drafts: State::new(BTreeMap::new()),
        }
    }
}

fn edit(model: Model<ComposerModel>, core: Actor, f: impl FnOnce(&mut Draft)) {
    model.with(|m| m.drafts.with_mut(|map| f(map.entry(core).or_default())));
}

#[derive(Clone, Copy)]
struct ReferenceKeyboard {
    query: State<Option<crate::composer_suggestions::Query>>,
    skills: State<Vec<dl_backend::Skill>>,
    chosen: State<Option<(char, String)>>,
    highlighted: State<Option<usize>>,
}

impl KeyboardInputModifierNode for ReferenceKeyboard {
    fn on_keyboard_input(&self, mut input: KeyboardInput<'_>) {
        let Some(query) = self.query.get() else {
            return;
        };
        let skills = self.skills.get();
        let count = crate::composer_suggestions::reference_count(&query, &skills);
        if count == 0 {
            return;
        }
        for event in input.keyboard_events.iter() {
            if event.state != ElementState::Pressed {
                continue;
            }
            let Key::Named(key) = event.logical_key else {
                continue;
            };
            match key {
                NamedKey::ArrowDown => {
                    let next = self
                        .highlighted
                        .get()
                        .map_or(0, |index| (index + 1) % count);
                    self.highlighted.set(Some(next));
                    input.block_keyboard();
                    return;
                }
                NamedKey::ArrowUp => {
                    let next = self
                        .highlighted
                        .get()
                        .map_or(count - 1, |index| (index + count - 1) % count);
                    self.highlighted.set(Some(next));
                    input.block_keyboard();
                    return;
                }
                NamedKey::Enter => {
                    let index = self.highlighted.get().unwrap_or(0);
                    if let Some(reference) =
                        crate::composer_suggestions::reference_at(&query, &skills, index)
                    {
                        self.chosen
                            .set(Some((query.trigger, reference.id.to_owned())));
                        input.block_keyboard();
                        return;
                    }
                }
                _ => {}
            }
        }
    }
}

fn send(
    model: Model<ComposerModel>,
    core: Actor,
    accepted: CallbackWith<(u64, Body)>,
    diagnostics_requested: State<bool>,
) {
    let draft = model.with(|m| {
        m.drafts
            .with(|ds| ds.get(&core).cloned().unwrap_or_default())
    });
    #[cfg(not(any(
        windows,
        target_os = "linux",
        target_os = "macos",
        target_family = "wasm"
    )))]
    let _ = diagnostics_requested;
    match draft.text.trim() {
        #[cfg(any(
            windows,
            target_os = "linux",
            target_os = "macos",
            target_family = "wasm"
        ))]
        "/export-diagnostics" => {
            diagnostics_requested.set(true);
            edit(model, core, |draft| {
                *draft = Draft {
                    revision: draft.revision.wrapping_add(1),
                    ..Default::default()
                };
            });
            return;
        }
        "/reload" => {
            let result = with_backend(|backend| backend.reload_session_actors(core));
            edit(model, core, |draft| match result {
                Ok(()) => {
                    *draft = Draft {
                        revision: draft.revision.wrapping_add(1),
                        ..Default::default()
                    };
                }
                Err(error) => draft.error = Some(error.to_string()),
            });
            return;
        }
        "/quit" => {
            tessera_platform::window::close();
            return;
        }
        _ => {}
    }
    if draft.text.trim().is_empty() && draft.files.is_empty() {
        return;
    }
    if !with_backend(|backend| Ok(backend.config().main().is_some())).unwrap_or(false) {
        edit(model, core, |draft| {
            draft.error = Some(I18N.text("composer-no-model"));
        });
        return;
    }
    let body = Body {
        text: draft.text,
        attachments: draft.files.iter().map(|f| f.0).collect(),
        ..Body::default()
    };
    // A running main task takes the message as a follow-up; the
    // conversation refresh shows it in that turn.
    if let Some(request) = running_task(core) {
        let result = with_backend(|b| b.follow(request, body));
        edit(model, core, |d| match result {
            Ok(()) => {
                *d = Draft {
                    revision: d.revision + 1,
                    ..Default::default()
                }
            }
            Err(e) => d.error = Some(e.to_string()),
        });
        return;
    }
    let result = submit_message(core, body.clone());
    edit(model, core, |d| match result {
        Ok(key) => {
            accepted.call((key, body));
            *d = Draft {
                revision: d.revision + 1,
                ..Default::default()
            }
        }
        Err(e) => d.error = Some(e.to_string()),
    });
}

/// The session's live main-agent task, if any.
fn running_task(core: Actor) -> Option<dl_backend::Request> {
    with_backend(|b| Ok(b.follow_target(core))).ok().flatten()
}

#[cfg(any(
    windows,
    target_os = "linux",
    target_os = "macos",
    target_family = "wasm"
))]
async fn attach(model: Model<ComposerModel>, core: Actor) {
    const LIMIT: usize = 1024 * 1024;
    let mut picker = rfd::AsyncFileDialog::new().set_title(I18N.text("workspace-add-attachment"));
    if let Some(ctx) = tessera_ui::PluginContext::current() {
        picker = picker.set_parent(ctx.window());
    }
    let Some(file) = picker.pick_file().await else {
        return;
    };
    let name = file.file_name();
    #[cfg(not(target_family = "wasm"))]
    let read_result = {
        let path = file.path().to_owned();
        tessera_ui::on(tessera_ui::Dispatcher::Io, async move {
            use std::io::Read;
            let mut bytes = Vec::new();
            std::fs::File::open(path)?
                .take((LIMIT as u64) + 1)
                .read_to_end(&mut bytes)?;
            anyhow::ensure!(
                bytes.len() <= LIMIT && !bytes.is_empty() && !bytes.contains(&0),
                "{invalid}",
                invalid = I18N.text("composer-file-help")
            );
            String::from_utf8(bytes).map_err(|_| anyhow::anyhow!(I18N.text("composer-file-help")))
        })
        .await
    };
    #[cfg(target_family = "wasm")]
    let read_result: anyhow::Result<String> = {
        let bytes = file.read().await;
        if bytes.len() <= LIMIT && !bytes.is_empty() && !bytes.contains(&0) {
            String::from_utf8(bytes).map_err(|_| anyhow::anyhow!(I18N.text("composer-file-help")))
        } else {
            Err(anyhow::anyhow!(I18N.text("composer-file-help")))
        }
    };
    let result = read_result.and_then(|text| with_backend(|b| b.attach_text(&text)));
    edit(model, core, |d| match result {
        Ok(id) => {
            d.files.push((id, name));
            d.error = None;
        }
        Err(e) => d.error = Some(e.to_string()),
    });
}

#[tessera]
pub(crate) fn composer(
    model: Model<ComposerModel>,
    browser_model: Model<BrowserModel>,
    core: Actor,
    accepted: CallbackWith<(u64, Body)>,
    reference_query: State<Option<crate::composer_suggestions::Query>>,
    reference_selected: State<Option<(char, String)>>,
    reference_highlighted: State<Option<usize>>,
    available_skills: State<Vec<dl_backend::Skill>>,
    diagnostics_requested: State<bool>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let prefs = use_context::<Appearance>()
        .map_or_else(FrontendSettings::default, |a| a.get().settings.get());
    let style = chat_style(theme.typography.body_large, prefs);
    let font_size_dp = prefs.chat_font_size_dp;
    let error_color = theme.color_scheme.error;
    let body_small = theme.typography.body_small;
    let attached_pages = take_pending_page_attachments(browser_model, core);
    if !attached_pages.is_empty() {
        edit(model, core, |d| {
            for page in attached_pages {
                if !d.files.iter().any(|(id, _)| *id == page.attachment_id) {
                    d.files.push((page.attachment_id, page.display_name));
                }
            }
            d.error = None;
        });
    }
    let mut draft = model.with(|m| {
        m.drafts
            .with(|ds| ds.get(&core).cloned().unwrap_or_default())
    });
    let input = remember_with_key((draft.revision, prefs.chat_font_size_dp), || {
        let mut input = tessera_components::md3::text_input::TextInputController::new(
            style.font_size,
            style.line_height,
        );
        input.set_text(&draft.text);
        input
    });
    if let Some((trigger, id)) = reference_selected.get() {
        let prefix = draft
            .text
            .rsplit_once(trigger)
            .map_or_else(String::new, |(prefix, _)| prefix.to_owned());
        let next = format!("{prefix}{trigger}{id} ");
        input.with_mut(|editor| {
            editor.set_text(&next);
            editor.request_focus();
        });
        draft.text = next.clone();
        edit(model, core, |draft| draft.text = next);
        reference_selected.set(None);
        reference_query.set(None);
    }
    let picking = remember(|| false);
    let defaults = remember(|| with_backend(|b| Ok(default_models::load(b))).ok());
    let depth = remember(|| {
        with_backend(|b| Ok(b.session_reasoning(core)))
            .ok()
            .flatten()
    });
    let budget_sheet = remember(|| BottomSheetController::new(false));
    let update = CallbackWith::new(move |change| {
        match with_backend(|b| {
            b.update_model_defaults(change)?;
            Ok(default_models::load(b))
        }) {
            Ok(next) => {
                defaults.set(Some(next));
                depth.set(
                    with_backend(|b| Ok(b.session_reasoning(core)))
                        .ok()
                        .flatten(),
                );
                edit(model, core, |d| d.error = None);
            }
            Err(error) => edit(model, core, |d| d.error = Some(error.to_string())),
        }
    });
    // Task phase changes decide whether a send is a follow-up.
    let tick = remember(|| 0_u64);
    let updates = remember(crate::host::conversation_updates);
    tessera_ui::launch_once(async move {
        let Some((_, mut updates)) = updates.get() else {
            return;
        };
        while updates.changed().await.is_ok() {
            tick.with_mut(|n| *n = n.wrapping_add(1));
        }
    });
    // Task phase lives in the backend; read the update counter here so the
    // render slot's captured values change when task state changes.
    let _ = tick.get();
    let has_input = !draft.text.trim().is_empty() || !draft.files.is_empty();
    let following = running_task(core).is_some();
    let stop = !has_input && with_backend(|b| Ok(b.can_stop_session(core))).unwrap_or(false);
    #[cfg(any(
        windows,
        target_os = "linux",
        target_os = "macos",
        target_family = "wasm"
    ))]
    if picking.get() {
        tessera_ui::launch_once(async move {
            attach(model, core).await;
            picking.set(false);
        });
    }
    surface()
        .modifier(Modifier::new().fill_max_width())
        .shape(theme.shapes.large)
        .style(theme.color_scheme.surface_container_low.into())
        .elevation(Dp(2.0))
        .clip_content(true)
        .child(move || {
            let d = draft.clone();
            column()
                .modifier(Modifier::new().fill_max_width().padding_all(Dp(8.0)))
                .children(move || {
                    key((d.revision, font_size_dp), || {
                        let input_modifier = Modifier::new().fill_max_width().constrain(
                            None,
                            Some(AxisConstraint::new(
                                TextFieldDefaults::MIN_HEIGHT.into(),
                                Some(Dp(136.0).into()),
                            )),
                        );
                        let input_modifier =
                            host_input_focus_modifier(browser_model, input_modifier);
                        let input_modifier =
                            input_modifier.push_keyboard_preview_input(ReferenceKeyboard {
                                query: reference_query,
                                skills: available_skills,
                                chosen: reference_selected,
                                highlighted: reference_highlighted,
                            });
                        text_field()
                            .modifier(input_modifier)
                            .controller(input)
                            .min_width(Dp::ZERO)
                            .line_limit(TextFieldLineLimit::MultiLine)
                            .show_scrollbar(true)
                            .placeholder(I18N.text("composer-placeholder"))
                            .show_indicator(false)
                            .accessibility_label(I18N.text("workspace-message"))
                            .background_color(Color::TRANSPARENT)
                            .focus_background_color(Color::TRANSPARENT)
                            .border_width(Dp::ZERO)
                            .focus_border_width(Dp::ZERO)
                            .style(style)
                            .on_change(move |s: String| {
                                edit(model, core, |d| {
                                    d.text = s.clone();
                                    d.error = None;
                                });
                                {
                                    let token = s.split_whitespace().last().unwrap_or_default();
                                    let query =
                                        if !s.chars().last().is_some_and(char::is_whitespace) {
                                            token.chars().next().and_then(|trigger| {
                                                matches!(trigger, '@' | '/').then(|| {
                                                    crate::composer_suggestions::Query {
                                                        trigger,
                                                        text: token
                                                            .strip_prefix(trigger)
                                                            .unwrap_or(token)
                                                            .to_ascii_lowercase(),
                                                    }
                                                })
                                            })
                                        } else {
                                            None
                                        };
                                    if reference_query.get() != query {
                                        reference_highlighted.set(None);
                                    }
                                    reference_query.set(query);
                                }
                                s
                            });
                    });
                    if !d.files.is_empty() {
                        let files = d.files.clone();
                        let keys = files.clone();
                        lazy_row()
                            .modifier(Modifier::new().fill_max_width().height(Dp(48.0)))
                            .item_spacing(Dp(4.0))
                            .items_with_key(
                                files.len(),
                                move |i| keys[i].0,
                                move |i| {
                                    let (id, name) = &files[i];
                                    let id = *id;
                                    chip()
                                        .input(name.clone())
                                        .remove_accessibility_label(I18N.format(
                                            "composer-remove",
                                            [("name", name.clone().into())],
                                        ))
                                        .on_remove(move || {
                                            edit(model, core, |d| d.files.retain(|f| f.0 != id))
                                        });
                                },
                            );
                    }
                    if let Some(error) = &d.error {
                        text(I18N.format("drawer-error", [("reason", error.clone().into())]))
                            .color(error_color)
                            .style(body_small);
                    }
                    let chat_available = defaults.get().is_some_and(|d| d.chat_available);
                    let can_send = has_input && !picking.get() && chat_available;
                    row()
                        .modifier(Modifier::new().fill_max_width())
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            #[cfg(any(
                                windows,
                                target_os = "linux",
                                target_os = "macos",
                                target_family = "wasm"
                            ))]
                            icon_button()
                                .standard()
                                .round()
                                .icon(filled::ATTACH_FILE_SVG)
                                .enabled(!picking.get())
                                .accessibility_label(I18N.text("workspace-add-attachment"))
                                .on_click(move || picking.set(true));
                            permission_menu(core);
                            let configured = defaults.get();
                            let available =
                                configured.as_ref().is_some_and(|d| d.chat_budget_available);
                            let value = depth.get().filter(|&budget| {
                                configured
                                    .as_ref()
                                    .is_some_and(|d| d.supports_chat_budget(budget))
                            });
                            let bulb =
                                remember_with_key(value.map(|budget| budget.label()), || {
                                    default_models::budget_icon(value)
                                })
                                .get();
                            icon_button()
                                .standard()
                                .round()
                                .icon(bulb)
                                .enabled(available)
                                .accessibility_label(I18N.text("default-models-budget"))
                                .accessibility_description(if available {
                                    default_models::budget_value(value)
                                } else {
                                    I18N.text("composer-budget-unavailable")
                                })
                                .on_click(move || {
                                    budget_sheet.with_mut(BottomSheetController::open)
                                });
                            boxed()
                                .modifier(Modifier::new().weight(1.0))
                                .alignment(Alignment::CenterEnd)
                                .children(move || {
                                    if let Some(available_defaults) = defaults.get()
                                        && available_defaults.has_choices()
                                    {
                                        default_models::model_picker(
                                            false,
                                            available_defaults,
                                            update,
                                        )
                                        .compact(true);
                                    }
                                });
                            icon_button()
                                .filled()
                                .round()
                                .icon(if stop {
                                    filled::STOP_SVG
                                } else {
                                    filled::ARROW_UPWARD_SVG
                                })
                                .enabled(stop || can_send)
                                .accessibility_label(I18N.text(if stop {
                                    "composer-stop-session"
                                } else if following {
                                    "composer-follow"
                                } else {
                                    "workspace-send"
                                }))
                                .on_click(move || {
                                    if stop {
                                        let result = with_backend(|b| b.stop_session(core));
                                        edit(model, core, |d| {
                                            d.error = result.err().map(|e| e.to_string())
                                        });
                                    } else {
                                        send(model, core, accepted, diagnostics_requested);
                                    }
                                });
                        });
                });
        });
    if let Some(d) = defaults.get() {
        default_models::budget_sheet(
            budget_sheet,
            d.chat_budget_available,
            CallbackWith::new(move |next| {
                match with_backend(|b| b.set_session_reasoning(core, next)) {
                    Ok(()) => {
                        depth.set(next);
                        edit(model, core, |d| d.error = None);
                    }
                    Err(error) => edit(model, core, |d| d.error = Some(error.to_string())),
                }
            }),
        )
        .budget_optional(depth.get())
        .provider_default(true)
        .levels(d.chat_levels());
    }
}

#[derive(Clone, PartialEq, Eq)]
enum TerminalUiState {
    Ready,
    #[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
    Starting(WasmBootProgress),
    Unavailable(Option<String>),
}

#[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
pub(crate) fn boot_stage_text(progress: &WasmBootProgress) -> String {
    match progress.stage {
        WasmBootStage::PreparingStorage => I18N.text("terminal-boot-preparing-storage"),
        WasmBootStage::DownloadingAssets => {
            if progress.total_bytes > 0 {
                let loaded = format!("{:.1}", progress.loaded_bytes as f64 / (1024.0 * 1024.0));
                let total = format!("{:.1}", progress.total_bytes as f64 / (1024.0 * 1024.0));
                I18N.format(
                    "terminal-boot-downloading-bytes",
                    [("loaded", loaded.into()), ("total", total.into())],
                )
            } else {
                I18N.text("terminal-boot-downloading")
            }
        }
        WasmBootStage::DecompressingImage => I18N.text("terminal-boot-decompressing"),
        WasmBootStage::StartingVm => {
            if progress.oom_retry {
                I18N.format(
                    "terminal-boot-retrying-memory",
                    [("memory", progress.memory_mib.into())],
                )
            } else {
                I18N.format(
                    "terminal-boot-starting-vm",
                    [("memory", progress.memory_mib.into())],
                )
            }
        }
        WasmBootStage::BootingKernel => {
            if progress.first_boot_unpack {
                I18N.text("terminal-boot-first-unpack")
            } else {
                I18N.text("terminal-boot-kernel")
            }
        }
        WasmBootStage::VerifyingRuntime => I18N.text("terminal-boot-verifying"),
    }
}

#[cfg_attr(not(target_family = "wasm"), allow(dead_code))]
#[tessera]
pub(crate) fn terminal_boot_progress_header(progress: WasmBootProgress) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let stage_text = boot_stage_text(&progress);
    let title = I18N.text("terminal-mode-starting-title");
    let fraction = (f32::from(progress.percent) / 100.0).clamp(0.02, 0.99);
    let pct_text = format!("{}%", progress.percent);
    column()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(Dp(16.0), Dp(10.0)),
        )
        .children(move || {
            let title_row = title.clone();
            let pct_row = pct_text.clone();
            row()
                .modifier(Modifier::new().fill_max_width())
                .main_axis_alignment(MainAxisAlignment::SpaceBetween)
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    text(title_row.clone())
                        .style(theme.typography.label_large)
                        .color(theme.color_scheme.on_surface);
                    text(pct_row.clone())
                        .style(theme.typography.label_medium)
                        .color(theme.color_scheme.primary);
                });
            spacer().modifier(Modifier::new().height(Dp(6.0)));
            linear_progress_indicator()
                .progress(fraction)
                .modifier(Modifier::new().fill_max_width().height(Dp(4.0)))
                .draw_stop_indicator(false)
                .accessibility_label(title.clone())
                .accessibility_description(stage_text.clone());
            spacer().modifier(Modifier::new().height(Dp(6.0)));
            text(stage_text.clone())
                .style(theme.typography.body_small)
                .color(theme.color_scheme.on_surface_variant);
        });
}

/// Select the terminal command-review mode for this session.
#[tessera]
fn permission_menu(model: Model<ComposerModel>, core: Actor) {
    let status = remember(|| read_terminal_mode(core));
    let updates = remember(crate::host::conversation_updates);
    tessera_ui::launch_once(async move {
        let Some((backend, mut updates)) = updates.get() else {
            return;
        };
        let mut last_messages = None;
        let mut last_terminal = None;
        loop {
            let rev = *updates.borrow_and_update();
            if (last_messages != Some(rev.messages) || last_terminal != Some(rev.terminal))
                && let Some(backend) = backend.upgrade()
                && let Ok(backend) = backend.lock()
                && let Ok(mode) = backend.terminal_mode(core)
            {
                last_messages = Some(rev.messages);
                last_terminal = Some(rev.terminal);
                status.set_if_changed((mode, terminal_ui_state(&backend)));
            }
            if updates.changed().await.is_err() {
                break;
            }
        }
    });
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let menu = remember(MenuController::new);
    let anchor = remember(LayoutCoordinates::default);
    let (active, ui_state) = status.get();
    let available = matches!(ui_state, TerminalUiState::Ready);
    let starting_progress = match ui_state {
        TerminalUiState::Starting(progress) => Some(progress),
        TerminalUiState::Ready | TerminalUiState::Unavailable(_) => None,
    };
    let starting = starting_progress.is_some();
    let unavailable_reason = match ui_state {
        TerminalUiState::Unavailable(reason) => reason,
        TerminalUiState::Ready | TerminalUiState::Starting(_) => None,
    };
    let choose =
        CallbackWith::new(
            move |next| match with_backend(|b| b.set_terminal_mode(core, next)) {
                Ok(()) => {
                    status.set_if_changed(read_terminal_mode(core));
                    edit(model, core, |d| d.error = None);
                }
                Err(error) => edit(model, core, |d| d.error = Some(error.to_string())),
            },
        );
    menu_anchor()
        .controller(menu)
        .window_anchor(anchor)
        .placement(MenuPlacement::AboveStart)
        .anchor_content(move || {
            boxed().alignment(Alignment::Center).children(move || {
                if let Some(progress) = starting_progress {
                    let fraction = (f32::from(progress.percent) / 100.0).clamp(0.02, 0.99);
                    circular_progress_indicator()
                        .progress(fraction)
                        .diameter(Dp(40.0))
                        .stroke_width(Dp(2.5))
                        .color(theme.color_scheme.primary)
                        .track_color(theme.color_scheme.surface_container_highest)
                        .accessibility_label(I18N.text("terminal-mode-starting-title"));
                }
                icon_button()
                    .standard()
                    .round()
                    .icon(if available || starting {
                        terminal_mode_icon(active)
                    } else {
                        tessera_components::md3::material_icons::outlined::WARNING_SVG.into()
                    })
                    .modifier(Modifier::new().on_layout_coordinates(move |c| {
                        anchor.set_if_changed(c);
                    }))
                    .accessibility_label(I18N.text("terminal-mode-title"))
                    .accessibility_description(if let Some(progress) = starting_progress {
                        format!("{} ({}%)", boot_stage_text(&progress), progress.percent)
                    } else if !available {
                        I18N.text("terminal-mode-disabled")
                    } else {
                        I18N.text(match active {
                            TerminalMode::Automatic => "terminal-mode-auto",
                            TerminalMode::Confirm => "terminal-mode-confirm",
                            TerminalMode::FullAccess => "terminal-mode-full",
                        })
                    })
                    .on_click(move || menu.with_mut(MenuController::toggle));
            });
        })
        .menu_content(move |scope| {
            if let Some(progress) = starting_progress {
                terminal_boot_progress_header(progress);
                horizontal_divider();
            } else if !available {
                menu_item()
                    .menu(scope)
                    .label(I18N.text("terminal-mode-unavailable"))
                    .supporting_text_optional(unavailable_reason.clone())
                    .enabled(false);
                if cfg!(target_family = "wasm") {
                    menu_item()
                        .menu(scope)
                        .label(I18N.text("terminal-mode-retry"))
                        .on_click(move || {
                            menu.with_mut(MenuController::close);
                            match restart_terminal() {
                                Ok(()) => {
                                    status.set_if_changed(read_terminal_mode(core));
                                    edit(model, core, |d| d.error = None);
                                }
                                Err(error) => {
                                    edit(model, core, |d| d.error = Some(error.to_string()));
                                }
                            }
                        });
                }
            }
            for (mode, label, description) in [
                (
                    TerminalMode::Automatic,
                    "terminal-mode-auto",
                    "terminal-mode-auto-help",
                ),
                (
                    TerminalMode::Confirm,
                    "terminal-mode-confirm",
                    "terminal-mode-confirm-help",
                ),
                (
                    TerminalMode::FullAccess,
                    "terminal-mode-full",
                    "terminal-mode-full-help",
                ),
            ] {
                default_models::menu_choice(menu, I18N.text(label), active == mode, move || {
                    if mode != active {
                        choose.call(mode);
                    }
                })
                .supporting_text(I18N.text(description))
                .leading_icon(terminal_mode_icon(mode))
                .enabled(available);
            }
        });
}

fn terminal_mode_icon(mode: TerminalMode) -> Painter {
    use crate::res::terminal_modes::{AUTOMATIC_SVG, CONFIRM_SVG, FULL_ACCESS_SVG};
    match mode {
        TerminalMode::Automatic => AUTOMATIC_SVG,
        TerminalMode::Confirm => CONFIRM_SVG,
        TerminalMode::FullAccess => FULL_ACCESS_SVG,
    }
    .into()
}

fn terminal_ui_state(backend: &dl_backend::Backend) -> TerminalUiState {
    if backend.terminal_available() {
        return TerminalUiState::Ready;
    }
    #[cfg(target_family = "wasm")]
    {
        match backend.wasm_terminal_state() {
            Some(
                dl_backend::WasmGuestState::Booting(p) | dl_backend::WasmGuestState::Probing(p),
            ) => TerminalUiState::Starting(p),
            Some(dl_backend::WasmGuestState::Unavailable(reason)) => {
                TerminalUiState::Unavailable((!reason.is_empty()).then_some(reason))
            }
            _ => TerminalUiState::Unavailable(None),
        }
    }
    #[cfg(not(target_family = "wasm"))]
    {
        TerminalUiState::Unavailable(None)
    }
}

fn read_terminal_mode(core: Actor) -> (TerminalMode, TerminalUiState) {
    with_backend(|b| Ok((b.terminal_mode(core)?, terminal_ui_state(b))))
        .unwrap_or((TerminalMode::Automatic, TerminalUiState::Unavailable(None)))
}

fn restart_terminal() -> anyhow::Result<()> {
    #[cfg(target_family = "wasm")]
    {
        crate::host::restart_wasm_terminal()
    }
    #[cfg(not(target_family = "wasm"))]
    {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(stage: WasmBootStage) -> WasmBootProgress {
        WasmBootProgress {
            stage,
            percent: 42,
            loaded_bytes: 12 * 1024 * 1024,
            total_bytes: 30 * 1024 * 1024,
            memory_mib: 2047,
            oom_retry: false,
            first_boot_unpack: false,
        }
    }

    #[test]
    fn boot_stage_text_covers_all_stages() {
        let prep = boot_stage_text(&sample(WasmBootStage::PreparingStorage));
        let dl = boot_stage_text(&sample(WasmBootStage::DownloadingAssets));
        let dl_unknown = boot_stage_text(&WasmBootProgress {
            total_bytes: 0,
            ..sample(WasmBootStage::DownloadingAssets)
        });
        let decomp = boot_stage_text(&sample(WasmBootStage::DecompressingImage));
        let vm = boot_stage_text(&sample(WasmBootStage::StartingVm));
        let vm_retry = boot_stage_text(&WasmBootProgress {
            memory_mib: 1024,
            oom_retry: true,
            ..sample(WasmBootStage::StartingVm)
        });
        let kernel = boot_stage_text(&sample(WasmBootStage::BootingKernel));
        let unpack = boot_stage_text(&WasmBootProgress {
            first_boot_unpack: true,
            ..sample(WasmBootStage::BootingKernel)
        });
        let verify = boot_stage_text(&sample(WasmBootStage::VerifyingRuntime));

        for s in [
            &prep,
            &dl,
            &dl_unknown,
            &decomp,
            &vm,
            &vm_retry,
            &kernel,
            &unpack,
            &verify,
        ] {
            assert!(!s.is_empty());
        }
        assert!(
            dl.contains("12.0") && dl.contains("30.0"),
            "unexpected: {dl}"
        );
        assert_ne!(dl, dl_unknown);
        assert!(vm.contains("2047"), "unexpected: {vm}");
        assert!(vm_retry.contains("1024"), "unexpected: {vm_retry}");
        assert_ne!(vm, vm_retry);
        assert_ne!(kernel, unpack);
        assert_ne!(prep, decomp);
        assert_ne!(decomp, verify);
    }

    #[cfg(feature = "headless")]
    mod headless_tests {
        use super::*;
        use tessera_components::ComponentsPackage;
        use tessera_ui::{EntryPoint, headless::HeadlessConfig};

        #[tessera_ui::entry]
        fn boot_progress_header_entry() -> EntryPoint {
            EntryPoint::new(|| {
                tessera_components::md3::theme::material_theme().child(|| {
                    terminal_boot_progress_header(sample(WasmBootStage::DownloadingAssets));
                });
            })
            .package(ComponentsPackage)
        }

        #[test]
        #[ignore = "requires a headless GPU adapter"]
        fn terminal_boot_progress_header_renders_indicator() {
            fn progress_indicators(node: &serde_json::Value) -> usize {
                usize::from(node["accessibility"]["role"] == "ProgressIndicator")
                    + node["children"]
                        .as_array()
                        .map(|children| children.iter().map(progress_indicators).sum::<usize>())
                        .unwrap_or_default()
            }

            let mut renderer = boot_progress_header_entry()
                .into_headless(HeadlessConfig {
                    width: 420,
                    height: 160,
                    scale_factor: 1.0,
                    ..Default::default()
                })
                .unwrap();
            renderer.render_frames(4);
            let snapshot = renderer.snapshot();
            assert_eq!(progress_indicators(&snapshot["root"]), 1);
        }
    }
}
