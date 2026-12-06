use crate::{
    appearance::{Appearance, chat_style},
    host::{submit_message, with_backend},
    res::I18N,
    settings::default_models,
};
use dl_backend::{Actor, Body, FrontendSettings, SandboxStatus, TerminalMode};
use std::collections::BTreeMap;
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    column::column,
    md3::{
        bottom_sheet::BottomSheetController,
        chip::chip,
        icon_button::icon_button,
        lazy_list::lazy_row,
        material_icons::filled,
        menus::{MenuController, MenuPlacement, menu_anchor, menu_item},
        surface::surface,
        text::text,
        text_field::{TextFieldDefaults, TextFieldLineLimit, text_field},
        theme::MaterialTheme,
    },
    painter::Painter,
    row::row,
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_ui::modifier::FocusModifierExt as _;
use tessera_ui::{
    AxisConstraint, CallbackWith, Color, Dp, LayoutCoordinates, Model, ModelInit, Modifier, State,
    key, remember, remember_with_key, tessera, use_context,
};

#[derive(Clone, Default)]
struct Draft {
    text: String,
    files: Vec<(u64, String)>,
    constraints: Vec<String>,
    /// Constraint being typed, when the constraint field is open.
    constraint: Option<String>,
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

fn send(model: Model<ComposerModel>, core: Actor, accepted: CallbackWith<(u64, Body)>) {
    let draft = model.with(|m| {
        m.drafts
            .with(|ds| ds.get(&core).cloned().unwrap_or_default())
    });
    if draft.text.trim().is_empty() && draft.files.is_empty() {
        return;
    }
    let mut constraints = draft.constraints;
    constraints.extend(
        draft
            .constraint
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty()),
    );
    let body = Body {
        text: draft.text,
        attachments: draft.files.iter().map(|f| f.0).collect(),
        constraints,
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
    with_backend(|b| {
        Ok(b.tasks(core)
            .into_iter()
            .filter(|(r, job, _)| r.children.is_empty() && job.phase.live())
            .map(|(r, ..)| r)
            .max_by_key(|r| r.key))
    })
    .ok()
    .flatten()
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
async fn attach(model: Model<ComposerModel>, core: Actor) {
    let mut picker = rfd::AsyncFileDialog::new().set_title(I18N.text("workspace-add-attachment"));
    if let Some(ctx) = tessera_ui::PluginContext::current() {
        picker = picker.set_parent(ctx.window());
    }
    let Some(file) = picker.pick_file().await else {
        return;
    };
    let path = file.path().to_owned();
    let name = file.file_name();
    let result = tessera_ui::on(tessera_ui::Dispatcher::Io, async move {
        use std::io::Read;
        const LIMIT: u64 = 1024 * 1024;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes.len() <= LIMIT as usize && !bytes.is_empty() && !bytes.contains(&0),
            "{invalid}",
            invalid = I18N.text("composer-file-help")
        );
        String::from_utf8(bytes).map_err(|_| anyhow::anyhow!(I18N.text("composer-file-help")))
    })
    .await
    .and_then(|text| with_backend(|b| b.attach_text(&text)));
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
    core: Actor,
    accepted: CallbackWith<(u64, Body)>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let prefs = use_context::<Appearance>()
        .map_or_else(FrontendSettings::default, |a| a.get().settings.get());
    let style = chat_style(theme.typography.body_large, prefs);
    let draft = model.with(|m| {
        m.drafts
            .with(|ds| ds.get(&core).cloned().unwrap_or_default())
    });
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
    let _ = tick.get();
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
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
                    key((d.revision, prefs.chat_font_size_dp), || {
                        text_field()
                            .modifier(Modifier::new().fill_max_width().constrain(
                                None,
                                Some(AxisConstraint::new(
                                    TextFieldDefaults::MIN_HEIGHT.into(),
                                    Some(Dp(136.0).into()),
                                )),
                            ))
                            .min_width(Dp::ZERO)
                            .line_limit(TextFieldLineLimit::MultiLine)
                            .show_scrollbar(true)
                            .initial_text(d.text.clone())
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
                    if !d.constraints.is_empty() {
                        let constraints = d.constraints.clone();
                        lazy_row()
                            .modifier(Modifier::new().fill_max_width().height(Dp(48.0)))
                            .item_spacing(Dp(4.0))
                            .items(constraints.len(), move |i| {
                                let name = constraints[i].clone();
                                chip()
                                    .input(name.clone())
                                    .leading_icon(filled::RULE_SVG)
                                    .remove_accessibility_label(
                                        I18N.format(
                                            "composer-remove",
                                            [("name", name.clone().into())],
                                        ),
                                    )
                                    .on_remove(move || {
                                        edit(model, core, |d| {
                                            if i < d.constraints.len() {
                                                d.constraints.remove(i);
                                            }
                                        })
                                    });
                            });
                    }
                    if d.constraint.is_some() {
                        constraint_field(core, d.revision);
                    }
                    if let Some(error) = &d.error {
                        text(I18N.format("drawer-error", [("reason", error.clone().into())]))
                            .color(theme.color_scheme.error)
                            .style(theme.typography.body_small);
                    }
                    let following = running_task(core).is_some();
                    let can_send =
                        (!d.text.trim().is_empty() || !d.files.is_empty()) && !picking.get();
                    row()
                        .modifier(Modifier::new().fill_max_width())
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            add_menu(core, picking);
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
                                    if let Some(d) = defaults.get() {
                                        default_models::model_picker(false, d, update)
                                            .compact(true);
                                    }
                                });
                            icon_button()
                                .filled()
                                .round()
                                .icon(filled::ARROW_UPWARD_SVG)
                                .enabled(can_send)
                                .accessibility_label(I18N.text(if following {
                                    "composer-follow"
                                } else {
                                    "workspace-send"
                                }))
                                .on_click(move || send(model, core, accepted));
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

#[tessera]
fn add_menu(model: Model<ComposerModel>, core: Actor, picking: State<bool>) {
    let menu = remember(MenuController::new);
    let anchor = remember(LayoutCoordinates::default);
    menu_anchor()
        .controller(menu)
        .window_anchor(anchor)
        .placement(MenuPlacement::AboveStart)
        .anchor_content(move || {
            icon_button()
                .standard()
                .round()
                .icon(filled::ADD_SVG)
                .enabled(!picking.get())
                .modifier(Modifier::new().on_layout_coordinates(move |c| {
                    anchor.set_if_changed(c);
                }))
                .accessibility_label(I18N.text("workspace-extra"))
                .on_click(move || menu.with_mut(MenuController::toggle));
        })
        .menu_content(move |scope| {
            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
            menu_item()
                .menu(scope.clone())
                .leading_icon(filled::ATTACH_FILE_SVG)
                .label(I18N.text("workspace-add-attachment"))
                .on_click(move || picking.set(true));
            menu_item()
                .menu(scope.clone())
                .leading_icon(filled::RULE_SVG)
                .label(I18N.text("workspace-add-constraint"))
                .on_click(move || {
                    edit(model, core, |d| {
                        d.constraint.get_or_insert_with(String::new);
                    })
                });
        });
}

#[tessera]
fn constraint_field(model: Model<ComposerModel>, core: Actor, revision: u64) {
    let commit = move || {
        edit(model, core, |d| {
            if let Some(c) = d.constraint.take() {
                let c = c.trim().to_owned();
                if !c.is_empty() {
                    d.constraints.push(c);
                }
            }
        })
    };
    row()
        .modifier(Modifier::new().fill_max_width())
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            key(revision, || {
                let input = remember(|| {
                    tessera_components::md3::text_input::TextInputController::new(
                        Dp(16.0),
                        None,
                    )
                });
                // The closing menu hands focus back to its anchor; keep asking
                // for a few frames until the field holds it.
                let attempts = remember(|| 0_u8);
                text_field()
                    .outlined()
                    .controller(input)
                    .modifier(Modifier::new().weight(1.0).on_layout_coordinates(move |_| {
                        if attempts.get() < 12 && !input.with(|i| i.is_focused()) {
                            attempts.with_mut(|n| *n += 1);
                            input.with(
                                tessera_components::md3::text_input::TextInputController::request_focus,
                            );
                        }
                    }))
                    .min_width(Dp::ZERO)
                    .label(I18N.text("workspace-add-constraint"))
                    .accessibility_label(I18N.text("workspace-add-constraint"))
                    .on_change(move |s: String| {
                        edit(model, core, |d| d.constraint = Some(s.clone()));
                        s
                    })
                    .on_submit(commit);
            });
            icon_button()
                .standard()
                .round()
                .icon(filled::CHECK_SVG)
                .accessibility_label(I18N.text("composer-constraint-confirm"))
                .on_click(commit);
            icon_button()
                .standard()
                .round()
                .icon(filled::CLOSE_SVG)
                .accessibility_label(I18N.text("composer-constraint-cancel"))
                .on_click(move || edit(model, core, |d| d.constraint = None));
        });
}

/// Select the terminal mode for this session.
#[tessera]
fn permission_menu(model: Model<ComposerModel>, core: Actor) {
    let status = remember(|| read_terminal_mode(core));
    let updates = remember(crate::host::conversation_updates);
    tessera_ui::launch_once(async move {
        let Some((backend, mut updates)) = updates.get() else {
            return;
        };
        let mut last_messages = None;
        loop {
            let messages = updates.borrow_and_update().messages;
            if last_messages != Some(messages)
                && let Some(backend) = backend.upgrade()
                && let Ok(backend) = backend.lock()
                && let Ok(mode) = backend.terminal_mode(core)
            {
                last_messages = Some(messages);
                status.set_if_changed((mode, backend.sandbox_status()));
            }
            if updates.changed().await.is_err() {
                break;
            }
        }
    });
    let menu = remember(MenuController::new);
    let anchor = remember(LayoutCoordinates::default);
    let (active, sandbox) = status.get();
    let available = sandbox == SandboxStatus::Available;
    let runtime = sandbox != SandboxStatus::RuntimeUnavailable;
    let can_launch = runtime && (available || active == TerminalMode::FullAccess);
    let warning = match sandbox {
        SandboxStatus::Available => None,
        SandboxStatus::RuntimeUnavailable => Some(("sandbox-runtime-unavailable", None)),
        SandboxStatus::Unverified(error) => Some(("sandbox-unverified", Some(error))),
        SandboxStatus::Unavailable(error) => Some(("sandbox-unavailable", Some(error))),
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
            icon_button()
                .standard()
                .round()
                .icon(if can_launch {
                    terminal_mode_icon(active)
                } else {
                    tessera_components::md3::material_icons::outlined::WARNING_SVG.into()
                })
                .modifier(Modifier::new().on_layout_coordinates(move |c| {
                    anchor.set_if_changed(c);
                }))
                .accessibility_label(I18N.text("sandbox-title"))
                .accessibility_description(I18N.text(if !can_launch {
                    "sandbox-disabled"
                } else {
                    match active {
                        TerminalMode::Automatic => "sandbox-auto",
                        TerminalMode::Manual => "sandbox-manual",
                        TerminalMode::FullAccess => "sandbox-full",
                    }
                }))
                .on_click(move || menu.with_mut(MenuController::toggle));
        })
        .menu_content(move |scope| {
            if let Some((label, detail)) = &warning {
                menu_item()
                    .menu(scope)
                    .label(I18N.text(label))
                    .supporting_text_optional(detail.clone())
                    .enabled(false);
            }
            for (mode, label, description) in [
                (TerminalMode::Automatic, "sandbox-auto", "sandbox-auto-help"),
                (
                    TerminalMode::Manual,
                    "sandbox-manual",
                    "sandbox-manual-help",
                ),
                (
                    TerminalMode::FullAccess,
                    "sandbox-full",
                    "sandbox-full-help",
                ),
            ] {
                default_models::menu_choice(menu, I18N.text(label), active == mode, move || {
                    if mode != active {
                        choose.call(mode);
                    }
                })
                .supporting_text(I18N.text(description))
                .leading_icon(terminal_mode_icon(mode))
                .enabled(available || (runtime && mode == TerminalMode::FullAccess));
            }
        });
}

fn terminal_mode_icon(mode: TerminalMode) -> Painter {
    use crate::res::terminal_modes::{AUTOMATIC_SVG, FULL_ACCESS_SVG, MANUAL_SVG};
    match mode {
        TerminalMode::Automatic => AUTOMATIC_SVG,
        TerminalMode::Manual => MANUAL_SVG,
        TerminalMode::FullAccess => FULL_ACCESS_SVG,
    }
    .into()
}

fn read_terminal_mode(core: Actor) -> (TerminalMode, SandboxStatus) {
    with_backend(|b| Ok((b.terminal_mode(core)?, b.sandbox_status()))).unwrap_or_default()
}
