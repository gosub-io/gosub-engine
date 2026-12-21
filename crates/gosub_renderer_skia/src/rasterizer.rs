use gosub_interface::font_system::FontSystem;
use gosub_render_pipeline::common::media::MediaStore;
use gosub_render_pipeline::common::texture::TextureId;
use gosub_render_pipeline::common::TextureStore;
use gosub_render_pipeline::layering::layer::LayerId;
use gosub_render_pipeline::painter::commands::PaintCommand;
use gosub_render_pipeline::rasterizer::Rasterable;
use gosub_render_pipeline::render::backend::tile_device_rect;
use gosub_render_pipeline::tiler::Tile;
use parking_lot::Mutex;
use skia_safe::{Matrix, Rect};
use std::sync::Arc;

mod rectangle;
mod svg;
mod text;

/// Every paint command of the tile's elements, on a canvas already in page coordinates.
fn paint_tile(canvas: &skia_safe::Canvas, tile: &Tile, media_store: &MediaStore, scale: f64, dpi_scale_factor: f32) {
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
                    svg::do_paint_svg(canvas, tile, command.media_id, &command.rect, media_store, scale);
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

    fn rasterize(
        &self,
        tile: &Tile,
        scale: f64,
        texture_store: &mut TextureStore,
        media_store: &MediaStore,
    ) -> Option<TextureId> {
        // Rasterize at the size the tile is shown, `scale` device px per CSS px, so text and edges
        // are drawn at their real size rather than drawn larger and shrunk by the host.
        let (origin_x, origin_y, width, height) =
            tile_device_rect(tile.rect.x, tile.rect.y, tile.rect.width, tile.rect.height, scale);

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

        // Draw in page coordinates: CSS px `p` lands on device px `p * scale - origin`, the same
        // mapping in every tile, so what crosses a tile edge lines up with its other half.
        canvas.clip_rect(Rect::new(0.0, 0.0, width as f32, height as f32), None, None);
        canvas.translate((-origin_x as f32, -origin_y as f32));
        canvas.scale((scale as f32, scale as f32));

        paint_tile(canvas, tile, media_store, scale, self.dpi_scale_factor);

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
        paint_tile(canvas, &tile, &MediaStore::new(), 1.0, 1.0);
        let Some(pixmap) = surface.peek_pixels() else {
            panic!("pixels");
        };
        let alpha = |x: i32, y: i32| pixmap.get_color((x, y)).a();
        assert_eq!(alpha(55, 15), 255, "turned into the column x 150..160");
        assert_eq!(alpha(55, 85), 255);
        assert_eq!(alpha(45, 50), 0, "not the column left of the point");
        assert_eq!(alpha(20, 45), 0, "gone from where it was laid out");
    }

    /// "Hello", 24px sans-serif, black, laid out at page (220, 10): across the edge between the
    /// tiles at page x 0 and 256.
    fn hello() -> gosub_render_pipeline::painter::commands::text::Text {
        use gosub_fontmanager::SkiaFontSystem;
        use gosub_interface::font_system::{FontSystem, TextStyle};
        use gosub_render_pipeline::common::font::{FontAlignment, FontInfo};
        use gosub_render_pipeline::painter::commands::text::Text;
        let font_info = FontInfo {
            family: "sans-serif".to_string(),
            size: 24.0,
            weight: 400,
            width: 100,
            slant: 0,
            line_height: Some(28.0),
            letter_spacing: 0.0,
            alignment: FontAlignment::Start,
            underline: false,
            line_through: false,
            word_break: gosub_interface::style::WordBreak::Normal,
            overflow_wrap: gosub_interface::style::OverflowWrap::Normal,
        };
        let mut style = TextStyle::new("sans-serif", 24.0);
        style.line_height = Some(28.0);
        style.max_width = Some(180.0);
        let shaped = std::sync::Arc::new(SkiaFontSystem.shape("Hello", &style));
        Text::new(
            GeoRect::new(220.0, 10.0, 180.0, 40.0),
            "Hello",
            &font_info,
            Brush::Solid(Color::BLACK),
            180.0,
            shaped,
        )
    }

    /// Text drawn by two tiles at 1.1 is the text drawn on the page at 1.1 in one go: the glyphs
    /// sit at the same sub-pixel positions, and the tile edge at device px 282 leaves no trace.
    #[test]
    fn text_across_tiles_at_a_fractional_scale_is_the_text_drawn_in_one_go() {
        let scale = 1.1;
        let (page_w, page_h) = (563usize, 282usize);
        let mut tiled = vec![[0u8; 4]; page_w * page_h];
        let mut left = 0;
        for x in [0.0, 256.0] {
            let rect = GeoRect::new(x, 0.0, 256.0, 256.0);
            let tile = Tile {
                id: TileId::new(0),
                layer_id: LayerId::new(1),
                elements: vec![TiledLayoutElement {
                    id: LayoutElementId::new(1),
                    rect,
                    position: Coordinate::new(0.0, 0.0),
                    paint_commands: vec![PaintCommand::Text(hello())],
                }],
                texture_id: None,
                state: TileState::Dirty,
                rect,
                bgcolor: None,
            };
            let mut store = TextureStore::new();
            let id = SkiaRasterizer::new(1.0)
                .rasterize(&tile, scale, &mut store, &MediaStore::new())
                .expect("rasterized");
            let texture = store.get(id).expect("stored");
            let pixels = texture.cpu_data().expect("cpu pixels").as_chunks::<4>().0;
            for y in 0..texture.height {
                for x in 0..texture.width {
                    tiled[y * page_w + left + x] = pixels[y * texture.width + x];
                }
            }
            left += texture.width;
        }
        assert_eq!(left, page_w);

        let info = skia_safe::ImageInfo::new(
            (page_w as i32, page_h as i32),
            skia_safe::ColorType::BGRA8888,
            skia_safe::AlphaType::Premul,
            None,
        );
        let Some(mut surface) = skia_safe::surfaces::raster(&info, None, None) else {
            panic!("surface");
        };
        let canvas = surface.canvas();
        canvas.clear(skia_safe::Color::TRANSPARENT);
        canvas.scale((scale as f32, scale as f32));
        crate::rasterizer::text::glyphs::do_paint_text(canvas, &hello(), 1.0).expect("painted");
        let Some(pixmap) = surface.peek_pixels() else {
            panic!("pixels");
        };
        let direct = pixmap.bytes().expect("bytes").as_chunks::<4>().0;

        let inked = direct.iter().filter(|px| px[3] > 0).count();
        assert!(inked > 100, "the text was drawn: {inked} pixels");
        let worst = tiled
            .iter()
            .zip(direct)
            .map(|(a, b)| a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0))
            .max()
            .unwrap_or(0);
        assert!(worst <= 2, "tiled text differs from the direct render by up to {worst}");
    }

    /// A tile at page `(x, 0)`, 256 CSS px square, holding a red bar over page x 250..262,
    /// rasterized at `scale`: its width and height, and the alpha and red of each pixel.
    fn bar_tile(x: f64, scale: f64) -> (usize, usize, Vec<(u8, u8)>) {
        use gosub_render_pipeline::common::geo::Rect as R;
        let rect = R::new(x, 0.0, 256.0, 256.0);
        let tile = Tile {
            id: TileId::new(0),
            layer_id: LayerId::new(1),
            elements: vec![TiledLayoutElement {
                id: LayoutElementId::new(1),
                rect,
                position: Coordinate::new(0.0, 0.0),
                paint_commands: vec![PaintCommand::Rectangle(
                    Rectangle::new(R::new(250.0, 0.0, 12.0, 256.0)).with_background(Brush::solid(Color::RED)),
                )],
            }],
            texture_id: None,
            state: TileState::Dirty,
            rect,
            bgcolor: None,
        };
        let mut store = TextureStore::new();
        let id = SkiaRasterizer::new(1.0)
            .rasterize(&tile, scale, &mut store, &MediaStore::new())
            .expect("rasterized");
        let texture = store.get(id).expect("stored");
        let data = texture.cpu_data().expect("cpu pixels");
        // Premultiplied B, G, R, A in memory.
        let pixels = data.as_chunks::<4>().0.iter().map(|px| (px[3], px[2])).collect();
        (texture.width, texture.height, pixels)
    }

    /// A tile is drawn at the size it is shown at, which need not be a whole number of times its
    /// CSS size; its device edges are rounded each on its own.
    #[test]
    fn a_tile_is_rasterized_at_its_scale() {
        for (x, scale, size) in [
            (256.0, 1.0, (256, 256)),
            (256.0, 2.0, (512, 512)),
            (256.0, 1.5, (384, 384)),
            (0.0, 1.1, (282, 282)),
            (256.0, 1.1, (281, 282)),
            (256.0, 0.5, (128, 128)),
        ] {
            let (w, h, _) = bar_tile(x, scale);
            assert_eq!((w, h), size, "tile at {x}, scale {scale}");
        }
    }

    /// At 1.1 the bar over page x 250..262 covers device px 275..288.2. The tile at 0 ends at
    /// device px 282 and the next starts there: the bar runs through the edge with no seam and
    /// ends a fifth into column 288.
    #[test]
    fn a_bar_crosses_a_tile_edge_at_a_fractional_scale() {
        let (w0, _, first) = bar_tile(0.0, 1.1);
        let (w1, _, second) = bar_tile(256.0, 1.1);
        let row = 100;
        let at = |pixels: &[(u8, u8)], w: usize, col: usize| pixels[row * w + col];
        assert_eq!(at(&first, w0, 274).0, 0, "left of the bar");
        assert_eq!(at(&first, w0, 275), (255, 255), "the bar's first column");
        assert_eq!(at(&first, w0, w0 - 1), (255, 255), "the first tile's last column");
        assert_eq!(at(&second, w1, 0), (255, 255), "the next tile's first column");
        assert_eq!(at(&second, w1, 5), (255, 255), "device column 287");
        let edge = at(&second, w1, 6).0;
        assert!(edge > 20 && edge < 90, "device column 288 is a fifth covered: {edge}");
        assert_eq!(at(&second, w1, 7).0, 0, "right of the bar");
    }
}
