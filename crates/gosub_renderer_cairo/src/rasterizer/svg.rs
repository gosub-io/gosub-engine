use cairo::Context;
use gosub_render_pipeline::common::geo::Dimension;
use gosub_render_pipeline::common::media::{svg_raster_size, MediaId, MediaStore};
use gosub_render_pipeline::painter::commands::rectangle::Rectangle;
use gosub_render_pipeline::render::backend::PixelFormat;
use gosub_render_pipeline::tiler::Tile;
use resvg::usvg::Transform;

pub(crate) fn do_paint_svg(
    cr: &Context,
    tile: &Tile,
    rect: &Rectangle,
    media_id: MediaId,
    media_store: &MediaStore,
    scale: f64,
) {
    log::debug!("Painting SVG: {:?}", media_id);
    // No SVG and no placeholder to stand in for it, so there is nothing to draw.
    let Some(media) = media_store.get_svg(media_id) else {
        return;
    };

    let target_dim = rect.rect().dimension();

    // Round the placement to integer CSS pixels, then to the device pixel that lands on, which
    // keeps the icon on the device grid. Without this the surface lands on a fractional device
    // pixel (very visible at a scale of 2 or more) and looks soft and shifted. At a whole scale
    // the second rounding changes nothing.
    let on_device = |v: f64, origin: f64| ((v - origin).round() + origin) * scale;
    let dest_x = on_device(rect.rect().x, tile.rect.x).round() / scale - tile.rect.x;
    let dest_y = on_device(rect.rect().y, tile.rect.y).round() / scale - tile.rect.y;

    // Rasterize at physical resolution (CSS size x scale) so the icon is crisp instead of being
    // upscaled from CSS-pixel resolution by the scaled context. The device scale then maps the
    // physical surface back to its CSS logical size for placement: `scale` within the pixel
    // budget, less when `svg_raster_size` had to shrink the raster for a huge box.
    let (phys_w, phys_h) = svg_raster_size(target_dim, scale);
    let device_scale = (
        f64::from(phys_w) / (target_dim.width.floor() * scale).max(1.0) * scale,
        f64::from(phys_h) / (target_dim.height.floor() * scale).max(1.0) * scale,
    );
    // The cache stores physical pixels, so key it on the physical dimension (which also
    // encodes the scale) - a scale change re-renders rather than reusing a stale bitmap.
    let phys_dim = Dimension::new(phys_w as f64, phys_h as f64);

    {
        let cached = media.svg.rendered.read();
        if cached.is_usable(phys_dim, PixelFormat::PreMulArgb32) {
            paint_surface(cr, &cached.data, phys_w, phys_h, device_scale, dest_x, dest_y, media_id);
            return;
        }
    }

    let pixmap_size = media.svg.tree.size().to_int_size();
    let intrinsic_w = pixmap_size.width().max(1) as f32;
    let intrinsic_h = pixmap_size.height().max(1) as f32;
    let sx = phys_w as f32 / intrinsic_w;
    let sy = phys_h as f32 / intrinsic_h;

    let Some(mut pixmap) = resvg::tiny_skia::Pixmap::new(phys_w, phys_h) else {
        log::warn!("SVG has zero or invalid dimensions, skipping render");
        return;
    };
    resvg::render(&media.svg.tree, Transform::from_scale(sx, sy), &mut pixmap.as_mut());

    let mut new_data = pixmap.data().to_vec();
    for chunk in new_data.as_chunks_mut::<4>().0 {
        chunk.swap(0, 2);
    }

    let mut cached = media.svg.rendered.write();
    cached.store(phys_dim, PixelFormat::PreMulArgb32, new_data);

    paint_surface(cr, &cached.data, phys_w, phys_h, device_scale, dest_x, dest_y, media_id);
}

/// Wrap the physical-pixel ARGB32 buffer in a Cairo surface, scale it back to CSS logical size
/// via `device_scale`, and paint it at the (grid-aligned) destination.
#[allow(clippy::too_many_arguments)]
fn paint_surface(
    cr: &Context,
    data: &[u8],
    phys_w: u32,
    phys_h: u32,
    device_scale: (f64, f64),
    dest_x: f64,
    dest_y: f64,
    media_id: MediaId,
) {
    let surface = match cairo::ImageSurface::create_for_data(
        data.to_vec(),
        cairo::Format::ARgb32,
        phys_w as i32,
        phys_h as i32,
        phys_w as i32 * 4,
    ) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("Failed to create image surface for SVG {:?}: {:?}", media_id, e);
            return;
        }
    };
    // device_scale maps the physical surface (phys = CSS × dpr) back to CSS logical units, so it
    // places 1:1 on the device grid in the dpr-scaled tile context.
    surface.set_device_scale(device_scale.0, device_scale.1);

    _ = cr.set_source_surface(&surface, dest_x, dest_y);
    cr.source().set_filter(cairo::Filter::Good);
    _ = cr.paint();
}
