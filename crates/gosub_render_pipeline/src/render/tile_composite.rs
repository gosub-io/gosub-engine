//! CPU host-side tile compositing.
//!
//! Tile-rasterizing backends (Cairo, Skia, Vello-CPU) hand the host an
//! [`ExternalHandle::TileCache`](crate::render::backend::ExternalHandle::TileCache) of
//! pre-rasterized, premultiplied tiles in page coordinates. Presenting a frame means placing each
//! visible tile at its scroll/anchor-resolved position and source-over blending it onto a
//! background - this module is the one shared copy of that loop.
//!
//! The compositor works in the canonical premultiplied ARGB packing (`0xAARRGGBB`, see
//! [`PixelFormat::pixel_to_argb_u32`]). Callers fill a `u32` buffer with an opaque background,
//! composite into a [`TileTarget`] region of it, and then either present the `u32` buffer directly
//! (softbuffer ignores the high byte) or convert it to RGBA8 for a GPU texture via
//! [`argb_u32_to_rgba8`].

use crate::render::backend::{blend_over_argb_u32, scale_premul_argb_u32, tile_screen_pos, CachedTile};

/// A rectangular region of a premultiplied-ARGB (`0xAARRGGBB`) `u32` buffer that tiles composite
/// into.
///
/// `buf` is row-major with `stride` pixels per row. Tiles are clipped to the `width x height`
/// device-pixel region at (`origin_x`, `origin_y`); the offset lets a host reserve rows for its own
/// chrome while still handing over the whole window buffer.
///
/// The caller must fill `buf` with an opaque background first - tiles blend on with source-over.
pub struct TileTarget<'a> {
    pub buf: &'a mut [u32],
    pub stride: usize,
    pub origin_x: usize,
    pub origin_y: usize,
    pub width: usize,
    pub height: usize,
}

/// Source-over composite the visible `tiles` into `target`, the CPU counterpart to a GPU backend's
/// own tile compositing.
///
/// The tiles were rasterized at `scale` device px per CSS px and are copied pixel for pixel; each
/// goes where [`tile_screen_pos`] puts it for the page `scroll` (CSS px) and its anchor. Tiles are
/// premultiplied; per-tile `opacity` fades the layer as a whole before the blend.
pub fn composite_tiles(tiles: &[CachedTile], scale: f64, scroll: (f32, f32), target: &mut TileTarget<'_>) {
    let (scroll_x, scroll_y) = scroll;
    let clip_w = target.width as i64;
    let clip_h = target.height as i64;

    for tile in tiles {
        let (px, py) = tile_screen_pos(
            tile.page_x as f64,
            tile.page_y as f64,
            scroll_x as f64,
            scroll_y as f64,
            tile.anchor,
            scale,
        );
        let tw = tile.width as i64;
        let th = tile.height as i64;

        if px >= clip_w || py >= clip_h || px + tw <= 0 || py + th <= 0 {
            continue;
        }

        // Leading tile columns/rows that fall off the top/left edge.
        let col0 = (-px).max(0) as usize;
        let row0 = (-py).max(0) as usize;
        let dst_x = px.max(0) as usize;
        let dst_y0 = py.max(0) as usize;
        let tw = tw as usize;
        let th = th as usize;

        let src_u32 = bytemuck::cast_slice::<u8, u32>(&tile.data);

        for tile_row in row0..th {
            let dst_y = dst_y0 + (tile_row - row0);
            if dst_y >= target.height {
                break;
            }
            let copy_w = (tw - col0).min(target.width - dst_x);
            if copy_w == 0 {
                break;
            }
            let buf_row = (target.origin_y + dst_y) * target.stride + target.origin_x + dst_x;
            let src_row = tile_row * tw + col0;
            for col in 0..copy_w {
                let src_argb = tile.format.pixel_to_argb_u32(src_u32[src_row + col]);
                target.buf[buf_row + col] =
                    blend_over_argb_u32(scale_premul_argb_u32(src_argb, tile.opacity), target.buf[buf_row + col]);
            }
        }
    }
}

/// Convert a premultiplied-ARGB (`0xAARRGGBB`) `u32` buffer to RGBA8 bytes `[R, G, B, 255]`.
///
/// Alpha is forced opaque: the compositor blends onto an opaque background, so every output pixel
/// is opaque, and this is the layout wgpu/egui textures expect.
pub fn argb_u32_to_rgba8(buf: &[u32]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(buf.len() * 4);
    for &px in buf {
        rgba.extend_from_slice(&[
            ((px >> 16) & 0xFF) as u8, // R
            ((px >> 8) & 0xFF) as u8,  // G
            (px & 0xFF) as u8,         // B
            255,                       // A (opaque)
        ]);
    }
    rgba
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::backend::{PixelFormat, TileAnchor};
    use bytes::Bytes;

    const WHITE: u32 = 0xFFFF_FFFF;

    /// A 1x1 opaque tile of the given RGBA bytes at page (page_x, page_y).
    fn tile_rgba(page_x: f32, page_y: f32, rgba: [u8; 4]) -> CachedTile {
        CachedTile {
            page_x,
            page_y,
            width: 1,
            height: 1,
            data: Bytes::copy_from_slice(&rgba),
            format: PixelFormat::Rgba8,
            opacity: 1.0,
            anchor: TileAnchor::Scroll,
            opaque: rgba[3] == 255,
        }
    }

    fn target_2x2(buf: &mut [u32]) -> TileTarget<'_> {
        TileTarget {
            buf,
            stride: 2,
            origin_x: 0,
            origin_y: 0,
            width: 2,
            height: 2,
        }
    }

    #[test]
    fn opaque_tile_overwrites_background() {
        let mut buf = [WHITE; 4];
        // Opaque red at (0,0).
        composite_tiles(
            &[tile_rgba(0.0, 0.0, [255, 0, 0, 255])],
            1.0,
            (0.0, 0.0),
            &mut target_2x2(&mut buf),
        );
        assert_eq!(buf[0], 0xFFFF_0000, "top-left becomes opaque red (ARGB)");
        assert_eq!(buf[1], WHITE, "other pixels untouched");
        assert_eq!(buf[3], WHITE);
    }

    #[test]
    fn scroll_moves_tiles_up() {
        // Tile at page y=1, scrolled down by 1 CSS px -> lands at viewport (0,0).
        let mut buf = [WHITE; 4];
        composite_tiles(
            &[tile_rgba(0.0, 1.0, [0, 255, 0, 255])],
            1.0,
            (0.0, 1.0),
            &mut target_2x2(&mut buf),
        );
        assert_eq!(buf[0], 0xFF00_FF00, "scrolled tile lands top-left as green");
    }

    #[test]
    fn tiles_outside_region_are_culled() {
        let mut buf = [WHITE; 4];
        // Far off-screen; must not panic or write.
        composite_tiles(
            &[tile_rgba(1000.0, 1000.0, [255, 0, 0, 255])],
            1.0,
            (0.0, 0.0),
            &mut target_2x2(&mut buf),
        );
        assert!(buf.iter().all(|&p| p == WHITE));
    }

    #[test]
    fn origin_offset_reserves_top_rows() {
        // 2-wide, 2-tall buffer; content region offset down by 1 row (origin_y = 1), height 1.
        let mut buf = [WHITE; 4];
        let mut target = TileTarget {
            buf: &mut buf,
            stride: 2,
            origin_x: 0,
            origin_y: 1,
            width: 2,
            height: 1,
        };
        composite_tiles(&[tile_rgba(0.0, 0.0, [0, 0, 255, 255])], 1.0, (0.0, 0.0), &mut target);
        assert_eq!(buf[0], WHITE, "reserved top row untouched");
        assert_eq!(buf[2], 0xFF00_00FF, "tile lands in the offset region (row 1) as blue");
    }

    /// Tiles along a row at 1.1 device px per CSS px, sized as the rasterizers size them and
    /// scrolled by a fraction of a pixel, cover the row without a gap or an overlap.
    #[test]
    fn tiles_at_a_fractional_scale_cover_the_row() {
        use crate::render::backend::tile_device_rect;
        let scale = 1.1;
        let colours = [[255, 0, 0, 255], [0, 0, 255, 255]];
        let tiles: Vec<CachedTile> = (0..4)
            .map(|column| {
                let page_x = f64::from(column) * 256.0;
                let (_, _, width, height) = tile_device_rect(page_x, 0.0, 256.0, 1.0, scale);
                let pixel = colours[column as usize % 2];
                CachedTile {
                    page_x: page_x as f32,
                    page_y: 0.0,
                    width,
                    height,
                    data: Bytes::from(pixel.repeat((width * height) as usize)),
                    format: PixelFormat::Rgba8,
                    opacity: 1.0,
                    anchor: TileAnchor::Scroll,
                    opaque: true,
                }
            })
            .collect();
        for scroll in [0.0, 0.3, 0.5, 9.7] {
            let mut buf = vec![WHITE; 1000];
            let mut target = TileTarget {
                buf: &mut buf,
                stride: 1000,
                origin_x: 0,
                origin_y: 0,
                width: 1000,
                height: 1,
            };
            composite_tiles(&tiles, scale, (scroll, 0.0), &mut target);
            assert!(
                !buf.contains(&WHITE),
                "a column of the background shows at scroll {scroll}"
            );
            // Each tile ends where the next starts: the colour changes at the device edges of the
            // grid, less the scroll, both rounded once.
            let edge = |page: f64| (page * scale + 0.5).floor() - (f64::from(scroll) * scale + 0.5).floor();
            for column in 1..4 {
                let at = edge(f64::from(column) * 256.0) as usize;
                assert_ne!(buf[at - 1], buf[at], "edge {column} at scroll {scroll}");
            }
        }
    }

    #[test]
    fn argb_to_rgba8_channel_order() {
        // 0xAARRGGBB red -> [R,G,B,255].
        assert_eq!(argb_u32_to_rgba8(&[0xFF12_3456]), vec![0x12, 0x34, 0x56, 255]);
    }
}
