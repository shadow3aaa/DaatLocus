//! Conversation notices and sandbox write-permission requests.
use crate::{host::with_backend, res::I18N};
use cosmic_text::{Attrs, Buffer, Family, Metrics, Shaping, Weight, Wrap};
use dl_backend::{
    Actor, Backend, PermissionApplication, PermissionResource,
    agent_routing::{ConversationNotice, Notice},
};
use std::sync::Arc;
use tessera_components::{
    alignment::CrossAxisAlignment,
    boxed::boxed,
    column::column,
    md3::{
        button::{ButtonVariant, button},
        icon::icon,
        material_icons::outlined,
        surface::surface,
        text::{text, write_font_system},
        theme::{MaterialTheme, TextStyle},
        tooltip::{TooltipVariant, tooltip_box},
    },
    row::row,
    spacer::spacer,
};
use tessera_foundation::modifier::{ModifierExt as _, SemanticsArgs};
use tessera_ui::{
    Callback, CallbackWith, Dp, Modifier, PxSize, RenderSlot, accesskit::Role,
    modifier::FocusModifierExt as _, remember, tessera, use_context,
};
use unicode_segmentation::UnicodeSegmentation as _;

const NOTICE_LIMIT: u32 = 32;

#[derive(Clone, Default)]
pub(crate) struct Activity {
    pub notices: Vec<Arc<ConversationNotice>>,
    pub requests: Vec<PermissionApplication>,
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
    let mut requests = Vec::new();
    let mut after = 0;
    for _ in 0..16 {
        let Ok(page) = backend.worker_permission_reviews(core, after, 32) else {
            break;
        };
        let full = page.len() == 32;
        after = page.last().map_or(after, |a| a.id);
        requests.extend(page.into_iter().filter(|a| a.approved.is_none()));
        if !full {
            break;
        }
    }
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
pub(crate) fn request_row(core: Actor, application: PermissionApplication, changed: Callback) {
    let PermissionResource::Path(path) = application.scope.resource;
    let id = application.id;
    let review = CallbackWith::new(move |approve: bool| {
        if with_backend(|b| b.review_worker_permission(core, id, approve)).is_ok() {
            changed.call();
        }
    });
    permission_review_card(path, review);
}

#[tessera]
pub(crate) fn permission_review_card(path: String, review: CallbackWith<bool>) {
    activity_card(outlined::SHIELD_SVG, move || {
        permission_summary(path.clone())
    })
    .modifier(Modifier::new().semantics(SemanticsArgs {
        role: Some(Role::Alert),
        ..Default::default()
    }))
    .actions(move || {
        row()
            .cross_axis_alignment(CrossAxisAlignment::Center)
            .children(move || {
                button()
                    .variant(ButtonVariant::Text)
                    .accessibility_label(I18N.text("sandbox-deny"))
                    .on_click(move || review.call(false))
                    .child(|| text(I18N.text("sandbox-deny")));
                button()
                    .variant(ButtonVariant::Tonal)
                    .accessibility_label(I18N.text("sandbox-approve"))
                    .on_click(move || review.call(true))
                    .child(|| text(I18N.text("sandbox-approve")));
            });
    });
}

#[tessera]
fn permission_summary(path: String) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let style = theme.typography.label_large;
    let width = remember(|| None);
    let prefix = I18N.text("activity-request");
    let full = format!("{prefix} {path}");
    let visible = width
        .get()
        .and_then(|width| compact_request(&prefix, &path, style, width));
    boxed()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .on_layout_size_changed(move |size: PxSize| {
                    width.set(Some(size.width.to_f32()));
                }),
        )
        .children(move || {
            if let Some(label) = visible.clone() {
                let full = full.clone();
                tooltip_box(path.clone())
                    .variant(TooltipVariant::Rich)
                    .child(move || {
                        permission_label(label.clone(), full.clone())
                            .modifier(Modifier::new().focusable());
                    });
            } else {
                permission_label(full.clone(), full.clone());
            }
        });
}

#[tessera]
fn permission_label(label: String, full: String, modifier: Option<Modifier>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    text(label)
        .modifier_optional(modifier)
        .style(theme.typography.label_large)
        .color(theme.color_scheme.on_surface)
        .accessibility_label(full)
        .single_line(true);
}

fn compact_request(prefix: &str, path: &str, style: TextStyle, width: f32) -> Option<String> {
    // M3 text only ellipsizes at the end. Measure with the same font settings,
    // and remove whole graphemes only from the start of the path.
    let size = style.font_size.to_pixels_f32();
    let attrs = Attrs::new()
        .family(style.font_family.map_or(Family::SansSerif, Family::Name))
        .weight(Weight(style.font_weight))
        .letter_spacing(style.letter_spacing.to_pixels_f32() / size);
    let mut fonts = write_font_system();
    let mut buffer = Buffer::new_empty(Metrics::new(size, size));
    buffer.set_wrap(Wrap::None);
    let mut fits = |text: &str| {
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut fonts, false);
        buffer.layout_runs().all(|run| run.line_w.ceil() <= width)
    };
    if fits(&format!("{prefix} {path}")) {
        return None;
    }
    let starts: Vec<_> = path
        .grapheme_indices(true)
        .map(|(start, _)| start)
        .collect();
    let first_fit =
        starts.partition_point(|&start| !fits(&format!("{prefix} …{}", &path[start..])));
    let cut = starts.get(first_fit).copied().unwrap_or(path.len());
    Some(format!("{prefix} …{}", &path[cut..]))
}
