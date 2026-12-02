use crate::{
    appearance::{Appearance, chat_style},
    composer::composer,
    host::{conversation_updates, with_backend},
    res::I18N,
};
use dl_backend::{
    Actor, Backend, Body, ForkPoint, FrontendSettings, MessageEditMode, TerminalOutput,
    TerminalStatus,
};
use std::sync::Arc;
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    column::column,
    md3::{
        icon::icon,
        icon_button::{IconButtonSize, icon_button},
        lazy_list::{LazyListController, lazy_column},
        material_icons::{filled, outlined},
        menus::{MenuController, MenuPlacement, menu_anchor, menu_item},
        split_buttons::{
            SplitButtonSize, split_button_layout, split_leading_button, split_trailing_button,
        },
        surface::surface,
        text::text,
        text_field::{TextFieldDefaults, TextFieldLineLimit, text_field},
        text_input::TextInputController,
        theme::MaterialTheme,
    },
    painter::Painter,
    row::row,
    spacer::spacer,
};
use tessera_foundation::{
    modifier::{ModifierExt as _, SemanticsArgs},
    shape_def::Shape,
};
use tessera_ui::modifier::FocusModifierExt as _;
use tessera_ui::{
    AxisConstraint, Callback, CallbackWith, Color, Dp, LayoutCoordinates, Modifier, RenderSlot,
    State, accesskit::Role, launch_once, provide_context, remember, remember_with_key, tessera,
    use_context,
};

pub(crate) fn attachment_label(id: u64) -> String {
    I18N.format("message-attachment", [("id", id.to_string().into())])
}

type MessageKey = (u64, usize);
type Message = (MessageKey, Arc<Body>);
type CommitEdit = CallbackWith<(MessageKey, String, MessageEditMode), anyhow::Result<()>>;
const CONVERSATION_WIDTH: Dp = Dp(720.0);
// Leave room for the button's focus ring, which extends beyond its layout bounds.
const MESSAGE_ACTION_GAP: Dp = Dp(8.0);

#[tessera]
pub(crate) fn conversation_content(child: RenderSlot) {
    // Lazy lists align items within the measured content width, not the viewport.
    // Claim the full row width here and limit only the inner content.
    boxed()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(Dp(16.0), Dp::ZERO),
        )
        .alignment(Alignment::TopCenter)
        .children(move || {
            boxed()
                .modifier(Modifier::new().width(CONVERSATION_WIDTH))
                .children(move || child.render());
        });
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum RowKey {
    Owner(MessageKey),
    Core(u64, usize),
    Terminal(u64, u64),
}

#[derive(Clone)]
enum MessageRow {
    Owner(Message, bool),
    Core {
        request: u64,
        ordinal: usize,
        source: Arc<str>,
    },
}

impl MessageRow {
    fn key(&self) -> RowKey {
        match self {
            Self::Owner((id, _), _) => RowKey::Owner(*id),
            Self::Core {
                request, ordinal, ..
            } => RowKey::Core(*request, *ordinal),
        }
    }
}

fn conversation_rows(backend: &Backend, core: Actor) -> anyhow::Result<Arc<Vec<MessageRow>>> {
    let mut rows = Vec::new();
    let mut push_turn = |key, input, followups: Vec<Body>, answers: Vec<Body>, editable| {
        rows.extend(
            std::iter::once(input)
                .chain(followups)
                .enumerate()
                .map(|(n, body)| MessageRow::Owner(((key, n), Arc::new(body)), editable)),
        );
        rows.extend(
            answers
                .into_iter()
                .enumerate()
                .map(|(ordinal, body)| MessageRow::Core {
                    request: key,
                    ordinal,
                    source: body.text.into(),
                }),
        );
    };
    for turn in backend.inherited_turns(core)? {
        push_turn(turn.key, turn.input, turn.followups, turn.answers, false);
    }
    for (r, job, _) in backend.tasks(core) {
        if r.children.is_empty() {
            push_turn(r.key, job.body, job.inbox, job.answers, true);
        }
    }
    Ok(Arc::new(rows))
}

fn message_width() -> AxisConstraint {
    AxisConstraint::new(Dp::ZERO.into(), Some(Dp(540.0).into()))
}

struct Edit {
    key: MessageKey,
    focus_pending: bool,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct InlineEditor {
    active: State<Option<Edit>>,
    input: State<TextInputController>,
}

impl InlineEditor {
    fn active_key(self) -> Option<MessageKey> {
        self.active
            .with(|active| active.as_ref().map(|edit| edit.key))
    }

    fn begin(self, key: MessageKey, text: &str) {
        if self.active_key().is_some() {
            return;
        }
        self.input.with_mut(|input| input.set_text(text));
        self.active.set(Some(Edit {
            key,
            focus_pending: true,
            error: None,
        }));
    }

    fn cancel(self, key: MessageKey) {
        if self.active_key() == Some(key) {
            self.active.set(None);
        }
    }

    fn confirm(self, message: &Message, mode: MessageEditMode, commit: CommitEdit) {
        let (key, original) = message;
        if self.active_key() != Some(*key) {
            return;
        }
        let text = self.input.with(TextInputController::text);
        if !can_confirm(original, &text) {
            return;
        }
        match commit.call((*key, text, mode)) {
            Ok(()) => self.active.set(None),
            Err(error) => self.active.with_mut(|active| {
                if let Some(edit) = active {
                    edit.error = Some(format!("{error:#}"));
                }
            }),
        }
    }
}

fn can_confirm(original: &Body, text: &str) -> bool {
    text != original.text && (!text.trim().is_empty() || !original.attachments.is_empty())
}

#[tessera]
pub fn conversation(core: Actor, on_fork: Option<CallbackWith<ForkPoint>>) {
    let history = remember(|| {
        with_backend(|backend| conversation_rows(backend, core)).map_err(|e| e.to_string())
    });
    let terminal = remember(|| Arc::new(Vec::new()));
    let updates = remember(conversation_updates);
    launch_once(async move {
        let Some((backend, mut updates)) = updates.get() else {
            return;
        };
        let mut previous = None;
        loop {
            let revision = *updates.borrow_and_update();
            {
                let Some(backend) = backend.upgrade() else {
                    break;
                };
                let Ok(backend) = backend.lock() else { break };
                if previous.is_none_or(|old: crate::host::ConversationRevision| {
                    old.messages != revision.messages
                }) {
                    history.set(conversation_rows(&backend, core).map_err(|e| e.to_string()));
                }
                if previous.is_none_or(|old| {
                    old.terminal != revision.terminal || old.messages != revision.messages
                }) {
                    terminal.set_if_changed(Arc::new(backend.terminal_output(core)));
                }
            }
            previous = Some(revision);
            if updates.changed().await.is_err() {
                break;
            }
        }
    });
    let scroll = remember(LazyListController::new);
    let prefs = use_context::<Appearance>()
        .map_or_else(FrontendSettings::default, |a| a.get().settings.get());
    let style = chat_style(
        use_context::<MaterialTheme>()
            .unwrap()
            .get()
            .typography
            .body_large,
        prefs,
    );
    // Keep the editor outside the lazy rows so scrolling can't discard an edit.
    let editor = InlineEditor {
        active: remember(|| None),
        input: remember_with_key(prefs.chat_font_size_dp, || {
            TextInputController::new(style.font_size, style.line_height)
        }),
    };
    let accepted = CallbackWith::new(move |(key, body): (u64, Body)| {
        history.with_mut(|result| {
            if let Ok(rows) = result {
                let index = rows
                    .iter()
                    .position(|row| row.key() == RowKey::Owner((key, 0)))
                    .unwrap_or_else(|| {
                        Arc::make_mut(rows)
                            .push(MessageRow::Owner(((key, 0), Arc::new(body)), true));
                        rows.len() - 1
                    });
                scroll.with_mut(|s| s.scroll_to_item(index, Dp::ZERO));
            }
        });
    });
    let commit: CommitEdit = CallbackWith::new(move |((key, ordinal), text, mode)| {
        let (root, rows) = with_backend(|backend| {
            let root = backend.edit_message(core, key, ordinal, text, mode)?;
            Ok((root, conversation_rows(backend, core)?))
        })?;
        let replacement = if mode == MessageEditMode::EditAndRedo {
            rows.iter()
                .position(|row| row.key() == RowKey::Owner((root.key, ordinal)))
        } else {
            None
        };
        history.set(Ok(rows));
        if let Some(index) = replacement {
            scroll.with_mut(|list| list.scroll_to_item(index, Dp::ZERO));
        }
        Ok(())
    });
    column()
        .modifier(Modifier::new().fill_max_size())
        .children(move || {
            let list = lazy_column()
                .modifier(Modifier::new().weight(1.0).fill_max_width())
                .item_spacing(Dp(12.0))
                .controller(scroll);
            match history.get() {
                Ok(rows) => {
                    let keys = rows.clone();
                    list.items_with_key(
                        rows.len(),
                        move |i| keys[i].key(),
                        move |i| {
                            let row = rows[i].clone();
                            conversation_content(move || match &row {
                                MessageRow::Owner(message, editable) => {
                                    let (key, ordinal) = message.0;
                                    let message = user_message(message.clone(), editor, commit)
                                        .editable(*editable);
                                    if let Some(ask) = on_fork {
                                        message.on_fork(move || {
                                            ask.call(ForkPoint::Owner { key, ordinal })
                                        });
                                    }
                                }
                                MessageRow::Core {
                                    request,
                                    ordinal,
                                    source,
                                } => {
                                    let message = core_message(source.clone());
                                    if let Some(ask) = on_fork {
                                        let point = ForkPoint::Agent {
                                            key: *request,
                                            ordinal: *ordinal,
                                        };
                                        message.on_fork(move || ask.call(point));
                                    }
                                }
                            });
                        },
                    );
                }
                Err(reason) => {
                    list.item_with_key("error", move || {
                        let reason = reason.clone();
                        conversation_content(move || {
                            text(
                                I18N.format(
                                    "message-load-error",
                                    [("reason", reason.clone().into())],
                                ),
                            );
                        });
                    });
                }
            }
            let outputs = terminal.get();
            let keys = outputs.clone();
            list.items_with_key(
                outputs.len(),
                move |i| RowKey::Terminal(keys[i].generation, keys[i].serial),
                move |i| {
                    let outputs = outputs.clone();
                    conversation_content(move || {
                        terminal_row(outputs[i].clone());
                    });
                },
            );
            conversation_content(move || {
                composer(core, accepted);
            });
        });
}

#[tessera]
fn terminal_row(output: TerminalOutput) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let status = match output.status {
        TerminalStatus::Starting => I18N.text("terminal-starting"),
        TerminalStatus::Running => I18N.text("terminal-running"),
        TerminalStatus::Draining => I18N.text("terminal-draining"),
        TerminalStatus::Failed => I18N.text("terminal-failed"),
        TerminalStatus::Exited => match (output.exit_code, output.signal) {
            (Some(code), _) => {
                I18N.format("terminal-exit-code", [("code", code.to_string().into())])
            }
            (_, Some(signal)) => I18N.format(
                "terminal-exit-signal",
                [("signal", signal.to_string().into())],
            ),
            _ => I18N.text("terminal-exited"),
        },
    };
    let start = output
        .output
        .ceil_char_boundary(output.output.len().saturating_sub(8192));
    let omitted = output.omitted_bytes + start as u64;
    let body: String = output.output[start..]
        .chars()
        .filter_map(|c| match c {
            '\n' | '\t' => Some(c),
            '\r' => None,
            '\u{1b}' => Some('\u{241b}'),
            c if c.is_control() => Some('\u{fffd}'),
            c => Some(c),
        })
        .collect();
    column()
        .modifier(Modifier::new().padding_all(Dp(8.0)))
        .children(move || {
            text(I18N.format(
                "terminal-heading",
                [
                    ("serial", output.serial.to_string().into()),
                    ("status", status.clone().into()),
                ],
            ))
            .style(theme.typography.label_large);
            if omitted != 0 || output.output_incomplete {
                text(I18N.text("terminal-output-incomplete"))
                    .color(theme.color_scheme.on_surface_variant)
                    .style(theme.typography.body_small);
            }
            if let Some(error) = &output.error {
                text(error.clone())
                    .color(theme.color_scheme.error)
                    .style(theme.typography.body_small);
            }
            if !body.is_empty() {
                text(body.clone()).style(theme.typography.body_small);
            }
        });
}

#[tessera]
pub(crate) fn core_message(source: Arc<str>, on_fork: Option<Callback>) {
    let prefs = use_context::<Appearance>()
        .map_or_else(FrontendSettings::default, |a| a.get().settings.get());
    let mut theme = use_context::<MaterialTheme>().unwrap().get();
    let t = &mut theme.typography;
    for style in [
        &mut t.headline_small,
        &mut t.title_large,
        &mut t.title_medium,
        &mut t.title_small,
        &mut t.body_large,
        &mut t.body_medium,
        &mut t.body_small,
        &mut t.label_large,
        &mut t.label_medium,
        &mut t.label_small,
    ] {
        *style = chat_style(*style, prefs);
    }
    let mut modifier = Modifier::new()
        .fill_max_width()
        .padding_symmetric(Dp(12.0), Dp(8.0));
    if !prefs.show_agent_avatar {
        modifier = modifier.semantics(SemanticsArgs {
            role: Some(Role::Group),
            label: Some(I18N.text("message-core")),
            ..Default::default()
        });
    }
    column().modifier(modifier).children(move || {
        if prefs.show_agent_avatar {
            crate::ambient::agent_avatar();
            spacer().modifier(Modifier::new().height(Dp(8.0)));
        }
        provide_context(theme.clone(), || {
            tessera_markdown::markdown(source.clone())
                .wrap_code_blocks(prefs.wrap_code_blocks)
                .code_block_copy(tessera_markdown::CodeBlockCopy {
                    label: I18N.text("message-copy-code"),
                    on_copy: CallbackWith::new(|code: Arc<str>| {
                        tessera_platform::clipboard::set_text(&code)
                    }),
                });
        });
        spacer().modifier(Modifier::new().height(MESSAGE_ACTION_GAP));
        let source = source.clone();
        row().children(move || {
            let source = source.clone();
            message_action(outlined::CONTENT_COPY_SVG, I18N.text("message-copy"))
                .on_click(move || tessera_platform::clipboard::set_text(&source));
            if let Some(fork) = on_fork {
                message_action(outlined::FORK_RIGHT_SVG, I18N.text("message-fork"))
                    .on_click_optional(Some(fork));
            }
        });
    });
}

#[tessera]
fn message_action(
    #[prop(into)] painter: Painter,
    label: String,
    enabled: Option<bool>,
    on_click: Option<Callback>,
) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let enabled = enabled.unwrap_or(true);
    let color = if enabled {
        scheme.on_surface_variant
    } else {
        scheme.on_surface.with_alpha(0.38)
    };
    surface()
        .modifier(Modifier::new().size(Dp(28.0), Dp(28.0)))
        .shape(Shape::CAPSULE)
        .style(Color::TRANSPARENT.into())
        .content_alignment(Alignment::Center)
        .enabled(enabled)
        .ripple_color(color)
        .show_focus_indicator(true)
        .accessibility_role(Role::Button)
        .accessibility_label(label)
        .on_click_optional(on_click)
        .child(move || {
            icon().painter(painter.clone()).size(Dp(16.0)).tint(color);
        });
}

#[cfg(all(
    test,
    feature = "headless",
    not(any(target_family = "wasm", target_os = "android"))
))]
mod tests {
    use std::time::{Duration, Instant};

    use tessera_components::{ComponentsPackage, md3::theme::material_theme};
    use tessera_ui::{EntryPoint, accesskit::Role, headless::HeadlessConfig};

    use super::{
        Body, CallbackWith, Dp, InlineEditor, TextInputController, column, core_message, remember,
        user_message,
    };

    #[tessera_ui::entry]
    fn message_actions_entry() -> EntryPoint {
        EntryPoint::new(|| {
            material_theme().child(|| {
                let editor = InlineEditor {
                    active: remember(|| None),
                    input: remember(|| TextInputController::new(Dp(16.0), Some(Dp(24.0)))),
                };
                column().children(move || {
                    user_message(
                        ((0, 0), Body::from("User message".to_owned()).into()),
                        editor,
                        CallbackWith::new(|_| Ok(())),
                    );
                    core_message("```rust\nfn main() {}\n```".into());
                });
            });
        })
        .package(ComponentsPackage)
        .package(crate::res::i18n())
        .module(crate::ambient::AmbientModule)
        .module(tessera_markdown::MarkdownModule)
    }

    #[test]
    #[ignore = "requires a headless GPU adapter"]
    fn message_actions_are_compact() {
        let mut renderer = message_actions_entry()
            .into_headless(HeadlessConfig {
                width: 640,
                height: 500,
                scale_factor: 1.5,
                ..Default::default()
            })
            .unwrap();

        fn buttons<'a>(node: &'a serde_json::Value, bounds: &mut Vec<&'a serde_json::Value>) {
            if node["accessibility"]["role"] == "Button" {
                assert_eq!(node["accessibility"]["focusable"], true);
                bounds.push(&node["bounds"]);
            }
            for child in node["children"].as_array().unwrap() {
                buttons(child, bounds);
            }
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        let copy = loop {
            renderer.render_frames(2);
            let snapshot = renderer.snapshot();
            let mut bounds = Vec::new();
            buttons(&snapshot["root"], &mut bounds);
            if bounds.len() == 4 {
                for (button, size) in bounds.iter().zip([42.0, 42.0, 48.0, 42.0]) {
                    assert_eq!(button["width"].as_f64(), Some(size));
                    assert_eq!(button["height"].as_f64(), Some(size));
                }
                break bounds[2].clone();
            }
            assert!(Instant::now() < deadline, "missing message actions");
            std::thread::sleep(Duration::from_millis(4));
        };

        let x = copy["x"].as_f64().unwrap().round() as usize;
        let y = copy["y"].as_f64().unwrap().round() as usize;
        let before = renderer.read_pixels().unwrap();
        for _ in 0..3 {
            renderer.press_key(tessera_ui::winit::keyboard::NamedKey::Tab);
            renderer.render_frames(2);
        }
        let focused = renderer.read_pixels().unwrap();
        // At 150%, the target has 12px of clearance to the header edges.
        // Sample through the top and right of the focus ring, outside the icon.
        for vertical in [true, false] {
            let ink: Vec<_> = (0..12)
                .filter(|&i| {
                    let (x, y) = if vertical {
                        (x + 24, y - 1 - i)
                    } else {
                        (x + 48 + i, y + 24)
                    };
                    let offset = 4 * (y * 640 + x);
                    before[offset..offset + 3] != focused[offset..offset + 3]
                })
                .collect();
            assert!(
                !ink.is_empty() && ink.iter().all(|&i| i < 8),
                "focus ring: {ink:?}"
            );
        }
    }

    #[tessera_ui::entry]
    fn italic_heading_entry() -> EntryPoint {
        EntryPoint::new(|| {
            material_theme()
                .theme(|| {
                    crate::fonts::theme(dl_backend::FrontendSettings::default().monet_seed, false)
                })
                .child(|| {
                    core_message("# Foo *bar*\n\n# Foo *bar*\u{3000}X".into());
                });
        })
        .package(ComponentsPackage)
        .package(crate::fonts::NotoFonts)
        .package(crate::res::i18n())
        .module(crate::ambient::AmbientModule)
        .module(tessera_markdown::MarkdownModule)
    }

    #[test]
    #[ignore = "requires a headless GPU adapter"]
    fn italic_heading_keeps_its_last_stroke() {
        const WIDTH: usize = 640;
        let mut renderer = italic_heading_entry()
            .into_headless(HeadlessConfig {
                width: WIDTH as u32,
                height: 300,
                scale_factor: 1.5,
                ..Default::default()
            })
            .unwrap();

        fn bounds<'a>(node: &'a serde_json::Value, label: &str) -> Option<&'a serde_json::Value> {
            if node["accessibility"]["label"] == label {
                return Some(&node["bounds"]);
            }
            node["children"]
                .as_array()?
                .iter()
                .find_map(|child| bounds(child, label))
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        let (short, long) = loop {
            renderer.render_frames(2);
            let snapshot = renderer.snapshot();
            let root = &snapshot["root"];
            if let (Some(short), Some(long)) =
                (bounds(root, "Foo bar"), bounds(root, "Foo bar\u{3000}X"))
            {
                break (short.clone(), long.clone());
            }
            assert!(Instant::now() < deadline, "italic headings never mounted");
            std::thread::sleep(Duration::from_millis(4));
        };
        let px = |b: &serde_json::Value, axis| b[axis].as_f64().unwrap().round() as usize;
        let x = px(&short, "x");
        let right = x + px(&short, "width") + 4;
        let height = px(&short, "height");
        assert_eq!(x, px(&long, "x"));
        assert_eq!(height, px(&long, "height"));
        let pixels = renderer.read_pixels().unwrap();
        let top = px(&short, "y");
        let reference = px(&long, "y");
        let line = |y| &pixels[4 * (y * WIDTH + x)..4 * (y * WIDTH + right)];
        assert!(line(top) != line(top + height / 2), "heading has no ink");
        for y in 0..height {
            assert_eq!(
                line(top + y),
                line(reference + y),
                "clipped italic ink at row {y}"
            );
        }
    }

    #[tessera_ui::entry]
    fn agent_message_entry() -> EntryPoint {
        EntryPoint::new(|| {
            material_theme().child(|| {
                core_message(
                    concat!(
                        "## Agent reply\n\n",
                        "Native **Markdown** with <i>inline content</i> and `<i>` code.\n\n",
                        "<h2>Omitted HTML heading</h2>\n",
                    )
                    .into(),
                );
            });
        })
        .package(ComponentsPackage)
        .package(crate::res::i18n())
        .module(crate::ambient::AmbientModule)
        .module(tessera_markdown::MarkdownModule)
    }

    #[test]
    #[ignore = "requires a headless GPU adapter"]
    fn agent_message_renders_native_markdown_without_html() {
        let mut renderer = agent_message_entry()
            .into_headless(HeadlessConfig {
                width: 640,
                height: 360,
                ..Default::default()
            })
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            renderer.render_frames(2);
            let tree = renderer
                .accessibility_snapshot()
                .expect("accessibility tree");
            if tree.nodes.iter().any(|(_, node)| {
                node.role() == Role::Heading
                    && node.level() == Some(2)
                    && node.label() == Some("Agent reply")
            }) {
                assert!(tree.nodes.iter().any(|(_, node)| {
                    node.role() == Role::Image && node.label() == Some("Agent")
                }));
                assert!(!tree.nodes.iter().any(|(_, node)| {
                    node.role() == Role::Label && node.label() == Some("Agent")
                }));
                let labels: Vec<_> = tree
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| node.label())
                    .collect();
                assert!(
                    labels.contains(&"Native Markdown with inline content and <i> code."),
                    "{labels:?}"
                );
                assert!(
                    labels
                        .iter()
                        .all(|label| !label.contains("Omitted HTML heading")
                            && !label.contains("</i>")),
                    "{labels:?}"
                );
                println!(
                    "Agent message: native heading and paragraph, HTML omitted, literal code retained"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Markdown never mounted: {tree:?}"
            );
            std::thread::sleep(Duration::from_millis(4));
        }
    }

    #[tessera_ui::entry]
    fn chat_preferences_entry() -> EntryPoint {
        use super::{Appearance, FrontendSettings, provide_context};
        EntryPoint::new(|| {
            material_theme().child(|| {
                column().children(|| {
                    for wrap in [true, false] {
                        let prefs = Appearance {
                            settings: remember(|| FrontendSettings {
                                chat_font_size_dp: if wrap { 16 } else { 24 },
                                show_user_avatar: !wrap,
                                show_agent_avatar: wrap,
                                wrap_code_blocks: wrap,
                                ..Default::default()
                            }),
                            save_failed: remember(|| false),
                        };
                        let editor = InlineEditor {
                            active: remember(|| None),
                            input: remember(|| TextInputController::new(Dp(16.0), Some(Dp(24.0)))),
                        };
                        provide_context(prefs, || {
                            user_message(
                                ((0, 0), Body::from("Owner message".to_owned()).into()),
                                editor,
                                CallbackWith::new(|_| Ok(())),
                            );
                            core_message(
                                format!("Agent paragraph\n\n```\n{}\n```", "long_code_".repeat(15))
                                    .into(),
                            );
                        });
                    }
                });
            });
        })
        .package(ComponentsPackage)
        .package(crate::res::i18n())
        .module(crate::ambient::AmbientModule)
        .module(tessera_markdown::MarkdownModule)
    }

    #[test]
    #[ignore = "requires a headless GPU adapter"]
    fn chat_preferences_change_rendering_without_changing_code() {
        let mut renderer = chat_preferences_entry()
            .into_headless(HeadlessConfig {
                width: 420,
                height: 710,
                ..Default::default()
            })
            .unwrap();
        fn collect(
            node: &serde_json::Value,
            codes: &mut Vec<(String, f64)>,
            text: &mut Vec<f64>,
            images: &mut Vec<String>,
            scrollbar: &mut bool,
        ) {
            let a = &node["accessibility"];
            let label = a["label"].as_str().unwrap_or_default();
            match a["role"].as_str() {
                Some("Code") => {
                    codes.push((label.to_owned(), node["bounds"]["height"].as_f64().unwrap()))
                }
                Some("Image") => images.push(label.to_owned()),
                Some("ScrollBar") if label == "Horizontal scrollbar" => *scrollbar = true,
                _ if label == "Owner message" => {
                    text.push(node["bounds"]["height"].as_f64().unwrap())
                }
                _ => {}
            }
            for child in node["children"].as_array().unwrap() {
                collect(child, codes, text, images, scrollbar);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            renderer.render_frames(2);
            let (mut codes, mut text, mut images, mut scrollbar) =
                (Vec::new(), Vec::new(), Vec::new(), false);
            collect(
                &renderer.snapshot()["root"],
                &mut codes,
                &mut text,
                &mut images,
                &mut scrollbar,
            );
            if codes.len() == 2 {
                assert_eq!(codes[0].0, codes[1].0);
                assert!(codes[0].1 > codes[1].1, "{codes:?}");
                assert!(scrollbar, "unwrapped code must be horizontally scrollable");
                assert_eq!(images.len(), 2, "{images:?}");
                assert!(text[1] > text[0], "{text:?}");
                break;
            }
            assert!(Instant::now() < deadline, "missing rendered code blocks");
            std::thread::sleep(Duration::from_millis(4));
        }
    }
}

#[tessera]
fn user_message(
    message: Message,
    editor: InlineEditor,
    commit: CommitEdit,
    editable: Option<bool>,
    on_fork: Option<Callback>,
) {
    let editable = editable.unwrap_or(true);
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let prefs = use_context::<Appearance>()
        .map_or_else(FrontendSettings::default, |a| a.get().settings.get());
    let style = chat_style(theme.typography.body_large, prefs);
    column()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(Dp(4.0), Dp(4.0)),
        )
        .cross_axis_alignment(CrossAxisAlignment::End)
        .children(move || {
            let (key, body) = message.clone();
            let active = editor.active_key();
            if prefs.show_user_avatar {
                crate::profile::profile_avatar(Dp(28.0)).announce_owner(true);
                spacer().modifier(Modifier::new().height(Dp(8.0)));
            }
            if editable && active == Some(key) {
                edit_message(message.clone(), editor, commit);
            } else {
                let content = body.clone();
                surface()
                    .modifier(Modifier::new().constrain(Some(message_width()), None))
                    .shape(theme.shapes.extra_large)
                    .style(theme.color_scheme.surface_container_high.into())
                    .block_input(false)
                    .child(move || {
                        let content = content.clone();
                        column()
                            .modifier(Modifier::new().padding_symmetric(Dp(20.0), Dp(12.0)))
                            .children(move || {
                                if !content.text.is_empty() {
                                    text(content.text.clone())
                                        .style(style)
                                        .color(theme.color_scheme.on_surface);
                                }
                                message_metadata(content.clone());
                            });
                    });
                spacer().modifier(Modifier::new().height(MESSAGE_ACTION_GAP));
                row().children(move || {
                    let copy = body.clone();
                    message_action(outlined::CONTENT_COPY_SVG, I18N.text("message-copy"))
                        .enabled(!copy.text.is_empty())
                        .on_click(move || tessera_platform::clipboard::set_text(&copy.text));
                    if let Some(fork) = on_fork {
                        message_action(outlined::FORK_RIGHT_SVG, I18N.text("message-fork"))
                            .on_click_optional(Some(fork));
                    }
                    if editable {
                        let original = body.clone();
                        message_action(outlined::EDIT_SVG, I18N.text("message-edit"))
                            .enabled(active.is_none())
                            .on_click(move || editor.begin(key, &original.text));
                    }
                });
            }
        });
}

#[tessera]
fn edit_message(message: Message, editor: InlineEditor, commit: CommitEdit) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let prefs = use_context::<Appearance>()
        .map_or_else(FrontendSettings::default, |a| a.get().settings.get());
    let style = chat_style(theme.typography.body_large, prefs);
    let error = editor
        .active
        .with(|active| active.as_ref().and_then(|edit| edit.error.clone()));
    let (key, content) = message.clone();
    column()
        .modifier(
            Modifier::new()
                .constrain(Some(message_width()), None)
                .fill_max_width(),
        )
        .children(move || {
            text_field()
                .outlined()
                .line_limit(TextFieldLineLimit::MultiLine)
                .min_width(Dp::ZERO)
                .show_scrollbar(true)
                .style(style)
                .is_error(error.is_some())
                .controller(editor.input)
                .accessibility_label(I18N.text("message-edit-text"))
                .modifier(
                    Modifier::new()
                        .fill_max_width()
                        .constrain(
                            None,
                            Some(AxisConstraint::new(
                                TextFieldDefaults::MIN_HEIGHT.into(),
                                Some(Dp(192.0).into()),
                            )),
                        )
                        .on_layout_coordinates(move |_| {
                            if editor.active.with(|active| {
                                active.as_ref().is_some_and(|edit| edit.focus_pending)
                            }) {
                                editor.active.with_mut(|active| {
                                    if let Some(edit) = active {
                                        edit.focus_pending = false;
                                    }
                                });
                                editor.input.with(TextInputController::request_focus);
                            }
                        }),
                )
                .on_change(move |value: String| {
                    if editor
                        .active
                        .with(|active| active.as_ref().is_some_and(|edit| edit.error.is_some()))
                    {
                        editor.active.with_mut(|active| {
                            if let Some(edit) = active {
                                edit.error = None;
                            }
                        });
                    }
                    value
                });
            message_metadata(content.clone());
            if let Some(reason) = &error {
                text(I18N.format("message-edit-error", [("reason", reason.clone().into())]))
                    .style(theme.typography.body_small)
                    .color(theme.color_scheme.error);
            }
        });
    row()
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            icon_button()
                .standard()
                .round()
                .size(IconButtonSize::ExtraSmall)
                .icon(filled::CLOSE_SVG)
                .accessibility_label(I18N.text("message-edit-cancel"))
                .on_click(move || editor.cancel(key));
            edit_actions(message.clone(), editor, commit);
        });
}

#[tessera]
fn edit_actions(message: Message, editor: InlineEditor, commit: CommitEdit) {
    let menu = remember(MenuController::new);
    let anchor = remember(LayoutCoordinates::default);
    let enabled = editor
        .input
        .with(|input| can_confirm(&message.1, &input.text()));
    let redo = message.clone();
    menu_anchor()
        .controller(menu)
        .window_anchor(anchor)
        .placement(MenuPlacement::BelowEnd)
        .anchor_content(move || {
            let message = redo.clone();
            split_button_layout()
                .modifier(Modifier::new().on_layout_coordinates(move |coords| {
                    anchor.set_if_changed(coords);
                }))
                .leading_button(move || {
                    let message = message.clone();
                    split_leading_button()
                        .size(SplitButtonSize::ExtraSmall)
                        .enabled(enabled)
                        .accessibility_label(I18N.text("message-edit-redo"))
                        .on_click(move || {
                            editor.confirm(&message, MessageEditMode::EditAndRedo, commit)
                        })
                        .content(|| text(I18N.text("message-edit-redo")));
                })
                .trailing_button(move || {
                    split_trailing_button()
                        .size(SplitButtonSize::ExtraSmall)
                        .enabled(enabled)
                        .expanded(menu.with(MenuController::is_open))
                        .accessibility_label(I18N.text("message-edit-options"))
                        .on_click(move || menu.with_mut(MenuController::toggle))
                        .content(|| icon().painter(filled::EXPAND_MORE_SVG));
                });
        })
        .menu_content(move |scope| {
            let message = message.clone();
            menu_item()
                .menu(scope)
                .enabled(enabled)
                .label(I18N.text("message-edit-only"))
                .supporting_text(I18N.text("message-edit-only-help"))
                .on_click(move || editor.confirm(&message, MessageEditMode::EditOnly, commit));
        });
}

#[tessera]
fn message_metadata(body: Arc<Body>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    for &id in &body.attachments {
        text(attachment_label(id))
            .style(theme.typography.label_medium)
            .color(theme.color_scheme.on_surface_variant);
    }
    for constraint in &body.constraints {
        text(constraint.clone()).style(theme.typography.body_medium);
    }
}
