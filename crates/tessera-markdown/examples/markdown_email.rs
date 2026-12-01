//! Offscreen pointer and keyboard acceptance for native email autolinks.
#[cfg(not(target_family = "wasm"))]
mod acceptance {
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use tessera_components::{ComponentsPackage, column::column, md3::theme::material_theme};
    use tessera_foundation::modifier::ModifierExt as _;
    use tessera_markdown::{Document, MarkdownModule, markdown_document};
    use tessera_ui::{
        Dp, EntryPoint, MOUSE_POINTER_ID, Modifier, PressKeyEventType, PxPosition,
        accesskit::{Action, Role, TreeUpdate},
        headless::{HeadlessConfig, HeadlessRenderer},
        tessera,
        winit::keyboard::NamedKey,
    };

    const KEYBOARD: &str = "keys+tag@example.org";
    const POINTER: &str = "mouse?note%0A#key&x@example.org";
    const DISABLED: &str = "quiet@example.org";
    const EXPLICIT: &str = "Explicit mail link";
    const RAW: &str = "Raw HTML mail link";

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<String>>>);

    impl PartialEq for Recorder {
        fn eq(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.0, &other.0)
        }
    }

    #[tessera]
    fn fixture(received: Recorder) {
        material_theme().child(move || {
            let received = received.clone();
            column()
                .modifier(Modifier::new().padding_all(Dp(16.0)))
                .children(move || {
                    markdown_document(Document::commonmark(concat!(
                        "<keys+tag@example.org>\n\n",
                        "<mouse?note%0A#key&x@example.org>\n\n",
                        "[Explicit mail link](mailto:other@example.org?subject=Test)\n\n",
                        "<a href='mailto:html@example.org'>Raw HTML mail link</a>\n",
                    )))
                    .on_link(|uri| panic!("unexpected HTTP(S) callback: {uri}"))
                    .on_email_link({
                        let received = received.clone();
                        move |uri| received.0.lock().unwrap().push(uri)
                    });
                    markdown_document(Document::commonmark("<quiet@example.org>"))
                        .on_link(|uri| panic!("unconfigured email was routed: {uri}"));
                });
        });
    }

    fn center(renderer: &HeadlessRenderer, label: &str) -> PxPosition {
        fn bounds<'a>(node: &'a serde_json::Value, label: &str) -> Option<&'a serde_json::Value> {
            if node["accessibility"]["label"] == label && !node["bounds"].is_null() {
                return Some(&node["bounds"]);
            }
            node["children"]
                .as_array()?
                .iter()
                .find_map(|child| bounds(child, label))
        }
        let tree = renderer.snapshot();
        let b = bounds(&tree["root"], label).unwrap_or_else(|| panic!("missing label {label}"));
        let n = |key: &str| b[key].as_f64().unwrap() as f32;
        assert!(n("width") > 0.0 && n("height") > 0.0, "{b}");
        PxPosition::from_f32_xy(n("x") + n("width") / 2.0, n("y") + n("height") / 2.0)
    }

    fn click(renderer: &mut HeadlessRenderer, label: &str) {
        let point = center(renderer, label);
        renderer.pointer_move(MOUSE_POINTER_ID, point);
        renderer.render_frames(2);
        renderer.pointer_press(MOUSE_POINTER_ID, point, PressKeyEventType::Left);
        renderer.render_frames(2);
        renderer.pointer_release(MOUSE_POINTER_ID, point, PressKeyEventType::Left);
        renderer.render_frames(2);
    }

    fn tree(renderer: &HeadlessRenderer) -> TreeUpdate {
        renderer
            .accessibility_snapshot()
            .expect("accessibility tree")
    }

    pub fn run() {
        let received = Recorder::default();
        let mut renderer = EntryPoint::new({
            let received = received.clone();
            move || fixture(received.clone())
        })
        .package(ComponentsPackage)
        .module(MarkdownModule)
        .into_headless(HeadlessConfig {
            width: 345,
            height: 320,
            ..Default::default()
        })
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        let initial = loop {
            renderer.render_frames(2);
            let snapshot = tree(&renderer);
            if [KEYBOARD, POINTER, EXPLICIT, RAW, DISABLED]
                .into_iter()
                .all(|label| {
                    snapshot
                        .nodes
                        .iter()
                        .any(|(_, node)| node.label() == Some(label))
                })
            {
                break snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "links never rendered: {snapshot:?}\n{}",
                renderer.snapshot()
            );
            std::thread::sleep(Duration::from_millis(4));
        };
        let links: Vec<_> = initial
            .nodes
            .iter()
            .filter(|(_, node)| node.role() == Role::Link)
            .collect();
        assert_eq!(links.len(), 2);
        for (_, node) in &links {
            assert!(node.supports_action(Action::Click));
        }
        let key_id = links
            .iter()
            .find(|(_, n)| n.label() == Some(KEYBOARD))
            .unwrap()
            .0;
        assert!(received.0.lock().unwrap().is_empty());

        renderer.press_key(NamedKey::Tab);
        renderer.render_frames(2);
        assert_eq!(
            tree(&renderer).focus,
            key_id,
            "Tab did not focus the first autolink"
        );
        assert!(
            received.0.lock().unwrap().is_empty(),
            "Tab activated the link"
        );
        renderer.press_key(NamedKey::Enter);
        renderer.render_frames(2);
        assert_eq!(*received.0.lock().unwrap(), ["mailto:keys+tag@example.org"]);

        click(&mut renderer, POINTER);
        for label in [EXPLICIT, RAW, DISABLED] {
            click(&mut renderer, label);
        }
        let uris = received.0.lock().unwrap();
        assert_eq!(
            *uris,
            [
                "mailto:keys+tag@example.org",
                "mailto:mouse%3Fnote%250A%23key%26x@example.org"
            ]
        );
        println!(
            "345px native email: Tab+Enter -> {}; mouse -> {}; inline HTML retains text but creates no link",
            uris[0], uris[1]
        );
    }
}

fn main() {
    #[cfg(not(target_family = "wasm"))]
    acceptance::run();
}
