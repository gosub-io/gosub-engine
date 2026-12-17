use cairo;
use gosub_interface::font_system::FontSystem;
use gosub_render_pipeline::common::geo::Rect;
use gosub_render_pipeline::common::media::MediaStore;
use gosub_render_pipeline::common::texture::TextureId;
use gosub_render_pipeline::common::TextureStore;
use gosub_render_pipeline::painter::commands::PaintCommand;
use gosub_render_pipeline::rasterizer::Rasterable;
use gosub_render_pipeline::render::backend::tile_device_rect;
use gosub_render_pipeline::tiler::Tile;
use parking_lot::Mutex;
use std::sync::Arc;

mod brush;
mod rectangle;
mod shadow;
mod svg;
mod text;

/// What still shows of the tile, in the page coordinates the commands draw in: the tile itself,
/// or under a transform the bounding box of the tile mapped back, inside any clip.
fn visible_area(cr: &cairo::Context, tile: &Tile) -> Rect {
    match cr.clip_extents() {
        Ok((x1, y1, x2, y2)) => Rect::new(x1 + tile.rect.x, y1 + tile.rect.y, x2 - x1, y2 - y1),
        Err(_) => tile.rect,
    }
}

/// Every paint command of the tile's elements, in page coordinates less the tile's origin, on a
/// context already scaled to device pixels at `scale`.
fn paint_tile(cr: &cairo::Context, tile: &Tile, media_store: &MediaStore, scale: f64) {
    for element in &tile.elements {
        for command in &element.paint_commands {
            match command {
                // The tile path applies layer opacity/anchor at composite, so these
                // scene-only group markers never appear here - ignore them.
                PaintCommand::PushLayer { .. } | PaintCommand::PopLayer => {}
                PaintCommand::PushClip(rect) => {
                    _ = cr.save();
                    // Only the part inside what still shows of the tile: a clip edge on the
                    // tile border would anti-alias into a seam, and page-sized rects
                    // overflow Cairo's fixed point.
                    let shown = visible_area(cr, tile);
                    let r = gosub_render_pipeline::layering::clip::intersect(*rect, shown);
                    if r != shown {
                        // `clip()` takes the current path, and that is not part of the saved
                        // state: a path an earlier command left would widen the clip.
                        cr.new_path();
                        cr.rectangle(r.x - tile.rect.x, r.y - tile.rect.y, r.width, r.height);
                        cr.clip();
                    }
                }
                PaintCommand::PopClip => {
                    _ = cr.restore();
                }
                PaintCommand::PushTransform(m) => {
                    _ = cr.save();
                    // A matrix without an inverse would leave the context in an error state that
                    // `restore` does not clear, and the rest of the tile would paint nothing. What
                    // it wraps is not shown.
                    if m.invert().is_none() {
                        cr.new_path();
                        cr.rectangle(0.0, 0.0, 0.0, 0.0);
                        cr.clip();
                        continue;
                    }
                    // The commands draw in page coordinates less the tile's origin.
                    cr.translate(-tile.rect.x, -tile.rect.y);
                    cr.transform(cairo::Matrix::new(m.a, m.b, m.c, m.d, m.e, m.f));
                    cr.translate(tile.rect.x, tile.rect.y);
                }
                PaintCommand::PopTransform => {
                    _ = cr.restore();
                }
                PaintCommand::Svg(command) => {
                    svg::do_paint_svg(&cr.clone(), tile, &command.rect, command.media_id, media_store, scale);
                }
                PaintCommand::Rectangle(command) => {
                    rectangle::do_paint_rectangle(&cr.clone(), tile, command, media_store);
                }
                PaintCommand::Text(command) => {
                    if let Err(e) = text::glyphs::do_paint_text(cr, tile, command, media_store, scale) {
                        log::warn!("Failed to paint text: {:?}", e);
                    }
                }
            }
        }
    }
}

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

    fn rasterize(
        &self,
        tile: &Tile,
        scale: f64,
        texture_store: &mut TextureStore,
        media_store: &MediaStore,
    ) -> Option<TextureId> {
        // The surface covers the device pixels the tile is shown on, at `scale` device px per
        // CSS px, so it is drawn at the size it is shown rather than drawn larger and shrunk.
        let (origin_x, origin_y, tile_w, tile_h) =
            tile_device_rect(tile.rect.x, tile.rect.y, tile.rect.width, tile.rect.height, scale);
        let (tile_w, tile_h) = (tile_w as i32, tile_h as i32);

        let Ok(mut surface) = cairo::ImageSurface::create(cairo::Format::ARgb32, tile_w, tile_h) else {
            log::error!("Failed to create Cairo image surface");
            return None;
        };

        {
            let Ok(cr) = cairo::Context::new(&surface) else {
                log::error!("Failed to create Cairo context");
                return None;
            };
            // CSS px relative to the tile land on device px `p * scale - origin`, with `p` in page
            // coordinates: the same mapping in every tile, so what crosses a tile edge lines up
            // with its other half. At a whole scale the offset is 0.
            cr.translate(
                tile.rect.x * scale - origin_x as f64,
                tile.rect.y * scale - origin_y as f64,
            );
            cr.scale(scale, scale);

            paint_tile(&cr, tile, media_store, scale);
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
    use gosub_interface::affine::Affine;
    use gosub_render_pipeline::common::geo::{Coordinate, Rect};
    use gosub_render_pipeline::layering::layer::LayerId;
    use gosub_render_pipeline::layouter::LayoutElementId;
    use gosub_render_pipeline::painter::commands::brush::Brush;
    use gosub_render_pipeline::painter::commands::color::Color;
    use gosub_render_pipeline::painter::commands::rectangle::{Radius, Rectangle};
    use gosub_render_pipeline::painter::commands::shadow::{RoundedRect, Shadow};
    use gosub_render_pipeline::tiler::{TileId, TileState, TiledLayoutElement};

    /// The tile at page (100, 0), 100x100, painted with `commands`: the alpha of each pixel.
    fn paint(commands: Vec<PaintCommand>) -> impl Fn(usize, usize) -> u8 {
        let rect = Rect::new(100.0, 0.0, 100.0, 100.0);
        let tile = Tile {
            id: TileId::new(0),
            layer_id: LayerId::new(0),
            elements: vec![TiledLayoutElement {
                id: LayoutElementId::new(1),
                rect,
                position: gosub_render_pipeline::common::geo::Coordinate::new(0.0, 0.0),
                paint_commands: commands,
            }],
            texture_id: None,
            state: TileState::Dirty,
            rect,
            bgcolor: None,
        };
        let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 100, 100).expect("surface");
        {
            let cr = cairo::Context::new(&surface).expect("context");
            paint_tile(&cr, &tile, &MediaStore::new(), 1.0);
        }
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data().expect("pixels").to_vec();
        // ARGB32 is native-endian; on little-endian hosts alpha is the fourth byte.
        move |x, y| data[y * stride + x * 4 + 3]
    }

    fn rotate_about(degrees: f64, x: f64, y: f64) -> Affine {
        Affine::translate(x, y)
            .then(Affine::rotate(degrees))
            .then(Affine::translate(-x, -y))
    }

    /// The top half of a bar, 80x10 above the point (150, 50), turned a quarter clockwise about
    /// that point on a tile that does not start at the page origin: it stands right of x 150.
    #[test]
    fn a_transform_turns_what_it_wraps() {
        let rect = Rectangle::new(Rect::new(110.0, 40.0, 80.0, 10.0)).with_background(Brush::solid(Color::RED));
        let alpha = paint(vec![
            PaintCommand::PushTransform(rotate_about(90.0, 150.0, 50.0)),
            PaintCommand::Rectangle(rect),
            PaintCommand::PopTransform,
        ]);
        assert_eq!(alpha(55, 15), 255, "turned into the column x 150..160");
        assert_eq!(alpha(55, 85), 255);
        assert_eq!(alpha(45, 50), 0, "not the column left of the point");
        assert_eq!(alpha(20, 45), 0, "gone from where it was laid out");
    }

    /// A shadow laid out off the tile and moved onto it by a transform is painted: it is culled
    /// against what shows of the tile in its own coordinates, not against the tile.
    #[test]
    fn a_shadow_moved_onto_the_tile_is_painted() {
        let border_box = RoundedRect::new(Rect::new(-90.0, 20.0, 60.0, 60.0), [Radius::new(0.0); 4]);
        let shadow = Shadow::outer(border_box, (0.0, 0.0), 0.0, 10.0, Color::RED).expect("a shadow");
        let rect = Rectangle::new(border_box.rect).with_shadows(vec![shadow]);
        let alpha = paint(vec![
            PaintCommand::PushTransform(Affine::translate(200.0, 0.0)),
            PaintCommand::Rectangle(rect),
            PaintCommand::PopTransform,
        ]);
        // The box lands at page x 110..170; its 10px spread shows round it.
        assert_eq!(alpha(5, 50), 255, "the spread left of the box");
        assert_eq!(alpha(75, 50), 255, "the spread right of the box");
    }

    /// Scaled to half, a shadow's mask is worked out at half the resolution and lands where the
    /// scale puts the shadow.
    #[test]
    fn a_scaled_down_shadow_lands_where_it_shows() {
        let border_box = RoundedRect::new(Rect::new(140.0, 40.0, 40.0, 40.0), [Radius::new(0.0); 4]);
        let shadow = Shadow::outer(border_box, (0.0, 0.0), 0.0, 20.0, Color::RED).expect("a shadow");
        let rect = Rectangle::new(border_box.rect).with_shadows(vec![shadow]);
        let half = Affine::translate(100.0, 0.0)
            .then(Affine::scale(0.5, 0.5))
            .then(Affine::translate(-100.0, 0.0));
        let alpha = paint(vec![
            PaintCommand::PushTransform(half),
            PaintCommand::Rectangle(rect),
            PaintCommand::PopTransform,
        ]);
        // The shadow, 120..200 x 20..100 before the scale, shows at tile px 10..50.
        assert_eq!(alpha(12, 30), 255, "the spread left of the box");
        assert_eq!(alpha(48, 30), 255, "the spread right of the box");
        assert_eq!(alpha(55, 30), 0, "past the spread");
        assert_eq!(alpha(30, 55), 0, "below the spread");
    }

    /// A transform without an inverse paints nothing of what it wraps, and what follows its pop
    /// still paints.
    #[test]
    fn a_flattening_transform_does_not_break_the_tile() {
        let red = |rect| Rectangle::new(rect).with_background(Brush::solid(Color::RED));
        let alpha = paint(vec![
            PaintCommand::PushTransform(Affine::new(1.0, 1.0, 1.0, 1.0, 0.0, 0.0)),
            PaintCommand::Rectangle(red(Rect::new(100.0, 0.0, 10.0, 10.0))),
            PaintCommand::PopTransform,
            PaintCommand::Rectangle(red(Rect::new(100.0, 0.0, 100.0, 100.0))),
        ]);
        assert_eq!(alpha(50, 50), 255);
    }

    /// What a transform without an inverse wraps stays hidden where an earlier command left a
    /// path behind: a box without a border leaves its border path unstroked.
    #[test]
    fn a_flattening_transform_ignores_a_path_left_by_an_earlier_command() {
        let alpha = paint(vec![
            PaintCommand::rectangle(Rectangle::new(Rect::new(150.0, 50.0, 50.0, 50.0))),
            PaintCommand::PushTransform(Affine::new(1.0, 1.0, 1.0, 1.0, 0.0, 0.0)),
            PaintCommand::Rectangle(
                Rectangle::new(Rect::new(100.0, 0.0, 100.0, 100.0)).with_background(Brush::solid(Color::RED)),
            ),
            PaintCommand::PopTransform,
        ]);
        assert_eq!(alpha(75, 75), 0, "inside the earlier box");
        assert_eq!(alpha(25, 25), 0);
    }

    /// A clip pushed under a transform clips in the transformed coordinates.
    #[test]
    fn a_clip_under_a_transform_is_transformed_too() {
        let rect = Rectangle::new(Rect::new(100.0, 0.0, 100.0, 100.0)).with_background(Brush::solid(Color::RED));
        let alpha = paint(vec![
            PaintCommand::PushTransform(Affine::translate(50.0, 0.0)),
            PaintCommand::PushClip(Rect::new(50.0, 0.0, 60.0, 100.0)),
            PaintCommand::Rectangle(rect),
            PaintCommand::PopClip,
            PaintCommand::PopTransform,
        ]);
        // The clip 50..110 moves to 100..160, the rect to 150..250: red on 150..160 only.
        assert_eq!(alpha(55, 50), 255);
        assert_eq!(alpha(45, 50), 0);
        assert_eq!(alpha(65, 50), 0);
    }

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
            .rasterize(&tile, 1.0, &mut store, &MediaStore::new())
            .expect("rasterized");
        let texture = store.get(id).expect("stored");
        let data = texture.cpu_data().expect("cpu pixels");
        // ARGB32 is B, G, R, A in memory.
        let alpha = |x: usize, y: usize| data[(y * texture.width + x) * 4 + 3];
        assert_eq!(alpha(5, 5), 255, "inside the clip");
        assert_eq!(alpha(75, 75), 0, "outside the clip, inside the earlier box");
    }

    /// The tile at page `(x, 0)`, `width` x 256 CSS px, holding "Hello" in 24px sans-serif laid
    /// out at page (220, 10), rasterized at `scale`: its width and its premultiplied pixels.
    #[cfg(feature = "pango")]
    fn hello_tile(x: f64, width: f64, scale: f64) -> (usize, Vec<[u8; 4]>) {
        use gosub_fontmanager::PangoFontSystem;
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
        let shaped = Arc::new(PangoFontSystem::new().shape("Hello", &style));
        let text = Text::new(
            Rect::new(220.0, 10.0, 180.0, 40.0),
            "Hello",
            &font_info,
            Brush::Solid(Color::BLACK),
            180.0,
            shaped,
        );
        let rect = Rect::new(x, 0.0, width, 256.0);
        let tile = Tile {
            id: TileId::new(0),
            layer_id: LayerId::new(1),
            elements: vec![TiledLayoutElement {
                id: LayoutElementId::new(1),
                rect,
                position: Coordinate::new(0.0, 0.0),
                paint_commands: vec![PaintCommand::Text(text)],
            }],
            texture_id: None,
            state: TileState::Dirty,
            rect,
            bgcolor: None,
        };
        let mut store = TextureStore::new();
        let id = CairoRasterizer::new()
            .rasterize(&tile, scale, &mut store, &MediaStore::new())
            .expect("rasterized");
        let texture = store.get(id).expect("stored");
        let pixels = texture.cpu_data().expect("cpu pixels").as_chunks::<4>().0.to_vec();
        (texture.width, pixels)
    }

    /// Text drawn by two tiles at 1.1 is the text one tile twice as wide draws: the glyphs sit at
    /// the same sub-pixel positions, and the tile edge at device px 282 leaves no trace.
    #[cfg(feature = "pango")]
    #[test]
    fn text_across_tiles_at_a_fractional_scale_is_the_text_drawn_in_one_go() {
        let (wide, whole) = hello_tile(0.0, 512.0, 1.1);
        let (left_w, left) = hello_tile(0.0, 256.0, 1.1);
        let (right_w, right) = hello_tile(256.0, 256.0, 1.1);
        assert_eq!((left_w, right_w, wide), (282, 281, 563));
        let inked = whole.iter().filter(|px| px[3] > 0).count();
        assert!(inked > 100, "the text was drawn: {inked} pixels");
        let mut worst = 0;
        for (y, row) in whole.chunks(wide).enumerate() {
            for (x, px) in row.iter().enumerate() {
                let tiled = if x < left_w {
                    left[y * left_w + x]
                } else {
                    right[y * right_w + x - left_w]
                };
                let diff = px.iter().zip(tiled).map(|(a, b)| a.abs_diff(b)).max().unwrap_or(0);
                worst = worst.max(diff);
            }
        }
        // Cairo puts glyphs on a sub-pixel grid, and `p * 1.1 - 282` and `p * 1.1` a float
        // rounding apart can fall in neighbouring cells: one pixel of an edge at alpha 6 has been
        // seen. Text shifted by a fraction of a pixel differs by far more.
        assert!(worst <= 8, "tiled text differs from one tile by up to {worst}");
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
        let id = CairoRasterizer::new()
            .rasterize(&tile, scale, &mut store, &MediaStore::new())
            .expect("rasterized");
        let texture = store.get(id).expect("stored");
        let data = texture.cpu_data().expect("cpu pixels");
        // Premultiplied B, G, R, A in memory.
        let pixels = data.as_chunks::<4>().0.iter().map(|px| (px[3], px[2])).collect();
        (texture.width, texture.height, pixels)
    }

    /// The red alpha of each device column in the first row of a tile at the page origin holding
    /// a solid red SVG in the box `(x, 0, width, 8)`, rasterized at `scale`.
    fn svg_columns(x: f64, width: f64, scale: f64) -> Vec<u8> {
        use gosub_render_pipeline::common::geo::Rect as R;
        use gosub_render_pipeline::common::media::MediaType;
        let media = MediaStore::new();
        let svg = media
            .load_media_from_data(
                MediaType::Svg,
                br#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><rect width="10" height="10" fill="red"/></svg>"#,
            )
            .expect("svg");
        let rect = R::new(0.0, 0.0, 256.0, 256.0);
        let tile = Tile {
            id: TileId::new(0),
            layer_id: LayerId::new(1),
            elements: vec![TiledLayoutElement {
                id: LayoutElementId::new(1),
                rect,
                position: Coordinate::new(0.0, 0.0),
                paint_commands: vec![PaintCommand::svg(svg, Rectangle::new(R::new(x, 0.0, width, 8.0)))],
            }],
            texture_id: None,
            state: TileState::Dirty,
            rect,
            bgcolor: None,
        };
        let mut store = TextureStore::new();
        let id = CairoRasterizer::new()
            .rasterize(&tile, scale, &mut store, &media)
            .expect("rasterized");
        let texture = store.get(id).expect("stored");
        let data = texture.cpu_data().expect("cpu pixels");
        data.as_chunks::<4>().0[..texture.width]
            .iter()
            .map(|px| px[3])
            .collect()
    }

    /// An SVG fills the box the painter snapped to device px, no more and no less. At 1.5 the box
    /// at 10.667, 20.667 wide, is device px 16..47; at 2 the box at 10.5, 20.5 wide, is 21..62.
    ///
    /// A box the painter does not snap (a form control's icon) keeps its size too: at 0.25 a
    /// 2 px box is half a device px, though its raster is a whole one.
    #[test]
    fn an_svg_fills_its_snapped_box() {
        for (x, width, scale, (first, end)) in [
            (16.0 / 1.5, 31.0 / 1.5, 1.5, (16, 47)),
            (10.5, 20.5, 2.0, (21, 62)),
            (10.0, 20.0, 1.0, (10, 30)),
        ] {
            let columns = svg_columns(x, width, scale);
            let inked: Vec<usize> = (0..columns.len()).filter(|&i| columns[i] > 128).collect();
            assert_eq!(
                (inked.first().copied(), inked.last().map(|l| l + 1), inked.len()),
                (Some(first), Some(end), end - first),
                "scale {scale}"
            );
        }
        let half = svg_columns(8.0, 2.0, 0.25);
        assert!((96..=160).contains(&half[2]) && half[3] == 0, "{:?}", &half[..4]);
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
