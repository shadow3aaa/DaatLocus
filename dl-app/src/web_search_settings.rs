//! Default web search selection and search provider settings.
use crate::{host::with_backend, res::I18N};
use dl_backend::{WebSearchProvider, WebSearchSettings};
use tessera_components::{
    alignment::CrossAxisAlignment,
    column::column,
    md3::{
        button::{ButtonVariant, button},
        card::{CardColors, CardDefaults, card},
        dialog::basic_dialog,
        icon::icon,
        list_item::{ListItemColors, ListItemDefaults, ListItemVerticalAlignment, list_item},
        material_icons::{filled, outlined},
        menus::{MenuController, MenuPlacement, menu_anchor},
        text::text,
        text_field::{TextFieldLineLimit, text_field},
        text_input::TextInputController,
        theme::MaterialTheme,
    },
    row::row,
    shape_def::Shape,
    spacer::spacer,
};
use tessera_foundation::modifier::{ModifierExt as _, Padding};
use tessera_ui::{
    Asset, Callback, CallbackWith, Dp, LayoutCoordinates, Modifier, RenderSlotWith, State,
    remember, remember_with_key, tessera, use_context,
};

const SEARCH_CHOICES: [(WebSearchProvider, &str); 8] = [
    (WebSearchProvider::Auto, "web-search-provider-auto"),
    (WebSearchProvider::Native, "web-search-provider-native"),
    (WebSearchProvider::Off, "web-search-provider-off"),
    (WebSearchProvider::Exa, "web-search-provider-exa"),
    (WebSearchProvider::Parallel, "web-search-provider-parallel"),
    (WebSearchProvider::Tavily, "web-search-provider-tavily"),
    (
        WebSearchProvider::Firecrawl,
        "web-search-provider-firecrawl",
    ),
    (WebSearchProvider::Tinyfish, "web-search-provider-tinyfish"),
];

const THIRD_PARTY: [WebSearchProvider; 5] = [
    WebSearchProvider::Exa,
    WebSearchProvider::Parallel,
    WebSearchProvider::Tavily,
    WebSearchProvider::Firecrawl,
    WebSearchProvider::Tinyfish,
];

fn provider_name_key(provider: WebSearchProvider) -> &'static str {
    SEARCH_CHOICES
        .iter()
        .find(|(candidate, _)| *candidate == provider)
        .map_or("web-search-provider-auto", |(_, key)| *key)
}

fn provider_label(provider: WebSearchProvider) -> String {
    I18N.text(provider_name_key(provider))
}

fn provider_key_title(provider: WebSearchProvider) -> String {
    I18N.text(match provider {
        WebSearchProvider::Exa => "web-search-exa-key",
        WebSearchProvider::Parallel => "web-search-parallel-key",
        WebSearchProvider::Tavily => "web-search-tavily-key",
        WebSearchProvider::Firecrawl => "web-search-firecrawl-key",
        WebSearchProvider::Tinyfish => "web-search-tinyfish-key",
        WebSearchProvider::Auto | WebSearchProvider::Native | WebSearchProvider::Off => {
            "web-search-provider-auto"
        }
    })
}

fn provider_icon(provider: WebSearchProvider) -> Asset {
    match provider {
        WebSearchProvider::Exa => filled::TRAVEL_EXPLORE_SVG,
        WebSearchProvider::Parallel => filled::HUB_SVG,
        WebSearchProvider::Tavily => filled::MANAGE_SEARCH_SVG,
        WebSearchProvider::Firecrawl => filled::LOCAL_FIRE_DEPARTMENT_SVG,
        WebSearchProvider::Tinyfish => filled::WAVES_SVG,
        WebSearchProvider::Auto | WebSearchProvider::Native | WebSearchProvider::Off => {
            filled::SEARCH_SVG
        }
    }
}

fn provider_key(settings: &WebSearchSettings, provider: WebSearchProvider) -> &str {
    match provider {
        WebSearchProvider::Exa => &settings.exa_api_key,
        WebSearchProvider::Parallel => &settings.parallel_api_key,
        WebSearchProvider::Tavily => &settings.tavily_api_key,
        WebSearchProvider::Firecrawl => &settings.firecrawl_api_key,
        WebSearchProvider::Tinyfish => &settings.tinyfish_api_key,
        WebSearchProvider::Auto | WebSearchProvider::Native | WebSearchProvider::Off => "",
    }
}

fn set_provider_key(settings: &mut WebSearchSettings, provider: WebSearchProvider, value: String) {
    let slot = match provider {
        WebSearchProvider::Exa => &mut settings.exa_api_key,
        WebSearchProvider::Parallel => &mut settings.parallel_api_key,
        WebSearchProvider::Tavily => &mut settings.tavily_api_key,
        WebSearchProvider::Firecrawl => &mut settings.firecrawl_api_key,
        WebSearchProvider::Tinyfish => &mut settings.tinyfish_api_key,
        WebSearchProvider::Auto | WebSearchProvider::Native | WebSearchProvider::Off => return,
    };
    *slot = value;
}

fn provider_has_key(settings: &WebSearchSettings, provider: WebSearchProvider) -> bool {
    !provider_key(settings, provider).trim().is_empty()
}

fn provider_supporting_text(provider: WebSearchProvider, settings: &WebSearchSettings) -> String {
    match provider {
        WebSearchProvider::Auto => I18N.text("web-search-provider-auto-description"),
        WebSearchProvider::Native => I18N.text("web-search-provider-native-description"),
        WebSearchProvider::Off => I18N.text("web-search-provider-off-description"),
        provider => I18N.text(if provider_has_key(settings, provider) {
            "web-search-provider-key-configured"
        } else {
            "web-search-provider-keyless"
        }),
    }
}

fn effective_summary(settings: &WebSearchSettings) -> String {
    match settings.provider {
        WebSearchProvider::Auto => I18N.text("web-search-effective-auto"),
        WebSearchProvider::Native => I18N.text("web-search-effective-native"),
        WebSearchProvider::Off => I18N.text("web-search-effective-off"),
        provider => I18N.format(
            if provider_has_key(settings, provider) {
                "web-search-effective-configured"
            } else {
                "web-search-effective-keyless"
            },
            [("provider", provider_label(provider).into())],
        ),
    }
}

fn save_settings(settings: WebSearchSettings) -> anyhow::Result<()> {
    with_backend(|backend| {
        let mut config = backend.config().clone();
        config.web_search = settings;
        backend.save_config(config)
    })
}

#[tessera]
pub(super) fn content() {
    let settings = remember(|| {
        with_backend(|backend| Ok(backend.config().web_search.clone())).unwrap_or_default()
    });
    let failed = remember(|| false);
    let update = CallbackWith::new(move |provider: WebSearchProvider| {
        let next = settings.with(|current| {
            let mut next = current.clone();
            next.provider = provider;
            next
        });
        match save_settings(next.clone()) {
            Ok(()) => {
                settings.set(next);
                failed.set(false);
            }
            Err(_) => failed.set(true),
        }
    });
    super::settings_group_rows(vec![RenderSlotWith::new(move |shape| {
        default_search_card(shape, settings, update);
    })]);
    if failed.get() {
        super::settings_save_error();
    }
}

#[tessera]
fn default_search_card(
    shape: Shape,
    settings: State<WebSearchSettings>,
    update: CallbackWith<WebSearchProvider>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme.clone();
    let background = scheme.primary_container;
    let foreground = scheme.on_primary_container;
    let summary = effective_summary(&settings.get());
    card()
        .filled()
        .shape(shape)
        .colors(CardColors {
            container_color: scheme.surface_container_lowest,
            content_color: scheme.on_surface,
            ..CardDefaults::card_colors(&theme, scheme.on_surface)
        })
        .modifier(Modifier::new().fill_max_width())
        .content(move || {
            let summary = summary.clone();
            column()
                .modifier(Modifier::new().fill_max_width().padding_all(Dp(16.0)))
                .children(move || {
                    row()
                        .cross_axis_alignment(CrossAxisAlignment::Start)
                        .children(move || {
                            super::settings_icon(filled::SEARCH_SVG, background, foreground);
                            spacer().modifier(Modifier::new().width(Dp(12.0)));
                            column()
                                .modifier(Modifier::new().weight(1.0))
                                .children(move || {
                                    let theme = use_context::<MaterialTheme>().unwrap().get();
                                    text(I18N.text("settings-web-search-options"))
                                        .style(theme.typography.title_medium)
                                        .color(theme.color_scheme.on_surface);
                                    text(I18N.text("settings-web-search-description"))
                                        .style(theme.typography.body_medium)
                                        .color(theme.color_scheme.on_surface_variant);
                                });
                        });
                    spacer().modifier(Modifier::new().height(Dp(12.0)));
                    provider_picker(settings, update);
                    spacer().modifier(Modifier::new().height(Dp(8.0)));
                    let theme = use_context::<MaterialTheme>().unwrap().get();
                    text(summary.clone())
                        .style(theme.typography.body_small)
                        .color(theme.color_scheme.on_surface_variant);
                });
        });
}

#[tessera]
fn provider_picker(settings: State<WebSearchSettings>, update: CallbackWith<WebSearchProvider>) {
    use tessera_ui::modifier::FocusModifierExt as _;

    let menu = remember(MenuController::new);
    let anchor = remember(LayoutCoordinates::default);
    let current = settings.get();
    let label = provider_label(current.provider);
    menu_anchor()
        .controller(menu)
        .window_anchor(anchor)
        .placement(MenuPlacement::BelowStart)
        .anchor_content(move || {
            let label = label.clone();
            button()
                .variant(ButtonVariant::Tonal)
                .modifier(Modifier::new().fill_max_width().on_layout_coordinates(
                    move |coordinates| {
                        anchor.set_if_changed(coordinates);
                    },
                ))
                .accessibility_label(I18N.text("settings-web-search-provider-label"))
                .trailing_icon(|| icon().painter(filled::EXPAND_MORE_SVG))
                .on_click(move || menu.with_mut(MenuController::open))
                .child(move || text(label.clone()).single_line(true));
        })
        .menu_content(move |_| {
            for (choice, label_key) in SEARCH_CHOICES {
                let supporting = provider_supporting_text(choice, &current);
                let label = I18N.text(label_key);
                let selected = current.provider == choice;
                super::default_models::menu_choice(menu, label, selected, move || {
                    update.call(choice)
                })
                .supporting_text(supporting);
            }
        });
}

#[tessera]
pub(super) fn providers_content() {
    let settings = remember(|| {
        with_backend(|backend| Ok(backend.config().web_search.clone())).unwrap_or_default()
    });
    let editing = remember(|| None::<WebSearchProvider>);
    let theme = use_context::<MaterialTheme>().unwrap().get();
    text(I18N.text("web-search-keys-help"))
        .modifier(
            Modifier::new()
                .fill_max_width()
                .padding_symmetric(Dp(4.0), Dp::ZERO),
        )
        .style(theme.typography.body_small)
        .color(theme.color_scheme.on_surface_variant);
    spacer().modifier(Modifier::new().height(Dp(16.0)));
    let mut rows = Vec::with_capacity(THIRD_PARTY.len());
    for provider in THIRD_PARTY {
        rows.push(RenderSlotWith::new(move |shape| {
            provider_row(shape, provider, settings, editing);
        }));
    }
    super::settings_group_rows(rows);
    if let Some(provider) = editing.get() {
        key_dialog(provider, settings, editing);
    }
}

#[tessera]
fn provider_row(
    shape: Shape,
    provider: WebSearchProvider,
    settings: State<WebSearchSettings>,
    editing: State<Option<WebSearchProvider>>,
) {
    let theme = use_context::<MaterialTheme>().unwrap().get();
    let scheme = theme.color_scheme;
    let current = settings.get();
    let configured = provider_has_key(&current, provider);
    let status = I18N.text(if configured {
        "web-search-provider-key-configured"
    } else {
        "web-search-provider-keyless"
    });
    let supporting = if current.provider == provider {
        I18N.format(
            "web-search-provider-status-default",
            [("status", status.into())],
        )
    } else {
        status
    };
    let label = provider_label(provider);
    let asset = provider_icon(provider);
    let background = scheme.primary_container;
    let foreground = scheme.on_primary_container;
    list_item()
        .modifier(Modifier::new().fill_max_width())
        .shape(shape)
        .min_height(Dp(76.0))
        .content_padding(Padding::new(Dp(16.0), Dp(16.0), Dp(16.0), Dp(16.0)))
        .vertical_alignment(ListItemVerticalAlignment::Center)
        .colors(ListItemColors {
            container_color: scheme.surface_container_lowest,
            ..ListItemDefaults::colors(&scheme)
        })
        .headline(label)
        .supporting_text(supporting)
        .leading(move || super::settings_icon(asset.clone(), background, foreground))
        .trailing(|| icon().painter(outlined::CHEVRON_RIGHT_SVG))
        .on_click(move || editing.set(Some(provider)));
}

#[tessera]
fn key_dialog(
    provider: WebSearchProvider,
    settings: State<WebSearchSettings>,
    editing: State<Option<WebSearchProvider>>,
) {
    let key = provider_name_key(provider);
    let initial = provider_key(&settings.get(), provider).to_string();
    let editor = remember_with_key(key, move || {
        let mut controller = TextInputController::new(Dp(16.0), Some(Dp(24.0)));
        controller.set_text(&initial);
        controller
    });
    let failed = remember_with_key(key, || false);
    let close = Callback::new(move || {
        failed.set(false);
        editing.set(None);
    });
    let title = provider_key_title(provider);
    let field_label = title.clone();
    super::settings_dialog(close, title.clone(), move || {
        let field_label = field_label.clone();
        basic_dialog()
            .headline(title.clone())
            .content(move || {
                let field_label = field_label.clone();
                column()
                    .modifier(Modifier::new().fill_max_width())
                    .children(move || {
                        let theme = use_context::<MaterialTheme>().unwrap().get();
                        spacer().modifier(Modifier::new().height(Dp(12.0)));
                        text_field()
                            .outlined()
                            .modifier(Modifier::new().fill_max_width())
                            .min_width(Dp::ZERO)
                            .label(field_label.clone())
                            .line_limit(TextFieldLineLimit::SingleLine)
                            .obfuscation_char_optional(Some('?'))
                            .controller(editor)
                            .accessibility_label(field_label.clone());
                        spacer().modifier(Modifier::new().height(Dp(12.0)));
                        text(I18N.text("web-search-key-help"))
                            .style(theme.typography.body_small)
                            .color(theme.color_scheme.on_surface_variant);
                        if failed.get() {
                            super::settings_save_error();
                        }
                    });
            })
            .dismiss_button(move || {
                button()
                    .variant(ButtonVariant::Text)
                    .accessibility_label(I18N.text("web-search-key-clear"))
                    .on_click(move || editor.with_mut(|editor| editor.set_text("")))
                    .child(|| text(I18N.text("web-search-key-clear")));
                button()
                    .variant(ButtonVariant::Text)
                    .on_click_shared(close)
                    .child(|| text(I18N.text("drawer-cancel")));
            })
            .confirm_button(move || {
                button()
                    .accessibility_label(I18N.text("drawer-save"))
                    .on_click(move || {
                        let value = editor.with(TextInputController::text).trim().to_string();
                        let next = settings.with(|current| {
                            let mut next = current.clone();
                            set_provider_key(&mut next, provider, value);
                            next
                        });
                        match save_settings(next.clone()) {
                            Ok(()) => {
                                settings.set(next);
                                failed.set(false);
                                editing.set(None);
                            }
                            Err(_) => failed.set(true),
                        }
                    })
                    .child(|| text(I18N.text("drawer-save")));
            });
    });
}
