use tessera_markdown::{Document, MarkdownEvent, MarkdownTag};

#[test]
fn document_exposes_no_html_events_but_preserves_literal_code_and_source() {
    let source = "Text <i>here</i> and `<i>`.\n\n<div>hidden</div>\n\n## Follow-up\n";
    let document = Document::commonmark(source);
    let events: Vec<_> = document.events().collect();
    assert_eq!(document.source(), source);
    assert!(events.iter().all(|(event, range)| {
        !matches!(
            event,
            MarkdownEvent::Html(_)
                | MarkdownEvent::InlineHtml(_)
                | MarkdownEvent::Start(MarkdownTag::HtmlBlock)
        ) && *event != MarkdownEvent::End(MarkdownTag::HtmlBlock.to_end())
            && !source[range.clone()].contains("hidden")
    }));
    assert!(
        events
            .iter()
            .any(|(e, _)| matches!(e, MarkdownEvent::Code(code) if code.as_ref() == "<i>"))
    );
}
