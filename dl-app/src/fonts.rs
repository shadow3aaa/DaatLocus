use tessera_components::{
    fonts::{Font, Fonts, register_font_bytes},
    md3::theme::MaterialTheme,
};
use tessera_ui::{
    Color, EntryRegistry, LoadState, RenderSlot, Resource, TesseraPackage, remember, tessera,
};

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

/// Markdown shapes directly, so install the bundled theme face into both
/// `tessera-components` and `tessera-markdown` before composing `child`, and
/// register bundled color emoji into `tessera-markdown` once loaded.
#[tessera]
pub(crate) fn with_text_font(child: RenderSlot) {
    let text_resource = remember(|| Resource::load(NOTOSANSSC_TTF, Ok));
    let emoji_resource = remember(|| Resource::load(NOTOCOLOREMOJI_TTF, Ok));
    let text_installed = remember(|| false);
    let emoji_installed = remember(|| false);

    if !text_installed.get() {
        match text_resource.with(Resource::get) {
            LoadState::Loading => return,
            LoadState::Ready(bytes) => {
                assert!(
                    register_font_bytes(Some(TEXT), &bytes),
                    "bundled {TEXT} has no supported faces"
                );
                assert!(
                    tessera_markdown::register_font_bytes(Some(TEXT), &bytes, true),
                    "bundled {TEXT} could not be registered for Markdown"
                );
                text_installed.set(true);
            }
            LoadState::Failed(error) => {
                eprintln!("Could not load bundled {TEXT}: {error}");
                text_installed.set(true);
            }
        }
    }

    if !emoji_installed.get() {
        match emoji_resource.with(Resource::get) {
            LoadState::Loading => {}
            LoadState::Ready(bytes) => {
                let _ = tessera_markdown::register_font_bytes(Some(EMOJI), &bytes, false);
                emoji_installed.set(true);
            }
            LoadState::Failed(error) => {
                eprintln!("Could not load bundled {EMOJI}: {error}");
                emoji_installed.set(true);
            }
        }
    }

    child.render();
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
