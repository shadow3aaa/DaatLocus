use std::sync::Arc;

use cosmic_text::{Fallback, FontSystem, PlatformFallback, fontdb};
#[cfg(not(target_family = "wasm"))]
use tessera_components::fonts::{Font, Fonts};
use tessera_components::{md3::text::write_font_system, md3::theme::MaterialTheme};
use tessera_ui::{
    Color, Dp, EntryRegistry, LoadState, RenderSlot, Resource, TesseraPackage, asset::Bytes,
    launch_once, remember, tessera, with_frame_time,
};
use unicode_script::Script;

use crate::res::fonts::{NOTOCOLOREMOJI_TTF, NOTOSANSSC_TTF};

const TEXT: &str = "Noto Sans SC";
const EMOJI: &str = "Noto Color Emoji";

// Load the emoji asset on emoji/symbol text (including selectors and keycaps),
// not on every occurrence of an ASCII digit which can also start a keycap.
#[cfg(not(target_family = "wasm"))]
const EMOJI_RANGES: &[(u32, u32)] = &[
    (0xa9, 0xa9),
    (0xae, 0xae),
    (0x200d, 0x200d),
    (0x203c, 0x2049),
    (0x20e3, 0x20e3),
    (0x2122, 0x2139),
    (0x2194, 0x21aa),
    (0x2300, 0x23ff),
    (0x24c2, 0x24c2),
    (0x2500, 0x27ff),
    (0x2934, 0x2935),
    (0x2b00, 0x2bff),
    (0x3030, 0x303d),
    (0x3297, 0x3299),
    (0xfe0f, 0xfe0f),
    (0x1f000, 0x1faff),
];

pub struct NotoFonts;
impl TesseraPackage for NotoFonts {
    fn register(self, registry: &mut EntryRegistry) {
        #[cfg(not(target_family = "wasm"))]
        Fonts(&[Font {
            asset: NOTOCOLOREMOJI_TTF,
            family: EMOJI,
            coverage: &[],
            fallback: EMOJI_RANGES,
        }])
        .register(registry);
        #[cfg(target_family = "wasm")]
        let _ = registry;
    }
}

/// Markdown shapes directly, so install the theme face before composing it.
/// On WASM, also pre-install bundled emoji and drain `tessera-components`'s
/// default stylesheet queue before mounting `child` so `md3::text` never drops
/// glyphs waiting on async font requests whose completion does not resize bounds.
#[tessera]
pub(crate) fn with_text_font(child: RenderSlot) {
    let text_resource = remember(|| Resource::load(NOTOSANSSC_TTF, Ok));
    let emoji_resource = remember(|| {
        if cfg!(target_family = "wasm") {
            Some(Resource::load(NOTOCOLOREMOJI_TTF, Ok))
        } else {
            None
        }
    });
    let installed = remember(|| false);
    let warmup_tick = remember(|| 0u8);
    let stylesheets_drained = remember(|| !cfg!(target_family = "wasm"));
    if cfg!(target_family = "wasm") {
        launch_once(async move {
            for step in 1..=4u8 {
                with_frame_time(|_| ()).await;
                warmup_tick.set(step);
            }
            stylesheets_drained.set(true);
        });
    }
    if !installed.get() {
        let text_bytes = match text_resource.with(Resource::get) {
            LoadState::Loading => {
                warm_wasm_stylesheets(warmup_tick.get());
                return;
            }
            LoadState::Ready(bytes) => Some(bytes),
            LoadState::Failed(error) => {
                eprintln!("Could not load bundled {TEXT}: {error}");
                None
            }
        };
        let emoji_bytes = match emoji_resource.get() {
            Some(resource) => match resource.get() {
                LoadState::Loading => {
                    warm_wasm_stylesheets(warmup_tick.get());
                    return;
                }
                LoadState::Ready(bytes) => Some(bytes),
                LoadState::Failed(error) => {
                    eprintln!("Could not load bundled {EMOJI}: {error}");
                    None
                }
            },
            None => None,
        };
        install_bundled_fonts(text_bytes, emoji_bytes);
        installed.set(true);
    }
    if !stylesheets_drained.get() {
        warm_wasm_stylesheets(warmup_tick.get());
        return;
    }
    child.render();
}

#[tessera]
fn warm_wasm_stylesheets(tick: u8) {
    if cfg!(target_family = "wasm") {
        let probe = if tick.is_multiple_of(2) { "." } else { ".." };
        tessera_components::md3::text::text(probe)
            .size(Dp(1.0))
            .color(Color::TRANSPARENT);
    }
}

fn install_bundled_fonts(text_bytes: Option<Bytes>, emoji_bytes: Option<Bytes>) {
    // FontAsset::fallback controls loading, not family match order.
    let mut fonts = write_font_system();
    let locale = fonts.locale().to_owned();
    let mut db = std::mem::take(fonts.db_mut());
    if let Some(bytes) = text_bytes {
        let installed = db.load_font_source(fontdb::Source::Binary(Arc::new(bytes)));
        assert!(
            !installed.is_empty(),
            "bundled {TEXT} has no supported faces"
        );
        let older: Vec<_> = db
            .faces()
            .filter(|face| {
                !installed.contains(&face.id) && face.families.iter().any(|(name, _)| name == TEXT)
            })
            .map(|face| face.id)
            .collect();
        for id in older {
            db.remove_face(id);
        }
    }
    if let Some(bytes) = emoji_bytes {
        let installed = db.load_font_source(fontdb::Source::Binary(Arc::new(bytes)));
        assert!(
            !installed.is_empty(),
            "bundled {EMOJI} has no supported faces"
        );
        let older: Vec<_> = db
            .faces()
            .filter(|face| {
                !installed.contains(&face.id) && face.families.iter().any(|(name, _)| name == EMOJI)
            })
            .map(|face| face.id)
            .collect();
        for id in older {
            db.remove_face(id);
        }
    }
    db.set_sans_serif_family(TEXT);
    *fonts = FontSystem::new_with_locale_and_db_and_fallback(locale, db, NotoFallback);
}

struct NotoFallback;
impl Fallback for NotoFallback {
    fn common_fallback(&self) -> &[&'static str] {
        &[EMOJI, TEXT]
    }
    fn forbidden_fallback(&self) -> &[&'static str] {
        PlatformFallback.forbidden_fallback()
    }
    fn script_fallback(&self, script: Script, locale: &str) -> &[&'static str] {
        PlatformFallback.script_fallback(script, locale)
    }
}

pub fn theme(seed: u32, dark: bool) -> MaterialTheme {
    let [_, r, g, b] = seed.to_be_bytes();
    let mut theme = MaterialTheme::from_seed(Color::from_rgb_u8(r, g, b), dark);
    let t = &mut theme.typography;
    for style in [
        &mut t.display_large,
        &mut t.display_medium,
        &mut t.display_small,
        &mut t.headline_large,
        &mut t.headline_medium,
        &mut t.headline_small,
        &mut t.title_large,
        &mut t.title_medium,
        &mut t.title_small,
        &mut t.body_large,
        &mut t.body_medium,
        &mut t.body_small,
        &mut t.label_large,
        &mut t.label_medium,
        &mut t.label_small,
    ] {
        style.font_family = Some(TEXT);
    }
    theme
}
