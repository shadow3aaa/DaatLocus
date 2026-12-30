mod agent_activity;
mod ambient;
#[cfg(target_os = "android")]
mod android;
mod app;
mod appearance;
mod browser;
#[cfg(not(target_family = "wasm"))]
mod browser_ax;
mod composer;
mod composer_suggestions;
mod connections;
mod conversation;
#[cfg(any(
    windows,
    target_os = "linux",
    target_os = "macos",
    target_family = "wasm"
))]
mod diagnostics;
#[cfg(any(target_os = "android", target_family = "wasm"))]
mod folder_tree;
mod fonts;
mod host;
mod profile;
mod providers;
pub mod res;
mod settings;
mod sidebar;
mod timeline;
#[cfg(target_family = "wasm")]
pub(crate) mod web_secrets;
mod workers_panel;

use tessera_ui::EntryPoint;

use app::app;

#[tessera_ui::entry]
pub fn run() -> EntryPoint {
    let host = host::LocalApp::new();
    let updates = host.subscribe();
    let mut config = res::application();
    config.window = config.window.with_app_titlebar();
    #[cfg(target_family = "wasm")]
    {
        config.web = tessera_ui::renderer::WebConfig::default().with_canvas_id("dl_app_lib");
    }
    let entry = EntryPoint::new(move || {
        let updates = updates.clone();
        fonts::with_text_font(move || app(updates.clone()));
    })
    .config(config)
    .module(ambient::AmbientModule)
    .module(tessera_markdown::MarkdownModule)
    .package(tessera_components::ComponentsPackage)
    .package(fonts::NotoFonts)
    .package(res::i18n());
    browser::register_package(entry).plugin(host)
}

#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub async fn web_start() -> Result<(), wasm_bindgen::JsValue> {
    console_error_panic_hook::set_once();
    let _ = web_secrets::bootstrap().await;
    let (worker_url, opfs_root, force_memory) = host::web_storage_bootstrap_params();
    let _ =
        dl_backend::web_vfs::bootstrap_web_storage(&worker_url, opfs_root.as_deref(), force_memory)
            .await;
    run()
        .run_web()
        .map_err(|err| wasm_bindgen::JsValue::from_str(&err.to_string()))
}
