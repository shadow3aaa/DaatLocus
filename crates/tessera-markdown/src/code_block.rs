use std::sync::Arc;

use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    column::column,
    md3::{
        icon::icon,
        material_icons::outlined,
        modifier::ModifierExt as _,
        scrollable::{ScrollBarBehavior, ScrollableController, scrollbar_h},
        surface::{SurfaceStyle, surface},
        text::text,
        theme::MaterialTheme,
    },
    row::row,
};
use tessera_foundation::{
    modifier::{ModifierExt as _, Padding},
    shape_def::{RoundedCorner, Shape},
};
use tessera_ui::{
    Color, Dp, Modifier, accesskit::Role, remember, remember_with_key, tessera, use_context,
};

use crate::{
    CodeBlockCopy,
    highlight::{Span, Token},
    typography::{Format, Runs, paragraph},
};

const BLOCK_INSET: Dp = Dp(16.0);
const HEADER_ITEM_SIZE: Dp = Dp(16.0);
const COPY_TARGET: Dp = Dp(32.0);

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct WrapCodeBlocks(pub bool);

#[tessera]
pub(crate) fn code_block(source: Arc<str>, language: String, spans: Arc<[Span]>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let wrap = use_context::<WrapCodeBlocks>().is_none_or(|value| value.get().0);
    let scroll = remember(ScrollableController::new);
    let scheme = theme.color_scheme;
    let outline = theme.shapes.large;
    let (header_shape, body_shape) = split_shape(outline);
    let bg = scheme.surface_container_low;
    let dark = 0.2126 * bg.r + 0.7152 * bg.g + 0.0722 * bg.b < 0.18;
    let runs = remember_with_key((source.clone(), spans.clone(), dark), || {
        colored_runs(&source, &spans, dark)
    })
    .get();
    surface()
        .modifier(Modifier::new().fill_max_width())
        .shape(outline)
        .style(SurfaceStyle::Outlined {
            color: scheme.outline_variant,
            width: Dp(1.0),
        })
        .block_input(false)
        .child(move || {
            let language = language.clone();
            let source = source.clone();
            let runs = runs.clone();
            column().children(move || {
                code_block_header(language.clone(), header_shape, source.clone());
                let runs = runs.clone();
                surface()
                    .modifier(Modifier::new().fill_max_width())
                    .shape(body_shape)
                    .style(scheme.surface_container_low.into())
                    .block_input(false)
                    .child(move || {
                        let runs = runs.clone();
                        column()
                            .modifier(Modifier::new().fill_max_width())
                            .children(move || {
                                let mut body = Modifier::new().fill_max_width();
                                if !wrap {
                                    body = body.horizontal_scroll(scroll);
                                }
                                let runs = runs.clone();
                                boxed()
                                    .modifier(body.padding_all(BLOCK_INSET))
                                    .alignment(Alignment::TopStart)
                                    .children(move || {
                                        paragraph(
                                            runs.clone(),
                                            theme.typography.body_medium,
                                            scheme.on_surface,
                                            Role::Code,
                                        );
                                    });
                                if !wrap {
                                    scrollbar_h()
                                        .controller(scroll)
                                        .scrollbar_behavior(ScrollBarBehavior::AlwaysVisible);
                                }
                            });
                    });
            });
        });
}

fn colored_runs(source: &str, spans: &[Span], dark: bool) -> Runs {
    let plain = Format {
        code: true,
        ..Format::default()
    };
    if spans.is_empty() {
        return Arc::from([(source.to_owned(), plain)]);
    }
    let mut runs = Vec::new();
    let mut at = 0;
    for span in spans {
        if at < span.range.start {
            runs.push((source[at..span.range.start].to_owned(), plain));
        }
        runs.push((
            source[span.range.clone()].to_owned(),
            Format {
                color: Some(token_color(span.token, dark)),
                ..plain
            },
        ));
        at = span.range.end;
    }
    if at < source.len() {
        runs.push((source[at..].to_owned(), plain));
    }
    runs.into()
}

fn token_color(token: Token, dark: bool) -> cosmic_text::Color {
    // Glyph colors are sRGB bytes; the card keeps its Material surface color.
    let [r, g, b] = match (token, dark) {
        (Token::Comment, false) => [86, 98, 109],
        (Token::Keyword, false) => [141, 38, 145],
        (Token::String, false) => [33, 112, 68],
        (Token::Literal, false) => [130, 81, 0],
        (Token::Function, false) => [24, 91, 178],
        (Token::Type, false) => [14, 98, 116],
        (Token::Comment, true) => [167, 177, 189],
        (Token::Keyword, true) => [236, 167, 231],
        (Token::String, true) => [155, 220, 164],
        (Token::Literal, true) => [255, 198, 121],
        (Token::Function, true) => [150, 194, 255],
        (Token::Type, true) => [133, 219, 227],
    };
    cosmic_text::Color::rgb(r, g, b)
}

#[tessera]
fn code_block_header(language: String, shape: Shape, source: Arc<str>) {
    let copy = use_context::<Option<CodeBlockCopy>>().and_then(|copy| copy.get());
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let mut label_style = theme.typography.label_large;
    label_style.font_size = HEADER_ITEM_SIZE;
    // Text clips to its own line box; a line as tall as the font would cut
    // descenders ("json" read as "ison"). The header height is unchanged.
    label_style.line_height = Some(Dp(HEADER_ITEM_SIZE.0 * 1.5));
    let header_height = Dp(HEADER_ITEM_SIZE.0 + 2.0 * BLOCK_INSET.0);
    // Align the icon to the shared inset, leaving 8 dp around the target
    // so the 5 dp focus ring stays clear of the header edges.
    let right_padding = if copy.is_some() {
        Dp(BLOCK_INSET.0 - (COPY_TARGET.0 - HEADER_ITEM_SIZE.0) / 2.0)
    } else {
        BLOCK_INSET
    };
    surface()
        .modifier(Modifier::new().fill_max_width())
        .shape(shape)
        .style(scheme.surface_container_high.into())
        .block_input(false)
        .child(move || {
            let language = language.clone();
            let copy = copy.clone();
            let source = source.clone();
            row()
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .modifier(
                    Modifier::new()
                        .fill_max_width()
                        .size_in(None, None, Some(header_height), None)
                        .padding(Padding::new(BLOCK_INSET, Dp::ZERO, right_padding, Dp::ZERO)),
                )
                .children(move || {
                    text(language.clone())
                        .style(label_style)
                        .color(scheme.on_surface_variant)
                        .single_line(true)
                        .modifier(Modifier::new().weight(1.0));
                    if let Some(copy) = &copy {
                        let on_copy = copy.on_copy;
                        let source = source.clone();
                        surface()
                            .modifier(Modifier::new().size(COPY_TARGET, COPY_TARGET))
                            .shape(Shape::CAPSULE)
                            .style(Color::TRANSPARENT.into())
                            .content_alignment(Alignment::Center)
                            .ripple_color(scheme.on_surface_variant)
                            .show_focus_indicator(true)
                            .accessibility_role(Role::Button)
                            .accessibility_label(copy.label.clone())
                            .on_click(move || on_copy.call(source.clone()))
                            .child(move || {
                                icon()
                                    .painter(outlined::CONTENT_COPY_SVG)
                                    .size(HEADER_ITEM_SIZE)
                                    .tint(scheme.on_surface_variant);
                            });
                    }
                });
        });
}

fn split_shape(outline: Shape) -> (Shape, Shape) {
    let Shape::RoundedRectangle {
        top_left,
        top_right,
        bottom_right,
        bottom_left,
    } = outline
    else {
        return (Shape::RECTANGLE, Shape::RECTANGLE);
    };
    let square = RoundedCorner::ZERO;
    (
        Shape::RoundedRectangle {
            top_left,
            top_right,
            bottom_right: square,
            bottom_left: square,
        },
        Shape::RoundedRectangle {
            top_left: square,
            top_right: square,
            bottom_right,
            bottom_left,
        },
    )
}
