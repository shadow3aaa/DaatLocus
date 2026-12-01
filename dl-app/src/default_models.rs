use super::{settings_group_rows, settings_icon};
use crate::{host::with_backend, providers::models::brand, res::I18N};
use dl_backend::{ModelDefaultUpdate, PromptKind, PromptSettings, ReasoningBudget};
use std::sync::Arc;
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    column::column,
    image_vector::TintMode,
    md3::{
        bottom_sheet::{BottomSheetController, bottom_sheet},
        button::{ButtonVariant, button},
        button_groups::{ButtonGroupsController, ButtonGroupsStyle, button_groups},
        card::{CardColors, CardDefaults, card},
        dialog::{basic_dialog, dialog},
        icon::icon,
        list_item::{ListItemColors, ListItemDefaults, ListItemVerticalAlignment, list_item},
        loading_indicator::loading_indicator,
        material_icons::{filled, outlined},
        menus::{MenuController, MenuDefaults, MenuPosition, menu_anchor},
        slider::{SliderSize, slider},
        surface::surface,
        switch::switch,
        text::text,
        text_field::{TextFieldLineLimit, text_field},
        text_input::TextInputController,
        theme::MaterialTheme,
    },
    painter::Painter,
    row::row,
    shape_def::Shape,
    spacer::spacer,
};
use tessera_foundation::modifier::{ModifierExt as _, SemanticsArgs};
use tessera_ui::{
    Asset, Callback, CallbackWith, Color, Dp, Modifier, RenderSlotWith, State,
    accesskit::{Role, Toggled},
    launch, remember, tessera, use_context, with_frame_time,
};

#[derive(Clone, PartialEq)]
struct Choice {
    key: String,
    name: String,
    provider: String,
    art: Option<(Asset, bool)>,
}

#[derive(Clone, PartialEq)]
struct Defaults {
    choices: Arc<Vec<Choice>>,
    chat: String,
    fast: Option<String>,
    budget: ReasoningBudget,
    budget_available: bool,
    auto_title: bool,
}

fn load(backend: &dl_backend::Backend) -> Defaults {
    let config = backend.config();
    let choices = config
        .models
        .iter()
        .filter_map(|(key, model)| {
            let art = backend
                .bundled_model(&model.provider, &model.model_id)
                .and_then(|mut metadata| {
                    if model.details.name.is_some() {
                        metadata.name.clone_from(&model.details.name);
                    }
                    brand(&metadata)
                });
            config
                .providers
                .contains_key(&model.provider)
                .then(|| Choice {
                    key: key.clone(),
                    name: model
                        .details
                        .name
                        .clone()
                        .unwrap_or_else(|| model.model_id.clone()),
                    provider: model.provider.clone(),
                    art,
                })
        })
        .collect();
    Defaults {
        choices: Arc::new(choices),
        chat: config.main_model.clone(),
        fast: config.fast_model.clone(),
        budget: config.fast_reasoning,
        budget_available: config.fast_supports_reasoning(),
        auto_title: config.auto_title,
    }
}

#[tessera]
pub(super) fn default_models_content(prompts: State<bool>) {
    let tabs = remember(|| {
        let mut tabs = ButtonGroupsController::new();
        tabs.set_selected(usize::from(prompts.get()), true);
        tabs
    });
    let group = button_groups()
        .modifier(Modifier::new().fill_max_width())
        .controller(tabs)
        .style(ButtonGroupsStyle::Connected)
        .variant(ButtonVariant::Filled)
        .selection_required(true);
    group.child(
        || text(I18N.text("default-models-tab-models")),
        move |selected| {
            if selected {
                prompts.set(false);
            }
        },
    );
    group.child(
        || text(I18N.text("default-models-tab-prompts")),
        move |selected| {
            if selected {
                prompts.set(true);
            }
        },
    );
    spacer().modifier(Modifier::new().height(Dp(16.0)));
    if prompts.get() {
        prompts_form();
    } else {
        models_form();
    }
}

fn prompt_labels(kind: Option<PromptKind>) -> (&'static str, &'static str) {
    match kind {
        Some(PromptKind::Main) => ("default-prompts-main", "default-prompts-main-description"),
        Some(PromptKind::Worker) => (
            "default-prompts-worker",
            "default-prompts-worker-description",
        ),
        Some(PromptKind::Title) => ("default-prompts-title", "default-prompts-title-description"),
        None => (
            "default-prompts-review",
            "default-prompts-review-description",
        ),
    }
}

#[tessera]
fn prompts_form() {
    let data = remember(|| with_backend(|backend| Ok(backend.config().prompts.clone())).ok());
    let editing = remember(|| None::<PromptKind>);
    let Some(settings) = data.get() else {
        save_error(I18N.text("default-models-load-error"));
        return;
    };
    settings_group_rows(vec![
        RenderSlotWith::new(move |shape| {
            prompt_row(shape, editing).kind(PromptKind::Main);
        }),
        RenderSlotWith::new(move |shape| {
            prompt_row(shape, editing).kind(PromptKind::Worker);
        }),
        RenderSlotWith::new(move |shape| {
            prompt_row(shape, editing).kind(PromptKind::Title);
        }),
        RenderSlotWith::new(move |shape| {
            prompt_row(shape, editing);
        }),
    ]);
    if let Some(kind) = editing.get() {
        prompt_dialog(kind, settings, editing, data);
    }
}

#[tessera]
fn prompt_row(shape: Shape, kind: Option<PromptKind>, editing: State<Option<PromptKind>>) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let (title, description) = prompt_labels(kind);
    let row = list_item()
        .shape(shape)
        .min_height(Dp(64.0))
        .modifier(Modifier::new().fill_max_width())
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .colors(ListItemColors {
            container_color: scheme.surface_container_lowest,
            ..ListItemDefaults::colors(&scheme)
        })
        .headline(I18N.text(title))
        .supporting_text(I18N.text(description))
        .enabled(kind.is_some());
    if let Some(kind) = kind {
        row.on_click(move || editing.set(Some(kind)))
            .trailing(|| icon().painter(outlined::CHEVRON_RIGHT_SVG));
    }
}

#[tessera]
fn prompt_dialog(
    kind: PromptKind,
    settings: PromptSettings,
    editing: State<Option<PromptKind>>,
    data: State<Option<PromptSettings>>,
) {
    let (title, _) = prompt_labels(Some(kind));
    let editor = remember(|| {
        let mut controller = TextInputController::new(Dp(16.0), Some(Dp(24.0)));
        controller.set_text(settings.editable_text(kind));
        controller
    });
    let failed = remember(|| false);
    let close = Callback::new(move || editing.set(None));
    dialog(close)
        .accessibility_label(I18N.text(title))
        .content(move || {
            basic_dialog()
                .headline(I18N.text(title))
                .content(move || {
                    text_field()
                        .outlined()
                        .modifier(Modifier::new().fill_max_width().size_in(
                            None,
                            None,
                            Some(Dp(120.0)),
                            Some(Dp(220.0)),
                        ))
                        .line_limit(TextFieldLineLimit::MultiLine)
                        .controller(editor)
                        .label(I18N.text("default-prompts-editor"))
                        .show_scrollbar(true);
                    if failed.get() {
                        save_error(I18N.text("default-models-save-error"));
                    }
                    button()
                        .variant(ButtonVariant::Text)
                        .accessibility_label(I18N.text("default-prompts-restore"))
                        .on_click(move || {
                            editor.with_mut(|editor| editor.set_text(kind.default_text()));
                            failed.set(false);
                        })
                        .child(|| text(I18N.text("default-prompts-restore")));
                })
                .dismiss_button(move || {
                    button()
                        .variant(ButtonVariant::Text)
                        .accessibility_label(I18N.text("drawer-cancel"))
                        .on_click_shared(close)
                        .child(|| text(I18N.text("drawer-cancel")));
                })
                .confirm_button(move || {
                    button()
                        .accessibility_label(I18N.text("drawer-save"))
                        .on_click(move || {
                            let value = editor.with(TextInputController::text);
                            match with_backend(|backend| {
                                Ok(backend.update_prompt(kind, Some(value))?.clone())
                            }) {
                                Ok(next) => {
                                    data.set(Some(next));
                                    close.call();
                                }
                                Err(_) => failed.set(true),
                            }
                        })
                        .child(|| text(I18N.text("drawer-save")));
                });
        });
}

#[tessera]
fn models_form() {
    let data = remember(|| with_backend(|backend| Ok(load(backend))).ok());
    let failed = remember(|| false);
    let budget_sheet_controller = remember(|| BottomSheetController::new(false));
    let Some(defaults) = data.get() else {
        save_error(I18N.text("default-models-load-error"));
        return;
    };
    let update = CallbackWith::new(move |change| {
        match with_backend(|backend| {
            backend.update_model_defaults(change)?;
            Ok(load(backend))
        }) {
            Ok(next) => {
                data.set(Some(next));
                failed.set(false);
            }
            Err(_) => failed.set(true),
        }
    });
    let chat = defaults.clone();
    let fast = defaults.clone();
    settings_group_rows(vec![
        RenderSlotWith::new(move |shape| model_card(shape, false, chat.clone(), update)),
        RenderSlotWith::new(move |shape| model_card(shape, true, fast.clone(), update)),
    ]);
    spacer().modifier(Modifier::new().height(Dp(12.0)));
    settings_group_rows(vec![
        RenderSlotWith::new(move |shape| {
            budget_row(
                shape,
                defaults.budget,
                defaults.budget_available,
                budget_sheet_controller,
            );
        }),
        RenderSlotWith::new(move |shape| {
            title_row(
                shape,
                defaults.auto_title,
                !defaults.choices.is_empty(),
                update,
            )
        }),
    ]);
    if failed.get() {
        save_error(I18N.text("default-models-save-error"));
    }
    budget_sheet(
        budget_sheet_controller,
        defaults.budget,
        defaults.budget_available,
        update,
    );
}

#[tessera]
fn save_error(label: String) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    text(label)
        .color(theme.color_scheme.error)
        .modifier(Modifier::new().semantics(SemanticsArgs {
            role: Some(Role::Alert),
            ..Default::default()
        }));
}

#[tessera]
fn model_card(
    shape: Shape,
    fast: bool,
    defaults: Defaults,
    update: CallbackWith<ModelDefaultUpdate>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = &theme.color_scheme;
    let background = scheme.primary_container;
    let foreground = scheme.on_primary_container;
    let (label, description, asset) = if fast {
        (
            "default-models-fast",
            "default-models-fast-description",
            outlined::BOLT_SVG,
        )
    } else {
        (
            "default-models-chat",
            "default-models-chat-description",
            outlined::CHAT_BUBBLE_OUTLINE_SVG,
        )
    };
    card()
        .filled()
        .shape(shape)
        .colors(CardColors {
            container_color: scheme.surface_container_lowest,
            content_color: scheme.on_surface,
            ..CardDefaults::card_colors(&theme, scheme.on_surface)
        })
        .modifier(Modifier::new().fill_max_width())
        .content(move || {
            let defaults = defaults.clone();
            column()
                .modifier(Modifier::new().fill_max_width().padding_all(Dp(16.0)))
                .children(move || {
                    row()
                        .cross_axis_alignment(CrossAxisAlignment::Start)
                        .children(move || {
                            settings_icon(asset, background, foreground);
                            spacer().modifier(Modifier::new().width(Dp(12.0)));
                            column()
                                .modifier(Modifier::new().weight(1.0))
                                .children(move || {
                                    let theme = use_context::<MaterialTheme>().unwrap().get();
                                    text(I18N.text(label)).style(theme.typography.title_medium);
                                    text(I18N.text(description))
                                        .style(theme.typography.body_medium)
                                        .color(theme.color_scheme.on_surface_variant);
                                });
                        });
                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    model_picker(fast, defaults.clone(), update);
                });
        });
}

#[tessera]
fn model_picker(fast: bool, defaults: Defaults, update: CallbackWith<ModelDefaultUpdate>) {
    let menu = remember(MenuController::new);
    let selected = if fast {
        defaults.fast
    } else {
        Some(defaults.chat)
    };
    let found = defaults
        .choices
        .iter()
        .find(|entry| Some(&entry.key) == selected.as_ref());
    let art = found.and_then(|entry| entry.art);
    let empty = defaults.choices.is_empty();
    let label = found.map(|entry| entry.name.clone()).unwrap_or_else(|| {
        I18N.text(if empty {
            "default-models-none"
        } else if fast {
            "default-models-follow-chat"
        } else {
            "default-models-choose-chat"
        })
    });
    let options = defaults.choices;
    menu_anchor()
        .controller(menu)
        .anchor_content(move || {
            let label = label.clone();
            let anchor = button()
                .variant(ButtonVariant::Tonal)
                .modifier(Modifier::new().fill_max_width())
                .enabled(!empty)
                .accessibility_label(I18N.text(if fast {
                    "default-models-choose-fast"
                } else {
                    "default-models-choose-chat"
                }))
                .trailing_icon(|| icon().painter(filled::EXPAND_MORE_SVG))
                .on_click(move || menu.with_mut(MenuController::open));
            if let Some((asset, colored)) = art {
                anchor.leading_icon(move || {
                    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
                    icon()
                        .painter(asset)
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
                });
            }
            anchor.child(move || text(label.clone()).single_line(true));
        })
        .menu_content(move |_| {
            if fast {
                default_choice(
                    menu,
                    I18N.text("default-models-follow-chat"),
                    selected.is_none(),
                    move || update.call(ModelDefaultUpdate::Fast(None)),
                );
            }
            for item in options.iter() {
                let key = item.key.clone();
                default_choice(
                    menu,
                    item.name.clone(),
                    selected.as_ref() == Some(&key),
                    move || {
                        update.call(if fast {
                            ModelDefaultUpdate::Fast(Some(key.clone()))
                        } else {
                            ModelDefaultUpdate::Chat(key.clone())
                        })
                    },
                )
                .supporting_text(item.provider.clone());
            }
        });
}

#[tessera]
fn default_choice(
    menu: State<MenuController>,
    label: String,
    selected: bool,
    choose: Callback,
    supporting_text: Option<String>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let ink = theme.color_scheme.on_surface;
    let secondary = theme.color_scheme.on_surface_variant;
    let mark_size = Dp(16.0);
    // The stock selected menu item draws a leading mark. Keep the radio state
    // on the whole row and place a smaller mark in a fixed trailing slot.
    surface()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(Dp(4.0), Dp::ZERO)
                .minimum_interactive_component_size(),
        )
        .style(Color::TRANSPARENT.into())
        .shape(MenuDefaults::item_shape(MenuPosition::Standalone, false))
        .ripple_color(ink)
        .accessibility_role(Role::MenuItemRadio)
        .accessibility_toggled(if selected {
            Toggled::True
        } else {
            Toggled::False
        })
        .accessibility_label(label.clone())
        .accessibility_description_optional(supporting_text.clone())
        .block_input(true)
        .on_click(move || {
            choose.call();
            menu.with_mut(MenuController::close);
        })
        .child(move || {
            let label = label.clone();
            let supporting_text = supporting_text.clone();
            row()
                .modifier(
                    Modifier::new()
                        .fill_max_width()
                        .padding_symmetric(Dp(12.0), Dp(8.0)),
                )
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    let label = label.clone();
                    let supporting_text = supporting_text.clone();
                    column()
                        .modifier(Modifier::new().weight(1.0))
                        .children(move || {
                            text(label.clone())
                                .style(theme.typography.body_large)
                                .color(ink);
                            if let Some(provider) = &supporting_text {
                                text(provider.clone())
                                    .style(theme.typography.body_medium)
                                    .color(secondary);
                            }
                        });
                    spacer().modifier(Modifier::new().width(Dp(12.0)));
                    if selected {
                        icon()
                            .painter(filled::CHECK_SVG)
                            .size(mark_size)
                            .tint(secondary);
                    } else {
                        spacer().modifier(Modifier::new().width(mark_size));
                    }
                });
        });
}

#[tessera]
fn budget_row(
    shape: Shape,
    budget: ReasoningBudget,
    available: bool,
    sheet: State<BottomSheetController>,
) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let value_label = available.then(|| budget_label(budget));
    list_item()
        .shape(shape)
        .min_height(Dp(64.0))
        .modifier(Modifier::new().fill_max_width())
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .colors(ListItemColors {
            container_color: scheme.surface_container_lowest,
            ..ListItemDefaults::colors(&scheme)
        })
        .enabled(available)
        .accessibility_label(I18N.text("default-models-budget"))
        .accessibility_description_optional(value_label.clone())
        .headline(I18N.text("default-models-budget"))
        .on_click(move || sheet.with_mut(BottomSheetController::open))
        .trailing(move || {
            let value_label = value_label.clone();
            row()
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    budget_mark(budget, available, Dp(40.0));
                    if let Some(label) = &value_label {
                        spacer().modifier(Modifier::new().width(Dp(8.0)));
                        text(label.clone());
                    }
                });
        });
}

#[tessera]
fn budget_sheet(
    sheet: State<BottomSheetController>,
    budget: ReasoningBudget,
    available: bool,
    update: CallbackWith<ModelDefaultUpdate>,
) {
    bottom_sheet(sheet)
        .accessibility_label(I18N.text("default-models-budget"))
        .bottom_sheet_content(move || {
            let scheme = use_context::<MaterialTheme>().unwrap().get();
            let current = budget;
            column()
                .modifier(
                    Modifier::new()
                        .fill_max_width()
                        .padding_symmetric(Dp(24.0), Dp(16.0)),
                )
                .children(move || {
                    row()
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            column()
                                .modifier(Modifier::new().weight(1.0))
                                .children(move || {
                                    text(I18N.text("default-models-budget-adjust"))
                                        .style(scheme.typography.title_medium)
                                        .color(scheme.color_scheme.on_surface_variant);
                                    spacer().modifier(Modifier::new().height(Dp(8.0)));
                                    text(budget_label(current))
                                        .style(scheme.typography.headline_large)
                                        .color(scheme.color_scheme.on_surface);
                                });
                            spacer().modifier(Modifier::new().width(Dp(12.0)));
                            budget_mark(current, available, Dp(96.0));
                        });
                    spacer().modifier(Modifier::new().height(Dp(28.0)));
                    let index = budget_index(current);
                    slider(index as f32 / 5.0)
                        .modifier(Modifier::new().fill_max_width())
                        .size(SliderSize::Medium)
                        .steps(4)
                        .accessibility_label(I18N.text("default-models-budget-adjust"))
                        .value_label(budget_label(current))
                        .on_change(move |value| {
                            let next = ReasoningBudget::ALL
                                [(value * 5.0).round().clamp(0.0, 5.0) as usize];
                            if next != current {
                                update.call(ModelDefaultUpdate::Reasoning(next));
                            }
                        });
                });
        });
}

fn budget_label(budget: ReasoningBudget) -> String {
    I18N.text(match budget {
        ReasoningBudget::Off => "default-models-budget-none",
        ReasoningBudget::Low => "default-models-budget-low",
        ReasoningBudget::Mid => "default-models-budget-mid",
        ReasoningBudget::High => "default-models-budget-high",
        ReasoningBudget::Xhigh => "default-models-budget-xhigh",
        ReasoningBudget::Max => "default-models-budget-max",
    })
}

fn budget_index(budget: ReasoningBudget) -> usize {
    ReasoningBudget::ALL
        .iter()
        .position(|candidate| *candidate == budget)
        .unwrap_or_default()
}

async fn animate_budget_level(level: State<f32>, target: f32) {
    let from = level.get();
    if from == target {
        return;
    }
    let duration = 0.18 + 0.03 * ((target - from).abs() - 1.0).max(0.0);
    let start = with_frame_time(|now| now).await;
    loop {
        let done = with_frame_time(|now| {
            let t = (now.saturating_duration_since(start).as_secs_f32() / duration).min(1.0);
            level.set(from + (target - from) * (1.0 - (1.0 - t).powi(3)));
            t == 1.0
        })
        .await;
        if done {
            break;
        }
    }
}

#[tessera]
fn budget_mark(budget: ReasoningBudget, available: bool, size: Dp) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let (background, tint) = if available {
        (scheme.primary_container, scheme.on_primary_container)
    } else {
        (
            scheme.surface_container_high,
            scheme.on_surface.with_alpha(0.38),
        )
    };
    let target = if available { budget_index(budget) } else { 0 };
    let level = remember(|| target as f32);
    launch(target, animate_budget_level(level, target as f32));
    boxed()
        .modifier(
            Modifier::new()
                .size(size, size)
                .clear_and_set_semantics(SemanticsArgs {
                    hidden: true,
                    ..Default::default()
                }),
        )
        .alignment(Alignment::Center)
        .children(move || {
            // Determinate progress is drawn directly by the indicator, so use
            // the eased level rather than the slider's snapped value.
            let visible = if available { level.get() } else { 0.0 };
            loading_indicator()
                .modifier(Modifier::new().size(size, size))
                .contained(false)
                .indicator_color(background)
                .progress(visible / (ReasoningBudget::ALL.len() - 1) as f32);
            budget_bulb(visible, Dp(size.0 * 0.55), tint);
        });
}

#[tessera]
fn budget_bulb(level: f32, size: Dp, tint: Color) {
    // Ray anchors and tips are in the bulb's 24×24 viewport, ordered by tier.
    const RAYS: [(f64, f64, f64, f64); 5] = [
        (12.0, 3.0, 12.0, 1.0),
        (6.15, 4.7, 4.85, 3.3),
        (17.85, 4.7, 19.15, 3.3),
        (3.45, 9.0, 1.55, 8.5),
        (20.55, 9.0, 22.45, 8.5),
    ];
    let (bulb, ray) = remember(|| {
        (
            Painter::from(include_bytes!("../assets/reasoning-budget/bulb.svg").as_slice()),
            Painter::from(include_bytes!("../assets/reasoning-budget/ray.svg").as_slice()),
        )
    })
    .get();
    boxed()
        .modifier(Modifier::new().size(size, size))
        .alignment(Alignment::Center)
        .children(move || {
            icon().painter(bulb.clone()).size(size).tint(tint);
            let unit = size.0 / 24.0;
            for (step, (x, y, tip_x, tip_y)) in RAYS.into_iter().enumerate() {
                let fraction = f64::from((level - step as f32).clamp(0.0, 1.0));
                let dx = tip_x - x;
                let dy = tip_y - y;
                if fraction > 0.0 {
                    let ray = ray.clone();
                    boxed()
                        .modifier(Modifier::new().offset(
                            Dp((x + dx * fraction / 2.0 - 12.0) * unit),
                            Dp((y + dy * fraction / 2.0 - 12.0) * unit),
                        ))
                        .children(move || {
                            icon()
                                .painter(ray.clone())
                                .size(Dp(dx.hypot(dy) * fraction * 2.0 * unit))
                                .tint(tint)
                                .rotation(dy.atan2(dx).to_degrees() as f32);
                        });
                }
            }
        });
}

#[tessera]
fn title_row(
    shape: Shape,
    enabled: bool,
    has_models: bool,
    update: CallbackWith<ModelDefaultUpdate>,
) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    list_item()
        .shape(shape)
        .min_height(Dp(64.0))
        .modifier(Modifier::new().fill_max_width())
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .colors(ListItemColors {
            container_color: scheme.surface_container_lowest,
            ..ListItemDefaults::colors(&scheme)
        })
        .headline(I18N.text("default-models-auto-title"))
        .trailing(move || {
            switch(enabled)
                .enabled(has_models || enabled)
                .accessibility_label(I18N.text("default-models-auto-title"))
                .on_toggle(move |value| update.call(ModelDefaultUpdate::AutoTitle(value)));
        });
}
