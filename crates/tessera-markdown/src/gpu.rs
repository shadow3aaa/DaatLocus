use std::sync::Arc;

use tessera_components::md3::text::write_font_system;
use tessera_ui::{
    Color, ComputedData, PxPosition,
    render::{
        DrawCommand, DrawContext, DrawablePipeline, FrameContext, PipelineContext, RenderModule,
        RenderResources, ui_stencil_state,
    },
    wgpu,
};

pub(crate) fn glyph_color(color: Color) -> glyphon::Color {
    let encode = |x: f32| {
        let x = x.clamp(0.0, 1.0);
        let s = if x <= 0.003_130_8 {
            12.92 * x
        } else {
            1.055 * x.powf(1.0 / 2.4) - 0.055
        };
        (255.0 * s).round() as u8
    };
    glyphon::Color::rgba(
        encode(color.r),
        encode(color.g),
        encode(color.b),
        (255.0 * color.a.clamp(0.0, 1.0)).round() as u8,
    )
}

#[derive(Clone)]
pub(crate) struct RichText {
    pub buffer: Arc<glyphon::Buffer>,
    /// Position of this buffer within the paragraph's clipping bounds.
    pub offset: PxPosition,
    pub size: ComputedData,
    pub color: glyphon::Color,
    pub has_span_colors: bool,
}

impl DrawCommand for RichText {
    fn supports_partial_redraw(&self) -> bool {
        true
    }

    fn apply_opacity(&mut self, opacity: f32) {
        let apply = |color: glyphon::Color| {
            let (r, g, b, a) = color.as_rgba_tuple();
            glyphon::Color::rgba(r, g, b, (f32::from(a) * opacity).round() as u8)
        };
        self.color = apply(self.color);
        if self.has_span_colors && opacity != 1.0 {
            for line in &mut Arc::make_mut(&mut self.buffer).lines {
                line.map_layout_glyph_colors(|color| color.map(apply));
            }
        }
    }
}

/// Registers the renderer for styled Markdown paragraphs with the entry point.
pub struct MarkdownModule;

impl RenderModule for MarkdownModule {
    fn register_pipelines(&self, context: &mut PipelineContext<'_>) {
        context.register_draw_pipeline_factory(RichTextPipeline::new);
    }
}

struct RichTextPipeline {
    cache: glyphon::Cache,
    atlas: glyphon::TextAtlas,
    glyphs: glyphon::SwashCache,
    samples: u32,
    batches: Vec<(glyphon::TextRenderer, glyphon::Viewport)>,
    used: usize,
}

impl RichTextPipeline {
    fn new(resources: RenderResources<'_>) -> Self {
        let cache = glyphon::Cache::new(resources.device);
        let atlas = glyphon::TextAtlas::new(
            resources.device,
            resources.queue,
            &cache,
            resources.surface_config.format,
        );
        Self {
            cache,
            atlas,
            glyphs: glyphon::SwashCache::new(),
            samples: resources.sample_count,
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
        // Queued uploads happen before the submission: batches in this frame
        // cannot share a renderer's vertex buffer or viewport uniform.
        if self.used == self.batches.len() {
            let samples = wgpu::MultisampleState {
                count: self.samples,
                ..Default::default()
            };
            self.batches.push((
                glyphon::TextRenderer::new(
                    &mut self.atlas,
                    ctx.device,
                    samples,
                    ui_stencil_state(),
                ),
                glyphon::Viewport::new(ctx.device, &self.cache),
            ));
        }
        let (renderer, viewport) = &mut self.batches[self.used];
        self.used += 1;
        viewport.update(
            ctx.queue,
            glyphon::Resolution {
                width: ctx.target_size.width.positive(),
                height: ctx.target_size.height.positive(),
            },
        );
        let areas = ctx.commands.iter().map(|(command, geometry)| {
            let origin = geometry.local_to_window.map_point(PxPosition::ZERO);
            let text_origin = geometry.local_to_window.map_point(command.offset);
            let scale = geometry.local_to_window.scale();
            glyphon::TextArea {
                buffer: &command.buffer,
                left: text_origin.x,
                top: text_origin.y,
                scale,
                bounds: glyphon::TextBounds {
                    left: origin.x.floor() as i32,
                    top: origin.y.floor() as i32,
                    right: (origin.x + command.size.width.to_f32() * scale).ceil() as i32,
                    bottom: (origin.y + command.size.height.to_f32() * scale).ceil() as i32,
                },
                default_color: command.color,
                custom_glyphs: &[],
            }
        });
        let mut fonts = write_font_system();
        if renderer
            .prepare(
                ctx.device,
                ctx.queue,
                &mut fonts,
                &mut self.atlas,
                viewport,
                areas,
                &mut self.glyphs,
            )
            .is_ok()
        {
            let _ = renderer.render(&self.atlas, viewport, ctx.render_pass);
        }
    }
}
