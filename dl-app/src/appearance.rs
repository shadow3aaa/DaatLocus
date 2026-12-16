use std::time::Duration;

pub(crate) use dl_backend::ThemeMode;
use dl_backend::{FrontendSettings, FrontendSettingsUpdate};
use tessera_components::md3::theme::TextStyle;
use tessera_ui::{
    Dp, RenderSlot, State, launch, provide_context, remember, remember_with_key, tessera,
    winit::window::Theme,
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Appearance {
    pub settings: State<FrontendSettings>,
    pub save_failed: State<bool>,
}

impl Appearance {
    pub fn update(self, patch: FrontendSettingsUpdate) -> bool {
        match crate::host::with_backend(|backend| backend.update_frontend_settings(patch)) {
            Ok(saved) => {
                self.settings.set_if_changed(saved);
                self.save_failed.set_if_changed(false);
                true
            }
            Err(_) => {
                self.save_failed.set_if_changed(true);
                false
            }
        }
    }
}

pub(crate) fn chat_style(mut style: TextStyle, settings: FrontendSettings) -> TextStyle {
    let ratio = f64::from(settings.chat_font_size_dp) / 16.0;
    style.font_size = Dp(style.font_size.0 * ratio);
    style.line_height = style.line_height.map(|line| Dp(line.0 * ratio));
    style.letter_spacing = Dp(style.letter_spacing.0 * ratio);
    style
}

#[cfg(target_os = "android")]
fn system_theme() -> Option<Theme> {
    let context = tessera_ui::PluginContext::current()?;
    let app = context.android_app();
    let night = crate::android::is_night(app).ok()?;
    Some(if night { Theme::Dark } else { Theme::Light })
}

#[cfg(not(target_os = "android"))]
fn system_theme() -> Option<Theme> {
    tessera_platform::window::with_desktop(|desktop| desktop.window().theme()).flatten()
}

#[tessera]
pub(crate) fn app_theme(child: RenderSlot) {
    let appearance = Appearance {
        settings: remember(|| {
            crate::host::with_backend(|backend| Ok(backend.frontend_settings())).unwrap_or_default()
        }),
        save_failed: remember(|| false),
    };
    let system = remember(system_theme);
    let settings = appearance.settings.get();
    let mode = settings.theme_mode;
    if let Some(theme) = system_theme() {
        system.set_if_changed(Some(theme));
    }
    // This Tessera revision doesn't expose window theme change events.
    // Sample only while following the system, without repainting unchanged values.
    launch(mode, async move {
        if mode == ThemeMode::System {
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Some(theme) = system_theme() {
                    system.set_if_changed(Some(theme));
                }
            }
        }
    });
    let dark = match mode {
        ThemeMode::System => system.get() == Some(Theme::Dark),
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    };
    #[cfg(target_os = "android")]
    launch(dark, async move {
        if let Err(error) = crate::android::apply_theme(dark) {
            eprintln!("DL Android theme: {error:#}");
        }
    });
    let theme = remember_with_key((dark, settings.monet_seed), || {
        crate::fonts::theme(settings.monet_seed, dark)
    })
    .get();
    provide_context(appearance, || provide_context(theme, || child.render()));
}
