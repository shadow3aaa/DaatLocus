use crate::{
    app::safe_dialog,
    host::{DirectoryUpdates, await_remote_call, edit_directory, with_backend},
    profile::drawer_footer,
    res::I18N,
};
use dl_backend::{
    Actor, Backend, DeviceId, DeviceIdentity, ForkExecution, ForkPoint, PairedDevice, Project,
    ProjectId, Reachability, Session, SessionBinding, SessionRef, SessionStatus, TurnKey,
    UnifiedSession,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment, MainAxisAlignment},
    boxed::boxed,
    column::column,
    flow_row::flow_row,
    md3::{
        button::{ButtonVariant, button},
        chip::chip,
        dialog::{DialogController, basic_dialog},
        icon::icon,
        icon_button::{IconButtonSize, icon_button},
        lazy_list::{LazyListController, lazy_column},
        list_item::list_item,
        material_icons::{filled, outlined},
        menus::{MenuController, MenuPlacement, menu_anchor, menu_item},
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
    modifier::FocusModifierExt as _, remember, spawn_local, tessera, use_context,
};

#[derive(Clone, PartialEq, Eq, Hash)]
enum DialogTarget {
    #[cfg(any(target_os = "android", target_family = "wasm"))]
    FolderSession,
    RenameProject(ProjectId),
    RenameSession(Actor),
    MoveSession(Actor),
    Fork(SessionRef, ForkPoint),
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum SelectedSession {
    Local(Actor),
    Remote(SessionRef),
}

#[derive(Clone, PartialEq, Eq)]
struct RemoteDeviceGroup {
    peer: PairedDevice,
    reachability: Reachability,
    sessions: Vec<UnifiedSession>,
}

pub struct SidebarModel {
    selected: State<Option<SelectedSession>>,
    collapsed: State<BTreeSet<ProjectId>>,
    collapsed_devices: State<BTreeSet<DeviceId>>,
    directory: State<Option<Result<Arc<Directory>, String>>>,
    dialog: State<DialogController>,
    dialog_target: State<Option<DialogTarget>>,
    name: State<String>,
    fork_device: State<Option<DeviceId>>,
    fork_binding: State<SessionBinding>,
    fork_busy: State<bool>,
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
            collapsed_devices: State::new(BTreeSet::new()),
            directory: State::new(None),
            dialog: State::new(DialogController::new(false)),
            dialog_target: State::new(None),
            name: State::new(String::new()),
            fork_device: State::new(None),
            fork_binding: State::new(SessionBinding::Unbound),
            fork_busy: State::new(false),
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
    local_device: DeviceIdentity,
    remote_devices: Vec<RemoteDeviceGroup>,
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
            local_device,
            paired_devices,
            unified_projects,
            unified_sessions,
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
        let remote_devices = paired_devices
            .into_iter()
            .filter(|peer| peer.device_id != local_device.device_id)
            .map(|peer| {
                let peer_sessions: Vec<UnifiedSession> = unified_sessions
                    .iter()
                    .filter(|s| {
                        !s.is_local
                            && s.session_ref.owner == peer.device_id
                            && s.status == SessionStatus::Active
                    })
                    .cloned()
                    .collect();
                let reachability = peer_sessions
                    .first()
                    .map(|s| s.reachability)
                    .or_else(|| {
                        unified_projects
                            .iter()
                            .find(|p| !p.is_local && p.owner == peer.device_id)
                            .map(|p| p.reachability)
                    })
                    .or_else(|| {
                        unified_sessions
                            .iter()
                            .find(|s| !s.is_local && s.session_ref.owner == peer.device_id)
                            .map(|s| s.reachability)
                    })
                    .unwrap_or(Reachability::Offline);
                RemoteDeviceGroup {
                    peer,
                    reachability,
                    sessions: peer_sessions,
                }
            })
            .collect();
        Self {
            first,
            projects,
            sessions,
            groups,
            transitions,
            local_device,
            remote_devices,
        }
    }
}

fn sync_viewed_session(selected: Option<&SelectedSession>) {
    let _ = with_backend(|b| {
        let target = match selected {
            Some(SelectedSession::Local(core)) => Some(b.local_session_ref(*core)),
            Some(SelectedSession::Remote(sref)) => Some(sref.clone()),
            None => None,
        };
        let _ = b.set_viewed_session(target);
        Ok(())
    });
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
                Ok(d) => m.select_active(&d.sessions, &d.remote_devices, d.first),
                Err(_) => {
                    m.selected.set_if_changed(None);
                }
            });
            state.set(Some(result));
            // Retire outgoing rows even when the feed is idle or the row is offscreen.
            if let Some(end) = deadline {
                let wait = end.saturating_duration_since(tessera_ui::time::Instant::now());
                let mut timer = std::pin::pin!(tessera_ui::sleep(wait));
                let mut changed = std::pin::pin!(changes.changed());
                let outcome = std::future::poll_fn(|cx| {
                    if let std::task::Poll::Ready(res) =
                        std::future::Future::poll(changed.as_mut(), cx)
                    {
                        return std::task::Poll::Ready(Some(res));
                    }
                    if std::future::Future::poll(timer.as_mut(), cx).is_ready() {
                        return std::task::Poll::Ready(None);
                    }
                    std::task::Poll::Pending
                })
                .await;
                match outcome {
                    Some(Err(_)) => break,
                    _ => continue,
                }
            }
            if changes.changed().await.is_err() {
                break;
            }
        }
    }

    pub fn current_title(&self) -> Option<String> {
        match self.selected.get()? {
            SelectedSession::Local(id) => self.directory.with(|d| {
                let sessions = &d.as_ref()?.as_ref().ok()?.sessions;
                sessions
                    .binary_search_by_key(&id, |s| s.core)
                    .ok()
                    .map(|i| sessions[i].title.clone())
            }),
            SelectedSession::Remote(sref) => self.directory.with(|d| {
                let groups = &d.as_ref()?.as_ref().ok()?.remote_devices;
                groups
                    .iter()
                    .flat_map(|g| g.sessions.iter())
                    .find(|s| s.session_ref == sref)
                    .map(|s| s.title.clone())
            }),
        }
    }

    pub(crate) fn selection(&self) -> Option<Actor> {
        match self.selected.get() {
            Some(SelectedSession::Local(core)) => Some(core),
            _ => None,
        }
    }

    pub(crate) fn selected_remote(&self) -> Option<UnifiedSession> {
        let SelectedSession::Remote(sref) = self.selected.get()? else {
            return None;
        };
        self.directory.with(|d| {
            let groups = &d.as_ref()?.as_ref().ok()?.remote_devices;
            groups
                .iter()
                .flat_map(|g| g.sessions.iter())
                .find(|s| s.session_ref == sref)
                .cloned()
        })
    }

    fn select_active(
        &self,
        sessions: &[Session],
        remote_devices: &[RemoteDeviceGroup],
        first: Actor,
    ) {
        let valid = match self.selected.get() {
            Some(SelectedSession::Local(id)) => sessions
                .binary_search_by_key(&id, |s| s.core)
                .is_ok_and(|i| sessions[i].status == SessionStatus::Active),
            Some(SelectedSession::Remote(sref)) => remote_devices
                .iter()
                .flat_map(|g| g.sessions.iter())
                .any(|s| s.session_ref == sref),
            None => false,
        };
        if !valid {
            let next = SelectedSession::Local(first);
            sync_viewed_session(Some(&next));
            self.selected.set(Some(next));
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
                    let temp = Directory::from_snapshot((*snapshot).clone(), None);
                    m.select_active(&temp.sessions, &temp.remote_devices, temp.first);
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
        m.fork_busy.set(false);
        m.dialog_target.set(Some(target));
        m.dialog.with_mut(DialogController::open);
    });
}

pub(crate) fn request_fork(model: Model<SidebarModel>, source: Actor, point: ForkPoint) {
    if model.with(SidebarModel::selection) != Some(source) {
        return;
    }
    let Ok((source_ref, local_id, default_binding)) = with_backend(|b| {
        let local_id = b.local_device().device_id;
        let binding = b
            .session_records()
            .into_iter()
            .find(|s| s.core == source)
            .map_or(SessionBinding::Unbound, |s| s.binding);
        Ok((b.local_session_ref(source), local_id, binding))
    }) else {
        return;
    };
    model.with(|m| {
        m.fork_device.set(Some(local_id));
        m.fork_binding.set(default_binding);
    });
    open_dialog(model, DialogTarget::Fork(source_ref, point), String::new());
}

fn request_remote_migrate(model: Model<SidebarModel>, remote: UnifiedSession) {
    let Ok(local_id) = with_backend(|b| Ok(b.local_device().device_id)) else {
        return;
    };
    model.with(|m| {
        m.fork_device.set(Some(local_id));
        m.fork_binding.set(SessionBinding::Unbound);
    });
    let point = ForkPoint::Owner {
        key: TurnKey::Local(0),
        ordinal: 0,
    };
    open_dialog(
        model,
        DialogTarget::Fork(remote.session_ref, point),
        remote.title,
    );
}

fn apply_forked_selection(
    model: Model<SidebarModel>,
    new_ref: SessionRef,
    binding: SessionBinding,
) {
    let is_local =
        with_backend(|b| Ok(b.local_device().device_id == new_ref.owner)).unwrap_or(false);
    let _ = edit_directory(|_| Ok(()));
    let next = if is_local {
        if let SessionBinding::Folder(project) = binding {
            model.with(|m| {
                m.collapsed.with_mut(|ids| {
                    ids.remove(&project);
                });
            });
        }
        SelectedSession::Local(new_ref.core)
    } else {
        model.with(|m| {
            m.collapsed_devices.with_mut(|ids| {
                ids.remove(&new_ref.owner);
            });
        });
        SelectedSession::Remote(new_ref)
    };
    sync_viewed_session(Some(&next));
    model.with(|m| m.selected.set(Some(next)));
}

fn confirm_fork(
    model: Model<SidebarModel>,
    source_ref: SessionRef,
    point: ForkPoint,
    close: Callback,
) {
    let target = DialogTarget::Fork(source_ref.clone(), point);
    if !model.with(|m| {
        m.dialog_target.get() == Some(target.clone())
            && m.dialog.with(DialogController::is_open)
            && !m.fork_busy.get()
    }) {
        return;
    }
    let (target_device_opt, target_binding, custom_title) = model.with(|m| {
        let raw = m.name.get();
        let trimmed = raw.trim();
        (
            m.fork_device.get(),
            m.fork_binding.get(),
            (!trimmed.is_empty()).then(|| trimmed.to_owned()),
        )
    });
    let dispatch_res = with_backend(|b| {
        let local_id = b.local_device().device_id;
        let target_device = target_device_opt.unwrap_or_else(|| local_id.clone());
        // Fast local path when source & target are both this device, unmoved, and untitled.
        if source_ref.owner == local_id
            && target_device == local_id
            && custom_title.is_none()
            && b.session_records()
                .iter()
                .any(|s| s.core == source_ref.core && s.binding == target_binding)
        {
            let fresh = b.fork_session(source_ref.core, point)?;
            return Ok(ForkExecution::Immediate(SessionRef::new(local_id, fresh)));
        }
        b.prepare_fork(
            &source_ref,
            point,
            &target_device,
            target_binding,
            custom_title,
        )
    });
    match dispatch_res {
        Ok(ForkExecution::Immediate(new_ref)) => {
            close.call();
            apply_forked_selection(model, new_ref, target_binding);
        }
        Ok(ForkExecution::Remote(remote_call)) => {
            model.with(|m| {
                m.fork_busy.set(true);
                m.error.set(None);
            });
            spawn_local(async move {
                let outcome = await_remote_call(remote_call).await;
                let still_same = model.with(|m| {
                    m.fork_busy.set(false);
                    m.dialog_target.get() == Some(target)
                        && m.dialog.with(DialogController::is_open)
                });
                match outcome {
                    Ok(new_ref) => {
                        if still_same {
                            close.call();
                        }
                        apply_forked_selection(model, new_ref, target_binding);
                    }
                    Err(err) => {
                        if still_same {
                            model.with(|m| m.error.set(Some(format!("{err:#}"))));
                        }
                    }
                }
            })
            .detach();
        }
        Err(err) => {
            model.with(|m| m.error.set(Some(format!("{err:#}"))));
        }
    }
}

fn create_session(model: Model<SidebarModel>, binding: SessionBinding, close: Callback) {
    if let Some(id) = run(model, |backend| backend.new_session(binding)) {
        select_new_session(model, binding, id);
        close.call();
    }
}

fn select_new_session(model: Model<SidebarModel>, binding: SessionBinding, id: Actor) {
    let next = SelectedSession::Local(id);
    sync_viewed_session(Some(&next));
    model.with(|m| {
        m.selected.set(Some(next));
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

#[cfg(target_family = "wasm")]
fn create_wasm_project(model: Model<SidebarModel>, path: std::path::PathBuf, close: Callback) {
    use anyhow::Context as _;
    if let Some(outcome) = run(model, |backend| {
        let folder = path.to_str().context("Folder path is not UTF-8")?;
        let existing = backend.projects().into_iter().find(|p| p.folder == folder);
        let (project, reused) = match existing {
            Some(project) => (project.id, true),
            None => {
                let name = if folder == "/root" {
                    "root"
                } else {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(folder)
                };
                (backend.create_project(name.into(), folder.into())?, false)
            }
        };
        let binding = SessionBinding::Folder(project);
        let has_active_session = reused
            && backend
                .session_records()
                .into_iter()
                .any(|s| s.binding == binding && s.status == SessionStatus::Active);
        let session = if has_active_session {
            None
        } else {
            Some(backend.new_session(binding)?)
        };
        Ok((project, binding, session))
    }) {
        let (project, binding, session) = outcome;
        if let Some(id) = session {
            select_new_session(model, binding, id);
        } else {
            model.with(|m| {
                m.collapsed.with_mut(|ids| {
                    ids.remove(&project);
                });
            });
        }
        close.call();
    }
}

fn open_folder_picker(model: Model<SidebarModel>, close: Callback) {
    #[cfg(any(target_os = "android", target_family = "wasm"))]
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
        m.fork_busy.set(false);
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
        #[cfg(target_family = "wasm")]
        if target == DialogTarget::FolderSession {
            let theme = use_context::<MaterialTheme>().unwrap().get();
            safe_dialog(dismiss)
                .controller(controller)
                .accessibility_label(I18N.text("drawer-choose-folder"))
                .content(move || {
                    surface()
                        .style(theme.color_scheme.surface_container_high.into())
                        .shape(theme.shapes.extra_large)
                        .modifier(Modifier::new().size_in(
                            Some(Dp(312.0)),
                            Some(Dp(460.0)),
                            Some(Dp(380.0)),
                            Some(Dp(500.0)),
                        ))
                        .child(move || {
                            crate::folder_tree::folder_tree(
                                dismiss,
                                tessera_ui::CallbackWith::new(move |path| {
                                    create_wasm_project(model, path, dismiss);
                                }),
                            )
                            .submit_error_optional(model.with(|m| m.error.get()));
                        });
                });
            return;
        }
        let label_key = dialog_label(&target);
        safe_dialog(dismiss)
            .controller(controller)
            .accessibility_label(I18N.text(label_key))
            .content(move || {
                let target = target.clone();
                boxed()
                    .modifier(Modifier::new().width(TextFieldDefaults::MIN_WIDTH))
                    .children(move || {
                        let key_target = target.clone();
                        key(key_target, move || match target.clone() {
                            DialogTarget::MoveSession(id) => {
                                move_session_dialog(id, dismiss);
                            }
                            DialogTarget::Fork(source_ref, point) => {
                                fork_dialog(source_ref, point, dismiss);
                            }
                            other => {
                                rename_dialog(other, dismiss);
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

    let collapsed_devices = model.with(|m| m.collapsed_devices.get());
    for group in &data.remote_devices {
        let peer_id = group.peer.device_id.clone();
        let expanded = !collapsed_devices.contains(&peer_id);
        let group_for_header = group.clone();
        list.item_with_key(("remote-device", peer_id.0.clone()), move || {
            remote_device_heading(group_for_header.clone(), expanded);
        });
        if expanded {
            if group.sessions.is_empty() {
                let online = group.reachability.is_online();
                list.item_with_key(("remote-empty", peer_id.0.clone()), move || {
                    remote_empty_hint(online);
                });
            } else {
                let sessions = group.sessions.clone();
                let keys = sessions.clone();
                list.items_with_key(
                    sessions.len(),
                    move |i| {
                        (
                            "remote-session",
                            keys[i].session_ref.owner.0.clone(),
                            keys[i].session_ref.core,
                        )
                    },
                    move |i| {
                        remote_session_item(sessions[i].clone(), close);
                    },
                );
            }
        }
    }
}

pub(crate) fn reachability_label(reachability: Reachability) -> String {
    I18N.text(match reachability {
        Reachability::Online { .. } => "device-status-online",
        Reachability::Connecting => "device-status-connecting",
        Reachability::Offline => "device-status-offline",
    })
}

#[tessera]
fn remote_device_heading(model: Model<SidebarModel>, group: RemoteDeviceGroup, expanded: bool) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let peer_id = group.peer.device_id.clone();
    let badge = peer_id.short_badge();
    let title = I18N.format(
        "device-remote-badge",
        [
            ("name", group.peer.display_name.clone().into()),
            ("badge", badge.into()),
        ],
    );
    let status = reachability_label(group.reachability);
    let online = group.reachability.is_online();
    surface()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(Dp::ZERO, Dp(4.0))
                .semantics(SemanticsArgs {
                    expanded: Some(expanded),
                    ..Default::default()
                }),
        )
        .shape(theme.shapes.small)
        .style(tessera_ui::Color::TRANSPARENT.into())
        .accessibility_label(format!("{title} · {status}"))
        .on_click(move || {
            let peer_id = peer_id.clone();
            model.with(|m| {
                m.collapsed_devices.with_mut(|ids| {
                    if !ids.remove(&peer_id) {
                        ids.insert(peer_id);
                    }
                });
            });
        })
        .child(move || {
            let title = title.clone();
            let status = status.clone();
            row()
                .modifier(Modifier::new().fill_max_width().padding(Padding::new(
                    ROW_LABEL_INSET,
                    Dp(8.0),
                    Dp(12.0),
                    Dp(8.0),
                )))
                .cross_axis_alignment(CrossAxisAlignment::Center)
                .children(move || {
                    icon()
                        .size(Dp(18.0))
                        .painter(outlined::DEVICES_SVG)
                        .tint(if online {
                            scheme.primary
                        } else {
                            scheme.on_surface_variant
                        });
                    spacer().modifier(Modifier::new().width(Dp(8.0)));
                    text(title.clone())
                        .modifier(Modifier::new().weight(1.0))
                        .single_line(true)
                        .style(theme.typography.label_medium)
                        .color(scheme.on_surface);
                    text(status.clone())
                        .single_line(true)
                        .style(theme.typography.label_small)
                        .color(if online {
                            scheme.primary
                        } else {
                            scheme.on_surface_variant
                        });
                });
        });
}

#[tessera]
fn remote_empty_hint(online: bool) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    text(I18N.text(if online {
        "device-no-sessions"
    } else {
        "device-offline-hint"
    }))
    .modifier(Modifier::new().padding(Padding::new(
        Dp(ROW_LABEL_INSET.0 + 26.0),
        Dp(4.0),
        Dp(12.0),
        Dp(8.0),
    )))
    .style(theme.typography.body_small)
    .color(theme.color_scheme.on_surface_variant);
}

#[tessera]
fn remote_session_item(model: Model<SidebarModel>, remote: UnifiedSession, close: Callback) {
    let target_ref = remote.session_ref.clone();
    let selected =
        model.with(|m| m.selected.get() == Some(SelectedSession::Remote(target_ref.clone())));
    let label = match &remote.project_name {
        Some(project) if !project.is_empty() => format!("{} · {}", project, remote.title),
        _ => remote.title.clone(),
    };
    let migrate_session = remote.clone();
    let select_ref = remote.session_ref.clone();
    directory_entry(
        EntryKind::Session {
            nested: true,
            selected,
        },
        label,
        Callback::new(move || {
            let next = SelectedSession::Remote(select_ref.clone());
            sync_viewed_session(Some(&next));
            model.with(|m| m.selected.set(Some(next)));
            close.call();
        }),
        RenderSlot::new(move || {
            let migrate = migrate_session.clone();
            icon_button()
                .standard()
                .enabled(migrate.reachability.is_online())
                .size(IconButtonSize::ExtraSmall)
                .round()
                .icon(outlined::FORK_RIGHT_SVG)
                .modifier(Modifier::new().width(ROW_ACTION_WIDTH))
                .accessibility_label(I18N.text("device-migrate-fork"))
                .on_click(move || request_remote_migrate(model, migrate.clone()));
        }),
    );
}

/// Workspace summary view rendered when a remote paired device's session is selected,
/// offering one-click migration (fork) onto this device.
#[tessera]
pub fn remote_session_view(model: Model<SidebarModel>, remote: UnifiedSession) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let online = remote.reachability.is_online();
    let status = reachability_label(remote.reachability);
    let badge = remote.session_ref.owner.short_badge();
    let folder = remote
        .project_name
        .clone()
        .or_else(|| remote.project_folder.clone())
        .unwrap_or_else(|| I18N.text("drawer-ungrouped"));
    boxed()
        .modifier(Modifier::new().fill_max_size().padding_all(Dp(24.0)))
        .alignment(Alignment::Center)
        .children(move || {
            let remote = remote.clone();
            let status = status.clone();
            let badge = badge.clone();
            let folder = folder.clone();
            surface()
                .modifier(Modifier::new().width(Dp(560.0)))
                .shape(theme.shapes.extra_large)
                .style(scheme.surface_container_low.into())
                .block_input(false)
                .child(move || {
                    let remote = remote.clone();
                    let status = status.clone();
                    let badge = badge.clone();
                    let folder = folder.clone();
                    column()
                        .modifier(Modifier::new().fill_max_width().padding_all(Dp(24.0)))
                        .children(move || {
                            row()
                                .modifier(Modifier::new().fill_max_width())
                                .cross_axis_alignment(CrossAxisAlignment::Center)
                                .children({
                                    let owner_name = remote.owner_name.clone();
                                    let platform = remote.owner_platform.clone();
                                    let badge = badge.clone();
                                    let status = status.clone();
                                    move || {
                                        icon()
                                            .painter(outlined::DEVICES_SVG)
                                            .size(Dp(22.0))
                                            .tint(scheme.primary);
                                        spacer().modifier(Modifier::new().width(Dp(10.0)));
                                        text(format!("{owner_name} · {badge} ({platform})"))
                                            .modifier(Modifier::new().weight(1.0))
                                            .single_line(true)
                                            .style(theme.typography.label_large)
                                            .color(scheme.on_surface_variant);
                                        chip().assist(status.clone());
                                    }
                                });
                            spacer().modifier(Modifier::new().height(Dp(12.0)));
                            text(remote.title.clone())
                                .style(theme.typography.headline_small)
                                .color(scheme.on_surface);
                            spacer().modifier(Modifier::new().height(Dp(8.0)));
                            text(I18N.format(
                                "device-remote-folder",
                                [("folder", folder.clone().into())],
                            ))
                            .style(theme.typography.body_medium)
                            .color(scheme.on_surface_variant);
                            if remote.has_live_work {
                                spacer().modifier(Modifier::new().height(Dp(6.0)));
                                text(I18N.text("device-remote-live-work"))
                                    .style(theme.typography.body_small)
                                    .color(scheme.primary);
                            }
                            spacer().modifier(Modifier::new().height(Dp(16.0)));
                            text(I18N.text("device-remote-session-description"))
                                .style(theme.typography.body_medium)
                                .color(scheme.on_surface_variant);
                            spacer().modifier(Modifier::new().height(Dp(20.0)));
                            let migrate_target = remote.clone();
                            row()
                                .modifier(Modifier::new().fill_max_width())
                                .main_axis_alignment(MainAxisAlignment::End)
                                .children(move || {
                                    let migrate_target = migrate_target.clone();
                                    button()
                                        .variant(ButtonVariant::Filled)
                                        .enabled(online)
                                        .leading_icon(|| icon().painter(outlined::FORK_RIGHT_SVG))
                                        .accessibility_label(I18N.text("device-migrate-fork"))
                                        .on_click(move || {
                                            request_remote_migrate(model, migrate_target.clone());
                                        })
                                        .child(|| text(I18N.text("device-migrate-fork")));
                                });
                        });
                });
        });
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
                                    target_os = "android",
                                    target_family = "wasm"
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
            let next = SelectedSession::Local(id);
            sync_viewed_session(Some(&next));
            model.with(|m| {
                m.selected.set(Some(next));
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
fn fork_dialog(
    model: Model<SidebarModel>,
    source_ref: SessionRef,
    point: ForkPoint,
    close: Callback,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let error = model.with(|m| m.error.get());
    let busy = model.with(|m| m.fork_busy.get());
    let (local_device, online_peers) = model.with(|m| {
        m.directory
            .with(|d| match d.as_ref().and_then(|r| r.as_ref().ok()) {
                Some(dir) => {
                    let peers: Vec<(DeviceId, String)> = dir
                        .remote_devices
                        .iter()
                        .filter(|g| g.reachability.is_online())
                        .map(|g| {
                            (
                                g.peer.device_id.clone(),
                                format!(
                                    "{} · {}",
                                    g.peer.display_name,
                                    g.peer.device_id.short_badge()
                                ),
                            )
                        })
                        .collect();
                    (Some(dir.local_device.clone()), peers)
                }
                None => (with_backend(|b| Ok(b.local_device())).ok(), Vec::new()),
            })
    });
    let local_id = local_device
        .as_ref()
        .map(|d| d.device_id.clone())
        .unwrap_or_else(|| DeviceId(String::new()));
    let local_label = I18N.format(
        "device-this-device",
        [(
            "name",
            local_device
                .as_ref()
                .map_or_else(String::new, |d| d.display_name.clone())
                .into(),
        )],
    );
    let target_device = model
        .with(|m| m.fork_device.get())
        .unwrap_or_else(|| local_id.clone());
    let mut device_choices = vec![(local_id.clone(), local_label.clone())];
    for (pid, plabel) in online_peers {
        if pid != local_id {
            device_choices.push((pid, plabel));
        }
    }
    let selected_device_label = device_choices
        .iter()
        .find(|(id, _)| *id == target_device)
        .map(|(_, label)| label.clone())
        .unwrap_or(local_label);

    let target_projects = with_backend(|b| Ok(b.projects_on(&target_device))).unwrap_or_default();
    let current_binding = model.with(|m| m.fork_binding.get());
    let valid_binding = match current_binding {
        SessionBinding::Unbound => SessionBinding::Unbound,
        SessionBinding::Folder(pid) => {
            if target_projects.iter().any(|p| p.id == pid) {
                SessionBinding::Folder(pid)
            } else {
                SessionBinding::Unbound
            }
        }
    };
    let selected_folder_label = match valid_binding {
        SessionBinding::Unbound => I18N.text("drawer-ungrouped"),
        SessionBinding::Folder(pid) => target_projects
            .iter()
            .find(|p| p.id == pid)
            .map_or_else(|| I18N.text("drawer-ungrouped"), |p| p.name.clone()),
    };

    let device_menu = remember(MenuController::new);
    let device_anchor = remember(LayoutCoordinates::default);
    let folder_menu = remember(MenuController::new);
    let folder_anchor = remember(LayoutCoordinates::default);

    basic_dialog()
        .headline(I18N.text("message-fork-title"))
        .content(move || {
            let device_choices = device_choices.clone();
            let selected_device_label = selected_device_label.clone();
            let target_projects = target_projects.clone();
            let selected_folder_label = selected_folder_label.clone();
            let error = error.clone();
            column()
                .modifier(Modifier::new().fill_max_width())
                .children(move || {
                    text(I18N.text("message-fork-description"))
                        .style(theme.typography.body_medium)
                        .color(theme.color_scheme.on_surface_variant);
                    spacer().modifier(Modifier::new().height(Dp(16.0)));

                    text(I18N.text("message-fork-target-device"))
                        .style(theme.typography.label_large)
                        .color(theme.color_scheme.primary);
                    spacer().modifier(Modifier::new().height(Dp(6.0)));
                    let dev_label = selected_device_label.clone();
                    let dev_choices = device_choices.clone();
                    menu_anchor()
                        .controller(device_menu)
                        .window_anchor(device_anchor)
                        .placement(MenuPlacement::BelowStart)
                        .anchor_content(move || {
                            let dev_label = dev_label.clone();
                            button()
                                .variant(ButtonVariant::Outlined)
                                .enabled(!busy)
                                .modifier(Modifier::new().fill_max_width().on_layout_coordinates(
                                    move |c| {
                                        device_anchor.set_if_changed(c);
                                    },
                                ))
                                .trailing_icon(|| icon().painter(filled::EXPAND_MORE_SVG))
                                .accessibility_label(I18N.text("message-fork-target-device"))
                                .on_click(move || device_menu.with_mut(MenuController::toggle))
                                .child(move || text(dev_label.clone()).single_line(true));
                        })
                        .menu_content(move |scope| {
                            for (dev_id, label) in dev_choices.clone() {
                                menu_item()
                                    .menu(scope.clone())
                                    .label(label)
                                    .on_click(move || {
                                        let dev_id = dev_id.clone();
                                        model.with(|m| {
                                            if m.fork_device.get() != Some(dev_id.clone()) {
                                                m.fork_device.set(Some(dev_id));
                                                m.fork_binding.set(SessionBinding::Unbound);
                                            }
                                        });
                                    });
                            }
                        });

                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    text(I18N.text("message-fork-target-folder"))
                        .style(theme.typography.label_large)
                        .color(theme.color_scheme.primary);
                    spacer().modifier(Modifier::new().height(Dp(6.0)));
                    let fold_label = selected_folder_label.clone();
                    let projects = target_projects.clone();
                    menu_anchor()
                        .controller(folder_menu)
                        .window_anchor(folder_anchor)
                        .placement(MenuPlacement::BelowStart)
                        .anchor_content(move || {
                            let fold_label = fold_label.clone();
                            button()
                                .variant(ButtonVariant::Outlined)
                                .enabled(!busy)
                                .modifier(Modifier::new().fill_max_width().on_layout_coordinates(
                                    move |c| {
                                        folder_anchor.set_if_changed(c);
                                    },
                                ))
                                .trailing_icon(|| icon().painter(filled::EXPAND_MORE_SVG))
                                .accessibility_label(I18N.text("message-fork-target-folder"))
                                .on_click(move || folder_menu.with_mut(MenuController::toggle))
                                .child(move || text(fold_label.clone()).single_line(true));
                        })
                        .menu_content(move |scope| {
                            menu_item()
                                .menu(scope.clone())
                                .label(I18N.text("drawer-ungrouped"))
                                .on_click(move || {
                                    model.with(|m| m.fork_binding.set(SessionBinding::Unbound));
                                });
                            for project in projects.clone() {
                                let pid = project.id;
                                menu_item()
                                    .menu(scope.clone())
                                    .label(project.name)
                                    .on_click(move || {
                                        model.with(|m| {
                                            m.fork_binding.set(SessionBinding::Folder(pid))
                                        });
                                    });
                            }
                        });

                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    text_field()
                        .outlined()
                        .enabled(!busy)
                        .modifier(Modifier::new().fill_max_width())
                        .label(I18N.text("message-fork-title-label"))
                        .initial_text(model.with(|m| m.name.get()))
                        .on_change(move |value: String| {
                            model.with(|m| m.name.set(value.clone()));
                            value
                        });

                    if busy {
                        spacer().modifier(Modifier::new().height(Dp(10.0)));
                        text(I18N.text("message-fork-working"))
                            .style(theme.typography.body_small)
                            .color(theme.color_scheme.on_surface_variant);
                    }
                    if let Some(reason) = &error {
                        spacer().modifier(Modifier::new().height(Dp(8.0)));
                        text(
                            I18N.format("message-fork-error", [("reason", reason.clone().into())]),
                        )
                        .style(theme.typography.body_small)
                        .color(theme.color_scheme.error);
                    }
                });
        })
        .dismiss_button(move || {
            button()
                .variant(ButtonVariant::Text)
                .enabled(!busy)
                .accessibility_label(I18N.text("drawer-cancel"))
                .on_click_shared(close)
                .child(|| text(I18N.text("drawer-cancel")));
        })
        .confirm_button(move || {
            let source_ref = source_ref.clone();
            button()
                .variant(ButtonVariant::Text)
                .enabled(!busy)
                .accessibility_label(I18N.text("message-fork-confirm"))
                .on_click(move || confirm_fork(model, source_ref.clone(), point, close))
                .child(|| text(I18N.text("message-fork-confirm")));
        });
}

#[tessera]
fn rename_dialog(model: Model<SidebarModel>, target: DialogTarget, close: Callback) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    column().children(move || {
        let target = target.clone();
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
                let target = target.clone();
                button()
                    .variant(ButtonVariant::Text)
                    .on_click_shared(close)
                    .child(|| text(I18N.text("drawer-cancel")));
                button()
                    .enabled(model.with(|m| !m.name.get().trim().is_empty()))
                    .on_click(move || save_name(model, target.clone(), close))
                    .child(|| text(I18N.text("drawer-save")));
            });
    });
}

fn dialog_label(target: &DialogTarget) -> &'static str {
    match target {
        DialogTarget::MoveSession(_) => "drawer-move",
        DialogTarget::Fork(..) => "message-fork-title",
        #[cfg(any(target_os = "android", target_family = "wasm"))]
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
        #[cfg(any(target_os = "android", target_family = "wasm"))]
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
