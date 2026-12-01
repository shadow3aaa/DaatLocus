use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::Arc,
};

use cosmic_text::{
    Attrs, Buffer, Direction, Family, Metrics, Shaping, Style, SwashCache, Weight, Wrap,
};
use tessera_components::md3::{
    text::{text, write_font_system},
    theme::TextStyle,
};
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

use crate::gpu::{RichText, glyph_color};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Format {
    pub color: Option<cosmic_text::Color>,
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
    let cache = remember(|| Rc::new(RefCell::new(None))).get();
    let policy = Paragraph {
        runs,
        style,
        color,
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

#[derive(Clone)]
struct Paragraph {
    runs: Runs,
    style: TextStyle,
    color: Color,
    cache: Rc<RefCell<Option<Shaped>>>,
    baseline: Option<Baseline>,
}

struct Shaped {
    width: Option<Px>,
    scale: f32,
    runs: Runs,
    style: TextStyle,
    color: Color,
    size: ComputedData,
    baseline: f32,
    draws: Vec<(Arc<Buffer>, PxPosition)>,
}

impl PartialEq for Paragraph {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.cache, &other.cache)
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
        let attrs = Attrs::new()
            .family(
                self.style
                    .font_family
                    .map_or(Family::SansSerif, Family::Name),
            )
            .weight(Weight(self.style.font_weight))
            .letter_spacing(self.style.letter_spacing.to_pixels_f32() / size);
        let mut fonts = write_font_system();
        let limit = width.map(Px::to_f32);
        let (mut w, mut h, mut baseline, mut draws) =
            self.shape_runs(&mut fonts, &attrs, size, height, limit);
        if self.runs.iter().any(|(_, f)| f.italic) {
            let mut glyphs = SwashCache::new();
            let mut right = right_ink(&draws, &mut fonts, &mut glyphs);
            if let Some(limit) = limit.filter(|&limit| right > limit && w.ceil() <= limit) {
                // Wrap a little earlier when the last glyph's ink would cross the
                // actual viewport edge. The next candidate glyph may also overhang.
                let reserve = (right - limit).max(size * 0.25).ceil();
                if reserve < limit {
                    (w, h, baseline, draws) =
                        self.shape_runs(&mut fonts, &attrs, size, height, Some(limit - reserve));
                    right = right_ink(&draws, &mut fonts, &mut glyphs);
                }
            }
            w = w.max(right);
        }
        Shaped {
            width,
            scale,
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
        fonts: &mut cosmic_text::FontSystem,
        attrs: &Attrs<'_>,
        size: f32,
        height: f32,
        width: Option<f32>,
    ) -> (f32, f32, f32, script::Draws) {
        if self.runs.iter().any(|(_, f)| f.script.depth != 0) {
            return script::shape(&self.runs, fonts, attrs, size, height, width);
        }
        let buffer = shape_buffer(
            fonts,
            attrs,
            Metrics::new(size, height),
            width,
            Direction::Auto,
            self.runs
                .iter()
                .map(|(text, format)| (text.as_str(), *format)),
        );
        let (mut w, mut h) = (0.0_f32, 0.0_f32);
        for line in buffer.layout_runs() {
            w = w.max(line.line_w);
            h = h.max(line.line_top + line.line_height);
        }
        let baseline = buffer.layout_runs().next().map_or(0.0, |line| line.line_y);
        (w, h, baseline, vec![(Arc::new(buffer), PxPosition::ZERO)])
    }
}

fn right_ink(
    draws: &script::Draws,
    fonts: &mut cosmic_text::FontSystem,
    glyphs: &mut SwashCache,
) -> f32 {
    let mut right = 0;
    for (buffer, offset) in draws {
        for line in buffer.layout_runs() {
            for glyph in line.glyphs {
                let physical = glyph.physical((offset.x, offset.y), 1.0);
                if let Some(image) = glyphs.get_image(fonts, physical.cache_key)
                    && image.placement.width > 0
                {
                    // Glyphon clips at the layout width, not each glyph's advance.
                    // Allow a pixel for subpixel placement at the window origin.
                    right = right
                        .max(physical.x + image.placement.left + image.placement.width as i32 + 1);
                }
            }
        }
    }
    right as f32
}

fn shape_buffer<'a>(
    fonts: &mut cosmic_text::FontSystem,
    attrs: &Attrs<'_>,
    metrics: Metrics,
    width: Option<f32>,
    direction: Direction,
    runs: impl Iterator<Item = (&'a str, Format)>,
) -> Buffer {
    let mut buffer = Buffer::new(fonts, metrics);
    buffer.set_size(width, None);
    buffer.set_direction(direction);
    buffer.set_wrap(Wrap::WordOrGlyph);
    buffer.set_rich_text(
        runs.flat_map(|(text, format)| {
            let mut attrs = attrs.clone();
            if format.bold {
                attrs = attrs.weight(Weight(700));
            }
            if format.italic {
                attrs = attrs.style(Style::Italic);
            }
            if format.strike {
                attrs = attrs.strikethrough();
            }
            if let Some(color) = format.color {
                attrs = attrs.color(color);
            }
            font_spans(text, attrs, format.code)
        }),
        attrs,
        Shaping::Advanced,
        None,
    );
    buffer.shape_until_scroll(fonts, false);
    buffer
}

fn font_spans<'a, 'font>(
    text: &'a str,
    body: Attrs<'font>,
    code: bool,
) -> impl Iterator<Item = (&'a str, Attrs<'font>)> {
    let mono = body.clone().family(Family::Monospace);
    let whole =
        (!code || text.is_ascii()).then(|| (text, if code { mono.clone() } else { body.clone() }));
    let mut clusters = whole
        .is_none()
        .then(|| text.grapheme_indices(true).peekable());
    whole.into_iter().chain(std::iter::from_fn(move || {
        // Cosmic Text tries other monospace faces before script fallback.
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
        Some((
            &text[start..end],
            if cjk { body.clone() } else { mono.clone() },
        ))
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
                    has_span_colors: self.runs.iter().any(|(_, f)| f.color.is_some()),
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
        let body = Family::Name("Theme CJK");
        let attrs = Attrs::new().family(body).weight(Weight(700));
        let text = "  [\"东\u{e0100}门，石桥\", e\u{301}]";
        let spans: Vec<_> = font_spans(text, attrs.clone(), true)
            .map(|(text, attrs)| {
                assert_eq!(attrs.weight, Weight(700));
                (text, attrs.family)
            })
            .collect();
        assert_eq!(
            spans,
            [
                ("  [\"", Family::Monospace),
                ("东\u{e0100}门，石桥", body),
                ("\", e\u{301}]", Family::Monospace)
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
