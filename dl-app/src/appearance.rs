pub(crate) use dl_backend::ThemeMode;
use dl_backend::{FrontendSettings, FrontendSettingsUpdate};
use tessera_components::md3::theme::TextStyle;
use tessera_ui::{
    Dp, RenderSlot, State, SystemBarsAppearance, SystemBarsController, SystemTheme,
    SystemThemeController, provide_context, remember, remember_with_key, tessera,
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

#[tessera]
pub(crate) fn app_theme(child: RenderSlot) {
    let appearance = Appearance {
        settings: remember(|| {
            crate::host::with_backend(|backend| Ok(backend.frontend_settings())).unwrap_or_default()
        }),
        save_failed: remember(|| false),
    };
    let settings = appearance.settings.get();
    let dark = match settings.theme_mode {
        ThemeMode::System => SystemThemeController::current().theme() == Some(SystemTheme::Dark),
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
    };
    SystemBarsController::current().set_appearance(if dark {
        SystemBarsAppearance::Dark
    } else {
        SystemBarsAppearance::Light
    });
    let theme = remember_with_key((dark, settings.monet_seed), || {
        crate::fonts::theme(settings.monet_seed, dark)
    })
    .get();
    provide_context(appearance, || provide_context(theme, || child.render()));
}
