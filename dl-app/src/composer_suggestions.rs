//! Skill and slash-command candidates for the real conversation composer.
use crate::res::I18N;
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    md3::{
        icon::icon,
        lazy_list::lazy_column,
        list_item::{ListItemColors, ListItemDefaults, list_item},
        material_icons::outlined,
        scrollable::ScrollBarBehavior,
        surface::surface,
        text::text,
        theme::MaterialTheme,
    },
    row::row,
    shape_def::Shape,
    spacer::spacer,
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_ui::{Color, Dp, Modifier, Px, State, tessera, use_context};

#[derive(Clone, PartialEq)]
pub(crate) struct Reference {
    pub(crate) id: String,
    pub(crate) description: String,
    pub(crate) instruction: bool,
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
const COMMANDS: &[(&str, &str)] = &[
    ("export-diagnostics", "diagnostics-export-description"),
    ("reload", "command-reload-description"),
    ("quit", "command-quit-description"),
];

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
const COMMANDS: &[(&str, &str)] = &[
    ("reload", "command-reload-description"),
    ("quit", "command-quit-description"),
];

#[derive(Clone, PartialEq)]
pub(crate) struct Query {
    pub(crate) trigger: char,
    pub(crate) text: String,
}

fn matches(query: &Query, skills: &[dl_backend::Skill]) -> Vec<Reference> {
    let mut entries: Vec<Reference> = if query.trigger == '/' {
        COMMANDS
            .iter()
            .map(|(id, description)| Reference {
                id: (*id).to_owned(),
                description: I18N.text(description),
                instruction: true,
            })
            .collect()
    } else {
        skills
            .iter()
            .map(|skill| Reference {
                id: skill.id.clone(),
                description: skill.description.clone(),
                instruction: false,
            })
            .collect()
    };
    entries.retain(|entry| {
        query.text.is_empty()
            || entry.id.to_ascii_lowercase().contains(&query.text)
            || entry.description.to_ascii_lowercase().contains(&query.text)
    });
    entries
}

pub(crate) fn has_suggestions(query: &Query, skills: &[dl_backend::Skill]) -> bool {
    !matches(query, skills).is_empty()
}

pub(crate) fn reference_at(
    query: &Query,
    skills: &[dl_backend::Skill],
    index: usize,
) -> Option<Reference> {
    matches(query, skills).get(index).cloned()
}

pub(crate) fn reference_count(query: &Query, skills: &[dl_backend::Skill]) -> usize {
    matches(query, skills).len()
}

#[tessera]
pub(crate) fn suggestions(
    query: Query,
    skills: Vec<dl_backend::Skill>,
    selected: State<Option<(char, String)>>,
    highlighted: State<Option<usize>>,
    available: Px,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let row_colors = ListItemColors {
        container_color: Color::TRANSPARENT,
        ..ListItemDefaults::colors(&theme.color_scheme)
    };
    let limit = available.min(Px::from(Dp(360.0)));
    let entries = matches(&query, &skills);
    let height = Dp::from(
        Px::from(Dp(
            ListItemDefaults::MIN_HEIGHT_ONE_LINE.0 * entries.len() as f64
        ))
        .min(limit),
    );
    let trigger = query.trigger;
    let kind = I18N.text(if trigger == '/' {
        "skill-preview-instruction-kind"
    } else {
        "skill-preview-skill-kind"
    });
    let body_style = theme.typography.body_medium;
    let description_color = theme.color_scheme.on_surface_variant;
    surface()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .required_height(height)
                .align(Alignment::BottomCenter)
                .offset(Dp::ZERO, Dp(-8.0)),
        )
        .shape(theme.shapes.medium)
        .style(theme.color_scheme.surface_container_high.into())
        .elevation(Dp(2.0))
        .clip_content(true)
        .child(move || {
            let list = lazy_column()
                .modifier(Modifier::new().fill_max_width().fill_max_height())
                .estimated_item_size(ListItemDefaults::MIN_HEIGHT_ONE_LINE)
                .max_viewport_main(limit)
                .scrollbar_behavior(ScrollBarBehavior::AutoHide);
            for (index, entry) in entries.iter().cloned().enumerate() {
                let id = entry.id.clone();
                let clicked_id = id.clone();
                let label = format!("{kind} {trigger}{id}");
                list.item_with_key(id.clone(), move || {
                    let clicked_id = clicked_id.clone();
                    let id = id.clone();
                    let description = entry.description.clone();
                    let content_id = id.clone();
                    let content_description = description.clone();
                    list_item()
                        .modifier(Modifier::new().fill_max_width())
                        .shape(Shape::RECTANGLE)
                        .colors(row_colors)
                        .selected(highlighted.get() == Some(index))
                        .accessibility_label(label.clone())
                        .accessibility_description(description)
                        .content(move || {
                            let content_id = content_id.clone();
                            let content_description = content_description.clone();
                            row()
                                .modifier(Modifier::new().fill_max_width())
                                .cross_axis_alignment(CrossAxisAlignment::Center)
                                .children(move || {
                                    let content_description = content_description.clone();
                                    boxed()
                                        .modifier(Modifier::new().size(
                                            ListItemDefaults::ICON_SIZE,
                                            ListItemDefaults::ICON_SIZE,
                                        ))
                                        .alignment(Alignment::Center)
                                        .children(move || {
                                            icon()
                                                .painter(if entry.instruction {
                                                    outlined::TERMINAL_SVG
                                                } else {
                                                    outlined::EXTENSION_SVG
                                                })
                                                .size(ListItemDefaults::ICON_SIZE);
                                        });
                                    spacer().modifier(Modifier::new().width(Dp(8.0)));
                                    text(format!("{trigger}{content_id}")).single_line(true);
                                    spacer().modifier(Modifier::new().width(Dp(8.0)));
                                    text(content_description)
                                        .modifier(Modifier::new().weight(1.0))
                                        .style(body_style)
                                        .color(description_color)
                                        .single_line(true);
                                });
                        })
                        .on_click(move || selected.set(Some((trigger, clicked_id.clone()))));
                });
            }
        });
}
