use std::{ops::Range, sync::Arc};

use crate::{
    Document,
    highlight::{Budget, Span},
};
use pulldown_cmark::{CodeBlockKind, Event, Tag};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Formula {
    pub source: String,
    pub display: bool,
    pub vector: Option<Vector>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Vector {
    pub svg: Arc<[u8]>,
    pub width: f32,
    pub height: f32,
    /// Baseline as a fraction of the SVG viewport height.
    pub baseline: f32,
    pub speech: String,
}

impl Formula {
    fn new(source: String, display: bool) -> Self {
        let vector = typeset(&source, display);
        Self {
            source,
            display,
            vector,
        }
    }

    pub fn literal(&self) -> String {
        let fence = if self.display { "$$" } else { "$" };
        format!("{fence}{}{fence}", self.source)
    }
}

fn typeset(source: &str, display: bool) -> Option<Vector> {
    if source.len() > 2048 {
        return None;
    }
    let options = mathra::Options {
        display,
        strict: true,
        ..Default::default()
    };
    let output = mathra::convert(source, &options).ok()?;
    let doc = roxmltree::Document::parse(&output.svg).ok()?;
    let root = doc.root_element();
    let dim = |name| {
        let value = root
            .attribute(name)?
            .strip_suffix("em")?
            .parse::<f32>()
            .ok()?;
        (value.is_finite() && value > 0.0).then_some(value)
    };
    let (width, height) = (dim("width")?, dim("height")?);
    // Use a unitless viewport; native SVG has no surrounding text context from
    // which to resolve em. The component supplies the actual size and tint.
    let view_box = root.attribute("viewBox")?;
    // Mathra emits its TeX baseline at SVG y = 0, even when ink expands the viewBox.
    let mut view = view_box.split_ascii_whitespace();
    let top = view.nth(1)?.parse::<f32>().ok()?;
    let span = view.nth(1)?.parse::<f32>().ok()?;
    let baseline = -top / span;
    if !top.is_finite() || !span.is_finite() || span <= 0.0 || !baseline.is_finite() {
        return None;
    }
    let mut svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{}" height="{}" viewBox="{view_box}">"#,
        width * 16.0,
        height * 16.0,
    );
    // Keep the outlined drawing, not the exporter’s browser-only text layer or metadata.
    for node in root.children().filter(|node| node.is_element()) {
        if matches!(
            node.tag_name().name(),
            "defs" | "g" | "path" | "use" | "rect" | "line"
        ) {
            svg.push_str(&output.svg[node.range()]);
        }
    }
    svg.push_str("</svg>");
    Some(Vector {
        svg: svg.into_bytes().into(),
        width,
        height,
        baseline,
        speech: output.speech,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Node {
    Container(Tag<'static>, Arc<[Node]>),
    List {
        first: Option<u64>,
        loose: bool,
        items: Arc<[Node]>,
    },
    Item {
        checked: Option<bool>,
        body: Arc<[Node]>,
    },
    Text(String),
    Code(String),
    CodeBlock {
        source: Arc<str>,
        language: String,
        spans: Arc<[Span]>,
    },
    Math(Formula),
    HardBreak,
    Rule,
    FootnoteReference(String),
    Footnote {
        name: String,
        body: Arc<[Node]>,
    },
}

struct Frame {
    tag: Tag<'static>,
    parent: Vec<Node>,
    spacing: ListEvidence,
    checked: Option<bool>,
}

#[derive(Default)]
struct ListEvidence {
    paragraph: bool,
    direct_inline: bool,
    separated: bool,
    last_end: Option<usize>,
}

impl ListEvidence {
    fn observe(&mut self, source: &str, range: Range<usize>, quote_depth: usize) {
        if !self.separated
            && let Some(end) = self.last_end
        {
            self.separated = blank_between(source, end, range.start, quote_depth);
        }
        self.last_end = Some(range.end);
    }
}

fn inline_tag(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::Emphasis
            | Tag::Strong
            | Tag::Strikethrough
            | Tag::Superscript
            | Tag::Subscript
            | Tag::Link { .. }
            | Tag::Image { .. }
    )
}

// Check only complete lines between sibling blocks, not blank lines inside a
// fenced block or a quoted child. Ignore enclosing quote markers, not markers
// belonging to a deeper quote.
fn blank_between(source: &str, end: usize, start: usize, quote_depth: usize) -> bool {
    let Some(gap) = source.get(end..start) else {
        return false;
    };
    let mut offset = end;
    // split_inclusive splits CRLF twice. Track the source offsets to skip LF.
    for line in gap.split_inclusive(['\r', '\n']) {
        let at = offset;
        offset += line.len();
        if (at == end && end != 0 && !matches!(source.as_bytes()[end - 1], b'\r' | b'\n'))
            || (line == "\n" && at != 0 && source.as_bytes()[at - 1] == b'\r')
            || !line.ends_with(['\r', '\n'])
        {
            continue;
        }
        let mut line = line.trim_matches([' ', '\t', '\r', '\n']);
        for _ in 0..quote_depth {
            let Some(rest) = line.strip_prefix('>') else {
                break;
            };
            line = rest.trim_start_matches([' ', '\t']);
        }
        if line.is_empty() {
            return true;
        }
    }
    false
}

pub(crate) fn parse(document: &Document) -> Arc<[Node]> {
    let mut nodes = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut quote_depth = 0;
    let mut highlight = Budget::default();
    for (event, range) in document.events() {
        if !matches!(event, Event::Start(_) | Event::End(_) | Event::Rule)
            && let Some(frame) = stack
                .last_mut()
                .filter(|frame| matches!(frame.tag, Tag::Item))
        {
            frame.spacing.direct_inline = true;
            frame.spacing.last_end = Some(range.end);
        }
        let node = match event {
            Event::Start(tag) => {
                // Avoid mounting arbitrarily deep model-generated component trees.
                if stack.len() == 48 {
                    return Arc::from([]);
                }
                quote_depth += usize::from(matches!(tag, Tag::BlockQuote(_)));
                stack.push(Frame {
                    tag: tag.into_static(),
                    parent: std::mem::take(&mut nodes),
                    spacing: ListEvidence::default(),
                    checked: None,
                });
                continue;
            }
            Event::End(_) => {
                let Frame {
                    tag,
                    parent,
                    spacing,
                    checked,
                } = stack.pop().expect("balanced CommonMark events");
                quote_depth -= usize::from(matches!(tag, Tag::BlockQuote(_)));
                let children = std::mem::replace(&mut nodes, parent);
                let tail = if matches!(tag, Tag::List(_) | Tag::Item) {
                    spacing.last_end.unwrap_or_else(|| {
                        // A completely empty item still occupies its marker line.
                        range.start
                            + document.source()[range.clone()]
                                .find(['\r', '\n'])
                                .unwrap_or(range.len())
                    })
                } else {
                    range.end
                };
                if let Some(frame) = stack.last_mut() {
                    if matches!(frame.tag, Tag::List(_)) && matches!(tag, Tag::Item) {
                        frame
                            .spacing
                            .observe(document.source(), range.start..tail, quote_depth);
                        frame.spacing.paragraph |= spacing.paragraph;
                        frame.spacing.direct_inline |= spacing.direct_inline;
                        frame.spacing.separated |= spacing.separated;
                    } else if matches!(frame.tag, Tag::Item) {
                        frame
                            .spacing
                            .observe(document.source(), range.start..tail, quote_depth);
                        frame.spacing.paragraph |= matches!(tag, Tag::Paragraph);
                        frame.spacing.direct_inline |= inline_tag(&tag);
                    }
                }
                if let Tag::FootnoteDefinition(name) = tag {
                    Node::Footnote {
                        name: name.into_string(),
                        body: children.into(),
                    }
                } else if let Tag::List(first) = tag {
                    Node::List {
                        first,
                        // Pulldown elides direct paragraphs only in tight lists.
                        // Source gaps are needed only when the list has no such text.
                        loose: spacing.paragraph || (!spacing.direct_inline && spacing.separated),
                        items: children.into(),
                    }
                } else if matches!(tag, Tag::Item) {
                    Node::Item {
                        checked,
                        body: children.into(),
                    }
                } else if let Tag::CodeBlock(kind) = tag {
                    let language = match kind {
                        CodeBlockKind::Fenced(info) => {
                            info.split_whitespace().next().unwrap_or("text").to_owned()
                        }
                        CodeBlockKind::Indented => "text".to_owned(),
                    };
                    let source = plain(&children);
                    let spans = highlight.highlight(&source, &language).into();
                    Node::CodeBlock {
                        source: source.into(),
                        language,
                        spans,
                    }
                } else {
                    Node::Container(tag, children.into())
                }
            }
            Event::Text(s) => Node::Text(s.into_string()),
            Event::Code(s) => Node::Code(s.into_string()),
            Event::Html(_) | Event::InlineHtml(_) => continue,
            Event::InlineMath(s) => Node::Math(Formula::new(s.into_string(), false)),
            Event::DisplayMath(s) => Node::Math(Formula::new(s.into_string(), true)),
            Event::SoftBreak => Node::Text(" ".into()),
            Event::HardBreak => Node::HardBreak,
            Event::Rule => {
                if let Some(frame) = stack
                    .last_mut()
                    .filter(|frame| matches!(frame.tag, Tag::Item))
                {
                    frame.spacing.observe(document.source(), range, quote_depth);
                }
                nodes.push(Node::Rule);
                continue;
            }
            Event::TaskListMarker(checked) => {
                if let Some(item) = stack
                    .iter_mut()
                    .rev()
                    .find(|frame| matches!(frame.tag, Tag::Item))
                {
                    item.checked = Some(checked);
                }
                continue;
            }
            Event::FootnoteReference(s) => Node::FootnoteReference(s.into_string()),
        };
        nodes.push(node);
    }
    nodes.into()
}

impl Node {
    pub(crate) fn is_inline(&self) -> bool {
        match self {
            Self::Container(tag, _) => inline_tag(tag),
            Self::Rule
            | Self::List { .. }
            | Self::Item { .. }
            | Self::Footnote { .. }
            | Self::CodeBlock { .. } => false,
            Self::Math(formula) => !formula.display,
            _ => true,
        }
    }

    fn append_text(&self, output: &mut String) {
        match self {
            Self::Container(_, children)
            | Self::Item { body: children, .. }
            | Self::List {
                items: children, ..
            } => children.iter().for_each(|node| node.append_text(output)),
            Self::Text(s) | Self::Code(s) => output.push_str(s),
            Self::CodeBlock { source, .. } => output.push_str(source),
            Self::Math(formula) => output.push_str(&formula.literal()),
            Self::HardBreak => output.push('\n'),
            Self::FootnoteReference(name) => {
                output.push('[');
                output.push_str(name);
                output.push(']');
            }
            Self::Footnote { name, body } => {
                output.push_str(name);
                output.push(':');
                body.iter().for_each(|node| node.append_text(output));
            }
            Self::Rule => {}
        }
    }
}

pub(crate) fn plain(nodes: &[Node]) -> String {
    let mut result = String::new();
    nodes.iter().for_each(|node| node.append_text(&mut result));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_spacing_follows_direct_paragraphs_and_not_nested_blank_lines() {
        fn spacing(nodes: &[Node], actual: &mut Vec<bool>) {
            for node in nodes {
                match node {
                    Node::List { loose, items, .. } => {
                        actual.push(*loose);
                        spacing(items, actual);
                    }
                    Node::Container(_, children) | Node::Item { body: children, .. } => {
                        spacing(children, actual)
                    }
                    _ => {}
                }
            }
        }
        for (source, expected) in [
            ("1. First\n2. Second\n", &([false])[..]),
            ("1. First\n\n   Second paragraph\n2. Next\n", &[true]),
            ("- Outer\n  - First\n\n  - Second\n- Done\n", &[false, true]),
            ("- Outer\n  - First\n  - Second\n\n- Done\n", &[true, false]),
            ("- > A\n  >\n  > B\n- > C\n", &[false]),
            ("- > A\n\n- > B\n", &[true]),
            ("- > A\n\nAfter the list.\n", &[false]),
            ("> - # A\r\n>\r\n> - # B\r\n", &[true]),
            ("- # A\n\n  > B\n", &[true]),
            ("- # A\n  ```\n  a\n\n  ```\n- # B\n", &[false]),
            ("-\n-\n", &[false]),
            ("-\n\n-\n", &[true]),
        ] {
            let mut actual = Vec::new();
            spacing(&parse(&Document::commonmark(source)), &mut actual);
            assert_eq!(actual, expected, "{source:?}");
        }
    }

    #[test]
    fn keeps_commonmark_structure_and_does_not_typeset_code() {
        let document = Document::commonmark(
            "# **Heading**\n\n> 3. [`$literal$`][ref]\n\n[ref]: https://example.com\n\n---",
        );
        let nodes = parse(&document);
        assert!(
            matches!(&nodes[0], Node::Container(Tag::Heading { .. }, children)
            if matches!(children.as_ref(), [Node::Container(Tag::Strong, _)]))
        );
        assert!(
            matches!(&nodes[1], Node::Container(Tag::BlockQuote(_), children)
            if matches!(children.as_ref(), [Node::List { first: Some(3), loose: false, .. }]))
        );
        assert!(matches!(&nodes[2], Node::Rule));
        assert_eq!(plain(&nodes[1..2]), "$literal$");
    }

    #[test]
    fn ast_omits_html_and_does_not_project_it_to_native_nodes() {
        let document =
            Document::commonmark("a <em>b</em> `<em>`\n\n> <div>hidden block</div>\n\n# After\n");
        let nodes = parse(&document);
        assert!(matches!(nodes.as_ref(), [
            Node::Container(Tag::Paragraph, paragraph),
            Node::Container(Tag::BlockQuote(_), quote),
            Node::Container(Tag::Heading { .. }, heading),
        ] if plain(paragraph) == "a b <em>" && quote.is_empty() && plain(heading) == "After"));
    }

    #[test]
    fn latex_emits_vector_paths_and_accessible_speech() {
        for (source, display) in [(r"\frac{1}{2}", false), (r"\sum_{i=1}^{n} i", true)] {
            let vector = typeset(source, display).expect("valid math");
            let xml = std::str::from_utf8(&vector.svg).unwrap();
            let doc = roxmltree::Document::parse(xml).unwrap();
            assert!(doc.descendants().any(|n| n.has_tag_name("path")));
            assert!(!doc.descendants().any(|n| n.has_tag_name("text")));
            assert!(vector.width > 0.0 && vector.height > 0.0 && !vector.speech.is_empty());
        }
    }

    #[test]
    fn unresolved_math_keeps_its_literal_source() {
        let formula = Formula::new(r"\noSuchCommand{a}".into(), false);
        assert!(formula.vector.is_none());
        assert_eq!(formula.literal(), r"$\noSuchCommand{a}$");
    }
}
