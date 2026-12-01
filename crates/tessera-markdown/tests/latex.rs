#![cfg(feature = "latex-document")]

use std::io::ErrorKind;

use tessera_markdown::latex::LatexDocument;

#[test]
fn rejects_invalid_pdf() {
    assert!(LatexDocument::from_compiled_pdf(b"not a PDF".to_vec()).is_err());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn rejects_nonportable_or_conflicting_project_paths() {
    use std::path::Path;
    use tessera_markdown::latex::{LatexAsset, compile_trusted_project};

    for paths in [
        vec!["../chapter.tex"],
        vec!["/chapter.tex"],
        vec!["C:/chapter.tex"],
        vec!["x\\chapter.tex"],
        vec!["x/./chapter.tex"],
        vec!["x//chapter.tex"],
        vec!["x/NUL.txt"],
        vec!["x/COM¹"],
        vec!["x/figure.pdf "],
        vec!["DOCUMENT.TEX"],
        vec!["a", "a/b.tex"],
        vec!["a/b.tex", "a"],
        vec!["a.tex", "A.TEX"],
        vec!["assets/a.tex", "Assets/b.tex"],
    ] {
        let files: Vec<_> = paths
            .iter()
            .map(|path| LatexAsset { path, bytes: b"" })
            .collect();
        let result = compile_trusted_project(Path::new(""), "", &files);
        assert_eq!(
            result.err().unwrap().kind(),
            ErrorKind::InvalidInput,
            "{paths:?}"
        );
    }
}

#[cfg(all(feature = "headless", not(target_family = "wasm")))]
#[test]
#[ignore = "requires TECTONIC_BUNDLE and a headless GPU adapter"]
fn tectonic_project_reaches_native_page() {
    use std::{
        path::PathBuf,
        time::{Duration, Instant},
    };
    use tessera_components::ComponentsPackage;
    use tessera_markdown::latex::{LatexAsset, compile_trusted_project, latex_page};
    use tessera_ui::{EntryPoint, accesskit::Role, headless::HeadlessConfig};

    let bundle = PathBuf::from(std::env::var_os("TECTONIC_BUNDLE").expect("set TECTONIC_BUNDLE"));
    let doc = compile_trusted_project(
        &bundle,
        r"\documentclass{article}
\pagestyle{empty}
\begin{document}
\input{chapters/result.tex}
\end{document}",
        &[LatexAsset {
            path: "chapters/result.tex",
            bytes: br"Native LaTeX page: $x^2+1$.",
        }],
    )
    .expect("compile the staged project in-process");
    assert_eq!(doc.page_count(), 1);
    assert_eq!(
        doc.render_page(1, 512).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
    let page = doc.render_page(0, 512).unwrap();
    let ink = |rgba: &[u8]| rgba.chunks_exact(4).filter(|p| p[0] < 180).count();
    assert!(ink(page.rgba()) > 20, "PDF page has no visible ink");

    let label = "LaTeX page 1";
    let mut renderer = EntryPoint::new(move || {
        latex_page(page.clone(), label.into());
    })
    .package(ComponentsPackage)
    .into_headless(HeadlessConfig {
        width: 320,
        height: 450,
        ..Default::default()
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        renderer.render_frames(2);
        let accessible = renderer.accessibility_snapshot().is_some_and(|tree| {
            tree.nodes
                .iter()
                .any(|(_, node)| node.role() == Role::Image && node.label() == Some(label))
        });
        let pixels = renderer.read_pixels().unwrap();
        let white = pixels
            .chunks_exact(4)
            .filter(|p| p[..3] == [255, 255, 255])
            .count();
        // The first 400 rows are inside the fitted page, not the clear color.
        let dark = ink(&pixels[..320 * 400 * 4]);
        if accessible && white > 120_000 && dark > 20 && dark < 8_000 {
            println!(
                "In-process Tectonic → staged project → PDF → Tessera page: {white} white, {dark} dark pixels"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "LaTeX page not drawn: {white} white, {dark} dark pixels"
        );
        std::thread::sleep(Duration::from_millis(4));
    }
}
