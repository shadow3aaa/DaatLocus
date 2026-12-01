use std::time::Duration;

use tessera_components::md3::theme::MaterialTheme;
use tessera_foundation::modifier::{ModifierExt as _, SemanticsArgs};
use tessera_ui::{
    Color, Dp, DrawModifierContent, DrawModifierContext, DrawModifierNode, Modifier, RenderSlot,
    State,
    accesskit::Role,
    launch_once,
    layout::{Stack, layout},
    provide_context, remember,
    render::{
        DrawCommand, DrawContext, DrawablePipeline, PipelineContext, RenderModule, RenderResources,
    },
    tessera, use_context, wgpu, with_frame_time,
};

#[derive(Clone, Copy, PartialEq)]
struct LightClock(State<f32>);

#[derive(Clone, Copy, PartialEq)]
enum Treatment {
    Wash,
    Avatar([Color; 3]),
}

#[derive(Clone, Copy, PartialEq)]
struct Light {
    angle: f32,
    opacity: f32,
    treatment: Treatment,
}

impl DrawCommand for Light {
    fn supports_partial_redraw(&self) -> bool {
        true
    }
    fn apply_opacity(&mut self, opacity: f32) {
        self.opacity *= opacity;
    }
}

impl DrawModifierNode for Light {
    fn draw(&self, ctx: &mut DrawModifierContext<'_, '_>, content: &mut dyn DrawModifierContent) {
        ctx.render_input
            .metadata_mut()
            .fragment_mut()
            .push_draw_command(*self);
        content.draw(ctx.render_input);
    }
}

#[tessera]
pub fn light_scene(child: RenderSlot) {
    let angle = remember(|| 0.0_f32);
    launch_once(async move {
        let start = with_frame_time(|now| now).await;
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            with_frame_time(|now| {
                let elapsed = now.saturating_duration_since(start).as_secs_f64();
                angle.set(((elapsed % 48.0) * std::f64::consts::TAU / 48.0) as f32);
            })
            .await;
        }
    });
    provide_context(LightClock(angle), move || child.render());
}

#[tessera]
pub fn ambient_light() {
    let dark = use_context::<MaterialTheme>()
        .unwrap()
        .get()
        .color_scheme
        .is_dark;
    let angle = use_context::<LightClock>().map_or(0.0, |clock| clock.get().0.get());
    layout(Stack)
        .modifier(Modifier::new().fill_max_size())
        .draw(Light {
            angle,
            opacity: if dark { 0.11 } else { 0.22 },
            treatment: Treatment::Wash,
        });
}

#[tessera]
pub(crate) fn agent_avatar() {
    let scheme = use_context::<MaterialTheme>().unwrap().get().color_scheme;
    let angle = use_context::<LightClock>().map_or(0.0, |clock| clock.get().0.get());
    layout(Stack)
        .modifier(
            Modifier::new()
                .size(Dp(28.0), Dp(28.0))
                .semantics(SemanticsArgs {
                    role: Some(Role::Image),
                    label: Some(crate::res::I18N.text("message-core")),
                    ..Default::default()
                }),
        )
        .draw(Light {
            angle,
            opacity: 1.0,
            treatment: Treatment::Avatar([
                scheme.primary_container,
                scheme.secondary_container,
                scheme.primary,
            ]),
        });
}

pub struct AmbientModule;
impl RenderModule for AmbientModule {
    fn register_pipelines(&self, ctx: &mut PipelineContext<'_>) {
        ctx.register_draw_pipeline_factory(LightPipeline::new);
    }
}

struct LightPipeline(wgpu::RenderPipeline, wgpu::BindGroupLayout);
impl LightPipeline {
    fn new(res: RenderResources<'_>) -> Self {
        let shader = res
            .device
            .create_shader_module(wgpu::include_wgsl!("ambient.wgsl"));
        let pipeline = res
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Workspace and avatar flowing light"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: res.surface_config.format,
                        blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: tessera_ui::render::ui_stencil_state(),
                multisample: wgpu::MultisampleState {
                    count: res.sample_count,
                    ..Default::default()
                },
                multiview_mask: None,
                cache: res.pipeline_cache,
            });
        let layout = pipeline.get_bind_group_layout(0);
        Self(pipeline, layout)
    }
}

impl DrawablePipeline<Light> for LightPipeline {
    fn draw(&mut self, ctx: &mut DrawContext<Light>) {
        ctx.render_pass.set_pipeline(&self.0);
        for (light, geometry) in ctx.commands {
            let pos = geometry.window_origin();
            let [w, h] = geometry.window_size();
            let (avatar, tones) = match light.treatment {
                Treatment::Wash => (0.0, [Color::TRANSPARENT; 3]),
                Treatment::Avatar(tones) => (1.0, tones),
            };
            let data = [
                [pos.x, pos.y, w, h],
                [
                    ctx.target_size.width.to_f32(),
                    ctx.target_size.height.to_f32(),
                    light.angle,
                    light.opacity,
                ],
                [avatar, 0.0, 0.0, 0.0],
                tones[0].to_array(),
                tones[1].to_array(),
                tones[2].to_array(),
            ];
            let frame = ctx
                .graphics
                .frame_buffer(wgpu::BufferUsages::UNIFORM, bytemuck::cast_slice(&data));
            let group = ctx.graphics.cached_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Ambient light parameters"),
                layout: &self.1,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: frame.binding(),
                }],
            });
            ctx.render_pass.set_bind_group(0, &group, &[]);
            ctx.render_pass.draw(0..4, 0..1);
        }
    }
}

#[cfg(all(
    test,
    feature = "headless",
    not(any(target_family = "wasm", target_os = "android"))
))]
mod tests {
    use super::*;
    use tessera_components::{
        ComponentsPackage, boxed::boxed, md3::theme::material_theme, modifier::ModifierExt as _,
        row::row,
    };
    use tessera_ui::{EntryPoint, headless::HeadlessConfig};

    const THEMES: [(Color, bool); 3] = [
        (Color::from_rgb_u8(62, 93, 154), false),
        (Color::from_rgb_u8(62, 93, 154), true),
        (Color::from_rgb_u8(48, 117, 74), false),
    ];

    #[tessera_ui::entry]
    fn avatar_test_entry() -> EntryPoint {
        EntryPoint::new(|| {
            light_scene(|| {
                row().children(|| {
                    for (seed, dark) in THEMES {
                        material_theme()
                            .theme(move || MaterialTheme::from_seed(seed, dark))
                            .child(|| {
                                let background = use_context::<MaterialTheme>()
                                    .unwrap()
                                    .get()
                                    .color_scheme
                                    .surface;
                                boxed()
                                    .alignment(tessera_components::alignment::Alignment::Center)
                                    .modifier(
                                        Modifier::new()
                                            .size(Dp(40.0), Dp(40.0))
                                            .background(background),
                                    )
                                    .children(agent_avatar);
                            });
                    }
                });
            });
        })
        .package(ComponentsPackage)
        .package(crate::res::i18n())
        .module(AmbientModule)
    }

    #[test]
    #[ignore = "requires a headless GPU adapter"]
    fn avatar_is_circular_animated_and_uses_theme_tones() {
        const WIDTH: usize = 60 * THEMES.len();
        let mut renderer = avatar_test_entry()
            .into_headless(HeadlessConfig {
                width: WIDTH as u32,
                height: 60,
                scale_factor: 1.5,
                ..Default::default()
            })
            .unwrap();

        renderer.render_frames(2);
        let initial = renderer.read_pixels().unwrap();
        let pixel = |data: &[u8], x, y| -> [u8; 3] {
            let offset = 4 * (y * WIDTH + x);
            data[offset..offset + 3].try_into().unwrap()
        };
        let encode = |c: f32| {
            let srgb = if c <= 0.003_130_8 {
                c * 12.92
            } else {
                1.055 * c.powf(1.0 / 2.4) - 0.055
            };
            (srgb * 255.0).round() as u8
        };
        for (i, (seed, dark)) in THEMES.into_iter().enumerate() {
            let x = i * 60;
            let background = pixel(&initial, x + 2, 2);
            assert_eq!(
                pixel(&initial, x + 9, 9),
                background,
                "avatar corner must be transparent"
            );
            let scheme = MaterialTheme::from_seed(seed, dark).color_scheme;
            let palette = [
                scheme.primary_container,
                scheme.secondary_container,
                scheme.primary,
            ]
            .map(|color| color.to_array().map(encode));
            let colors =
                [(18, 30), (30, 18), (42, 30), (30, 42)].map(|(dx, y)| pixel(&initial, x + dx, y));
            for color in colors {
                assert_ne!(color, background);
                for (channel, value) in color.into_iter().enumerate() {
                    let tones = palette.map(|tone| tone[channel]);
                    let min = tones.into_iter().min().unwrap().saturating_sub(1);
                    let max = tones.into_iter().max().unwrap().saturating_add(1);
                    assert!(
                        (min..=max).contains(&value),
                        "avatar escaped the theme palette: {color:?}"
                    );
                }
            }
            assert!(colors.iter().any(|c| c != &colors[0]), "missing gradient");
        }
        assert_ne!(pixel(&initial, 30, 30), pixel(&initial, 90, 30));
        assert_ne!(pixel(&initial, 30, 30), pixel(&initial, 150, 30));

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            renderer.render_frames(6);
            let next = renderer.read_pixels().unwrap();
            if [30, 90]
                .into_iter()
                .all(|x| pixel(&initial, x, 30) != pixel(&next, x, 30))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "shader did not animate"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
