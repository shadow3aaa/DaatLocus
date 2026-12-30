use std::{cell::RefCell, hash::BuildHasherDefault, mem, sync::Arc};

use etagere::{Allocation, BucketedAtlasAllocator, size2};
use fontique::{Blob, FallbackKey, FamilyId, FontInfoOverride, Language, Script, ScriptExt as _};
use lru::LruCache;
use parking_lot::{ArcRwLockWriteGuard, RawRwLock, RwLock};
use parley::{FontContext, FontData, GenericFamily, Layout, LayoutContext, PositionedLayoutItem};
use rustc_hash::FxHasher;
use skrifa::instance::NormalizedCoord;
use smallvec::SmallVec;
use tessera_ui::{
    Color, ComputedData, ModelStore, PxPosition, State,
    render::{
        DrawCommand, DrawContext, DrawablePipeline, FrameContext, PipelineContext, RenderModule,
        RenderResources, ui_stencil_state,
    },
    wgpu::{
        self, BindGroup, BindGroupDescriptor, BindGroupEntry, BindGroupLayout,
        BindGroupLayoutDescriptor, BindGroupLayoutEntry, BindingType, BlendState, Buffer,
        BufferBindingType, BufferDescriptor, BufferUsages, ColorTargetState, ColorWrites,
        DepthStencilState, Device, Extent3d, FilterMode, FragmentState, MipmapFilterMode,
        MultisampleState, Origin3d, PipelineCompilationOptions, PipelineLayoutDescriptor,
        PrimitiveState, PrimitiveTopology, Queue, RenderPass, RenderPipeline,
        RenderPipelineDescriptor, Sampler, SamplerDescriptor, ShaderModuleDescriptor, ShaderSource,
        ShaderStages, TexelCopyBufferLayout, TexelCopyTextureInfo, Texture, TextureAspect,
        TextureDescriptor, TextureDimension, TextureFormat, TextureSampleType, TextureUsages,
        TextureView, TextureViewDescriptor, TextureViewDimension, VertexAttribute,
        VertexBufferLayout, VertexFormat, VertexState, VertexStepMode, util::DeviceExt,
    },
};

use crate::rasterizer::{self, ContentType, GlyphCacheKey, SubpixelBin};

type FxBuildHasher = BuildHasherDefault<FxHasher>;

pub(crate) fn glyph_color(color: Color) -> [u8; 4] {
    let encode = |x: f32| {
        let x = x.clamp(0.0, 1.0);
        let s = if x <= 0.003_130_8 {
            12.92 * x
        } else {
            1.055 * x.powf(1.0 / 2.4) - 0.055
        };
        (255.0 * s).round() as u8
    };
    [
        encode(color.r),
        encode(color.g),
        encode(color.b),
        (255.0 * color.a.clamp(0.0, 1.0)).round() as u8,
    ]
}

/// Per-span sRGB color brush stored on Parley style runs.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct TextBrush {
    pub rgba: [u8; 4],
    pub has_color: bool,
}

impl TextBrush {
    pub const fn colored(rgba: [u8; 4]) -> Self {
        Self {
            rgba,
            has_color: true,
        }
    }
}

/// Shaped Parley text layout paired with its backing UTF-8 string.
#[derive(Clone)]
pub(crate) struct ShapedBuffer {
    pub layout: Layout<TextBrush>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub text: Arc<str>,
}

#[cfg(test)]
impl ShapedBuffer {
    pub fn text(&self) -> &str {
        &self.text
    }
}

pub(crate) struct MarkdownFontEngine {
    pub font_cx: FontContext,
    pub layout_cx: LayoutContext<TextBrush>,
    pub default_locale: Option<Language>,
    fallback_families: Vec<FamilyId>,
}

impl MarkdownFontEngine {
    pub(crate) fn new() -> Self {
        let default_locale = sys_locale::get_locale()
            .as_deref()
            .and_then(|raw| Language::parse(raw).ok());
        Self {
            font_cx: FontContext::new(),
            layout_cx: LayoutContext::new(),
            default_locale,
            fallback_families: Vec::new(),
        }
    }

    pub(crate) fn register_font(
        &mut self,
        family_name: Option<&str>,
        bytes: Arc<Vec<u8>>,
        set_sans_serif: bool,
    ) -> bool {
        let info_override =
            family_name
                .filter(|name| !name.is_empty())
                .map(|name| FontInfoOverride {
                    family_name: Some(name),
                    ..Default::default()
                });
        let registered = self
            .font_cx
            .collection
            .register_fonts(Blob::new(bytes), info_override);
        if registered.is_empty() {
            return false;
        }
        let family_ids: Vec<FamilyId> = registered.iter().map(|&(id, _)| id).collect();
        if set_sans_serif {
            for generic in [GenericFamily::SansSerif, GenericFamily::SystemUi] {
                self.font_cx
                    .collection
                    .set_generic_families(generic, family_ids.iter().copied());
            }
        }
        for family_id in family_ids {
            if !self.fallback_families.contains(&family_id) {
                self.fallback_families.push(family_id);
                register_fallback_family(
                    &mut self.font_cx.collection,
                    family_id,
                    self.default_locale.as_ref(),
                );
            }
        }
        true
    }
}

fn append_fallback_unique(
    collection: &mut fontique::Collection,
    key: FallbackKey,
    family_id: FamilyId,
) {
    if !collection.fallback_families(key).any(|id| id == family_id) {
        collection.append_fallbacks(key, std::iter::once(family_id));
    }
}

fn register_fallback_family(
    collection: &mut fontique::Collection,
    family_id: FamilyId,
    default_locale: Option<&Language>,
) {
    const META_SCRIPTS: [Script; 3] = [
        Script::from_bytes(*b"Zyyy"),
        Script::from_bytes(*b"Zinh"),
        Script::from_bytes(*b"Zzzz"),
    ];
    const HANI_LOCALES: [&str; 6] = ["zh-CN", "zh-HK", "zh-TW", "zh-SG", "ja", "ko"];

    for script in Script::all_samples()
        .iter()
        .map(|&(script, _)| script)
        .chain(META_SCRIPTS)
    {
        append_fallback_unique(collection, FallbackKey::new(script, None), family_id);
        if let Some(locale) = default_locale {
            let localized = FallbackKey::new(script, Some(locale));
            if localized.is_tracked() && !localized.is_default() {
                append_fallback_unique(collection, localized, family_id);
            }
        }
    }
    let hani = Script::from_bytes(*b"Hani");
    for tag in HANI_LOCALES {
        if let Ok(locale) = Language::parse(tag) {
            append_fallback_unique(collection, FallbackKey::new(hani, Some(&locale)), family_id);
        }
    }
}

struct MarkdownTextResources {
    engine: Arc<RwLock<MarkdownFontEngine>>,
}

impl Default for MarkdownTextResources {
    fn default() -> Self {
        Self {
            engine: Arc::new(RwLock::new(MarkdownFontEngine::new())),
        }
    }
}

struct MarkdownFontRevision {
    _store: ModelStore,
    state: State<u64>,
    next: u64,
}

impl Default for MarkdownFontRevision {
    fn default() -> Self {
        let store = ModelStore::new();
        let state = store.model(|| State::new(0_u64)).with(|s| *s);
        Self {
            _store: store,
            state,
            next: 0,
        }
    }
}

pub(crate) fn shaping_engine() -> ArcRwLockWriteGuard<RawRwLock, MarkdownFontEngine> {
    tessera_ui::runtime_resource::<MarkdownTextResources>()
        .engine
        .write_arc()
}

pub(crate) fn current_font_revision() -> u64 {
    let rev = tessera_ui::runtime_resource::<RefCell<MarkdownFontRevision>>();
    let state = rev.borrow().state;
    state.get()
}

/// Registers TrueType/OpenType font bytes into the active UI session's Markdown
/// shaping context. When `set_sans_serif` is `true`, the registered faces also
/// become the default sans-serif family for unstyled Markdown runs.
pub fn register_font_bytes(
    family: Option<&str>,
    bytes: impl AsRef<[u8]>,
    set_sans_serif: bool,
) -> bool {
    let data = Arc::new(bytes.as_ref().to_vec());
    let ok = {
        let mut engine = shaping_engine();
        engine.register_font(family, data, set_sans_serif)
    };
    if !ok {
        return false;
    }
    let (state, next) = {
        let rev = tessera_ui::runtime_resource::<RefCell<MarkdownFontRevision>>();
        let mut rev = rev.borrow_mut();
        rev.next += 1;
        (rev.state, rev.next)
    };
    state.set(next);
    true
}

#[derive(Clone)]
pub(crate) struct RichText {
    pub buffer: Arc<ShapedBuffer>,
    /// Position of this buffer within the paragraph's clipping bounds.
    pub offset: PxPosition,
    pub size: ComputedData,
    pub color: [u8; 4],
    pub span_opacity: f32,
}

impl DrawCommand for RichText {
    fn supports_partial_redraw(&self) -> bool {
        true
    }

    fn apply_opacity(&mut self, opacity: f32) {
        self.color[3] = (f32::from(self.color[3]) * opacity)
            .round()
            .clamp(0.0, 255.0) as u8;
        self.span_opacity *= opacity;
    }
}

/// Registers the renderer for styled Markdown paragraphs with the entry point.
pub struct MarkdownModule;

impl RenderModule for MarkdownModule {
    fn register_pipelines(&self, context: &mut PipelineContext<'_>) {
        context.register_draw_pipeline_factory(RichTextPipeline::new);
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct GlyphVertex {
    pos: [i32; 2],
    dim: [u16; 2],
    uv: [u16; 2],
    color: u32,
    content_type_with_srgb: [u16; 2],
    depth: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClipBounds {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

struct PreparedTextArea<'a> {
    layout: &'a Layout<TextBrush>,
    left: f32,
    top: f32,
    scale: f32,
    bounds: ClipBounds,
    default_color: [u8; 4],
    span_opacity: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, bytemuck::Pod, bytemuck::Zeroable)]
struct ViewportParams {
    screen_resolution: [u32; 2],
    _pad: [u32; 2],
}

#[derive(Clone, Copy, Debug)]
enum AtlasSlot {
    InAtlas {
        x: u16,
        y: u16,
        content_type: ContentType,
    },
    Empty,
}

struct GlyphDetails {
    width: u16,
    height: u16,
    left: i16,
    top: i16,
    slot: AtlasSlot,
    alloc_id: Option<etagere::AllocId>,
    last_used: usize,
}

struct InnerAtlas {
    format: TextureFormat,
    channels: usize,
    texture: Texture,
    view: TextureView,
    packer: BucketedAtlasAllocator,
    size: u32,
    cache: LruCache<GlyphCacheKey, GlyphDetails, FxBuildHasher>,
    generation: usize,
    max_size: u32,
}

impl InnerAtlas {
    fn new(device: &Device, format: TextureFormat, channels: usize, initial_size: u32) -> Self {
        let max_size = device.limits().max_texture_dimension_2d;
        let size = initial_size.min(max_size);
        let packer = BucketedAtlasAllocator::new(size2(size as i32, size as i32));
        let texture = Self::create_texture(device, format, size);
        let view = texture.create_view(&TextureViewDescriptor::default());
        Self {
            format,
            channels,
            texture,
            view,
            packer,
            size,
            cache: LruCache::unbounded_with_hasher(FxBuildHasher::default()),
            generation: 0,
            max_size,
        }
    }

    fn create_texture(device: &Device, format: TextureFormat, size: u32) -> Texture {
        device.create_texture(&TextureDescriptor {
            label: Some("markdown text atlas"),
            size: Extent3d {
                width: size,
                height: size,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: TextureDimension::D2,
            format,
            usage: TextureUsages::TEXTURE_BINDING
                | TextureUsages::COPY_DST
                | TextureUsages::COPY_SRC,
            view_formats: &[],
        })
    }

    fn try_allocate(&mut self, width: usize, height: usize) -> Option<Allocation> {
        let req = size2(width as i32, height as i32);
        loop {
            if let Some(allocation) = self.packer.allocate(req) {
                return Some(allocation);
            }
            let (_, oldest) = self.cache.peek_lru()?;
            if oldest.last_used == self.generation {
                return None;
            }
            let (_, evicted) = self.cache.pop_lru()?;
            if let Some(alloc_id) = evicted.alloc_id {
                self.packer.deallocate(alloc_id);
            }
        }
    }

    fn grow(&mut self, device: &Device, queue: &Queue) -> bool {
        if self.size >= self.max_size {
            return false;
        }
        let new_size = (self.size * 2).min(self.max_size);
        let texture = Self::create_texture(device, self.format, new_size);
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_texture(
            self.texture.as_image_copy(),
            texture.as_image_copy(),
            Extent3d {
                width: self.size,
                height: self.size,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        self.packer.grow(size2(new_size as i32, new_size as i32));
        self.texture = texture;
        self.view = self.texture.create_view(&TextureViewDescriptor::default());
        self.size = new_size;
        true
    }

    fn trim(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }
}

struct GlyphAtlas {
    mask: InnerAtlas,
    color: InnerAtlas,
    atlas_layout: BindGroupLayout,
    uniforms_layout: BindGroupLayout,
    sampler: Sampler,
    bind_group: BindGroup,
    pipeline: RenderPipeline,
}

impl GlyphAtlas {
    fn new(
        device: &Device,
        target_format: TextureFormat,
        msaa: MultisampleState,
        depth_stencil: Option<DepthStencilState>,
    ) -> Self {
        let mask = InnerAtlas::new(device, TextureFormat::R8Unorm, 1, 1024);
        let color = InnerAtlas::new(device, TextureFormat::Rgba8UnormSrgb, 4, 256);

        let sampler = device.create_sampler(&SamplerDescriptor {
            label: Some("markdown text atlas sampler"),
            min_filter: FilterMode::Nearest,
            mag_filter: FilterMode::Nearest,
            mipmap_filter: MipmapFilterMode::Nearest,
            lod_min_clamp: 0.0,
            lod_max_clamp: 0.0,
            ..Default::default()
        });

        let atlas_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("markdown text atlas layout"),
            entries: &[
                BindGroupLayoutEntry {
                    binding: 0,
                    visibility: ShaderStages::VERTEX | ShaderStages::FRAGMENT,
                    ty: BindingType::Texture {
                        sample_type: TextureSampleType::Float { filterable: true },
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 1,
                    visibility: ShaderStages::VERTEX | ShaderStages::FRAGMENT,
                    ty: BindingType::Texture {
                        sample_type: TextureSampleType::Float { filterable: true },
                        view_dimension: TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                BindGroupLayoutEntry {
                    binding: 2,
                    visibility: ShaderStages::FRAGMENT,
                    ty: BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let uniforms_layout = device.create_bind_group_layout(&BindGroupLayoutDescriptor {
            label: Some("markdown text uniforms layout"),
            entries: &[BindGroupLayoutEntry {
                binding: 0,
                visibility: ShaderStages::VERTEX,
                ty: BindingType::Buffer {
                    ty: BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let bind_group =
            Self::create_atlas_bind_group(device, &atlas_layout, &color.view, &mask.view, &sampler);

        let shader = device.create_shader_module(ShaderModuleDescriptor {
            label: Some("markdown text shader"),
            source: ShaderSource::Wgsl(include_str!("text_shader.wgsl").into()),
        });

        let pipeline_layout = device.create_pipeline_layout(&PipelineLayoutDescriptor {
            label: Some("markdown text pipeline layout"),
            bind_group_layouts: &[Some(&atlas_layout), Some(&uniforms_layout)],
            immediate_size: 0,
        });

        let vertex_layout = [VertexBufferLayout {
            array_stride: mem::size_of::<GlyphVertex>() as u64,
            step_mode: VertexStepMode::Instance,
            attributes: &[
                VertexAttribute {
                    format: VertexFormat::Sint32x2,
                    offset: 0,
                    shader_location: 0,
                },
                VertexAttribute {
                    format: VertexFormat::Uint32,
                    offset: 8,
                    shader_location: 1,
                },
                VertexAttribute {
                    format: VertexFormat::Uint32,
                    offset: 12,
                    shader_location: 2,
                },
                VertexAttribute {
                    format: VertexFormat::Uint32,
                    offset: 16,
                    shader_location: 3,
                },
                VertexAttribute {
                    format: VertexFormat::Uint32,
                    offset: 20,
                    shader_location: 4,
                },
                VertexAttribute {
                    format: VertexFormat::Float32,
                    offset: 24,
                    shader_location: 5,
                },
            ],
        }];

        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("markdown text pipeline"),
            layout: Some(&pipeline_layout),
            vertex: VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[Some(vertex_layout[0].clone())],
                compilation_options: PipelineCompilationOptions::default(),
            },
            fragment: Some(FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(ColorTargetState {
                    format: target_format,
                    blend: Some(BlendState::ALPHA_BLENDING),
                    write_mask: ColorWrites::default(),
                })],
                compilation_options: PipelineCompilationOptions::default(),
            }),
            primitive: PrimitiveState {
                topology: PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil,
            multisample: msaa,
            cache: None,
            multiview_mask: None,
        });

        Self {
            mask,
            color,
            atlas_layout,
            uniforms_layout,
            sampler,
            bind_group,
            pipeline,
        }
    }

    fn create_atlas_bind_group(
        device: &Device,
        layout: &BindGroupLayout,
        color_view: &TextureView,
        mask_view: &TextureView,
        sampler: &Sampler,
    ) -> BindGroup {
        device.create_bind_group(&BindGroupDescriptor {
            label: Some("markdown text atlas bind group"),
            layout,
            entries: &[
                BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(color_view),
                },
                BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(mask_view),
                },
                BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        })
    }

    fn rebuild_bind_group(&mut self, device: &Device) {
        self.bind_group = Self::create_atlas_bind_group(
            device,
            &self.atlas_layout,
            &self.color.view,
            &self.mask.view,
            &self.sampler,
        );
    }

    fn trim(&mut self) {
        self.mask.trim();
        self.color.trim();
    }

    fn inner_mut(&mut self, content_type: ContentType) -> &mut InnerAtlas {
        match content_type {
            ContentType::Color => &mut self.color,
            ContentType::Mask => &mut self.mask,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn get_or_insert(
        &mut self,
        device: &Device,
        queue: &Queue,
        key: GlyphCacheKey,
        font_data: &FontData,
        glyph_id: u32,
        font_size: f32,
        coords: &[NormalizedCoord],
        offset: (f32, f32),
        skew_deg: f32,
        embolden: bool,
        fg_rgba: [u8; 4],
    ) -> Option<(u16, u16, i16, i16, AtlasSlot)> {
        let mask_gen = self.mask.generation;
        if let Some(entry) = self.mask.cache.get_mut(&key) {
            entry.last_used = mask_gen;
            return Some((entry.width, entry.height, entry.left, entry.top, entry.slot));
        }
        let color_gen = self.color.generation;
        if let Some(entry) = self.color.cache.get_mut(&key) {
            entry.last_used = color_gen;
            return Some((entry.width, entry.height, entry.left, entry.top, entry.slot));
        }

        let rasterized = rasterizer::rasterize_glyph(
            font_data, glyph_id, font_size, coords, offset, skew_deg, embolden, fg_rgba,
        )?;

        if rasterized.width == 0 || rasterized.height == 0 || rasterized.data.is_empty() {
            let inner = self.inner_mut(rasterized.content_type);
            let generation = inner.generation;
            inner.cache.put(
                key,
                GlyphDetails {
                    width: 0,
                    height: 0,
                    left: 0,
                    top: 0,
                    slot: AtlasSlot::Empty,
                    alloc_id: None,
                    last_used: generation,
                },
            );
            return Some((0, 0, 0, 0, AtlasSlot::Empty));
        }

        let mut grew = false;
        let allocation = loop {
            let inner = self.inner_mut(rasterized.content_type);
            if let Some(alloc) = inner.try_allocate(
                usize::from(rasterized.width),
                usize::from(rasterized.height),
            ) {
                break alloc;
            }
            if !inner.grow(device, queue) {
                return None;
            }
            grew = true;
        };
        if grew {
            self.rebuild_bind_group(device);
        }

        let inner = self.inner_mut(rasterized.content_type);
        let min = allocation.rectangle.min;
        queue.write_texture(
            TexelCopyTextureInfo {
                texture: &inner.texture,
                mip_level: 0,
                origin: Origin3d {
                    x: min.x as u32,
                    y: min.y as u32,
                    z: 0,
                },
                aspect: TextureAspect::All,
            },
            &rasterized.data,
            TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(u32::from(rasterized.width) * inner.channels as u32),
                rows_per_image: None,
            },
            Extent3d {
                width: u32::from(rasterized.width),
                height: u32::from(rasterized.height),
                depth_or_array_layers: 1,
            },
        );

        let slot = AtlasSlot::InAtlas {
            x: min.x as u16,
            y: min.y as u16,
            content_type: rasterized.content_type,
        };
        inner.cache.put(
            key,
            GlyphDetails {
                width: rasterized.width,
                height: rasterized.height,
                left: rasterized.left,
                top: rasterized.top,
                slot,
                alloc_id: Some(allocation.id),
                last_used: inner.generation,
            },
        );
        Some((
            rasterized.width,
            rasterized.height,
            rasterized.left,
            rasterized.top,
            slot,
        ))
    }
}

fn scaled_glyph_font_size(run_font_size: f32, area_scale: f32) -> Option<f32> {
    if !run_font_size.is_finite()
        || run_font_size <= 0.0
        || !area_scale.is_finite()
        || area_scale <= 0.0
    {
        return None;
    }
    let quantized = (run_font_size * area_scale * 64.0).round() * (1.0 / 64.0);
    (quantized.is_finite() && quantized > 0.0).then_some(quantized)
}

struct TextBatchRenderer {
    vertices: Vec<GlyphVertex>,
    vertex_buffer: Buffer,
    vertex_capacity: u64,
    params_buffer: Buffer,
    params_bind_group: BindGroup,
    params: ViewportParams,
}

impl TextBatchRenderer {
    const INITIAL_VERTEX_BYTES: u64 = 4096;

    fn new(device: &Device, atlas: &GlyphAtlas) -> Self {
        let vertex_buffer = device.create_buffer(&BufferDescriptor {
            label: Some("markdown text vertices"),
            size: Self::INITIAL_VERTEX_BYTES,
            usage: BufferUsages::VERTEX | BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let params = ViewportParams {
            screen_resolution: [1, 1],
            _pad: [0, 0],
        };
        let params_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("markdown text viewport params"),
            contents: bytemuck::bytes_of(&params),
            usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
        });
        let params_bind_group = device.create_bind_group(&BindGroupDescriptor {
            label: Some("markdown text uniforms bind group"),
            layout: &atlas.uniforms_layout,
            entries: &[BindGroupEntry {
                binding: 0,
                resource: params_buffer.as_entire_binding(),
            }],
        });
        Self {
            vertices: Vec::new(),
            vertex_buffer,
            vertex_capacity: Self::INITIAL_VERTEX_BYTES,
            params_buffer,
            params_bind_group,
            params,
        }
    }

    fn update_viewport(&mut self, queue: &Queue, width: u32, height: u32) {
        let next = [width.max(1), height.max(1)];
        if self.params.screen_resolution != next {
            self.params.screen_resolution = next;
            queue.write_buffer(&self.params_buffer, 0, bytemuck::bytes_of(&self.params));
        }
    }

    fn prepare<'a>(
        &mut self,
        device: &Device,
        queue: &Queue,
        atlas: &mut GlyphAtlas,
        areas: impl IntoIterator<Item = PreparedTextArea<'a>>,
    ) {
        self.vertices.clear();
        for area in areas {
            let bounds = area.bounds;
            if bounds.right <= bounds.left
                || bounds.bottom <= bounds.top
                || !area.scale.is_finite()
                || area.scale <= 0.0
            {
                continue;
            }
            for line in area.layout.lines() {
                let metrics = line.metrics();
                let line_top = area.top
                    + metrics.block_min_coord.min(metrics.content_block_min_coord) * area.scale;
                let line_bottom = area.top
                    + metrics.block_max_coord.max(metrics.content_block_max_coord) * area.scale;
                if line_bottom < bounds.top as f32 || line_top > bounds.bottom as f32 {
                    continue;
                }
                for item in line.items() {
                    let PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                        continue;
                    };
                    let run = glyph_run.run();
                    let Some(font_size) = scaled_glyph_font_size(run.font_size(), area.scale)
                    else {
                        continue;
                    };
                    let font_data = run.font();
                    let coords: SmallVec<[NormalizedCoord; 4]> = run
                        .normalized_coords()
                        .iter()
                        .map(|c| NormalizedCoord::from_bits(c.to_bits()))
                        .collect();
                    let coords_hash = rasterizer::hash_coords(&coords);
                    let synth = run.synthesis();
                    let skew_deg = synth.skew().unwrap_or(0.0);
                    let embolden = synth.embolden();
                    let brush = glyph_run.style().brush;
                    let base_rgba = if !brush.has_color {
                        area.default_color
                    } else {
                        let [r, g, b, a] = brush.rgba;
                        [
                            r,
                            g,
                            b,
                            (f32::from(a) * area.span_opacity).round().clamp(0.0, 255.0) as u8,
                        ]
                    };
                    let packed_color = (u32::from(base_rgba[3]) << 24)
                        | (u32::from(base_rgba[0]) << 16)
                        | (u32::from(base_rgba[1]) << 8)
                        | u32::from(base_rgba[2]);

                    for glyph in glyph_run.positioned_glyphs() {
                        let raw_x = area.left + glyph.x * area.scale;
                        let raw_y = area.top + glyph.y * area.scale;
                        let (gx, x_bin) = SubpixelBin::new(raw_x);
                        let gy = raw_y.round() as i32;
                        let y_bin = SubpixelBin::Zero;
                        let key = GlyphCacheKey::new(
                            font_data,
                            glyph.id,
                            font_size,
                            x_bin,
                            y_bin,
                            coords_hash,
                            skew_deg,
                            embolden,
                            [0, 0, 0, 255],
                        );
                        let Some((gw, gh, left, top, slot)) = atlas.get_or_insert(
                            device,
                            queue,
                            key,
                            font_data,
                            glyph.id,
                            font_size,
                            &coords,
                            (x_bin.as_float(), y_bin.as_float()),
                            skew_deg,
                            embolden,
                            [0, 0, 0, 255],
                        ) else {
                            continue;
                        };
                        let AtlasSlot::InAtlas {
                            x: mut atlas_x,
                            y: mut atlas_y,
                            content_type,
                        } = slot
                        else {
                            continue;
                        };

                        let mut x = gx + i32::from(left);
                        let mut y = gy - i32::from(top);
                        let mut width = i32::from(gw);
                        let mut height = i32::from(gh);

                        let max_x = x + width;
                        let max_y = y + height;
                        if x >= bounds.right
                            || max_x <= bounds.left
                            || y >= bounds.bottom
                            || max_y <= bounds.top
                        {
                            continue;
                        }
                        if x < bounds.left {
                            let shift = bounds.left - x;
                            x = bounds.left;
                            width = max_x - bounds.left;
                            atlas_x = atlas_x.saturating_add(shift as u16);
                        }
                        if x + width > bounds.right {
                            width = bounds.right - x;
                        }
                        if y < bounds.top {
                            let shift = bounds.top - y;
                            y = bounds.top;
                            height = max_y - bounds.top;
                            atlas_y = atlas_y.saturating_add(shift as u16);
                        }
                        if y + height > bounds.bottom {
                            height = bounds.bottom - y;
                        }
                        if width <= 0 || height <= 0 {
                            continue;
                        }

                        self.vertices.push(GlyphVertex {
                            pos: [x, y],
                            dim: [width as u16, height as u16],
                            uv: [atlas_x, atlas_y],
                            color: packed_color,
                            content_type_with_srgb: [content_type as u16, 1],
                            depth: 0.0,
                        });
                    }

                    if let Some(strike) = &glyph_run.style().strikethrough
                        && glyph_run.advance() > 0.0
                    {
                        let strike_offset = strike.offset.unwrap_or(run.font_size() * 0.28);
                        let strike_size = strike.size.unwrap_or((run.font_size() * 0.075).max(1.0));
                        let mut x = (area.left + glyph_run.offset() * area.scale).round() as i32;
                        let mut right = (area.left
                            + (glyph_run.offset() + glyph_run.advance()) * area.scale)
                            .round() as i32;
                        let mut y = (area.top + (glyph_run.baseline() - strike_offset) * area.scale)
                            .round() as i32;
                        let mut bottom = y + (strike_size * area.scale).round().max(1.0) as i32;
                        x = x.max(bounds.left);
                        right = right.min(bounds.right);
                        y = y.max(bounds.top);
                        bottom = bottom.min(bounds.bottom);
                        if right > x && bottom > y {
                            self.vertices.push(GlyphVertex {
                                pos: [x, y],
                                dim: [(right - x) as u16, (bottom - y) as u16],
                                uv: [0, 0],
                                color: packed_color,
                                content_type_with_srgb: [2, 1],
                                depth: 0.0,
                            });
                        }
                    }
                }
            }
        }

        if self.vertices.is_empty() {
            return;
        }
        let raw = bytemuck::cast_slice(&self.vertices);
        let needed = raw.len() as u64;
        if needed <= self.vertex_capacity {
            queue.write_buffer(&self.vertex_buffer, 0, raw);
        } else {
            let new_capacity = needed.next_power_of_two().max(Self::INITIAL_VERTEX_BYTES);
            self.vertex_buffer.destroy();
            self.vertex_buffer = device.create_buffer(&BufferDescriptor {
                label: Some("markdown text vertices"),
                size: new_capacity,
                usage: BufferUsages::VERTEX | BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.vertex_capacity = new_capacity;
            queue.write_buffer(&self.vertex_buffer, 0, raw);
        }
    }

    fn render(&self, atlas: &GlyphAtlas, pass: &mut RenderPass<'_>) {
        if self.vertices.is_empty() {
            return;
        }
        pass.set_pipeline(&atlas.pipeline);
        pass.set_bind_group(0, &atlas.bind_group, &[]);
        pass.set_bind_group(1, &self.params_bind_group, &[]);
        pass.set_vertex_buffer(0, self.vertex_buffer.slice(..));
        pass.draw(0..4, 0..self.vertices.len() as u32);
    }
}

struct RichTextPipeline {
    atlas: GlyphAtlas,
    batches: Vec<TextBatchRenderer>,
    used: usize,
}

impl RichTextPipeline {
    fn new(resources: RenderResources<'_>) -> Self {
        let msaa = MultisampleState {
            count: resources.sample_count,
            ..Default::default()
        };
        let atlas = GlyphAtlas::new(
            resources.device,
            resources.surface_config.format,
            msaa,
            ui_stencil_state(),
        );
        Self {
            atlas,
            batches: Vec::new(),
            used: 0,
        }
    }
}

impl DrawablePipeline<RichText> for RichTextPipeline {
    fn begin_frame(&mut self, _: &FrameContext<'_>) {
        self.atlas.trim();
        self.used = 0;
    }

    fn draw(&mut self, ctx: &mut DrawContext<'_, '_, '_, RichText>) {
        if self.used == self.batches.len() {
            self.batches
                .push(TextBatchRenderer::new(ctx.device, &self.atlas));
        }
        let batch = &mut self.batches[self.used];
        self.used += 1;
        batch.update_viewport(
            ctx.queue,
            ctx.target_size.width.positive(),
            ctx.target_size.height.positive(),
        );
        let areas = ctx.commands.iter().map(|(command, geometry)| {
            let origin = geometry.local_to_window.map_point(PxPosition::ZERO);
            let text_origin = geometry.local_to_window.map_point(command.offset);
            let scale = geometry.local_to_window.scale();
            PreparedTextArea {
                layout: &command.buffer.layout,
                left: text_origin.x,
                top: text_origin.y,
                scale,
                bounds: ClipBounds {
                    left: origin.x.floor() as i32,
                    top: origin.y.floor() as i32,
                    right: (origin.x + command.size.width.to_f32() * scale).ceil() as i32,
                    bottom: (origin.y + command.size.height.to_f32() * scale).ceil() as i32,
                },
                default_color: command.color,
                span_opacity: command.span_opacity,
            }
        });
        batch.prepare(ctx.device, ctx.queue, &mut self.atlas, areas);
        batch.render(&self.atlas, ctx.render_pass);
    }
}
