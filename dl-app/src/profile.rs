use crate::{host::with_backend, res::I18N};
use dl_backend::{AvatarPreset, ProfileAvatar, ProfileChange, UserProfile, UserProfileUpdate};
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment, MainAxisAlignment},
    boxed::boxed,
    column::column,
    flow_row::flow_row,
    image::image,
    md3::{
        icon::icon,
        list_item::{ListItemColors, ListItemDefaults, list_item},
        material_icons::{filled, outlined},
        menus::{MenuController, MenuPlacement, menu_anchor, menu_item},
        snackbar::{SnackbarHostController, snackbar_host},
        surface::{SurfaceStyle, surface},
        text::text,
        text_field::{TextFieldLineLimit, text_field},
        theme::MaterialTheme,
    },
    painter::Painter,
    shape_def::{RoundedCorner, Shape},
    spacer::spacer,
};
use tessera_foundation::modifier::{ModifierExt as _, Padding, SemanticsArgs};
use tessera_ui::{
    Asset, Callback, Color, Dp, LayoutCoordinates, Modifier, RenderSlot, State, accesskit::Role,
    modifier::FocusModifierExt as _, provide_context, remember, remember_with_key, tessera,
    use_context,
};

#[derive(Clone, Copy, PartialEq)]
struct ProfileState(State<UserProfile>);

impl ProfileState {
    fn update(self, patch: UserProfileUpdate<'_>) -> anyhow::Result<()> {
        let saved = with_backend(|backend| backend.update_user_profile(patch))?;
        self.0.set_if_changed(saved);
        Ok(())
    }
}

#[tessera]
pub(crate) fn profile_scope(child: RenderSlot) {
    let profile = remember(|| with_backend(|b| Ok(b.user_profile())).unwrap_or_default());
    provide_context(ProfileState(profile), || child.render());
}

fn name_or_default(name: Option<String>) -> String {
    name.unwrap_or_else(|| I18N.text("message-user"))
}

const AVATAR_PREVIEW_SIDE: Dp = Dp(72.0);
const AVATAR_BADGE_OVERHANG: Dp = Dp(4.0);
const AVATAR_OPTION_SIDE: Dp = Dp(AVATAR_PREVIEW_SIDE.0 / 2.0);

#[tessera]
pub fn drawer_footer(on_settings: Callback) {
    let router = tessera_shard::use_router();
    let menu = remember(MenuController::new);
    let anchor = remember(LayoutCoordinates::default);
    column()
        .modifier(Modifier::new().fill_max_width())
        .main_axis_alignment(MainAxisAlignment::End)
        .children(move || {
            menu_anchor()
                .controller(menu)
                .window_anchor(anchor)
                .placement(MenuPlacement::AboveStart)
                .anchor_content(move || {
                    let name =
                        name_or_default(use_context::<ProfileState>().and_then(|ctx| {
                            ctx.get().0.with(|profile| profile.display_name.clone())
                        }));
                    list_item()
                        .shape(Shape::RoundedRectangle {
                            top_left: RoundedCorner::manual(Dp(16.0), 2.0),
                            top_right: RoundedCorner::manual(Dp(16.0), 2.0),
                            bottom_left: RoundedCorner::ZERO,
                            bottom_right: RoundedCorner::ZERO,
                        })
                        .modifier(Modifier::new().fill_max_width().on_layout_coordinates(
                            move |coords| {
                                anchor.set_if_changed(coords);
                            },
                        ))
                        .colors(ListItemColors {
                            container_color: Color::TRANSPARENT,
                            ..ListItemDefaults::colors(
                                &use_context::<MaterialTheme>().unwrap().get().color_scheme,
                            )
                        })
                        .leading(|| profile_avatar(Dp(40.0)))
                        .headline(name.clone())
                        .accessibility_label(I18N.format("profile-menu", [("name", name.into())]))
                        .on_click(move || menu.with_mut(MenuController::toggle));
                })
                .menu_content(move |scope| {
                    menu_item()
                        .menu(scope.clone())
                        .label(I18N.text("workspace-settings"))
                        .on_click_shared(on_settings);
                    menu_item()
                        .menu(scope.clone())
                        .label(I18N.text("archive-title"))
                        .on_click(move || {
                            router.with_mut(|router| {
                                router.push(crate::settings::ArchivedSessionsPageDestination {})
                            })
                        });
                    menu_item()
                        .menu(scope)
                        .label(I18N.text("profile-quit"))
                        .on_click(tessera_platform::window::close);
                });
        });
}

#[tessera]
pub(crate) fn profile_avatar(size: Dp, announce_owner: Option<bool>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let profile =
        use_context::<ProfileState>().map_or_else(UserProfile::default, |ctx| ctx.get().0.get());
    let (png, preset) = match profile.avatar {
        Some(ProfileAvatar::Image(png)) => (Some(png), None),
        Some(ProfileAvatar::Preset(preset)) => (None, Some(preset)),
        None => (None, None),
    };
    let picture = remember_with_key(png.clone(), || png.map(Painter::from)).get();
    let initials = profile.display_name.as_deref().map(initials);
    let scheme = theme.color_scheme;
    let mut modifier = Modifier::new().size(size, size);
    if announce_owner.unwrap_or(false) {
        modifier = modifier.semantics(SemanticsArgs {
            role: Some(Role::Image),
            label: Some(name_or_default(profile.display_name)),
            merge_descendants: true,
            ..Default::default()
        });
    }
    surface()
        .modifier(modifier)
        .shape(Shape::Ellipse)
        .style(
            preset
                .map_or(scheme.secondary_container, |preset| {
                    preset_art(Some(preset), &scheme).1
                })
                .into(),
        )
        .content_alignment(Alignment::Center)
        .block_input(false)
        .clip_content(true)
        .child(move || {
            if let Some(picture) = &picture {
                image()
                    .painter(picture.clone())
                    .modifier(Modifier::new().size(size, size));
            } else if let Some(preset) = preset {
                let (asset, _, ink) = preset_art(Some(preset), &scheme);
                icon().painter(asset).size(Dp(size.0 * 0.86)).tint(ink);
            } else if let Some(initials) = &initials {
                let font_size = Dp(size.0 * 0.38);
                text(initials.clone())
                    .single_line(true)
                    .size(font_size)
                    .line_height(Dp(font_size.0 * 1.5))
                    .color(scheme.on_secondary_container);
            } else {
                icon()
                    .painter(outlined::PERSON_SVG)
                    .size(Dp(size.0 * 0.55))
                    .tint(scheme.on_secondary_container);
            }
        });
}

fn initials(name: &str) -> String {
    let mut words = name.split_whitespace();
    let mut first = words.next().unwrap_or_default().chars();
    first
        .next()
        .into_iter()
        .chain(
            words
                .next()
                .and_then(|word| word.chars().next())
                .or_else(|| first.next()),
        )
        .flat_map(char::to_uppercase)
        .take(2)
        .collect()
}

#[tessera]
pub(crate) fn display_name_setting() {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let profile = use_context::<ProfileState>().unwrap().get();
    let messages = use_context::<ProfileMessages>().unwrap().get();
    let initial = remember(|| profile.0.get().display_name.unwrap_or_default()).get();
    let draft = remember(|| initial.clone());
    let error = remember(|| None);
    let current_error = error.get();
    let helper = current_error.unwrap_or("profile-name-help");
    text_field()
        .outlined()
        .modifier(Modifier::new().fill_max_width())
        .min_width(Dp::ZERO)
        .line_limit(TextFieldLineLimit::SingleLine)
        .label(I18N.text("profile-name"))
        .accessibility_label(I18N.text("profile-name"))
        .accessibility_description(I18N.text(helper))
        .initial_text(initial)
        .is_error(current_error.is_some())
        .on_change(move |value: String| {
            draft.set_if_changed(value.clone());
            let next = save_name(profile, &value);
            if error.set_if_changed(next)
                && let Some(key) = next
            {
                messages.show(key);
            }
            value
        })
        .on_submit(move || {
            let next = save_name(profile, &draft.get());
            error.set_if_changed(next);
            if let Some(key) = next {
                messages.show(key);
            }
        });
    spacer().modifier(Modifier::new().height(Dp(8.0)));
    text(I18N.text("profile-name-help"))
        .style(theme.typography.body_small)
        .color(theme.color_scheme.on_surface_variant);
}

fn save_name(profile: ProfileState, raw: &str) -> Option<&'static str> {
    let name = raw.trim();
    if name.chars().count() > 40
        || raw
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Some("profile-name-invalid");
    }
    let desired = (!name.is_empty()).then_some(name);
    if profile.0.with(|p| p.display_name.as_deref() == desired) {
        return None;
    }
    profile
        .update(UserProfileUpdate {
            display_name: desired.map_or(ProfileChange::Clear, ProfileChange::Set),
            ..Default::default()
        })
        .err()
        .map(|_| "profile-name-save-error")
}

#[tessera]
pub(crate) fn avatar_setting() {
    let profile = use_context::<ProfileState>().unwrap().get();
    let messages = use_context::<ProfileMessages>().unwrap().get();
    let current = profile.0.with(|p| match p.avatar {
        None => Some(None),
        Some(ProfileAvatar::Preset(id)) => Some(Some(id)),
        Some(ProfileAvatar::Image(_)) => None,
    });
    let picking = remember(|| false);
    let busy = picking.get();

    #[cfg(any(
        windows,
        target_os = "linux",
        target_os = "macos",
        target_family = "wasm"
    ))]
    tessera_ui::launch(busy, async move {
        if busy {
            let result = pick_avatar(profile).await;
            if picking.is_alive() {
                picking.set(false);
                if let Err(key) = result {
                    messages.show(key);
                }
            }
        }
    });

    flow_row()
        .item_spacing(Dp(12.0))
        .line_spacing(Dp(8.0))
        .cross_axis_alignment(CrossAxisAlignment::End)
        .children(move || {
            avatar_picker(
                current.is_none(),
                !busy
                    && cfg!(any(
                        windows,
                        target_os = "linux",
                        target_os = "macos",
                        target_family = "wasm"
                    )),
                Callback::new(move || picking.set(true)),
            );
            flow_row()
                .modifier(Modifier::new().padding(Padding::new(
                    Dp::ZERO,
                    Dp::ZERO,
                    Dp::ZERO,
                    AVATAR_BADGE_OVERHANG,
                )))
                .item_spacing(Dp(6.0))
                .line_spacing(Dp(4.0))
                .children(move || {
                    for preset in [
                        None,
                        Some(AvatarPreset::Orbit),
                        Some(AvatarPreset::Arc),
                        Some(AvatarPreset::Kite),
                        Some(AvatarPreset::Bloom),
                    ] {
                        let selected = current == Some(preset);
                        avatar_option(
                            selected,
                            !busy,
                            Callback::new(move || {
                                if selected {
                                    return;
                                }
                                if profile
                                    .update(UserProfileUpdate {
                                        avatar: preset.map_or(ProfileChange::Clear, |id| {
                                            ProfileChange::Set(ProfileAvatar::Preset(id))
                                        }),
                                        ..Default::default()
                                    })
                                    .is_err()
                                {
                                    messages.show("profile-avatar-change-error");
                                }
                            }),
                        )
                        .preset_optional(preset);
                    }
                });
        });
}

#[tessera]
fn avatar_option(selected: bool, enabled: bool, select: Callback, preset: Option<AvatarPreset>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let (asset, fill, ink) = preset_art(preset, &scheme);
    let label = match preset {
        None => "profile-avatar-default",
        Some(AvatarPreset::Orbit) => "profile-avatar-orbit",
        Some(AvatarPreset::Arc) => "profile-avatar-arc",
        Some(AvatarPreset::Kite) => "profile-avatar-kite",
        Some(AvatarPreset::Bloom) => "profile-avatar-bloom",
    };
    surface()
        .modifier(Modifier::new().size(AVATAR_OPTION_SIDE, AVATAR_OPTION_SIDE))
        .shape(theme.shapes.small)
        .style(fill.into())
        .clip_content(true)
        .enabled(enabled)
        .show_focus_indicator(true)
        .accessibility_role(Role::Button)
        .accessibility_toggled(selected.into())
        .accessibility_label(I18N.text(label))
        .content_alignment(Alignment::Center)
        .on_click_shared(select)
        .child(move || {
            boxed()
                .alignment(Alignment::Center)
                .modifier(Modifier::new().fill_max_size())
                .children(move || {
                    icon()
                        .painter(asset)
                        .size(if preset.is_some() {
                            Dp(30.0)
                        } else {
                            AVATAR_OPTION_SIDE
                        })
                        .tint(ink);
                    if selected {
                        surface()
                            .modifier(
                                Modifier::new()
                                    .size(Dp(16.0), Dp(16.0))
                                    .align(Alignment::BottomEnd),
                            )
                            .shape(Shape::Ellipse)
                            .style(scheme.primary.into())
                            .block_input(false)
                            .content_alignment(Alignment::Center)
                            .child(move || {
                                icon()
                                    .painter(filled::CHECK_SVG)
                                    .size(Dp(12.0))
                                    .tint(scheme.on_primary)
                            });
                    }
                });
        });
}

fn preset_art(
    preset: Option<AvatarPreset>,
    scheme: &tessera_components::md3::theme::MaterialColorScheme,
) -> (Asset, Color, Color) {
    use crate::res::avatars::*;
    match preset {
        None => (
            CHECKER_SVG,
            scheme.surface_container,
            scheme.outline_variant,
        ),
        Some(AvatarPreset::Orbit) => (
            ORBIT_SVG,
            scheme.primary_container,
            scheme.on_primary_container,
        ),
        Some(AvatarPreset::Arc) => (
            ARC_SVG,
            scheme.secondary_container,
            scheme.on_secondary_container,
        ),
        Some(AvatarPreset::Kite) => (
            KITE_SVG,
            scheme.tertiary_container,
            scheme.on_tertiary_container,
        ),
        Some(AvatarPreset::Bloom) => (BLOOM_SVG, scheme.secondary, scheme.on_secondary),
    }
}

#[tessera]
fn avatar_picker(has_avatar: bool, enabled: bool, select: Callback) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let picker_side = Dp(AVATAR_PREVIEW_SIDE.0 + AVATAR_BADGE_OVERHANG.0);
    // The pencil is a sibling overlay, not part of the avatar's input bounds or focus ring.
    boxed()
        .modifier(Modifier::new().size(picker_side, picker_side))
        .children(move || {
            surface()
                .modifier(Modifier::new().size(AVATAR_PREVIEW_SIDE, AVATAR_PREVIEW_SIDE))
                .shape(Shape::Ellipse)
                .style(Color::TRANSPARENT.into())
                .enabled(enabled)
                .show_focus_indicator(true)
                .accessibility_role(Role::Button)
                .accessibility_label(I18N.text(if has_avatar {
                    "profile-avatar-replace"
                } else {
                    "profile-avatar-choose"
                }))
                .on_click_shared(select)
                .child(|| profile_avatar(AVATAR_PREVIEW_SIDE));
            surface()
                .modifier(
                    Modifier::new()
                        .size(Dp(28.0), Dp(28.0))
                        .align(Alignment::BottomEnd),
                )
                .shape(Shape::Ellipse)
                .style(SurfaceStyle::FilledOutlined {
                    fill_color: scheme.surface_container_high,
                    border_color: scheme.surface_container_lowest,
                    border_width: Dp(2.0),
                })
                .block_input(false)
                .content_alignment(Alignment::Center)
                .child(move || {
                    icon()
                        .painter(outlined::EDIT_SVG)
                        .size(Dp(16.0))
                        .tint(scheme.on_surface)
                });
        });
}

#[cfg(any(
    windows,
    target_os = "linux",
    target_os = "macos",
    target_family = "wasm"
))]
async fn pick_avatar(profile: ProfileState) -> Result<(), &'static str> {
    use dl_backend::PreparedAvatar;

    let mut picker = rfd::AsyncFileDialog::new()
        .set_title(I18N.text("profile-avatar-choose"))
        .add_filter(I18N.text("profile-avatar-filter"), &["png", "jpg", "jpeg"]);
    if let Some(ctx) = tessera_ui::PluginContext::current() {
        picker = picker.set_parent(ctx.window());
    }
    let Some(file) = picker.pick_file().await else {
        return Ok(());
    };
    #[cfg(not(target_family = "wasm"))]
    let avatar = {
        use std::{fs::File, io::BufReader};
        let path = file.path().to_owned();
        tessera_ui::on(tessera_ui::Dispatcher::Io, async move {
            let file = File::open(path).map_err(|_| "profile-avatar-read-error")?;
            PreparedAvatar::decode(BufReader::new(file)).map_err(|_| "profile-avatar-decode-error")
        })
        .await?
    };
    #[cfg(target_family = "wasm")]
    let avatar = {
        let bytes = file.read().await;
        PreparedAvatar::decode(std::io::Cursor::new(bytes))
            .map_err(|_| "profile-avatar-decode-error")?
    };
    profile
        .update(UserProfileUpdate {
            avatar: ProfileChange::Set(ProfileAvatar::Image(avatar)),
            ..Default::default()
        })
        .map_err(|_| "profile-avatar-save-error")
}

#[derive(Clone, Copy, PartialEq)]
struct ProfileMessages(State<SnackbarHostController>);

impl ProfileMessages {
    fn show(self, key: &str) {
        self.0.with_mut(|host| {
            host.show_snackbar(I18N.text(key));
        });
    }
}

#[tessera]
pub(crate) fn profile_messages(content: RenderSlot) {
    let messages = ProfileMessages(remember(SnackbarHostController::new));
    boxed()
        .modifier(Modifier::new().fill_max_size())
        .children(move || {
            provide_context(messages, || content.render());
            snackbar_host()
                .controller(messages.0)
                .modifier(Modifier::new().align(Alignment::BottomCenter));
        });
}

#[cfg(all(test, feature = "headless", windows))]
mod tests {
    use super::*;
    use tessera_components::{ComponentsPackage, md3::theme::material_theme};
    use tessera_ui::{EntryPoint, headless::HeadlessConfig, winit::keyboard::NamedKey};

    #[tessera_ui::entry]
    fn avatar_picker_entry() -> EntryPoint {
        EntryPoint::new(|| {
            material_theme().child(|| {
                boxed()
                    .modifier(Modifier::new().fill_max_size())
                    .alignment(Alignment::Center)
                    .children(|| avatar_picker(false, true, Callback::noop()));
            });
        })
        .package(ComponentsPackage)
        .package(crate::res::i18n())
    }

    #[test]
    #[ignore = "requires a headless GPU adapter"]
    fn focus_ring_follows_the_avatar_not_the_pencil_overlay() {
        const WIDTH: usize = 240;
        let mut renderer = avatar_picker_entry()
            .into_headless(HeadlessConfig {
                width: WIDTH as u32,
                height: 240,
                scale_factor: 1.5,
                ..Default::default()
            })
            .unwrap();
        renderer.render_frames(4);
        fn focus_targets(node: &serde_json::Value, bounds: &mut Vec<serde_json::Value>) {
            if node["accessibility"]["focusable"] == true {
                bounds.push(node["bounds"].clone());
            }
            for child in node["children"].as_array().unwrap() {
                focus_targets(child, bounds);
            }
        }
        let mut targets = Vec::new();
        focus_targets(&renderer.snapshot()["root"], &mut targets);
        assert_eq!(
            targets.len(),
            1,
            "the decorative pencil must not be focusable"
        );
        let pixel = |field| targets[0][field].as_f64().unwrap().round() as usize;
        let (x, y, side) = (pixel("x"), pixel("y"), pixel("width"));
        assert_eq!((side, pixel("height")), (108, 108));

        let before = renderer.read_pixels().unwrap();
        renderer.press_key(NamedKey::Tab);
        renderer.render_frames(2);
        let after = renderer.read_pixels().unwrap();
        let changed = |x, y| {
            let start = 4 * (y * WIDTH + x);
            before[start..start + 3] != after[start..start + 3]
        };
        let left: Vec<_> = (0..13)
            .filter(|&i| changed(x - i - 1, y + side / 2))
            .collect();
        let right: Vec<_> = (0..13)
            .filter(|&i| changed(x + side + i, y + side / 2))
            .collect();
        assert!(
            !left.is_empty() && !right.is_empty(),
            "missing focus ring: {left:?} / {right:?}"
        );
        assert!(
            left[0].abs_diff(right[0]) <= 1,
            "off-center focus ring: {left:?} / {right:?}"
        );
    }
}
