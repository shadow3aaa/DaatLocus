use std::sync::Arc;

use cosmic_text::{Fallback, FontSystem, PlatformFallback, fontdb};
use tessera_components::{
    fonts::{Font, Fonts},
    md3::text::write_font_system,
    md3::theme::MaterialTheme,
};
use tessera_ui::{
    Color, EntryRegistry, LoadState, RenderSlot, Resource, TesseraPackage, asset::Bytes, remember,
    tessera,
};
use unicode_script::Script;

use crate::res::fonts::{NOTOCOLOREMOJI_TTF, NOTOSANSSC_TTF};

const TEXT: &str = "Noto Sans SC";
const EMOJI: &str = "Noto Color Emoji";

// Load the emoji asset on emoji/symbol text (including selectors and keycaps),
// not on every occurrence of an ASCII digit which can also start a keycap.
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
        Fonts(&[Font {
            asset: NOTOCOLOREMOJI_TTF,
            family: EMOJI,
            coverage: &[],
            fallback: EMOJI_RANGES,
        }])
        .register(registry);
    }
}

/// Markdown shapes directly, so install the theme face before composing it.
#[tessera]
pub(crate) fn with_text_font(child: RenderSlot) {
    let resource = remember(|| Resource::load(NOTOSANSSC_TTF, Ok));
    let installed = remember(|| false);
    if !installed.get() {
        match resource.with(Resource::get) {
            LoadState::Loading => return,
            LoadState::Ready(bytes) => install_text_font(bytes),
            LoadState::Failed(error) => eprintln!("Could not load bundled {TEXT}: {error}"),
        }
        installed.set(true);
    }
    child.render();
}

fn install_text_font(bytes: Bytes) {
    // FontAsset::fallback controls loading, not family match order.
    let mut fonts = write_font_system();
    let locale = fonts.locale().to_owned();
    let mut db = std::mem::take(fonts.db_mut());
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
