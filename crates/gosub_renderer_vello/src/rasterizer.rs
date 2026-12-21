use gosub_fontmanager::ParleyFontSystem;
use gosub_interface::font_system::FontSystem;
use gosub_render_pipeline::common::geo::{Dimension, Rect as GeoRect};
use gosub_render_pipeline::common::media::MediaStore;
use gosub_render_pipeline::common::texture::TextureId;
use gosub_render_pipeline::common::TextureStore;
use gosub_render_pipeline::painter::commands::PaintCommand;
use gosub_render_pipeline::rasterizer::Rasterable;
use gosub_render_pipeline::render::backend::{tile_device_rect, TileAnchor};
use gosub_render_pipeline::tiler::Tile;

use crate::backend::WgpuResources;
use parking_lot::Mutex;
use std::sync::Arc;
use vello::kurbo::{Affine, Rect, Vec2};
use vello::peniko::{Color, Fill, Mix};
use vello::{AaConfig, RenderParams, Scene};

/// The transform a promoted layer's commands draw under. Mirrors `anchored_tile_pos`: normal layers
/// scroll, fixed layers ignore scroll, sticky layers get the clamped catch-up offset.
fn layer_affine(anchor: TileAnchor, sx: f64, sy: f64) -> Affine {
    match anchor {
        TileAnchor::Scroll => Affine::translate(Vec2::new(-sx, -sy)),
        TileAnchor::Fixed => Affine::IDENTITY,
        TileAnchor::Sticky(c) => {
            let (dx, dy) = c.offset(sx, sy);
            Affine::translate(Vec2::new(-sx + dx, -sy + dy))
        }
    }
}

mod brush;
mod rectangle;
mod svg;
mod text;

/// How far outside the surface (CSS px) a command's box may lie and still be painted.
const CULL_MARGIN: f64 = 64.0;

/// Shared by the per-tile rasterizer (once per tile, translated to the tile) and the GPU-scene path
/// (once for the whole viewport, translated by `−scroll`). `size` bounds text layout; commands carry
/// pre-shaped glyph runs, so no font system is needed. `device_scale` is the DPR the caller
/// scales the finished scene by: the scene stays in CSS pixels, but glyphs snap to device pixels.
pub(crate) fn paint_commands_to_scene(
    scene: &mut Scene,
    commands: &[PaintCommand],
    size: Dimension,
    affine: Affine,
    device_scale: f64,
    scroll: (f64, f64),
    media_store: &MediaStore,
) {
    let (sx, sy) = scroll;
    // Only what lands on the surface is encoded. On the GPU-scene path this is called with the
    // whole page's commands for every scroll frame, and Vello's cost follows what the scene holds,
    // not what it shows: a long article (11.5k commands) took ~430ms a frame unculled. The margin
    // covers what paints outside its box - glyph overhang, borders - with room to spare.
    let visible = Rect::new(0.0, 0.0, size.width, size.height).inflate(CULL_MARGIN, CULL_MARGIN);
    let on_surface = |r: GeoRect, cur: Affine| {
        let bbox = cur.transform_rect_bbox(Rect::new(r.x, r.y, r.x + r.width, r.y + r.height));
        bbox.overlaps(visible)
    };
    // Starts at the caller's affine and is swapped to a layer's anchor transform between
    // PushLayer/PopLayer. The tile path never emits those, so it paints under the initial affine.
    let mut cur = affine;
    // (transform to restore, whether we pushed an opacity group) for each open PushLayer.
    let mut stack: Vec<(Affine, bool)> = Vec::new();
    // The transform to restore for each open PushTransform.
    let mut transforms: Vec<Affine> = Vec::new();
    for command in commands {
        match command {
            PaintCommand::PushLayer { opacity, anchor } => {
                // Fade only when actually translucent (avoids a wasted offscreen group at α=1).
                let faded = *opacity < 1.0;
                if faded {
                    // Clip to the viewport so the group's backing buffer stays viewport-sized; the
                    // commands position themselves via `cur`, so the layer transform is identity.
                    let clip = Rect::new(0.0, 0.0, size.width, size.height);
                    scene.push_layer(Fill::NonZero, Mix::Normal, *opacity, Affine::IDENTITY, &clip);
                }
                stack.push((cur, faded));
                cur = layer_affine(*anchor, sx, sy);
            }
            PaintCommand::PopLayer => {
                if let Some((prev, faded)) = stack.pop() {
                    if faded {
                        scene.pop_layer();
                    }
                    cur = prev;
                }
            }
            PaintCommand::PushClip(rect) => {
                let clip = Rect::new(rect.x, rect.y, rect.x + rect.width, rect.y + rect.height);
                scene.push_clip_layer(Fill::NonZero, cur, &clip);
            }
            PaintCommand::PopClip => scene.pop_layer(),
            PaintCommand::PushTransform(m) => {
                transforms.push(cur);
                cur *= Affine::new([m.a, m.b, m.c, m.d, m.e, m.f]);
            }
            PaintCommand::PopTransform => {
                if let Some(prev) = transforms.pop() {
                    cur = prev;
                }
            }
            PaintCommand::Svg(command) if !on_surface(command.rect.rect(), cur) => {}
            PaintCommand::Rectangle(command) if !on_surface(command.ink_rect(), cur) => {}
            PaintCommand::Text(command) if !on_surface(command.ink_rect(), cur) => {}
            PaintCommand::Svg(command) => {
                svg::do_paint_svg(scene, command.media_id, &command.rect, cur, media_store);
            }
            PaintCommand::Rectangle(command) => {
                rectangle::do_paint_rectangle(scene, command, cur, media_store);
            }
            PaintCommand::Text(command) => {
                if let Err(e) = text::do_paint_text(scene, command, size, cur, device_scale, media_store) {
                    log::warn!("Failed to paint text: {:?}", e);
                }
            }
        }
    }
}

pub struct VelloRasterizer {
    resources: Arc<WgpuResources>,
    /// Exposed to the layouter via `Rasterable::font_system()` so layout measures with the
    /// configured instance. Painting no longer needs it - commands carry pre-shaped glyph runs.
    font_system: Arc<Mutex<dyn FontSystem>>,
}

impl VelloRasterizer {
    /// Create a rasterizer with its own Parley font system.
    pub fn new(resources: Arc<WgpuResources>) -> Self {
        Self::with_font_system(resources, Arc::new(Mutex::new(ParleyFontSystem::new())))
    }

    /// Create a rasterizer that shares an existing font system.
    pub fn with_font_system(resources: Arc<WgpuResources>, font_system: Arc<Mutex<dyn FontSystem>>) -> Self {
        Self { resources, font_system }
    }
}

/// The tile's scene transform, in two steps: page px to the tile's CSS space, then that to its
/// texture. Together they put CSS px `p` on device px `p * scale - origin`, the same mapping in
/// every tile, so what crosses a tile edge lines up with its other half. Glyphs snap on the first
/// step times `scale` ([`device_grid`](text::glyphs::device_grid)), which is then the texture's
/// own grid. Were the first step relative to the tile's CSS corner, which is not on a whole
/// device px at every scale, a glyph would snap a fraction of a pixel off it.
fn tile_transforms(origin_x: i64, origin_y: i64, scale: f64) -> (Affine, Affine) {
    let css = Affine::translate(Vec2::new(-origin_x as f64 / scale, -origin_y as f64 / scale));
    (css, Affine::scale(scale))
}

impl Rasterable for VelloRasterizer {
    /// Shared with the layouter so layout and render measure against the same instance.
    fn font_system(&self) -> Option<Arc<Mutex<dyn FontSystem>>> {
        Some(Arc::clone(&self.font_system))
    }

    fn rasterize(
        &self,
        tile: &Tile,
        scale: f64,
        texture_store: &mut TextureStore,
        media_store: &MediaStore,
    ) -> Option<TextureId> {
        // Tiles are rasterized at device pixels, as the CPU rasterizers do: the texture covers the
        // device pixels the tile is shown on at `scale`, each edge rounded on its own, so at a
        // scale that is not a whole number neighbouring tiles share their edges.
        let (origin_x, origin_y, width, height) =
            tile_device_rect(tile.rect.x, tile.rect.y, tile.rect.width, tile.rect.height, scale);
        let (width, height) = (width.max(1), height.max(1));

        let mut scene = Scene::new();

        let tile_size = Dimension::new(tile.rect.width, tile.rect.height);

        let (affine, to_device) = tile_transforms(origin_x, origin_y, scale);

        for element in &tile.elements {
            // The tile path applies opacity/anchor at composite, so per-element commands carry no
            // PushLayer/PopLayer - scroll is irrelevant here.
            paint_commands_to_scene(
                &mut scene,
                &element.paint_commands,
                tile_size,
                affine,
                scale,
                (0.0, 0.0),
                media_store,
            );
        }

        // Clipped to the texture, not to the tile's CSS edge, so an edge column is not left part
        // covered.
        let mut scaled = Scene::new();
        let clip = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
        scaled.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &clip);
        scaled.append(&scene, Some(to_device));
        scaled.pop_layer();
        let scene = scaled;

        let device: &vello::wgpu::Device = &self.resources.device;
        let queue: &vello::wgpu::Queue = &self.resources.queue;

        // The tile stays GPU-resident - no readback. The engine only ever sees the opaque id, which
        // it carries through the normal tile cache and hands back to `composite_tiles`.
        let texture = crate::gpu_tiles::create_tile_texture(device, width, height);

        let render_params = RenderParams {
            base_color: Color::new([0.0, 0.0, 0.0, 0.0]),
            width,
            height,
            antialiasing_method: AaConfig::Area,
        };

        if let Err(e) = self.resources.renderer.lock().render_to_texture(
            device,
            queue,
            &scene,
            &texture.create_view(&Default::default()),
            &render_params,
        ) {
            log::error!("Vello render_to_texture failed: {:?}", e);
            return None;
        }

        let gpu_tile = self.resources.store_tile(texture);

        let texture_id = texture_store.add_gpu(
            width as usize,
            height as usize,
            gpu_tile,
            gosub_render_pipeline::render::backend::PixelFormat::Rgba8,
        );

        Some(texture_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vello::kurbo::Point;

    /// At 1.1 the tiles at page x 0, 256 and 512 start at device px 0, 282 and 563. The grid the
    /// glyphs snap on is the tile's whole transform, and that puts page px `p` on `p * 1.1` less
    /// the tile's device origin, so a glyph snapped in one tile is on the same device px in the
    /// next.
    #[test]
    fn glyphs_snap_on_the_grid_the_tile_is_drawn_on() {
        let scale = 1.1;
        for page_x in [0.0, 256.0, 512.0] {
            let (origin_x, origin_y, _, _) = tile_device_rect(page_x, 256.0, 256.0, 256.0, scale);
            let (css, to_device) = tile_transforms(origin_x, origin_y, scale);
            let grid = text::glyphs::device_grid(css, scale);
            let drawn = to_device * css;
            for p in [255.5, 300.25, 511.9] {
                let at = Point::new(p, 300.0);
                let expected = Point::new(p * scale - origin_x as f64, 300.0 * scale - origin_y as f64);
                assert!((grid * at - expected).hypot() < 1e-9, "tile {page_x}, p {p}: grid");
                assert!((drawn * at - expected).hypot() < 1e-9, "tile {page_x}, p {p}: drawn");
            }
        }
    }
}
