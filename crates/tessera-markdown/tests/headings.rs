#![cfg(all(feature = "headless", not(target_family = "wasm")))]

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use tessera_components::{ComponentsPackage, md3::theme::material_theme};
use tessera_markdown::{Document, MarkdownModule, markdown_document};
use tessera_ui::{
    EntryPoint,
    accesskit::{Action, Role},
    headless::HeadlessConfig,
    tessera,
};

const SOURCE: &str = r#"# ATX one

## ATX **two**

### ATX [three](https://example.org/)

#### ATX four

##### ATX five

###### ATX six

Setext one
==========

Setext *two*
------------

<section>
<h1>HTML one</h1>
<h2><em>HTML two</em></h2>
<h3>HTML three</h3>
<h4>HTML four</h4>
<h5>HTML five</h5>
<h6 id="html-six">HTML six</h6>
</section>

Ordinary paragraph.
"#;

#[tessera]
fn fixture() {
    material_theme().child(|| {
        markdown_document(Document::commonmark(SOURCE))
            .scrollable(true)
            .on_link(|_: String| {});
    });
}

#[test]
#[ignore = "requires a headless GPU adapter"]
fn publishes_heading_levels_to_accesskit() {
    let mut renderer = EntryPoint::new(|| {
        fixture();
    })
    .package(ComponentsPackage)
    .module(MarkdownModule)
    .into_headless(HeadlessConfig {
        width: 345,
        height: 720,
        ..Default::default()
    })
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let tree = loop {
        renderer.render_frames(2);
        let tree = renderer
            .accessibility_snapshot()
            .expect("accessibility tree");
        if tree
            .nodes
            .iter()
            .any(|(_, node)| node.label() == Some("Ordinary paragraph."))
        {
            break tree;
        }
        assert!(Instant::now() < deadline, "Markdown never mounted");
        std::thread::sleep(Duration::from_millis(4));
    };

    let headings: Vec<_> = tree
        .nodes
        .iter()
        .filter(|(_, node)| node.role() == Role::Heading)
        .collect();
    let expected = BTreeMap::from([
        ("ATX one", 1),
        ("ATX two", 2),
        ("ATX three", 3),
        ("ATX four", 4),
        ("ATX five", 5),
        ("ATX six", 6),
        ("Setext one", 1),
        ("Setext two", 2),
    ]);
    assert_eq!(headings.len(), expected.len());
    let actual: BTreeMap<_, _> = headings
        .iter()
        .map(|(_, node)| {
            (
                node.label().expect("heading label"),
                node.level().expect("heading level"),
            )
        })
        .collect();
    assert_eq!(actual, expected);

    let link = tree
        .nodes
        .iter()
        .find(|(_, node)| node.role() == Role::Link)
        .unwrap();
    let (_, heading) = headings
        .iter()
        .copied()
        .find(|(_, node)| node.label() == Some("ATX three"))
        .unwrap();
    assert_eq!(link.1.label(), Some("three"));
    assert!(link.1.supports_action(Action::Click));
    assert!(heading.children().contains(&link.0));
    assert!(
        tree.nodes
            .iter()
            .all(|(_, node)| node.role() == Role::Heading || node.level().is_none())
    );
    println!(
        "345px native AccessKit tree: ATX H1-H6, Setext H1-H2, no HTML headings; heading link retained its Click action"
    );
}
