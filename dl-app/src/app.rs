use crate::{
    host::DirectoryUpdates,
    res::I18N,
    settings::SettingsPageDestination,
    sidebar::{SidebarModel, dialog_host, drawer_body, request_fork},
};
use tessera_components::md3::{
    dialog::{DialogController, dialog},
    icon_button::{IconButtonSize, IconButtonWidth, icon_button},
    material_icons::filled,
    scaffold::scaffold,
    side_sheet::{SideSheetController, SideSheetPosition, modal_side_sheet},
    surface::surface,
    theme::MaterialTheme,
};
use tessera_components::row::row;
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    md3::text::text,
    modifier::ModifierExt as _,
    shape_def::Shape,
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_shard::{shard, shard_home, use_router};
use tessera_ui::{
    Callback, Dp, Insets, Model, Modifier, PxSize, RenderSlot, State, WindowInsets, launch,
    provide_context, remember, tessera, use_context, with_frame_time,
};

const EXPANDED_WIDTH: Dp = Dp(840.0);
pub(crate) const SIDEBAR_WIDTH: Dp = Dp(400.0);
pub(crate) const SETTINGS_BACK_BUTTON_WIDTH: Dp =
    IconButtonSize::Large.width(IconButtonWidth::Narrow);

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct AppWindow {
    pub expanded: State<Option<bool>>,
    pub maximized: State<bool>,
}

#[tessera]
pub fn app(updates: DirectoryUpdates) {
    #[cfg(target_family = "wasm")]
    crate::host::ensure_wasm_pump_started();
    let applied = tessera_ui::remember(|| false);
    if !applied.get() {
        applied.set(true);
        if let Ok(locale) = crate::host::with_backend(|b| Ok(b.config().locale)) {
            crate::settings::apply_locale(locale);
        }
    }
    crate::appearance::app_theme(move || {
        let updates = updates.clone();
        crate::ambient::light_scene(move || {
            let window = AppWindow {
                expanded: remember(|| None),
                maximized: remember(window_is_maximized),
            };
            let updates = updates.clone();
            boxed()
                .modifier(Modifier::new().fill_max_size().on_layout_size_changed(
                    move |size: PxSize| {
                        window
                            .expanded
                            .set_if_changed(Some(size.width >= EXPANDED_WIDTH.to_px()));
                        window.maximized.set_if_changed(window_is_maximized());
                    },
                ))
                .children(move || {
                    let updates = updates.clone();
                    crate::profile::profile_scope(move || {
                        provide_context(window, || {
                            shard_home().root(WorkspacePageDestination {
                                updates: updates.clone(),
                            });
                        });
                    });
                });
        });
    });
}

pub(crate) fn content_insets() -> Option<WindowInsets> {
    cfg!(target_os = "android").then_some(WindowInsets::SafeDrawing)
}

pub(crate) fn safe_content(modifier: Modifier) -> Modifier {
    match content_insets() {
        Some(insets) => modifier.window_insets_padding(insets),
        None => modifier,
    }
}

/// A window-level overlay can already reserve some space above its content.
pub(crate) fn safe_content_below(modifier: Modifier, top: Dp) -> Modifier {
    match content_insets() {
        Some(insets) => modifier
            .consume_window_insets(WindowInsets::Fixed(Insets::top(top)))
            .window_insets_padding(insets),
        None => modifier,
    }
}

pub(crate) fn bottom_sheet_content(modifier: Modifier) -> Modifier {
    // Tessera 4.1 keeps at least 56dp above an expanded sheet, before its handle.
    safe_content_below(modifier, Dp(56.0))
}

pub(crate) fn bottom_sheet_partial_height(height: Dp) -> Dp {
    let bottom = content_insets().map_or(Dp::ZERO, |insets| insets.get().bottom);
    Dp(height.0 + bottom.0)
}

#[tessera]
pub(crate) fn safe_dialog(
    close: Callback,
    #[prop(into)] accessibility_label: Option<String>,
    controller: Option<State<DialogController>>,
    padding: Option<Dp>,
    content: Option<RenderSlot>,
) {
    dialog(close)
        .accessibility_label_optional(accessibility_label)
        .controller_optional(controller)
        .padding_optional(padding)
        .content(move || {
            let Some(content) = content else { return };
            if content_insets().is_some() {
                boxed()
                    .modifier(safe_content(Modifier::new()))
                    .children_shared(content);
            } else {
                content.render();
            }
        });
}

#[shard]
fn workspace_page(updates: DirectoryUpdates) {
    crate::browser::browser_bridge_host().on_attach(|port| {
        let _ = crate::host::with_backend(|b| {
            let _ = b.attach_browser_port(port);
            Ok(())
        });
    });
    workspace_scaffold(updates);
    dialog_host();
}

#[tessera]
fn workspace_scaffold(model: Model<SidebarModel>, updates: DirectoryUpdates) {
    tessera_ui::launch_once(SidebarModel::load(model, updates));
    let drawer = remember(|| SideSheetController::new(false));
    let window = use_context::<AppWindow>().unwrap().get();
    if let Some(wide) = window.expanded.get() {
        launch(wide, async move {
            if wide {
                drawer.with_mut(SideSheetController::close);
            }
        });
        boxed()
            .modifier(Modifier::new().fill_max_size().clip_to_bounds())
            .children(move || adaptive_drawer(wide, drawer, window.maximized));
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum TopBarNavigation {
    None,
    WorkspaceMenu(Callback),
}

#[tessera]
pub(crate) fn main_top_bar(
    title: String,
    navigation: TopBarNavigation,
    maximized: State<bool>,
    browser_session: Option<dl_backend::Actor>,
) {
    use tessera_ui::renderer::AppTitleBar;
    let chrome = AppTitleBar::current();
    let theme = use_context::<MaterialTheme>().unwrap().get();
    row()
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(
                    if navigation == TopBarNavigation::None {
                        Dp(12.0)
                    } else {
                        Dp(8.0)
                    },
                    Dp(8.0),
                )
                .on_layout_size_changed(move |_: PxSize| {
                    maximized.set_if_changed(window_is_maximized());
                }),
        )
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            if let TopBarNavigation::WorkspaceMenu(open_sidebar) = navigation {
                icon_button()
                    .standard()
                    .round()
                    .modifier(Modifier::new().size(Dp(48.0), Dp(48.0)))
                    .icon(filled::MENU_SVG)
                    .accessibility_label(I18N.text("drawer-open"))
                    .on_click_shared(open_sidebar);
                crate::sidebar::quick_new_session();
            }
            let title_area = Modifier::new().weight(1.0);
            let title_area = if chrome == AppTitleBar::None {
                title_area
            } else {
                window_drag_area(title_area.height(Dp(48.0)))
            };
            let label = title.clone();
            boxed()
                .modifier(title_area.padding_symmetric(Dp(12.0), Dp::ZERO))
                .alignment(Alignment::CenterStart)
                .children(move || {
                    if !label.is_empty() {
                        text(label.clone())
                            .single_line(true)
                            .style(theme.typography.title_large)
                            .color(theme.color_scheme.on_surface);
                    }
                });
            if let Some(core) = browser_session {
                crate::browser::browser_toggle_button(core);
            }
            if chrome == AppTitleBar::Custom {
                window_controls(maximized.get());
            }
        });
}

#[tessera]
pub(crate) fn settings_back_button(back: Callback) {
    icon_button()
        .standard()
        .round()
        .size(IconButtonSize::Large)
        .width(IconButtonWidth::Narrow)
        .modifier(Modifier::new().size(SETTINGS_BACK_BUTTON_WIDTH, IconButtonSize::Medium.height()))
        .icon(filled::CHEVRON_LEFT_SVG)
        .accessibility_label(I18N.text("settings-back"))
        .on_click_shared(back);
}

fn window_is_maximized() -> bool {
    tessera_platform::window::with_desktop(|desktop| desktop.window().is_maximized())
        .unwrap_or(false)
}

/// Attach only to a dedicated drag area, never to a parent of controls.
pub(crate) fn window_drag_area(modifier: Modifier) -> Modifier {
    use tessera_ui::renderer::AppTitleBar;
    match AppTitleBar::current() {
        AppTitleBar::Custom => modifier.pointer_input_once(titlebar_gestures),
        AppTitleBar::Native => modifier.window_drag_region(),
        AppTitleBar::None => modifier,
    }
}

// Starting a native drag on mouse-down can take the release away from the app.
// Wait for movement so a stationary pair of clicks can toggle maximization.
async fn titlebar_gestures(mut scope: tessera_ui::PointerInputScope) {
    use tessera_ui::{
        CursorEventContent as Event, PointerEventPass, PressKeyEventType::Left, PxPosition,
        time::Instant,
    };
    let mut press = None;
    let mut last_click: Option<(Instant, PxPosition)> = None;
    loop {
        let event = scope.await_pointer_event(PointerEventPass::Main).await;
        if event.is_cancelled() {
            return;
        }
        let inside = event.is_pointer_inside();
        let slop = Dp(4.0).to_px().to_f32();
        let near = |a: PxPosition, b: PxPosition| (a.x - b.x).hypot(a.y - b.y) <= slop;
        for mut change in event.changes.iter().cloned() {
            let position = change.position().or(event.window_cursor_position);
            match change.content {
                Event::Pressed(Left) if inside && !change.is_consumed() => {
                    press = position.map(|p| (change.pointer_id, p, change.timestamp));
                    change.consume();
                }
                Event::Moved(p)
                    if press.is_some_and(|(id, start, _)| {
                        id == change.pointer_id && !near(start, p)
                    }) =>
                {
                    press = None;
                    last_click = None;
                    event.drag_window();
                    change.consume();
                }
                Event::Released(Left)
                    if press.is_some_and(|(id, _, _)| id == change.pointer_id) =>
                {
                    let (_, start, down) = press.take().unwrap();
                    let previous = last_click.take();
                    let timeout = std::time::Duration::from_millis(500);
                    if position.is_some_and(|p| near(start, p))
                        && inside
                        && change.timestamp - down <= timeout
                    {
                        if previous.is_some_and(|(when, p)| {
                            change.timestamp - when <= timeout && near(start, p)
                        }) {
                            tessera_platform::window::toggle_maximize();
                        } else {
                            last_click = Some((down, start));
                        }
                    }
                    change.consume();
                }
                Event::Cancelled(_) => {
                    press = None;
                    last_click = None;
                }
                _ => {}
            }
        }
    }
}

#[tessera]
fn window_controls(maximized: bool) {
    use tessera_platform::window;
    let primary = use_context::<MaterialTheme>()
        .unwrap()
        .get()
        .color_scheme
        .primary;
    let controls: [(_, _, fn()); 3] = [
        ("window-minimize", filled::REMOVE_SVG, window::minimize),
        (
            if maximized {
                "window-restore"
            } else {
                "window-maximize"
            },
            if maximized {
                filled::FILTER_NONE_SVG
            } else {
                filled::CROP_SQUARE_SVG
            },
            window::toggle_maximize,
        ),
        ("window-close", filled::CLOSE_SVG, window::close),
    ];
    for (label, icon, action) in controls {
        icon_button()
            .standard()
            .round()
            .icon(icon)
            .content_color(primary)
            .accessibility_label(I18N.text(label))
            .on_click(action);
    }
}

async fn animate_progress(progress: State<f32>, target: f32) {
    let from = progress.get();
    if from == target {
        return;
    }
    let duration = 0.24 * (target - from).abs();
    let start = with_frame_time(|now| now).await;
    loop {
        let done = with_frame_time(|now| {
            let t = (now.saturating_duration_since(start).as_secs_f32() / duration).min(1.0);
            let eased = t * t * (3.0 - 2.0 * t);
            progress.set(if t == 1.0 {
                target
            } else {
                from + (target - from) * eased
            });
            t == 1.0
        })
        .await;
        if done {
            break;
        }
    }
}

#[tessera]
fn adaptive_drawer(
    model: Model<SidebarModel>,
    wide: bool,
    drawer: State<SideSheetController>,
    maximized: State<bool>,
) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let router = use_router();
    let open_settings = Callback::new(move || {
        router.with_mut(|router| {
            if !router.current_is::<SettingsPageDestination>() {
                router.push(SettingsPageDestination {});
            }
        });
    });
    let dock_open = remember(|| true);
    let docked = wide && dock_open.get();
    let dock = remember(|| f32::from(docked));
    launch(docked, animate_progress(dock, f32::from(docked)));
    let p = if wide { dock.get() } else { 0.0 };
    let inset = Dp(SIDEBAR_WIDTH.0 * f64::from(p));
    row()
        .modifier(
            Modifier::new()
                .fill_max_size()
                .background(scheme.surface_container_low),
        )
        .children(move || {
            tessera_ui::key("wide_drawer", move || {
                if p > 0.0 {
                    boxed()
                        .modifier(
                            Modifier::new()
                                .width(inset)
                                .fill_max_height()
                                .clip_to_bounds(),
                        )
                        .alignment(Alignment::CenterEnd)
                        .children(move || {
                            wide_drawer(Callback::new(move || dock_open.set(false)), open_settings)
                        });
                }
            });
            let margin = if wide { Dp(8.0) } else { Dp::ZERO };
            tessera_ui::key("main_surface", move || {
                surface()
                    .modifier(Modifier::new().weight(1.0).fill_max_height().padding(
                        tessera_foundation::modifier::Padding::new(
                            Dp(margin.0 * (1.0 - f64::from(p))),
                            margin,
                            margin,
                            margin,
                        ),
                    ))
                    .shape(if !wide {
                        Shape::RECTANGLE
                    } else {
                        Shape::rounded_rectangle(Dp(16.0))
                    })
                    .style(scheme.surface.into())
                    .clip_content(false)
                    .block_input(false)
                    .child(move || {
                        boxed()
                            .modifier(Modifier::new().fill_max_size())
                            .children(move || {
                                crate::ambient::ambient_light();
                                scaffold()
                                    .modifier(Modifier::new().fill_max_size())
                                    .window_insets_optional(content_insets())
                                    .container_color(tessera_ui::Color::TRANSPARENT)
                                    .top_bar(move || {
                                        let navigation = if docked {
                                            TopBarNavigation::None
                                        } else {
                                            TopBarNavigation::WorkspaceMenu(Callback::new(
                                                move || {
                                                    if wide {
                                                        dock_open.set(true);
                                                    } else {
                                                        drawer.with_mut(SideSheetController::open);
                                                    }
                                                },
                                            ))
                                        };
                                        main_top_bar(
                                            model.with(|m| m.current_title()).unwrap_or_default(),
                                            navigation,
                                            maximized,
                                        )
                                        .browser_session_optional(
                                            model.with(SidebarModel::selection),
                                        );
                                    })
                                    .content(move || {
                                        boxed()
                                            .modifier(Modifier::new().fill_max_size())
                                            .children(move || main_content(wide))
                                    });
                            })
                    });
            });
        });
    if !wide {
        modal_side_sheet(drawer)
            .max_width(SIDEBAR_WIDTH)
            .content_padding(Dp::ZERO)
            .position(SideSheetPosition::Start)
            .accessibility_label(I18N.text("drawer-label"))
            .side_sheet_content(move || {
                let close = Callback::new(move || drawer.with_mut(SideSheetController::close));
                drawer_body(close, close, open_settings, true);
            });
    }
}

#[tessera]
fn wide_drawer(collapse: Callback, open_settings: Callback) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    surface()
        .modifier(
            Modifier::new()
                .required_width(SIDEBAR_WIDTH)
                .fill_max_height(),
        )
        .style(theme.color_scheme.surface_container_low.into())
        .clip_content(true)
        .shape(Shape::RECTANGLE)
        .block_input(false)
        .accessibility_role(tessera_ui::accesskit::Role::Navigation)
        .accessibility_label(I18N.text("drawer-label"))
        .child(move || {
            drawer_body(Callback::noop(), collapse, open_settings, false);
        });
}

#[tessera]
fn main_content(model: Model<SidebarModel>, wide: bool) {
    let local = model.with(SidebarModel::selection);
    let remote = model.with(SidebarModel::selected_remote);
    crate::browser::browser_workspace(wide)
        .core_optional(local)
        .chat(move || {
            if let Some(core) = local {
                boxed()
                    .modifier(
                        Modifier::new()
                            .fill_max_size()
                            .padding_symmetric(Dp::ZERO, Dp(12.0)),
                    )
                    .alignment(Alignment::BottomCenter)
                    .children(move || {
                        tessera_ui::key(core, || {
                            crate::conversation::conversation(core)
                                .on_fork(move |point| request_fork(model, core, point));
                        });
                    });
            } else if let Some(remote) = remote.clone() {
                crate::sidebar::remote_session_view(remote);
            }
        });
}
