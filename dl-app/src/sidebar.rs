use crate::{
    app::safe_dialog,
    host::{DirectoryUpdates, edit_directory},
    profile::drawer_footer,
    res::I18N,
};
use dl_backend::{
    Actor, Backend, ForkPoint, Project, ProjectId, Session, SessionBinding, SessionStatus,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tessera_components::{
    alignment::{CrossAxisAlignment, MainAxisAlignment},
    boxed::boxed,
    column::column,
    flow_row::flow_row,
    md3::{
        button::{ButtonVariant, button},
        dialog::{DialogController, basic_dialog},
        icon::icon,
        icon_button::{IconButtonSize, icon_button},
        lazy_list::{LazyListController, lazy_column},
        list_item::list_item,
        material_icons::{filled, outlined},
        menus::{MenuController, menu_anchor, menu_item},
        progress::linear_progress_indicator,
        scrollable::ScrollBarBehavior,
        split_buttons::{
            SplitButtonDefaults, SplitButtonSize, split_button_layout, split_leading_button,
            split_trailing_button,
        },
        surface::surface,
        text::text,
        text_field::{TextFieldDefaults, text_field},
        theme::MaterialTheme,
    },
    row::row,
    shape_def::Shape,
    spacer::spacer,
};
use tessera_foundation::modifier::{ModifierExt as _, Padding, SemanticsArgs};
use tessera_ui::{
    Callback, Dp, LayoutCoordinates, Model, ModelInit, Modifier, RenderSlot, State, key,
    modifier::FocusModifierExt as _, remember, tessera, use_context,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum DialogTarget {
    #[cfg(target_os = "android")]
    FolderSession,
    RenameProject(ProjectId),
    RenameSession(Actor),
    MoveSession(Actor),
    Fork(Actor, ForkPoint),
}

pub struct SidebarModel {
    selected: State<Option<Actor>>,
    collapsed: State<BTreeSet<ProjectId>>,
    directory: State<Option<Result<Arc<Directory>, String>>>,
    dialog: State<DialogController>,
    dialog_target: State<Option<DialogTarget>>,
    name: State<String>,
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    picking_folder: State<bool>,
    error: State<Option<String>>,
    scroll: State<LazyListController>,
}

impl ModelInit for SidebarModel {
    fn init() -> Self {
        Self {
            selected: State::new(None),
            collapsed: State::new(BTreeSet::new()),
            directory: State::new(None),
            dialog: State::new(DialogController::new(false)),
            dialog_target: State::new(None),
            name: State::new(String::new()),
            #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
            picking_folder: State::new(false),
            error: State::new(None),
            scroll: State::new(LazyListController::new()),
        }
    }
}

#[derive(PartialEq)]
struct Directory {
    first: Actor,
    projects: Vec<Project>,
    sessions: Vec<Session>,
    groups: BTreeMap<SessionBinding, Vec<usize>>,
    transitions: BTreeMap<Actor, RowTransition>,
}

#[derive(Clone, Copy, PartialEq)]
struct RowTransition {
    start: tessera_ui::time::Instant,
    from: f32,
    entering: bool,
}

impl RowTransition {
    fn duration(self) -> std::time::Duration {
        std::time::Duration::from_millis(if self.entering { 300 } else { 220 })
    }
    fn fraction(self, now: tessera_ui::time::Instant) -> f32 {
        let t = (now.saturating_duration_since(self.start).as_secs_f32()
            / self.duration().as_secs_f32())
        .min(1.0);
        if self.entering {
            1.0 - (1.0 - self.from) * (1.0 - t).powi(3)
        } else {
            self.from * (1.0 - t * t * (3.0 - 2.0 * t))
        }
    }
}

impl Directory {
    fn from_snapshot(
        crate::host::Snapshot {
            first,
            projects,
            mut sessions,
        }: crate::host::Snapshot,
        previous: Option<&Self>,
    ) -> Self {
        let now = tessera_ui::time::Instant::now();
        let mut transitions = BTreeMap::new();
        sessions.retain(|s| {
            let active = s.status == SessionStatus::Active;
            let Some(prev) = previous else {
                return active;
            };
            let prior = prev
                .sessions
                .binary_search_by_key(&s.core, |row| row.core)
                .ok();
            let was_active =
                prior.is_some_and(|i| prev.sessions[i].status == SessionStatus::Active);
            let old = prev.transitions.get(&s.core).copied();
            let transition = if active != was_active {
                Some(RowTransition {
                    start: now,
                    entering: active,
                    from: old.map_or(f32::from(was_active), |m| m.fraction(now)),
                })
            } else {
                old.filter(|m| now < m.start + m.duration())
            };
            if let Some(m) = transition {
                transitions.insert(s.core, m);
            }
            active || transition.is_some()
        });
        let mut groups = BTreeMap::<SessionBinding, Vec<usize>>::new();
        for (i, s) in sessions.iter().enumerate() {
            groups.entry(s.binding).or_default().push(i);
        }
        Self {
            first,
            projects,
            sessions,
            groups,
            transitions,
        }
    }
}

impl SidebarModel {
    pub async fn load(model: Model<Self>, DirectoryUpdates(mut changes): DirectoryUpdates) {
        let state = model.with(|m| m.directory);
        loop {
            let snapshot = changes.borrow_and_update().clone();
            let previous = state.with(|s| s.as_ref().and_then(|r| r.as_ref().ok()).cloned());
            let result = match snapshot {
                Ok(snapshot) => Ok(tessera_ui::on(tessera_ui::Dispatcher::Default, async move {
                    Arc::new(Directory::from_snapshot(
                        (*snapshot).clone(),
                        previous.as_deref(),
                    ))
                })
                .await),
                Err(e) => Err(e),
            };
            if changes.has_changed().unwrap_or(false) {
                continue;
            }
            let deadline = result
                .as_ref()
                .ok()
                .and_then(|d| d.transitions.values().map(|m| m.start + m.duration()).min());
            model.with(|m| match &result {
                Ok(d) => m.select_active(&d.sessions, d.first),
                Err(_) => {
                    m.selected.set_if_changed(None);
                }
            });
            state.set(Some(result));
            // Retire outgoing rows even when the feed is idle or the row is offscreen.
            if let Some(end) = deadline {
                match tokio::time::timeout(
                    end.saturating_duration_since(tessera_ui::time::Instant::now()),
                    changes.changed(),
                )
                .await
                {
                    Ok(Err(_)) => break,
                    _ => continue,
                }
            }
            if changes.changed().await.is_err() {
                break;
            }
        }
    }
    pub fn current_title(&self) -> Option<String> {
        let id = self.selection()?;
        self.directory.with(|d| {
            let sessions = &d.as_ref()?.as_ref().ok()?.sessions;
            sessions
                .binary_search_by_key(&id, |s| s.core)
                .ok()
                .map(|i| sessions[i].title.clone())
        })
    }
    pub(crate) fn selection(&self) -> Option<Actor> {
        self.selected.get()
    }
    fn select_active(&self, sessions: &[Session], first: Actor) {
        let valid = self.selection().is_some_and(|id| {
            sessions
                .binary_search_by_key(&id, |s| s.core)
                .is_ok_and(|i| sessions[i].status == SessionStatus::Active)
        });
        if !valid {
            self.selected.set(Some(first));
        }
    }
}

fn run<T>(
    model: Model<SidebarModel>,
    operation: impl FnOnce(&mut Backend) -> anyhow::Result<T>,
) -> Option<T> {
    match edit_directory(operation) {
        Ok((v, snapshot)) => {
            model.with(|m| {
                if let Some(snapshot) = snapshot {
                    m.select_active(&snapshot.sessions, snapshot.first);
                } else {
                    m.selected.set_if_changed(None);
                }
                m.error.set(None);
            });
            Some(v)
        }
        Err(e) => {
            model.with(|m| m.error.set(Some(e.to_string())));
            None
        }
    }
}

fn open_dialog(model: Model<SidebarModel>, target: DialogTarget, initial: String) {
    model.with(|m| {
        m.error.set(None);
        m.name.set(initial);
        m.dialog_target.set(Some(target));
        m.dialog.with_mut(DialogController::open);
    });
}

pub(crate) fn request_fork(model: Model<SidebarModel>, source: Actor, point: ForkPoint) {
    if model.with(SidebarModel::selection) == Some(source) {
        open_dialog(model, DialogTarget::Fork(source, point), String::new());
    }
}

fn confirm_fork(model: Model<SidebarModel>, source: Actor, point: ForkPoint, close: Callback) {
    let target = DialogTarget::Fork(source, point);
    if !model
        .with(|m| m.dialog_target.get() == Some(target) && m.dialog.with(DialogController::is_open))
    {
        return;
    }
    if let Some(fresh) = run(model, |backend| backend.fork_session(source, point)) {
        close.call();
        model.with(|m| m.selected.set(Some(fresh)));
    }
}

fn create_session(model: Model<SidebarModel>, binding: SessionBinding, close: Callback) {
    if let Some(id) = run(model, |backend| backend.new_session(binding)) {
        select_new_session(model, binding, id);
        close.call();
    }
}

fn select_new_session(model: Model<SidebarModel>, binding: SessionBinding, id: Actor) {
    model.with(|m| {
        m.selected.set(Some(id));
        if let SessionBinding::Folder(project) = binding {
            m.collapsed.with_mut(|ids| ids.remove(&project));
        }
    });
}

#[cfg(target_os = "android")]
fn create_folder_session(model: Model<SidebarModel>, path: std::path::PathBuf, close: Callback) {
    use anyhow::Context as _;
    if let Some((binding, session)) = run(model, |backend| {
        let folder = path.to_str().context("Folder path is not UTF-8")?;
        let existing = backend.projects().into_iter().find(|p| p.folder == folder);
        let project = match existing {
            Some(project) => project.id,
            None => {
                let home = crate::android::guest_home()?.canonicalize()?;
                let name = if path == home {
                    "root"
                } else {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(folder)
                };
                backend.create_project(name.into(), folder.into())?
            }
        };
        let binding = SessionBinding::Folder(project);
        Ok((binding, backend.new_session(binding)?))
    }) {
        select_new_session(model, binding, session);
        close.call();
    }
}

fn open_folder_picker(model: Model<SidebarModel>, close: Callback) {
    #[cfg(target_os = "android")]
    {
        close.call();
        open_dialog(model, DialogTarget::FolderSession, String::new());
    }
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    model.with(|m| m.picking_folder.set(true));
    let _ = (model, close);
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
async fn pick_project_folder(model: Model<SidebarModel>) {
    let mut picker = rfd::AsyncFileDialog::new()
        .set_title(I18N.text("drawer-choose-folder"))
        .set_can_create_directories(true);
    if let Some(context) = tessera_ui::PluginContext::current() {
        picker = picker.set_parent(context.window());
    }
    if let Some(selected) = picker.pick_folder().await {
        let path = selected.path();
        if let Some(folder) = path.to_str() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or(folder);
            run(model, |backend| {
                backend.create_project(name.into(), folder.into())
            });
        } else {
            model.with(|m| m.error.set(Some(I18N.text("drawer-folder-encoding"))));
        }
    }
    model.with(|m| m.picking_folder.set(false));
}

fn close_dialog(model: Model<SidebarModel>) {
    model.with(|m| {
        m.dialog.with_mut(DialogController::close);
    });
}

#[tessera]
pub fn drawer_body(close: Callback, collapse: Callback, open_settings: Callback, modal: bool) {
    column()
        .modifier(crate::app::safe_content(Modifier::new().fill_max_size()))
        .children(move || {
            let gutter = if modal { Dp(8.0) } else { Dp(12.0) };
            drawer_header(close, collapse, gutter);
            directory_list(close, gutter);
            drawer_footer(Callback::new(move || {
                close.call();
                open_settings.call();
            }));
        });
}

#[tessera]
pub fn dialog_host(model: Model<SidebarModel>) {
    #[cfg(any(windows, target_os = "macos", target_os = "linux"))]
    if model.with(|m| m.picking_folder.get()) {
        tessera_ui::launch_once(pick_project_folder(model));
    }
    let (controller, target) = model.with(|m| (m.dialog, m.dialog_target.get()));
    if let Some(target) = target {
        let dismiss = Callback::new(move || close_dialog(model));
        #[cfg(target_os = "android")]
        if target == DialogTarget::FolderSession {
            tessera_components::md3::dialog::dialog(dismiss)
                .controller(controller)
                .full_screen(true)
                .accessibility_label(I18N.text("drawer-choose-folder"))
                .content(move || {
                    crate::folder_tree::folder_tree(
                        dismiss,
                        tessera_ui::CallbackWith::new(move |path| {
                            create_folder_session(model, path, dismiss);
                        }),
                    )
                    .submit_error_optional(model.with(|m| m.error.get()));
                });
            return;
        }
        safe_dialog(dismiss)
            .controller(controller)
            .accessibility_label(I18N.text(dialog_label(target)))
            .content(move || {
                boxed()
                    .modifier(Modifier::new().width(TextFieldDefaults::MIN_WIDTH))
                    .children(move || {
                        key(target, || match target {
                            DialogTarget::MoveSession(id) => {
                                move_session_dialog(id, dismiss);
                            }
                            DialogTarget::Fork(source, point) => {
                                fork_dialog(source, point, dismiss);
                            }
                            _ => {
                                rename_dialog(target, dismiss);
                            }
                        });
                    });
            });
    }
}

// Row chrome shares the create button's outer edge; labels start one inset inside it.
const ROW_LABEL_INSET: Dp = Dp(16.0);
const ROW_ACTION_WIDTH: Dp = IconButtonSize::ExtraSmall.height();

#[tessera]
fn drawer_header(model: Model<SidebarModel>, close: Callback, collapse: Callback, gutter: Dp) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let ready = model.with(|m| m.directory.with(|d| matches!(d, Some(Ok(_)))));
    column()
        .modifier(Modifier::new().fill_max_width().padding(Padding::new(
            gutter,
            Dp(12.0),
            gutter,
            Dp(16.0),
        )))
        .children(move || {
            icon_button()
                .standard()
                .round()
                .icon(filled::MENU_OPEN_SVG)
                .accessibility_label(I18N.text("drawer-close"))
                .on_click_shared(collapse);
            spacer().modifier(Modifier::new().height(Dp(16.0)));
            if let Some(reason) = model.with(|m| m.error.get()) {
                text(I18N.format("drawer-error", [("reason", reason.into())]))
                    .color(theme.color_scheme.error);
            }

            create_actions(
                ready,
                Callback::new(move || create_session(model, SessionBinding::Unbound, close)),
                Callback::new(move || open_folder_picker(model, close)),
            );
        });
}

#[tessera]
pub fn quick_new_session(model: Model<SidebarModel>) {
    icon_button()
        .standard()
        .round()
        .icon(filled::ADD_SVG)
        .enabled(model.with(|m| m.directory.with(|d| matches!(d, Some(Ok(_))))))
        .accessibility_label(I18N.text("workspace-new-session"))
        .on_click(move || create_session(model, SessionBinding::Unbound, Callback::noop()));
}

#[tessera]
fn directory_list(model: Model<SidebarModel>, close: Callback, gutter: Dp) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let directory = model.with(|m| m.directory.get());
    let list = lazy_column()
        .modifier(Modifier::new().weight(1.0).fill_max_width())
        .content_padding(gutter)
        .scrollbar_behavior(ScrollBarBehavior::Hidden)
        .controller(model.with(|m| m.scroll));
    let data = match directory {
        None => {
            list.item_with_key("loading", || {
                linear_progress_indicator()
                    .modifier(Modifier::new().fill_max_width())
                    .accessibility_label(I18N.text("drawer-loading"))
            });
            return;
        }
        Some(Err(reason)) => {
            list.item_with_key("error", move || {
                text(I18N.format("drawer-unavailable", [("reason", reason.clone().into())]))
                    .color(theme.color_scheme.error)
            });
            return;
        }
        Some(Ok(data)) => data,
    };
    let add_sessions = |binding: SessionBinding, progress: f32| {
        if let Some(indices) = data.groups.get(&binding) {
            let keys = Arc::clone(&data);
            let rows = Arc::clone(&data);
            let extent = indices.len() as f64 * f64::from(progress);
            list.items_with_key(
                extent.ceil() as usize,
                move |i| ("session", keys.sessions[keys.groups[&binding][i]].core),
                move |i| {
                    let fraction = (extent - i as f64).min(1.0);
                    let session = rows.sessions[rows.groups[&binding][i]].clone();
                    let transition = rows.transitions.get(&session.core).copied();
                    animated_session(session, fraction as f32, close)
                        .transition_optional(transition);
                },
            );
        }
    };
    let collapsed = model.with(|m| m.collapsed.get());
    for (i, project) in data.projects.iter().enumerate() {
        let id = project.id;
        let rows = Arc::clone(&data);
        let expanded = !collapsed.contains(&id);
        let progress = key(("folder-motion", id), || {
            let target = f32::from(expanded);
            let motion = remember(|| FolderMotion::at(target));
            tessera_ui::launch(expanded, animate_folder(motion, target));
            motion.with(|m| m.position.clamp(0.0, 1.0))
        });
        list.item_with_key(("project", id), move || {
            project_heading(rows.projects[i].clone(), expanded, progress, close)
        });
        if progress > 0.0 {
            add_sessions(SessionBinding::Folder(id), progress);
        }
    }
    add_sessions(SessionBinding::Unbound, 1.0);
}

#[derive(Clone, Copy)]
struct FolderMotion {
    position: f32,
    velocity: f32,
}

#[tessera]
fn animated_session(
    session: Session,
    folder_fraction: f32,
    close: Callback,
    transition: Option<RowTransition>,
) {
    let presence = if let Some(m) = transition {
        key((m.start, m.entering), || {
            let value = remember(|| m.fraction(tessera_ui::time::Instant::now()));
            tessera_ui::launch_once(async move {
                loop {
                    let done = tessera_ui::with_frame_time(|now| {
                        value.set(m.fraction(now));
                        now >= m.start + m.duration()
                    })
                    .await;
                    if done {
                        break;
                    }
                }
            });
            value.get()
        })
    } else {
        1.0
    };
    let fraction = presence * folder_fraction;
    let mut frame = Modifier::new().fill_max_width();
    if fraction < 1.0 {
        frame = frame
            .height(Dp(48.0 * f64::from(fraction)))
            .clip_to_bounds()
            .alpha(fraction);
    }
    boxed()
        .modifier(frame)
        .children(move || session_item(session.clone(), close));
}

impl FolderMotion {
    fn at(position: f32) -> Self {
        Self {
            position,
            velocity: 0.0,
        }
    }
}

async fn animate_folder(motion: State<FolderMotion>, target: f32) {
    use tessera_ui::with_frame_time;

    let from = motion.get();
    if from.position == target && from.velocity == 0.0 {
        return;
    }
    // Sample a critically damped spring analytically. Retargeting starts with
    // the last rendered velocity as well as the position, even mid-reversal.
    let rate = if target == 1.0 { 23.0 } else { 30.0 };
    let offset = from.position - target;
    let slope = from.velocity + rate * offset;
    let start = with_frame_time(|now| now).await;
    loop {
        let done = with_frame_time(|now| {
            let t = now.saturating_duration_since(start).as_secs_f32();
            let decay = (-rate * t).exp();
            let displacement = (offset + slope * t) * decay;
            let velocity = slope * decay - rate * displacement;
            let settled = displacement.abs() < 0.0005 && velocity.abs() < 0.02;
            motion.set(if settled {
                FolderMotion::at(target)
            } else {
                FolderMotion {
                    position: target + displacement,
                    velocity,
                }
            });
            settled
        })
        .await;
        if done {
            break;
        }
    }
}

#[tessera]
fn create_actions(enabled: bool, new_session: Callback, new_project: Callback) {
    let menu = remember(MenuController::new);
    let anchor = remember(LayoutCoordinates::default);
    menu_anchor()
        .controller(menu)
        .window_anchor(anchor)
        .anchor_content(move || {
            split_button_layout()
                .modifier(Modifier::new().on_layout_coordinates(move |coords| {
                    anchor.set_if_changed(coords);
                }))
                .leading_button(move || {
                    split_leading_button()
                        .enabled(enabled)
                        .on_click_shared(new_session)
                        .accessibility_label(I18N.text("workspace-new-session"))
                        .content(|| {
                            icon().painter(filled::ADD_SVG);
                            spacer().modifier(
                                Modifier::new().width(SplitButtonDefaults::icon_spacing(
                                    SplitButtonSize::Small,
                                )),
                            );
                            text(I18N.text("workspace-new-session"));
                        });
                })
                .trailing_button(move || {
                    split_trailing_button()
                        .enabled(
                            enabled
                                && cfg!(any(
                                    windows,
                                    target_os = "macos",
                                    target_os = "linux",
                                    target_os = "android"
                                )),
                        )
                        .expanded(menu.with(MenuController::is_open))
                        .accessibility_label(I18N.text("drawer-create-options"))
                        .on_click(move || menu.with_mut(MenuController::toggle))
                        .content(|| icon().painter(filled::EXPAND_MORE_SVG));
                });
        })
        .menu_content(move |scope| {
            menu_item()
                .menu(scope)
                .label(I18N.text(if cfg!(target_os = "android") {
                    "drawer-new-folder-session"
                } else {
                    "drawer-new-project"
                }))
                .on_click_shared(new_project);
        });
}

#[derive(Clone, Copy, PartialEq)]
enum EntryKind {
    Folder { expanded: bool, progress: f32 },
    Session { nested: bool, selected: bool },
}

#[tessera]
fn directory_entry(
    kind: EntryKind,
    label: String,
    activate: Callback,
    actions: RenderSlot,
    enabled: Option<bool>,
) {
    const ICON: Dp = Dp(20.0);
    const GAP: Dp = Dp(8.0);
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let selected = matches!(kind, EntryKind::Session { selected: true, .. });
    let shape = match kind {
        EntryKind::Session { .. } => Shape::CAPSULE,
        EntryKind::Folder { .. } => theme.shapes.small,
    };
    let foreground = if selected {
        scheme.on_secondary_container
    } else {
        scheme.on_surface
    };
    let background = if selected {
        scheme.secondary_container
    } else {
        tessera_ui::Color::TRANSPARENT
    };
    surface()
        .modifier(Modifier::new().fill_max_width().semantics(match kind {
            EntryKind::Folder { expanded, .. } => SemanticsArgs {
                expanded: Some(expanded),
                ..Default::default()
            },
            EntryKind::Session { selected, .. } => SemanticsArgs {
                selected: Some(selected),
                ..Default::default()
            },
        }))
        .shape(shape)
        .style(background.into())
        .enabled(enabled.unwrap_or(true))
        .accessibility_label(label.clone())
        .on_click_shared(activate)
        .child(move || {
            let text_label = label.clone();
            row()
                .modifier(Modifier::new().fill_max_width().padding(Padding::new(
                    ROW_LABEL_INSET,
                    Dp::ZERO,
                    Dp(8.0),
                    Dp::ZERO,
                )))
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    match kind {
                        EntryKind::Folder { progress, .. } => {
                            boxed().modifier(Modifier::new().size(ICON, ICON)).children(
                                move || {
                                    if progress < 1.0 {
                                        icon()
                                            .size(ICON)
                                            .painter(outlined::FOLDER_SVG)
                                            .tint(foreground.with_alpha(1.0 - progress));
                                    }
                                    if progress > 0.0 {
                                        icon()
                                            .size(ICON)
                                            .painter(outlined::FOLDER_OPEN_SVG)
                                            .tint(foreground.with_alpha(progress));
                                    }
                                },
                            );
                        }
                        EntryKind::Session { nested: true, .. } => {
                            spacer().modifier(Modifier::new().size(ICON, ICON));
                        }
                        _ => {
                            spacer().modifier(Modifier::new().size(Dp::ZERO, ICON));
                        }
                    }
                    if !matches!(kind, EntryKind::Session { nested: false, .. }) {
                        spacer().modifier(Modifier::new().width(GAP));
                    }
                    text(text_label.clone())
                        .modifier(Modifier::new().weight(1.0))
                        .single_line(true)
                        .style(theme.typography.label_medium)
                        .color(foreground);
                    actions.render();
                });
        });
}

#[tessera]
fn project_heading(
    model: Model<SidebarModel>,
    project: Project,
    expanded: bool,
    progress: f32,
    close: Callback,
) {
    let menu = remember(MenuController::new);
    let anchor = remember(LayoutCoordinates::default);
    let id = project.id;
    directory_entry(
        EntryKind::Folder { expanded, progress },
        project.name.clone(),
        Callback::new(move || {
            model.with(|m| {
                m.collapsed.with_mut(|ids| {
                    if !ids.remove(&id) {
                        ids.insert(id);
                    }
                })
            });
        }),
        RenderSlot::new(move || {
            let seed = project.name.clone();
            let menu_name = seed.clone();
            icon_button()
                .standard()
                .size(IconButtonSize::ExtraSmall)
                .round()
                .icon(outlined::EDIT_SVG)
                .modifier(Modifier::new().width(ROW_ACTION_WIDTH))
                .accessibility_label(I18N.format(
                    "drawer-new-project-session",
                    [("name", seed.clone().into())],
                ))
                .on_click(move || create_session(model, SessionBinding::Folder(id), close));
            menu_anchor()
                .window_anchor(anchor)
                .controller(menu)
                .anchor_content(move || {
                    icon_button()
                        .standard()
                        .size(IconButtonSize::ExtraSmall)
                        .round()
                        .icon(filled::MORE_VERT_SVG)
                        .modifier(
                            Modifier::new()
                                .width(ROW_ACTION_WIDTH)
                                .on_layout_coordinates(move |c| {
                                    anchor.set_if_changed(c);
                                }),
                        )
                        .accessibility_label(
                            I18N.format("drawer-rename-target", [("name", seed.clone().into())]),
                        )
                        .on_click(move || menu.with_mut(MenuController::open));
                })
                .menu_content(move |scope| {
                    let name = menu_name.clone();
                    menu_item()
                        .menu(scope)
                        .label(I18N.text("drawer-rename"))
                        .on_click(move || {
                            open_dialog(model, DialogTarget::RenameProject(id), name.clone())
                        });
                });
        }),
    );
}

#[tessera]
fn session_item(model: Model<SidebarModel>, session: Session, close: Callback) {
    let active = session.status == SessionStatus::Active;
    let selected = model.with(|m| m.selection() == Some(session.core));
    let menu = remember(MenuController::new);
    let anchor = remember(LayoutCoordinates::default);
    let id = session.core;
    directory_entry(
        EntryKind::Session {
            nested: matches!(session.binding, SessionBinding::Folder(_)),
            selected,
        },
        session.title.clone(),
        Callback::new(move || {
            model.with(|m| {
                m.selected.set(Some(id));
            });
            close.call();
        }),
        RenderSlot::new(move || {
            let title = session.title.clone();
            let menu_name = title.clone();
            menu_anchor()
                .window_anchor(anchor)
                .controller(menu)
                .anchor_content(move || {
                    icon_button()
                        .standard()
                        .enabled(active)
                        .size(IconButtonSize::ExtraSmall)
                        .round()
                        .icon(filled::MORE_VERT_SVG)
                        .modifier(
                            Modifier::new()
                                .width(ROW_ACTION_WIDTH)
                                .on_layout_coordinates(move |c| {
                                    anchor.set_if_changed(c);
                                }),
                        )
                        .accessibility_label(
                            I18N.format("drawer-actions", [("name", title.clone().into())]),
                        )
                        .on_click(move || menu.with_mut(MenuController::open));
                })
                .menu_content(move |scope| {
                    let name = menu_name.clone();
                    menu_item()
                        .menu(scope.clone())
                        .leading_icon(outlined::EDIT_SVG)
                        .label(I18N.text("drawer-rename"))
                        .on_click(move || {
                            open_dialog(model, DialogTarget::RenameSession(id), name.clone())
                        });
                    menu_item()
                        .menu(scope.clone())
                        .leading_icon(outlined::DRIVE_FILE_MOVE_SVG)
                        .label(I18N.text("drawer-move"))
                        .on_click(move || {
                            open_dialog(model, DialogTarget::MoveSession(id), String::new())
                        });
                    menu_item()
                        .menu(scope)
                        .leading_icon(outlined::ARCHIVE_SVG)
                        .label(I18N.text("drawer-archive"))
                        .on_click(move || {
                            run(model, |b| b.archive_session(id));
                        });
                });
        }),
    )
    .enabled(active);
}

#[tessera]
fn move_session_dialog(model: Model<SidebarModel>, id: Actor, close: Callback) {
    basic_dialog()
        .headline(I18N.text("drawer-move"))
        .content(move || {
            choice(id, SessionBinding::Unbound, I18N.text("drawer-ungrouped"));
            for p in model.with(|m| {
                m.directory.with(|d| {
                    d.as_ref()
                        .and_then(|r| r.as_ref().ok())
                        .map(|x| x.projects.clone())
                        .unwrap_or_default()
                })
            }) {
                choice(id, SessionBinding::Folder(p.id), p.name);
            }
            if let Some(reason) = model.with(|m| m.error.get()) {
                text(I18N.format("drawer-error", [("reason", reason.into())]));
            }
        })
        .dismiss_button(move || {
            button()
                .variant(ButtonVariant::Text)
                .on_click_shared(close)
                .child(|| text(I18N.text("drawer-cancel")));
        });
}

#[tessera]
fn fork_dialog(model: Model<SidebarModel>, source: Actor, point: ForkPoint, close: Callback) {
    let error = model.with(|m| m.error.get());
    let theme = use_context::<MaterialTheme>().unwrap().get();
    basic_dialog()
        .headline(I18N.text("message-fork-title"))
        .content(move || {
            text(I18N.text("message-fork-description"));
            if let Some(reason) = &error {
                text(I18N.format("message-fork-error", [("reason", reason.clone().into())]))
                    .color(theme.color_scheme.error);
            }
        })
        .dismiss_button(move || {
            button()
                .variant(ButtonVariant::Text)
                .accessibility_label(I18N.text("drawer-cancel"))
                .on_click_shared(close)
                .child(|| text(I18N.text("drawer-cancel")));
        })
        .confirm_button(move || {
            button()
                .variant(ButtonVariant::Text)
                .accessibility_label(I18N.text("message-fork-confirm"))
                .on_click(move || confirm_fork(model, source, point, close))
                .child(|| text(I18N.text("message-fork-confirm")));
        });
}

#[tessera]
fn rename_dialog(model: Model<SidebarModel>, target: DialogTarget, close: Callback) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    column().children(move || {
        text(I18N.text("drawer-rename"))
            .style(theme.typography.headline_small)
            .color(theme.color_scheme.on_surface);
        spacer().modifier(Modifier::new().height(Dp(16.0)));
        text_field()
            .outlined()
            .modifier(Modifier::new().fill_max_width())
            .label(I18N.text("drawer-name"))
            .initial_text(model.with(|m| m.name.get()))
            .on_change(move |value: String| {
                model.with(|m| m.name.set(value.clone()));
                value
            });
        if let Some(error) = model.with(|m| m.error.get()) {
            text(error).color(theme.color_scheme.error);
        }
        spacer().modifier(Modifier::new().height(Dp(24.0)));
        flow_row()
            .modifier(Modifier::new().fill_max_width())
            .main_axis_alignment(MainAxisAlignment::End)
            .item_spacing(Dp(8.0))
            .line_spacing(Dp(8.0))
            .children(move || {
                button()
                    .variant(ButtonVariant::Text)
                    .on_click_shared(close)
                    .child(|| text(I18N.text("drawer-cancel")));
                button()
                    .enabled(model.with(|m| !m.name.get().trim().is_empty()))
                    .on_click(move || save_name(model, target, close))
                    .child(|| text(I18N.text("drawer-save")));
            });
    });
}

fn dialog_label(target: DialogTarget) -> &'static str {
    match target {
        DialogTarget::MoveSession(_) => "drawer-move",
        DialogTarget::Fork(..) => "message-fork-title",
        #[cfg(target_os = "android")]
        DialogTarget::FolderSession => "drawer-choose-folder",
        _ => "drawer-rename",
    }
}

fn save_name(model: Model<SidebarModel>, target: DialogTarget, close: Callback) {
    let name = model.with(|m| m.name.get());
    if name.trim().is_empty() {
        return;
    }
    let result = run(model, |backend| match target {
        DialogTarget::RenameProject(id) => backend.rename_project(id, name),
        DialogTarget::RenameSession(id) => backend.rename_session(id, name),
        DialogTarget::MoveSession(_) | DialogTarget::Fork(..) => unreachable!(),
        #[cfg(target_os = "android")]
        DialogTarget::FolderSession => unreachable!(),
    });
    if result.is_some() {
        close.call();
    }
}

#[tessera]
fn choice(model: Model<SidebarModel>, session: Actor, binding: SessionBinding, label: String) {
    list_item().headline(label).on_click(move || {
        if run(model, |backend| backend.move_session(session, binding)).is_some() {
            close_dialog(model);
        }
    });
}
