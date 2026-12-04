use gosub_interface::font_system::FontSystem;
use gosub_render_pipeline::common::media::MediaStore;
use gosub_render_pipeline::common::texture::TextureId;
use gosub_render_pipeline::common::TextureStore;
use gosub_render_pipeline::layering::layer::LayerId;
use gosub_render_pipeline::painter::commands::PaintCommand;
use gosub_render_pipeline::rasterizer::Rasterable;
use gosub_render_pipeline::render::DEVICE_PIXEL_RATIO;
use gosub_render_pipeline::tiler::Tile;
use parking_lot::Mutex;
use skia_safe::{Matrix, Rect};
use std::sync::Arc;

mod rectangle;
mod svg;
mod text;

/// Every paint command of the tile's elements, on a canvas already in page coordinates.
fn paint_tile(canvas: &skia_safe::Canvas, tile: &Tile, media_store: &MediaStore, dpr: i32, dpi_scale_factor: f32) {
    for element in &tile.elements {
        for command in &element.paint_commands {
            match command {
                // The tile path applies layer opacity/anchor at composite, so these scene-only
                // group markers never appear here - ignore them.
                PaintCommand::PushLayer { .. } | PaintCommand::PopLayer => {}
                PaintCommand::PushClip(rect) => {
                    canvas.save();
                    canvas.clip_rect(
                        Rect::from_xywh(rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32),
                        None,
                        Some(true),
                    );
                }
                PaintCommand::PopClip => {
                    canvas.restore();
                }
                PaintCommand::PushTransform(m) => {
                    canvas.save();
                    canvas.concat(&Matrix::new_all(
                        m.a as f32, m.c as f32, m.e as f32, m.b as f32, m.d as f32, m.f as f32, 0.0, 0.0, 1.0,
                    ));
                }
                PaintCommand::PopTransform => {
                    canvas.restore();
                }
                PaintCommand::Rectangle(command) => {
                    rectangle::do_paint_rectangle(canvas, tile, command, media_store);
                }
                PaintCommand::Text(command) => {
                    let _ = text::do_paint_text(canvas, command, dpi_scale_factor);
                }
                PaintCommand::Svg(command) => {
                    svg::do_paint_svg(canvas, tile, command.media_id, &command.rect, media_store, dpr);
                }
            }
        }
    }
}

pub struct SkiaRasterizer {
    dpi_scale_factor: f32,
    /// Exposed to the layouter so it measures with the configured instance. Not used for drawing:
    /// Skia draws text through `skia_safe`'s own text layout.
    font_system: Option<Arc<Mutex<dyn FontSystem>>>,
}

impl SkiaRasterizer {
    pub fn new(dpi_scale_factor: f32) -> Self {
        Self {
            dpi_scale_factor,
            font_system: None,
        }
    }

    /// Create a rasterizer that shares the engine's font system (used for measurement).
    pub fn with_font_system(dpi_scale_factor: f32, font_system: Arc<Mutex<dyn FontSystem>>) -> Self {
        Self {
            dpi_scale_factor,
            font_system: Some(font_system),
        }
    }
}

impl Rasterable for SkiaRasterizer {
    fn font_system(&self) -> Option<Arc<Mutex<dyn FontSystem>>> {
        self.font_system.clone()
    }

    fn rasterize(&self, tile: &Tile, texture_store: &mut TextureStore, media_store: &MediaStore) -> Option<TextureId> {
        // Rasterize at physical resolution (CSS px × DPR) so text/edges are crisp on HiDPI. The
        // compositor places these physical-sized tiles at physical positions (mirrors Cairo); at
        // DPR=1 this is a no-op.
        let dpr = DEVICE_PIXEL_RATIO.load(std::sync::atomic::Ordering::Relaxed).max(1);
        let width = tile.rect.width as u32 * dpr;
        let height = tile.rect.height as u32 * dpr;

        if tile.layer_id != LayerId::new(0) && tile.elements.is_empty() {
            return None;
        }

        // Tag the surface sRGB so Skia blends anti-aliased text (and gradients) gamma-correctly, in
        // linear light, the way browsers do. Without a colour space Skia blends in gamma-encoded
        // space, which fattens glyph edges and makes text look heavier than Firefox.
        let info = skia_safe::ImageInfo::new(
            skia_safe::ISize::new(width as i32, height as i32),
            skia_safe::ColorType::BGRA8888,
            skia_safe::AlphaType::Premul,
            Some(skia_safe::ColorSpace::new_srgb()),
        );
        let Some(mut surface) = skia_safe::surfaces::raster(&info, None, None) else {
            log::error!("Failed to create Skia surface for tile rasterization");
            return None;
        };

        let canvas = surface.canvas();

        if tile.layer_id == LayerId::new(0) {
            if let Some(bgcolor) = tile.bgcolor {
                canvas.clear(skia_safe::Color4f::new(bgcolor.0, bgcolor.1, bgcolor.2, bgcolor.3));
            } else {
                canvas.clear(skia_safe::Color4f::new(1.0, 1.0, 1.0, 1.0));
            }
        }

        // Draw in CSS coordinates scaled up to physical pixels, so commands stay DPR-agnostic.
        canvas.scale((dpr as f32, dpr as f32));
        canvas.clip_rect(
            Rect::new(0.0, 0.0, tile.rect.width as f32, tile.rect.height as f32),
            None,
            None,
        );
        canvas.translate((-tile.rect.x as f32, -tile.rect.y as f32));

        paint_tile(canvas, tile, media_store, dpr as i32, self.dpi_scale_factor);

        let Some(peek) = canvas.peek_pixels() else {
            log::error!("Failed to peek pixels from Skia canvas");
            return None;
        };
        let Some(bytes) = peek.bytes() else {
            log::error!("Failed to get bytes from Skia pixel info");
            return None;
        };
        let pixels = bytes.to_vec();

        let texture_id = texture_store.add(
            width as usize,
            height as usize,
            pixels,
            gosub_render_pipeline::render::backend::PixelFormat::PreMulArgb32,
        );

        Some(texture_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gosub_interface::affine::Affine;
    use gosub_render_pipeline::common::geo::{Coordinate, Rect as GeoRect};
    use gosub_render_pipeline::layouter::LayoutElementId;
    use gosub_render_pipeline::painter::commands::brush::Brush;
    use gosub_render_pipeline::painter::commands::color::Color;
    use gosub_render_pipeline::painter::commands::rectangle::Rectangle;
    use gosub_render_pipeline::tiler::{TileId, TileState, TiledLayoutElement};

    /// The top half of a bar, 80x10 above the point (150, 50), turned a quarter clockwise about
    /// that point on the tile at page (100, 0), 100x100: it stands right of x 150, not left of it,
    /// which pins the order Skia takes the matrix in.
    #[test]
    fn a_transform_turns_what_it_wraps() {
        let rect = GeoRect::new(100.0, 0.0, 100.0, 100.0);
        let turn = Affine::translate(150.0, 50.0)
            .then(Affine::rotate(90.0))
            .then(Affine::translate(-150.0, -50.0));
        let tile = Tile {
            id: TileId::new(0),
            layer_id: LayerId::new(1),
            elements: vec![TiledLayoutElement {
                id: LayoutElementId::new(1),
                rect,
                position: Coordinate::new(0.0, 0.0),
                paint_commands: vec![
                    PaintCommand::PushTransform(turn),
                    PaintCommand::Rectangle(
                        Rectangle::new(GeoRect::new(110.0, 40.0, 80.0, 10.0)).with_background(Brush::solid(Color::RED)),
                    ),
                    PaintCommand::PopTransform,
                ],
            }],
            texture_id: None,
            state: TileState::Dirty,
            rect,
            bgcolor: None,
        };
        let Some(mut surface) = skia_safe::surfaces::raster_n32_premul((100, 100)) else {
            panic!("surface");
        };
        let canvas = surface.canvas();
        canvas.clear(skia_safe::Color::TRANSPARENT);
        canvas.translate((-100.0, 0.0));
        paint_tile(canvas, &tile, &MediaStore::new(), 1, 1.0);
        let Some(pixmap) = surface.peek_pixels() else {
            panic!("pixels");
        };
        let alpha = |x: i32, y: i32| pixmap.get_color((x, y)).a();
        assert_eq!(alpha(55, 15), 255, "turned into the column x 150..160");
        assert_eq!(alpha(55, 85), 255);
        assert_eq!(alpha(45, 50), 0, "not the column left of the point");
        assert_eq!(alpha(20, 45), 0, "gone from where it was laid out");
    }
}
