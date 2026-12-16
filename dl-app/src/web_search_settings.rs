//! Settings page for provider-native and third-party web search.
use crate::{host::with_backend, res::I18N};
use dl_backend::{WebSearchProvider, WebSearchSettings};
use tessera_components::{
    alignment::CrossAxisAlignment,
    column::column,
    md3::{
        button::{ButtonVariant, button},
        icon::icon,
        material_icons::filled,
        surface::surface,
        text::text,
        text_field::{TextFieldLineLimit, text_field},
        theme::MaterialTheme,
    },
    row::row,
    spacer::spacer,
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_ui::{
    Callback, CallbackWith, Dp, Modifier, RenderSlotWith, State, remember, tessera, use_context,
};

const PROVIDERS: [(WebSearchProvider, &str); 8] = [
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

fn provider_label(provider: WebSearchProvider) -> String {
    let key = PROVIDERS
        .iter()
        .find(|(candidate, _)| *candidate == provider)
        .map_or("web-search-provider-auto", |(_, key)| *key);
    I18N.text(key)
}

#[tessera]
fn key_field(label: String, initial: String, update: CallbackWith<String>) {
    text_field()
        .filled()
        .modifier(Modifier::new().fill_max_width())
        .min_width(Dp::ZERO)
        .label(label.clone())
        .accessibility_label(label)
        .initial_text(initial)
        .line_limit(TextFieldLineLimit::SingleLine)
        .obfuscation_char_optional(Some('•'))
        .on_change(move |value: String| {
            update.call(value.clone());
            value
        });
    spacer().modifier(Modifier::new().height(Dp(12.0)));
}

#[tessera]
fn provider_picker(provider: State<WebSearchProvider>) {
    use tessera_components::md3::menus::{MenuController, MenuPlacement, menu_anchor, menu_item};
    use tessera_ui::modifier::FocusModifierExt as _;
    let menu = remember(MenuController::new);
    let anchor = remember(tessera_ui::LayoutCoordinates::default);
    let label = provider_label(provider.get());
    row()
        .modifier(Modifier::new().fill_max_width())
        .cross_axis_alignment(CrossAxisAlignment::Center)
        .children(move || {
            let theme = use_context::<MaterialTheme>().unwrap().get();
            text(I18N.text("settings-web-search-provider-label"))
                .modifier(Modifier::new().weight(1.0))
                .style(theme.typography.body_large)
                .color(theme.color_scheme.on_surface);
            let label = label.clone();
            menu_anchor()
                .controller(menu)
                .window_anchor(anchor)
                .placement(MenuPlacement::BelowEnd)
                .anchor_content(move || {
                    let label = label.clone();
                    button()
                        .variant(ButtonVariant::Outlined)
                        .modifier(Modifier::new().on_layout_coordinates(move |c| {
                            anchor.set_if_changed(c);
                        }))
                        .accessibility_label(I18N.text("settings-web-search-provider-label"))
                        .trailing_icon(|| icon().painter(filled::EXPAND_MORE_SVG))
                        .on_click(move || menu.with_mut(MenuController::toggle))
                        .child(move || text(label.clone()));
                })
                .menu_content(move |scope| {
                    for (value, key) in PROVIDERS {
                        menu_item()
                            .menu(scope.clone())
                            .label(I18N.text(key))
                            .on_click(move || {
                                provider.set(value);
                                menu.with_mut(MenuController::close);
                            });
                    }
                });
        });
    spacer().modifier(Modifier::new().height(Dp(12.0)));
}

#[tessera]
pub(super) fn content() {
    let initial =
        remember(|| with_backend(|b| Ok(b.config().web_search.clone())).unwrap_or_default());
    let provider = remember(|| initial.get().provider);
    let exa = remember(|| initial.get().exa_api_key.clone());
    let parallel = remember(|| initial.get().parallel_api_key.clone());
    let tavily = remember(|| initial.get().tavily_api_key.clone());
    let firecrawl = remember(|| initial.get().firecrawl_api_key.clone());
    let tinyfish = remember(|| initial.get().tinyfish_api_key.clone());
    let failed = remember(|| false);

    let save = Callback::new(move || {
        let settings = WebSearchSettings {
            provider: provider.get(),
            exa_api_key: exa.get(),
            parallel_api_key: parallel.get(),
            tavily_api_key: tavily.get(),
            firecrawl_api_key: firecrawl.get(),
            tinyfish_api_key: tinyfish.get(),
        };
        let result = with_backend(|b| {
            let mut config = b.config().clone();
            config.web_search = settings;
            b.save_config(config)
        });
        failed.set(result.is_err());
    });

    super::settings_group(
        I18N.text("settings-web-search-options"),
        vec![RenderSlotWith::new(move |shape| {
            let theme = use_context::<MaterialTheme>().unwrap().get();
            let scheme = theme.color_scheme;
            surface()
                .modifier(Modifier::new().fill_max_width())
                .shape(shape)
                .style(scheme.surface_container_lowest.into())
                .block_input(false)
                .child(move || {
                    column()
                        .modifier(Modifier::new().fill_max_width().padding_all(Dp(16.0)))
                        .children(move || {
                            text(I18N.text("settings-web-search-description"))
                                .style(theme.typography.body_small)
                                .color(scheme.on_surface_variant);
                            spacer().modifier(Modifier::new().height(Dp(16.0)));
                            provider_picker(provider);
                            key_field(
                                I18N.text("web-search-exa-key"),
                                exa.get(),
                                CallbackWith::new(move |value: String| exa.set(value)),
                            );
                            key_field(
                                I18N.text("web-search-parallel-key"),
                                parallel.get(),
                                CallbackWith::new(move |value: String| parallel.set(value)),
                            );
                            key_field(
                                I18N.text("web-search-tavily-key"),
                                tavily.get(),
                                CallbackWith::new(move |value: String| tavily.set(value)),
                            );
                            key_field(
                                I18N.text("web-search-firecrawl-key"),
                                firecrawl.get(),
                                CallbackWith::new(move |value: String| firecrawl.set(value)),
                            );
                            key_field(
                                I18N.text("web-search-tinyfish-key"),
                                tinyfish.get(),
                                CallbackWith::new(move |value: String| tinyfish.set(value)),
                            );
                            text(I18N.text("web-search-keys-help"))
                                .style(theme.typography.body_small)
                                .color(scheme.on_surface_variant);
                            spacer().modifier(Modifier::new().height(Dp(16.0)));
                            row()
                                .modifier(Modifier::new().fill_max_width())
                                .children(move || {
                                    spacer().modifier(Modifier::new().weight(1.0));
                                    button()
                                        .accessibility_label(I18N.text("drawer-save"))
                                        .on_click_shared(save)
                                        .child(|| text(I18N.text("drawer-save")));
                                });
                            if failed.get() {
                                super::settings_save_error();
                            }
                        });
                });
        })],
    );
}
