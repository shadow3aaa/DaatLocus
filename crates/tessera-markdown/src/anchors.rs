use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use pulldown_cmark::Tag;
use tessera_components::{
    boxed::boxed,
    md3::{modifier::ModifierExt as _, scrollable::ScrollableController},
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_ui::{
    LocalToWindow, Modifier, PxPosition, RenderSlot, State, modifier::FocusModifierExt as _,
    provide_context, remember, tessera,
};

use crate::{
    document::{Node, plain},
    links::{HeadingIds, fragment},
};

fn visit(nodes: &mut [Node], f: &mut impl FnMut(&mut Node)) {
    for node in nodes {
        f(node);
        match node {
            Node::Container(Tag::Image { .. }, _) => {}
            Node::Container(_, children)
            | Node::List {
                items: children, ..
            } => visit(Arc::make_mut(children), f),
            Node::Footnote { body, .. } | Node::Item { body, .. } => visit(Arc::make_mut(body), f),
            _ => {}
        }
    }
}

pub(crate) fn assign(nodes: &mut Arc<[Node]>) -> HashSet<String> {
    let mut ids = HeadingIds::default();
    let nodes = Arc::make_mut(nodes);
    visit(nodes, &mut |node| {
        if let Node::Footnote { name, .. } | Node::FootnoteReference(name) = node {
            ids.used.insert(format!("fnref-{name}"));
        }
        if let Node::Footnote { name, .. } = node {
            ids.used.insert(format!("fn-{name}"));
        }
        if let Node::Container(Tag::Heading { id: Some(id), .. }, _) = node
            && !ids.used.insert(id.to_string())
        {
            *id = "".into();
        }
    });
    visit(nodes, &mut |node| {
        if let Node::Container(Tag::Heading { id, .. }, body) = node
            && id.is_none()
        {
            *id = ids.generate(plain(body).chars()).map(Into::into);
        }
    });
    ids.used
}

#[derive(Default)]
struct Geometry {
    content: Option<LocalToWindow>,
    targets: HashMap<String, PxPosition>,
}

#[derive(Clone)]
struct GeometryHandle(Arc<Mutex<Geometry>>);

impl PartialEq for GeometryHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::ops::Deref for GeometryHandle {
    type Target = Mutex<Geometry>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Clone)]
pub(crate) struct AnchorViewport {
    ids: Arc<HashSet<String>>,
    scroll: State<ScrollableController>,
    geometry: GeometryHandle,
}

impl PartialEq for AnchorViewport {
    fn eq(&self, other: &Self) -> bool {
        self.geometry == other.geometry && self.ids == other.ids && self.scroll == other.scroll
    }
}

#[tessera]
pub(crate) fn anchor_viewport(ids: Arc<HashSet<String>>, child: RenderSlot) {
    let scroll = remember(ScrollableController::new);
    let geometry = GeometryHandle(remember(|| Arc::new(Mutex::new(Geometry::default()))).get());
    let scope = AnchorViewport {
        ids,
        scroll,
        geometry: geometry.clone(),
    };
    boxed()
        .modifier(Modifier::new().fill_max_size().vertical_scroll(scroll))
        .children(move || {
            boxed()
                .modifier(Modifier::new().fill_max_width().on_local_to_window({
                    let geometry = geometry.clone();
                    move |transform| geometry.lock().unwrap().content = Some(transform)
                }))
                .children({
                    let scope = scope.clone();
                    move || provide_context(scope.clone(), || child.render())
                });
        });
}

pub(crate) fn marker(modifier: Modifier, id: &str, scope: Option<&AnchorViewport>) -> Modifier {
    if id.is_empty() {
        return modifier;
    }
    let Some(scope) = scope else {
        return modifier;
    };
    let geometry = scope.geometry.clone();
    let id = id.to_owned();
    modifier.on_local_to_window(move |transform: LocalToWindow| {
        geometry
            .lock()
            .unwrap()
            .targets
            .insert(id.clone(), transform.translation());
    })
}

pub(crate) fn local_action(
    url: &str,
    scope: Option<&AnchorViewport>,
) -> Option<impl Fn() + Send + Sync + 'static> {
    let id = fragment(url)?;
    let scope = scope?.clone();
    if !id.is_empty() && !scope.ids.contains(&id) {
        return None;
    }
    Some(move || {
        let y = if id.is_empty() {
            0.0
        } else {
            let geometry = scope.geometry.lock().unwrap();
            let (Some(content), Some(target)) = (geometry.content, geometry.targets.get(&id))
            else {
                return;
            };
            // Remove the content transform (including any existing scroll),
            // leaving the target's offset from the unscrolled content origin.
            -content.inverse_point(*target).y
        };
        scope
            .scroll
            .with_mut(|scroll| scroll.set_scroll_position(PxPosition::from_f32_xy(0.0, y)));
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Document, MarkdownOptions, document::parse};

    #[test]
    fn explicit_ids_take_precedence_over_generated_ids_and_duplicates() {
        let doc = Document::with_options(
            concat!(
                "# Results\n\n## Results\n\n",
                "## Explicit {#results}\n\n",
                "## Duplicate {#results}\n",
            ),
            MarkdownOptions::ENABLE_HEADING_ATTRIBUTES,
        );
        let mut nodes = parse(&doc);
        let ids = assign(&mut nodes);
        assert_eq!(
            ids,
            ["results", "results-1", "results-2"]
                .map(str::to_owned)
                .into_iter()
                .collect()
        );
        let mut mapped = Vec::new();
        visit(Arc::make_mut(&mut nodes), &mut |node| {
            if let Node::Container(Tag::Heading { id: Some(id), .. }, body) = node {
                mapped.push((plain(body), id.to_string()));
            }
        });
        assert_eq!(
            mapped,
            [
                ("Results", "results-1"),
                ("Results", "results-2"),
                ("Explicit", "results"),
                ("Duplicate", "")
            ]
            .map(|(label, id)| (label.to_owned(), id.to_owned()))
        );
    }
}
