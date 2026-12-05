//! Generic glyph-run text painter (`text_glyphs` feature).
//!
//! Font-system agnostic: the contract is font bytes + glyph IDs, not engine internals, so shaped
//! runs from any [`FontSystem`] paint via `cairo_show_glyphs` against FreeType faces.
//!
//! Colour emoji render via cairo's FreeType colour-bitmap support (CBDT strikes); COLR-only
//! fonts may still fall back to monochrome outlines depending on the cairo version.

use crate::rasterizer::brush::set_brush;
use crate::rasterizer::shadow::{blur_alpha, intersect, mask_scale};
use cairo::{Antialias, Context, Error, FontOptions, Format, Glyph, HintMetrics, HintStyle, ImageSurface};
use gosub_render_pipeline::common::geo::Rect;
use gosub_render_pipeline::common::media::MediaStore;
use gosub_render_pipeline::painter::commands::color::Color;
use gosub_render_pipeline::painter::commands::shadow::blur_reach;
use gosub_render_pipeline::painter::commands::text::{Text, TextShadow};
use gosub_render_pipeline::tiler::Tile;
use std::collections::HashMap;
use std::rc::Rc;

/// Pango marks glyphs missing from the font with this flag (`PANGO_GLYPH_UNKNOWN_FLAG`); their
/// IDs don't index the font file, so painting them through FreeType would draw garbage.
const PANGO_GLYPH_UNKNOWN_FLAG: u32 = 0x1000_0000;

/// Process-global, immortal FreeType library + cairo font faces, one per distinct font file.
///
/// Global and immortal is load-bearing, not convenience: cairo internally caches
/// `cairo_font_face_t`s keyed by `FT_Face` pointer. Per-thread caches (tiles rasterize on
/// short-lived pool threads) freed their faces on thread death, and a later thread's new
/// `FT_Face` allocated at a recycled address made cairo resurrect the stale entry - painting
/// entire runs as solid boxes. Faces created once and never freed can't collide; it also means
/// the multi-MB CJK/emoji fonts are copied once per process instead of once per thread.
struct FaceCache {
    faces: HashMap<(u64, u32), Option<(freetype::face::Face, cairo::FontFace)>>,
    library: Option<freetype::Library>,
}

#[allow(unsafe_code)]
// SAFETY: the raw FT_Library/FT_Face/cairo_font_face_t pointers inside are only dereferenced
// while holding the `FACES` mutex (creation) or by cairo during painting - and cairo-ft
// serialises its own FT_Face access internally (the unscaled-font lock around every FreeType
// call). cairo font-face reference counting is itself thread-safe.
unsafe impl Send for FaceCache {}

fn faces() -> &'static parking_lot::Mutex<FaceCache> {
    static FACES: std::sync::OnceLock<parking_lot::Mutex<FaceCache>> = std::sync::OnceLock::new();
    FACES.get_or_init(|| {
        parking_lot::Mutex::new(FaceCache {
            faces: HashMap::new(),
            library: None,
        })
    })
}

/// A cairo font face for a shaped run's font bytes. The FreeType face it wraps stays alive in
/// the global cache forever (cairo references, but does not own, the `FT_Face`).
fn cairo_face_for(blob: &gosub_interface::font::FontBlob) -> Option<cairo::FontFace> {
    let key = blob.fingerprint();
    let mut cache = faces().lock();
    if !cache.faces.contains_key(&key) {
        if cache.library.is_none() {
            cache.library = freetype::Library::init().ok();
        }
        let entry = cache.library.as_ref().and_then(|lib| {
            let bytes = Rc::new(blob.as_u8().to_vec());
            let face = lib.new_memory_face(bytes, blob.index as isize).ok()?;
            let font_face = cairo::FontFace::create_from_ft(&face).ok()?;
            Some((face, font_face))
        });
        cache.faces.insert(key, entry);
    }
    cache.faces.get(&key).and_then(|e| e.as_ref().map(|(_, ff)| ff.clone()))
}

pub(crate) fn do_paint_text(
    cr: &Context,
    tile: &Tile,
    cmd: &Text,
    media_store: &MediaStore,
    dpr: f64,
) -> Result<(), Error> {
    // Shaping happened once at paint-command build time (the pipeline Painter, with the same
    // font system the layouter measured with); this function only paints the glyph runs.
    if cmd.shaped.is_empty() {
        return Ok(());
    }

    cr.save()?;
    // The current path is NOT part of cairo's save/restore state, and this context is shared
    // with every other painter in the tile loop: a leftover path from a previous command would
    // be included in our decoration `fill()`, painting its whole rect in the text colour.
    cr.new_path();
    // Map page coordinates onto the tile; the context's existing scale handles DPR.
    cr.translate(-tile.rect.x, -tile.rect.y);
    set_font_options(cr);

    // Under the text, last listed first so the first ends up on top. A shadow whose mask cannot
    // be made (past cairo's surface size limit) is left out, as a box shadow is; the text is
    // still painted.
    for shadow in cmd.shadows.iter().rev() {
        let c = &shadow.color;
        cr.set_source_rgba(f64::from(c.r()), f64::from(c.g()), f64::from(c.b()), f64::from(c.a()));
        if let Err(e) = paint_shadow(cr, tile, cmd, shadow) {
            log::warn!("Failed to paint a text shadow: {:?}", e);
        }
    }

    set_brush(cr, &cmd.brush, cmd.rect, media_store);
    // The lines take their own colour when the decorating box gives one; a shadow's do not.
    let painted = draw_runs(cr, cmd, cmd.decoration.color.as_ref(), dpr, 0.0, 0.0);

    // Restored whatever happened: the context is shared with the rest of the tile.
    cr.restore()?;
    painted
}

fn set_font_options(cr: &Context) {
    if let Ok(mut font_opts) = FontOptions::new() {
        font_opts.set_antialias(Antialias::Gray);
        // Match the Pango-native path: slight hinting nudges stems toward the pixel grid for
        // crispness without the heavy snapping that distorts glyph shapes at small sizes.
        font_opts.set_hint_style(HintStyle::Slight);
        font_opts.set_hint_metrics(HintMetrics::On);
        cr.set_font_options(&font_opts);
    }
}

/// The glyph runs and their decorations, moved by (`dx`, `dy`), in the current source; the
/// decorations in `line_color` when there is one.
fn draw_runs(cr: &Context, cmd: &Text, line_color: Option<&Color>, dpr: f64, dx: f64, dy: f64) -> Result<(), Error> {
    let device_px = (1.0 / dpr) as f32;
    let (x, y) = (cmd.rect.x + dx, cmd.rect.y + dy);
    for run in &cmd.shaped.runs {
        let Some(face) = cairo_face_for(&run.font.blob) else {
            continue;
        };
        cr.set_font_face(&face);
        cr.set_font_size(run.font_size as f64);

        // Cairo draws a glyph at a fractional y by shifting its hinted image part of a pixel,
        // which smears every horizontal stroke over two rows. Move the whole run so its
        // baseline lands on a device pixel of `cr` (the tile, or a shadow's mask); glyph
        // offsets and decorations move with it.
        let y = y + baseline_snap(cr, y + run.baseline as f64);

        let glyphs: Vec<Glyph> = run
            .glyphs
            .iter()
            .filter(|g| g.id & PANGO_GLYPH_UNKNOWN_FLAG == 0)
            .map(|g| Glyph::new(g.id as std::os::raw::c_ulong, x + g.x as f64, y + g.y as f64))
            .collect();
        if !glyphs.is_empty() {
            cr.show_glyphs(&glyphs)?;
        }

        // Text decorations: a filled rect per run, placed by `cmd.decoration` or the run font's
        // own metrics, in the decoration colour or the text's.
        let decoration = |(offset, size): (f32, f32)| -> Result<(), Error> {
            cr.rectangle(
                x + run.x as f64,
                y + (run.baseline + offset) as f64,
                run.width as f64,
                size as f64,
            );
            let Some(c) = line_color else {
                return cr.fill();
            };
            cr.save()?;
            cr.set_source_rgba(f64::from(c.r()), f64::from(c.g()), f64::from(c.b()), f64::from(c.a()));
            let filled = cr.fill();
            cr.restore()?;
            filled
        };
        if cmd.font_info.underline {
            decoration(cmd.decoration.underline(&run.metrics, device_px))?;
        }
        if cmd.font_info.line_through {
            decoration(cmd.decoration.line_through(&run.metrics, device_px))?;
        }
    }
    Ok(())
}

/// The user-space y shift that puts a baseline at user-space `y` on a whole device pixel. Zero
/// when the context is rotated or skewed: there a device row is not a user-space line.
fn baseline_snap(cr: &Context, y: f64) -> f64 {
    let m = cr.matrix();
    if m.xy() != 0.0 || m.yx() != 0.0 || m.yy() == 0.0 {
        return 0.0;
    }
    let dev_y = m.yy() * y + m.y0();
    // Halves round upward, as in the vello rasterizer. Each tile snaps in its own coordinates,
    // so a baseline on a tile edge is at 255.5 in one tile and -0.5 in the next; `round()`
    // takes both away from zero and the two halves of the glyph would land a row apart.
    ((dev_y + 0.5).floor() - dev_y) / m.yy()
}

/// One shadow: the text drawn into an alpha mask over the part of the tile it can reach, blurred
/// with sigma blur / 2 as `box-shadow` is, and the current source painted through it. Through a
/// mask even unblurred, as a colour glyph (emoji) paints in its own colours whatever the source,
/// and its shadow is its shape only. `cr` is in page coordinates, under any transform.
fn paint_shadow(cr: &Context, tile: &Tile, cmd: &Text, shadow: &TextShadow) -> Result<(), Error> {
    let sigma = shadow.blur / 2.0;
    let reach = blur_reach(sigma) + 1.0;
    // What shows of the tile, in page coordinates: the tile itself, or under a transform the
    // tile mapped back.
    let shown = cr
        .clip_extents()
        .map_or(tile.rect, |(x1, y1, x2, y2)| Rect::new(x1, y1, x2 - x1, y2 - y1));
    let Some(on_tile) = intersect(cmd.shadow_box(shadow), shown) else {
        return Ok(());
    };
    // Whole CSS pixels, so the mask lands on the device grid, and the blur's reach round it so
    // what it reads from is in the mask too.
    let x = (on_tile.x - reach).floor();
    let y = (on_tile.y - reach).floor();
    let area = Rect::new(
        x,
        y,
        (on_tile.x + on_tile.width + reach).ceil() - x,
        (on_tile.y + on_tile.height + reach).ceil() - y,
    );
    // As many mask pixels as the device has under the transform, capped as a box shadow's are.
    let dpr = mask_scale(&cr.matrix(), area);
    let width = (area.width * dpr).ceil() as i32;
    let height = (area.height * dpr).ceil() as i32;
    let mut mask = ImageSurface::create(Format::A8, width, height)?;
    {
        let m = Context::new(&mask)?;
        m.scale(dpr, dpr);
        m.translate(-area.x, -area.y);
        set_font_options(&m);
        m.set_source_rgba(0.0, 0.0, 0.0, 1.0);
        draw_runs(&m, cmd, None, dpr, shadow.offset_x, shadow.offset_y)?;
    }
    mask.flush();
    if sigma > 0.0 {
        let stride = mask.stride() as usize;
        let mut data = mask.data().map_err(|_| Error::SurfaceFinished)?;
        blur_alpha(&mut data, width as usize, height as usize, stride, sigma * dpr);
    }
    mask.set_device_scale(dpr, dpr);
    cr.mask_surface(&mask, area.x, area.y)
}

#[cfg(all(test, feature = "pango"))]
mod tests {
    use super::*;
    use gosub_fontmanager::{CosmicFontSystem, PangoFontSystem};
    use gosub_interface::font_system::{FontSystem, ShapedText, TextStyle};
    use gosub_render_pipeline::common::font::{FontAlignment, FontInfo};
    use gosub_render_pipeline::common::geo::Rect as GeoRect;
    use gosub_render_pipeline::painter::commands::brush::Brush;
    use gosub_render_pipeline::painter::commands::color::Color;
    use gosub_render_pipeline::painter::commands::text::TextDecoration;

    /// End-to-end paint through the generic glyph path: shape with the Pango font system, paint
    /// the carried runs via FreeType + `show_glyphs`, and assert dark pixels landed.
    #[test]
    fn paints_visible_glyphs() {
        let mut fs = PangoFontSystem::new();

        let Ok(surface) = cairo::ImageSurface::create(cairo::Format::ARgb32, 200, 60) else {
            panic!("failed to create surface");
        };
        let Ok(cr) = Context::new(&surface) else {
            panic!("failed to create context");
        };
        cr.set_source_rgb(1.0, 1.0, 1.0);
        let _ = cr.paint();

        let font_info = FontInfo {
            family: "sans-serif".to_string(),
            size: 24.0,
            weight: 400,
            width: 100,
            slant: 0,
            line_height: Some(28.0),
            letter_spacing: 0.0,
            alignment: FontAlignment::Start,
            underline: true,
            line_through: false,
            word_break: gosub_interface::style::WordBreak::Normal,
            overflow_wrap: gosub_interface::style::OverflowWrap::Normal,
        };
        let mut style = TextStyle::new("sans-serif", 24.0);
        style.line_height = Some(28.0);
        style.max_width = Some(180.0);
        let shaped = std::sync::Arc::new(fs.shape("Hello", &style));
        let cmd = Text::new(
            GeoRect::new(10.0, 10.0, 180.0, 40.0),
            "Hello",
            &font_info,
            Brush::Solid(Color::BLACK),
            180.0,
            shaped,
        );
        let tile = Tile {
            id: gosub_render_pipeline::tiler::TileId::new(0),
            layer_id: gosub_render_pipeline::layering::layer::LayerId::new(0),
            elements: Vec::new(),
            texture_id: None,
            state: gosub_render_pipeline::tiler::TileState::Dirty,
            rect: GeoRect::new(0.0, 0.0, 200.0, 60.0),
            bgcolor: None,
        };

        let media_store = MediaStore::new();
        let res = do_paint_text(&cr, &tile, &cmd, &media_store, 1.0);
        assert!(res.is_ok(), "painting failed: {res:?}");

        drop(cr);
        let mut surface = surface;
        surface.flush();
        let Ok(data) = surface.data() else {
            panic!("failed to read surface data");
        };
        let dark = data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] < 128 && px[1] < 128 && px[2] < 128)
            .count();
        assert!(dark > 20, "expected dark glyph pixels on the surface, found {dark}");
    }

    /// What `paint_shadowed` paints: `text` in black, 24px sans-serif, from (10, 10) in a box
    /// 180px wide and `box_height` tall.
    struct Case {
        text: &'static str,
        box_height: f64,
        underline: bool,
    }

    const HELLO: Case = Case {
        text: "Hello",
        box_height: 28.0,
        underline: false,
    };

    /// The text command for `case` with `shadows`.
    fn command(case: &Case, shadows: Vec<TextShadow>) -> Text {
        let mut fs = PangoFontSystem::new();
        let font_info = FontInfo {
            family: "sans-serif".to_string(),
            size: 24.0,
            weight: 400,
            width: 100,
            slant: 0,
            line_height: Some(28.0),
            letter_spacing: 0.0,
            alignment: FontAlignment::Start,
            underline: case.underline,
            line_through: false,
            word_break: gosub_interface::style::WordBreak::Normal,
            overflow_wrap: gosub_interface::style::OverflowWrap::Normal,
        };
        let mut style = TextStyle::new("sans-serif", 24.0);
        style.line_height = Some(28.0);
        style.max_width = Some(180.0);
        let shaped = std::sync::Arc::new(fs.shape(case.text, &style));
        Text::new(
            GeoRect::new(10.0, 10.0, 180.0, case.box_height),
            case.text,
            &font_info,
            Brush::Solid(Color::BLACK),
            180.0,
            shaped,
        )
        .with_shadows(shadows.into())
    }

    /// `case` with `shadows`, on a clear 200x120 surface: the BGRA bytes (premultiplied,
    /// little-endian ARGB32) of each pixel, row by row. `None` if cairo fails.
    fn paint_shadowed(case: &Case, shadows: Vec<TextShadow>) -> Option<Vec<[u8; 4]>> {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 200, 120).ok()?;
        let cr = Context::new(&surface).ok()?;
        let cmd = command(case, shadows);
        let tile = Tile {
            id: gosub_render_pipeline::tiler::TileId::new(0),
            layer_id: gosub_render_pipeline::layering::layer::LayerId::new(0),
            elements: Vec::new(),
            texture_id: None,
            state: gosub_render_pipeline::tiler::TileState::Dirty,
            rect: GeoRect::new(0.0, 0.0, 200.0, 120.0),
            bgcolor: None,
        };
        do_paint_text(&cr, &tile, &cmd, &MediaStore::new(), 1.0).ok()?;
        drop(cr);
        let mut surface = surface;
        surface.flush();
        let data = surface.data().ok()?;
        Some(data.as_chunks::<4>().0.to_vec())
    }

    fn shadow(offset_y: f64, blur: f64, color: Color) -> TextShadow {
        TextShadow {
            offset_x: 0.0,
            offset_y,
            blur,
            color,
        }
    }

    /// Rows `from..to` of a 200px wide surface.
    fn rows(pixels: &[[u8; 4]], from: usize, to: usize) -> &[[u8; 4]] {
        &pixels[from * 200..to * 200]
    }

    /// A shadow is the text again, moved by its offset and in its colour; the first listed is on
    /// top of the others.
    #[test]
    fn paints_shadows_under_the_text_first_on_top() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        let blue = Color::from_rgba8(0, 0, 255, 255);
        let Some(pixels) = paint_shadowed(&HELLO, vec![shadow(60.0, 0.0, red), shadow(60.0, 0.0, blue)]) else {
            panic!("painting failed");
        };
        let is_red = |px: &&[u8; 4]| px[2] > 200 && px[1] < 60 && px[0] < 60;
        let is_blue = |px: &&[u8; 4]| px[0] > 200 && px[1] < 60 && px[2] < 60;
        let below = rows(&pixels, 60, 120);
        assert!(below.iter().filter(is_red).count() > 20, "the red shadow 60px down");
        assert_eq!(
            below.iter().filter(is_blue).count(),
            0,
            "the blue one is under the red one"
        );
        assert_eq!(
            rows(&pixels, 0, 50).iter().filter(is_red).count(),
            0,
            "none where the text is"
        );
        let dark = |px: &&[u8; 4]| px[3] > 200 && px[0] < 60 && px[1] < 60 && px[2] < 60;
        assert!(rows(&pixels, 0, 50).iter().filter(dark).count() > 20, "the text itself");
    }

    /// Under a transform the shadow is placed where the transform puts the text: here a
    /// `translateY(300px)` moves text at page y 10 onto a tile at y 300, and its shadow 60px
    /// below it comes along, though the untransformed shadow is nowhere near the tile.
    #[test]
    fn a_shadow_follows_the_transform_onto_the_tile() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 200, 120).expect("surface");
        let cr = Context::new(&surface).expect("context");
        let tile = Tile {
            id: gosub_render_pipeline::tiler::TileId::new(0),
            layer_id: gosub_render_pipeline::layering::layer::LayerId::new(0),
            elements: Vec::new(),
            texture_id: None,
            state: gosub_render_pipeline::tiler::TileState::Dirty,
            rect: GeoRect::new(0.0, 300.0, 200.0, 120.0),
            bgcolor: None,
        };
        // As `paint_tile` applies a transform: about the tile's origin.
        cr.translate(-tile.rect.x, -tile.rect.y);
        cr.transform(cairo::Matrix::new(1.0, 0.0, 0.0, 1.0, 0.0, 300.0));
        cr.translate(tile.rect.x, tile.rect.y);
        let cmd = command(&HELLO, vec![shadow(60.0, 0.0, red)]);
        do_paint_text(&cr, &tile, &cmd, &MediaStore::new(), 1.0).expect("painted");
        drop(cr);
        let mut surface = surface;
        surface.flush();
        let data = surface.data().expect("data");
        let pixels = data.as_chunks::<4>().0.to_vec();
        let is_red = |px: &&[u8; 4]| px[2] > 200 && px[1] < 60 && px[0] < 60;
        assert!(
            rows(&pixels, 60, 120).iter().filter(is_red).count() > 20,
            "the shadow 60px below the moved text"
        );
    }

    /// A blurred shadow spreads past the glyphs and has no fully covered pixel left.
    #[test]
    fn a_blurred_shadow_is_soft() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        let (Some(sharp), Some(blurred)) = (
            paint_shadowed(&HELLO, vec![shadow(60.0, 0.0, red.clone())]),
            paint_shadowed(&HELLO, vec![shadow(60.0, 12.0, red)]),
        ) else {
            panic!("painting failed");
        };
        let covered = |pixels: &[[u8; 4]]| rows(pixels, 50, 120).iter().filter(|px| px[3] > 0).count();
        let opaque = |pixels: &[[u8; 4]]| rows(pixels, 50, 120).iter().filter(|px| px[3] == 255).count();
        assert!(covered(&blurred) > covered(&sharp), "spreads past the glyphs");
        assert!(opaque(&sharp) > 0);
        assert_eq!(opaque(&blurred), 0, "nothing fully covered");
    }

    fn is_red(px: &&[u8; 4]) -> bool {
        px[2] > 200 && px[1] < 60 && px[0] < 60
    }

    /// The most red pixels in any one row of the shadow's half of the surface.
    fn widest_red_row(pixels: &[[u8; 4]]) -> usize {
        (60..120)
            .map(|y| rows(pixels, y, y + 1).iter().filter(is_red).count())
            .max()
            .unwrap_or(0)
    }

    /// The underline is shadowed with the glyphs: a red line as long as the word.
    #[test]
    fn a_shadow_takes_the_decorations_too() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        let underlined = Case {
            underline: true,
            ..HELLO
        };
        let (Some(plain), Some(underlined)) = (
            paint_shadowed(&HELLO, vec![shadow(60.0, 0.0, red.clone())]),
            paint_shadowed(&underlined, vec![shadow(60.0, 0.0, red)]),
        ) else {
            panic!("painting failed");
        };
        let (plain, underlined) = (widest_red_row(&plain), widest_red_row(&underlined));
        assert!(
            underlined > plain + 30,
            "an underline in the shadow: {underlined} vs {plain}"
        );
    }

    /// A box with no height (`line-height: 0`) still has its glyphs, and a blurred shadow is
    /// measured from them, not cut to the box.
    #[test]
    fn a_blurred_shadow_is_measured_from_the_glyphs_not_the_box() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        let flat = Case {
            box_height: 0.0,
            ..HELLO
        };
        let (Some(tall), Some(flat)) = (
            paint_shadowed(&HELLO, vec![shadow(60.0, 4.0, red.clone())]),
            paint_shadowed(&flat, vec![shadow(60.0, 4.0, red)]),
        ) else {
            panic!("painting failed");
        };
        let covered = |pixels: &[[u8; 4]]| rows(pixels, 50, 120).iter().filter(|px| px[3] > 0).count();
        assert!(covered(&tall) > 100);
        assert_eq!(covered(&flat), covered(&tall));
    }

    /// The shadow of a colour glyph (emoji) is its shape in the shadow colour, not a copy of the
    /// glyph in its own colours. Blurred or not.
    #[test]
    fn a_colour_glyphs_shadow_is_in_the_shadow_colour() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        let emoji = Case {
            text: "\u{1F600}",
            ..HELLO
        };
        for blur in [0.0, 4.0] {
            let Some(pixels) = paint_shadowed(&emoji, vec![shadow(60.0, blur, red.clone())]) else {
                panic!("painting failed");
            };
            let below = rows(&pixels, 60, 120);
            let covered = below.iter().filter(|px| px[3] > 0).count();
            assert!(covered > 50, "blur {blur}: a shadow, {covered} pixels");
            // Premultiplied: any green or blue at all is the emoji's own colour.
            let coloured = below.iter().filter(|px| px[0] > 8 || px[1] > 8).count();
            assert_eq!(coloured, 0, "blur {blur}: only red in the shadow");
            // The emoji itself keeps its colours.
            assert!(
                rows(&pixels, 0, 50).iter().any(|px| px[1] > 100),
                "blur {blur}: the emoji"
            );
        }
    }

    /// A shadow too big for a cairo surface is left out; the text is still painted, and the
    /// context is handed back as it came, so what the tile paints next lands where it should.
    #[test]
    fn a_shadow_that_cannot_be_painted_leaves_the_text_and_the_tile() {
        let huge = shadow(0.0, 99_999.0, Color::from_rgba8(255, 0, 0, 255));
        let Some(pixels) = paint_shadowed(&HELLO, vec![huge.clone()]) else {
            panic!("painting failed");
        };
        let dark = |px: &&[u8; 4]| px[3] > 200 && px[0] < 60 && px[1] < 60 && px[2] < 60;
        assert!(rows(&pixels, 0, 50).iter().filter(dark).count() > 20, "the text itself");

        let Ok(surface) = cairo::ImageSurface::create(cairo::Format::ARgb32, 200, 120) else {
            panic!("no surface");
        };
        let Ok(cr) = Context::new(&surface) else {
            panic!("no context");
        };
        let tile = Tile {
            id: gosub_render_pipeline::tiler::TileId::new(0),
            layer_id: gosub_render_pipeline::layering::layer::LayerId::new(0),
            elements: Vec::new(),
            texture_id: None,
            state: gosub_render_pipeline::tiler::TileState::Dirty,
            rect: GeoRect::new(256.0, 256.0, 200.0, 120.0),
            bgcolor: None,
        };
        let _ = do_paint_text(&cr, &tile, &command(&HELLO, vec![huge]), &MediaStore::new(), 1.0);
        assert_eq!(
            cr.matrix(),
            cairo::Matrix::identity(),
            "the tile's transform is left as it was"
        );
    }

    /// "Hexagon" in 13px sans-serif.
    fn hexagon(fs: &mut impl FontSystem) -> ShapedText {
        fs.shape("Hexagon", &TextStyle::new("sans-serif", 13.0))
    }

    /// Paint `shaped` in black with its rect at `y` on a 120x40 CSS-px tile rasterized at
    /// `scale`, and return the surface rows.
    fn paint_rows(shaped: &ShapedText, y: f64, scale: f64, underline: bool, line_through: bool) -> Vec<Vec<u8>> {
        let ink = Ink {
            text: Color::BLACK,
            underline,
            line_through,
        };
        paint_tile(shaped, y, scale, &ink, 40.0, Vec::new())
    }

    /// How `paint_tile` paints the text.
    struct Ink {
        text: Color,
        underline: bool,
        line_through: bool,
    }

    /// `shaped` with its rect at `y` and `shadows`, on a 120 CSS-px wide, `height` tall tile
    /// rasterized at `scale`: the surface rows.
    #[allow(clippy::unwrap_used)] // test helper: a surface that cannot be painted must fail the test
    fn paint_tile(
        shaped: &ShapedText,
        y: f64,
        scale: f64,
        ink: &Ink,
        height: f64,
        shadows: Vec<TextShadow>,
    ) -> Vec<Vec<u8>> {
        let (underline, line_through) = (ink.underline, ink.line_through);
        let w = (120.0 * scale) as i32;
        let h = (height * scale) as i32;
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, w, h).unwrap();
        {
            let cr = Context::new(&surface).unwrap();
            cr.set_source_rgb(1.0, 1.0, 1.0);
            cr.paint().unwrap();
            cr.scale(scale, scale);

            let font_info = FontInfo {
                family: "sans-serif".to_string(),
                size: 13.0,
                weight: 400,
                width: 100,
                slant: 0,
                line_height: None,
                letter_spacing: 0.0,
                alignment: FontAlignment::Start,
                underline,
                line_through,
                word_break: gosub_interface::style::WordBreak::Normal,
                overflow_wrap: gosub_interface::style::OverflowWrap::Normal,
            };
            let cmd = Text::new(
                GeoRect::new(4.0, y, 110.0, 20.0),
                "Hexagon",
                &font_info,
                Brush::Solid(ink.text.clone()),
                110.0,
                std::sync::Arc::new(shaped.clone()),
            )
            .with_shadows(shadows.into());
            let tile = Tile {
                id: gosub_render_pipeline::tiler::TileId::new(0),
                layer_id: gosub_render_pipeline::layering::layer::LayerId::new(0),
                elements: Vec::new(),
                texture_id: None,
                state: gosub_render_pipeline::tiler::TileState::Dirty,
                rect: GeoRect::new(0.0, 0.0, 120.0, height),
                bgcolor: None,
            };
            do_paint_text(&cr, &tile, &cmd, &MediaStore::new(), scale).unwrap();
        }
        let mut surface = surface;
        surface.flush();
        let stride = surface.stride() as usize;
        let data = surface.data().unwrap();
        data.chunks(stride).map(<[u8]>::to_vec).collect()
    }

    /// Whether `a` is `b` moved up or down by at most `max` whole rows.
    fn is_row_shift(a: &[Vec<u8>], b: &[Vec<u8>], max: usize) -> bool {
        (0..=max).any(|k| (k..a.len()).all(|r| a[r] == b[r - k]) || (k..a.len()).all(|r| b[r] == a[r - k]))
    }

    /// Text whose rect sits at a fractional y must come out as the same pixels as at a whole y,
    /// moved down by whole device rows: the baseline snaps, so cairo never draws a glyph (or a
    /// decoration) at a sub-pixel vertical phase, which would blur its horizontal strokes.
    fn assert_fractional_y_is_a_row_shift(scale: f64, underline: bool, line_through: bool) {
        let shaped = hexagon(&mut PangoFontSystem::new());
        let base = paint_rows(&shaped, 10.0, scale, underline, line_through);
        for frac in [0.25, 0.5, 0.75] {
            let moved = paint_rows(&shaped, 10.0 + frac, scale, underline, line_through);
            assert!(
                is_row_shift(&moved, &base, (frac * scale).ceil() as usize),
                "text at y=10+{frac} (scale {scale}) is not the y=10 text moved by whole device rows"
            );
        }
    }

    #[test]
    fn fractional_y_snaps_to_device_rows() {
        assert_fractional_y_is_a_row_shift(1.0, false, false);
    }

    #[test]
    fn fractional_y_snaps_to_device_rows_at_dpr_2() {
        assert_fractional_y_is_a_row_shift(2.0, false, false);
    }

    #[test]
    fn underline_moves_with_snapped_baseline() {
        assert_fractional_y_is_a_row_shift(1.0, true, false);
    }

    #[test]
    fn line_through_moves_with_snapped_baseline() {
        assert_fractional_y_is_a_row_shift(1.0, false, true);
    }

    /// cosmic-text puts the baseline at a fraction of a pixel (Pango's is whole here), so text
    /// at a whole y must still be drawn on a whole device row. The reference is the same run
    /// moved by hand so its baseline is on a row: no snap is needed to paint it right.
    fn assert_fractional_baseline_is_a_row_shift(scale: f64, underline: bool) {
        let shaped = hexagon(&mut CosmicFontSystem::default());
        let baseline = shaped.runs[0].baseline;
        assert!(
            (baseline * scale as f32).fract() != 0.0,
            "cosmic baseline {baseline} is whole: this test needs a fractional one"
        );
        let reference = paint_rows(&on_row(&shaped, scale), 10.0, scale, underline, false);
        for y in [10.0, 10.25, 10.5, 10.75] {
            let painted = paint_rows(&shaped, y, scale, underline, false);
            assert!(
                is_row_shift(&painted, &reference, 2 * scale as usize),
                "text at y={y} (baseline {baseline}, scale {scale}) is not the on-row text moved by whole device rows"
            );
        }
    }

    /// `shaped` with each run moved by hand so its baseline is on a device row at `scale`.
    fn on_row(shaped: &ShapedText, scale: f64) -> ShapedText {
        let mut moved = shaped.clone();
        for run in &mut moved.runs {
            let dy = (run.baseline * scale as f32).round() / scale as f32 - run.baseline;
            run.baseline += dy;
            for glyph in &mut run.glyphs {
                glyph.y += dy;
            }
        }
        moved
    }

    /// A shadow is drawn in its own mask context and snapped there: an unblurred shadow is the
    /// on-row text again, give or take whole rows, for a fractional baseline, rect y or offset.
    /// The text itself is transparent, so only the shadow is compared.
    fn assert_shadow_is_a_row_shift(scale: f64, underline: bool) {
        let shaped = hexagon(&mut CosmicFontSystem::default());
        let black = Ink {
            text: Color::BLACK,
            underline,
            line_through: false,
        };
        let reference = paint_tile(&on_row(&shaped, scale), 50.0, scale, &black, 80.0, Vec::new());
        let clear = Ink {
            text: Color::from_rgba8(0, 0, 0, 0),
            ..black
        };
        for y in [10.0, 10.25, 10.5] {
            for offset_y in [40.0, 40.25, 40.5, 40.75] {
                let shadow = TextShadow {
                    offset_x: 0.0,
                    offset_y,
                    blur: 0.0,
                    color: Color::BLACK,
                };
                let painted = paint_tile(&shaped, y, scale, &clear, 80.0, vec![shadow]);
                assert!(
                    is_row_shift(&painted, &reference, 2 * scale as usize),
                    "shadow {offset_y} of text at y={y} (scale {scale}) is not the on-row text moved by whole device rows"
                );
            }
        }
    }

    #[test]
    fn an_unblurred_shadow_snaps_to_device_rows() {
        assert_shadow_is_a_row_shift(1.0, false);
    }

    #[test]
    fn an_unblurred_shadow_snaps_to_device_rows_at_dpr_2() {
        assert_shadow_is_a_row_shift(2.0, false);
    }

    #[test]
    fn a_shadows_underline_moves_with_its_snapped_baseline() {
        assert_shadow_is_a_row_shift(1.0, true);
    }

    #[test]
    fn fractional_shaped_baseline_snaps_to_device_rows() {
        assert_fractional_baseline_is_a_row_shift(1.0, false);
    }

    #[test]
    fn fractional_shaped_baseline_snaps_to_device_rows_at_dpr_2() {
        assert_fractional_baseline_is_a_row_shift(2.0, false);
    }

    #[test]
    fn underline_moves_with_snapped_fractional_baseline() {
        assert_fractional_baseline_is_a_row_shift(1.0, true);
    }

    /// "Hello" in black, 24px sans-serif, at (10, 10), with the lines in `lines` (underline,
    /// line-through) drawn as `decoration` says, on a clear 200x60 surface. The premultiplied
    /// BGRA bytes of each pixel, row by row, and the baseline's y on the surface. `None` if cairo
    /// fails.
    fn paint_decorated(lines: (bool, bool), decoration: TextDecoration) -> Option<(Vec<[u8; 4]>, f64)> {
        paint_lines(lines, decoration, vec![], 1.0)
    }

    /// [`paint_decorated`] with `shadows`.
    fn paint_lines(
        lines: (bool, bool),
        decoration: TextDecoration,
        shadows: Vec<TextShadow>,
        dpr: f64,
    ) -> Option<(Vec<[u8; 4]>, f64)> {
        let mut fs = PangoFontSystem::new();
        let font_info = FontInfo {
            family: "sans-serif".to_string(),
            size: 24.0,
            weight: 400,
            width: 100,
            slant: 0,
            line_height: Some(28.0),
            letter_spacing: 0.0,
            alignment: FontAlignment::Start,
            underline: lines.0,
            line_through: lines.1,
            word_break: gosub_interface::style::WordBreak::Normal,
            overflow_wrap: gosub_interface::style::OverflowWrap::Normal,
        };
        let mut style = TextStyle::new("sans-serif", 24.0);
        style.line_height = Some(28.0);
        style.max_width = Some(180.0);
        let shaped = std::sync::Arc::new(fs.shape("Hello", &style));
        let baseline = 10.0 + f64::from(shaped.runs.first()?.baseline);
        let cmd = Text::new(
            GeoRect::new(10.0, 10.0, 180.0, 40.0),
            "Hello",
            &font_info,
            Brush::Solid(Color::BLACK),
            180.0,
            shaped,
        )
        .with_decoration(decoration)
        .with_shadows(shadows.into());
        let tile = Tile {
            id: gosub_render_pipeline::tiler::TileId::new(0),
            layer_id: gosub_render_pipeline::layering::layer::LayerId::new(0),
            elements: Vec::new(),
            texture_id: None,
            state: gosub_render_pipeline::tiler::TileState::Dirty,
            rect: GeoRect::new(0.0, 0.0, 200.0, 60.0),
            bgcolor: None,
        };
        let (w, h) = ((200.0 * dpr) as i32, (60.0 * dpr) as i32);
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, w, h).ok()?;
        let cr = Context::new(&surface).ok()?;
        cr.scale(dpr, dpr);
        do_paint_text(&cr, &tile, &cmd, &MediaStore::new(), dpr).ok()?;
        drop(cr);
        let mut surface = surface;
        surface.flush();
        let data = surface.data().ok()?;
        Some((data.as_chunks::<4>().0.to_vec(), baseline))
    }

    /// The red in column 40 (in the middle of the word): the first row with any, and how many
    /// rows of it there are, partly covered ones counted by their share. The glyphs are black, so
    /// all the red is the decoration's.
    fn red_line(pixels: &[[u8; 4]]) -> Option<(usize, f32)> {
        line(pixels, 40, 2, 0)
    }

    /// The same for `channel` (0 blue, 2 red) in column `x`, from row `from` down.
    fn line(pixels: &[[u8; 4]], x: usize, channel: usize, from: usize) -> Option<(usize, f32)> {
        let column: Vec<f32> = (from..60)
            .map(|y| f32::from(pixels[y * 200 + x][channel]) / 255.0)
            .collect();
        let top = column.iter().position(|&share| share > 0.0)?;
        Some((from + top, column.iter().sum()))
    }

    /// The device row `baseline` is painted on at a device pixel ratio of 1: it snaps as
    /// `baseline_snap` does, halves rounding up. An offset in whole pixels keeps a line on rows.
    fn snapped(baseline: f64) -> usize {
        (baseline + 0.5).floor() as usize
    }

    fn red(thickness: Option<f32>, underline_offset: Option<f32>) -> TextDecoration {
        TextDecoration {
            color: Some(Color::from_rgba8(255, 0, 0, 255)),
            thickness,
            underline_offset,
        }
    }

    #[test]
    fn decorations_are_painted_in_their_own_colour() {
        let paint = |lines, decoration| paint_decorated(lines, decoration).unwrap_or_else(|| panic!("painting failed"));
        let (pixels, _) = paint((true, true), red(None, None));
        // Red at any coverage: a line thinner than a pixel is spread over two rows.
        let is_red = |px: &&[u8; 4]| px[2] > 100 && px[1] < 30 && px[0] < 30;
        assert!(pixels.iter().filter(is_red).count() > 60, "red lines");
        let dark = |px: &&[u8; 4]| px[3] > 200 && px[0] < 60 && px[1] < 60 && px[2] < 60;
        assert!(pixels.iter().filter(dark).count() > 20, "black glyphs");

        // Without a colour of their own they are the text's.
        let (pixels, _) = paint((true, true), TextDecoration::default());
        assert_eq!(pixels.iter().filter(is_red).count(), 0);
    }

    #[test]
    fn the_underline_is_as_thick_as_asked_and_offset_from_the_baseline() {
        let paint = |lines, decoration| paint_decorated(lines, decoration).unwrap_or_else(|| panic!("painting failed"));
        let (pixels, baseline) = paint((true, false), red(Some(6.0), Some(5.0)));
        let Some((top, thickness)) = red_line(&pixels) else {
            panic!("no underline");
        };
        assert_eq!(top, snapped(baseline) + 5);
        assert!((thickness - 6.0).abs() < 0.1, "6px thick: {thickness}");

        // A negative offset lifts it above the baseline, into the glyphs.
        let (pixels, baseline) = paint((true, false), red(Some(2.0), Some(-3.0)));
        let Some((top, thickness)) = red_line(&pixels) else {
            panic!("no underline");
        };
        assert_eq!(top, snapped(baseline) - 3);
        assert!((thickness - 2.0).abs() < 0.1, "2px thick: {thickness}");
    }

    /// The offset moves the underline only; the thickness is the line-through's too, around the
    /// centre the font gives it.
    #[test]
    fn the_line_through_takes_the_thickness_but_not_the_offset() {
        let paint = |lines, decoration| paint_decorated(lines, decoration).unwrap_or_else(|| panic!("painting failed"));
        let (font, _) = paint((false, true), red(None, None));
        let (offset, _) = paint((false, true), red(None, Some(12.0)));
        assert_eq!(red_line(&font), red_line(&offset));

        let (thick, _) = paint((false, true), red(Some(4.0), None));
        let (Some((font_top, font_thickness)), Some((top, thickness))) = (red_line(&font), red_line(&thick)) else {
            panic!("no line-through");
        };
        assert!((thickness - 4.0).abs() < 0.1, "4px thick: {thickness}");
        let centre = |top: usize, thickness: f32| top as f32 + thickness / 2.0;
        assert!(
            (centre(top, thickness) - centre(font_top, font_thickness)).abs() <= 1.0,
            "centred where the font's is"
        );
    }

    /// A shadow draws the lines where the text draws them, as thick, but in the shadow colour:
    /// here a blue shadow 100px to the right of a red 6px underline 5px below the baseline.
    #[test]
    fn a_shadows_lines_are_placed_as_the_texts_in_the_shadow_colour() {
        let shadow = TextShadow {
            offset_x: 100.0,
            offset_y: 0.0,
            blur: 0.0,
            color: Color::from_rgba8(0, 0, 255, 255),
        };
        let Some((pixels, baseline)) = paint_lines((true, false), red(Some(6.0), Some(5.0)), vec![shadow], 1.0) else {
            panic!("painting failed");
        };
        // Below the glyphs, which are shadowed too.
        let from = baseline.floor() as usize + 2;
        let Some((top, thickness)) = line(&pixels, 40, 2, from) else {
            panic!("no red underline");
        };
        assert_eq!(top, snapped(baseline) + 5);
        assert!((thickness - 6.0).abs() < 0.1, "6px thick: {thickness}");
        assert_eq!(
            line(&pixels, 140, 0, from),
            Some((top, thickness)),
            "the shadow's, in blue"
        );
        assert_eq!(line(&pixels, 140, 2, from), None, "no red in the shadow");
    }

    /// At 2x a thickness of half a px is one device row, not the two a px floor gave; 6px is 12.
    #[test]
    fn a_thin_line_is_one_device_pixel_at_2x() {
        let rows = |thickness| -> f32 {
            let Some((pixels, _)) = paint_lines((true, false), red(Some(thickness), Some(5.0)), vec![], 2.0) else {
                panic!("painting failed");
            };
            (0..120).map(|y| f32::from(pixels[y * 400 + 80][2]) / 255.0).sum()
        };
        let thin = rows(0.5);
        assert!((thin - 1.0).abs() < 0.1, "one device row: {thin}");
        let thick = rows(6.0);
        assert!((thick - 12.0).abs() < 0.1, "twelve device rows: {thick}");
    }
}

#[cfg(test)]
mod baseline_snap_tests {
    use super::*;

    #[allow(clippy::unwrap_used)] // test helper: an 8x8 surface that cannot be created must fail the test
    fn context() -> Context {
        let surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 8, 8).unwrap();
        Context::new(&surface).unwrap()
    }

    #[test]
    fn snaps_to_the_nearest_device_row() {
        let cr = context();
        assert!((baseline_snap(&cr, 13.3) + 0.3).abs() < 1e-9);
        assert!((baseline_snap(&cr, 13.7) - 0.3).abs() < 1e-9);
        assert_eq!(baseline_snap(&cr, 13.0), 0.0);
    }

    #[test]
    fn snaps_in_device_pixels_under_a_scale() {
        let cr = context();
        cr.scale(2.0, 2.0);
        // 13.3 css px is device row 26.6: one device row is half a css px.
        assert!((baseline_snap(&cr, 13.3) - 0.2).abs() < 1e-9);
        assert_eq!(baseline_snap(&cr, 13.5), 0.0);
    }

    #[test]
    fn counts_the_tile_translation() {
        let cr = context();
        cr.translate(0.0, -0.4);
        // 13.0 lands on device row 12.6.
        assert!((baseline_snap(&cr, 13.0) - 0.4).abs() < 1e-9);
    }

    /// A glyph on a tile edge is painted by both tiles; each must move it by the same amount,
    /// or its halves land a row apart. Half-pixel baselines are the case `round()` gets wrong.
    #[test]
    fn snaps_the_same_in_every_tile() {
        for (scale, y) in [(1.0, 255.5), (1.0, 255.3), (1.0, 256.5), (2.0, 255.75), (2.0, 255.25)] {
            let above = context();
            above.scale(scale, scale);
            let below = context();
            below.scale(scale, scale);
            below.translate(0.0, -256.0);
            let (a, b) = (baseline_snap(&above, y), baseline_snap(&below, y));
            assert!(
                (a - b).abs() < 1e-9,
                "baseline {y} at scale {scale}: {a} in one tile, {b} in the next"
            );
            let row = (y + a) * scale;
            assert!(
                (row - row.round()).abs() < 1e-9,
                "baseline {y} at scale {scale} lands on {row}"
            );
        }
    }

    #[test]
    fn leaves_a_rotated_baseline_alone() {
        let cr = context();
        assert_ne!(baseline_snap(&cr, 13.3), 0.0);
        cr.rotate(0.3);
        assert_eq!(baseline_snap(&cr, 13.3), 0.0);
    }
}
