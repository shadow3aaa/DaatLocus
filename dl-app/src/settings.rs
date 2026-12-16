use crate::{
    app::{
        AppWindow, SETTINGS_BACK_BUTTON_WIDTH, SIDEBAR_WIDTH, TopBarNavigation, content_insets,
        main_top_bar, safe_content, safe_dialog, settings_back_button, window_drag_area,
    },
    appearance::{Appearance, ThemeMode},
    host::with_backend,
    profile::{avatar_setting, display_name_setting, profile_messages},
    providers::{ProviderPage, provider_scope},
    res::I18N,
};
use dl_backend::FrontendSettingsUpdate;
use tessera_components::{
    alignment::{Alignment, CrossAxisAlignment},
    boxed::boxed,
    column::column,
    flow_row::flow_row,
    md3::{
        app_bar::{
            AppBarDefaults, AppBarScrollBehavior, AppBarScrollController, TopAppBarVariant,
            app_bar_scroll_provider, top_app_bar,
        },
        button::ButtonVariant,
        button_groups::{
            ButtonGroupsController, ButtonGroupsSize, ButtonGroupsStyle, button_groups,
        },
        icon::icon,
        icon_button::{IconButtonSize, icon_button},
        list_item::{ListItemColors, ListItemDefaults, ListItemVerticalAlignment, list_item},
        material_icons::{filled, outlined},
        modifier::ModifierExt as _,
        scaffold::scaffold,
        scrollable::ScrollableController,
        slider::slider,
        surface::surface,
        switch::switch,
        text::text,
        text_field::{TextFieldLineLimit, text_field},
        theme::MaterialTheme,
    },
    modifier::ModifierExt as _,
    painter::Painter,
    row::row,
    shape_def::Shape,
    spacer::spacer,
};
use tessera_foundation::modifier::{ModifierExt as _, Padding, SemanticsArgs};
use tessera_shard::{RouterController, shard, use_router};
use tessera_ui::{
    AxisConstraint, Callback, CallbackWith, Color, Dp, Modifier, Px, PxSize, RenderSlot,
    RenderSlotWith, accesskit::Role, key, remember, renderer::AppTitleBar, tessera, use_context,
};

const SETTINGS_CONTENT_MAX_WIDTH: Dp = Dp(640.0);
#[path = "default_models.rs"]
pub(crate) mod default_models;
#[path = "session_settings.rs"]
mod session_settings;
#[path = "web_search_settings.rs"]
mod web_search_settings;
pub(crate) use session_settings::ArchivedSessionsPageDestination;
const SETTINGS_CONTENT_PADDING: Dp = Dp(24.0);
const SETTINGS_PANE_INSET: Dp = Dp(8.0);
const SETTINGS_TOOLBAR_BOTTOM_INSET: Dp = Dp(12.0);
// Tessera's horizontal floating toolbar is 64dp high. Leave the usual content
// gap above it at the end of a scroll, not outside the viewport.
pub(crate) const SETTINGS_TOOLBAR_SCROLL_TAIL: Dp =
    Dp(64.0 + SETTINGS_TOOLBAR_BOTTOM_INSET.0 + SETTINGS_CONTENT_PADDING.0);

#[tessera]
fn settings_dialog(close: Callback, title: String, content: RenderSlot) {
    safe_dialog(close)
        .accessibility_label(title)
        .content(move || {
            boxed()
                .modifier(Modifier::new().size_in(None, Some(Dp(400.0)), None, None))
                .children_shared(content);
        });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Category {
    General,
    User,
    Models,
    Agent,
    Automations,
}

const CATEGORY_GROUPS: [(&str, &[Category]); 2] = [
    ("settings-preferences", &[Category::General, Category::User]),
    (
        "settings-ai-automation",
        &[Category::Models, Category::Agent, Category::Automations],
    ),
];

impl Category {
    fn title(self) -> &'static str {
        match self {
            Self::General => "settings-general",
            Self::User => "settings-user",
            Self::Models => "settings-ai-services",
            Self::Agent => "settings-agent",
            Self::Automations => "settings-automations",
        }
    }

    fn icon(self) -> Painter {
        match self {
            Self::General => outlined::TUNE_SVG,
            Self::User => outlined::PERSON_SVG,
            Self::Models => outlined::SMART_TOY_SVG,
            Self::Agent => outlined::TERMINAL_SVG,
            Self::Automations => outlined::SCHEDULE_SVG,
        }
        .into()
    }

    fn pages(self) -> &'static [Page] {
        match self {
            Self::General => &[Page::Appearance, Page::ChatDisplay],
            Self::User => &[Page::Profile, Page::Connections],
            Self::Models => &[Page::Defaults, Page::Providers],
            Self::Agent => &[
                Page::Prompts,
                Page::Search,
                Page::SearchProviders,
                Page::Notes,
                Page::Mcp,
            ],
            Self::Automations => &[],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Appearance,
    ChatDisplay,
    Profile,
    Connections,
    Defaults,
    Providers,
    Prompts,
    Search,
    SearchProviders,
    Notes,
    Mcp,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Self::Appearance => "settings-appearance-language",
            Self::ChatDisplay => "settings-chat-display",
            Self::Profile => "profile-details",
            Self::Connections => "settings-connections",
            Self::Defaults => "settings-default-models",
            Self::Providers => "settings-providers",
            Self::Prompts => "settings-system-prompts",
            Self::Search => "settings-web-search",
            Self::SearchProviders => "settings-web-search-providers",
            Self::Notes => "settings-notes",
            Self::Mcp => "settings-mcp-tools",
        }
    }

    fn icon(self) -> Painter {
        match self {
            Self::Appearance => outlined::PALETTE_SVG,
            Self::ChatDisplay => outlined::FORUM_SVG,
            Self::Profile => outlined::PERSON_SVG,
            Self::Connections => outlined::LINK_SVG,
            Self::Defaults => outlined::SMART_TOY_SVG,
            Self::Providers => outlined::DNS_SVG,
            Self::Prompts => outlined::TERMINAL_SVG,
            Self::Search => filled::SEARCH_SVG,
            Self::SearchProviders => outlined::DNS_SVG,
            Self::Notes => outlined::EDIT_NOTE_SVG,
            Self::Mcp => outlined::EXTENSION_SVG,
        }
        .into()
    }
}

#[shard]
pub(crate) fn settings_page() {
    settings_shell();
}

pub(super) fn open_connections(router: &mut RouterController) {
    router.push(SettingsSubpageDestination {
        category: Category::User,
        page: Page::Connections,
    });
}

#[shard]
fn settings_category(category: Category) {
    settings_shell().active(category).detail(move || {
        if category == Category::Automations {
            session_settings::automations_content();
        } else {
            category_directory(category);
        }
    });
}

#[shard]
fn settings_subpage(category: Category, page: Page) {
    if page == Page::Providers {
        provider_scope(move |provider| {
            settings_shell()
                .active(category)
                .page(page)
                .provider(provider);
        });
    } else {
        settings_shell()
            .active(category)
            .page(page)
            .detail(move || match page {
                Page::Appearance => {
                    appearance_content();
                }
                Page::ChatDisplay => {
                    chat_display_content();
                }
                Page::Profile => {
                    user_content();
                }
                Page::Connections => {
                    session_settings::connection_settings();
                }
                Page::Defaults => {
                    default_models::models_form();
                }
                Page::Prompts => {
                    default_models::prompts_form();
                }
                Page::Search => {
                    web_search_settings::content();
                }
                Page::SearchProviders => {
                    web_search_settings::providers_content();
                }
                Page::Notes => {
                    session_settings::notes_content();
                }
                Page::Mcp => {
                    session_settings::mcp_content();
                }
                Page::Providers => unreachable!(),
            });
    }
}

/// Leave Settings for the page that opened it.
fn exit_settings(router: &mut RouterController) {
    while router.len() > 1 && !router.current_is::<SettingsPageDestination>() {
        router.pop();
    }
    if router.len() > 1 {
        router.pop();
    }
}

#[tessera]
fn settings_shell(
    active: Option<Category>,
    page: Option<Page>,
    detail: Option<RenderSlot>,
    provider: Option<ProviderPage>,
) {
    let router = use_router();
    let window = use_context::<AppWindow>().unwrap().get();
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let wide = window.expanded.get().unwrap_or(false);
    let back = Callback::new(move || {
        if provider.is_some_and(ProviderPage::back) {
            return;
        }
        router.with_mut(|router| {
            if router.len() > 1 {
                router.pop();
            }
        });
    });
    let mut entries = Vec::new();
    for &category in CATEGORY_GROUPS
        .iter()
        .flat_map(|(_, categories)| *categories)
    {
        let next = Callback::new(move || {
            router.with_mut(|router| {
                if router.current_is::<SettingsSubpageDestination>() {
                    router.pop();
                }
                if router.current_is::<SettingsCategoryDestination>() {
                    router.pop();
                }
                router.push(SettingsCategoryDestination { category });
            })
        });
        entries.push((category, next));
    }
    let select = CallbackWith::new(move |category| {
        if active == Some(category) {
            return;
        }
        let Some((_, next)) = entries.iter().find(|(item, _)| *item == category) else {
            return;
        };
        let next = *next;
        if provider.is_some_and(|page| page.guard_navigation(next)) {
            return;
        }
        next.call();
    });
    // Wide: the directory's back leaves Settings; a nested level in the
    // detail pane (the provider editor) has its own back there.
    let leave = Callback::new(move || router.with_mut(exit_settings));
    let exit = Callback::new(move || {
        if provider.is_some_and(|page| page.guard_navigation(leave)) {
            return;
        }
        leave.call();
    });
    let editing = provider.is_some_and(ProviderPage::editing);
    let close_editor = Callback::new(move || {
        if let Some(page) = provider {
            page.back();
        }
    });
    if wide {
        row()
            .modifier(
                Modifier::new()
                    .fill_max_size()
                    .background(theme.color_scheme.surface_container),
            )
            .children(move || {
                column()
                    .modifier(safe_content(
                        Modifier::new().width(SIDEBAR_WIDTH).fill_max_height(),
                    ))
                    .children(move || {
                        row()
                            .modifier(Modifier::new().fill_max_width().padding_all(Dp(8.0)))
                            .children(move || {
                                settings_back_button(exit);
                                spacer().modifier(window_drag_area(
                                    Modifier::new()
                                        .weight(1.0)
                                        .height(IconButtonSize::Medium.height()),
                                ));
                            });
                        settings_directory(select)
                            .active_optional(active)
                            .modifier(Modifier::new().fill_max_width().weight(1.0));
                    });
                let inset = SETTINGS_PANE_INSET;
                surface()
                    .modifier(
                        Modifier::new()
                            .weight(1.0)
                            .fill_max_height()
                            .padding(Padding::new(Dp::ZERO, inset, inset, inset)),
                    )
                    .shape(theme.shapes.extra_large)
                    .style(theme.color_scheme.surface.into())
                    .clip_content(true)
                    .block_input(false)
                    .child(move || {
                        if let Some(page) = provider {
                            crate::providers::provider_panel(page).back_shared(if editing {
                                close_editor
                            } else {
                                back
                            });
                        } else if let Some(category) = active {
                            settings_detail_page(
                                I18N.text(page.map_or(category.title(), Page::title)),
                                page == Some(Page::Profile),
                            )
                            .back_optional(page.map(|_| back))
                            .bounded(page == Some(Page::Mcp))
                            .content_optional(detail);
                        } else {
                            scaffold()
                                .modifier(Modifier::new().fill_max_size())
                                .window_insets_optional(content_insets())
                                .container_color(Color::TRANSPARENT)
                                .top_bar(move || {
                                    main_top_bar(
                                        String::new(),
                                        TopBarNavigation::None,
                                        window.maximized,
                                    );
                                })
                                .content(settings_overview);
                        }
                    });
            });
    } else if let Some(page) = provider {
        crate::providers::provider_panel(page)
            .back_shared(back)
            .standalone(true);
    } else if let Some(category) = active {
        settings_detail_page(
            I18N.text(page.map_or(category.title(), Page::title)),
            page == Some(Page::Profile),
        )
        .back_shared(back)
        .standalone(true)
        .bounded(page == Some(Page::Mcp))
        .content_optional(detail);
    } else {
        settings_directory(select).back_shared(back);
    }
}

#[tessera]
fn settings_overview() {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    boxed()
        .modifier(Modifier::new().fill_max_size().padding_all(Dp(24.0)))
        .alignment(Alignment::Center)
        .children(move || {
            text(I18N.text("settings-select-section"))
                .style(theme.typography.body_large)
                .color(theme.color_scheme.on_surface_variant);
        });
}

#[tessera]
fn settings_directory(
    active: Option<Category>,
    select: CallbackWith<Category>,
    modifier: Option<Modifier>,
    back: Option<Callback>,
) {
    settings_panel(I18N.text("workspace-settings"), move || {
        for (title, categories) in CATEGORY_GROUPS {
            let mut rows = Vec::new();
            if categories.contains(&Category::General) {
                rows.push(RenderSlotWith::new(theme_mode_setting));
            }
            for &category in categories {
                rows.push(RenderSlotWith::new(move |shape| {
                    settings_entry(
                        category,
                        I18N.text(category.title()),
                        category.icon(),
                        shape,
                        Callback::new(move || select.call(category)),
                    )
                    .active(active == Some(category));
                }));
            }
            settings_group(I18N.text(title), rows);
        }
    })
    .modifier_optional(modifier)
    .back_optional(back)
    .window_chrome(back.is_some())
    .role(Role::Navigation);
}

#[tessera]
fn category_directory(category: Category) {
    let router = use_router();
    let mut rows = Vec::new();
    for &page in category.pages() {
        rows.push(RenderSlotWith::new(move |shape| {
            settings_entry(
                category,
                I18N.text(page.title()),
                page.icon(),
                shape,
                Callback::new(move || {
                    router.with_mut(|router| {
                        router.push(SettingsSubpageDestination { category, page })
                    })
                }),
            );
        }));
    }
    settings_group_rows(rows);
}

#[tessera]
fn theme_mode_setting(shape: Shape) {
    let appearance = use_context::<Appearance>().unwrap().get();
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let options = [
        (
            ThemeMode::System,
            "settings-theme-system",
            outlined::DEVICES_SVG,
        ),
        (
            ThemeMode::Light,
            "settings-theme-light",
            outlined::LIGHT_MODE_SVG,
        ),
        (
            ThemeMode::Dark,
            "settings-theme-dark",
            outlined::DARK_MODE_SVG,
        ),
    ];
    let controller = remember(move || {
        let mut controller = ButtonGroupsController::new();
        let selected = appearance.settings.get().theme_mode;
        for (index, (mode, ..)) in options.into_iter().enumerate() {
            controller.set_selected(index, mode == selected);
        }
        controller
    });
    surface()
        .modifier(Modifier::new().fill_max_width())
        .shape(shape)
        .style(scheme.surface_container_lowest.into())
        .block_input(false)
        .child(move || {
            column()
                .modifier(Modifier::new().fill_max_width().padding_all(Dp(16.0)))
                .children(move || {
                    row()
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            settings_icon(
                                outlined::BRIGHTNESS_6_SVG,
                                scheme.primary_container,
                                scheme.on_primary_container,
                            );
                            spacer().modifier(Modifier::new().width(Dp(12.0)));
                            text(I18N.text("settings-theme"))
                                .style(theme.typography.body_large)
                                .color(scheme.on_surface);
                        });
                    spacer().modifier(Modifier::new().height(Dp(8.0)));
                    let group = button_groups()
                        .style(ButtonGroupsStyle::Connected)
                        .variant(ButtonVariant::Filled)
                        .size(ButtonGroupsSize::ExtraSmall)
                        .selection_required(true)
                        .controller(controller)
                        .modifier(Modifier::new().fill_max_width().semantics(SemanticsArgs {
                            label: Some(I18N.text("settings-theme")),
                            ..Default::default()
                        }));
                    for (mode, key, asset) in options {
                        group.child(
                            move || {
                                row()
                                    .cross_axis_alignment(CrossAxisAlignment::Center)
                                    .children(move || {
                                        icon().painter(asset);
                                        spacer().modifier(Modifier::new().width(Dp(4.0)));
                                        text(I18N.text(key));
                                    });
                            },
                            move |selected| {
                                if selected
                                    && !appearance.update(FrontendSettingsUpdate {
                                        theme_mode: Some(mode),
                                        ..Default::default()
                                    })
                                {
                                    let saved = appearance.settings.get().theme_mode;
                                    controller.with_mut(|controller| {
                                        for (index, (mode, ..)) in options.into_iter().enumerate() {
                                            controller.set_selected(index, mode == saved);
                                        }
                                    });
                                }
                            },
                        );
                    }
                    if appearance.save_failed.get() {
                        settings_save_error();
                    }
                });
        });
}

#[tessera]
pub(crate) fn settings_save_error() {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    spacer().modifier(Modifier::new().height(Dp(8.0)));
    text(I18N.text("settings-save-error"))
        .modifier(Modifier::new().semantics(SemanticsArgs {
            role: Some(Role::Alert),
            ..Default::default()
        }))
        .style(theme.typography.body_small)
        .color(theme.color_scheme.error);
}

pub(crate) fn apply_locale(locale: dl_backend::Locale) {
    if let Ok(id) = locale.tag().parse() {
        tessera_i18n::I18n::current().set_locale(id);
    }
}

/// Languages with a Fluent catalog; adding one only extends this list.
const LANGUAGES: [(dl_backend::Locale, &str); 2] = [
    (dl_backend::Locale::ZhCn, "简体中文"),
    (dl_backend::Locale::EnUs, "English"),
];

#[tessera]
fn language_setting(shape: Shape) {
    use tessera_components::md3::{
        button::button,
        menus::{MenuController, MenuPlacement, menu_anchor, menu_item},
    };
    use tessera_ui::modifier::FocusModifierExt as _;
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let failed = remember(|| false);
    let current = remember(|| with_backend(|b| Ok(b.config().locale)).unwrap_or_default());
    let menu = remember(MenuController::new);
    let anchor = remember(tessera_ui::LayoutCoordinates::default);
    let name = LANGUAGES
        .iter()
        .find(|(locale, _)| *locale == current.get())
        .map_or("", |(_, name)| name);
    surface()
        .modifier(Modifier::new().fill_max_width())
        .shape(shape)
        .style(scheme.surface_container_lowest.into())
        .block_input(false)
        .child(move || {
            column()
                .modifier(Modifier::new().fill_max_width().padding_all(Dp(16.0)))
                .children(move || {
                    row()
                        .modifier(Modifier::new().fill_max_width())
                        .cross_axis_alignment(CrossAxisAlignment::Center)
                        .children(move || {
                            text(I18N.text("workspace-language"))
                                .modifier(Modifier::new().weight(1.0))
                                .style(theme.typography.body_large)
                                .color(scheme.on_surface);
                            menu_anchor()
                                .controller(menu)
                                .window_anchor(anchor)
                                .placement(MenuPlacement::BelowEnd)
                                .anchor_content(move || {
                                    button()
                                        .variant(ButtonVariant::Outlined)
                                        .modifier(Modifier::new().on_layout_coordinates(
                                            move |c| {
                                                anchor.set_if_changed(c);
                                            },
                                        ))
                                        .accessibility_label(I18N.format(
                                            "settings-language-current",
                                            [("name", name.into())],
                                        ))
                                        .trailing_icon(|| {
                                            icon().painter(
                                                tessera_components::md3::material_icons::filled::EXPAND_MORE_SVG,
                                            )
                                        })
                                        .on_click(move || menu.with_mut(MenuController::toggle))
                                        .child(move || text(name));
                                })
                                .menu_content(move |scope| {
                                    for (locale, label) in LANGUAGES {
                                        menu_item()
                                            .menu(scope.clone())
                                            .label(label)
                                            .on_click(move || {
                                                let saved = with_backend(|b| {
                                                    let mut config = b.config().clone();
                                                    config.locale = locale;
                                                    b.save_config(config)
                                                });
                                                failed.set(saved.is_err());
                                                if saved.is_ok() {
                                                    current.set(locale);
                                                    apply_locale(locale);
                                                }
                                            });
                                    }
                                });
                        });
                    if failed.get() {
                        settings_save_error();
                    }
                });
        });
}

#[tessera]
fn appearance_content() {
    let appearance = use_context::<Appearance>().unwrap().get();
    settings_group_rows(vec![
        RenderSlotWith::new(move |shape| {
            setting_card(shape, move || seed_picker(appearance)).title(I18N.text("settings-seed"));
        }),
        RenderSlotWith::new(|shape| language_setting(shape)),
    ]);
    if appearance.save_failed.get() {
        settings_save_error();
    }
}

#[tessera]
fn chat_display_content() {
    let appearance = use_context::<Appearance>().unwrap().get();
    settings_group_rows(vec![
        RenderSlotWith::new(move |shape| {
            setting_card(shape, move || font_size_setting(appearance))
                .title(I18N.text("settings-chat-font-size"));
        }),
        RenderSlotWith::new(move |shape| chat_switch(shape, appearance, ChatToggle::UserAvatar)),
        RenderSlotWith::new(move |shape| chat_switch(shape, appearance, ChatToggle::AgentAvatar)),
        RenderSlotWith::new(move |shape| chat_switch(shape, appearance, ChatToggle::CodeWrap)),
    ]);
    if appearance.save_failed.get() {
        settings_save_error();
    }
}

#[tessera]
fn user_content() {
    settings_group_rows(vec![
        RenderSlotWith::new(|shape| {
            setting_card(shape, avatar_setting);
        }),
        RenderSlotWith::new(|shape| {
            setting_card(shape, display_name_setting);
        }),
    ]);
}

#[tessera]
pub(crate) fn setting_card(shape: Shape, content: RenderSlot, title: Option<String>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    surface()
        .modifier(Modifier::new().fill_max_width())
        .style(theme.color_scheme.surface_container_lowest.into())
        .shape(shape)
        .block_input(false)
        .child(move || {
            let title = title.clone();
            column()
                .modifier(Modifier::new().fill_max_width().padding_all(Dp(16.0)))
                .children(move || {
                    if let Some(title) = &title {
                        text(title.clone()).style(theme.typography.body_large);
                        spacer().modifier(Modifier::new().height(Dp(8.0)));
                    }
                    content.render();
                });
        });
}

#[tessera]
fn seed_picker(appearance: Appearance) {
    let current = appearance.settings.get().monet_seed;
    let preset_revision = remember(|| 0_u64);
    let seeds = [0x3E5D9A_u32, 0x387858, 0x8056A6, 0xA34F5F, 0xA36A33];
    flow_row().children(move || {
        for seed in seeds {
            let [_, r, g, b] = seed.to_be_bytes();
            let decode = |byte| {
                let srgb = f32::from(byte) / 255.0;
                if srgb <= 0.04045 {
                    srgb / 12.92
                } else {
                    ((srgb + 0.055) / 1.055).powf(2.4)
                }
            };
            let color = Color::from_rgb(decode(r), decode(g), decode(b));
            let contrast = 0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b;
            let swatch = icon_button()
                .filled()
                .size(IconButtonSize::ExtraSmall)
                .selected(current == seed)
                .color(color)
                .content_color(if contrast > 0.179 {
                    Color::BLACK
                } else {
                    Color::WHITE
                })
                .accessibility_label(format!("#{seed:06X}"))
                .on_click(move || {
                    if appearance.update(FrontendSettingsUpdate {
                        monet_seed: Some(seed),
                        ..Default::default()
                    }) {
                        preset_revision.with_mut(|value| *value += 1);
                    }
                });
            if current == seed {
                swatch.icon(filled::CHECK_SVG);
            }
        }
    });
    spacer().modifier(Modifier::new().height(Dp(8.0)));
    key(preset_revision.get(), || hex_seed_field(appearance));
}

#[tessera]
fn hex_seed_field(appearance: Appearance) {
    let initial = remember(|| format!("#{:06X}", appearance.settings.get().monet_seed)).get();
    let draft = remember(|| initial.clone());
    text_field()
        .outlined()
        .modifier(Modifier::new().fill_max_width())
        .min_width(Dp::ZERO)
        .line_limit(TextFieldLineLimit::SingleLine)
        .label(I18N.text("settings-seed-hex"))
        .accessibility_label(I18N.text("settings-seed-hex"))
        .accessibility_description("#RRGGBB")
        .initial_text(initial)
        .is_error(parse_seed(&draft.get()).is_none())
        .on_change(move |value: String| {
            if let Some(next) =
                parse_seed(&value).filter(|&next| next != appearance.settings.get().monet_seed)
            {
                appearance.update(FrontendSettingsUpdate {
                    monet_seed: Some(next),
                    ..Default::default()
                });
            }
            draft.set(value.clone());
            value
        });
}

fn parse_seed(value: &str) -> Option<u32> {
    let value = value.trim();
    let digits = value.strip_prefix('#').unwrap_or(value);
    (digits.len() == 6 && digits.bytes().all(|c| c.is_ascii_hexdigit()))
        .then(|| u32::from_str_radix(digits, 16).ok())
        .flatten()
}

#[tessera]
fn font_size_setting(appearance: Appearance) {
    const MIN: u32 = 12;
    const SPAN: u32 = 16;
    let size = appearance.settings.get().chat_font_size_dp;
    slider((size - MIN) as f32 / SPAN as f32)
        .modifier(Modifier::new().fill_max_width())
        .accessibility_label(I18N.text("settings-chat-font-size"))
        .value_label(format!("{size} dp"))
        .steps((SPAN - 1) as usize)
        .on_change(move |value| {
            let next = MIN + (value * SPAN as f32).round() as u32;
            if next != appearance.settings.get().chat_font_size_dp {
                appearance.update(FrontendSettingsUpdate {
                    chat_font_size_dp: Some(next),
                    ..Default::default()
                });
            }
        });
    text(format!("{size} dp"));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChatToggle {
    UserAvatar,
    AgentAvatar,
    CodeWrap,
}

#[tessera]
fn chat_switch(shape: Shape, appearance: Appearance, choice: ChatToggle) {
    let prefs = appearance.settings.get();
    let (key, checked) = match choice {
        ChatToggle::UserAvatar => ("settings-user-avatar", prefs.show_user_avatar),
        ChatToggle::AgentAvatar => ("settings-agent-avatar", prefs.show_agent_avatar),
        ChatToggle::CodeWrap => ("settings-wrap-code", prefs.wrap_code_blocks),
    };
    let theme = use_context::<MaterialTheme>().unwrap().get();
    list_item()
        .modifier(Modifier::new().fill_max_width())
        .shape(shape)
        .min_height(Dp(64.0))
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .colors(ListItemColors {
            container_color: theme.color_scheme.surface_container_lowest,
            ..ListItemDefaults::colors(&theme.color_scheme)
        })
        .headline(I18N.text(key))
        .trailing(move || {
            switch(checked)
                .accessibility_label(I18N.text(key))
                .on_toggle(move |value| {
                    let mut patch = FrontendSettingsUpdate::default();
                    match choice {
                        ChatToggle::UserAvatar => patch.show_user_avatar = Some(value),
                        ChatToggle::AgentAvatar => patch.show_agent_avatar = Some(value),
                        ChatToggle::CodeWrap => patch.wrap_code_blocks = Some(value),
                    }
                    appearance.update(patch);
                });
        });
}

#[tessera]
pub(crate) fn settings_group(title: String, rows: Vec<RenderSlotWith<Shape>>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    spacer().modifier(Modifier::new().height(Dp(24.0)));
    text(title)
        .modifier(heading().padding_symmetric(Dp(4.0), Dp::ZERO))
        .style(theme.typography.title_medium)
        .color(theme.color_scheme.primary);
    spacer().modifier(Modifier::new().height(Dp(8.0)));
    settings_group_rows(rows);
}

#[tessera]
pub(crate) fn settings_group_rows(rows: Vec<RenderSlotWith<Shape>>) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            spacer().modifier(Modifier::new().height(Dp(2.0)));
        }
        row.render(group_row_shape(
            theme.shapes.large,
            theme.shapes.extra_small,
            index == 0,
            index + 1 == rows.len(),
        ));
    }
}

fn group_row_shape(outer: Shape, inner: Shape, first: bool, last: bool) -> Shape {
    let (top, bottom) = (
        if first { outer } else { inner },
        if last { outer } else { inner },
    );
    match (top, bottom) {
        (
            Shape::RoundedRectangle {
                top_left,
                top_right,
                ..
            },
            Shape::RoundedRectangle {
                bottom_left,
                bottom_right,
                ..
            },
        ) => Shape::RoundedRectangle {
            top_left,
            top_right,
            bottom_left,
            bottom_right,
        },
        _ => outer,
    }
}

#[tessera]
fn settings_entry(
    category: Category,
    title: String,
    asset: Painter,
    shape: Shape,
    on_click: Callback,
    active: Option<bool>,
) {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let (container, ink) = match category {
        Category::General | Category::User => {
            (scheme.primary_container, scheme.on_primary_container)
        }
        Category::Models | Category::Agent | Category::Automations => {
            (scheme.tertiary_container, scheme.on_tertiary_container)
        }
    };
    let entry = list_item()
        .modifier(Modifier::new().fill_max_width())
        .min_height(Dp(64.0))
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .shape(shape)
        .colors(ListItemColors {
            container_color: scheme.surface_container_lowest,
            selected_container_color: scheme.secondary_container,
            selected_trailing_color: scheme.on_secondary_container,
            ..ListItemDefaults::colors(&scheme)
        })
        .headline(title)
        .leading(move || {
            settings_icon(asset.clone(), container, ink);
        })
        .trailing(move || {
            icon()
                .painter(if active == Some(true) {
                    filled::CHECK_SVG
                } else {
                    filled::CHEVRON_RIGHT_SVG
                })
                .size(Dp(20.0));
        })
        .on_click_shared(on_click);
    if let Some(active) = active {
        entry.selected(active);
    }
}

#[tessera]
pub(crate) fn settings_icon(
    #[prop(into)] asset: Painter,
    container: tessera_ui::Color,
    ink: tessera_ui::Color,
) {
    surface()
        .modifier(Modifier::new().size(Dp(44.0), Dp(44.0)))
        .shape(Shape::Ellipse)
        .style(container.into())
        .content_alignment(Alignment::Center)
        .block_input(false)
        .child(move || {
            icon().painter(asset.clone()).size(Dp(22.0)).tint(ink);
        });
}

#[tessera]
fn settings_detail_page(
    title: String,
    profile: bool,
    content: Option<RenderSlot>,
    back: Option<Callback>,
    standalone: Option<bool>,
    bounded: Option<bool>,
) {
    if profile {
        profile_messages(move || {
            settings_detail_panel(title.clone())
                .content_optional(content)
                .back_optional(back)
                .standalone_optional(standalone)
                .bounded_optional(bounded);
        });
    } else {
        settings_detail_panel(title)
            .content_optional(content)
            .back_optional(back)
            .standalone_optional(standalone)
            .bounded_optional(bounded);
    }
}

#[tessera]
fn settings_detail_panel(
    title: String,
    content: Option<RenderSlot>,
    back: Option<Callback>,
    standalone: Option<bool>,
    bounded: Option<bool>,
) {
    settings_panel(title, move || {
        if let Some(content) = content {
            content.render();
        }
    })
    .back_optional(back)
    .standalone_optional(standalone)
    .bounded_optional(bounded)
    .window_chrome(true);
}

#[tessera]
pub(crate) fn settings_panel(
    title: String,
    content: RenderSlot,
    modifier: Option<Modifier>,
    role: Option<Role>,
    back: Option<Callback>,
    standalone: Option<bool>,
    window_chrome: Option<bool>,
    bounded: Option<bool>,
    title_icon: Option<RenderSlotWith<Dp>>,
    tools: Option<RenderSlot>,
    floating_toolbar: Option<RenderSlot>,
) {
    let scroll = remember(ScrollableController::new);
    let bar = remember(AppBarScrollController::default);
    let viewport = remember(|| PxSize::new(Px::ZERO, Px::ZERO));
    let body = remember(|| Px::ZERO);
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let viewport_size = viewport.get();
    let content_gutter =
        (viewport_size.width - SETTINGS_CONTENT_MAX_WIDTH.to_px()).max(Px::ZERO) / 2;
    let title_inset = Dp::from(content_gutter + SETTINGS_CONTENT_PADDING.to_px());
    // The body gets taller as the bar collapses. Compare against the expanded
    // viewport, so content that barely overflows does not toggle the bar mid-scroll.
    let expanded_viewport = viewport_size.height + bar.with(|bar| bar.height_offset().to_px());
    let bounded = bounded.unwrap_or(false);
    let bottom_padding = match (floating_toolbar.is_some(), bounded) {
        (true, false) => SETTINGS_TOOLBAR_SCROLL_TAIL,
        // Bounded lists supply their own scroll tail inside the viewport.
        (true, true) => Dp::ZERO,
        (false, _) => SETTINGS_CONTENT_PADDING,
    };
    let can_scroll = !bounded && viewport_size.height > Px::ZERO && body.get() > expanded_viewport;
    // An embedded detail pane keeps its surface even with a Back button.
    let color = if role == Some(Role::Navigation) || standalone.unwrap_or(false) {
        theme.color_scheme.surface_container
    } else {
        theme.color_scheme.surface
    };
    let modifier = modifier.unwrap_or_else(|| Modifier::new().fill_max_size());
    let chrome = AppTitleBar::current();
    let window_chrome = window_chrome.unwrap_or(false);
    let show_window_controls = window_chrome && chrome == AppTitleBar::Custom;
    let draggable_toolbar = (window_chrome || back.is_some()) && chrome != AppTitleBar::None;
    let modifier = if let Some(role) = role {
        modifier.semantics(SemanticsArgs {
            role: Some(role),
            label: Some(title.clone()),
            ..Default::default()
        })
    } else {
        modifier
    };
    app_bar_scroll_provider()
        .controller(bar)
        .scroll_controller(scroll)
        .behavior(if can_scroll {
            AppBarScrollBehavior::ExitUntilCollapsed
        } else {
            AppBarScrollBehavior::Pinned
        })
        .enabled(can_scroll)
        .child(move || {
            let title = title.clone();
            scaffold()
                .modifier(modifier.clone())
                .window_insets_optional(content_insets())
                .container_color(color)
                // Use Scaffold's overlay slot; its bottom bar reserves layout space.
                .floating_action_button_optional(floating_toolbar)
                .floating_action_button_alignment(Alignment::BottomCenter)
                .floating_action_button_offset([Dp::ZERO, Dp(-SETTINGS_TOOLBAR_BOTTOM_INSET.0)])
                .top_bar(move || {
                    let title = title.clone();
                    column()
                        .modifier(Modifier::new().fill_max_width())
                        .children(move || {
                            let title = title.clone();
                            boxed()
                                .modifier(Modifier::new().fill_max_width())
                                .alignment(Alignment::TopStart)
                                .children(move || {
                                    let top = top_app_bar()
                                        .title(title.clone())
                                        .title_inset(title_inset)
                                        .variant(TopAppBarVariant::MediumFlexible)
                                        .container_color(color)
                                        .scrolled_container_color(
                                            theme.color_scheme.surface_container_high,
                                        )
                                        .scroll_controller(bar);
                                    if let Some(title_icon) = title_icon {
                                        let title = title.clone();
                                        top.title_content(move || {
                                            let compact =
                                                bar.with(|bar| bar.collapsed_fraction()) >= 0.5;
                                            let style = if compact {
                                                theme.typography.title_large
                                            } else {
                                                theme.typography.headline_medium
                                            };
                                            let title = title.clone();
                                            row()
                                                .cross_axis_alignment(CrossAxisAlignment::Center)
                                                .children(move || {
                                                    title_icon.render(style.font_size);
                                                    spacer()
                                                        .modifier(Modifier::new().width(Dp(10.0)));
                                                    text(title.clone())
                                                        .modifier(Modifier::new().weight(1.0))
                                                        .single_line(true)
                                                        .style(style)
                                                        .color(theme.color_scheme.on_surface);
                                                });
                                        });
                                    }
                                    if let Some(back) = back {
                                        top.navigation_icon(move || settings_back_button(back));
                                    }
                                    if show_window_controls {
                                        top.window_control_minimize()
                                            .window_control_toggle_maximize()
                                            .window_control_close();
                                    }
                                    if draggable_toolbar {
                                        settings_toolbar_drag_area(
                                            back.is_some(),
                                            show_window_controls,
                                        );
                                    }
                                });
                            if let Some(tools) = tools {
                                boxed()
                                    .modifier(Modifier::new().fill_max_width())
                                    .alignment(Alignment::TopCenter)
                                    .children(move || {
                                        boxed()
                                            .modifier(settings_content_width().padding_symmetric(
                                                SETTINGS_CONTENT_PADDING,
                                                Dp::ZERO,
                                            ))
                                            .children(move || tools.render());
                                    });
                            }
                        });
                })
                .content(move || {
                    let viewport_modifier = Modifier::new().fill_max_size().on_layout_size_changed(
                        move |size: PxSize| {
                            viewport.set_if_changed(size);
                        },
                    );
                    boxed()
                        .modifier(if bounded {
                            viewport_modifier
                        } else {
                            viewport_modifier.vertical_scroll(scroll)
                        })
                        .alignment(Alignment::TopCenter)
                        .children(move || {
                            column()
                                .modifier(
                                    (if bounded {
                                        settings_content_width().fill_max_height()
                                    } else {
                                        settings_content_width()
                                    })
                                    .on_layout_size_changed(move |size: PxSize| {
                                        body.set_if_changed(size.height);
                                    })
                                    .padding(Padding::new(
                                        SETTINGS_CONTENT_PADDING,
                                        Dp::ZERO,
                                        SETTINGS_CONTENT_PADDING,
                                        bottom_padding,
                                    )),
                                )
                                .children(move || content.render());
                        });
                });
        });
}

#[tessera]
fn settings_toolbar_drag_area(has_back: bool, has_window_controls: bool) {
    // Overlay only the noninteractive center of the 64dp toolbar row, whose
    // bounds are stable while the flexible title below expands or collapses.
    let padding = AppBarDefaults::TOP_APP_BAR_CONTENT_PADDING;
    let left = if has_back {
        Dp(padding.left.0 + SETTINGS_BACK_BUTTON_WIDTH.0)
    } else {
        Dp::ZERO
    };
    // MD3's three window controls each occupy a 48dp touch target.
    let right = if has_window_controls {
        Dp(padding.right.0 + 3.0 * 48.0)
    } else {
        Dp::ZERO
    };
    boxed()
        .modifier(Modifier::new().fill_max_width().padding(Padding::new(
            left,
            Dp::ZERO,
            right,
            Dp::ZERO,
        )))
        .children(|| {
            spacer().modifier(window_drag_area(
                Modifier::new()
                    .fill_max_width()
                    .height(AppBarDefaults::TOP_APP_BAR_HEIGHT),
            ));
        });
}

fn settings_content_width() -> Modifier {
    Modifier::new()
        .constrain(
            Some(AxisConstraint::new(
                Dp::ZERO.into(),
                Some(SETTINGS_CONTENT_MAX_WIDTH.into()),
            )),
            None,
        )
        .fill_max_width()
}

fn heading() -> Modifier {
    Modifier::new().semantics(SemanticsArgs {
        role: Some(Role::Heading),
        ..Default::default()
    })
}
