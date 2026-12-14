mod agent_activity;
mod ambient;
#[cfg(target_os = "android")]
mod android;
mod app;
mod appearance;
mod composer;
mod composer_suggestions;
mod connections;
mod conversation;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod diagnostics;
#[cfg(target_os = "android")]
mod folder_tree;
mod fonts;
mod host;
mod profile;
mod providers;
pub mod res;
mod settings;
mod sidebar;
mod timeline;
mod workers_panel;

use tessera_ui::EntryPoint;

use app::app;

#[tessera_ui::entry]
pub fn run() -> EntryPoint {
    let host = host::LocalApp::new();
    let updates = host.subscribe();
    let mut config = res::application();
    config.window = config.window.with_app_titlebar();
    EntryPoint::new(move || {
        let updates = updates.clone();
        fonts::with_text_font(move || app(updates.clone()));
    })
    .config(config)
    .module(ambient::AmbientModule)
    .module(tessera_markdown::MarkdownModule)
    .package(tessera_components::ComponentsPackage)
    .package(fonts::NotoFonts)
    .package(res::i18n())
    .plugin(host)
}
