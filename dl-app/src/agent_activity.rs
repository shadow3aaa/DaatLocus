//! Conversation notices and pending terminal command-review requests.
use crate::{host::with_backend, res::I18N};
use dl_backend::{
    Actor, Backend, CommandReviewDecision, PendingCommandReview,
    agent_routing::{ConversationNotice, Notice},
};
use std::sync::Arc;
use tessera_components::{
    alignment::{CrossAxisAlignment, MainAxisAlignment},
    column::column,
    flow_row::flow_row,
    md3::{
        button::{ButtonVariant, button},
        icon::icon,
        material_icons::outlined,
        surface::surface,
        text::text,
        theme::MaterialTheme,
    },
    row::row,
    spacer::spacer,
};
use tessera_foundation::modifier::{ModifierExt as _, SemanticsArgs};
use tessera_ui::{
    Callback, CallbackWith, Dp, Modifier, RenderSlot, accesskit::Role, tessera, use_context,
};

const NOTICE_LIMIT: u32 = 32;

#[derive(Clone, Default)]
pub(crate) struct Activity {
    pub notices: Vec<Arc<ConversationNotice>>,
    pub requests: Vec<PendingCommandReview>,
}

pub(crate) fn activity(backend: &Backend, core: Actor) -> Activity {
    let mut notices = Vec::new();
    let mut after = None;
    loop {
        let Ok(page) = backend.conversation_notices(core, after, NOTICE_LIMIT) else {
            break;
        };
        let full = page.len() == NOTICE_LIMIT as usize;
        after = page.last().map(|n| n.key);
        notices.extend(page.into_iter().map(Arc::new));
        if !full {
            break;
        }
    }
    let keep = notices.len().saturating_sub(NOTICE_LIMIT as usize);
    notices.drain(..keep);
    let requests = backend.pending_command_reviews(core).unwrap_or_default();
    Activity { notices, requests }
}

#[tessera]
fn activity_card(
    #[prop(into)] asset: tessera_ui::Asset,
    content: RenderSlot,
    actions: Option<RenderSlot>,
    modifier: Option<Modifier>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    surface()
        .modifier(modifier.unwrap_or_default().fill_max_width())
        .shape(theme.shapes.large)
        .style(scheme.surface_container_low.into())
        .block_input(false)
        .child(move || {
            row()
                .modifier(Modifier::new().fill_max_width().padding_all(Dp(12.0)))
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    icon()
                        .painter(asset.clone())
                        .size(Dp(20.0))
                        .tint(scheme.primary);
                    spacer().modifier(Modifier::new().width(Dp(12.0)));
                    column()
                        .modifier(Modifier::new().weight(1.0))
                        .children_shared(content);
                    if let Some(actions) = actions {
                        actions.render();
                    }
                });
        });
}

#[tessera]
pub(crate) fn notice_row(kind: Notice, notice_text: String) {
    let (asset, key) = match kind {
        Notice::Progress => (outlined::INFO_SVG, "activity-notice-progress"),
        Notice::Ready => (outlined::TASK_ALT_SVG, "activity-notice-ready"),
        Notice::Decision => (outlined::HELP_SVG, "activity-notice-decision"),
        Notice::Blocked => (outlined::ERROR_SVG, "activity-notice-blocked"),
    };
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let label_style = theme.typography.label_large;
    let body_style = theme.typography.body_medium;
    let on_surface = theme.color_scheme.on_surface;
    let on_surface_variant = theme.color_scheme.on_surface_variant;
    let has_text = !notice_text.is_empty();
    activity_card(asset, move || {
        text(I18N.text(key)).style(label_style).color(on_surface);
        if has_text {
            text(notice_text.clone())
                .style(body_style)
                .color(on_surface_variant);
        }
    });
}

#[tessera]
pub(crate) fn model_required_card(open_settings: Callback) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    activity_card(outlined::SMART_TOY_SVG, move || {
        text(I18N.text("composer-no-model-title"))
            .style(theme.typography.label_large)
            .color(theme.color_scheme.on_surface);
        text(I18N.text("composer-no-model"))
            .style(theme.typography.body_medium)
            .color(theme.color_scheme.on_surface_variant);
    })
    .actions(move || {
        button()
            .variant(ButtonVariant::Tonal)
            .accessibility_label(I18N.text("composer-open-settings"))
            .on_click_shared(open_settings.clone())
            .child(|| text(I18N.text("composer-open-settings")));
    });
}

#[tessera]
pub(crate) fn request_row(core: Actor, pending: PendingCommandReview, changed: Callback) {
    let id = pending.id;
    let review = CallbackWith::new(move |decision: CommandReviewDecision| {
        if with_backend(|b| b.review_command(core, id, decision)).is_ok() {
            changed.call();
        }
    });
    command_review_card(pending.cmd, pending.reason, review).workdir_optional(pending.workdir);
}

#[tessera]
pub(crate) fn command_review_card(
    cmd: String,
    reason: String,
    review: CallbackWith<CommandReviewDecision>,
    workdir: Option<String>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let workdir = workdir.filter(|w| !w.trim().is_empty());
    surface()
        .modifier(Modifier::new().fill_max_width().semantics(SemanticsArgs {
            role: Some(Role::Alert),
            ..Default::default()
        }))
        .shape(theme.shapes.large)
        .style(scheme.surface_container_low.into())
        .block_input(false)
        .child(move || {
            let cmd = cmd.clone();
            let reason = reason.clone();
            let workdir = workdir.clone();
            column()
                .modifier(Modifier::new().fill_max_width().padding_all(Dp(16.0)))
                .children(move || {
                    row()
                        .modifier(Modifier::new().fill_max_width())
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            icon()
                                .painter(outlined::TERMINAL_SVG)
                                .size(Dp(20.0))
                                .tint(scheme.primary);
                            spacer().modifier(Modifier::new().width(Dp(10.0)));
                            text(I18N.text("activity-command-request"))
                                .style(theme.typography.label_large)
                                .color(scheme.on_surface);
                        });
                    spacer().modifier(Modifier::new().height(Dp(10.0)));
                    let cmd_display = cmd.clone();
                    surface()
                        .modifier(Modifier::new().fill_max_width())
                        .shape(theme.shapes.medium)
                        .style(scheme.surface_container_highest.into())
                        .block_input(false)
                        .child(move || {
                            text(cmd_display.clone())
                                .modifier(Modifier::new().padding_symmetric(Dp(12.0), Dp(8.0)))
                                .style(theme.typography.body_medium)
                                .color(scheme.on_surface);
                        });
                    if let Some(wd) = workdir.as_ref() {
                        spacer().modifier(Modifier::new().height(Dp(6.0)));
                        text(I18N.format("command-review-workdir", [("path", wd.clone().into())]))
                            .style(theme.typography.body_small)
                            .color(scheme.on_surface_variant);
                    }
                    if !reason.trim().is_empty() {
                        spacer().modifier(Modifier::new().height(Dp(6.0)));
                        text(reason.clone())
                            .style(theme.typography.body_small)
                            .color(scheme.on_surface_variant);
                    }
                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    flow_row()
                        .modifier(Modifier::new().fill_max_width())
                        .main_axis_alignment(MainAxisAlignment::End)
                        .item_spacing(Dp(8.0))
                        .line_spacing(Dp(8.0))
                        .children(move || {
                            button()
                                .variant(ButtonVariant::Text)
                                .accessibility_label(I18N.text("command-review-deny"))
                                .on_click(move || review.call(CommandReviewDecision::Deny))
                                .child(|| text(I18N.text("command-review-deny")));
                            button()
                                .variant(ButtonVariant::Outlined)
                                .accessibility_label(I18N.text("command-review-once"))
                                .on_click(move || review.call(CommandReviewDecision::ApproveOnce))
                                .child(|| text(I18N.text("command-review-once")));
                            button()
                                .variant(ButtonVariant::Tonal)
                                .accessibility_label(I18N.text("command-review-remember"))
                                .on_click(move || {
                                    review.call(CommandReviewDecision::ApproveRemember)
                                })
                                .child(|| text(I18N.text("command-review-remember")));
                        });
                });
        });
}
