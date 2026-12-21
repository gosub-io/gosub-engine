//! Shared GPU tile compositor for wgpu-based backends.
//!
//! Blits GPU-resident tiles into the surface; the engine owns all tiling, rasterization and caching.
//! Nothing here is Vello-specific (it needs only a wgpu device and tile texture views), so it can
//! move to a shared gpu-support crate and serve any wgpu backend.
//!
//! `copy_texture_to_texture` would be simpler than this blit pass, but the host-created surface has
//! only `RENDER_ATTACHMENT` (not `COPY_DST`) - and a render pass gives premultiplied-alpha blending
//! for free.

use gosub_render_pipeline::render::backend::{CompositeView, TileAnchor};
use vello::wgpu;

/// A placed, GPU-resident tile to composite: a texture view plus its page-space rectangle.
pub struct PlacedTileTex<'a> {
    pub view: &'a wgpu::TextureView,
    /// Position on the page, in CSS pixels.
    pub page_x: f32,
    pub page_y: f32,
    /// Size on the page, in CSS pixels; the texture is stretched over it, whatever its own size.
    pub width: f32,
    pub height: f32,
    /// Group opacity (1.0 = opaque) of the tile's layer; the blit shader fades the tile by it.
    pub opacity: f32,
    /// How the tile responds to scroll (normal flow vs. `position: fixed`).
    pub anchor: TileAnchor,
}

/// Per-tile blit uniform: destination rect plus target dimensions, so the vertex shader can map to
/// clip space. 32 bytes, std140-friendly.
struct BlitUniform {
    dst: [f32; 4],      // x, y, w, h  (target pixels)
    viewport: [f32; 2], // target width, height
    opacity: f32,       // group opacity for the tile's layer
}

impl BlitUniform {
    fn to_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        let floats = [
            self.dst[0],
            self.dst[1],
            self.dst[2],
            self.dst[3],
            self.viewport[0],
            self.viewport[1],
            self.opacity,
            0.0,
        ];
        for (i, f) in floats.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&f.to_le_bytes());
        }
        out
    }
}

struct BlitPipeline {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    target_format: wgpu::TextureFormat,
}

const BLIT_WGSL: &str = r#"
struct Uniforms {
    dst: vec4<f32>,
    viewport: vec2<f32>,
    opacity: f32,
    pad: f32,
};
@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) vid: u32) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0), vec2<f32>(1.0, 0.0), vec2<f32>(1.0, 1.0),
    );
    let c = corners[vid];
    let px = u.dst.xy + c * u.dst.zw;
    let ndc = vec2<f32>(px.x / u.viewport.x * 2.0 - 1.0, 1.0 - px.y / u.viewport.y * 2.0);
    var out: VsOut;
    out.pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = c;
    return out;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    // Vello stores a tile with straight alpha (its fine shader divides the colour by alpha
    // before the store), so premultiply for the blend. Scaling all four channels by opacity then
    // keeps it premultiplied and fades the whole layer as a group.
    let c = textureSample(tex, samp, in.uv);
    return vec4<f32>(c.rgb * c.a, c.a) * u.opacity;
}
"#;

impl BlitPipeline {
    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("gpu-tiles-blit-shader"),
            source: wgpu::ShaderSource::Wgsl(BLIT_WGSL.into()),
        });

        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("gpu-tiles-blit-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    // Both stages read it: vertex uses dst/viewport, fragment uses `opacity`.
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("gpu-tiles-blit-pl"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });

        // Premultiplied-alpha "source over": the fragment shader premultiplies the tiles, which are
        // rendered over a transparent background, so they composite correctly over the
        // white-cleared surface.
        let blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
        };

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("gpu-tiles-blit-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(blend),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        // Linear, for a pinch zoom draws tiles larger or smaller than they were rasterized. A tile
        // drawn at the view's scale is placed at its texture's size (`CompositeView::tile_rect`),
        // so every target pixel samples a texel centre and linear filtering changes nothing.
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("gpu-tiles-blit-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Self {
            pipeline,
            layout,
            sampler,
            target_format,
        }
    }
}

/// Clears the target and blits the visible GPU tiles into it. The only state is the lazily-built
/// blit pipeline, rebuilt when the target format changes.
#[derive(Default)]
pub struct GpuTileCompositor {
    blit: Option<BlitPipeline>,
}

impl GpuTileCompositor {
    /// Clear `target_view` to white and composite every tile in `tiles` where `view` puts it.
    ///
    /// Positions and sizes are CSS pixels, and each texture is drawn over its tile's size whatever
    /// scale it was rasterized at. Each tile's edges land on whole target pixels, rounded the way
    /// the CPU compositor rounds, so both backends put a tile in the same place for the same
    /// scroll, and a tile drawn at the view's scale is drawn 1:1.
    #[allow(clippy::too_many_arguments)]
    pub fn composite(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target_view: &wgpu::TextureView,
        target_format: wgpu::TextureFormat,
        target_w: u32,
        target_h: u32,
        view: &CompositeView,
        tiles: &[PlacedTileTex<'_>],
    ) {
        if self.blit.as_ref().map(|b| b.target_format) != Some(target_format) {
            self.blit = Some(BlitPipeline::new(device, target_format));
        }
        let Some(blit) = self.blit.as_ref() else {
            return;
        };

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("gpu-tiles-composite"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("gpu-tiles-composite-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&blit.pipeline);

            // Transient per-tile uniform buffers + bind groups, kept alive until the pass ends.
            let mut keep_alive: Vec<(wgpu::Buffer, wgpu::BindGroup)> = Vec::with_capacity(tiles.len());
            for tile in tiles {
                // Placed as the CPU compositor places it, fixed and sticky tiles included.
                let uniform = BlitUniform {
                    dst: view.tile_rect(
                        f64::from(tile.page_x),
                        f64::from(tile.page_y),
                        f64::from(tile.width),
                        f64::from(tile.height),
                        tile.anchor,
                    ),
                    viewport: [target_w as f32, target_h as f32],
                    opacity: tile.opacity,
                };
                let ubuf = device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("gpu-tiles-uniform"),
                    size: 32,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                queue.write_buffer(&ubuf, 0, &uniform.to_bytes());

                let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("gpu-tiles-bg"),
                    layout: &blit.layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: ubuf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(tile.view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::Sampler(&blit.sampler),
                        },
                    ],
                });
                let idx = keep_alive.len();
                keep_alive.push((ubuf, bind_group));
                pass.set_bind_group(0, &keep_alive[idx].1, &[]);
                pass.draw(0..6, 0..1);
            }
        }
        queue.submit(std::iter::once(encoder.finish()));
    }
}

/// Create an offscreen texture for a single rasterized tile, usable both as a Vello render target
/// and as a sampled source in the blit compositor.
pub(crate) fn create_tile_texture(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("gpu-tile"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        // RENDER_ATTACHMENT + STORAGE_BINDING: Vello renders into it.
        // TEXTURE_BINDING: the blit pass samples it.
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use parking_lot::Mutex;
    use vello::kurbo::{Affine, Rect};
    use vello::peniko::{Color, Fill};
    use vello::{AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene};

    /// Two page tiles rasterized by the Vello rasterizer at 1.1 and composited at 1.1, with a
    /// black bar over page x 250..262 (device px 275..288.2): it runs through the tile edge at
    /// device px 282 with no light column, the tiles neither overlapping nor leaving a gap.
    /// Skips if no wgpu adapter is available.
    #[test]
    fn tiles_at_a_fractional_scale_meet_without_a_seam() {
        use gosub_render_pipeline::common::geo::{Coordinate, Rect as GeoRect};
        use gosub_render_pipeline::common::media::MediaStore;
        use gosub_render_pipeline::common::TextureStore;
        use gosub_render_pipeline::layering::layer::LayerId;
        use gosub_render_pipeline::layouter::LayoutElementId;
        use gosub_render_pipeline::painter::commands::brush::Brush;
        use gosub_render_pipeline::painter::commands::color::Color as PaintColor;
        use gosub_render_pipeline::painter::commands::rectangle::Rectangle;
        use gosub_render_pipeline::painter::commands::PaintCommand;
        use gosub_render_pipeline::rasterizer::Rasterable;
        use gosub_render_pipeline::tiler::{Tile, TileId, TileState, TiledLayoutElement};

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: None,
            power_preference: wgpu::PowerPreference::default(),
            force_fallback_adapter: false,
        })) else {
            eprintln!("no wgpu adapter - skipping tiles_at_a_fractional_scale_meet_without_a_seam");
            return;
        };
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).expect("device");
        let renderer = Renderer::new(
            &device,
            RendererOptions {
                antialiasing_support: AaSupport::area_only(),
                ..Default::default()
            },
        )
        .expect("renderer");
        let resources = std::sync::Arc::new(crate::backend::WgpuResources {
            device: std::sync::Arc::new(device),
            queue: std::sync::Arc::new(queue),
            renderer: Mutex::new(renderer),
            tile_textures: Mutex::new(std::collections::HashMap::new()),
            next_tile_id: std::sync::atomic::AtomicU64::new(1),
        });
        let rasterizer = crate::rasterizer::VelloRasterizer::new(std::sync::Arc::clone(&resources));

        let scale = 1.1;
        let mut store = TextureStore::new();
        let ids: Vec<u64> = [0.0, 256.0]
            .into_iter()
            .map(|x| {
                let rect = GeoRect::new(x, 0.0, 256.0, 256.0);
                let tile = Tile {
                    id: TileId::new(0),
                    layer_id: LayerId::new(1),
                    elements: vec![TiledLayoutElement {
                        id: LayoutElementId::new(1),
                        rect,
                        position: Coordinate::new(0.0, 0.0),
                        paint_commands: vec![PaintCommand::Rectangle(
                            Rectangle::new(GeoRect::new(250.0, 0.0, 12.0, 256.0))
                                .with_background(Brush::solid(PaintColor::BLACK)),
                        )],
                    }],
                    texture_id: None,
                    state: TileState::Dirty,
                    rect,
                    bgcolor: None,
                };
                let id = rasterizer
                    .rasterize(&tile, scale, &mut store, &MediaStore::new())
                    .expect("rasterized");
                let texture = store.get(id).expect("stored");
                texture.gpu_id().expect("a gpu tile")
            })
            .collect();
        let views: Vec<wgpu::TextureView> = ids
            .iter()
            .map(|&id| resources.tile_view(id).expect("resident"))
            .collect();
        let tiles: Vec<PlacedTileTex<'_>> = views
            .iter()
            .zip([0.0, 256.0])
            .map(|(view, page_x)| PlacedTileTex {
                view,
                page_x,
                page_y: 0.0,
                width: 256.0,
                height: 256.0,
                opacity: 1.0,
                anchor: TileAnchor::Scroll,
            })
            .collect();

        let (tw, th) = (563u32, 282u32);
        let target = resources.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("seam-target"),
            size: wgpu::Extent3d {
                width: tw,
                height: th,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let target_view = target.create_view(&Default::default());
        let mut compositor = GpuTileCompositor::default();
        compositor.composite(
            &resources.device,
            &resources.queue,
            &target_view,
            wgpu::TextureFormat::Rgba8Unorm,
            tw,
            th,
            &CompositeView::unzoomed((512, 256), (0.0, 0.0), scale),
            &tiles,
        );
        let pixels = read_back(&resources.device, &resources.queue, &target, tw, th);
        let red = |x: u32| pixels[((100 * tw + x) * 4) as usize];
        assert!(red(274) > 200, "left of the bar: {}", red(274));
        for x in 275..288 {
            assert!(red(x) < 40, "device column {x} of the bar shows light: {}", red(x));
        }
        assert!(red(289) > 200, "right of the bar: {}", red(289));
    }

    /// Composites two solid-color tiles side by side and reads back to check placement.
    /// Skips if no wgpu adapter is available.
    #[test]
    fn gpu_tile_compositor_smoke() {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: None,
            power_preference: wgpu::PowerPreference::default(),
            force_fallback_adapter: false,
        })) else {
            eprintln!("no wgpu adapter — skipping gpu_tile_compositor_smoke");
            return;
        };
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).expect("device");
        let renderer = Mutex::new(
            Renderer::new(
                &device,
                RendererOptions {
                    antialiasing_support: AaSupport::all(),
                    ..Default::default()
                },
            )
            .expect("renderer"),
        );

        let make_tile = |color: Color| -> wgpu::Texture {
            let mut scene = Scene::new();
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                color,
                None,
                &Rect::new(0.0, 0.0, 256.0, 256.0),
            );
            let tex = create_tile_texture(&device, 256, 256);
            let view = tex.create_view(&Default::default());
            renderer
                .lock()
                .render_to_texture(
                    &device,
                    &queue,
                    &scene,
                    &view,
                    &RenderParams {
                        base_color: Color::TRANSPARENT,
                        width: 256,
                        height: 256,
                        antialiasing_method: AaConfig::Area,
                    },
                )
                .expect("render tile");
            tex
        };

        let red = make_tile(Color::new([0.9, 0.1, 0.1, 1.0]));
        let blue = make_tile(Color::new([0.1, 0.1, 0.9, 1.0]));
        let red_view = red.create_view(&Default::default());
        let blue_view = blue.create_view(&Default::default());

        let (tw, th) = (512u32, 256u32);
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("smoke-target"),
            size: wgpu::Extent3d {
                width: tw,
                height: th,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let target_view = target.create_view(&Default::default());

        let tiles = [
            PlacedTileTex {
                view: &red_view,
                page_x: 0.0,
                page_y: 0.0,
                width: 256.0,
                height: 256.0,
                opacity: 1.0,
                anchor: TileAnchor::Scroll,
            },
            PlacedTileTex {
                view: &blue_view,
                page_x: 256.0,
                page_y: 0.0,
                width: 256.0,
                height: 256.0,
                opacity: 1.0,
                anchor: TileAnchor::Scroll,
            },
        ];

        let mut compositor = GpuTileCompositor::default();
        compositor.composite(
            &device,
            &queue,
            &target_view,
            wgpu::TextureFormat::Rgba8Unorm,
            tw,
            th,
            &CompositeView::unzoomed((tw, th), (0.0, 0.0), 1.0),
            &tiles,
        );

        let pixels = read_back(&device, &queue, &target, tw, th);
        let at = |x: u32, y: u32| -> (u8, u8, u8) {
            let o = ((y * tw + x) * 4) as usize;
            (pixels[o], pixels[o + 1], pixels[o + 2])
        };
        let (r0, g0, b0) = at(128, 128);
        let (r1, g1, b1) = at(384, 128);
        eprintln!("left=({r0},{g0},{b0}) right=({r1},{g1},{b1})");
        let _ = image::save_buffer(
            "/tmp/gpu_tile_compositor_smoke.png",
            &pixels,
            tw,
            th,
            image::ColorType::Rgba8,
        );

        assert!(r0 > 180 && b0 < 80, "left tile should be red, got ({r0},{g0},{b0})");
        assert!(b1 > 180 && r1 < 80, "right tile should be blue, got ({r1},{g1},{b1})");

        // At 2x the same 256px textures are 128 CSS px tiles: the blue one, at CSS x 128, must
        // start at physical pixel 256, not 128.
        let hidpi = [
            PlacedTileTex {
                width: 128.0,
                height: 128.0,
                ..tiles[0]
            },
            PlacedTileTex {
                page_x: 128.0,
                width: 128.0,
                height: 128.0,
                ..tiles[1]
            },
        ];
        compositor.composite(
            &device,
            &queue,
            &target_view,
            wgpu::TextureFormat::Rgba8Unorm,
            tw,
            th,
            &CompositeView::unzoomed((tw / 2, th / 2), (0.0, 0.0), 2.0),
            &hidpi,
        );
        let pixels = read_back(&device, &queue, &target, tw, th);
        let at = |x: u32, y: u32| -> (u8, u8, u8) {
            let o = ((y * tw + x) * 4) as usize;
            (pixels[o], pixels[o + 1], pixels[o + 2])
        };
        let (r0, _, b0) = at(255, 128);
        let (r1, _, b1) = at(256, 128);
        assert!(r0 > 180 && b0 < 80, "pixel 255 should be red, got r={r0} b={b0}");
        assert!(b1 > 180 && r1 < 80, "pixel 256 should be blue, got r={r1} b={b1}");

        // Tiles rasterized at different scales sit side by side: a zoom draws sharper tiles next to
        // ones it has not replaced yet. The blue texture holds 64 CSS px at 4x, so at 2x it ends
        // at physical pixel 384, whatever size its texture is.
        let mixed = [
            PlacedTileTex { ..hidpi[0] },
            PlacedTileTex {
                width: 64.0,
                height: 64.0,
                ..hidpi[1]
            },
        ];
        compositor.composite(
            &device,
            &queue,
            &target_view,
            wgpu::TextureFormat::Rgba8Unorm,
            tw,
            th,
            &CompositeView::unzoomed((tw / 2, th / 2), (0.0, 0.0), 2.0),
            &mixed,
        );
        let pixels = read_back(&device, &queue, &target, tw, th);
        let at = |x: u32, y: u32| -> (u8, u8, u8) {
            let o = ((y * tw + x) * 4) as usize;
            (pixels[o], pixels[o + 1], pixels[o + 2])
        };
        let (r0, _, b0) = at(383, 64);
        let (r1, g1, b1) = at(384, 64);
        assert!(b0 > 180 && r0 < 80, "pixel 383 should be blue, got r={r0} b={b0}");
        assert!(
            r1 > 200 && g1 > 200 && b1 > 200,
            "pixel 384 should be white, got ({r1},{g1},{b1})"
        );

        // Zoomed in by a fraction, and the visual viewport a fraction of a pixel into the page: the
        // two tiles still meet, with no white column between them, and fill the frame.
        let zoomed = CompositeView {
            scroll: (0.0, 0.0),
            origin: (128.3, 0.0),
            size: (tw as f64 / 1.37, th as f64 / 1.37),
            scale: 1.37,
        };
        compositor.composite(
            &device,
            &queue,
            &target_view,
            wgpu::TextureFormat::Rgba8Unorm,
            tw,
            th,
            &zoomed,
            &tiles,
        );
        let pixels = read_back(&device, &queue, &target, tw, th);
        let white_columns = (0..tw)
            .filter(|&x| {
                let o = ((128 * tw + x) * 4) as usize;
                pixels[o] > 200 && pixels[o + 1] > 200 && pixels[o + 2] > 200
            })
            .count();
        assert_eq!(white_columns, 0, "a zoomed composite left white columns");

        // A see-through tile: 50% grey at half alpha over the white surface is 75% grey. Blended
        // as if it were premultiplied, Vello's straight-alpha output comes out white instead.
        let veil = make_tile(Color::new([0.5, 0.5, 0.5, 0.5]));
        let veil_view = veil.create_view(&Default::default());
        let veiled = [PlacedTileTex {
            view: &veil_view,
            ..tiles[0]
        }];
        compositor.composite(
            &device,
            &queue,
            &target_view,
            wgpu::TextureFormat::Rgba8Unorm,
            tw,
            th,
            &CompositeView::unzoomed((tw, th), (0.0, 0.0), 1.0),
            &veiled,
        );
        let pixels = read_back(&device, &queue, &target, tw, th);
        let o = ((128 * tw + 128) * 4) as usize;
        let grey = pixels[o];
        assert!(
            (185..=197).contains(&grey),
            "half-transparent grey over white should be ~191, got {grey}"
        );
    }

    pub(crate) fn read_back(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        tex: &wgpu::Texture,
        w: u32,
        h: u32,
    ) -> Vec<u8> {
        let unpadded = w * 4;
        let padded = (unpadded + 255) & !255;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("smoke-readback"),
            size: (padded * h) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        queue.submit(std::iter::once(encoder.finish()));
        let slice = buffer.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().unwrap();
        let mapped = slice.get_mapped_range();
        let mut out = Vec::with_capacity((unpadded * h) as usize);
        for row in 0..h {
            let start = (row * padded) as usize;
            out.extend_from_slice(&mapped[start..start + unpadded as usize]);
        }
        drop(mapped);
        buffer.unmap();
        out
    }
}
