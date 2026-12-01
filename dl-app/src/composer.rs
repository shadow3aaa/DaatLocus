use crate::{
    appearance::{Appearance, chat_style},
    host::{submit_message, with_backend},
    res::I18N,
};
use dl_backend::{Actor, Body, FrontendSettings};
use std::collections::BTreeMap;
use tessera_components::{
    alignment::CrossAxisAlignment,
    column::column,
    md3::{
        button::{ButtonVariant, button},
        chip::chip,
        icon::icon,
        icon_button::icon_button,
        lazy_list::lazy_row,
        material_icons::filled,
        menus::{MenuController, MenuPlacement, menu_anchor, menu_item},
        surface::surface,
        text::text,
        text_field::{TextFieldDefaults, TextFieldLineLimit, text_field},
        theme::MaterialTheme,
    },
    row::row,
    spacer::spacer,
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_ui::modifier::FocusModifierExt as _;
use tessera_ui::{
    AxisConstraint, CallbackWith, Color, Dp, LayoutCoordinates, Model, ModelInit, Modifier, State,
    key, remember, tessera, use_context,
};

#[derive(Clone, Default)]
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

fn send(model: Model<ComposerModel>, core: Actor, accepted: CallbackWith<(u64, Body)>) {
    let draft = model.with(|m| {
        m.drafts
            .with(|ds| ds.get(&core).cloned().unwrap_or_default())
    });
    if draft.text.trim().is_empty() && draft.files.is_empty() {
        return;
    }
    let body = Body {
        text: draft.text,
        attachments: draft.files.iter().map(|f| f.0).collect(),
        constraints: Vec::new(),
    };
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
                    if let Some(error) = &d.error {
                        text(I18N.format("drawer-error", [("reason", error.clone().into())]))
                            .color(theme.color_scheme.error)
                            .style(theme.typography.body_small);
                    }
                    let can_send =
                        (!d.text.trim().is_empty() || !d.files.is_empty()) && !picking.get();
                    row()
                        .modifier(Modifier::new().fill_max_width())
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
                            icon_button()
                                .standard()
                                .round()
                                .icon(filled::ADD_SVG)
                                .enabled(!picking.get())
                                .accessibility_label(I18N.text("workspace-add-attachment"))
                                .on_click(move || picking.set(true));
                            spacer().modifier(Modifier::new().weight(1.0));
                            model_menu(core);
                            icon_button()
                                .filled()
                                .round()
                                .icon(filled::ARROW_UPWARD_SVG)
                                .enabled(can_send)
                                .accessibility_label(I18N.text("workspace-send"))
                                .on_click(move || send(model, core, accepted));
                        });
                });
        });
}

#[tessera]
fn model_menu(model: Model<ComposerModel>, core: Actor) {
    let options = remember(|| {
        with_backend(|b| {
            let c = b.config();
            Ok((
                c.main_model.clone(),
                c.models
                    .iter()
                    .map(|(key, m)| (key.clone(), m.model_id.clone()))
                    .collect::<Vec<_>>(),
            ))
        })
        .unwrap_or_default()
    });
    let (selected, models) = options.get();
    let label = models
        .iter()
        .find(|(k, _)| k == &selected)
        .map(|m| m.1.clone())
        .unwrap_or_else(|| I18N.text("workspace-model"));
    let menu = remember(MenuController::new);
    let anchor = remember(LayoutCoordinates::default);
    menu_anchor()
        .controller(menu)
        .window_anchor(anchor)
        .placement(MenuPlacement::AboveStart)
        .anchor_content(move || {
            let name = label.clone();
            button()
                .variant(ButtonVariant::Text)
                .enabled(!selected.is_empty())
                .modifier(Modifier::new().on_layout_coordinates(move |c| {
                    anchor.set_if_changed(c);
                }))
                .accessibility_label(
                    I18N.format("composer-model", [("name", label.clone().into())]),
                )
                .trailing_icon(|| icon().painter(filled::EXPAND_MORE_SVG))
                .child(move || {
                    text(name.clone())
                        .single_line(true)
                        .modifier(Modifier::new().constrain(
                            Some(AxisConstraint::new(0.into(), Some(Dp(152.0).into()))),
                            None,
                        ))
                })
                .on_click(move || menu.with_mut(MenuController::toggle));
        })
        .menu_content(move |scope| {
            for (key, name) in &models {
                let key = key.clone();
                menu_item()
                    .menu(scope.clone())
                    .label(format!("{key} · {name}"))
                    .on_click(move || {
                        let result = with_backend(|b| {
                            b.update_model_defaults(dl_backend::ModelDefaultUpdate::Chat(
                                key.clone(),
                            ))
                            .map(|_| ())
                        });
                        match result {
                            Ok(()) => options.with_mut(|o| o.0 = key.clone()),
                            Err(e) => edit(model, core, |d| d.error = Some(e.to_string())),
                        }
                    });
            }
        });
}
