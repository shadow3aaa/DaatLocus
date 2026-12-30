use crate::{
    appearance::{Appearance, chat_style},
    browser::{BrowserModel, open_user_tab},
    composer::composer,
    host::{conversation_updates, with_backend},
    res::I18N,
    settings::SettingsPageDestination,
};
use dl_backend::{Actor, Backend, Body, ForkPoint, FrontendSettings, MessageEditMode, TurnKey};
use std::{collections::BTreeMap, sync::Arc};
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    column::column,
    md3::{
        chip::chip,
        icon::icon,
        icon_button::{IconButtonSize, icon_button},
        lazy_list::{LazyListController, lazy_column},
        loading_indicator::loading_indicator,
        material_icons::{filled, outlined},
        menus::{MenuController, MenuPlacement, menu_anchor, menu_item},
        scrollable::ScrollableController,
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
    AxisConstraint, Callback, CallbackWith, Color, Dp, LayoutCoordinates, Model, Modifier, Px,
    PxSize, RenderSlot, State, accesskit::Role, launch_once, provide_context, remember,
    remember_with_key, tessera, use_context,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct ConversationSession(Actor);

pub(crate) fn attachment_label(id: u64) -> String {
    I18N.format("message-attachment", [("id", id.to_string().into())])
}

type MessageKey = (TurnKey, usize);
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

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum RowKey {
    Owner(MessageKey),
    Core(TurnKey, usize),
    Notice(u64, u32),
    Request(u64),
    Status(u64),
    ModelRequired,
    End,
}

/// What a main-agent task is doing, shown under its last message. A
/// successful task shows nothing beyond its answer.
#[derive(Clone, PartialEq)]
enum TaskState {
    Queued,
    Working,
    Mailbox,
    Waiting(&'static str),
    Retrying { attempt: usize, reason: String },
    Failed(String),
    Stopped,
}

impl TaskState {
    fn of(phase: &dl_backend::Phase) -> Option<Self> {
        use dl_backend::{Outcome, Phase};
        Some(match phase {
            Phase::Queued | Phase::Resumable(_) => Self::Queued,
            Phase::Running => Self::Working,
            Phase::Waiting(reason) if matches!(reason.as_str(), "router-mailbox" | "child") => {
                Self::Mailbox
            }
            Phase::Waiting(reason) => Self::Waiting(match reason.as_str() {
                "team" => "activity-worker-waiting-workers",
                "device" => "activity-worker-waiting-tool",
                "command-review" | "permission-review" => "activity-worker-waiting-command-review",
                _ => "activity-worker-waiting",
            }),
            Phase::Finished(Outcome::Failure(reason)) => Self::Failed(reason.clone()),
            Phase::Cancelled => Self::Stopped,
            Phase::Finished(Outcome::Success(_)) => return None,
        })
    }
}

#[derive(Clone, PartialEq)]
enum MessageRow {
    Owner(Message, bool),
    Core {
        request: TurnKey,
        ordinal: usize,
        source: Arc<str>,
        /// The turn's recorded steps, shown under the avatar of its first answer.
        steps: Option<Arc<Vec<dl_backend::TraceStep>>>,
    },
    Status {
        request: u64,
        state: TaskState,
        /// Steps so far, when the turn has no answer to carry them yet.
        steps: Option<Arc<Vec<dl_backend::TraceStep>>>,
    },
}

impl MessageRow {
    fn key(&self) -> RowKey {
        match self {
            Self::Owner((id, _), _) => RowKey::Owner(*id),
            Self::Core {
                request, ordinal, ..
            } => RowKey::Core(*request, *ordinal),
            Self::Status { request, .. } => RowKey::Status(*request),
        }
    }
}

fn conversation_rows(backend: &Backend, core: Actor) -> anyhow::Result<Arc<Vec<MessageRow>>> {
    let mut rows = Vec::new();
    let mut push_turn = |turn_key: TurnKey,
                         input,
                         followups: Vec<Body>,
                         answers: Vec<Body>,
                         editable,
                         state: Option<TaskState>,
                         steps: Vec<dl_backend::TraceStep>| {
        rows.extend(
            std::iter::once(input)
                .chain(followups)
                .enumerate()
                .map(|(n, body)| MessageRow::Owner(((turn_key, n), Arc::new(body)), editable)),
        );
        let mut steps = (!steps.is_empty()).then(|| Arc::new(steps));
        for (ordinal, body) in answers.into_iter().enumerate() {
            rows.push(MessageRow::Core {
                request: turn_key,
                ordinal,
                source: body.text.into(),
                steps: steps.take(),
            });
        }
        if let (TurnKey::Local(local_key), Some(state)) = (turn_key, state) {
            rows.push(MessageRow::Status {
                request: local_key,
                state,
                steps: steps.take(),
            });
        }
    };
    for turn in backend.inherited_turns(core)? {
        push_turn(
            TurnKey::Inherited(turn.key),
            turn.input,
            turn.followups,
            turn.answers,
            false,
            None,
            Vec::new(),
        );
    }
    let mut local = BTreeMap::new();
    let mut statuses = BTreeMap::new();
    for (r, job, _) in backend.tasks(core) {
        if r.children.is_empty() {
            let state = match job.phase {
                dl_backend::Phase::Running => backend
                    .provider_retry(&r)
                    .map(|retry| TaskState::Retrying {
                        attempt: retry.attempt,
                        reason: retry.reason,
                    })
                    .or_else(|| TaskState::of(&job.phase)),
                _ => TaskState::of(&job.phase),
            };
            let steps = crate::timeline::visible_steps(&backend.trace(&r).unwrap_or_default());
            let mut steps = (!steps.is_empty()).then(|| Arc::new(steps));
            let turn_key = TurnKey::Local(r.key);
            for (ordinal, body) in std::iter::once(job.body).chain(job.inbox).enumerate() {
                let key = (turn_key, ordinal);
                local.insert(
                    RowKey::Owner(key),
                    MessageRow::Owner((key, Arc::new(body)), true),
                );
            }
            let total = job.answers.len();
            for (ordinal, body) in job.answers.into_iter().enumerate() {
                local.insert(
                    RowKey::Core(turn_key, ordinal),
                    MessageRow::Core {
                        request: turn_key,
                        ordinal,
                        source: body.text.into(),
                        steps: (state.is_none() && ordinal + 1 == total)
                            .then(|| steps.take())
                            .flatten(),
                    },
                );
            }
            if let Some(state) = state {
                statuses.insert(
                    r.key,
                    MessageRow::Status {
                        request: r.key,
                        state,
                        steps,
                    },
                );
            }
        }
    }
    use dl_backend::ConversationMessage;
    let order = backend.conversation_order(core)?;
    let last = order
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            (
                match entry {
                    ConversationMessage::Owner(r, _) | ConversationMessage::Reply(r, _) => *r,
                },
                i,
            )
        })
        .collect::<BTreeMap<_, _>>();
    for (i, entry) in order.into_iter().enumerate() {
        let (request, key) = match entry {
            ConversationMessage::Owner(r, n) => (r, RowKey::Owner((TurnKey::Local(r), n))),
            ConversationMessage::Reply(r, n) => (r, RowKey::Core(TurnKey::Local(r), n)),
        };
        rows.extend(local.remove(&key));
        if last.get(&request) == Some(&i) {
            rows.extend(statuses.remove(&request));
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
    let reference_query = remember(|| None::<crate::composer_suggestions::Query>);
    let reference_selected = remember(|| None::<(char, String)>);
    let reference_highlighted = remember(|| None::<usize>);
    let available_skills = remember_with_key(core, || {
        with_backend(|backend| backend.skills(core)).unwrap_or_default()
    });
    let diagnostics_requested = remember(|| false);
    let router = tessera_shard::use_router();
    let open_settings = Callback::new(move || {
        router.with_mut(|router| {
            if !router.current_is::<SettingsPageDestination>() {
                router.push(SettingsPageDestination {});
            }
        });
    });
    let history = remember(|| {
        with_backend(|backend| conversation_rows(backend, core)).map_err(|e| e.to_string())
    });
    // Answer text streaming in for running main-agent requests, by key.
    let previews = remember(|| Arc::new(BTreeMap::<u64, (String, String)>::new()));
    // The tool call whose raw JSON is open in the sheet.
    let detail = remember(|| None::<crate::timeline::ToolDetail>);
    let workers = remember(|| tessera_components::md3::side_sheet::SideSheetController::new(false));
    // Rows that appeared after the first load; they animate in once.
    let fresh = remember(|| Arc::new(std::collections::BTreeSet::<RowKey>::new()));
    let activity = remember(|| {
        with_backend(|backend| Ok(crate::agent_activity::activity(backend, core)))
            .unwrap_or_default()
    });
    let activity_changed = Callback::new(move || {
        if let Ok(next) = with_backend(|backend| Ok(crate::agent_activity::activity(backend, core)))
        {
            activity.set(next);
        }
    });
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
                let Ok(backend) = backend.lock() else {
                    break;
                };
                if previous.is_none_or(|old: crate::host::ConversationRevision| {
                    old.messages != revision.messages
                }) {
                    let next = conversation_rows(&backend, core).map_err(|e| e.to_string());
                    if previous.is_some()
                        && let (Ok(old), Ok(new)) = (history.get(), &next)
                    {
                        let seen: std::collections::BTreeSet<_> =
                            old.iter().map(MessageRow::key).collect();
                        let mut added = (*fresh.get()).clone();
                        // An answer that replaces its live preview is already on screen.
                        let streamed = previews.get();
                        added.extend(new.iter().map(MessageRow::key).filter(|k| {
                            !seen.contains(k)
                                && !matches!(k, RowKey::Core(TurnKey::Local(request), _) if streamed.contains_key(request))
                        }));
                        fresh.set(Arc::new(added));
                    }
                    history.set(next);
                    activity.set(crate::agent_activity::activity(&backend, core));
                }
                if previous.is_none_or(|old| {
                    old.preview != revision.preview || old.messages != revision.messages
                }) {
                    let mut next = BTreeMap::new();
                    if let Ok(rows) = history.get() {
                        for row in rows.iter() {
                            if let MessageRow::Status {
                                request,
                                state: TaskState::Working,
                                ..
                            } = row
                                && let Some(preview) = backend
                                    .stream_preview(&dl_backend::Request::root(core, *request))
                            {
                                next.insert(*request, preview);
                            }
                        }
                    }
                    previews.set_if_changed(Arc::new(next));
                }
            }
            previous = Some(revision);
            if updates.changed().await.is_err() {
                break;
            }
        }
    });
    let scroll = remember(LazyListController::new);
    let viewport_scroll = remember(ScrollableController::new);
    // Window y of the list's bottom edge, and whether to keep the newest
    // output in view as it grows.
    let viewport = remember(|| 0.0_f32);
    let viewport_height = remember(|| 0.0_f32);
    let footer_height = remember(|| Px::ZERO);
    let composer_height = remember(|| Px::ZERO);
    let shown = remember(|| (0_usize, 0_usize));
    // Bumped when the bottom must be revealed after the lazy list has rebuilt
    // with its new item count. scroll_to_item ignores out-of-range indices, so
    // a jump requested before that rebuild would be dropped or land on a stale
    // item offset.
    let follow_generation = remember(|| 0_u64);
    let follow = remember(|| Follow {
        active: true,
        position: 0.0,
    });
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
        let row_key = (TurnKey::Local(key), 0);
        history.with_mut(|result| {
            if let Ok(rows) = result {
                if !rows.iter().any(|row| row.key() == RowKey::Owner(row_key)) {
                    Arc::make_mut(rows).push(MessageRow::Owner((row_key, Arc::new(body)), true));
                    fresh.with_mut(|f| {
                        Arc::make_mut(f).insert(RowKey::Owner(row_key));
                    });
                }
            }
        });
        // Sending always returns to the newest message even if the reader had
        // scrolled up. The deferred follow jump reveals the bottom; never align
        // the new row to the top of the viewport.
        follow.with_mut(|f| f.active = true);
        follow_generation.with_mut(|generation| *generation = generation.wrapping_add(1));
    });
    let commit: CommitEdit = CallbackWith::new(move |((turn_key, ordinal), text, mode)| {
        let TurnKey::Local(key) = turn_key else {
            anyhow::bail!("Inherited messages cannot be edited");
        };
        let (root, rows) = with_backend(|backend| {
            let root = backend.edit_message(core, key, ordinal, text, mode)?;
            Ok((root, conversation_rows(backend, core)?))
        })?;
        let replacement = if mode == MessageEditMode::EditAndRedo {
            rows.iter()
                .position(|row| row.key() == RowKey::Owner((TurnKey::Local(root.key), ordinal)))
        } else {
            None
        };
        history.set(Ok(rows));
        if let Some(index) = replacement {
            scroll.with_mut(|list| list.scroll_to_item(index, Dp::ZERO));
        }
        Ok(())
    });
    provide_context(ConversationSession(core), move || {
        boxed()
            .modifier(Modifier::new().fill_max_size())
            .children(move || {
                // New rows or activity can move the end marker outside the composed
                // range, so following jumps to it directly. Streamed text growth
                // stays inside the composed range and is followed by the measured
                // bottom sentinel; jumping here as well would fight that correction.
                let rows = history.with(|h| h.as_ref().map_or(1, |r| r.len()));
                let model_ready =
                    with_backend(|backend| Ok(backend.config().main().is_some())).unwrap_or(true);
                let extra = activity.with(|a| a.notices.len() + a.requests.len())
                    + usize::from(!model_ready);
                let signature = (rows, extra);
                if shown.get() != signature {
                    shown.set(signature);
                    if follow.with(|f| f.active) {
                        follow_generation
                            .with_mut(|generation| *generation = generation.wrapping_add(1));
                    }
                }
                // The reveal runs after one layout pass so the lazy list has
                // configured its new item count and accepts the end index.
                let generation = follow_generation.get();
                let end = rows + extra;
                tessera_ui::launch(generation, async move {
                    if generation == 0 {
                        return;
                    }
                    tessera_ui::with_frame_time(|_| ()).await;
                    if follow.with(|f| f.active) {
                        let offset =
                            (Px(viewport_height.get() as i32) - footer_height.get()).max(Px::ZERO);
                        scroll.with_mut(|s| s.scroll_to_item(end, Dp::from(offset)));
                        // scroll_to_item keeps a pending index anchor until that
                        // item is measured. Appending rows shifts the End item's
                        // index, so clear the anchor at the resolved position; the
                        // sentinel keeps following later layout changes.
                        let target = viewport_scroll.with(|s| s.child_position());
                        let offset = Px((-target.y).max(0.0).round() as i32);
                        scroll.with_mut(|s| s.scroll_to(Dp::ZERO, Dp::from(offset)));
                        let position = viewport_scroll.with(|s| s.child_position().y);
                        follow.with_mut(|f| f.position = position);
                    }
                });
                let list = lazy_column()
                    .modifier(Modifier::new().fill_max_size().on_layout_coordinates(
                        move |c: LayoutCoordinates| {
                            let bounds = c.window_bounds();
                            viewport.set_if_changed(bounds.y + bounds.height);
                            viewport_height.set_if_changed(bounds.height);
                        },
                    ))
                    .item_spacing(Dp(12.0))
                    // Unmeasured rows need a real extent so appending a row does
                    // not clamp the viewport before that row is measured.
                    .estimated_item_size(Dp(96.0))
                    .controller(scroll)
                    .viewport_controller(viewport_scroll);
                match history.get() {
                    Ok(rows) => {
                        let keys = rows.clone();
                        list.items_with_key(
                            rows.len(),
                            move |i| keys[i].key(),
                            move |i| {
                                let row = rows[i].clone();
                                let animate = fresh.with(|f| f.contains(&row.key()));
                                appear(animate, move || {
                                    let row = row.clone();
                                    conversation_content(move || match &row {
                                        MessageRow::Owner(message, editable) => {
                                            let (key, ordinal) = message.0;
                                            let message =
                                                user_message(message.clone(), editor, commit)
                                                    .editable(*editable)
                                                    .core(core);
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
                                            steps,
                                        } => {
                                            let message = core_message(source.clone());
                                            if let Some(steps) = steps.clone() {
                                                message.header(move || {
                                                    crate::timeline::timeline_card(
                                                        steps.clone(),
                                                        detail,
                                                    );
                                                });
                                            }
                                            if let Some(ask) = on_fork {
                                                let point = ForkPoint::Agent {
                                                    key: *request,
                                                    ordinal: *ordinal,
                                                };
                                                message.on_fork(move || ask.call(point));
                                            }
                                        }
                                        MessageRow::Status {
                                            request,
                                            state,
                                            steps,
                                        } => {
                                            let preview =
                                                previews.with(|p| p.get(request).cloned());
                                            let generating = preview.is_some();
                                            let (answer, thinking) = preview.unwrap_or_default();
                                            if generating
                                                || steps.is_some()
                                                || !matches!(
                                                    state,
                                                    TaskState::Working | TaskState::Mailbox
                                                )
                                            {
                                                pending_answer(
                                                    answer,
                                                    thinking,
                                                    state.clone(),
                                                    detail,
                                                    generating,
                                                )
                                                .steps_optional(steps.clone());
                                            }
                                        }
                                    });
                                });
                            },
                        );
                    }
                    Err(reason) => {
                        list.item_with_key("error", move || {
                            let reason = reason.clone();
                            conversation_content(move || {
                                text(I18N.format(
                                    "message-load-error",
                                    [("reason", reason.clone().into())],
                                ));
                            });
                        });
                    }
                }
                let current = activity.get();
                let notices = Arc::new(current.notices);
                let keys = notices.clone();
                list.items_with_key(
                    notices.len(),
                    move |i| RowKey::Notice(keys[i].key.batch, keys[i].key.index),
                    move |i| {
                        let notice = notices[i].clone();
                        let kind = notice.kind;
                        let text = notice.text.clone();
                        conversation_content(move || {
                            crate::agent_activity::notice_row(kind, text.clone());
                        });
                    },
                );
                let requests = Arc::new(current.requests);
                let keys = requests.clone();
                list.items_with_key(
                    requests.len(),
                    move |i| RowKey::Request(keys[i].id),
                    move |i| {
                        let pending = requests[i].clone();
                        conversation_content(move || {
                            crate::agent_activity::request_row(
                                core,
                                pending.clone(),
                                activity_changed,
                            );
                        });
                    },
                );
                if !model_ready {
                    let open_settings = open_settings.clone();
                    list.item_with_key(RowKey::ModelRequired, move || {
                        conversation_content(move || {
                            crate::agent_activity::model_required_card(open_settings.clone());
                        });
                    });
                }
                list.item_with_key(RowKey::End, move || {
                    bottom_sentinel(scroll, viewport_scroll, viewport, footer_height, follow);
                });
                // The footer floats over the list. The reference list overlays the
                // status bar without changing the footer's measured height.
                let status_bar = RenderSlot::new(move || {
                    conversation_content(move || {
                        row()
                            .cross_axis_alignment(CrossAxisAlignment::Center)
                            .children(move || {
                                crate::workers_panel::workers_status(core, workers);
                                #[cfg(any(
                                    windows,
                                    target_os = "linux",
                                    target_os = "macos",
                                    target_family = "wasm"
                                ))]
                                crate::diagnostics::export_button(
                                    core,
                                    diagnostics_requested,
                                    false,
                                );
                            });
                    });
                });
                let composer_slot = RenderSlot::new(move || {
                    let composer_modifier = Modifier::new().fill_max_width();
                    let composer_modifier =
                        composer_modifier.on_layout_size_changed(move |size: PxSize| {
                            composer_height.set_if_changed(size.height);
                        });
                    boxed().modifier(composer_modifier).children(move || {
                        conversation_content(move || {
                            composer(
                                core,
                                accepted,
                                reference_query,
                                reference_selected,
                                reference_highlighted,
                                available_skills,
                                diagnostics_requested,
                            )
                        });
                    });
                });
                column()
                    .modifier(
                        Modifier::new()
                            .fill_max_width()
                            .align(Alignment::BottomCenter)
                            .on_layout_size_changed(move |size: PxSize| {
                                footer_height.set_if_changed(size.height);
                            }),
                    )
                    .children(move || {
                        let status_bar = status_bar.clone();
                        let composer_slot = composer_slot.clone();
                        column().children(move || {
                            let status_bar = status_bar.clone();
                            boxed()
                                .modifier(Modifier::new().fill_max_width().height(Dp(48.0)))
                                .children(move || {
                                    status_bar.render();
                                    let available = Px(viewport_height.get() as i32)
                                        - composer_height.get()
                                        - Px::from(Dp(56.0));
                                    if available > Px::ZERO
                                        && let Some(query) = reference_query.get()
                                        && crate::composer_suggestions::has_suggestions(
                                            &query,
                                            &available_skills.get(),
                                        )
                                    {
                                        boxed()
                                            .modifier(
                                                Modifier::new()
                                                    .fill_max_width()
                                                    .align(Alignment::BottomCenter),
                                            )
                                            .children(move || {
                                                let query = query.clone();
                                                conversation_content(move || {
                                                    crate::composer_suggestions::suggestions(
                                                        query.clone(),
                                                        available_skills.get(),
                                                        reference_selected,
                                                        reference_highlighted,
                                                        available,
                                                    );
                                                });
                                            });
                                    }
                                });
                            composer_slot.render();
                        });
                    });
                crate::workers_panel::workers_sheet(core, workers, detail);
                crate::timeline::tool_sheet(core, detail);
            });
    });
}

#[tessera]
pub(crate) fn core_message(
    source: Arc<str>,
    on_fork: Option<Callback>,
    /// Shown under the avatar, above the text: the turn's timeline.
    header: Option<RenderSlot>,
    /// Shown under the text in place of the actions: the task status.
    footer: Option<RenderSlot>,
    /// Copy and fork actions; off while the answer is still arriving.
    actions: Option<bool>,
) {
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
        if let Some(header) = header {
            header.render();
            spacer().modifier(Modifier::new().height(Dp(8.0)));
        }
        provide_context(theme.clone(), || message_markdown(source.clone()));
        if let Some(footer) = footer {
            footer.render();
        }
        if !actions.unwrap_or(true) {
            return;
        }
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
pub(crate) fn message_markdown(source: Arc<str>, session: Option<Actor>) {
    let prefs = use_context::<Appearance>()
        .map_or_else(FrontendSettings::default, |a| a.get().settings.get());
    let active_core = match session {
        Some(core) => Some(core),
        None => use_context::<ConversationSession>().map(|c| c.get().0),
    };
    if let Some(core) = active_core {
        browser_linked_markdown(core, source, prefs.wrap_code_blocks);
    } else {
        tessera_markdown::markdown(source)
            .wrap_code_blocks(prefs.wrap_code_blocks)
            .code_block_copy(tessera_markdown::CodeBlockCopy {
                label: I18N.text("message-copy-code"),
                on_copy: CallbackWith::new(|code: Arc<str>| {
                    tessera_platform::clipboard::set_text(&code)
                }),
            });
    }
}

#[tessera]
fn browser_linked_markdown(
    browser_model: Model<BrowserModel>,
    core: Actor,
    source: Arc<str>,
    wrap_code_blocks: bool,
) {
    tessera_markdown::markdown(source)
        .wrap_code_blocks(wrap_code_blocks)
        .on_link(move |url: String| {
            if url.starts_with("http://") || url.starts_with("https://") {
                let _ = open_user_tab(browser_model, core, &url);
            }
        })
        .code_block_copy(tessera_markdown::CodeBlockCopy {
            label: I18N.text("message-copy-code"),
            on_copy: CallbackWith::new(|code: Arc<str>| {
                tessera_platform::clipboard::set_text(&code)
            }),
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
    use std::time::Duration;
    use tessera_ui::time::Instant;

    use tessera_components::{ComponentsPackage, md3::theme::material_theme};
    use tessera_ui::{EntryPoint, accesskit::Role, headless::HeadlessConfig};

    use super::{
        Body, CallbackWith, Dp, InlineEditor, TextInputController, TurnKey, column, core_message,
        remember, user_message,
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
                        (
                            (TurnKey::Local(0), 0),
                            Body::from("User message".to_owned()).into(),
                        ),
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
            crate::fonts::with_text_font(|| {
                material_theme()
                    .theme(|| {
                        crate::fonts::theme(
                            dl_backend::FrontendSettings::default().monet_seed,
                            false,
                        )
                    })
                    .child(|| {
                        core_message("# Foo *bar*\n\n# Foo *bar*\u{3000}X".into());
                    });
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
                                (
                                    (TurnKey::Local(0), 0),
                                    Body::from("Owner message".to_owned()).into(),
                                ),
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

#[derive(Clone, PartialEq, Eq)]
enum AttachmentSource {
    Local {
        request: dl_backend::Request,
        follow: Option<usize>,
    },
    Inherited {
        core: Actor,
        point: ForkPoint,
    },
}

#[tessera]
fn user_message(
    message: Message,
    editor: InlineEditor,
    commit: CommitEdit,
    editable: Option<bool>,
    on_fork: Option<Callback>,
    core: Option<Actor>,
) {
    let editable = editable.unwrap_or(true);
    let source = core.map(|core| {
        let ((turn_key, n), _) = &message;
        match *turn_key {
            TurnKey::Local(local_key) => AttachmentSource::Local {
                request: dl_backend::Request::root(core, local_key),
                follow: n.checked_sub(1),
            },
            TurnKey::Inherited(_) => AttachmentSource::Inherited {
                core,
                point: ForkPoint::Owner {
                    key: *turn_key,
                    ordinal: *n,
                },
            },
        }
    });
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let prefs = use_context::<Appearance>()
        .map_or_else(FrontendSettings::default, |a| a.get().settings.get());
    let style = chat_style(theme.typography.body_large, prefs);
    let text_height = remember(|| None::<Px>);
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
                let source = source.clone();
                let line_height = style.line_height.unwrap_or(Dp(style.font_size.0 * 1.2));
                let one_line_px = line_height.to_pixels_f32().ceil() as i32;
                // Use measured text so soft wraps and font scaling change the shape too.
                let shape = if !content.text.is_empty()
                    && content.attachments.is_empty()
                    && content.constraints.is_empty()
                    && text_height.get() == Some(Px(one_line_px))
                {
                    Shape::CAPSULE
                } else {
                    theme.shapes.extra_large
                };
                surface()
                    .modifier(Modifier::new().constrain(Some(message_width()), None))
                    .shape(shape)
                    .style(theme.color_scheme.surface_container_high.into())
                    .block_input(false)
                    .child(move || {
                        let content = content.clone();
                        let source = source.clone();
                        column()
                            .modifier(Modifier::new().padding_symmetric(Dp(20.0), Dp(12.0)))
                            .children(move || {
                                if !content.text.is_empty() {
                                    text(content.text.clone())
                                        .modifier(Modifier::new().on_layout_size_changed(
                                            move |size: PxSize| {
                                                text_height.set_if_changed(Some(size.height));
                                            },
                                        ))
                                        .style(style)
                                        .color(theme.color_scheme.on_surface);
                                }
                                message_metadata(content.clone()).source_optional(source.clone());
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
fn message_metadata(body: Arc<Body>, source: Option<AttachmentSource>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    for &id in &body.attachments {
        let source = source.clone();
        tessera_ui::key(id, move || {
            attachment_view(id).source_optional(source.clone());
        });
    }
    for constraint in &body.constraints {
        text(constraint.clone()).style(theme.typography.body_medium);
    }
}

/// A text attachment: a chip that expands its content inline.
#[tessera]
fn attachment_view(id: u64, source: Option<AttachmentSource>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let content = remember(|| None::<Result<String, String>>);
    let open = content.with(Option::is_some);
    let label = attachment_label(id);
    let chip = chip()
        .filter(label.clone())
        .selected(open)
        .leading_icon(outlined::ATTACH_FILE_SVG)
        .accessibility_label(label);
    match source {
        Some(source) => {
            chip.on_click(move || {
                if open {
                    content.set(None);
                } else {
                    let loaded = with_backend(|b| match &source {
                        AttachmentSource::Local { request, follow } => {
                            b.attachment(request, *follow, id)
                        }
                        AttachmentSource::Inherited { core, point } => {
                            b.turn_attachment(*core, *point, id)
                        }
                    })
                    .map_err(|e| e.to_string());
                    content.set(Some(loaded));
                }
            });
        }
        None => {
            chip.enabled(false);
        }
    }
    match content.get() {
        Some(Ok(body)) => {
            surface()
                .modifier(Modifier::new().constrain(Some(message_width()), None))
                .shape(theme.shapes.medium)
                .style(theme.color_scheme.surface_container_lowest.into())
                .child(move || {
                    let body = body.clone();
                    lazy_column()
                        .modifier(Modifier::new().constrain(
                            None,
                            Some(AxisConstraint::new(Dp::ZERO.into(), Some(Dp(240.0).into()))),
                        ))
                        .items(1, move |_| {
                            text(body.clone())
                                .modifier(Modifier::new().padding_all(Dp(12.0)))
                                .style(theme.typography.body_small)
                                .color(theme.color_scheme.on_surface);
                        });
                });
        }
        Some(Err(reason)) => {
            text(I18N.format("drawer-error", [("reason", reason.into())]))
                .style(theme.typography.body_small)
                .color(theme.color_scheme.error);
        }
        None => {}
    }
}

/// Fades a newly arrived row in once; rows present at load render as is.
#[tessera]
fn appear(animate: bool, content: RenderSlot) {
    let progress = remember(|| if animate { 0.0_f32 } else { 1.0 });
    if progress.get() < 1.0 {
        launch_once(async move {
            const DURATION: f32 = 0.3;
            let start = tessera_ui::with_frame_time(|now| now).await;
            loop {
                let done = tessera_ui::with_frame_time(|now| {
                    let t =
                        (now.saturating_duration_since(start).as_secs_f32() / DURATION).min(1.0);
                    // Emphasized decelerate.
                    progress.set(1.0 - (1.0 - t).powi(3));
                    t >= 1.0
                })
                .await;
                if done {
                    break;
                }
            }
        });
    }
    let value = progress.get();
    let mut modifier = Modifier::new().fill_max_width();
    if value < 1.0 {
        modifier = modifier.alpha(value);
    }
    boxed()
        .modifier(modifier)
        .children(move || content.render());
}

/// A running task shows only a centered loading indicator; a failed or
/// stopped one says so.
#[tessera]
fn task_status(state: TaskState, generating: bool) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    if generating {
        let label = I18N.text("task-thinking");
        boxed()
            .modifier(Modifier::new().fill_max_width().semantics(SemanticsArgs {
                role: Some(Role::Status),
                label: Some(label),
                ..Default::default()
            }))
            .alignment(Alignment::Center)
            .children(move || {
                loading_indicator().modifier(Modifier::new().size(Dp(40.0), Dp(40.0)));
            });
        return;
    }
    if let Some(key) = match state {
        TaskState::Queued => Some("task-queued"),
        TaskState::Waiting(key) => Some(key),
        TaskState::Working | TaskState::Mailbox => return,
        _ => None,
    } {
        text(I18N.text(key))
            .style(theme.typography.body_small)
            .color(scheme.on_surface_variant);
        return;
    }
    let failed = matches!(state, TaskState::Failed(_) | TaskState::Retrying { .. });
    let label = match &state {
        TaskState::Failed(reason) => {
            I18N.format("task-failed", [("reason", reason.clone().into())])
        }
        TaskState::Retrying { attempt, reason } => I18N.format(
            "task-retrying",
            [
                ("attempt", (*attempt as i64).into()),
                ("reason", reason.clone().into()),
            ],
        ),
        _ => I18N.text("task-stopped"),
    };
    row()
        .modifier(Modifier::new().fill_max_width().semantics(SemanticsArgs {
            role: Some(if failed { Role::Alert } else { Role::Status }),
            label: Some(label.clone()),
            ..Default::default()
        }))
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            icon()
                .painter(if failed {
                    outlined::ERROR_SVG
                } else {
                    outlined::STOP_CIRCLE_SVG
                })
                .size(Dp(20.0))
                .tint(if failed {
                    scheme.error
                } else {
                    scheme.on_surface_variant
                });
            spacer().modifier(Modifier::new().width(Dp(8.0)));
            text(label.clone())
                .modifier(Modifier::new().weight(1.0))
                .style(theme.typography.body_medium)
                .color(if failed {
                    scheme.error
                } else {
                    scheme.on_surface_variant
                });
        });
}

/// The agent block of a turn that has no committed answer: avatar, the steps
/// so far, live reasoning, the answer as it arrives, then the task status.
/// New answer text is revealed at a pace that catches up with the backlog, so
/// bursts from the provider read as a steady stream.
#[tessera]
fn pending_answer(
    text: String,
    thinking: String,
    state: TaskState,
    steps: Option<Arc<Vec<dl_backend::TraceStep>>>,
    detail: State<Option<crate::timeline::ToolDetail>>,
    generating: bool,
) {
    let target = text.chars().count();
    let shown = remember(|| 0.0_f32);
    tessera_ui::launch(target, async move {
        let mut last = tessera_ui::with_frame_time(|now| now).await;
        loop {
            let done = tessera_ui::with_frame_time(|now| {
                let dt = now.saturating_duration_since(last).as_secs_f32().min(0.05);
                last = now;
                let current = shown.get();
                let backlog = target as f32 - current;
                if backlog <= 0.0 {
                    return true;
                }
                // At least 60 chars/s; drain any backlog within ~0.4 s.
                let step = (backlog / 0.4).max(60.0) * dt;
                shown.set((current + step).min(target as f32));
                false
            })
            .await;
            if done {
                break;
            }
        }
    });
    let visible: String = text.chars().take(shown.get() as usize).collect();
    let message = core_message(visible.into())
        .actions(false)
        .footer(move || task_status(state.clone(), generating));
    if steps.is_some() || !thinking.is_empty() {
        message.header(move || {
            let steps = steps.clone();
            let thinking = thinking.clone();
            column()
                .modifier(Modifier::new().fill_max_width())
                .children(move || {
                    if let Some(steps) = steps.clone() {
                        crate::timeline::timeline_card(steps, detail);
                        if !thinking.is_empty() {
                            spacer().modifier(Modifier::new().height(Dp(8.0)));
                        }
                    }
                    if !thinking.is_empty() {
                        crate::timeline::live_thinking(thinking.clone());
                    }
                });
        });
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Follow {
    active: bool,
    /// Last observed scroll offset, to tell user scrolling from growth.
    position: f32,
}

// Allow a physical pixel of rounding at the end of the list.
const FOLLOW_EPSILON: f32 = 1.0;

impl Follow {
    fn observe(self, position: f32, below: f32) -> Self {
        let active = if position > self.position + 0.5 {
            // Moving toward older messages takes precedence over proximity
            // to the bottom, even on the first frame of an animated scroll.
            false
        } else {
            self.active || below <= FOLLOW_EPSILON
        };
        Self { active, position }
    }
}

/// Reserves space for the floating footer at the end of the scroll, without
/// shortening the viewport. The top of this spacer marks the readable end.
#[tessera]
fn bottom_sentinel(
    scroll: State<LazyListController>,
    viewport_scroll: State<ScrollableController>,
    viewport: State<f32>,
    footer_height: State<Px>,
    follow: State<Follow>,
) {
    let inset = footer_height.get();
    spacer().modifier(
        Modifier::new()
            .height(Dp(Dp::from(inset).0 + 1.0))
            .on_layout_coordinates(move |c: LayoutCoordinates| {
                let end = c.window_bounds().y;
                let viewport_end = viewport.get();
                if viewport_end <= 0.0 {
                    return;
                }
                let bottom = viewport_end - inset.0 as f32;
                let below = end - bottom;
                // Read the viewport controller rather than LazyListController's
                // build-time sync copy: wheel smoothing moves the viewport
                // between builds, and comparing its stale position would
                // misread the user's scroll up as content growth.
                let position = viewport_scroll.with(|s| s.child_position().y);
                let mut next = follow.get().observe(position, below);
                if next.active && below > FOLLOW_EPSILON {
                    let offset = Px((-position + below).round() as i32);
                    scroll.with_mut(|s| {
                        s.scroll_to(Dp::ZERO, Dp::from(offset));
                    });
                    next.position = -offset.to_f32();
                }
                follow.set_if_changed(next);
            }),
    );
}

#[cfg(test)]
mod follow_tests {
    use super::Follow;

    #[test]
    fn scrolling_up_leaves_bottom_follow_even_within_rounding_tolerance() {
        let following = Follow {
            active: true,
            position: -100.0,
        };
        assert!(
            following.observe(-100.0, 12.0).active,
            "content growth still follows"
        );
        let detached = following.observe(-99.0, 1.0);
        assert!(
            !detached.active,
            "the first upward scroll must not snap back"
        );
        let reading = detached.observe(-96.0, 4.0).observe(-96.0, 12.0);
        assert!(!reading.active, "new output must not pull a reader back");
        assert!(
            reading.observe(-108.0, 0.0).active,
            "returning to the end resumes follow"
        );
    }
}
