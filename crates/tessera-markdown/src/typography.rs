use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use parley::{
    Alignment, AlignmentOptions, BaseDirection, FontFamily, FontStyle, FontWeight, GenericFamily,
    LineHeight, OverflowWrap, PositionedLayoutItem, StyleProperty, WhiteSpaceCollapse,
};
use skrifa::instance::NormalizedCoord;
use smallvec::SmallVec;
use tessera_components::md3::{text::text, theme::TextStyle};
use tessera_foundation::modifier::{ModifierExt as _, SemanticsArgs};
use tessera_ui::{
    Color, ComputedData, Dp, DrawModifierContent, DrawModifierContext, DrawModifierNode,
    LayoutPolicy, LayoutResult, MeasurementError, Modifier, Px, PxPosition,
    accesskit::Role,
    layout::{MeasureScope, layout},
    remember, tessera,
};
use unicode_script::{Script as UnicodeScript, UnicodeScript as _};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::{
    gpu::{
        MarkdownFontEngine, RichText, ShapedBuffer, TextBrush, current_font_revision, glyph_color,
        shaping_engine,
    },
    rasterizer::{self, SubpixelBin},
};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Format {
    pub color: Option<[u8; 4]>,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub script: Script,
}

/// Nested shifts are accumulated in the current (possibly reduced) em.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Script {
    depth: u8,
    rise: f32,
    superscripts: u128,
}

impl Script {
    pub(crate) fn scale(self) -> f32 {
        0.72_f32.powi(i32::from(self.depth)).max(0.45)
    }

    pub(crate) fn rise(self, em: f32) -> f32 {
        self.rise * em
    }

    fn shift(self, up: bool) -> Self {
        if self.depth == 128 {
            return self;
        }
        let em = if up { 0.36 } else { -0.22 };
        Self {
            depth: self.depth + 1,
            rise: (self.rise + em * self.scale()).clamp(-1.0, 1.0),
            superscripts: self.superscripts | (u128::from(up) << self.depth),
        }
    }

    pub fn superscript(self) -> Self {
        self.shift(true)
    }
    pub fn subscript(self) -> Self {
        self.shift(false)
    }
}

pub(crate) type Runs = Arc<[(String, Format)]>;

/// Measurement-only output for a parent inline flow. It is not observable UI state.
#[derive(Clone, Default)]
pub(crate) struct Baseline(Rc<Cell<Option<f32>>>);

impl PartialEq for Baseline {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Baseline {
    pub fn get(&self) -> Option<f32> {
        self.0.get()
    }
    pub fn set(&self, value: f32) {
        self.0.set(Some(value));
    }
}

#[tessera]
pub(crate) fn paragraph(
    runs: Runs,
    style: TextStyle,
    color: Color,
    role: Role,
    heading_level: Option<u32>,
    baseline: Option<Baseline>,
    description: Option<String>,
) {
    let label = runs.iter().map(|(s, _)| s.as_str()).collect::<String>();
    if baseline.is_none() && runs.iter().all(|(_, format)| *format == Format::default()) {
        text(label)
            .style(style)
            .color(color)
            .modifier(Modifier::new().semantics(SemanticsArgs {
                role: Some(role),
                heading_level,
                description,
                ..Default::default()
            }));
        return;
    }
    let description = match (
        script_description(&runs),
        description.filter(|text| !text.is_empty()),
    ) {
        (Some(script), Some(extra)) => Some(format!("{script}. {extra}")),
        (script, extra) => script.or(extra),
    };
    let font_revision = current_font_revision();
    let cache = remember(|| Rc::new(RefCell::new(None))).get();
    let policy = Paragraph {
        runs,
        style,
        color,
        font_revision,
        cache,
        baseline,
    };
    layout(policy.clone())
        .draw(policy)
        .modifier(Modifier::new().semantics(SemanticsArgs {
            role: Some(role),
            heading_level,
            label: Some(label),
            description,
            ..Default::default()
        }));
}

fn script_description(runs: &Runs) -> Option<String> {
    if !runs
        .iter()
        .any(|(s, f)| !s.is_empty() && f.script.depth != 0)
    {
        return None;
    }
    let mut result = String::new();
    let mut previous = Script::default();
    for (text, format) in runs.iter().filter(|(s, _)| !s.is_empty()) {
        let next = format.script;
        let common = previous
            .depth
            .min(next.depth)
            .min((previous.superscripts ^ next.superscripts).trailing_zeros() as u8);
        for _ in common..previous.depth {
            result.push(')');
        }
        for level in common..next.depth {
            result.push_str(if next.superscripts & (1 << level) != 0 {
                " superscript ("
            } else {
                " subscript ("
            });
        }
        if previous.depth > common && next.depth == common && !text.starts_with(char::is_whitespace)
        {
            result.push(' ');
        }
        result.push_str(text);
        previous = next;
    }
    for _ in 0..previous.depth {
        result.push(')');
    }
    Some(result)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpanFamily<'a> {
    SansSerif,
    Monospace,
    Named(&'a str),
}

impl<'a> SpanFamily<'a> {
    fn to_parley(self) -> FontFamily<'a> {
        match self {
            Self::SansSerif => FontFamily::Single(GenericFamily::SansSerif.into()),
            Self::Monospace => FontFamily::Single(GenericFamily::Monospace.into()),
            Self::Named(name) => FontFamily::named(name),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BaseAttrs<'a> {
    pub family: SpanFamily<'a>,
    pub weight: u16,
    pub letter_spacing_px: f32,
}

impl Default for BaseAttrs<'_> {
    fn default() -> Self {
        Self {
            family: SpanFamily::SansSerif,
            weight: 400,
            letter_spacing_px: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SpanAttrs<'a> {
    family: SpanFamily<'a>,
    weight: u16,
    italic: bool,
    strike: bool,
    color: Option<[u8; 4]>,
}

#[derive(Clone)]
struct Paragraph {
    runs: Runs,
    style: TextStyle,
    color: Color,
    font_revision: u64,
    cache: Rc<RefCell<Option<Shaped>>>,
    baseline: Option<Baseline>,
}

struct Shaped {
    width: Option<Px>,
    scale: f32,
    font_revision: u64,
    runs: Runs,
    style: TextStyle,
    color: Color,
    size: ComputedData,
    baseline: f32,
    draws: Vec<(Arc<ShapedBuffer>, PxPosition)>,
}

impl PartialEq for Paragraph {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.cache, &other.cache)
            && self.font_revision == other.font_revision
            && self.runs == other.runs
            && self.style == other.style
            && self.color == other.color
            && self.baseline == other.baseline
    }
}

impl Paragraph {
    fn shape(&self, width: Option<Px>, scale: f32) -> Shaped {
        let size = self.style.font_size.to_pixels_f32();
        let height = self
            .style
            .line_height
            .unwrap_or(Dp(self.style.font_size.0 * 1.4))
            .to_pixels_f32();
        let attrs = BaseAttrs {
            family: self
                .style
                .font_family
                .map_or(SpanFamily::SansSerif, SpanFamily::Named),
            weight: self.style.font_weight,
            letter_spacing_px: self.style.letter_spacing.to_pixels_f32(),
        };
        let mut engine = shaping_engine();
        let limit = width.map(Px::to_f32);
        let (mut w, mut h, mut baseline, mut draws) =
            self.shape_runs(&mut engine, &attrs, size, height, limit);
        if self.runs.iter().any(|(_, f)| f.italic) {
            let mut right = right_ink(&draws);
            if let Some(limit) = limit.filter(|&limit| right > limit && w.ceil() <= limit) {
                // Wrap a little earlier when the last glyph's ink would cross the
                // actual viewport edge. The next candidate glyph may also overhang.
                let reserve = (right - limit).max(size * 0.25).ceil();
                if reserve < limit {
                    (w, h, baseline, draws) =
                        self.shape_runs(&mut engine, &attrs, size, height, Some(limit - reserve));
                    right = right_ink(&draws);
                }
            }
            w = w.max(right);
        }
        Shaped {
            width,
            scale,
            font_revision: self.font_revision,
            runs: self.runs.clone(),
            style: self.style,
            color: self.color,
            baseline,
            size: ComputedData {
                width: Px(w.ceil() as i32),
                height: Px(h.ceil() as i32),
            },
            draws,
        }
    }

    fn shape_runs(
        &self,
        engine: &mut MarkdownFontEngine,
        attrs: &BaseAttrs<'_>,
        size: f32,
        height: f32,
        width: Option<f32>,
    ) -> (f32, f32, f32, script::Draws) {
        if self.runs.iter().any(|(_, f)| f.script.depth != 0) {
            return script::shape(&self.runs, engine, attrs, size, height, width);
        }
        let buffer = shape_buffer(
            engine,
            attrs,
            size,
            height,
            width,
            BaseDirection::Auto,
            self.runs
                .iter()
                .map(|(text, format)| (text.as_str(), *format)),
        );
        let (mut w, mut h) = (0.0_f32, 0.0_f32);
        for line in buffer.layout.lines() {
            let metrics = line.metrics();
            w = w.max((metrics.advance - metrics.hanging_advance).max(0.0));
            h = h.max(metrics.block_max_coord);
        }
        let baseline = buffer
            .layout
            .lines()
            .next()
            .map_or(0.0, |line| line.metrics().baseline);
        (w, h, baseline, vec![(Arc::new(buffer), PxPosition::ZERO)])
    }
}

fn right_ink(draws: &script::Draws) -> f32 {
    let mut right = 0_i32;
    for (buffer, offset) in draws {
        for line in buffer.layout.lines() {
            for item in line.items() {
                let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                    continue;
                };
                let run = glyph_run.run();
                let font_size = (run.font_size() * 64.0).round() * (1.0 / 64.0);
                if !font_size.is_finite() || font_size <= 0.0 {
                    continue;
                }
                let font_data = run.font();
                let coords: SmallVec<[NormalizedCoord; 4]> = run
                    .normalized_coords()
                    .iter()
                    .map(|c| NormalizedCoord::from_bits(c.to_bits()))
                    .collect();
                let synth = run.synthesis();
                let skew_deg = synth.skew().unwrap_or(0.0);
                let embolden = synth.embolden();
                for glyph in glyph_run.positioned_glyphs() {
                    let (gx, x_bin) = SubpixelBin::new(offset.x + glyph.x);
                    if let Some(image) = rasterizer::rasterize_glyph(
                        font_data,
                        glyph.id,
                        font_size,
                        &coords,
                        (x_bin.as_float(), 0.0),
                        skew_deg,
                        embolden,
                        [0, 0, 0, 255],
                    ) && image.width > 0
                    {
                        right = right.max(gx + i32::from(image.left) + i32::from(image.width) + 1);
                    }
                }
            }
        }
    }
    right as f32
}

pub(crate) fn shape_buffer<'a>(
    engine: &mut MarkdownFontEngine,
    attrs: &BaseAttrs<'_>,
    size: f32,
    height: f32,
    width: Option<f32>,
    direction: BaseDirection,
    runs: impl Iterator<Item = (&'a str, Format)>,
) -> ShapedBuffer {
    let mut full_text = String::new();
    let mut styled_ranges = Vec::new();
    let base_span = SpanAttrs {
        family: attrs.family,
        weight: attrs.weight,
        italic: false,
        strike: false,
        color: None,
    };

    for (text, format) in runs {
        let mut span = base_span;
        if format.bold {
            span.weight = 700;
        }
        if format.italic {
            span.italic = true;
        }
        if format.strike {
            span.strike = true;
        }
        if let Some(color) = format.color {
            span.color = Some(color);
        }
        for (part, part_attrs) in font_spans(text, span, format.code) {
            if part.is_empty() {
                continue;
            }
            let start = full_text.len();
            full_text.push_str(part);
            styled_ranges.push((start..full_text.len(), part_attrs));
        }
    }

    let default_locale = engine.default_locale;
    let letter_spacing = if size > 0.0 && size.is_finite() {
        attrs.letter_spacing_px
    } else {
        0.0
    };
    let mut builder = engine
        .layout_cx
        .ranged_builder(&mut engine.font_cx, &full_text, 1.0, false);
    builder.set_base_direction(direction);
    builder.push_default(StyleProperty::FontFamily(attrs.family.to_parley()));
    builder.push_default(StyleProperty::FontSize(size));
    builder.push_default(StyleProperty::LineHeight(LineHeight::Absolute(height)));
    builder.push_default(StyleProperty::FontWeight(FontWeight::new(f32::from(
        attrs.weight,
    ))));
    if letter_spacing != 0.0 {
        builder.push_default(StyleProperty::LetterSpacing(letter_spacing));
    }
    builder.push_default(StyleProperty::OverflowWrap(OverflowWrap::Anywhere));
    builder.push_default(StyleProperty::WhiteSpaceCollapse(
        WhiteSpaceCollapse::Preserve,
    ));
    builder.push_default(StyleProperty::Locale(default_locale));

    for (range, span) in styled_ranges {
        if span.family != attrs.family {
            builder.push(
                StyleProperty::FontFamily(span.family.to_parley()),
                range.clone(),
            );
        }
        if span.weight != attrs.weight {
            builder.push(
                StyleProperty::FontWeight(FontWeight::new(f32::from(span.weight))),
                range.clone(),
            );
        }
        if span.italic {
            builder.push(StyleProperty::FontStyle(FontStyle::Italic), range.clone());
        }
        if span.strike {
            builder.push(StyleProperty::Strikethrough(true), range.clone());
        }
        if let Some(rgba) = span.color {
            builder.push(StyleProperty::Brush(TextBrush::colored(rgba)), range);
        }
    }

    let mut layout = builder.build(&full_text);
    if width.is_some() {
        layout.set_alignment(Alignment::Start, AlignmentOptions::default());
    }
    layout.break_all_lines(width);

    ShapedBuffer {
        layout,
        text: full_text.into(),
    }
}

fn font_spans<'a, 'font>(
    text: &'a str,
    body: SpanAttrs<'font>,
    code: bool,
) -> impl Iterator<Item = (&'a str, SpanAttrs<'font>)> {
    let mono = SpanAttrs {
        family: SpanFamily::Monospace,
        ..body
    };
    let whole = (!code || text.is_ascii()).then_some((text, if code { mono } else { body }));
    let mut clusters = whole
        .is_none()
        .then(|| text.grapheme_indices(true).peekable());
    whole.into_iter().chain(std::iter::from_fn(move || {
        // Monospace stacks try Latin monospace faces before script fallback.
        // Use the theme family explicitly for CJK, without changing ASCII
        // advances or breaking grapheme clusters (e.g. variation sequences).
        let clusters = clusters.as_mut()?;
        let (start, first) = clusters.next()?;
        let cjk = is_cjk(first);
        while clusters
            .next_if(|(_, cluster)| is_cjk(cluster) == cjk)
            .is_some()
        {}
        let end = clusters.peek().map_or(text.len(), |&(offset, _)| offset);
        Some((&text[start..end], if cjk { body } else { mono }))
    }))
}

fn is_cjk(cluster: &str) -> bool {
    !cluster.contains('\u{fe0f}')
        && cluster.chars().next().is_some_and(|ch| {
            matches!(
                ch.script(),
                UnicodeScript::Han
                    | UnicodeScript::Hiragana
                    | UnicodeScript::Katakana
                    | UnicodeScript::Hangul
                    | UnicodeScript::Bopomofo
            ) || matches!(ch, '\u{3000}'..='\u{303f}' | '\u{ff01}'..='\u{ff9f}')
        })
}

mod script;

impl LayoutPolicy for Paragraph {
    fn measure(&self, scope: &mut MeasureScope<'_>) -> Result<LayoutResult, MeasurementError> {
        let limits = scope.parent_constraint();
        let width = limits.width().resolve_max();
        let scale = Dp(1.0).to_pixels_f32();
        let mut cache = self.cache.borrow_mut();
        let shaped = cache.get_or_insert_with(|| self.shape(width, scale));
        if shaped.width != width
            || shaped.scale != scale
            || shaped.font_revision != self.font_revision
            || shaped.runs != self.runs
            || shaped.style != self.style
            || shaped.color != self.color
        {
            *shaped = self.shape(width, scale);
        }
        if let Some(baseline) = &self.baseline {
            baseline.set(shaped.baseline);
        }
        Ok(LayoutResult::new(ComputedData {
            width: limits.width().clamp(shaped.size.width),
            height: limits.height().clamp(shaped.size.height),
        }))
    }
}

impl DrawModifierNode for Paragraph {
    fn draw(&self, ctx: &mut DrawModifierContext<'_, '_>, content: &mut dyn DrawModifierContent) {
        if let Some(shaped) = self.cache.borrow().as_ref() {
            let mut metadata = ctx.render_input.metadata_mut();
            let size = metadata.computed_data().unwrap_or(shaped.size);
            for (buffer, offset) in &shaped.draws {
                metadata.fragment_mut().push_draw_command(RichText {
                    buffer: buffer.clone(),
                    offset: *offset,
                    size,
                    color: glyph_color(self.color),
                    span_opacity: 1.0,
                });
            }
        }
        content.draw(ctx.render_input);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_uses_the_theme_family_for_cjk_clusters_only() {
        let body = SpanFamily::Named("Theme CJK");
        let attrs = SpanAttrs {
            family: body,
            weight: 700,
            italic: false,
            strike: false,
            color: None,
        };
        let text = "  [\"东\u{e0100}门，石桥\", e\u{301}]";
        let spans: Vec<_> = font_spans(text, attrs, true)
            .map(|(text, attrs)| {
                assert_eq!(attrs.weight, 700);
                (text, attrs.family)
            })
            .collect();
        assert_eq!(
            spans,
            [
                ("  [\"", SpanFamily::Monospace),
                ("东\u{e0100}门，石桥", body),
                ("\", e\u{301}]", SpanFamily::Monospace)
            ]
        );
        assert_eq!(
            font_spans(text, attrs, false)
                .map(|(s, a)| (s, a.family))
                .collect::<Vec<_>>(),
            [(text, body)]
        );
    }

    #[test]
    fn accessible_description_reports_nested_tags_not_the_net_baseline() {
        let sup = Script::default().superscript();
        let sub = Script::default().subscript();
        let runs: Runs = [
            ("x", Script::default()),
            ("n", sup),
            ("i", sup.subscript()),
            (" + H", Script::default()),
            ("2", sub),
            ("O", Script::default()),
        ]
        .map(|(text, script)| {
            (
                text.into(),
                Format {
                    script,
                    ..Format::default()
                },
            )
        })
        .into();
        assert!(sup.subscript().rise > 0.0);
        assert_eq!(
            script_description(&runs).as_deref(),
            Some("x superscript (n subscript (i)) + H subscript (2) O")
        );
        assert_eq!(
            script_description(&Arc::from([("plain".into(), Format::default())])),
            None
        );
    }
}
