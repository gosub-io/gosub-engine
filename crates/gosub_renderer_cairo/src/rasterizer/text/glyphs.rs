//! Generic glyph-run text painter (`text_glyphs` feature).
//!
//! Font-system agnostic: the contract is font bytes + glyph IDs, not engine internals, so shaped
//! runs from any [`FontSystem`] paint via `cairo_show_glyphs` against FreeType faces.
//!
//! Colour emoji render via cairo's FreeType colour-bitmap support (CBDT strikes); COLR-only
//! fonts may still fall back to monochrome outlines depending on the cairo version.

use crate::rasterizer::brush::set_brush;
use crate::rasterizer::shadow::{blur_alpha, intersect};
use cairo::{Antialias, Context, Error, FontOptions, Format, Glyph, HintMetrics, HintStyle, ImageSurface};
use gosub_render_pipeline::common::geo::Rect;
use gosub_render_pipeline::common::media::MediaStore;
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
        if let Err(e) = paint_shadow(cr, tile, cmd, shadow, dpr) {
            log::warn!("Failed to paint a text shadow: {:?}", e);
        }
    }

    set_brush(cr, &cmd.brush, cmd.rect, media_store);
    let painted = draw_runs(cr, cmd, 0.0, 0.0);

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

/// The glyph runs and their decorations, moved by (`dx`, `dy`), in the current source.
fn draw_runs(cr: &Context, cmd: &Text, dx: f64, dy: f64) -> Result<(), Error> {
    let (x, y) = (cmd.rect.x + dx, cmd.rect.y + dy);
    for run in &cmd.shaped.runs {
        let Some(face) = cairo_face_for(&run.font.blob) else {
            continue;
        };
        cr.set_font_face(&face);
        cr.set_font_size(run.font_size as f64);

        let glyphs: Vec<Glyph> = run
            .glyphs
            .iter()
            .filter(|g| g.id & PANGO_GLYPH_UNKNOWN_FLAG == 0)
            .map(|g| Glyph::new(g.id as std::os::raw::c_ulong, x + g.x as f64, y + g.y as f64))
            .collect();
        if !glyphs.is_empty() {
            cr.show_glyphs(&glyphs)?;
        }

        // Text decorations: a filled rect per run, using the run font's own metrics.
        let decoration = |offset: f32, size: f32| -> Result<(), Error> {
            cr.rectangle(
                x + run.x as f64,
                y + (run.baseline + offset) as f64,
                run.width as f64,
                size.max(1.0) as f64,
            );
            cr.fill()
        };
        if cmd.font_info.underline {
            decoration(run.metrics.underline_offset, run.metrics.underline_size)?;
        }
        if cmd.font_info.line_through {
            decoration(run.metrics.strikethrough_offset, run.metrics.strikethrough_size)?;
        }
    }
    Ok(())
}

/// One shadow: the text drawn into an alpha mask over the part of the tile it can reach, blurred
/// with sigma blur / 2 as `box-shadow` is, and the current source painted through it. Through a
/// mask even unblurred, as a colour glyph (emoji) paints in its own colours whatever the source,
/// and its shadow is its shape only. `cr` is in page coordinates.
fn paint_shadow(cr: &Context, tile: &Tile, cmd: &Text, shadow: &TextShadow, dpr: f64) -> Result<(), Error> {
    let sigma = shadow.blur / 2.0;
    let reach = blur_reach(sigma) + 1.0;
    let Some(on_tile) = intersect(cmd.shadow_box(shadow), tile.rect) else {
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
    let width = (area.width * dpr).ceil() as i32;
    let height = (area.height * dpr).ceil() as i32;
    let mut mask = ImageSurface::create(Format::A8, width, height)?;
    {
        let m = Context::new(&mask)?;
        m.scale(dpr, dpr);
        m.translate(-area.x, -area.y);
        set_font_options(&m);
        m.set_source_rgba(0.0, 0.0, 0.0, 1.0);
        draw_runs(&m, cmd, shadow.offset_x, shadow.offset_y)?;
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
    use gosub_fontmanager::PangoFontSystem;
    use gosub_interface::font_system::{FontSystem, TextStyle};
    use gosub_render_pipeline::common::font::{FontAlignment, FontInfo};
    use gosub_render_pipeline::common::geo::Rect as GeoRect;
    use gosub_render_pipeline::painter::commands::brush::Brush;
    use gosub_render_pipeline::painter::commands::color::Color;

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
}
