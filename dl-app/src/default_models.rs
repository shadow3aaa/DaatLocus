use super::{settings_dialog, settings_group_rows, settings_icon};
use crate::{
    app::bottom_sheet_content,
    host::with_backend,
    providers::models::brand,
    res::{I18N, reasoning_budget},
};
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
        card::{CardColors, CardDefaults, card},
        dialog::basic_dialog,
        icon::icon,
        list_item::{ListItemColors, ListItemDefaults, ListItemVerticalAlignment, list_item},
        loading_indicator::loading_indicator,
        material_icons::{filled, outlined},
        menus::{MenuController, MenuDefaults, MenuPlacement, MenuPosition, menu_anchor},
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
use tessera_ui::modifier::FocusModifierExt as _;
use tessera_ui::{
    Asset, AxisConstraint, Callback, CallbackWith, Color, Dp, LayoutCoordinates, Modifier,
    RenderSlotWith, State,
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
pub(crate) struct Defaults {
    choices: Arc<Vec<Choice>>,
    chat: String,
    fast: Option<String>,
    worker: Option<String>,
    fast_budget: Option<ReasoningBudget>,
    worker_budget: Option<ReasoningBudget>,
    tiers: Arc<[Vec<ReasoningBudget>; 3]>,
    pub(crate) chat_budget: Option<ReasoningBudget>,
    pub(crate) chat_budget_available: bool,
    pub(crate) chat_available: bool,
    auto_title: bool,
}

impl Defaults {
    pub(crate) fn chat_levels(&self) -> Vec<ReasoningBudget> {
        self.tiers[0].clone()
    }

    pub(crate) fn supports_chat_budget(&self, budget: ReasoningBudget) -> bool {
        self.tiers[0].contains(&budget)
    }

    pub(crate) fn has_choices(&self) -> bool {
        !self.choices.is_empty()
    }
}

pub(crate) fn load(backend: &dl_backend::Backend) -> Defaults {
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
        worker: config.worker_model.clone(),
        fast_budget: config.fast_reasoning,
        worker_budget: config.worker_reasoning,
        tiers: Arc::new([
            config.reasoning_options(&config.main_model),
            config.reasoning_options(config.worker_model.as_deref().unwrap_or(&config.main_model)),
            config.reasoning_options(config.fast_model.as_deref().unwrap_or(&config.main_model)),
        ]),
        chat_budget: config.chat_reasoning,
        chat_budget_available: config.chat_supports_reasoning(),
        chat_available: config.main().is_some(),
        auto_title: config.auto_title,
    }
}

fn prompt_labels(kind: PromptKind) -> (&'static str, Option<&'static str>) {
    match kind {
        PromptKind::Main => ("default-prompts-main", None),
        PromptKind::Worker => ("default-prompts-worker", None),
        PromptKind::Title => ("default-prompts-title", None),
        PromptKind::Review => (
            "default-prompts-review",
            Some("default-prompts-review-description"),
        ),
    }
}

#[tessera]
pub(super) fn prompts_form() {
    let data = remember(|| with_backend(|backend| Ok(backend.config().prompts.clone())).ok());
    let editing = remember(|| None::<PromptKind>);
    let Some(settings) = data.get() else {
        save_error(I18N.text("default-models-load-error"));
        return;
    };
    settings_group_rows(vec![
        RenderSlotWith::new(move |shape| {
            prompt_row(shape, PromptKind::Main, editing);
        }),
        RenderSlotWith::new(move |shape| {
            prompt_row(shape, PromptKind::Worker, editing);
        }),
        RenderSlotWith::new(move |shape| {
            prompt_row(shape, PromptKind::Title, editing);
        }),
        RenderSlotWith::new(move |shape| {
            prompt_row(shape, PromptKind::Review, editing);
        }),
    ]);
    if let Some(kind) = editing.get() {
        prompt_dialog(kind, settings, editing, data);
    }
}

#[tessera]
fn prompt_row(shape: Shape, kind: PromptKind, editing: State<Option<PromptKind>>) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let (title, description) = prompt_labels(kind);
    list_item()
        .shape(shape)
        .min_height(Dp(64.0))
        .modifier(Modifier::new().fill_max_width())
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .colors(ListItemColors {
            container_color: scheme.surface_container_lowest,
            ..ListItemDefaults::colors(&scheme)
        })
        .headline(I18N.text(title))
        .supporting_text_optional(description.map(|key| I18N.text(key)))
        .on_click(move || editing.set(Some(kind)))
        .trailing(|| icon().painter(outlined::CHEVRON_RIGHT_SVG));
}

#[tessera]
fn prompt_dialog(
    kind: PromptKind,
    settings: PromptSettings,
    editing: State<Option<PromptKind>>,
    data: State<Option<PromptSettings>>,
) {
    let (title, _) = prompt_labels(kind);
    let editor = remember(|| {
        let mut controller = TextInputController::new(Dp(16.0), Some(Dp(24.0)));
        controller.set_text(settings.editable_text(kind));
        controller
    });
    let failed = remember(|| false);
    let close = Callback::new(move || editing.set(None));
    settings_dialog(close, I18N.text(title), move || {
        basic_dialog()
            .headline(I18N.text(title))
            .content(move || {
                text_field()
                    .outlined()
                    .modifier(Modifier::new().fill_max_width().size_in(
                        None,
                        None,
                        None,
                        Some(Dp(200.0)),
                    ))
                    .min_width(Dp::ZERO)
                    .line_limit(TextFieldLineLimit::MultiLine)
                    .controller(editor)
                    .accessibility_label(I18N.text("default-prompts-editor"))
                    .show_scrollbar(true);
                if failed.get() {
                    save_error(I18N.text("default-models-save-error"));
                }
            })
            .dismiss_button(move || {
                button()
                    .variant(ButtonVariant::Text)
                    .accessibility_label(I18N.text("default-prompts-restore"))
                    .on_click(move || {
                        editor.with_mut(|editor| editor.set_text(kind.default_text()));
                        failed.set(false);
                    })
                    .child(|| text(I18N.text("default-prompts-restore")));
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
pub(super) fn models_form() {
    let data = remember(|| with_backend(|backend| Ok(load(backend))).ok());
    let failed = remember(|| false);
    let sheet = remember(|| BottomSheetController::new(false));
    let selected_role = remember(|| ModelRole::Chat);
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
    let worker = defaults.clone();
    let fast = defaults.clone();
    let edit_budget = CallbackWith::new(move |role| {
        selected_role.set(role);
        failed.set(false);
        sheet.with_mut(BottomSheetController::open);
    });
    let role = selected_role.get();
    let (budget, levels) = role.reasoning(&defaults);
    let levels = levels.to_vec();
    settings_group_rows(vec![
        RenderSlotWith::new(move |shape| {
            model_card(shape, ModelRole::Chat, chat.clone(), update, edit_budget)
        }),
        RenderSlotWith::new(move |shape| {
            model_card(
                shape,
                ModelRole::Worker,
                worker.clone(),
                update,
                edit_budget,
            )
        }),
        RenderSlotWith::new(move |shape| {
            model_card(shape, ModelRole::Fast, fast.clone(), update, edit_budget)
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
        sheet,
        !levels.is_empty(),
        CallbackWith::new(move |next| update.call(role.reasoning_update(next))),
    )
    .budget_optional(budget)
    .provider_default(true)
    .levels(levels)
    .save_failed(failed.get());
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelRole {
    Chat,
    Worker,
    Fast,
}

impl ModelRole {
    fn reasoning(self, defaults: &Defaults) -> (Option<ReasoningBudget>, &[ReasoningBudget]) {
        match self {
            Self::Chat => (defaults.chat_budget, &defaults.tiers[0]),
            Self::Worker => (defaults.worker_budget, &defaults.tiers[1]),
            Self::Fast => (defaults.fast_budget, &defaults.tiers[2]),
        }
    }

    fn reasoning_update(self, budget: Option<ReasoningBudget>) -> ModelDefaultUpdate {
        match self {
            Self::Chat => ModelDefaultUpdate::ChatReasoning(budget),
            Self::Worker => ModelDefaultUpdate::WorkerReasoning(budget),
            Self::Fast => ModelDefaultUpdate::FastReasoning(budget),
        }
    }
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
    role: ModelRole,
    defaults: Defaults,
    update: CallbackWith<ModelDefaultUpdate>,
    edit_budget: CallbackWith<ModelRole>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = &theme.color_scheme;
    let background = scheme.primary_container;
    let foreground = scheme.on_primary_container;
    let (budget, levels) = role.reasoning(&defaults);
    let available = !levels.is_empty();
    let (label, description, asset) = match role {
        ModelRole::Fast => (
            "default-models-fast",
            Some("default-models-fast-description"),
            outlined::BOLT_SVG,
        ),
        ModelRole::Worker => (
            "default-models-worker",
            Some("default-models-worker-description"),
            outlined::SMART_TOY_SVG,
        ),
        ModelRole::Chat => (
            "default-models-chat",
            None,
            outlined::CHAT_BUBBLE_OUTLINE_SVG,
        ),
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
                                    if let Some(key) = description {
                                        text(I18N.text(key))
                                            .style(theme.typography.body_medium)
                                            .color(theme.color_scheme.on_surface_variant);
                                    }
                                });
                        });
                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    model_picker(role == ModelRole::Fast, defaults.clone(), update)
                        .worker(role == ModelRole::Worker);
                    role_budget(available, Callback::new(move || edit_budget.call(role)))
                        .budget_optional(budget);
                });
        });
}

#[tessera]
pub(crate) fn model_picker(
    fast: bool,
    defaults: Defaults,
    update: CallbackWith<ModelDefaultUpdate>,
    compact: Option<bool>,
    worker: Option<bool>,
) {
    let compact = compact.unwrap_or(false);
    let worker = worker.unwrap_or(false);
    let menu = remember(MenuController::new);
    let coordinates = remember(LayoutCoordinates::default);
    let selected = if worker {
        defaults.worker
    } else if fast {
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
        } else if fast || worker {
            "default-models-follow-chat"
        } else {
            "default-models-choose-chat"
        })
    });
    let options = defaults.choices;
    let popup = menu_anchor().controller(menu);
    if compact {
        popup
            .window_anchor(coordinates)
            .placement(MenuPlacement::AboveEnd);
    }
    popup
        .anchor_content(move || {
            let label = label.clone();
            let modifier = if compact {
                Modifier::new().on_layout_coordinates(move |coords| {
                    coordinates.set_if_changed(coords);
                })
            } else {
                Modifier::new().fill_max_width()
            };
            let anchor = button()
                .variant(ButtonVariant::Tonal)
                .modifier(modifier)
                .enabled(!empty)
                .accessibility_label(if compact {
                    I18N.format("composer-model", [("name", label.clone().into())])
                } else {
                    I18N.text(if worker {
                        "default-models-choose-worker"
                    } else if fast {
                        "default-models-choose-fast"
                    } else {
                        "default-models-choose-chat"
                    })
                })
                .on_click(move || menu.with_mut(MenuController::open));
            if !compact {
                anchor.trailing_icon(|| icon().painter(filled::EXPAND_MORE_SVG));
            }
            if let Some((asset, colored)) = art {
                anchor.leading_icon(move || model_art(asset, colored));
            } else if compact {
                anchor.leading_icon(|| icon().painter(outlined::SMART_TOY_SVG));
            }
            anchor.child(move || {
                let name = text(label.clone()).single_line(true);
                if compact {
                    name.modifier(Modifier::new().constrain(
                        Some(AxisConstraint::new(0.into(), Some(Dp(152.0).into()))),
                        None,
                    ));
                }
            });
        })
        .menu_content(move |_| {
            if fast || worker {
                menu_choice(
                    menu,
                    I18N.text("default-models-follow-chat"),
                    selected.is_none(),
                    move || {
                        update.call(if worker {
                            ModelDefaultUpdate::Worker(None)
                        } else {
                            ModelDefaultUpdate::Fast(None)
                        })
                    },
                );
            }
            for item in options.iter() {
                let key = item.key.clone();
                menu_choice(
                    menu,
                    item.name.clone(),
                    selected.as_ref() == Some(&key),
                    move || {
                        update.call(if worker {
                            ModelDefaultUpdate::Worker(Some(key.clone()))
                        } else if fast {
                            ModelDefaultUpdate::Fast(Some(key.clone()))
                        } else {
                            ModelDefaultUpdate::Chat(key.clone())
                        })
                    },
                )
                .supporting_text(item.provider.clone())
                .art_optional(item.art);
            }
        });
}

#[tessera]
fn model_art(asset: Asset, colored: bool) {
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
}

#[tessera]
pub(crate) fn menu_choice(
    menu: State<MenuController>,
    label: String,
    selected: bool,
    choose: Callback,
    supporting_text: Option<String>,
    art: Option<(Asset, bool)>,
    leading_icon: Option<Painter>,
    enabled: Option<bool>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let enabled = enabled.unwrap_or(true);
    let disabled = theme.color_scheme.on_surface.with_alpha(0.38);
    let ink = if enabled {
        theme.color_scheme.on_surface
    } else {
        disabled
    };
    let secondary = if enabled {
        theme.color_scheme.on_surface_variant
    } else {
        disabled
    };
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
        .enabled(enabled)
        .on_click(move || {
            choose.call();
            menu.with_mut(MenuController::close);
        })
        .child(move || {
            let label = label.clone();
            let supporting_text = supporting_text.clone();
            let leading_icon = leading_icon.clone();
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
                    if let Some(painter) = &leading_icon {
                        icon()
                            .painter(painter.clone())
                            .size(Dp(20.0))
                            .tint(secondary);
                        spacer().modifier(Modifier::new().width(Dp(12.0)));
                    } else if let Some((asset, colored)) = art {
                        model_art(asset, colored);
                        spacer().modifier(Modifier::new().width(Dp(12.0)));
                    }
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
fn role_budget(available: bool, edit: Callback, budget: Option<ReasoningBudget>) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let value = if available {
        budget_value(budget)
    } else {
        I18N.text("default-models-budget-unsupported")
    };
    list_item()
        .modifier(Modifier::new().fill_max_width())
        .min_height(Dp(48.0))
        .colors(ListItemColors {
            container_color: scheme.surface_container_lowest,
            ..ListItemDefaults::colors(&scheme)
        })
        .headline(I18N.text("default-models-budget"))
        .enabled(available)
        .accessibility_description(value.clone())
        .trailing(move || text(value.clone()))
        .on_click_shared(edit);
}

#[tessera]
pub(crate) fn budget_sheet(
    sheet: State<BottomSheetController>,
    budget: Option<ReasoningBudget>,
    available: bool,
    update: CallbackWith<Option<ReasoningBudget>>,
    provider_default: Option<bool>,
    levels: Option<Vec<ReasoningBudget>>,
    save_failed: Option<bool>,
) {
    let extra = usize::from(provider_default.unwrap_or(false));
    let levels = Arc::new(levels.unwrap_or_else(|| ReasoningBudget::ALL.to_vec()));
    let last = (levels.len() + extra).saturating_sub(1);
    bottom_sheet(sheet)
        .accessibility_label(I18N.text("default-models-budget"))
        .bottom_sheet_content(move || {
            #[cfg(target_os = "android")]
            use tessera_components::md3::{
                modifier::ModifierExt as _, scrollable::ScrollableController,
            };

            let scheme = use_context::<MaterialTheme>().unwrap().get();
            let current = budget.filter(|b| levels.contains(b));
            let levels = levels.clone();
            let modifier = bottom_sheet_content(Modifier::new().fill_max_width());
            #[cfg(target_os = "android")]
            let modifier = modifier.vertical_scroll(remember(ScrollableController::new));
            column()
                .modifier(modifier.padding_symmetric(Dp(24.0), Dp(16.0)))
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
                                    text(budget_value(current))
                                        .style(scheme.typography.headline_large)
                                        .color(scheme.color_scheme.on_surface);
                                });
                            spacer().modifier(Modifier::new().width(Dp(12.0)));
                            budget_mark(current.unwrap_or_default(), available, Dp(96.0));
                        });
                    spacer().modifier(Modifier::new().height(Dp(28.0)));
                    let levels = levels.clone();
                    let index = current
                        .and_then(|budget| levels.iter().position(|&level| level == budget))
                        .map_or(0, |i| i + extra);
                    if last > 0 {
                        slider(index as f32 / last as f32)
                            .modifier(Modifier::new().fill_max_width())
                            .size(SliderSize::Medium)
                            .steps(last - 1)
                            .accessibility_label(I18N.text("default-models-budget-adjust"))
                            .value_label(budget_value(current))
                            .on_change(move |value| {
                                let step =
                                    (value * last as f32).round().clamp(0.0, last as f32) as usize;
                                let next =
                                    step.checked_sub(extra).and_then(|i| levels.get(i).copied());
                                if available && next != current {
                                    update.call(next);
                                }
                            });
                    }
                    if save_failed.unwrap_or(false) {
                        save_error(I18N.text("default-models-save-error"));
                    }
                });
        });
}

pub(crate) fn budget_value(budget: Option<ReasoningBudget>) -> String {
    budget.map_or_else(|| I18N.text("composer-budget-provider"), budget_label)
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

// Ray anchors and tips in the bulb's 24×24 viewport, ordered by tier.
const BUDGET_RAYS: [(f64, f64, f64, f64); 5] = [
    (12.0, 3.0, 12.0, 1.0),
    (6.15, 4.7, 4.85, 3.3),
    (17.85, 4.7, 19.15, 3.3),
    (3.45, 9.0, 1.55, 8.5),
    (20.55, 9.0, 22.45, 8.5),
];

/// The same bulb at a settled tier, as a single painter for the MD3 icon button.
pub(crate) fn budget_icon(budget: Option<ReasoningBudget>) -> Painter {
    use reasoning_budget::*;
    match budget.unwrap_or(ReasoningBudget::Off) {
        ReasoningBudget::Off => BULB_SVG,
        ReasoningBudget::Low => BULB_LOW_SVG,
        ReasoningBudget::Mid => BULB_MID_SVG,
        ReasoningBudget::High => BULB_HIGH_SVG,
        ReasoningBudget::Xhigh => BULB_XHIGH_SVG,
        ReasoningBudget::Max => BULB_MAX_SVG,
    }
    .into()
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
    boxed()
        .modifier(Modifier::new().size(size, size))
        .alignment(Alignment::Center)
        .children(move || {
            icon()
                .painter(reasoning_budget::BULB_SVG)
                .size(size)
                .tint(tint);
            let unit = size.0 / 24.0;
            for (step, (x, y, tip_x, tip_y)) in BUDGET_RAYS.into_iter().enumerate() {
                let fraction = f64::from((level - step as f32).clamp(0.0, 1.0));
                let dx = tip_x - x;
                let dy = tip_y - y;
                if fraction > 0.0 {
                    boxed()
                        .modifier(Modifier::new().offset(
                            Dp((x + dx * fraction / 2.0 - 12.0) * unit),
                            Dp((y + dy * fraction / 2.0 - 12.0) * unit),
                        ))
                        .children(move || {
                            icon()
                                .painter(reasoning_budget::RAY_SVG)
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
