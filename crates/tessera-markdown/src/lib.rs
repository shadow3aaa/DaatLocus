//! CommonMark parsing and native Markdown and LaTeX math for Tessera.
//! The native renderer never executes HTML or fetches resources on its own.

mod anchors;
mod code_block;
mod document;
mod gpu;
mod highlight;
#[cfg(feature = "latex-document")]
pub mod latex;
mod links;
mod typography;

use std::{ops::Range, sync::Arc};

use pulldown_cmark::{Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd};
use tessera_components::{
    alignment::CrossAxisAlignment,
    boxed::boxed,
    column::column,
    image::image,
    md3::{
        checkbox::{CheckboxDefaults, checkbox},
        divider::{horizontal_divider, vertical_divider},
        icon::icon,
        text::text,
        theme::{MaterialTheme, TextStyle},
    },
    painter::Painter,
    row::row,
    spacer::spacer,
};
use tessera_foundation::modifier::{ClickableArgs, ModifierExt as _, Padding, SemanticsArgs};
use tessera_ui::{
    AxisConstraint, Callback, CallbackWith, Color, ComputedData, Constraint, Dispatcher, Dp,
    LayoutPolicy, LayoutResult, MeasurementError, Modifier, Px, PxPosition,
    accesskit::Role,
    key, launch_once,
    layout::{MeasureScope, layout},
    on, provide_context, remember, remember_with_key, tessera, use_context,
};

use document::{Formula, Node, parse, plain};
pub use gpu::MarkdownModule;
pub use links::LinkBase;
use typography::{Baseline, Format, Script, paragraph};

/// CommonMark input together with explicit, optional syntax extensions.
/// Parsing this type alone never executes HTML or typesets TeX.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Document {
    source: Arc<str>,
    options: Options,
}

pub use pulldown_cmark::{Event as MarkdownEvent, Options as MarkdownOptions, Tag as MarkdownTag};

impl Document {
    /// Use CommonMark syntax with raw HTML omitted and no optional extensions.
    pub fn commonmark(source: impl Into<Arc<str>>) -> Self {
        Self::with_options(source, Options::empty())
    }

    /// Keep source intact and select the extensions recognized by the parser.
    pub fn with_options(source: impl Into<Arc<str>>, options: MarkdownOptions) -> Self {
        Self {
            source: source.into(),
            options,
        }
    }

    /// Original Markdown, not a reconstruction from the event stream.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Parsed syntax and source byte ranges, excluding raw HTML tokens and blocks.
    pub fn events(&self) -> impl Iterator<Item = (MarkdownEvent<'_>, Range<usize>)> + '_ {
        Parser::new_ext(&self.source, self.options)
            .into_offset_iter()
            .filter(|(event, _)| {
                !matches!(
                    event,
                    Event::Start(Tag::HtmlBlock)
                        | Event::End(TagEnd::HtmlBlock)
                        | Event::Html(_)
                        | Event::InlineHtml(_)
                )
            })
    }
}

/// Parsed image metadata. The destination is untrusted and has not been resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRequest {
    pub destination: String,
    pub title: String,
    pub alt: String,
}

/// Caller-resolved painter and its preferred size in density-independent pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct MarkdownImage {
    painter: Painter,
    width: Dp,
    height: Dp,
}

impl MarkdownImage {
    /// Provide already-decoded content or a painter backed by a caller-approved asset.
    pub fn new(painter: impl Into<Painter>, width: Dp, height: Dp) -> Option<Self> {
        (width.0.is_finite() && height.0.is_finite() && width.0 > 0.0 && height.0 > 0.0).then(
            || Self {
                painter: painter.into(),
                width,
                height,
            },
        )
    }
}

/// UI-thread lookup for caller-owned images. Return `None` for missing or denied
/// resources; the renderer displays alt text. Do not perform blocking I/O here.
pub type ImageResolver = CallbackWith<ImageRequest, Option<MarkdownImage>>;

/// Host-provided clipboard action for code blocks. The callback receives only
/// the block's code, including its indentation and line endings as parsed by CommonMark.
#[derive(Clone, PartialEq)]
pub struct CodeBlockCopy {
    /// Accessible name for the icon button.
    pub label: String,
    /// Called when the user activates the copy button.
    pub on_copy: CallbackWith<Arc<str>>,
}

const CHAT_SYNTAX: Options = Options::ENABLE_MATH
    .union(Options::ENABLE_TABLES)
    .union(Options::ENABLE_STRIKETHROUGH)
    .union(Options::ENABLE_FOOTNOTES)
    .union(Options::ENABLE_TASKLISTS);

/// Render a Markdown message with local `$…$` and `$$…$$` math.
/// Use `on_email_link` to receive `mailto:` URIs from CommonMark email autolinks.
/// Set `wrap_code_blocks(false)` to scroll long code lines horizontally.
#[tessera]
pub fn markdown(
    source: Arc<str>,
    modifier: Option<Modifier>,
    on_link: Option<CallbackWith<String>>,
    on_email_link: Option<CallbackWith<String>>,
    resolve_image: Option<ImageResolver>,
    link_base: Option<LinkBase>,
    code_block_copy: Option<CodeBlockCopy>,
    wrap_code_blocks: Option<bool>,
) {
    markdown_document(Document::with_options(source, CHAT_SYNTAX))
        .modifier_optional(modifier)
        .on_link_optional(on_link)
        .on_email_link_optional(on_email_link)
        .resolve_image_optional(resolve_image)
        .link_base_optional(link_base)
        .code_block_copy_optional(code_block_copy)
        .wrap_code_blocks_optional(wrap_code_blocks);
}

/// Render a `Document` using its selected syntax. Use `Document::commonmark`
/// for the base grammar without raw HTML. HTTP(S) links require `on_link`; `link_base`
/// resolves relative links for that callback. CommonMark email autolinks
/// require the separate `on_email_link` callback, which receives a `mailto:`
/// URI. The view never opens either kind of URI. Set `scrollable(true)` in a
/// bounded layout for a document-owned viewport with local fragment navigation.
/// Supply `code_block_copy` to show a copy button in each code block header.
/// Recognized fence languages receive local syntax coloring; unknown languages,
/// unmarked blocks, and blocks over the highlighting budget remain plain text.
#[tessera]
pub fn markdown_document(
    document: Document,
    modifier: Option<Modifier>,
    on_link: Option<CallbackWith<String>>,
    on_email_link: Option<CallbackWith<String>>,
    resolve_image: Option<ImageResolver>,
    link_base: Option<LinkBase>,
    scrollable: Option<bool>,
    code_block_copy: Option<CodeBlockCopy>,
    wrap_code_blocks: Option<bool>,
) {
    let scrollable = scrollable.unwrap_or_default();
    let wrap = code_block::WrapCodeBlocks(wrap_code_blocks.unwrap_or(true));
    boxed()
        .modifier(modifier.unwrap_or_default())
        .children(move || {
            provide_context(resolve_image, || {
                provide_context(code_block_copy.clone(), || {
                    provide_context(wrap, || {
                        provide_context(
                            LinkRouting {
                                base: link_base.clone(),
                                on_email_link,
                            },
                            || {
                                key(
                                    (document.source.clone(), document.options.bits(), scrollable),
                                    || {
                                        parsed_markdown(document.clone(), scrollable)
                                            .on_link_optional(on_link);
                                    },
                                );
                            },
                        );
                    })
                });
            });
        });
}

#[derive(Clone, Default, PartialEq)]
struct LinkRouting {
    base: Option<LinkBase>,
    on_email_link: Option<CallbackWith<String>>,
}

#[tessera]
fn parsed_markdown(document: Document, scrollable: bool, on_link: Option<CallbackWith<String>>) {
    let parsed = remember(|| None);
    let input = document.clone();
    launch_once(async move {
        let result = on(Dispatcher::Default, async move {
            let mut nodes = parse(&input);
            let ids = scrollable.then(|| Arc::new(anchors::assign(&mut nodes)));
            (nodes, ids)
        })
        .await;
        parsed.set(Some(result));
    });
    if let Some((nodes, ids)) = parsed.get() {
        if let Some(ids) = ids {
            anchors::anchor_viewport(
                ids,
                tessera_ui::RenderSlot::new(move || {
                    blocks(nodes.clone(), Dp(10.0)).on_link_optional(on_link);
                }),
            );
        } else {
            blocks(nodes, Dp(10.0)).on_link_optional(on_link);
        }
    }
}

fn groups(nodes: &[Node]) -> Vec<Arc<[Node]>> {
    let mut groups = Vec::new();
    let mut start = 0;
    for (index, node) in nodes.iter().enumerate() {
        if !node.is_inline() {
            if index > start {
                groups.push(Arc::from(&nodes[start..index]));
            }
            groups.push(Arc::from(&nodes[index..=index]));
            start = index + 1;
        }
    }
    if start < nodes.len() {
        groups.push(Arc::from(&nodes[start..]));
    }
    groups
}

#[tessera]
fn blocks(nodes: Arc<[Node]>, gap: Dp, on_link: Option<CallbackWith<String>>) {
    let groups = groups(&nodes);
    column()
        .modifier(Modifier::new().fill_max_width())
        .children(move || {
            for (i, group) in groups.iter().enumerate() {
                if i != 0 {
                    spacer().modifier(Modifier::new().height(gap));
                }
                block(group.clone()).on_link_optional(on_link);
            }
        });
}

#[tessera]
fn block(nodes: Arc<[Node]>, on_link: Option<CallbackWith<String>>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let style = theme.typography.body_large;
    let color = theme.color_scheme.on_surface;
    match nodes.as_ref() {
        [Node::Container(Tag::Heading { level, id, .. }, body)] => {
            let heading_style = match level {
                HeadingLevel::H1 => theme.typography.headline_small,
                HeadingLevel::H2 => theme.typography.title_large,
                HeadingLevel::H3 => theme.typography.title_medium,
                _ => theme.typography.title_small,
            };
            let body = body.clone();
            let level = *level as u32;
            let viewport = use_context::<anchors::AnchorViewport>().map(|scope| scope.get());
            if let (Some(id), Some(viewport)) = (id.as_deref(), viewport.as_ref()) {
                boxed()
                    .modifier(anchors::marker(Modifier::new(), id, Some(viewport)))
                    .children(move || {
                        inlines(body.clone(), heading_style, color, Role::Heading)
                            .heading_level(level)
                            .on_link_optional(on_link);
                    });
            } else {
                inlines(body, heading_style, color, Role::Heading)
                    .heading_level(level)
                    .on_link_optional(on_link);
            }
        }
        [Node::Container(Tag::Paragraph, body)] => {
            if body.iter().any(|node| !node.is_inline()) {
                blocks(body.clone(), Dp(10.0)).on_link_optional(on_link);
            } else {
                inlines(body.clone(), style, color, Role::Paragraph).on_link_optional(on_link);
            }
        }
        [Node::Container(Tag::BlockQuote(_), body)] => {
            let body = body.clone();
            let primary = theme.color_scheme.primary;
            layout(QuoteRail)
                .modifier(Modifier::new().fill_max_width().semantics(SemanticsArgs {
                    role: Some(Role::Blockquote),
                    merge_descendants: true,
                    ..Default::default()
                }))
                .child(move || {
                    vertical_divider()
                        .thickness(QUOTE_RAIL_WIDTH)
                        .color(primary);
                    let body = body.clone();
                    boxed()
                        .modifier(Modifier::new().padding_symmetric(Dp(12.0), Dp(8.0)))
                        .children(move || {
                            blocks(body.clone(), Dp(8.0)).on_link_optional(on_link);
                        });
                });
        }
        [
            Node::List {
                first,
                loose,
                items,
            },
        ] => {
            let gap = if *loose { Dp(10.0) } else { Dp::ZERO };
            list(items.clone(), gap, if *loose { gap } else { Dp(6.0) })
                .first_optional(*first)
                .on_link_optional(on_link);
        }
        [
            Node::CodeBlock {
                language,
                source,
                spans,
            },
        ] => {
            code_block::code_block(source.clone(), language.clone(), spans.clone());
        }
        [Node::Container(Tag::Table(_), rows)] => {
            table(rows.clone()).on_link_optional(on_link);
        }
        [Node::Footnote { name, body }] => {
            footnote_block(name.clone(), body.clone()).on_link_optional(on_link);
        }
        [Node::Rule] => {
            horizontal_divider();
        }
        [Node::Math(formula)] if formula.display => {
            equation(formula.clone(), Dp(style.font_size.0 * 1.2), color);
        }
        _ => {
            inlines(nodes.clone(), style, color, Role::Paragraph).on_link_optional(on_link);
        }
    }
}

#[tessera]
fn list(
    items: Arc<[Node]>,
    item_gap: Dp,
    block_gap: Dp,
    first: Option<u64>,
    on_link: Option<CallbackWith<String>>,
) {
    let style = use_context::<MaterialTheme>()
        .unwrap()
        .get()
        .typography
        .body_large;
    let line_height = style.line_height.unwrap_or(Dp(style.font_size.0 * 1.4));
    let task_inset = Dp(((CheckboxDefaults::TOUCH_TARGET_SIZE.0 - line_height.0) / 2.0).max(0.0));
    column()
        .modifier(Modifier::new().semantics(SemanticsArgs {
            role: Some(Role::List),
            merge_descendants: true,
            ..Default::default()
        }))
        .children(move || {
            for (i, item) in items.iter().enumerate() {
                if let Node::Item { checked, body } = item {
                    if i != 0 && item_gap != Dp::ZERO {
                        spacer().modifier(Modifier::new().height(item_gap));
                    }
                    let body = body.clone();
                    let checked = *checked;
                    row()
                        .modifier(Modifier::new().semantics(SemanticsArgs {
                            role: Some(Role::ListItem),
                            merge_descendants: true,
                            ..Default::default()
                        }))
                        .cross_axis_alignment(CrossAxisAlignment::Start)
                        .children(move || {
                            if let Some(checked) = checked {
                                task_checkbox(checked);
                            } else {
                                let marker = first.map_or_else(
                                    || "•".into(),
                                    |first| format!("{}.", first.saturating_add(i as u64)),
                                );
                                text(marker)
                                    .modifier(Modifier::new().padding_symmetric(Dp(6.0), Dp::ZERO));
                            }
                            let mut modifier = Modifier::new().weight(1.0);
                            if checked.is_some() {
                                // Keep the native touch target, while centering its visual
                                // box against the first text line rather than the whole item.
                                modifier = modifier.padding(Padding::new(
                                    Dp::ZERO,
                                    task_inset,
                                    Dp::ZERO,
                                    Dp::ZERO,
                                ));
                            }
                            boxed().modifier(modifier).children({
                                let body = body.clone();
                                move || {
                                    blocks(body.clone(), block_gap).on_link_optional(on_link);
                                }
                            });
                        });
                }
            }
        });
}

#[tessera]
fn table(rows: Arc<[Node]>, on_link: Option<CallbackWith<String>>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    column()
        .modifier(Modifier::new().fill_max_width().semantics(SemanticsArgs {
            role: Some(Role::Table),
            merge_descendants: true,
            ..Default::default()
        }))
        .children(move || {
            for entry in rows.iter() {
                if let Node::Container(tag @ (Tag::TableHead | Tag::TableRow), cells) = entry {
                    let header = matches!(tag, Tag::TableHead);
                    let cells = cells.clone();
                    row()
                        .modifier(Modifier::new().fill_max_width().semantics(SemanticsArgs {
                            role: Some(Role::Row),
                            merge_descendants: true,
                            ..Default::default()
                        }))
                        .children(move || {
                            for cell in cells.iter() {
                                if let Node::Container(Tag::TableCell, body) = cell {
                                    let body = body.clone();
                                    boxed()
                                        .modifier(Modifier::new().weight(1.0).padding_all(Dp(6.0)))
                                        .children(move || {
                                            let style = if header {
                                                theme.typography.title_small
                                            } else {
                                                theme.typography.body_medium
                                            };
                                            let role = if header {
                                                Role::ColumnHeader
                                            } else {
                                                Role::Cell
                                            };
                                            inlines(
                                                body.clone(),
                                                style,
                                                theme.color_scheme.on_surface,
                                                role,
                                            )
                                            .on_link_optional(on_link);
                                        });
                                }
                            }
                        });
                    horizontal_divider();
                }
            }
        });
}

enum Inline {
    Text(String, Format),
    Formula(Formula, Script),
    Link(Arc<[Node]>, LinkTarget, Format),
    Image(ImageRequest, Script),
    FootnoteReference(String),
    Break,
}

#[derive(Clone, PartialEq)]
enum LinkTarget {
    Destination(String),
    Email(String),
}

fn collect(nodes: &[Node], format: Format, output: &mut Vec<Inline>) {
    for node in nodes {
        match node {
            Node::Container(
                Tag::Link {
                    link_type,
                    dest_url,
                    ..
                },
                body,
            ) => {
                let target = if *link_type == LinkType::Email {
                    LinkTarget::Email(dest_url.to_string())
                } else {
                    LinkTarget::Destination(dest_url.to_string())
                };
                output.push(Inline::Link(body.clone(), target, format));
            }
            Node::Container(
                Tag::Image {
                    dest_url, title, ..
                },
                body,
            ) => {
                output.push(Inline::Image(
                    ImageRequest {
                        destination: dest_url.to_string(),
                        title: title.to_string(),
                        alt: plain(body),
                    },
                    format.script,
                ));
            }
            Node::Container(tag, body) => {
                let mut format = format;
                match tag {
                    Tag::Emphasis => format.italic = true,
                    Tag::Strong => format.bold = true,
                    Tag::Superscript => format.script = format.script.superscript(),
                    Tag::Subscript => format.script = format.script.subscript(),
                    Tag::Strikethrough => format.strike = true,
                    _ => {}
                }
                collect(body, format, output);
            }
            Node::Text(s) => output.push(Inline::Text(s.clone(), format)),
            Node::CodeBlock { source, .. } => output.push(Inline::Text(
                source.to_string(),
                Format {
                    code: true,
                    ..format
                },
            )),
            Node::Code(s) => output.push(Inline::Text(
                s.clone(),
                Format {
                    code: true,
                    ..format
                },
            )),
            Node::Math(f) if f.vector.is_none() => output.push(Inline::Text(f.literal(), format)),
            Node::Math(f) => output.push(Inline::Formula(f.clone(), format.script)),
            Node::List { items: body, .. } | Node::Item { body, .. } => {
                collect(body, format, output)
            }
            Node::Footnote { name, body } => {
                output.push(Inline::Text(format!("[{name}: {}]", plain(body)), format))
            }
            Node::FootnoteReference(name) => output.push(Inline::FootnoteReference(name.clone())),
            Node::HardBreak => output.push(Inline::Break),
            Node::Rule => {}
        }
    }
}

#[derive(Clone, PartialEq)]
enum Piece {
    Text(typography::Runs),
    Space,
    Formula(Formula, Script),
    Link(Arc<[Node]>, LinkTarget, Format),
    Image(ImageRequest, Script),
    FootnoteReference(String),
}

fn pieces(items: &[Inline]) -> Arc<[Piece]> {
    let mut result = Vec::new();
    let mut runs = Vec::new();
    let flush = |runs: &mut Vec<_>, result: &mut Vec<_>| {
        if !runs.is_empty() {
            result.push(Piece::Text(std::mem::take(runs).into()));
        }
    };
    for item in items {
        match item {
            Inline::Text(s, format) => {
                let mut from = 0;
                for (end, _) in unicode_linebreak::linebreaks(s) {
                    let part = &s[from..end];
                    if format.code {
                        // CommonMark has already normalized the code span. Shape
                        // its remaining spaces in the monospace font, not as
                        // collapsible inter-piece gaps. Keep leading spaces with
                        // the following token rather than wrapping them alone.
                        runs.push((part.to_owned(), *format));
                        if end != s.len() && !part.bytes().all(|byte| byte == b' ') {
                            flush(&mut runs, &mut result);
                        }
                        from = end;
                        continue;
                    }
                    let trimmed = part.trim_end_matches(' ');
                    if !trimmed.is_empty() {
                        runs.push((trimmed.to_owned(), *format));
                    }
                    if end != s.len() || trimmed.len() != part.len() {
                        flush(&mut runs, &mut result);
                    }
                    if trimmed.len() != part.len() {
                        result.push(Piece::Space);
                    }
                    from = end;
                }
            }
            Inline::Formula(f, script) => {
                flush(&mut runs, &mut result);
                result.push(Piece::Formula(f.clone(), *script));
            }
            Inline::Link(body, dest, format) => {
                flush(&mut runs, &mut result);
                result.push(Piece::Link(body.clone(), dest.clone(), *format));
            }
            Inline::Image(request, script) => {
                flush(&mut runs, &mut result);
                result.push(Piece::Image(request.clone(), *script));
            }
            Inline::FootnoteReference(name) => {
                flush(&mut runs, &mut result);
                result.push(Piece::FootnoteReference(name.clone()));
            }
            Inline::Break => unreachable!("hard breaks split lines before flow"),
        }
    }
    flush(&mut runs, &mut result);
    result.into()
}

fn contains_script(nodes: &[Node]) -> bool {
    nodes.iter().any(|node| match node {
        Node::Container(Tag::Superscript | Tag::Subscript, _) => true,
        Node::Container(_, body) => contains_script(body),
        _ => false,
    })
}

#[tessera]
fn task_checkbox(checked: bool) {
    let state = remember_with_key(checked, || checked);
    checkbox(state.get())
        .accessibility_label(if state.get() {
            "Completed task"
        } else {
            "Pending task"
        })
        .on_toggle(move |value| state.set(value));
}

#[tessera]
fn footnote_reference(name: String, style: TextStyle, color: Color) {
    let target = format!("#fn-{name}");
    let label = format!("[{name}]");
    let viewport = use_context::<anchors::AnchorViewport>().map(|scope| scope.get());
    let modifier = if let Some(action) = anchors::local_action(&target, viewport.as_ref()) {
        Modifier::new().clickable(ClickableArgs {
            on_click: Callback::new(action),
            role: Some(Role::Link),
            label: Some(label.clone()),
            description: Some("Jump to footnote".into()),
            ..Default::default()
        })
    } else {
        Modifier::new()
    };
    text(label).style(style).color(color).modifier(modifier);
}

#[tessera]
fn footnote_block(name: String, body: Arc<[Node]>, on_link: Option<CallbackWith<String>>) {
    let target = format!("fn-{name}");
    let back = format!("#fnref-{name}");
    let groups = groups(&body);
    column()
        .modifier(Modifier::new().fill_max_width())
        .children(move || {
            let viewport = use_context::<anchors::AnchorViewport>().map(|scope| scope.get());
            for (index, group) in groups.iter().enumerate() {
                if index != 0 {
                    spacer().modifier(Modifier::new().height(Dp(10.0)));
                }
                let group = group.clone();
                if index == 0 {
                    boxed()
                        .modifier(anchors::marker(
                            Modifier::new().fill_max_width(),
                            &target,
                            viewport.as_ref(),
                        ))
                        .children(move || block(group.clone()).on_link_optional(on_link));
                } else {
                    block(group).on_link_optional(on_link);
                }
            }
            if let Some(action) = anchors::local_action(&back, viewport.as_ref()) {
                text("↩").modifier(Modifier::new().clickable(ClickableArgs {
                    on_click: Callback::new(action),
                    role: Some(Role::Link),
                    label: Some("Return to reference".into()),
                    ..Default::default()
                }));
            }
        });
}

/// Reorder inline objects with the same paragraph-level UAX #9 embedding
/// levels as the surrounding text. Cosmic Text handles the glyph order inside
/// each text buffer; this pass handles the boundaries between text, images,
/// and vector formula pieces. U+FFFC is the Unicode object-replacement
/// character and has the neutral/object behavior required at those boundaries.
fn visual_pieces(line: Arc<[Piece]>) -> Arc<[Piece]> {
    let mut logical = String::new();
    let mut ranges = Vec::with_capacity(line.len());
    for piece in line.iter() {
        let start = logical.len();
        match piece {
            Piece::Text(runs) => {
                for (text, _) in runs.iter() {
                    logical.push_str(text);
                }
            }
            Piece::Space => logical.push(' '),
            _ => logical.push('\u{fffc}'),
        }
        ranges.push(start..logical.len());
    }
    if logical.is_empty() {
        return line;
    }
    let bidi = unicode_bidi::ParagraphBidiInfo::new(&logical, None);
    if bidi.is_pure_ltr {
        return line;
    }
    let (levels, runs) = bidi.visual_runs(0..logical.len());
    let mut order = Vec::with_capacity(line.len());
    for run in runs {
        let mut tokens: Vec<_> = ranges
            .iter()
            .enumerate()
            .filter(|(_, range)| range.start >= run.start && range.start < run.end)
            .map(|(index, _)| index)
            .collect();
        if levels[run.start].is_rtl() {
            tokens.reverse();
        }
        order.extend(tokens);
    }
    if order.len() != line.len() {
        return line;
    }
    order.into_iter().map(|index| line[index].clone()).collect()
}

#[tessera]
fn inlines(
    nodes: Arc<[Node]>,
    style: TextStyle,
    color: Color,
    role: Role,
    on_link: Option<CallbackWith<String>>,
    format: Option<Format>,
    heading_level: Option<u32>,
    baseline: Option<Baseline>,
) {
    let mut atoms = Vec::new();
    collect(&nodes, format.unwrap_or_default(), &mut atoms);
    if atoms
        .iter()
        .all(|atom| matches!(atom, Inline::Text(..) | Inline::Break))
    {
        let runs = atoms
            .into_iter()
            .map(|atom| match atom {
                Inline::Text(s, f) => (s, f),
                _ => ("\n".into(), Format::default()),
            })
            .collect::<Vec<_>>();
        if !runs.is_empty() || heading_level.is_some() || baseline.is_some() {
            paragraph(runs.into(), style, color, role)
                .heading_level_optional(heading_level)
                .baseline_optional(baseline);
        }
    } else {
        let lines = atoms
            .split(|atom| matches!(atom, Inline::Break))
            .map(pieces)
            .collect::<Vec<_>>();
        column()
            .modifier(Modifier::new().semantics(SemanticsArgs {
                role: Some(role),
                heading_level,
                label: heading_level.map(|_| plain(&nodes)),
                // Keep inline actions in the published accessibility tree.
                merge_descendants: true,
                ..Default::default()
            }))
            .children(move || {
                for (i, line) in lines.iter().enumerate() {
                    flowing_line(line.clone(), style, color)
                        .on_link_optional(on_link)
                        .baseline_optional(baseline.clone().filter(|_| i == 0));
                }
            });
    }
}

#[tessera]
fn flowing_line(
    line: Arc<[Piece]>,
    style: TextStyle,
    color: Color,
    on_link: Option<CallbackWith<String>>,
    baseline: Option<Baseline>,
) {
    let line = visual_pieces(line);
    let viewport = use_context::<anchors::AnchorViewport>().map(|scope| scope.get());
    let routing = use_context::<LinkRouting>()
        .map(|routing| routing.get())
        .unwrap_or_default();
    let primary = use_context::<MaterialTheme>()
        .unwrap()
        .get()
        .color_scheme
        .primary;
    let space = Px::from(Dp(style.font_size.0 * 0.25));
    let mut gap = Px::ZERO;
    let gaps: Vec<_> = line
        .iter()
        .filter_map(|piece| {
            if matches!(piece, Piece::Space) {
                gap += space;
                None
            } else {
                Some(std::mem::replace(&mut gap, Px::ZERO))
            }
        })
        .collect();
    let align_baseline = baseline.is_some()
        || line.iter().any(|piece| match piece {
            Piece::Text(runs) => runs.iter().any(|(_, f)| f.script != Script::default()),
            Piece::Formula(..) => true,
            Piece::Image(_, s) => *s != Script::default(),
            Piece::Link(body, _, f) => f.script != Script::default() || contains_script(body),
            _ => false,
        });
    let slots = if align_baseline {
        Some(
            remember_with_key(gaps.len(), || {
                (0..gaps.len())
                    .map(|_| Baseline::default())
                    .collect::<Arc<[_]>>()
            })
            .get(),
        )
    } else {
        None
    };
    let modifier = if align_baseline {
        Modifier::new().clip_to_bounds()
    } else {
        Modifier::new()
    };
    layout(InlineFlow {
        gaps,
        slots: slots.clone(),
        baseline,
    })
    .modifier(modifier)
    .child(move || {
        for (i, piece) in line
            .iter()
            .filter(|p| !matches!(p, Piece::Space))
            .enumerate()
        {
            let baseline = slots.as_ref().map(|slots| slots[i].clone());
            match piece {
                Piece::Text(runs) => {
                    paragraph(runs.clone(), style, color, Role::Label).baseline_optional(baseline);
                }
                Piece::Space => {}
                Piece::Formula(f, script) => {
                    equation(f.clone(), style.font_size, color)
                        .script(*script)
                        .baseline_optional(baseline);
                }
                Piece::Image(request, script) => {
                    markdown_image(request.clone(), style, color, *script)
                        .baseline_optional(baseline);
                }
                Piece::FootnoteReference(name) => {
                    let id = format!("fnref-{name}");
                    boxed()
                        .modifier(anchors::marker(Modifier::new(), &id, viewport.as_ref()))
                        .children({
                            let name = name.clone();
                            move || footnote_reference(name.clone(), style, color)
                        });
                }
                Piece::Link(body, target, format) => {
                    let mut modifier = Modifier::new();
                    let mut link_color = color;
                    let local_action = match target {
                        LinkTarget::Destination(url) => {
                            anchors::local_action(url, viewport.as_ref())
                        }
                        LinkTarget::Email(_) => None,
                    };
                    let external = match target {
                        LinkTarget::Email(recipient) => routing
                            .on_email_link
                            .map(|callback| (callback, links::email_autolink(recipient))),
                        LinkTarget::Destination(url) if local_action.is_none() => {
                            on_link.zip(links::destination(url, routing.base.as_ref()))
                        }
                        LinkTarget::Destination(_) => None,
                    };
                    let activation = if let Some(action) = local_action {
                        Some((Callback::new(action), None))
                    } else if let Some((callback, uri)) = external {
                        let target = uri.clone();
                        Some((
                            Callback::new(move || callback.call(target.clone())),
                            Some(uri),
                        ))
                    } else {
                        None
                    };
                    if let Some((action, description)) = activation {
                        link_color = primary;
                        modifier = modifier.clickable(ClickableArgs {
                            on_click: action,
                            role: Some(Role::Link),
                            label: Some(plain(body)),
                            description,
                            ..Default::default()
                        });
                    }
                    let body = body.clone();
                    let format = *format;
                    boxed().modifier(modifier).children(move || {
                        inlines(body.clone(), style, link_color, Role::Label)
                            .format(format)
                            .baseline_optional(baseline.clone());
                    });
                }
            }
        }
    });
}

const QUOTE_RAIL_WIDTH: Dp = Dp(3.0);

#[derive(Clone, Copy, PartialEq)]
struct QuoteRail;

impl LayoutPolicy for QuoteRail {
    fn measure(&self, scope: &mut MeasureScope<'_>) -> Result<LayoutResult, MeasurementError> {
        let children = scope.children();
        let [rail, body] = children.as_slice() else {
            return Ok(LayoutResult::default());
        };
        // Match the divider to the measured body, even in an unbounded scroll axis.
        let constraints = *scope.parent_constraint().as_ref();
        let body = body.measure(scope, &constraints)?;
        let size = body.size();
        let rail = rail.measure(
            scope,
            &Constraint::new(
                AxisConstraint::exact(QUOTE_RAIL_WIDTH.to_px().min(size.width)),
                AxisConstraint::exact(size.height),
            ),
        )?;
        let mut result = LayoutResult::new(size);
        result.place_child(rail, PxPosition::ZERO);
        result.place_child(body, PxPosition::ZERO);
        Ok(result)
    }
}

/// A space is a gap between pieces on the same line, not a child that can
/// wrap on its own and indent the next line or leave trailing whitespace.
/// With scripts, children report the unshifted baseline relative to their top:
/// a positive script rise moves the child above that shared baseline.
#[derive(Clone, PartialEq)]
struct InlineFlow {
    gaps: Vec<Px>,
    slots: Option<Arc<[Baseline]>>,
    baseline: Option<Baseline>,
}

impl LayoutPolicy for InlineFlow {
    fn measure(&self, scope: &mut MeasureScope<'_>) -> Result<LayoutResult, MeasurementError> {
        let parent = *scope.parent_constraint().as_ref();
        let constraints = Constraint::new(parent.width.without_min(), parent.height.without_min());
        let max_width = parent.width.resolve_max();
        let mut result = LayoutResult::default();
        let (mut x, mut widest) = (Px::ZERO, Px::ZERO);
        let (mut y, mut ascent, mut descent) = (0.0_f32, 0.0_f32, 0.0_f32);
        let mut first_row = true;
        let mut row = Vec::new();
        let mut flush = |result: &mut LayoutResult,
                         row: &mut Vec<(tessera_ui::layout::MeasuredChild, Px, f32)>,
                         width: Px,
                         ascent: f32,
                         descent: f32| {
            if first_row && let Some(baseline) = &self.baseline {
                baseline.set(ascent);
            }
            first_row = false;
            for (child, left, baseline) in row.drain(..) {
                let top = (y + ascent - baseline).round();
                result.place_child(child, PxPosition::from_f32_xy(left.to_f32(), top));
            }
            widest = widest.max(width);
            y += ascent + descent;
        };
        for (i, (child, gap)) in scope.children().iter().zip(&self.gaps).enumerate() {
            let child = child.measure(scope, &constraints)?;
            let size = child.size();
            let mut gap = if row.is_empty() { Px::ZERO } else { *gap };
            if !row.is_empty() && max_width.is_some_and(|limit| x + gap + size.width > limit) {
                flush(&mut result, &mut row, x, ascent, descent);
                x = Px::ZERO;
                ascent = 0.0;
                descent = 0.0;
                gap = Px::ZERO;
            }
            x += gap;
            let height = size.height.to_f32();
            let baseline = if height == 0.0 {
                0.0
            } else {
                self.slots
                    .as_ref()
                    .and_then(|slots| slots[i].get())
                    .unwrap_or(height / 2.0)
            };
            row.push((child, x, baseline));
            x += size.width;
            ascent = ascent.max(baseline);
            descent = descent.max(height - baseline);
        }
        flush(&mut result, &mut row, x, ascent, descent);
        Ok(result.with_size(ComputedData {
            width: parent.width.clamp(widest),
            height: parent.height.clamp(Px(y.ceil() as i32)),
        }))
    }
}

#[tessera]
fn markdown_image(
    request: ImageRequest,
    style: TextStyle,
    color: Color,
    script: Script,
    baseline: Option<Baseline>,
) {
    let resolved = use_context::<Option<ImageResolver>>()
        .and_then(|context| context.get())
        .and_then(|resolver| resolver.call(request.clone()));
    let ImageRequest { alt, title, .. } = request;
    if let Some(asset) = resolved {
        layout(FittedContent {
            width: Dp(asset.width.0 * f64::from(script.scale())),
            height: Dp(asset.height.0 * f64::from(script.scale())),
            centered: false,
            baseline: baseline.map(|output| ObjectBaseline {
                output,
                fraction: 1.0,
                script,
                em: style.font_size,
            }),
        })
        .modifier(Modifier::new().semantics(SemanticsArgs {
            role: Some(Role::Image),
            label: (!alt.is_empty()).then_some(alt),
            description: (!title.is_empty()).then_some(title),
            ..Default::default()
        }))
        .child(move || {
            image().painter(asset.painter.clone());
        });
    } else if !alt.is_empty() && baseline.is_none() {
        text(alt)
            .style(style)
            .color(color)
            .accessibility_description(title);
    } else if !alt.is_empty() {
        paragraph(
            Arc::from([(
                alt,
                Format {
                    script,
                    ..Format::default()
                },
            )]),
            style,
            color,
            Role::Label,
        )
        .description(title)
        .baseline_optional(baseline);
    } else {
        spacer();
    }
}

#[tessera]
fn equation(
    formula: Formula,
    em: Dp,
    color: Color,
    script: Option<Script>,
    baseline: Option<Baseline>,
) {
    if let Some(vector) = formula.vector {
        let painter =
            remember_with_key(vector.svg.clone(), || Painter::from(vector.svg.clone())).get();
        let script = script.unwrap_or_default();
        let scaled_em = em.0 * f64::from(script.scale());
        let width = Dp(f64::from(vector.width) * scaled_em);
        let height = Dp(f64::from(vector.height) * scaled_em);
        let baseline = baseline.map(|output| ObjectBaseline {
            output,
            fraction: vector.baseline,
            script,
            em,
        });
        layout(FittedContent {
            width,
            height,
            baseline,
            centered: formula.display,
        })
        .child(move || {
            let painter = painter.clone();
            boxed()
                .modifier(Modifier::new().semantics(SemanticsArgs {
                    role: Some(Role::Image),
                    label: Some(vector.speech.clone()),
                    ..Default::default()
                }))
                .children(move || {
                    icon()
                        .painter(painter.clone())
                        .width(AxisConstraint::exact(width.into()))
                        .height(AxisConstraint::exact(height.into()))
                        .tint(color);
                });
        });
    } else {
        text(formula.literal()).color(color).size(em);
    }
}

#[derive(Clone, PartialEq)]
struct FittedContent {
    width: Dp,
    height: Dp,
    baseline: Option<ObjectBaseline>,
    centered: bool,
}

#[derive(Clone, PartialEq)]
struct ObjectBaseline {
    output: Baseline,
    fraction: f32,
    script: Script,
    em: Dp,
}

impl LayoutPolicy for FittedContent {
    fn measure(&self, scope: &mut MeasureScope<'_>) -> Result<LayoutResult, MeasurementError> {
        let Some(child) = scope.children().first().copied() else {
            return Ok(LayoutResult::default());
        };
        let parent = scope.parent_constraint();
        let natural_w = self.width.to_px().max(Px(1));
        let natural_h = self.height.to_px().max(Px(1));
        let w = parent
            .width()
            .resolve_max()
            .unwrap_or(natural_w)
            .min(natural_w);
        let h = parent
            .height()
            .resolve_max()
            .unwrap_or(natural_h)
            .min(natural_h);
        let scale = (w.to_f32() / natural_w.to_f32()).min(h.to_f32() / natural_h.to_f32());
        let width = Px((natural_w.to_f32() * scale).round() as i32);
        let height = Px((natural_h.to_f32() * scale).round() as i32);
        let size = child.measure(
            scope,
            &Constraint::new(AxisConstraint::exact(width), AxisConstraint::exact(height)),
        )?;
        if let Some(baseline) = &self.baseline {
            baseline.output.set(
                size.height.to_f32() * baseline.fraction
                    + baseline.script.rise(baseline.em.to_pixels_f32()),
            );
        }
        let width = if self.centered {
            parent.width().resolve_max().unwrap_or(size.width)
        } else {
            size.width
        };
        let mut result = LayoutResult::new(ComputedData {
            width,
            height: size.height,
        });
        // Integer-pixel placement avoids filtering a vector atlas entry twice.
        result.place_child(
            child,
            PxPosition::from_f32_xy(((width.0 - size.width.0) / 2) as f32, 0.0),
        );
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_parser_recognized_email_autolinks_are_recipients() {
        let document = Document::commonmark(concat!(
            "<a?b#c%0A@example.org>\n\n",
            "<mailto:a@example.org>\n\n",
            "[other](mailto:b@example.org)\n\n",
            "<a href='mailto:c@example.org'>HTML</a>\n",
        ));
        let mut atoms = Vec::new();
        collect(&parse(&document), Format::default(), &mut atoms);
        let targets: Vec<_> = atoms
            .iter()
            .filter_map(|atom| match atom {
                Inline::Link(_, LinkTarget::Email(value), _) => Some((true, value.as_str())),
                Inline::Link(_, LinkTarget::Destination(value), _) => Some((false, value.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            targets,
            [
                (true, "a?b#c%0A@example.org"),
                (false, "mailto:a@example.org"),
                (false, "mailto:b@example.org"),
            ]
        );
        assert_eq!(
            links::email_autolink(targets[0].1),
            "mailto:a%3Fb%23c%250A@example.org"
        );
        for (_, uri) in &targets[1..] {
            assert!(links::destination(uri, None).is_none());
        }
    }

    #[test]
    fn linked_image_preserves_alt_title_and_separate_destination() {
        let document = Document::commonmark(
            r#"[![*alt* &amp; `text`][diagram]](https://example.com)

[diagram]: diagram.svg "Diagram title"
"#,
        );
        let nodes = parse(&document);
        let mut atoms = Vec::new();
        collect(&nodes, Format::default(), &mut atoms);
        let [Inline::Link(label, LinkTarget::Destination(url), format)] = atoms.as_slice() else {
            panic!("expected a single link");
        };
        assert_eq!(url, "https://example.com");
        let mut label_atoms = Vec::new();
        collect(label, *format, &mut label_atoms);
        assert!(matches!(label_atoms.as_slice(), [Inline::Image(request, _)]
            if request.destination == "diagram.svg"
                && request.title == "Diagram title"
                && request.alt == "alt & text"));
    }

    #[test]
    fn display_math_gets_a_separate_block() {
        let nodes = parse(&Document::with_options("before $$x^2$$ after", CHAT_SYNTAX));
        let [Node::Container(Tag::Paragraph, body)] = nodes.as_ref() else {
            panic!("expected a paragraph with display math");
        };
        let blocks = groups(body);
        assert_eq!(blocks.len(), 3);
        assert!(matches!(blocks[1].as_ref(), [Node::Math(f)] if f.display && f.vector.is_some()));
    }
}
