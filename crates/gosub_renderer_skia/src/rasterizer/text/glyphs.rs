//! Generic glyph-run text painter (`text_glyphs` feature).
//!
//! Font-system agnostic: the contract is font bytes + glyph IDs, not engine internals, so shaped
//! runs from any [`FontSystem`] paint as Skia text blobs built from the runs' raw font bytes.

use gosub_render_pipeline::painter::commands::brush::Brush;
use gosub_render_pipeline::painter::commands::gradient::Gradient;
use gosub_render_pipeline::painter::commands::text::Text;
use skia_safe::canvas::SaveLayerRec;
use skia_safe::{
    color_filters, image_filters, BlendMode, Canvas, Color4f, Font as SkFont, FontMgr, Paint, Point, Rect,
    TextBlobBuilder, Typeface,
};
use std::cell::RefCell;
use std::collections::HashMap;

thread_local! {
    /// Typefaces instantiated from shaped-run font bytes; parsing a font file per glyph run
    /// would be prohibitive.
    static RUN_TYPEFACES: RefCell<HashMap<(u64, u32), Option<Typeface>>> = RefCell::new(HashMap::new());
}

fn typeface_for(blob: &gosub_interface::font::FontBlob) -> Option<Typeface> {
    let key = blob.fingerprint();
    RUN_TYPEFACES.with(|cell| {
        cell.borrow_mut()
            .entry(key)
            .or_insert_with(|| FontMgr::new().new_from_data(skia_safe::Data::new_copy(blob.as_u8()), blob.index))
            .clone()
    })
}

pub fn do_paint_text(canvas: &Canvas, cmd: &Text, _dpi_scale_factor: f32) -> Result<(), anyhow::Error> {
    // Shaping happened once at paint-command build time (the pipeline Painter, with the same
    // font system the layouter measured with); this function only paints the glyph runs.
    if cmd.shaped.is_empty() {
        return Ok(());
    }

    // Under the text, last listed first so the first ends up on top.
    //
    // A colour glyph (emoji) paints in its own colours whatever the paint, and its shadow is its
    // shape only. So each shadow is drawn opaque into a layer, and the layer is put down in the
    // shadow colour where it has coverage, blurred on the way. Skia blurs in CSS pixels: sigma
    // follows the canvas' dpr scale.
    let mut opaque = Paint::new(Color4f::new(0.0, 0.0, 0.0, 1.0), None);
    opaque.set_anti_alias(true);
    for shadow in cmd.shadows.iter().rev() {
        let c = &shadow.color;
        let mut layer = Paint::default();
        let colour = Color4f::new(c.r(), c.g(), c.b(), c.a());
        layer.set_color_filter(color_filters::blend_with_color_space(colour, None, BlendMode::SrcIn));
        if shadow.blur > 0.0 {
            let sigma = (shadow.blur / 2.0) as f32;
            layer.set_image_filter(image_filters::blur((sigma, sigma), None, None, None));
        }
        let b = cmd.shadow_box(shadow);
        let bounds = Rect::from_xywh(b.x as f32, b.y as f32, b.width as f32, b.height as f32);
        canvas.save_layer(&SaveLayerRec::default().bounds(&bounds).paint(&layer));
        draw_runs(canvas, cmd, &opaque, shadow.offset_x as f32, shadow.offset_y as f32);
        canvas.restore();
    }

    let mut paint = Paint::new(brush_to_color4f(&cmd.brush), None);
    paint.set_anti_alias(true);
    draw_runs(canvas, cmd, &paint, 0.0, 0.0);

    Ok(())
}

/// The glyph runs and their decorations, moved by (`dx`, `dy`), in `paint`.
fn draw_runs(canvas: &Canvas, cmd: &Text, paint: &Paint, dx: f32, dy: f32) {
    let (x0, y0) = (cmd.rect.x as f32 + dx, cmd.rect.y as f32 + dy);

    for run in &cmd.shaped.runs {
        let Some(typeface) = typeface_for(&run.font.blob) else {
            continue;
        };
        let font = SkFont::from_typeface(typeface, run.font_size);

        let mut builder = TextBlobBuilder::new();
        let (glyph_ids, points) = builder.alloc_run_pos(&font, run.glyphs.len(), None);
        for (i, g) in run.glyphs.iter().enumerate() {
            glyph_ids[i] = g.id as u16;
            points[i] = Point::new(g.x, g.y);
        }
        if let Some(text_blob) = builder.make() {
            canvas.draw_text_blob(&text_blob, (x0, y0), paint);
        }

        // Text decorations: a filled rect per run, using the run font's own metrics.
        let decoration = |offset: f32, size: f32| {
            let dx = x0 + run.x;
            let dy = y0 + run.baseline + offset;
            canvas.draw_rect(Rect::new(dx, dy, dx + run.width, dy + size.max(1.0)), paint);
        };
        if cmd.font_info.underline {
            decoration(run.metrics.underline_offset, run.metrics.underline_size);
        }
        if cmd.font_info.line_through {
            decoration(run.metrics.strikethrough_offset, run.metrics.strikethrough_size);
        }
    }
}

fn brush_to_color4f(brush: &Brush) -> Color4f {
    match brush {
        Brush::Solid(c) => Color4f::new(c.r(), c.g(), c.b(), c.a()),
        // Gradient text fills aren't supported in the text path; approximate with the
        // first colour stop so glyphs stay visible rather than defaulting to black.
        Brush::Gradient(Gradient::Linear(g)) => match g.stops.first() {
            Some(stop) => Color4f::new(stop.color.r(), stop.color.g(), stop.color.b(), stop.color.a()),
            None => Color4f::new(0.0, 0.0, 0.0, 1.0),
        },
        Brush::Image(..) => Color4f::new(0.0, 0.0, 0.0, 1.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gosub_fontmanager::SkiaFontSystem;
    use gosub_interface::font_system::{FontSystem, TextStyle};
    use gosub_render_pipeline::common::font::{FontAlignment, FontInfo};
    use gosub_render_pipeline::common::geo::Rect as GeoRect;
    use gosub_render_pipeline::painter::commands::color::Color;
    use gosub_render_pipeline::painter::commands::text::TextShadow;

    /// End-to-end paint through the generic glyph path: shape "Hello" with the trait, paint it
    /// onto a white raster canvas, and assert dark pixels landed inside the text box.
    #[test]
    fn paints_visible_glyphs() {
        let mut fs = SkiaFontSystem;

        let info = skia_safe::ImageInfo::new(
            skia_safe::ISize::new(200, 60),
            skia_safe::ColorType::BGRA8888,
            skia_safe::AlphaType::Premul,
            None,
        );
        let Some(mut surface) = skia_safe::surfaces::raster(&info, None, None) else {
            panic!("failed to create raster surface");
        };
        let canvas = surface.canvas();
        canvas.clear(Color4f::new(1.0, 1.0, 1.0, 1.0));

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

        let res = do_paint_text(canvas, &cmd, 1.0);
        assert!(res.is_ok(), "painting failed: {res:?}");

        let Some(pixmap) = canvas.peek_pixels() else {
            panic!("failed to peek pixels");
        };
        let Some(bytes) = pixmap.bytes() else {
            panic!("failed to read pixel bytes");
        };
        let dark = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] < 128 && px[1] < 128 && px[2] < 128)
            .count();
        assert!(dark > 20, "expected dark glyph pixels on the canvas, found {dark}");
    }

    /// What `paint_shadowed` paints: `text` in black, 24px `family`, from (10, 10) in a box
    /// 180px wide and 28px tall.
    struct Case {
        text: &'static str,
        family: &'static str,
        underline: bool,
    }

    const HELLO: Case = Case {
        text: "Hello",
        family: "sans-serif",
        underline: false,
    };

    fn shadow(offset_y: f64, blur: f64, color: Color) -> TextShadow {
        TextShadow {
            offset_x: 0.0,
            offset_y,
            blur,
            color,
        }
    }

    /// `case` with `shadows` on a clear 200x120 canvas: the BGRA bytes (premultiplied) of each
    /// pixel, row by row.
    fn paint_shadowed(case: &Case, shadows: Vec<TextShadow>) -> Vec<[u8; 4]> {
        let mut fs = SkiaFontSystem;
        let info = skia_safe::ImageInfo::new(
            skia_safe::ISize::new(200, 120),
            skia_safe::ColorType::BGRA8888,
            skia_safe::AlphaType::Premul,
            None,
        );
        let Some(mut surface) = skia_safe::surfaces::raster(&info, None, None) else {
            panic!("failed to create raster surface");
        };
        let canvas = surface.canvas();
        canvas.clear(Color4f::new(0.0, 0.0, 0.0, 0.0));
        let font_info = FontInfo {
            family: case.family.to_string(),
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
        let mut style = TextStyle::new(case.family, 24.0);
        style.line_height = Some(28.0);
        style.max_width = Some(180.0);
        let shaped = std::sync::Arc::new(fs.shape(case.text, &style));
        let cmd = Text::new(
            GeoRect::new(10.0, 10.0, 180.0, 28.0),
            case.text,
            &font_info,
            Brush::Solid(Color::BLACK),
            180.0,
            shaped,
        )
        .with_shadows(shadows.into());
        let res = do_paint_text(canvas, &cmd, 1.0);
        assert!(res.is_ok(), "painting failed: {res:?}");
        let Some(pixmap) = canvas.peek_pixels() else {
            panic!("failed to peek pixels");
        };
        let Some(bytes) = pixmap.bytes() else {
            panic!("failed to read pixel bytes");
        };
        bytes.as_chunks::<4>().0.to_vec()
    }

    /// Rows `from..to` of a 200px wide canvas.
    fn rows(pixels: &[[u8; 4]], from: usize, to: usize) -> &[[u8; 4]] {
        &pixels[from * 200..to * 200]
    }

    fn is_red(px: &&[u8; 4]) -> bool {
        px[2] > 200 && px[1] < 60 && px[0] < 60
    }

    fn is_blue(px: &&[u8; 4]) -> bool {
        px[0] > 200 && px[1] < 60 && px[2] < 60
    }

    /// A shadow is the text again, moved by its offset and in its colour; the first listed is on
    /// top of the others.
    #[test]
    fn paints_shadows_under_the_text_first_on_top() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        let blue = Color::from_rgba8(0, 0, 255, 255);
        let pixels = paint_shadowed(&HELLO, vec![shadow(60.0, 0.0, red), shadow(60.0, 0.0, blue)]);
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
        let sharp = paint_shadowed(&HELLO, vec![shadow(60.0, 0.0, red.clone())]);
        let blurred = paint_shadowed(&HELLO, vec![shadow(60.0, 12.0, red)]);
        let covered = |pixels: &[[u8; 4]]| rows(pixels, 50, 120).iter().filter(|px| px[3] > 0).count();
        let opaque = |pixels: &[[u8; 4]]| rows(pixels, 50, 120).iter().filter(|px| px[3] == 255).count();
        assert!(covered(&blurred) > covered(&sharp), "spreads past the glyphs");
        assert!(opaque(&sharp) > 0);
        assert_eq!(opaque(&blurred), 0, "nothing fully covered");
    }

    /// A translucent shadow keeps its alpha: the glyphs are not counted twice.
    #[test]
    fn a_translucent_shadow_keeps_its_alpha() {
        let pixels = paint_shadowed(&HELLO, vec![shadow(60.0, 0.0, Color::from_rgba8(255, 0, 0, 128))]);
        let alpha = rows(&pixels, 60, 120).iter().map(|px| px[3]).max().unwrap_or(0);
        assert!((120..=136).contains(&alpha), "alpha {alpha}");
    }

    /// The underline is shadowed with the glyphs: a red line as long as the word.
    #[test]
    fn a_shadow_takes_the_decorations_too() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        // Any red at all: a thin underline covers a row only in part.
        let reddish = |px: &&[u8; 4]| px[2] > 60 && px[1] < 30 && px[0] < 30;
        let widest = |pixels: &[[u8; 4]]| {
            (60..120)
                .map(|y| rows(pixels, y, y + 1).iter().filter(reddish).count())
                .max()
                .unwrap_or(0)
        };
        let plain = widest(&paint_shadowed(&HELLO, vec![shadow(60.0, 0.0, red.clone())]));
        let underlined = Case {
            underline: true,
            ..HELLO
        };
        let underlined = widest(&paint_shadowed(&underlined, vec![shadow(60.0, 0.0, red)]));
        assert!(
            underlined > plain + 20,
            "an underline in the shadow: {underlined} vs {plain}"
        );
    }

    /// The shadow of a colour glyph (emoji) is its shape in the shadow colour, not a copy of the
    /// glyph in its own colours. Blurred or not.
    #[test]
    fn a_colour_glyphs_shadow_is_in_the_shadow_colour() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        // Named: a sans-serif with a monochrome U+1F600 of its own (DejaVu Sans) never falls back.
        let emoji = Case {
            text: "\u{1F600}",
            family: "Noto Color Emoji",
            ..HELLO
        };
        for blur in [0.0, 4.0] {
            let pixels = paint_shadowed(&emoji, vec![shadow(60.0, blur, red.clone())]);
            let below = rows(&pixels, 60, 120);
            let covered = below.iter().filter(|px| px[3] > 0).count();
            assert!(covered > 50, "blur {blur}: a shadow, {covered} pixels");
            // Premultiplied: any green or blue at all is the emoji's own colour.
            let coloured = below.iter().filter(|px| px[0] > 8 || px[1] > 8).count();
            assert_eq!(coloured, 0, "blur {blur}: only red in the shadow");
            assert!(
                rows(&pixels, 0, 50).iter().any(|px| px[1] > 100),
                "blur {blur}: the emoji (needs a colour emoji font, e.g. fonts-noto-color-emoji)"
            );
        }
    }
}
