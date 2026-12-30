//! Shape script spans with Parley, then align their buffers on a shared
//! baseline. Line breaks belong to the text, not the formatting spans.

use std::{ops::Range, sync::Arc};

use parley::BaseDirection;
use tessera_ui::PxPosition;
use unicode_bidi::{Level, ParagraphBidiInfo};
use unicode_linebreak::{BreakOpportunity, linebreaks};
use unicode_segmentation::UnicodeSegmentation;

use crate::gpu::{MarkdownFontEngine, ShapedBuffer};

use super::{BaseAttrs, Format, Runs, Script, shape_buffer};

pub(super) type Draws = Vec<(Arc<ShapedBuffer>, PxPosition)>;

fn physical_lines(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let bytes = text.as_bytes();
    let mut start = 0;
    std::iter::from_fn(move || {
        if start >= bytes.len() {
            return None;
        }
        let mut idx = start;
        while idx < bytes.len() && bytes[idx] != b'\n' && bytes[idx] != b'\r' {
            idx += 1;
        }
        let range = start..idx;
        if idx < bytes.len() {
            if bytes[idx] == b'\r' && bytes.get(idx + 1) == Some(&b'\n') {
                start = idx + 2;
            } else {
                start = idx + 1;
            }
        } else {
            start = idx;
        }
        Some(range)
    })
}

pub(super) fn shape(
    runs: &Runs,
    engine: &mut MarkdownFontEngine,
    attrs: &BaseAttrs<'_>,
    size: f32,
    height: f32,
    width: Option<f32>,
) -> (f32, f32, f32, Draws) {
    let mut text = String::new();
    let spans: Vec<_> = runs
        .iter()
        .map(|(part, format)| {
            let start = text.len();
            text.push_str(part);
            (start..text.len(), *format)
        })
        .collect();
    let mut shaper = Shaper {
        engine,
        attrs,
        spans: &spans,
        text: &text,
        size,
        height,
    };
    let base = shaper.buffer(
        Script::default(),
        Level::ltr(),
        [("M", Format::default())].into_iter(),
    );
    let mut canvas = Canvas {
        base: base.baseline,
        line_height: height,
        ..Canvas::default()
    };
    for paragraph in physical_lines(&text) {
        // UAX #14 also treats Unicode separators inside a physical source line
        // as mandatory breaks. Keep them out of the one-line shaping buffers.
        let start = paragraph.start;
        let mut from = start;
        for (end, kind) in linebreaks(&text[paragraph.clone()]) {
            if kind == BreakOpportunity::Mandatory {
                let end = start + end;
                let visible = text[from..end]
                    .trim_end_matches(['\u{000b}', '\u{000c}', '\u{0085}', '\u{2028}', '\u{2029}']);
                shaper.paragraph(from..from + visible.len(), width, &mut canvas);
                from = end;
            }
        }
        if paragraph.is_empty() {
            canvas.line(Vec::new());
        }
    }
    (
        canvas.width,
        canvas.height,
        canvas.first_baseline.unwrap_or(0.0),
        canvas.draws,
    )
}

struct Shaper<'a, 'font> {
    engine: &'a mut MarkdownFontEngine,
    attrs: &'a BaseAttrs<'font>,
    spans: &'a [(Range<usize>, Format)],
    text: &'a str,
    size: f32,
    height: f32,
}

struct Part {
    buffer: ShapedBuffer,
    width: f32,
    baseline: f32,
    // Extents relative to the unshifted line baseline.
    rise: f32,
    ascent: f32,
    descent: f32,
}

impl Shaper<'_, '_> {
    fn buffer<'a>(
        &mut self,
        script: Script,
        direction: Level,
        spans: impl Iterator<Item = (&'a str, Format)>,
    ) -> Part {
        let scale = script.scale();
        let buffer = shape_buffer(
            self.engine,
            self.attrs,
            self.size * scale,
            self.height * scale,
            None,
            if direction.is_rtl() {
                BaseDirection::Rtl
            } else {
                BaseDirection::Ltr
            },
            spans,
        );
        let first_line = buffer.layout.lines().next();
        let (width, baseline) = first_line.map_or((0.0, 0.0), |line| {
            let m = line.metrics();
            (m.advance, m.baseline)
        });
        let rise = script.rise(self.size);
        let (ascent, descent) = first_line.map_or((0.0, 0.0), |line| {
            let m = line.metrics();
            let max_ascent = (m.baseline - m.content_block_min_coord).max(0.0);
            let max_descent = (m.content_block_max_coord - m.baseline).max(0.0);
            (max_ascent + rise, max_descent - rise)
        });
        Part {
            buffer,
            width,
            baseline,
            rise,
            ascent,
            descent,
        }
    }

    fn parts(
        &mut self,
        text: Range<usize>,
        start: usize,
        bidi: &ParagraphBidiInfo<'_>,
    ) -> Vec<Part> {
        let mut parts = Vec::new();
        if text.is_empty() {
            return parts;
        }
        if bidi.is_pure_ltr {
            self.push_parts(text, Level::ltr(), &mut parts);
            return parts;
        }
        // visual_runs clones its entire level array. Restrict it to this line
        // or word so wrapping still scales with the text being measured, while
        // keeping the embedding levels resolved in full paragraph context.
        let offset = text.start;
        let local = (text.start - start)..(text.end - start);
        let bidi_line = ParagraphBidiInfo {
            text: &self.text[text],
            original_classes: bidi.original_classes[local.clone()].to_vec(),
            levels: bidi.levels[local].to_vec(),
            paragraph_level: bidi.paragraph_level,
            is_pure_ltr: false,
        };
        let (levels, visual) = bidi_line.visual_runs(0..bidi_line.text.len());
        for run in visual {
            let direction = levels[run.start];
            self.push_parts(
                (run.start + offset)..(run.end + offset),
                direction,
                &mut parts,
            );
        }
        parts
    }

    fn push_parts(&mut self, run: Range<usize>, direction: Level, parts: &mut Vec<Part>) {
        let start = self
            .spans
            .partition_point(|(span, _)| span.end <= run.start);
        let end = self.spans.partition_point(|(span, _)| span.start < run.end);
        let index = parts.len();
        for group in self.spans[start..end].chunk_by(|a, b| a.1.script == b.1.script) {
            let spans = group.iter().map(|(span, format)| {
                (
                    &self.text[span.start.max(run.start)..span.end.min(run.end)],
                    *format,
                )
            });
            parts.push(self.buffer(group[0].1.script, direction, spans));
        }
        if direction.is_rtl() {
            parts[index..].reverse();
        }
    }

    fn paragraph(&mut self, range: Range<usize>, width: Option<f32>, canvas: &mut Canvas) {
        if range.is_empty() || width.is_some_and(|w| w <= 0.0) {
            canvas.line(Vec::new());
            return;
        }
        let text = &self.text[range.clone()];
        let bidi = ParagraphBidiInfo::new(text, None);
        let parts = self.parts(range.clone(), range.start, &bidi);
        let Some(limit) = width.filter(|&limit| advance(&parts) > limit) else {
            canvas.line(parts);
            return;
        };

        let mut line_start = range.start;
        let mut end = line_start;
        let mut used = 0.0;
        for (offset, _) in linebreaks(text) {
            let next = range.start + offset;
            let visible = trim_end(self.text, end..next);
            // The line can fit without its trailing spaces, which are only
            // charged when deciding whether the next word fits on this line.
            let word = advance(&self.parts(visible.clone(), range.start, &bidi));
            if end > line_start && used + word > limit {
                self.wrapped_line(line_start..end, range.start, &bidi, limit, canvas);
                line_start = end;
                used = 0.0;
            }
            used += if word <= limit {
                word + advance(&self.parts(visible.end..next, range.start, &bidi))
            } else {
                // The entire unbreakable token is too wide; fall back to
                // grapheme boundaries, never to raw bytes or script boundaries.
                self.wrapped_line(end..next, range.start, &bidi, limit, canvas);
                line_start = next;
                0.0
            };
            end = next;
        }
        if end > line_start {
            self.wrapped_line(line_start..end, range.start, &bidi, limit, canvas);
        }
    }

    fn wrapped_line(
        &mut self,
        range: Range<usize>,
        paragraph_start: usize,
        bidi: &ParagraphBidiInfo<'_>,
        width: f32,
        canvas: &mut Canvas,
    ) {
        let range = trim_end(self.text, range);
        let parts = self.parts(range.clone(), paragraph_start, bidi);
        if advance(&parts) <= width {
            canvas.line(parts);
            return;
        }
        // Reuse the exact measured parts on emergency lines, so even a single
        // cluster wider than the viewport always advances and is clipped.
        let mut line = Vec::new();
        let mut used = 0.0;
        for (offset, glyph) in self.text[range.clone()].grapheme_indices(true) {
            let start = range.start + offset;
            let parts = self.parts(start..start + glyph.len(), paragraph_start, bidi);
            let advance = advance(&parts);
            if !line.is_empty() && used + advance > width {
                canvas.line(visual_parts(std::mem::take(&mut line)));
                used = 0.0;
            }
            let level = bidi.levels[start - paragraph_start];
            line.push((level, parts));
            used += advance;
        }
        canvas.line(visual_parts(line));
    }
}

fn visual_parts(mut clusters: Vec<(Level, Vec<Part>)>) -> Vec<Part> {
    let levels: Vec<_> = clusters.iter().map(|(level, _)| *level).collect();
    let order = unicode_bidi::BidiInfo::reorder_visual(&levels);
    order
        .into_iter()
        .flat_map(|i| std::mem::take(&mut clusters[i].1))
        .collect()
}

fn trim_end(text: &str, range: Range<usize>) -> Range<usize> {
    range.start..range.start + text[range].trim_end_matches([' ', '\t']).len()
}

fn advance(parts: &[Part]) -> f32 {
    parts.iter().map(|part| part.width).sum()
}

#[derive(Default)]
struct Canvas {
    base: f32,
    line_height: f32,
    width: f32,
    height: f32,
    first_baseline: Option<f32>,
    draws: Draws,
}

impl Canvas {
    fn line(&mut self, parts: Vec<Part>) {
        let ascent = parts.iter().map(|p| p.ascent).fold(self.base, f32::max);
        let descent = parts
            .iter()
            .map(|p| p.descent)
            .fold(self.line_height - self.base, f32::max);
        let baseline = self.height + ascent;
        self.first_baseline.get_or_insert(baseline);
        let mut x = 0.0;
        for part in parts {
            let offset = PxPosition::from_f32_xy(x, baseline - part.rise - part.baseline);
            self.draws.push((Arc::new(part.buffer), offset));
            x += part.width;
        }
        self.width = self.width.max(x);
        self.height += ascent + descent;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emergency_wrap_keeps_combining_marks_with_their_grapheme() {
        let runs: Runs = [
            ("A\u{0301}".into(), Format::default()),
            (
                "H".into(),
                Format {
                    script: Script::default().superscript(),
                    ..Format::default()
                },
            ),
        ]
        .into();
        let (_, _, _, draws) = shape(
            &runs,
            &mut MarkdownFontEngine::new(),
            &BaseAttrs::default(),
            16.0,
            24.0,
            Some(1.0),
        );
        assert_eq!(draws.len(), 2);
        assert_eq!(draws[0].0.text(), "A\u{0301}");
        assert!(draws[1].1.y > draws[0].1.y);
    }

    #[test]
    fn script_spans_follow_visual_order_in_rtl_text() {
        let runs: Runs = [
            ("אב".into(), Format::default()),
            (
                "ג".into(),
                Format {
                    script: Script::default().subscript(),
                    ..Format::default()
                },
            ),
            ("דה".into(), Format::default()),
        ]
        .into();
        let (_, _, _, draws) = shape(
            &runs,
            &mut MarkdownFontEngine::new(),
            &BaseAttrs::default(),
            16.0,
            24.0,
            None,
        );
        assert_eq!(
            draws
                .iter()
                .map(|(buffer, _)| buffer.text())
                .collect::<Vec<_>>(),
            ["דה", "ג", "אב"]
        );
    }

    #[test]
    fn bidi_shapes_arabic_hebrew_latin_numbers_punctuation_and_isolates_without_loss() {
        let source = "אבג (ABC 123) \u{2068}مرحبا، 45\u{2069} סוף";
        let runs: Runs = [(source.into(), Format::default())].into();
        let (_, _, _, draws) = shape(
            &runs,
            &mut MarkdownFontEngine::new(),
            &BaseAttrs::default(),
            16.0,
            24.0,
            Some(420.0),
        );
        assert!(!draws.is_empty());
        let rendered: String = draws
            .iter()
            .map(|(buffer, _)| buffer.text().to_owned())
            .collect();
        for token in ["אבג", "ABC", "123", "مرحبا", "45", "סוף"] {
            assert!(
                rendered.contains(token),
                "lost bidi token {token:?} in {rendered:?}"
            );
        }
        assert!(
            draws
                .iter()
                .all(|(_, position)| position.x.is_finite() && position.y.is_finite())
        );
    }

    #[test]
    fn bidi_emergency_wrap_preserves_punctuation_and_isolate_tokens() {
        let source = "אבג (ABC [123]) \u{2068}مرحبا (45)\u{2069} סוף";
        let runs: Runs = [(source.into(), Format::default())].into();
        let (_, height, _, draws) = shape(
            &runs,
            &mut MarkdownFontEngine::new(),
            &BaseAttrs::default(),
            16.0,
            24.0,
            Some(92.0),
        );
        assert!(height >= 48.0, "fixture must exercise wrapped bidi text");
        assert!(
            draws.len() >= 2,
            "wrapped bidi text should use multiple buffers"
        );
        let rendered: String = draws
            .iter()
            .map(|(buffer, _)| buffer.text().to_owned())
            .collect();
        for token in [
            "אבג",
            "ABC",
            "123",
            "مرحبا",
            "45",
            "סוף",
            "(",
            ")",
            "[",
            "]",
        ] {
            assert!(
                rendered.contains(token),
                "lost bidi or punctuation token {token:?} in {rendered:?}"
            );
        }
    }
}
