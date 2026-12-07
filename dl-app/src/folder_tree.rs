use crate::res::I18N;
use std::{
    fs, io,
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
    !name.contains(['/', ':', '\0'])
        && matches!(parts.next(), Some(Component::Normal(_)))
        && parts.next().is_none()
}

fn directory(home: &Path, relative: &Path) -> io::Result<PathBuf> {
    let path = home.join(relative);
    let canonical = path.canonicalize()?;
    // Do not navigate through symlinks or resolve an alias outside this tree.
    if canonical == path && canonical.starts_with(home) && canonical.is_dir() {
        Ok(canonical)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid guest directory",
        ))
    }
}

fn folders(home: &Path, relative: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(directory(home, relative)?)? {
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

#[tessera]
pub(crate) fn folder_tree(
    close: Callback,
    choose: CallbackWith<PathBuf>,
    submit_error: Option<String>,
) {
    let home = remember(|| crate::android::guest_home().ok());
    let location = remember(PathBuf::new);
    let theme = use_context::<MaterialTheme>().unwrap().get();
    column()
        .modifier(crate::app::safe_content(Modifier::new().fill_max_size()).padding_all(Dp(16.0)))
        .children(move || {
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
    let parent = path.parent().map(Path::to_path_buf);
    let guest_path = Path::new("/root").join(&path).display().to_string();
    let home = Arc::new(home);
    let path = Arc::new(path);
    let root = home.clone();
    let relative = path.clone();
    launch_once(async move {
        let result = tokio::task::spawn_blocking(move || folders(&root, &relative)).await;
        listing.set(Some(match result {
            Ok(Ok(dirs)) => Ok(Arc::new(dirs)),
            _ => Err(()),
        }));
    });
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let loaded = listing.with(|result| matches!(result, Some(Ok(_))));
    column()
        .modifier(Modifier::new().weight(1.0).fill_max_width())
        .children(move || {
            if let Some(parent) = parent.clone() {
                button()
                    .variant(ButtonVariant::Text)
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
                    list.item(|| {
                        linear_progress_indicator()
                            .modifier(Modifier::new().fill_max_width())
                            .accessibility_label(I18N.text("drawer-loading"));
                    });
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
            flow_row()
                .item_spacing(Dp(8.0))
                .line_spacing(Dp(4.0))
                .children(move || {
                    let root = home.clone();
                    let relative = path.clone();
                    if draft.is_some() {
                        button()
                            .variant(ButtonVariant::Text)
                            .on_click(move || {
                                name.set(None);
                                error.set(None);
                            })
                            .child(|| text(I18N.text("drawer-cancel")));
                        button()
                            .enabled(draft.as_deref().is_some_and(|s| usable_name(s.trim())))
                            .on_click(move || {
                                if let Some(draft) = name.get() {
                                    let folder = draft.trim();
                                    if usable_name(folder)
                                        && directory(&root, &relative)
                                            .and_then(|dir| fs::create_dir(dir.join(folder)))
                                            .is_ok()
                                    {
                                        location.set(relative.join(folder));
                                    } else {
                                        error.set(Some("folder-tree-create-failed"));
                                    }
                                }
                            })
                            .child(|| text(I18N.text("folder-tree-create")));
                    } else {
                        button()
                            .variant(ButtonVariant::Text)
                            .enabled(loaded)
                            .on_click(move || {
                                name.set(Some(String::new()));
                                error.set(None);
                            })
                            .child(|| text(I18N.text("folder-tree-new")));
                        button()
                            .enabled(loaded)
                            .on_click(move || match directory(&root, &relative) {
                                Ok(folder) => choose.call(folder),
                                Err(_) => error.set(Some("folder-tree-unavailable")),
                            })
                            .child(|| text(I18N.text("folder-tree-select")));
                    }
                });
        });
}
