//! In-process Tectonic compilation and native Tessera page rendering.

use std::{io, sync::Arc};

#[cfg(not(target_family = "wasm"))]
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
};

use hayro::{
    PixmapSettings, RenderCache, RenderSettings, hayro_interpret::InterpreterSettings,
    hayro_syntax::Pdf, vello_cpu::color::palette::css::WHITE,
};
use tessera_components::{
    boxed::boxed,
    image::{ImageData, image},
};
use tessera_foundation::modifier::{ModifierExt as _, SemanticsArgs};
use tessera_ui::{
    AxisConstraint, Constraint, LayoutPolicy, LayoutResult, MeasurementError, Modifier, Px,
    PxPosition,
    accesskit::Role,
    layout::{MeasureScope, layout},
    tessera,
};
const MAX_PDF_BYTES: u64 = 32 * 1024 * 1024;

/// Compile trusted LaTeX with the linked Tectonic engine and a local resource bundle.
/// No external TeX engine or remote bundle is used. Tectonic can invoke Biber
/// for documents requesting it. This is not a sandbox or a time-bounded operation;
/// do not compile model output, and call off the UI thread.
#[cfg(not(target_family = "wasm"))]
pub fn compile_trusted(bundle: &Path, source: &str) -> io::Result<LatexDocument> {
    compile_trusted_project(bundle, source, &[])
}

/// A caller-supplied project file, staged as bytes rather than read from a path.
/// Use `/` between path components, e.g. `figures/chart.pdf`.
#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Copy, Debug)]
pub struct LatexAsset<'a> {
    pub path: &'a str,
    pub bytes: &'a [u8],
}

/// Like [`compile_trusted`], with explicit assets for `\input`, graphics, and
/// local packages. The entry point is `document.tex`. Assets must have distinct
/// portable relative paths and cannot replace the entry point. The total input
/// budget is 64 MiB across at most 1024 assets. Shell escape is disabled.
#[cfg(not(target_family = "wasm"))]
pub fn compile_trusted_project(
    bundle: &Path,
    source: &str,
    assets: &[LatexAsset<'_>],
) -> io::Result<LatexDocument> {
    use tectonic::{
        driver::{OutputFormat, ProcessingSessionBuilder},
        status::NoopStatusBackend,
    };
    use tectonic_bundles::{Bundle, dir::DirBundle, zip::ZipBundle};

    validate_project(source, assets)?;
    let bundle = bundle.canonicalize()?;
    let bundle: Box<dyn Bundle> = if bundle.is_dir() {
        Box::new(DirBundle::new(bundle))
    } else {
        Box::new(ZipBundle::new(File::open(bundle)?).map_err(io::Error::other)?)
    };
    let staging = tempfile::Builder::new()
        .prefix("tessera-latex-")
        .tempdir()?;
    let project = staging.path().join("source");
    let formats = staging.path().join("formats");
    fs::create_dir(&project)?;
    fs::create_dir(&formats)?;
    for asset in assets {
        let path = project.join(asset.path);
        fs::create_dir_all(path.parent().expect("validated relative asset path"))?;
        File::create_new(path)?.write_all(asset.bytes)?;
    }
    let mut status = NoopStatusBackend::default();
    let mut builder = ProcessingSessionBuilder::default();
    builder
        .bundle(bundle)
        .primary_input_buffer(source.as_bytes())
        .filesystem_root(project)
        .tex_input_name("document.tex")
        .format_name("latex")
        .format_cache_path(formats)
        .shell_escape_disabled()
        .output_format(OutputFormat::Pdf)
        .do_not_write_output_files();
    let mut session = builder.create(&mut status).map_err(io::Error::other)?;
    if let Err(err) = session.run(&mut status) {
        let output = session.get_stdout_content();
        let tail = String::from_utf8_lossy(&output[output.len().saturating_sub(4096)..]);
        return Err(io::Error::other(format!(
            "Tectonic compilation failed: {err:#}\n{tail}"
        )));
    }
    let pdf = session
        .into_file_data()
        .remove("document.pdf")
        .ok_or_else(|| io::Error::other("Tectonic produced no PDF"))?;
    LatexDocument::from_compiled_pdf(pdf.data)
}

#[cfg(not(target_family = "wasm"))]
fn validate_project(source: &str, assets: &[LatexAsset<'_>]) -> io::Result<()> {
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
    let bytes = assets.iter().fold(source.len(), |size, asset| {
        size.saturating_add(asset.bytes.len())
    });
    if assets.len() > 1024 || bytes > 64 * 1024 * 1024 {
        return Err(invalid("LaTeX project exceeds its input budget"));
    }
    // Reject conflicting paths, including ASCII case aliases, before staging.
    // create_new also refuses any additional aliases on the host filesystem.
    let mut files = std::collections::HashSet::from([String::from("document.tex")]);
    let mut directories = std::collections::HashMap::<String, &str>::new();
    for asset in assets {
        if !asset.path.split('/').all(portable_component) {
            return Err(invalid("Invalid relative LaTeX asset path"));
        }
        for (index, _) in asset.path.match_indices('/') {
            let parent = &asset.path[..index];
            let key = parent.to_ascii_lowercase();
            if files.contains(&key) || *directories.entry(key).or_insert(parent) != parent {
                return Err(invalid("Conflicting LaTeX asset paths"));
            }
        }
        let key = asset.path.to_ascii_lowercase();
        if directories.contains_key(&key) || !files.insert(key) {
            return Err(invalid("Conflicting LaTeX asset paths"));
        }
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
fn portable_component(component: &str) -> bool {
    if component.is_empty()
        || component.ends_with(['.', ' '])
        || component
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return false;
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "AUX" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            n.chars().count() == 1
                && n.contains([
                    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³',
                ])
        })
}

/// A compiled LaTeX document. Pages are rasterized on demand, not all at once.
#[derive(Clone)]
pub struct LatexDocument {
    bytes: Arc<Vec<u8>>,
    page_count: usize,
}

impl LatexDocument {
    /// Open trusted PDF output from a local LaTeX toolchain.
    pub fn from_compiled_pdf(bytes: Vec<u8>) -> io::Result<Self> {
        if bytes.len() as u64 > MAX_PDF_BYTES {
            return Err(io::Error::other("Compiled PDF exceeds the size limit"));
        }
        let bytes = Arc::new(bytes);
        let pdf = Pdf::new(Arc::clone(&bytes))
            .map_err(|e| io::Error::other(format!("Invalid LaTeX PDF: {e:?}")))?;
        let page_count = pdf.pages().len();
        Ok(Self { bytes, page_count })
    }

    /// Original compiled PDF, suitable for exporting.
    pub fn pdf_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Number of pages in the compiled document.
    pub fn page_count(&self) -> usize {
        self.page_count
    }

    /// Rasterize one zero-based page to straight RGBA for Tessera's GPU image
    /// path. `max_edge` is a pixel limit (up to 4096), not a layout size.
    /// Call off the UI thread.
    pub fn render_page(&self, index: usize, max_edge: u16) -> io::Result<LatexPage> {
        let pdf = Pdf::new(Arc::clone(&self.bytes))
            .map_err(|e| io::Error::other(format!("Invalid LaTeX PDF: {e:?}")))?;
        let page = pdf.pages().get(index).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "LaTeX page index is out of range",
            )
        })?;
        let (width, height) = page.render_dimensions();
        if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 && max_edge > 0)
        {
            return Err(io::Error::other("Invalid LaTeX page dimensions"));
        }
        let scale = f32::from(max_edge.min(4096)) / width.max(height);
        let pixels = hayro::render(
            page,
            &RenderCache::new(),
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            },
        );
        let (width, height) = (u32::from(pixels.width()), u32::from(pixels.height()));
        Ok(LatexPage {
            width,
            height,
            rgba: Arc::new(pixels.data_as_u8_slice().to_vec()),
        })
    }
}

/// Prepared page pixels that can be shared without copying.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LatexPage {
    width: u32,
    height: u32,
    rgba: Arc<Vec<u8>>,
}

impl LatexPage {
    /// Pixel dimensions of the rendered page.
    pub fn pixel_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
    /// RGBA pixels in row-major order.
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }
}

/// Display a prepared LaTeX page with the caller's accessible page label.
#[tessera]
pub fn latex_page(page: LatexPage, label: String, modifier: Option<Modifier>) {
    let aspect = page.width as f32 / page.height as f32;
    let preferred = Px(page.width as i32);
    let data = ImageData::from_rgba(page.rgba, page.width, page.height);
    layout(PageFit { aspect, preferred })
        .modifier(modifier.unwrap_or_default())
        .child(move || {
            boxed()
                .modifier(Modifier::new().semantics(SemanticsArgs {
                    role: Some(Role::Image),
                    label: Some(label.clone()),
                    ..Default::default()
                }))
                .children({
                    let data = data.clone();
                    move || {
                        image()
                            .painter(data.clone())
                            .modifier(Modifier::new().fill_max_size());
                    }
                });
        });
}

#[derive(Clone, PartialEq)]
struct PageFit {
    aspect: f32,
    preferred: Px,
}

impl LayoutPolicy for PageFit {
    fn measure(&self, scope: &mut MeasureScope<'_>) -> Result<LayoutResult, MeasurementError> {
        let Some(child) = scope.children().first().copied() else {
            return Ok(LayoutResult::default());
        };
        let limits = scope.parent_constraint();
        let width = limits
            .width()
            .resolve_max()
            .unwrap_or(self.preferred)
            .min(self.preferred);
        let width = limits
            .height()
            .resolve_max()
            .map_or(width, |h| width.min(Px((h.to_f32() * self.aspect) as i32)));
        let height = Px((width.to_f32() / self.aspect).round() as i32);
        let size = child
            .measure(
                scope,
                &Constraint::new(AxisConstraint::exact(width), AxisConstraint::exact(height)),
            )?
            .size();
        let mut result = LayoutResult::new(size);
        result.place_child(child, PxPosition::ZERO);
        Ok(result)
    }
}
