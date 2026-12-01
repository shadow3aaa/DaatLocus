# tessera-markdown

Render Markdown and trusted LaTeX documents with Tessera components. Neither
path uses a WebView or exports HTML.

## Markdown

Register `MarkdownModule` alongside `ComponentsPackage` on the Tessera entry
point. In a Tessera component, call `markdown(source)` for chat or
`markdown_document(Document::commonmark(source))` for base CommonMark syntax.
Use `Document::with_options` to choose extensions explicitly.

`Document::events()` exposes source-ranged structural events without raw HTML.
An HTML block is omitted in full; inline HTML tags are omitted while the Markdown
between them remains. Escaped text and code can still display literal angle
brackets. `Document::source()` returns the original, unfiltered text for copying.

Images require a caller-provided resolver. Web and email links require opt-in
callbacks; relative web links need an explicit `LinkBase`. Fragment links can
scroll to Markdown headings when `.scrollable(true)` is used in a bounded
viewport. The renderer does not fetch assets or open links itself.

Chat enables tables, task lists, strikethrough, footnotes and local Mathra math.
Unsupported formulas stay as source text. Agent messages use this path and
never compile full TeX.

## Trusted LaTeX

Enable `latex-document` on a native build. The linked `tectonic` crate needs a
C/C++ toolchain and native development libraries. On Linux, supply pkg-config
and development packages for HarfBuzz, Graphite2, ICU, FreeType, Fontconfig,
libpng and zlib. Supply a compatible local Tectonic resource bundle as a
directory or ZIP archive; the crate doesn't download one.

Off the UI thread, call `latex::compile_trusted(bundle_path, source)` or use
`compile_trusted_project` with additional `LatexAsset` entries (such as
`chapters/results.tex`). Tectonic returns PDF bytes in-process. Call
`document.render_page(page_index, max_edge_px)` to prepare a page using Hayro,
then display it in a Tessera component with `latex::latex_page(page, label)`.
Page indices start at zero. Shell escape is disabled, but this is not a TeX
sandbox or a time-bounded operation: compile only trusted source and assets.
Tectonic itself does not need an external TeX executable; a document requesting
Biber can still cause Tectonic to run the external bibliography tool.
In-process compilation is not exposed on WASM.

## Verification

```sh
cargo test --locked -p tessera-markdown
cargo build --locked -p tessera-markdown --features headless --example markdown_render
python crates/tessera-markdown/checks/render.py target/debug/examples/markdown_render
cargo test --locked -p tessera-markdown --features headless --test headings -- --ignored
cargo run --locked -p tessera-markdown --features headless --example markdown_email
```

The text layout checks expect system fonts with Latin, Arabic and Hebrew
coverage. The offscreen checks need a GPU adapter; `render.py` also needs
Pillow. By default it runs a smoke test; pass fixture names such as `anchors`
or `math-fallback` after the binary to run focused layout checks. Use `.exe`
for the example binary on Windows. To exercise the linked
engine and Tessera page together, set `TECTONIC_BUNDLE` to a local matching
bundle and run:

```sh
cargo test --locked -p tessera-markdown --features latex-document,headless --test latex -- --include-ignored --nocapture
```

See the [native rendering checklist](NATIVE_RENDERING.md) for the scope of the
checks. They exercise this crate's policy and projection, not upstream syntax
conformance or TeX package compatibility.
