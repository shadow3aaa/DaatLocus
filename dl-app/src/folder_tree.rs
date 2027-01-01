use crate::res::I18N;
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tessera_components::{
    alignment::CrossAxisAlignment,
    column::column,
    flow_row::flow_row,
    md3::{
        button::{ButtonVariant, button},
        icon::icon,
        icon_button::icon_button,
        lazy_list::lazy_column,
        list_item::list_item,
        material_icons::filled,
        progress::linear_progress_indicator,
        text::text,
        text_field::text_field,
        theme::MaterialTheme,
    },
    row::row,
    spacer::spacer,
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_ui::{
    Callback, CallbackWith, Dp, Modifier, State, key, launch_once, remember, tessera, use_context,
};

fn usable_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
        && matches!(parts.next(), Some(Component::Normal(_)))
        && parts.next().is_none()
}

#[cfg(target_os = "android")]
fn directory(home: &Path, relative: &Path) -> std::io::Result<PathBuf> {
    let path = home.join(relative);
    let canonical = path.canonicalize()?;
    // Do not navigate through symlinks or resolve an alias outside this tree.
    if canonical == path && canonical.starts_with(home) && canonical.is_dir() {
        Ok(canonical)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Invalid guest directory",
        ))
    }
}

#[cfg(target_os = "android")]
fn folders(home: &Path, relative: &Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(directory(home, relative)?)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Ok(name) = entry.file_name().into_string()
            && usable_name(&name)
        {
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

#[cfg(target_family = "wasm")]
fn rel_posix(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(seg) => seg.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(target_family = "wasm")]
fn wasm_boot_progress(backend: &dl_backend::Backend) -> Option<dl_backend::WasmBootProgress> {
    if backend.terminal_available() {
        return None;
    }
    match backend.wasm_terminal_state() {
        Some(dl_backend::WasmGuestState::Booting(p) | dl_backend::WasmGuestState::Probing(p)) => {
            Some(p)
        }
        _ => None,
    }
}

#[tessera]
pub(crate) fn folder_tree(
    close: Callback,
    choose: CallbackWith<PathBuf>,
    submit_error: Option<String>,
) {
    #[cfg(target_os = "android")]
    let home = remember(|| crate::android::guest_home().ok());
    #[cfg(target_family = "wasm")]
    let home = remember(|| Some(PathBuf::from("/root")));
    let location = remember(PathBuf::new);
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let root_modifier = {
        let base = Modifier::new().fill_max_size();
        #[cfg(target_os = "android")]
        {
            crate::app::safe_content(base).padding_all(Dp(16.0))
        }
        #[cfg(target_family = "wasm")]
        {
            base.padding_all(Dp(20.0))
        }
    };
    column().modifier(root_modifier).children(move || {
        row()
            .modifier(Modifier::new().fill_max_width())
            .cross_axis_alignment(CrossAxisAlignment::Center)
            .children(move || {
                icon_button()
                    .standard()
                    .round()
                    .icon(filled::CLOSE_SVG)
                    .accessibility_label(I18N.text("drawer-cancel"))
                    .on_click_shared(close);
                spacer().modifier(Modifier::new().width(Dp(8.0)));
                text(I18N.text("drawer-choose-folder")).style(theme.typography.title_large);
            });
        spacer().modifier(Modifier::new().height(Dp(12.0)));
        if let Some(home) = home.get() {
            let path = location.get();
            let error = submit_error.clone();
            key(path.clone(), || {
                folder_level(home, path, location, choose).submit_error_optional(error);
            });
        } else {
            text(I18N.text("folder-tree-unavailable")).color(theme.color_scheme.error);
        }
    });
}

#[tessera]
fn folder_level(
    home: PathBuf,
    path: PathBuf,
    location: State<PathBuf>,
    choose: CallbackWith<PathBuf>,
    submit_error: Option<String>,
) {
    let listing = remember(|| None::<Result<Arc<Vec<String>>, ()>>);
    let name = remember(|| None::<String>);
    let error = remember(|| None::<&'static str>);
    #[cfg(target_family = "wasm")]
    let creating = remember(|| false);
    #[cfg(target_family = "wasm")]
    let boot_progress = remember(|| {
        crate::host::with_backend(|b| Ok(wasm_boot_progress(b)))
            .ok()
            .flatten()
    });
    let parent = path.parent().map(Path::to_path_buf);
    #[cfg(target_os = "android")]
    let guest_path = Path::new("/root").join(&path).display().to_string();
    #[cfg(target_family = "wasm")]
    let guest_path = {
        let rel = rel_posix(&path);
        if rel.is_empty() {
            String::from("/root")
        } else {
            format!("/root/{rel}")
        }
    };
    let home = Arc::new(home);
    let path = Arc::new(path);
    #[cfg(target_os = "android")]
    {
        let root = home.clone();
        let relative = path.clone();
        launch_once(async move {
            let result = tokio::task::spawn_blocking(move || folders(&root, &relative)).await;
            listing.set(Some(match result {
                Ok(Ok(dirs)) => Ok(Arc::new(dirs)),
                _ => Err(()),
            }));
        });
    }
    #[cfg(target_family = "wasm")]
    {
        let updates = remember(crate::host::conversation_updates);
        launch_once(async move {
            let Some((backend, mut updates)) = updates.get() else {
                return;
            };
            loop {
                let _ = *updates.borrow_and_update();
                if listing.with(|r| r.is_some()) {
                    boot_progress.set_if_changed(None);
                    break;
                }
                if let Some(backend) = backend.upgrade()
                    && let Ok(backend) = backend.lock()
                {
                    boot_progress.set_if_changed(wasm_boot_progress(&backend));
                }
                if updates.changed().await.is_err() {
                    break;
                }
            }
        });
        let rel = rel_posix(&path);
        launch_once(async move {
            let future = crate::host::with_backend(|b| b.wasm_list_home_dirs(&rel));
            let result = match future {
                Ok(fut) => fut.await,
                Err(err) => Err(err),
            };
            listing.set(Some(match result {
                Ok(dirs) => {
                    let filtered = dirs
                        .into_iter()
                        .filter(|entry| usable_name(entry))
                        .collect();
                    Ok(Arc::new(filtered))
                }
                Err(_) => Err(()),
            }));
        });
    }
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let loaded = listing.with(|result| matches!(result, Some(Ok(_))));
    #[cfg(target_family = "wasm")]
    let busy = creating.get();
    #[cfg(target_os = "android")]
    let busy = false;
    column()
        .modifier(Modifier::new().weight(1.0).fill_max_width())
        .children(move || {
            if let Some(parent) = parent.clone() {
                button()
                    .variant(ButtonVariant::Text)
                    .enabled(!busy)
                    .on_click(move || location.set(parent.clone()))
                    .child(|| text(I18N.text("folder-tree-up")));
            }
            text(guest_path.clone())
                .single_line(true)
                .style(theme.typography.title_medium);
            spacer().modifier(Modifier::new().height(Dp(8.0)));
            let list = lazy_column().modifier(Modifier::new().weight(1.0).fill_max_width());
            match listing.get() {
                None => {
                    #[cfg(target_family = "wasm")]
                    {
                        if let Some(progress) = boot_progress.get() {
                            list.item(move || {
                                crate::composer::terminal_boot_progress_header(progress);
                            });
                        } else {
                            list.item(|| {
                                linear_progress_indicator()
                                    .modifier(Modifier::new().fill_max_width())
                                    .accessibility_label(I18N.text("drawer-loading"));
                            });
                        }
                    }
                    #[cfg(not(target_family = "wasm"))]
                    {
                        list.item(|| {
                            linear_progress_indicator()
                                .modifier(Modifier::new().fill_max_width())
                                .accessibility_label(I18N.text("drawer-loading"));
                        });
                    }
                }
                Some(Ok(dirs)) if dirs.is_empty() => {
                    list.item(|| text(I18N.text("folder-tree-empty")));
                }
                Some(Err(())) => {
                    list.item(move || {
                        text(I18N.text("folder-tree-unavailable")).color(theme.color_scheme.error)
                    });
                }
                Some(Ok(dirs)) => {
                    let keys = dirs.clone();
                    let parent = path.clone();
                    list.items_with_key(
                        dirs.len(),
                        move |i| keys[i].clone(),
                        move |i| {
                            let label = dirs[i].clone();
                            let next = parent.join(&label);
                            list_item()
                                .headline(label)
                                .min_height(Dp(48.0))
                                .leading(|| icon().painter(filled::FOLDER_SVG))
                                .trailing(|| icon().painter(filled::CHEVRON_RIGHT_SVG))
                                .on_click(move || location.set(next.clone()));
                        },
                    );
                }
            }
            spacer().modifier(Modifier::new().height(Dp(8.0)));

            let draft = name.get();
            if draft.is_some() {
                text_field()
                    .outlined()
                    .modifier(Modifier::new().fill_max_width())
                    .min_width(Dp::ZERO)
                    .label(I18N.text("folder-tree-name"))
                    .on_change(move |value: String| {
                        name.set(Some(value.clone()));
                        error.set(None);
                        value
                    });
                spacer().modifier(Modifier::new().height(Dp(8.0)));
            }
            if let Some(message) = error.get() {
                text(I18N.text(message)).color(theme.color_scheme.error);
            } else if let Some(message) = submit_error.clone() {
                text(I18N.format("drawer-error", [("reason", message.into())]))
                    .color(theme.color_scheme.error);
            }
            let home = home.clone();
            let path = path.clone();
            let selected_guest_path = guest_path.clone();
            flow_row()
                .item_spacing(Dp(8.0))
                .line_spacing(Dp(4.0))
                .children(move || {
                    let root = home.clone();
                    let relative = path.clone();
                    let select_guest = selected_guest_path.clone();
                    let _ = &root;
                    if draft.is_some() {
                        button()
                            .variant(ButtonVariant::Text)
                            .enabled(!busy)
                            .on_click(move || {
                                name.set(None);
                                error.set(None);
                            })
                            .child(|| text(I18N.text("drawer-cancel")));
                        button()
                            .enabled(
                                !busy && draft.as_deref().is_some_and(|s| usable_name(s.trim())),
                            )
                            .on_click(move || {
                                if let Some(draft) = name.get() {
                                    let folder = draft.trim().to_owned();
                                    if !usable_name(&folder) {
                                        error.set(Some("folder-tree-create-failed"));
                                        return;
                                    }
                                    #[cfg(target_os = "android")]
                                    {
                                        if directory(&root, &relative)
                                            .and_then(|dir| std::fs::create_dir(dir.join(&folder)))
                                            .is_ok()
                                        {
                                            location.set(relative.join(folder));
                                        } else {
                                            error.set(Some("folder-tree-create-failed"));
                                        }
                                    }
                                    #[cfg(target_family = "wasm")]
                                    {
                                        let next_path = relative.join(&folder);
                                        let child_rel = rel_posix(&next_path);
                                        creating.set(true);
                                        error.set(None);
                                        tessera_ui::spawn_local(async move {
                                            let future = crate::host::with_backend(|b| {
                                                b.wasm_create_home_dir(&child_rel)
                                            });
                                            let result = match future {
                                                Ok(fut) => fut.await,
                                                Err(err) => Err(err),
                                            };
                                            creating.set(false);
                                            if result.is_ok() {
                                                location.set(next_path);
                                            } else {
                                                error.set(Some("folder-tree-create-failed"));
                                            }
                                        })
                                        .detach();
                                    }
                                }
                            })
                            .child(|| text(I18N.text("folder-tree-create")));
                    } else {
                        button()
                            .variant(ButtonVariant::Text)
                            .enabled(loaded && !busy)
                            .on_click(move || {
                                name.set(Some(String::new()));
                                error.set(None);
                            })
                            .child(|| text(I18N.text("folder-tree-new")));
                        button()
                            .enabled(loaded && !busy)
                            .on_click(move || {
                                #[cfg(target_os = "android")]
                                match directory(&root, &relative) {
                                    Ok(folder) => choose.call(folder),
                                    Err(_) => error.set(Some("folder-tree-unavailable")),
                                }
                                #[cfg(target_family = "wasm")]
                                {
                                    choose.call(PathBuf::from(select_guest.clone()));
                                }
                                let _ = &select_guest;
                            })
                            .child(|| {
                                text(I18N.text(if cfg!(target_family = "wasm") {
                                    "folder-tree-select-project"
                                } else {
                                    "folder-tree-select"
                                }))
                            });
                    }
                });
        });
}
