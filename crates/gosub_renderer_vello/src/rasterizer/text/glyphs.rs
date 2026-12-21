//! Generic glyph-run text painter (`text_glyphs` feature).
//!
//! Font-engine-neutral: the contract is raw font bytes + glyph IDs, not engine internals, so any
//! [`FontSystem`] implementation works here.

use crate::rasterizer::brush::set_brush;
use gosub_interface::font_system::ShapedRun;
use gosub_render_pipeline::common::geo::Dimension;
use gosub_render_pipeline::common::media::MediaStore;
use gosub_render_pipeline::painter::commands::brush::Brush;
use gosub_render_pipeline::painter::commands::text::Text;
use vello::kurbo::{Affine, Point, Rect as KurboRect};
use vello::peniko::color::AlphaColor;
use vello::peniko::{BlendMode, Blob, Brush as VelloBrush, Compose, Fill, FontData, Mix};
use vello::Scene;

/// Snap a glyph origin, given in page space, to the device-pixel grid it is drawn on.
///
/// Snapping keeps glyphs crisp, but the grid is the device's, not the CSS pixel's: under a 3x
/// scale (a phone) a whole CSS pixel is three device pixels, and rounding there moved each glyph
/// up to one and a half device pixels from where the shaper put it. Neighbouring glyphs moved
/// by different amounts, so "Show" read as "Sh ow". At 1x the two grids are the same.
///
/// Halves round upward, as tiles are placed (`tile_device_px`). Each tile snaps in its own
/// coordinates, so a glyph on a tile edge is at 255.5 in one tile and -0.5 in the next;
/// `f64::round` takes both away from zero and the two copies landed a pixel apart.
///
/// `grid` is the whole page-to-device transform, see [`device_grid`].
fn snap(grid: Affine, x: f64, y: f64) -> (f32, f32) {
    let device = grid * Point::new(x, y);
    let back = grid.inverse() * Point::new((device.x + 0.5).floor(), (device.y + 0.5).floor());
    (back.x as f32, back.y as f32)
}

/// Where page space lands on the device: the glyphs' own `affine` (a tile's or the scroll's
/// translation, in CSS pixels), then the device scale. The scene is built in CSS pixels and the
/// renderer scales it to the device afterwards, so `affine` alone does not have it.
pub(crate) fn device_grid(affine: Affine, device_scale: f64) -> Affine {
    Affine::scale(device_scale) * affine
}

fn peniko_font(run: &ShapedRun) -> FontData {
    FontData::new(Blob::new(run.font.blob.data.clone()), run.font.blob.index)
}

pub fn do_paint_text(
    scene: &mut Scene,
    cmd: &Text,
    surface: Dimension,
    affine: Affine,
    device_scale: f64,
    media_store: &MediaStore,
) -> Result<(), anyhow::Error> {
    // Shaping already happened at paint-command build time, with the same font system the layouter
    // measured with; this function only paints the runs.
    if cmd.shaped.is_empty() {
        return Ok(());
    }

    // Under the text, last listed first so the first ends up on top. Vello has no blur for
    // glyphs: a blurred shadow is painted sharp, at its offset and in its colour.
    //
    // A colour glyph (emoji) paints in its own colours whatever the brush, and its shadow is its
    // shape only. So the runs go into a layer of their own, opaque, and the shadow colour is
    // filled over them keeping only what they cover.
    let grid = device_grid(affine, device_scale);
    let opaque = VelloBrush::Solid(AlphaColor::new([0.0, 0.0, 0.0, 1.0]));
    for shadow in cmd.shadows.iter().rev() {
        let c = &shadow.color;
        let brush = VelloBrush::Solid(AlphaColor::new([c.r(), c.g(), c.b(), c.a()]));
        let b = cmd.shadow_box(shadow);
        let area = KurboRect::new(b.x, b.y, b.x + b.width, b.y + b.height);
        scene.push_layer(Fill::NonZero, Mix::Normal, 1.0, affine, &area);
        let offset = (shadow.offset_x, shadow.offset_y);
        draw_runs(scene, cmd, (&opaque, &opaque), surface, affine, grid, offset);
        let keep = BlendMode::new(Mix::Normal, Compose::SrcIn);
        scene.push_layer(Fill::NonZero, keep, 1.0, affine, &area);
        scene.fill(Fill::NonZero, affine, &brush, None, &area);
        scene.pop_layer();
        scene.pop_layer();
    }

    // Glyph runs take only the brush; an image brush transform has no meaningful mapping onto
    // individual glyphs, so it is intentionally dropped here.
    let (vello_brush, _) = set_brush(&cmd.brush, cmd.rect, media_store);
    // The lines take their own colour when the decorating box gives one; a shadow's do not.
    let line_brush = match &cmd.decoration.color {
        Some(color) => set_brush(&Brush::Solid(color.clone()), cmd.rect, media_store).0,
        None => vello_brush.clone(),
    };
    let brushes = (&vello_brush, &line_brush);
    draw_runs(scene, cmd, brushes, surface, affine, grid, (0.0, 0.0));

    Ok(())
}

/// The glyph runs and their decorations, moved by `offset`, in the first and second of
/// `brushes`.
fn draw_runs(
    scene: &mut Scene,
    cmd: &Text,
    (brush, line_brush): (&VelloBrush, &VelloBrush),
    surface: Dimension,
    affine: Affine,
    grid: Affine,
    offset: (f64, f64),
) {
    let (x0, y0) = (cmd.rect.x + offset.0, cmd.rect.y + offset.1);
    // `grid` scales page px to device px; `affine` only moves.
    let device_px = (1.0 / grid.as_coeffs()[3]) as f32;
    for run in &cmd.shaped.runs {
        let font = peniko_font(run);
        // Only the glyphs that land on the surface. A command is culled whole when it misses
        // the surface, but one that touches it brings every glyph it has, and a single run can
        // hold millions (one unbroken 1 MB line): Vello then dispatches more workgroups than
        // the GPU allows. A glyph reaches about its font size past its origin either way.
        let pad = f64::from(run.font_size) * 2.0;
        let visible = KurboRect::new(0.0, 0.0, surface.width, surface.height).inflate(pad, pad);
        scene
            .draw_glyphs(&font)
            .brush(brush)
            .font_size(run.font_size)
            .hint(true)
            .transform(affine)
            .draw(
                Fill::NonZero,
                run.glyphs
                    .iter()
                    .map(|g| (g, x0 + f64::from(g.x), y0 + f64::from(g.y)))
                    .filter(|&(_, x, y)| visible.contains(affine * Point::new(x, y)))
                    .map(|(g, x, y)| {
                        let (x, y) = snap(grid, x, y);
                        vello::Glyph { id: g.id, x, y }
                    }),
            );

        // Decorations are a filled rect per run, placed by `cmd.decoration` or the run font's own
        // metrics.
        let mut decoration = |(offset, size): (f32, f32)| {
            let x = x0 + run.x as f64;
            let y = y0 + (run.baseline + offset) as f64;
            let rect = KurboRect::new(x, y, x + run.width as f64, y + size as f64);
            scene.fill(Fill::NonZero, affine, line_brush, None, &rect);
        };
        if cmd.font_info.underline {
            decoration(cmd.decoration.underline(&run.metrics, device_px));
        }
        if cmd.font_info.line_through {
            decoration(cmd.decoration.line_through(&run.metrics, device_px));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gosub_fontmanager::ParleyFontSystem;
    use gosub_interface::font_system::{FontSystem, TextStyle};
    use gosub_render_pipeline::common::font::{FontAlignment, FontInfo};
    use gosub_render_pipeline::common::geo::Rect as GeoRect;
    use gosub_render_pipeline::painter::commands::brush::Brush;
    use gosub_render_pipeline::painter::commands::color::Color;
    use gosub_render_pipeline::painter::commands::text::{TextDecoration, TextShadow};

    /// Glyphs land on device pixels, not CSS pixels: under a 3x scale a glyph at 10.4 CSS px
    /// stays within a third of a CSS pixel of where it was shaped, instead of jumping to 10.
    #[test]
    fn glyphs_snap_to_device_pixels() {
        let phone = Affine::scale(3.0);
        let (x, y) = snap(phone, 10.4, 20.0);
        assert!((x - 31.0 / 3.0).abs() < 1e-4, "x = {x}");
        assert!((y - 20.0).abs() < 1e-4, "y = {y}");

        // At 1x the device grid is the CSS grid, as before.
        assert_eq!(snap(Affine::IDENTITY, 10.4, 20.6), (10.0, 21.0));

        // The tile path: the glyphs get only the tile's translation, in CSS pixels, and the
        // finished tile is scaled to the device afterwards. The grid has both.
        let tile = Affine::translate((-256.0, -256.0));
        let (x, _) = snap(device_grid(tile, 3.0), 300.4, 300.0);
        let device_x = (300.4_f64 - 256.0) * 3.0;
        assert!(
            (((f64::from(x) - 256.0) * 3.0) - device_x.round()).abs() < 1e-3,
            "x = {x}"
        );
        assert!((x - 300.4).abs() < 0.2, "x = {x}: snapped to the CSS grid");
    }

    /// A glyph half a device pixel left of a tile edge is drawn in both tiles, at 255.5 in the
    /// first and -0.5 in the second. Both copies land on the same device pixel.
    #[test]
    fn a_glyph_on_a_tile_edge_snaps_the_same_in_both_tiles() {
        let next = Affine::translate((-256.0, 0.0));
        assert_eq!(snap(Affine::IDENTITY, 255.5, 0.0).0, 256.0);
        assert_eq!(snap(next, 255.5, 0.0).0, 256.0);

        // At 2x a quarter CSS pixel is the same half device pixel.
        assert_eq!(snap(device_grid(Affine::IDENTITY, 2.0), 255.75, 0.0).0, 256.0);
        assert_eq!(snap(device_grid(next, 2.0), 255.75, 0.0).0, 256.0);
    }

    /// Exercises the `FontBlob` → `peniko::FontData` conversion and glyph encoding without a GPU.
    #[test]
    fn encodes_glyphs_into_scene() {
        let mut fs = ParleyFontSystem::new();
        let mut scene = Scene::new();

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

        let res = do_paint_text(
            &mut scene,
            &cmd,
            Dimension::new(200.0, 60.0),
            Affine::IDENTITY,
            1.0,
            &MediaStore::new(),
        );
        assert!(res.is_ok(), "painting failed: {res:?}");
    }

    /// One unbroken line far wider than the surface encodes only the glyphs that land on it.
    /// All of a 1 MB line went into the scene once, and Vello dispatched more workgroups than
    /// the GPU allows (GOS-287).
    #[test]
    fn encodes_only_the_glyphs_on_the_surface() {
        let mut fs = ParleyFontSystem::new();
        let font_info = FontInfo {
            family: "sans-serif".to_string(),
            size: 16.0,
            weight: 400,
            width: 100,
            slant: 0,
            line_height: Some(20.0),
            letter_spacing: 0.0,
            alignment: FontAlignment::Start,
            underline: false,
            line_through: false,
            word_break: gosub_interface::style::WordBreak::Normal,
            overflow_wrap: gosub_interface::style::OverflowWrap::Normal,
        };
        let text = "x".repeat(100_000);
        let shaped = std::sync::Arc::new(fs.shape(&text, &TextStyle::new("sans-serif", 16.0)));
        let total: usize = shaped.runs.iter().map(|r| r.glyphs.len()).sum();
        assert_eq!(total, 100_000);
        let cmd = Text::new(
            GeoRect::new(0.0, 0.0, f64::from(shaped.width), 20.0),
            &text,
            &font_info,
            Brush::Solid(Color::BLACK),
            1_000_000_000.0,
            shaped,
        );

        // Scrolled halfway along the line: the glyphs there, and none of the rest.
        let mut scene = Scene::new();
        let scrolled = Affine::translate((-f64::from(cmd.shaped.width) / 2.0, 0.0));
        do_paint_text(
            &mut scene,
            &cmd,
            Dimension::new(200.0, 60.0),
            scrolled,
            1.0,
            &MediaStore::new(),
        )
        .unwrap();
        let encoded = scene.encoding().resources.glyphs.len();
        assert!(encoded > 0 && encoded < 100, "{encoded} glyphs encoded");
    }

    fn shadow(offset_y: f64, blur: f64, color: Color) -> TextShadow {
        TextShadow {
            offset_x: 0.0,
            offset_y,
            blur,
            color,
        }
    }

    /// `text` in black, 24px sans-serif, from (10, 10) in a 180x28 box, with `shadows`.
    fn shadowed(text: &str, underline: bool, shadows: Vec<TextShadow>) -> Text {
        shadowed_in("sans-serif", text, underline, shadows)
    }

    fn shadowed_in(family: &str, text: &str, underline: bool, shadows: Vec<TextShadow>) -> Text {
        let mut fs = ParleyFontSystem::new();
        let font_info = FontInfo {
            family: family.to_string(),
            size: 24.0,
            weight: 400,
            width: 100,
            slant: 0,
            line_height: Some(28.0),
            letter_spacing: 0.0,
            alignment: FontAlignment::Start,
            underline,
            line_through: false,
            word_break: gosub_interface::style::WordBreak::Normal,
            overflow_wrap: gosub_interface::style::OverflowWrap::Normal,
        };
        let mut style = TextStyle::new(family, 24.0);
        style.line_height = Some(28.0);
        style.max_width = Some(180.0);
        let shaped = std::sync::Arc::new(fs.shape(text, &style));
        Text::new(
            GeoRect::new(10.0, 10.0, 180.0, 28.0),
            text,
            &font_info,
            Brush::Solid(Color::BLACK),
            180.0,
            shaped,
        )
        .with_shadows(shadows.into())
    }

    /// `cmd` rendered on the GPU onto a clear 200x120 texture: the RGBA bytes (premultiplied) of
    /// each pixel, row by row. `None` when there is no wgpu adapter; anything that fails after
    /// that fails the test.
    fn render(cmd: &Text) -> Option<Vec<[u8; 4]>> {
        use vello::{wgpu, AaConfig, AaSupport, RenderParams, Renderer, RendererOptions};
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).ok()?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).expect("device");
        let mut renderer = Renderer::new(
            &device,
            RendererOptions {
                antialiasing_support: AaSupport::all(),
                ..Default::default()
            },
        )
        .expect("renderer");
        let (w, h) = (200, 120);
        let mut scene = Scene::new();
        let surface = Dimension::new(f64::from(w), f64::from(h));
        do_paint_text(&mut scene, cmd, surface, Affine::IDENTITY, 1.0, &MediaStore::new()).expect("paint text");
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("text-shadow-test"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = target.create_view(&Default::default());
        let params = RenderParams {
            base_color: vello::peniko::Color::TRANSPARENT,
            width: w,
            height: h,
            antialiasing_method: AaConfig::Area,
        };
        renderer
            .render_to_texture(&device, &queue, &scene, &view, &params)
            .expect("render");
        let bytes = crate::gpu_tiles::tests::read_back(&device, &queue, &target, w, h);
        Some(bytes.as_chunks::<4>().0.to_vec())
    }

    /// Rows `from..to` of a 200px wide surface.
    fn rows(pixels: &[[u8; 4]], from: usize, to: usize) -> &[[u8; 4]] {
        &pixels[from * 200..to * 200]
    }

    fn is_red(px: &&[u8; 4]) -> bool {
        px[0] > 200 && px[1] < 60 && px[2] < 60
    }

    /// A shadow is the text again, moved by its offset and in its colour; the first listed is on
    /// top of the others. Translucent ones keep their alpha.
    #[test]
    fn paints_shadows_under_the_text_first_on_top() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        let blue = Color::from_rgba8(0, 0, 255, 255);
        let Some(pixels) = render(&shadowed(
            "Hello",
            false,
            vec![shadow(60.0, 0.0, red), shadow(60.0, 0.0, blue)],
        )) else {
            eprintln!("no wgpu adapter - skipping");
            return;
        };
        let below = rows(&pixels, 60, 120);
        let is_blue = |px: &&[u8; 4]| px[2] > 200 && px[0] < 60 && px[1] < 60;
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

        let Some(pixels) = render(&shadowed(
            "Hello",
            false,
            vec![shadow(60.0, 0.0, Color::from_rgba8(255, 0, 0, 128))],
        )) else {
            return;
        };
        let alpha = rows(&pixels, 60, 120).iter().map(|px| px[3]).max().unwrap_or(0);
        assert!((120..=136).contains(&alpha), "alpha {alpha}");
    }

    /// The underline is shadowed with the glyphs: a red line as long as the word.
    #[test]
    fn a_shadow_takes_the_decorations_too() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        let reddish = |px: &&[u8; 4]| px[0] > 60 && px[1] < 30 && px[2] < 30;
        let widest = |pixels: &[[u8; 4]]| {
            (60..120)
                .map(|y| rows(pixels, y, y + 1).iter().filter(reddish).count())
                .max()
                .unwrap_or(0)
        };
        let (Some(plain), Some(underlined)) = (
            render(&shadowed("Hello", false, vec![shadow(60.0, 0.0, red.clone())])),
            render(&shadowed("Hello", true, vec![shadow(60.0, 0.0, red)])),
        ) else {
            eprintln!("no wgpu adapter - skipping");
            return;
        };
        let (plain, underlined) = (widest(&plain), widest(&underlined));
        assert!(
            underlined > plain + 20,
            "an underline in the shadow: {underlined} vs {plain}"
        );
    }

    /// The shadow of a colour glyph (emoji) is its shape in the shadow colour, not a copy of the
    /// glyph in its own colours.
    #[test]
    fn a_colour_glyphs_shadow_is_in_the_shadow_colour() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        // Named: a sans-serif with a monochrome U+1F600 of its own (DejaVu Sans) never falls back.
        let emoji = shadowed_in("Noto Color Emoji", "\u{1F600}", false, vec![shadow(60.0, 0.0, red)]);
        let Some(pixels) = render(&emoji) else {
            eprintln!("no wgpu adapter - skipping");
            return;
        };
        let below = rows(&pixels, 60, 120);
        let covered = below.iter().filter(|px| px[3] > 0).count();
        assert!(covered > 50, "a shadow, {covered} pixels");
        // Premultiplied: any green or blue at all is the emoji's own colour.
        let coloured = below.iter().filter(|px| px[1] > 8 || px[2] > 8).count();
        assert_eq!(coloured, 0, "only red in the shadow");
        assert!(
            rows(&pixels, 0, 50).iter().any(|px| px[1] > 100),
            "the emoji (needs a colour emoji font, e.g. fonts-noto-color-emoji)"
        );
    }

    /// Text far above the surface whose shadow lands on it is painted: culling goes by where the
    /// command paints, shadows included, not by its box.
    #[test]
    fn text_off_the_surface_with_its_shadow_on_it_is_painted() {
        let red = Color::from_rgba8(255, 0, 0, 255);
        let mut cmd = shadowed("Hello", false, vec![shadow(400.0, 0.0, red)]);
        cmd.rect = GeoRect::new(10.0, -350.0, 180.0, 28.0);
        let mut scene = Scene::new();
        crate::rasterizer::paint_commands_to_scene(
            &mut scene,
            &[gosub_render_pipeline::painter::commands::PaintCommand::Text(cmd)],
            Dimension::new(200.0, 120.0),
            Affine::IDENTITY,
            1.0,
            (0.0, 0.0),
            &MediaStore::new(),
        );
        assert!(!scene.encoding().resources.glyphs.is_empty(), "the shadow's glyphs");
    }

    /// "Hello" in black, 24px sans-serif, at (10, 10), with the lines in `lines` (underline,
    /// line-through) drawn as `decoration` says.
    fn decorated(lines: (bool, bool), decoration: TextDecoration) -> Text {
        let mut fs = ParleyFontSystem::new();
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
        Text::new(
            GeoRect::new(10.0, 10.0, 180.0, 40.0),
            "Hello",
            &font_info,
            Brush::Solid(Color::BLACK),
            180.0,
            shaped,
        )
        .with_decoration(decoration)
    }

    /// The red in column 40 (in the middle of the word): the first row with any, and how many
    /// rows of it there are, partly covered ones counted by their share. The texture holds
    /// straight colour, so the share is the premultiplied red: the alpha where the row is only
    /// partly covered over nothing, the red where it is over a black glyph stroke, whose rows a
    /// line-through can cross at a fractional edge.
    fn red_line(pixels: &[[u8; 4]]) -> Option<(usize, f32)> {
        let column: Vec<f32> = (0..60)
            .map(|y| pixels[y * 200 + 40])
            .map(|px| {
                if px[1] < 60 && px[2] < 60 {
                    f32::from(px[0]) / 255.0 * f32::from(px[3]) / 255.0
                } else {
                    0.0
                }
            })
            .collect();
        let top = column.iter().position(|&red| red > 0.0)?;
        Some((top, column.iter().sum()))
    }

    fn red(thickness: Option<f32>, underline_offset: Option<f32>) -> TextDecoration {
        TextDecoration {
            color: Some(Color::from_rgba8(255, 0, 0, 255)),
            thickness,
            underline_offset,
        }
    }

    #[test]
    fn decorations_are_painted_in_their_own_colour_and_size() {
        let cmd = decorated((true, false), red(Some(6.0), Some(5.0)));
        let baseline = 10.0 + cmd.shaped.runs[0].baseline;
        let Some(pixels) = render(&cmd) else {
            eprintln!("no wgpu adapter - skipping");
            return;
        };
        let Some((top, thickness)) = red_line(&pixels) else {
            panic!("no red underline");
        };
        assert_eq!(top, (baseline + 5.0).floor() as usize);
        assert!((thickness - 6.0).abs() < 0.1, "6px thick: {thickness}");
        let dark = |px: &&[u8; 4]| px[3] > 200 && px[0] < 60 && px[1] < 60 && px[2] < 60;
        assert!(pixels.iter().filter(dark).count() > 20, "black glyphs");

        // The line-through takes the thickness, not the offset.
        let Some(font) = render(&decorated((false, true), red(None, None))) else {
            return;
        };
        let Some(offset) = render(&decorated((false, true), red(None, Some(12.0)))) else {
            return;
        };
        assert_eq!(red_line(&font), red_line(&offset));
        let Some(thick) = render(&decorated((false, true), red(Some(4.0), None))) else {
            return;
        };
        let Some((_, thickness)) = red_line(&thick) else {
            panic!("no red line-through");
        };
        assert!((thickness - 4.0).abs() < 0.1, "4px thick: {thickness}");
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
        let cmd = decorated((true, false), red(Some(6.0), Some(5.0))).with_shadows(vec![shadow].into());
        let baseline = 10.0 + cmd.shaped.runs[0].baseline;
        let Some(pixels) = render(&cmd) else {
            eprintln!("no wgpu adapter - skipping");
            return;
        };
        // Column `x` from below the glyphs (which are shadowed too) down: the first row in
        // `colour` and how many rows of it, partly covered ones by their share (the alpha: the
        // texture holds straight colour).
        let line = |x: usize, colour: fn(&[u8; 4]) -> bool| {
            let from = baseline.floor() as usize + 2;
            let column: Vec<f32> = (from..60)
                .map(|y| pixels[y * 200 + x])
                .map(|px| if colour(&px) { f32::from(px[3]) / 255.0 } else { 0.0 })
                .collect();
            let top = column.iter().position(|&share| share > 0.0)?;
            Some((from + top, column.iter().sum::<f32>()))
        };
        let red = |px: &[u8; 4]| px[0] > 200 && px[1] < 60 && px[2] < 60;
        let blue = |px: &[u8; 4]| px[2] > 200 && px[0] < 60 && px[1] < 60;
        let Some((top, thickness)) = line(40, red) else {
            panic!("no red underline");
        };
        assert_eq!(top, (baseline + 5.0).floor() as usize);
        assert!((thickness - 6.0).abs() < 0.1, "6px thick: {thickness}");
        assert_eq!(line(140, blue), Some((top, thickness)), "the shadow's, in blue");
        assert_eq!(line(140, red), None, "no red in the shadow");
    }
}
