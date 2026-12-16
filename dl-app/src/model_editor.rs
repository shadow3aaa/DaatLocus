use std::collections::BTreeMap;

use super::{ProviderPage, space, with_backend};
use crate::app::safe_content_below;
use crate::providers::MessageKey;
use crate::res::I18N;
use dl_backend::{ModelApi, ModelCapability, ModelDetails, ModelUpdate};
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment, MainAxisAlignment},
    boxed::boxed,
    column::column,
    flow_row::flow_row,
    md3::{
        button::{ButtonVariant, button},
        button_groups::{
            ButtonGroupsController, ButtonGroupsSelectionMode, ButtonGroupsStyle, button_groups,
        },
        chip::{ChipVariant, chip},
        icon_button::icon_button,
        material_icons::filled,
        modifier::ModifierExt as _,
        scrollable::ScrollableController,
        surface::surface,
        text::text,
        text_field::{TextFieldLineLimit, text_field},
        text_input::TextInputController,
        theme::MaterialTheme,
    },
    row::row,
    shape_def::{RoundedCorner, Shape},
};
use tessera_foundation::modifier::{ModifierExt as _, Padding};
use tessera_ui::{
    Callback, CallbackWith, Dp, FocusProperties, Modifier, State,
    accesskit::Role,
    key,
    modifier::FocusModifierExt as _,
    popup::{WindowOrigin, popup},
    remember, tessera, use_context,
};

#[derive(Clone, PartialEq)]
pub(in crate::providers) struct EditDraft {
    key: String,
    id: String,
    name: String,
    details: ModelDetails,
    inferred: Vec<ModelCapability>,
    context: String,
    temperature: String,
    output: String,
    output_configurable: bool,
    user_agent: String,
    headers: String,
    body: String,
    compatible: bool,
    open_code: bool,
    preset_api: ModelApi,
    advanced: bool,
    save_error: bool,
}

impl EditDraft {
    fn update(&self) -> Result<ModelUpdate, MessageKey> {
        let name = self.name.trim();
        if name.chars().any(char::is_control) {
            return Err("model-edit-invalid-name");
        }
        let mut details = self.details.clone();
        details.name = (!name.is_empty() && name != self.id).then(|| name.to_owned());
        details.context_window = Some(positive(&self.context).ok_or("model-edit-invalid-context")?);
        if self.open_code {
            // The provider preset owns the OpenCode transport identity. Stored
            // model-level User-Agent/header values are not part of the request.
            details.user_agent = None;
            details.headers = Default::default();
        } else {
            details.user_agent = ModelDetails::parse_user_agent_template(false, &self.user_agent)
                .map_err(|_| "model-edit-invalid-user-agent")?;
            details.headers = ModelDetails::parse_headers_for(false, &self.headers)
                .map_err(|_| "model-edit-invalid-headers")?;
        }
        details.body_json = ModelDetails::parse_body_for(self.open_code, &self.body)
            .map_err(|_| "model-edit-invalid-body")?;
        let temperature = optional(&self.temperature, "model-edit-invalid-temperature", |s| {
            s.parse::<f64>()
                .ok()
                .filter(|value| (0.0..=2.0).contains(value))
        })?;
        Ok(ModelUpdate {
            details,
            temperature,
            max_completion_tokens: optional(&self.output, "model-edit-invalid-output", positive)?,
        })
    }

    fn capabilities(&self) -> &[ModelCapability] {
        self.details
            .capabilities
            .as_deref()
            .unwrap_or(&self.inferred)
    }

    fn selected_api(&self) -> ModelApi {
        if self.open_code {
            self.details.opencode_api.unwrap_or(self.preset_api)
        } else {
            self.details.api
        }
    }
}

fn positive(text: &str) -> Option<usize> {
    text.trim().parse::<usize>().ok().filter(|n| *n > 0)
}

fn optional<T>(
    text: &str,
    error: MessageKey,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Result<Option<T>, MessageKey> {
    let text = text.trim();
    if text.is_empty() {
        Ok(None)
    } else {
        parse(text).map(Some).ok_or(error)
    }
}

pub(super) fn open(page: ProviderPage, key: &str, inferred: &[ModelCapability]) {
    let Some(draft) = page.draft.get() else {
        return;
    };
    let Some(model) = draft.models.get(key) else {
        return;
    };
    let bundled =
        with_backend(|backend| Ok(backend.bundled_model(&model.provider, &model.model_id)))
            .ok()
            .flatten();
    let inferred = if inferred.is_empty() && model.details.capabilities.is_none() {
        bundled
            .as_ref()
            .map_or_else(Vec::new, |m| m.capabilities.clone())
    } else {
        inferred.to_vec()
    };
    let provider = draft.provider(None);
    let open_code = matches!(
        draft.kind,
        crate::providers::Kind::Zen | crate::providers::Kind::Go
    );
    let (user_agent, headers) = if open_code {
        let mut headers: BTreeMap<_, _> = dl_backend::open_code_identity_headers()
            .into_iter()
            .collect();
        let user_agent = headers.remove("user-agent").unwrap_or_default();
        (user_agent, headers)
    } else {
        (
            model.details.user_agent.clone().unwrap_or_default(),
            model.details.headers.clone(),
        )
    };
    page.model_ui.editor.set(Some(EditDraft {
        key: key.into(),
        id: model.model_id.clone(),
        name: model
            .details
            .name
            .clone()
            .unwrap_or_else(|| model.model_id.clone()),
        details: model.details.clone(),
        inferred,
        context: model
            .details
            .context_window
            .filter(|&n| n > 0)
            .or_else(|| bundled.as_ref().and_then(|m| m.context_window))
            .map(|n| n.to_string())
            .unwrap_or_default(),
        temperature: model
            .temperature
            .map(|value| value.to_string())
            .unwrap_or_default(),
        output: model
            .max_completion_tokens
            .map(|value| value.to_string())
            .unwrap_or_default(),
        output_configurable: draft.kind != crate::providers::Kind::Codex,
        user_agent,
        headers: if headers.is_empty() {
            String::new()
        } else {
            serde_json::to_string_pretty(&headers).unwrap_or_default()
        },
        body: model.details.body_json.clone().unwrap_or_default(),
        compatible: matches!(
            draft.kind,
            crate::providers::Kind::Compatible | crate::providers::Kind::OpenAi
        ),
        open_code,
        preset_api: provider.model_api(model),
        advanced: false,
        save_error: false,
    }));
}

fn change(state: State<Option<EditDraft>>, f: impl FnOnce(&mut EditDraft)) {
    state.with_mut(|entry| {
        if let Some(entry) = entry {
            f(entry);
            entry.save_error = false;
        }
    });
}

const EDITOR_TOP_GAP: Dp = Dp(32.0);

/// A modal anchored to the bottom edge, without the resizable sheet's drag semantics.
#[tessera]
pub(in crate::providers) fn edit_sheet(page: ProviderPage) {
    let state = page.model_ui.editor;
    let Some(draft) = state.get() else { return };
    let close = Callback::new(move || state.set(None));
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    popup(WindowOrigin)
        .modal(true)
        .dismiss_on_outside_press(false)
        .dismiss_on_escape(true)
        .dismiss_on_back(true)
        .on_dismiss_request(close)
        .child(move || {
            let draft = draft.clone();
            boxed()
                .modifier(Modifier::new().fill_max_size())
                .alignment(Alignment::BottomCenter)
                .children(move || {
                    surface()
                        .style(scheme.scrim.with_alpha(0.32).into())
                        .modifier(Modifier::new().fill_max_size())
                        .accessibility_focusable(false)
                        .on_click_shared(close);
                    let draft = draft.clone();
                    boxed()
                        .modifier(Modifier::new().fill_max_size().padding(Padding::new(
                            Dp::ZERO,
                            EDITOR_TOP_GAP,
                            Dp::ZERO,
                            Dp::ZERO,
                        )))
                        .alignment(Alignment::BottomCenter)
                        .children(move || {
                            let draft = draft.clone();
                            surface()
                                .modifier(
                                    Modifier::new()
                                        .size_in(None, Some(Dp(640.0)), None, Some(Dp(790.0)))
                                        .fill_max_size(),
                                )
                                .style(scheme.surface_container_low.into())
                                .shape(Shape::RoundedRectangle {
                                    top_left: RoundedCorner::manual(Dp(28.0), 3.0),
                                    top_right: RoundedCorner::manual(Dp(28.0), 3.0),
                                    bottom_left: RoundedCorner::ZERO,
                                    bottom_right: RoundedCorner::ZERO,
                                })
                                .block_input(true)
                                .accessibility_role(Role::Dialog)
                                .accessibility_label(I18N.text("model-edit"))
                                .child(move || editor_form(page, draft.clone(), close));
                        });
                });
        });
}

#[tessera]
fn editor_form(page: ProviderPage, draft: EditDraft, close: Callback) {
    let state = page.model_ui.editor;
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let advanced = draft.advanced;
    let invalid = draft.update().err();
    column()
        .modifier(
            safe_content_below(Modifier::new().fill_max_size(), EDITOR_TOP_GAP)
                .padding_symmetric(Dp(20.0), Dp(12.0)),
        )
        .children(move || {
            boxed()
                .modifier(Modifier::new().fill_max_width().height(Dp(48.0)))
                .alignment(Alignment::Center)
                .children(move || {
                    text(I18N.text("model-edit")).style(theme.typography.title_large);
                    icon_button()
                        .standard()
                        .icon(filled::CLOSE_SVG)
                        .modifier(Modifier::new().align(Alignment::CenterStart))
                        .accessibility_label(I18N.text("model-edit-close"))
                        .on_click_shared(close);
                });
            space(Dp(12.0));
            choices(
                vec!["model-edit-basic", "model-edit-advanced"],
                vec![usize::from(advanced)],
                CallbackWith::new(move |(i, selected)| {
                    if selected {
                        change(state, |d| {
                            d.advanced = i == 1;
                        });
                    }
                }),
            );
            space(Dp(12.0));
            let fields = draft.clone();
            key(advanced, move || edit_fields(fields.clone(), state));
            if draft.save_error {
                text(I18N.text("model-save-error")).color(theme.color_scheme.error);
            } else if let Some(message) = invalid {
                text(I18N.text(message)).color(theme.color_scheme.error);
            }
            space(Dp(8.0));
            row()
                .modifier(Modifier::new().fill_max_width())
                .main_axis_alignment(MainAxisAlignment::End)
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    button()
                        .variant(ButtonVariant::Text)
                        .on_click_shared(close)
                        .child(|| text(I18N.text("drawer-cancel")));
                    button()
                        .enabled(invalid.is_none())
                        .on_click(move || {
                            let Some(draft) = state.get() else { return };
                            let Ok(update) = draft.update() else { return };
                            if page.edit_model(&draft.key, update) {
                                close.call();
                            } else {
                                state.with_mut(|d| {
                                    if let Some(d) = d {
                                        d.save_error = true;
                                    }
                                });
                            }
                        })
                        .child(|| text(I18N.text("model-edit-confirm")));
                });
        });
}

#[tessera]
fn edit_fields(draft: EditDraft, state: State<Option<EditDraft>>) {
    let user_agent_controller = remember(|| {
        let mut controller = TextInputController::new(Dp(16.0), Some(Dp(24.0)));
        controller.set_text(&draft.user_agent);
        controller
    });
    let headers_controller = remember(|| {
        let mut controller = TextInputController::new(Dp(16.0), Some(Dp(24.0)));
        controller.set_text(&draft.headers);
        controller
    });
    let body_controller = remember(|| {
        let mut controller = TextInputController::new(Dp(16.0), Some(Dp(24.0)));
        controller.set_text(&draft.body);
        controller
    });
    let scroll = remember(ScrollableController::new);
    column()
        .modifier(
            Modifier::new()
                .weight(1.0)
                .fill_max_width()
                .vertical_scroll(scroll),
        )
        .children(move || {
            space(Dp(6.0));
            if draft.advanced {
                let theme = use_context::<MaterialTheme>().unwrap().get();
                // Mute the preset text without making its values hard to read.
                let preset_text_color = draft
                    .open_code
                    .then_some(theme.color_scheme.on_surface_variant);
                text(I18N.text("model-edit-request-options")).style(theme.typography.title_medium);
                space(Dp(12.0));
                field(
                    "model-edit-temperature",
                    draft.temperature.clone(),
                    CallbackWith::new(move |v| change(state, |d| d.temperature = v)),
                );
                if draft.output_configurable {
                    field(
                        "model-edit-output",
                        draft.output.clone(),
                        CallbackWith::new(move |v| change(state, |d| d.output = v)),
                    );
                }
                text_field()
                    .outlined()
                    .modifier(Modifier::new().fill_max_width())
                    .line_limit(TextFieldLineLimit::SingleLine)
                    .label(I18N.text("model-edit-user-agent"))
                    .enabled(!draft.open_code)
                    .text_color_optional(preset_text_color)
                    .is_error(
                        !draft.open_code
                            && ModelDetails::parse_user_agent_template(false, &draft.user_agent)
                                .is_err(),
                    )
                    .controller(user_agent_controller)
                    .on_change(move |value: String| {
                        change(state, |d| d.user_agent = value.clone());
                        value
                    });
                space(Dp(12.0));
                let update_headers =
                    CallbackWith::new(move |value| change(state, |d| d.headers = value));
                text_field()
                    .outlined()
                    .modifier(Modifier::new().fill_max_width())
                    .line_limit(TextFieldLineLimit::MultiLine)
                    .label(I18N.text("model-edit-headers"))
                    .enabled(!draft.open_code)
                    .text_color_optional(preset_text_color)
                    .is_error(
                        !draft.open_code
                            && ModelDetails::parse_headers_for(false, &draft.headers).is_err(),
                    )
                    .controller(headers_controller)
                    .on_change(move |value: String| {
                        update_headers.call(value.clone());
                        value
                    });
                if !draft.open_code {
                    space(Dp(8.0));
                    template_chips(
                        "model-edit-header-variables",
                        headers_controller,
                        update_headers,
                        false,
                    );
                }
                space(Dp(12.0));
                let update_body = CallbackWith::new(move |value| change(state, |d| d.body = value));
                text_field()
                    .outlined()
                    .modifier(Modifier::new().fill_max_width())
                    .line_limit(TextFieldLineLimit::MultiLine)
                    .label(I18N.text("model-edit-body"))
                    .is_error(ModelDetails::parse_body_for(draft.open_code, &draft.body).is_err())
                    .controller(body_controller)
                    .on_change(move |value: String| {
                        update_body.call(value.clone());
                        value
                    });
                space(Dp(8.0));
                template_chips(
                    "model-edit-body-variables",
                    body_controller,
                    update_body,
                    draft.open_code,
                );
                space(Dp(12.0));
                return;
            }
            text_field()
                .outlined()
                .modifier(Modifier::new().fill_max_width())
                .label(I18N.text("model-id"))
                .initial_text(draft.id.clone())
                .read_only(true);
            space(Dp(12.0));
            field(
                "model-edit-name",
                draft.name.clone(),
                CallbackWith::new(move |v| change(state, |d| d.name = v)),
            );
            if draft.compatible || draft.open_code {
                heading("model-edit-api");
                let options = [
                    ModelApi::ChatCompletions,
                    ModelApi::Responses,
                    ModelApi::Messages,
                ];
                let count = if draft.open_code { 3 } else { 2 };
                let labels = [
                    "model-edit-chat-api",
                    "model-edit-responses-api",
                    "model-edit-messages-api",
                ];
                choices(
                    labels[..count].to_vec(),
                    vec![
                        options[..count]
                            .iter()
                            .position(|&api| api == draft.selected_api())
                            .unwrap_or_default(),
                    ],
                    CallbackWith::new(move |(i, selected)| {
                        if selected {
                            change(state, |d| {
                                if d.open_code {
                                    d.details.opencode_api = Some(options[i]);
                                } else {
                                    d.details.api = options[i];
                                }
                            });
                        }
                    }),
                );
                space(Dp(16.0));
            }
            field(
                "model-edit-context",
                draft.context.clone(),
                CallbackWith::new(move |v| change(state, |d| d.context = v)),
            );
            let caps = draft.capabilities();
            use ModelCapability::*;
            capability_choices(
                "model-edit-input-title",
                caps.to_vec(),
                [
                    ("model-edit-text", TextInput),
                    ("model-edit-image", ImageInput),
                ],
                state,
            );
            capability_choices(
                "model-edit-output-title",
                caps.to_vec(),
                [
                    ("model-edit-text", TextOutput),
                    ("model-edit-image", ImageOutput),
                ],
                state,
            );
            capability_choices(
                "model-edit-capabilities",
                caps.to_vec(),
                [
                    ("model-cap-tools", Tools),
                    ("model-cap-reasoning", Reasoning),
                ],
                state,
            );
        });
}

#[tessera]
fn heading(label: MessageKey) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    text(I18N.text(label)).style(theme.typography.title_small);
    space(Dp(6.0));
}

#[tessera]
fn template_chips(
    label: MessageKey,
    controller: State<TextInputController>,
    update: CallbackWith<String>,
    open_code: bool,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    text(I18N.text(label))
        .style(theme.typography.label_medium)
        .color(theme.color_scheme.on_surface_variant);
    space(Dp(4.0));
    flow_row()
        .item_spacing(Dp(6.0))
        .line_spacing(Dp(6.0))
        .modifier(Modifier::new().fill_max_width())
        .children(move || {
            for token in dl_backend::HEADER_TEMPLATE_TOKENS {
                if !open_code && token == dl_backend::HEADER_TEMPLATE_SESSION {
                    continue;
                }
                let token = token.to_owned();
                let inserted = token.clone();
                chip()
                    .variant(ChipVariant::Assist)
                    .label(token)
                    .modifier(
                        Modifier::new()
                            .focusable()
                            .focus_properties(FocusProperties {
                                can_focus: false,
                                can_request_focus: false,
                                skip_traversal: true,
                                ..Default::default()
                            }),
                    )
                    .on_click(move || {
                        let focused = controller.with(TextInputController::is_focused);
                        let value = controller.with_mut(|editor| {
                            if focused {
                                editor.insert_text(&inserted);
                            } else {
                                editor.append_text(&inserted);
                            }
                            editor.text()
                        });
                        update.call(value);
                    });
            }
        });
    space(Dp(4.0));
    text(I18N.text("model-edit-template-help"))
        .style(theme.typography.body_small)
        .color(theme.color_scheme.on_surface_variant);
}

#[tessera]
fn field(label: MessageKey, value: String, update: CallbackWith<String>) {
    text_field()
        .outlined()
        .modifier(Modifier::new().fill_max_width())
        .line_limit(TextFieldLineLimit::SingleLine)
        .label(I18N.text(label))
        .initial_text(value)
        .on_change(move |value: String| {
            update.call(value.clone());
            value
        });
    space(Dp(12.0));
}

#[tessera]
fn capability_choices(
    title: MessageKey,
    caps: Vec<ModelCapability>,
    options: [(&'static str, ModelCapability); 2],
    state: State<Option<EditDraft>>,
) {
    heading(title);
    let selected = options
        .iter()
        .enumerate()
        .filter_map(|(i, (_, cap))| caps.contains(cap).then_some(i))
        .collect();
    choices(
        options.map(|(label, _)| label).to_vec(),
        selected,
        CallbackWith::new(move |(i, selected): (usize, bool)| {
            change(state, |d| {
                let mut caps = d.capabilities().to_vec();
                let cap = options[i].1;
                if selected && !caps.contains(&cap) {
                    caps.push(cap);
                }
                if !selected {
                    caps.retain(|value| *value != cap);
                }
                d.details.capabilities = Some(caps);
            });
        }),
    )
    .multiple(true);
    space(Dp(16.0));
}

#[tessera]
fn choices(
    labels: Vec<&'static str>,
    selected: Vec<usize>,
    choose: CallbackWith<(usize, bool)>,
    multiple: Option<bool>,
) {
    let controller = remember(|| {
        let mut controller = ButtonGroupsController::new();
        for index in selected {
            controller.set_selected(index, true);
        }
        controller
    });
    let multiple = multiple.unwrap_or(false);
    let group = button_groups()
        .controller(controller)
        .modifier(Modifier::new().fill_max_width())
        .style(ButtonGroupsStyle::Connected)
        .variant(ButtonVariant::Filled)
        .selection_mode(if multiple {
            ButtonGroupsSelectionMode::Multiple
        } else {
            ButtonGroupsSelectionMode::Single
        })
        .selection_required(!multiple);
    for (i, label) in labels.into_iter().enumerate() {
        group.child(
            move || text(I18N.text(label)),
            move |selected| choose.call((i, selected)),
        );
    }
}
