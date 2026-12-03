use cairo;
use gosub_interface::font_system::FontSystem;
use gosub_render_pipeline::common::media::MediaStore;
use gosub_render_pipeline::common::texture::TextureId;
use gosub_render_pipeline::common::TextureStore;
use gosub_render_pipeline::painter::commands::PaintCommand;
use gosub_render_pipeline::rasterizer::Rasterable;
use gosub_render_pipeline::tiler::Tile;
use parking_lot::Mutex;
use std::sync::Arc;

mod brush;
mod rectangle;
mod shadow;
mod svg;
mod text;

use gosub_render_pipeline::render::DEVICE_PIXEL_RATIO;

pub struct CairoRasterizer {
    /// Exposed to the layouter so it measures with the configured instance. Painting doesn't
    /// need it - text commands carry their pre-shaped glyph runs.
    config_font_system: Option<Arc<Mutex<dyn FontSystem>>>,
}

impl Default for CairoRasterizer {
    fn default() -> Self {
        Self::new()
    }
}

impl CairoRasterizer {
    /// No shared engine font system; the layouter falls back to its own instance for measurement.
    pub fn new() -> Self {
        Self {
            config_font_system: None,
        }
    }

    /// Create a rasterizer that shares the engine's font system (used by the layouter for
    /// measurement).
    pub fn with_font_system(font_system: Arc<Mutex<dyn FontSystem>>) -> Self {
        Self {
            config_font_system: Some(font_system),
        }
    }
}

impl Rasterable for CairoRasterizer {
    fn font_system(&self) -> Option<Arc<Mutex<dyn FontSystem>>> {
        self.config_font_system.clone()
    }

    fn rasterize(&self, tile: &Tile, texture_store: &mut TextureStore, media_store: &MediaStore) -> Option<TextureId> {
        let dpr = DEVICE_PIXEL_RATIO.load(std::sync::atomic::Ordering::Relaxed) as i32;

        // Tile surface is created at physical pixel resolution (CSS pixels × DPR).
        let tile_w = tile.rect.width as i32 * dpr;
        let tile_h = tile.rect.height as i32 * dpr;

        let Ok(mut surface) = cairo::ImageSurface::create(cairo::Format::ARgb32, tile_w, tile_h) else {
            log::error!("Failed to create Cairo image surface");
            return None;
        };

        {
            let Ok(cr) = cairo::Context::new(&surface) else {
                log::error!("Failed to create Cairo context");
                return None;
            };
            // Scale the context so all CSS-pixel coordinates map to physical pixels.
            cr.scale(dpr as f64, dpr as f64);

            for element in &tile.elements {
                for command in &element.paint_commands {
                    match command {
                        // The tile path applies layer opacity/anchor at composite, so these
                        // scene-only group markers never appear here - ignore them.
                        PaintCommand::PushLayer { .. } | PaintCommand::PopLayer => {}
                        PaintCommand::PushClip(rect) => {
                            _ = cr.save();
                            // Only the part inside the tile: a clip edge on the tile border would
                            // anti-alias into a seam, and page-sized rects overflow Cairo's fixed point.
                            let r = gosub_render_pipeline::layering::clip::intersect(*rect, tile.rect);
                            if r != tile.rect {
                                // `clip()` takes the current path, and that is not part of the
                                // saved state: a path an earlier command left would widen the clip.
                                cr.new_path();
                                cr.rectangle(r.x - tile.rect.x, r.y - tile.rect.y, r.width, r.height);
                                cr.clip();
                            }
                        }
                        PaintCommand::PopClip => {
                            _ = cr.restore();
                        }
                        PaintCommand::Svg(command) => {
                            svg::do_paint_svg(&cr.clone(), tile, &command.rect, command.media_id, media_store, dpr);
                        }
                        PaintCommand::Rectangle(command) => {
                            rectangle::do_paint_rectangle(&cr.clone(), tile, command, media_store, f64::from(dpr));
                        }
                        PaintCommand::Text(command) => {
                            if let Err(e) = text::glyphs::do_paint_text(&cr, tile, command, media_store, f64::from(dpr))
                            {
                                log::warn!("Failed to paint text: {:?}", e);
                            }
                        }
                    }
                }
            }

            surface.flush();
        }

        let w = surface.width() as usize;
        let h = surface.height() as usize;

        let Ok(data) = surface.data() else {
            log::error!("Failed to get Cairo surface data");
            return None;
        };

        let texture_id = texture_store.add(
            w,
            h,
            data.to_vec(),
            gosub_render_pipeline::render::backend::PixelFormat::PreMulArgb32,
        );

        Some(texture_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gosub_render_pipeline::common::geo::{Coordinate, Rect};
    use gosub_render_pipeline::layering::layer::LayerId;
    use gosub_render_pipeline::layouter::LayoutElementId;
    use gosub_render_pipeline::painter::commands::brush::Brush;
    use gosub_render_pipeline::painter::commands::color::Color;
    use gosub_render_pipeline::painter::commands::rectangle::Rectangle;
    use gosub_render_pipeline::tiler::{TileId, TileState, TiledLayoutElement};

    /// A clip is the rectangle it names, whatever path an earlier command left behind: a box
    /// without a border leaves its border path unstroked.
    #[test]
    fn a_clip_ignores_a_path_left_by_an_earlier_command() {
        let element = |id, paint_commands| TiledLayoutElement {
            id: LayoutElementId::new(id),
            rect: Rect::new(0.0, 0.0, 100.0, 100.0),
            position: Coordinate::new(0.0, 0.0),
            paint_commands,
        };
        let tile = Tile {
            id: TileId::new(0),
            layer_id: LayerId::new(0),
            elements: vec![
                element(
                    1,
                    vec![PaintCommand::rectangle(Rectangle::new(Rect::new(
                        50.0, 50.0, 50.0, 50.0,
                    )))],
                ),
                element(
                    2,
                    vec![
                        PaintCommand::PushClip(Rect::new(0.0, 0.0, 10.0, 10.0)),
                        PaintCommand::rectangle(
                            Rectangle::new(Rect::new(0.0, 0.0, 100.0, 100.0)).with_background(Brush::Solid(Color::RED)),
                        ),
                        PaintCommand::PopClip,
                    ],
                ),
            ],
            texture_id: None,
            state: TileState::Dirty,
            rect: Rect::new(0.0, 0.0, 100.0, 100.0),
            bgcolor: None,
        };
        let mut store = TextureStore::new();
        let id = CairoRasterizer::new()
            .rasterize(&tile, &mut store, &MediaStore::new())
            .expect("rasterized");
        let texture = store.get(id).expect("stored");
        let data = texture.cpu_data().expect("cpu pixels");
        // ARGB32 is B, G, R, A in memory.
        let alpha = |x: usize, y: usize| data[(y * texture.width + x) * 4 + 3];
        assert_eq!(alpha(5, 5), 255, "inside the clip");
        assert_eq!(alpha(75, 75), 0, "outside the clip, inside the earlier box");
    }
}
