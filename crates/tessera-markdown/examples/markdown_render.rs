use tessera_components::{
    ComponentsPackage,
    image::ImageData,
    md3::{
        text::text,
        theme::{MaterialTheme, material_theme},
    },
    modifier::ModifierExt as _,
};
use tessera_foundation::modifier::ModifierExt as _;
use tessera_markdown::{
    CodeBlockCopy, Document, ImageRequest, LinkBase, MarkdownImage, MarkdownModule,
    MarkdownOptions, markdown_document,
};
use tessera_ui::{CallbackWith, Dp, EntryPoint, Modifier, remember, tessera, use_context};

const FIXTURE: &str = r#"# Native projection

3. Outer Markdown item
   - Inner Markdown item: <em>mixed **weight**</em> $\frac{1}{2}$
   - [![Fixture tile](fixture-tile "GPU raster")](https://example.com/fixture)

<section>
<h2>Static HTML heading</h2>
<ol start="7"><li>HTML Item<ul><li>Nested HTML item</li></ul></li></ol>
<script>NOT RENDERED</script>
<img src="javascript:void(0)" alt="Denied source">
</section>
"#;

const MATH_AND_SCRIPTS: MarkdownOptions = MarkdownOptions::ENABLE_MATH
    .union(MarkdownOptions::ENABLE_SUPERSCRIPT)
    .union(MarkdownOptions::ENABLE_SUBSCRIPT);

#[tessera]
fn fixture() {
    material_theme().child(|| {
        let activated = remember(|| None::<String>);
        let tile = remember(|| {
            let pixels = [255, 0, 255, 255].repeat(24 * 12);
            MarkdownImage::new(ImageData::from_rgba(pixels, 24, 12), Dp(48.0), Dp(24.0)).unwrap()
        })
        .get();
        tessera_components::column::column().children(move || {
            markdown_document(Document::with_options(
                FIXTURE,
                MarkdownOptions::ENABLE_MATH,
            ))
            .modifier(Modifier::new().padding_all(Dp(16.0)))
            .resolve_image(CallbackWith::new({
                let tile = tile.clone();
                move |request: ImageRequest| {
                    match request.destination.as_str() {
                        "fixture-tile" => assert_eq!(request.title, "GPU raster"),
                        other => panic!("unexpected image request: {other}"),
                    }
                    Some(tile.clone())
                }
            }))
            .on_link(move |destination: String| {
                activated.set(Some(destination));
            });
            if let Some(destination) = activated.get() {
                text(format!("Link activated: {destination}"));
            }
        });
    });
}

#[tessera]
fn anchor_fixture() {
    material_theme().child(|| {
        let observed = remember(Vec::<String>::new);
        let document = remember(|| Document::with_options(format!(
            "# Native anchor fixture\n\n[Jump to result](#result-section) [Missing target](#missing) [Network path](//other.invalid/escape)\n\n{}\n## Result section\n\n[Read relative report][report] · [Jump to explicit target](#%E7%AB%A0)\n\n{}\n## Explicit target {{#章}}\n\n[Back to top](#)\n\n{}\n[report]: ../report.html?mode=full#summary\n",
            "Intro filler text.\n\n".repeat(18),
            "Result filler text.\n\n".repeat(18),
            "Final filler text.\n\n".repeat(18),
        ), MarkdownOptions::ENABLE_HEADING_ATTRIBUTES)).get();
        tessera_components::column::column().children(move || {
            text("Anchor viewport inset").modifier(Modifier::new().height(Dp(32.0)));
            markdown_document(document.clone())
                .modifier(Modifier::new().height(Dp(300.0)).fill_max_width())
                .scrollable(true)
                .link_base(LinkBase::parse("https://docs.invalid/project/notes/index.md").unwrap())
                .on_link(move |url| observed.with_mut(|urls| urls.push(url)));
            markdown_document(Document::commonmark("[Unbased relative](../report.html)"))
                .on_link(move |url| observed.with_mut(|urls| urls.push(url)));
            let urls = observed.get();
            text(format!("Host calls: {} {}", urls.len(), urls.join(" ")));
        });
    });
}

const BLOCKS_FIXTURE: &str = r#"Plain text before the blocks.

```rust extra-info
let FENCE = "east";
    let FENCE = "east";

HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHH
$x^2$
```

    INDENT
        INDENT

    MMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMM
    END

> Outer quote text.
>
> > Inner quote text wraps across these words when the viewport is narrow.
>
> Outer quote resumes.

Plain text after the blocks.
"#;

const LISTS_FIXTURE: &str = r#"## Tight list

3. Tight first item with enough ordinary words to wrap at the narrow width.
4. Tight last item.

## Loose list

3. Loose first item with enough ordinary words to wrap at the narrow width.

   Loose second paragraph.

4. Loose last item.

## Nested list

- Tight outer first.
  - Loose inner first.

  - Loose inner last.
- Tight outer last.
"#;

const BREAKS_FIXTURE: &str = concat!(
    "TextSoft followed by several words\nSoftTailWord\n\n",
    "TextHardFirst  \nTextHardSecond\\\nTextHardLast\n\n",
    "![Soft tile](soft-tile)\nMixedSoftTail\n\n",
    "MixedHardFirst ![Hard tile](hard-tile)  \nMixedHardSecond\\\nMixedHardLast\n",
);

const RULES_FIXTURE: &str = r#"Before hyphen rule.

---

Between hyphen and star rules.

* * *

Between star and underscore rules.

___

After underscore rule.

> Before quoted rule.
>
> ***
>
> After quoted rule.
"#;

const SCRIPT_OBJECTS_FIXTURE: &str = r#"H ![Base tile](script-tile) H ^[![Raised tile](script-tile)](https://example.org/)^ H ~![Lowered tile](script-tile)~ H

H $H$ H ^$H$^ H ~$H$~ H ^(a ~$H$~ b)^ H

WWWWWWWWWWWWWWWWW ^![Wrap tile](wrap-tile)^ H

WWWWWWWWWWWWWWWWW ^$HHHHHHHH$^ H

^![Wide script](script-wide)^

Text after the wide script.
"#;

const INLINE_STYLES_FIXTURE: &str = r#"iiiiii

WWWWWW

`iiiiii`

`WWWWWW`

HHHH

*HHHH*

**HHHH**

***HHHH***

`  AA  BB
CC $x^2$  `

![Inline style tile](hard-tile) `  AA  BB
CC $x^2$  `

WWWWWWWWWWWWWWWWW `TTTT  $x^2$`

WWWWWWWWWWWWWWWWW ***HHHHHHHH***

End of inline styles.
"#;

const BIDI_FIXTURE: &str = r#"## Mixed bidi objects

אבג ABC 123 ![Bidi tile](bidi-tile) مرحبا $x^2$ نهاية

## Script bidi object

שלום ^ABC^ ![Bidi script tile](bidi-tile) עולם

## Mixed bidi text

English לפני Arabic مرحبا after אבג.
"#;

const MATH_FALLBACK_FIXTURE: &str = r#"Supported: $x^2$.

Unsupported: $\noSuchCommand{a}$.

Unsupported beside image: ![Fallback tile](hard-tile) $\unknownmacro{b}$ end.
"#;

const EXTENSIONS_FIXTURE: &str = r#"## Markdown extensions

- [ ] Pending task item
- [x] Completed task item

~~Struck text~~ and **bold**.

| Name | Value |
| --- | ---: |
| Alpha | 12 |
| Beta | 345 |

Footnote reference[^note].

[^note]: Footnote body remains a textual reference in the native view.
"#;

const EXTENSIONS_SCROLL_FIXTURE: &str = "## Markdown extensions

- [ ] Pending task item
- [x] Completed task item

Footnote reference[^note].

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

Filler paragraph.

[^note]: Footnote body is far below the reference.
";

#[tessera]
fn document_fixture(document: Document, fixture_images: Option<bool>) {
    material_theme().child(move || {
        let background = use_context::<MaterialTheme>()
            .unwrap()
            .get()
            .color_scheme
            .surface;
        let view = markdown_document(document.clone()).modifier(
            Modifier::new()
                .fill_max_width()
                .background(background)
                .padding_all(Dp(16.0)),
        );
        if fixture_images == Some(true) {
            let tile =
                remember(|| ImageData::from_rgba([255, 0, 255, 255].repeat(24 * 12), 24, 12)).get();
            view.resolve_image(CallbackWith::new(move |request: ImageRequest| {
                let (width, height) = match request.destination.as_str() {
                    "soft-tile" => (312.0, 24.0),
                    "hard-tile" => (48.0, 12.0),
                    "script-tile" => (30.0, 20.0),
                    "wrap-tile" => (96.0, 20.0),
                    "script-wide" => (600.0, 60.0),
                    _ => return None,
                };
                MarkdownImage::new(tile.clone(), Dp(width), Dp(height))
            }));
        }
    });
}

#[tessera]
fn blocks_fixture() {
    material_theme().child(|| {
        let copied = remember(String::new);
        let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
        tessera_components::column::column()
            .modifier(
                Modifier::new()
                    .fill_max_width()
                    .background(scheme.surface)
                    .padding_all(Dp(16.0)),
            )
            .children(move || {
                markdown_document(Document::with_options(
                    BLOCKS_FIXTURE,
                    MarkdownOptions::ENABLE_MATH,
                ))
                .code_block_copy(CodeBlockCopy {
                    label: "Copy code".into(),
                    on_copy: CallbackWith::new(move |code: std::sync::Arc<str>| {
                        copied.set(format!("Copied: {code:?}"));
                    }),
                });
                let status = copied.get();
                if !status.is_empty() {
                    text(status).single_line(true);
                }
            });
    });
}

#[tessera]
fn extensions_scroll_fixture() {
    material_theme().child(|| {
        markdown_document(Document::with_options(
            EXTENSIONS_SCROLL_FIXTURE,
            MarkdownOptions::ENABLE_TASKLISTS.union(MarkdownOptions::ENABLE_FOOTNOTES),
        ))
        .modifier(
            Modifier::new()
                .height(Dp(300.0))
                .fill_max_width()
                .padding_all(Dp(16.0)),
        )
        .scrollable(true);
    });
}

fn main() {
    assert_eq!(
        std::env::var("TESSERA_HEADLESS").as_deref(),
        Ok("1"),
        "fixture only runs offscreen"
    );
    let mode = std::env::var("TESSERA_MARKDOWN_FIXTURE").ok();
    EntryPoint::new(move || match mode.as_deref() {
        Some("anchors") => {
            anchor_fixture();
        }
        Some("blocks") => {
            blocks_fixture();
        }
        Some("lists") => {
            document_fixture(Document::commonmark(LISTS_FIXTURE));
        }
        Some("breaks") => {
            document_fixture(Document::commonmark(BREAKS_FIXTURE)).fixture_images(true);
        }
        Some("rules") => {
            document_fixture(Document::commonmark(RULES_FIXTURE));
        }
        Some("script-objects") => {
            document_fixture(Document::with_options(
                SCRIPT_OBJECTS_FIXTURE,
                MATH_AND_SCRIPTS,
            ))
            .fixture_images(true);
        }
        Some("inline-styles") => {
            document_fixture(Document::with_options(
                INLINE_STYLES_FIXTURE,
                MarkdownOptions::ENABLE_MATH,
            ))
            .fixture_images(true);
        }
        Some("bidi") => {
            let document = Document::with_options(BIDI_FIXTURE, MATH_AND_SCRIPTS);
            material_theme().child(move || {
                let tile =
                    remember(|| ImageData::from_rgba([255, 0, 255, 255].repeat(24 * 12), 24, 12))
                        .get();
                markdown_document(document.clone())
                    .modifier(Modifier::new().fill_max_width().padding_all(Dp(16.0)))
                    .resolve_image(CallbackWith::new(move |request: ImageRequest| {
                        matches!(request.destination.as_str(), "bidi-tile")
                            .then(|| MarkdownImage::new(tile.clone(), Dp(48.0), Dp(24.0)).unwrap())
                    }));
            });
        }
        Some("math-fallback") => {
            document_fixture(Document::with_options(
                MATH_FALLBACK_FIXTURE,
                MarkdownOptions::ENABLE_MATH,
            ))
            .fixture_images(true);
        }
        Some("extensions") => {
            document_fixture(Document::with_options(
                EXTENSIONS_FIXTURE,
                MarkdownOptions::ENABLE_TABLES
                    .union(MarkdownOptions::ENABLE_TASKLISTS)
                    .union(MarkdownOptions::ENABLE_STRIKETHROUGH)
                    .union(MarkdownOptions::ENABLE_FOOTNOTES),
            ));
        }
        Some("extensions-scroll") => {
            extensions_scroll_fixture();
        }
        _ => {
            fixture();
        }
    })
    .package(ComponentsPackage)
    .module(MarkdownModule)
    .run_desktop()
    .expect("headless fixture");
}
