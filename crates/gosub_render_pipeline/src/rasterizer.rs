use crate::common::media::MediaStore;
use crate::common::texture::TextureId;
use crate::common::texture_store::TextureStore;
use crate::tiler::Tile;
use gosub_interface::font_system::FontSystem;
use parking_lot::Mutex;
use std::any::Any;
use std::sync::Arc;

// `RasterStrategy` lives in `gosub_interface` (it is named by the `RenderBackend` trait);
// re-exported here so existing `gosub_render_pipeline::rasterizer::RasterStrategy` paths work.
pub use gosub_interface::render::backend::RasterStrategy;

pub trait Rasterable {
    /// Rasterize `tile` at `scale` texture pixels per CSS px, which need not be a whole number:
    /// a page zoomed to 150% is drawn at the size it is shown, not at 2x and shrunk. The texture
    /// covers the device rect [`tile_device_rect`] gives, so neighbouring tiles share their edges.
    ///
    /// [`tile_device_rect`]: crate::render::backend::tile_device_rect
    fn rasterize(
        &self,
        tile: &Tile,
        scale: f64,
        texture_store: &mut TextureStore,
        media_store: &MediaStore,
    ) -> Option<TextureId>;

    /// The font system this rasterizer draws with, so the layouter can measure against the very
    /// same font collection. `None` for rasterizers that don't shape through a [`FontSystem`]
    /// (null, Pango/Cairo); the layouter then uses its own instance.
    fn font_system(&self) -> Option<Arc<Mutex<dyn FontSystem>>> {
        None
    }
}

/// No-op rasterizer for backends that don't rasterize tiles (e.g. the null backend).
pub struct NullRasterizer;

impl Rasterable for NullRasterizer {
    fn rasterize(
        &self,
        _tile: &Tile,
        _scale: f64,
        _texture_store: &mut TextureStore,
        _media_store: &MediaStore,
    ) -> Option<TextureId> {
        None
    }
}

/// Type-erase a backend's rasterizer for return from `RenderBackend::create_rasterizer`.
/// `Rasterable` names pipeline-internal types that cannot live in `gosub_interface`, hence the
/// `Box<dyn Any>` hop; the engine recovers it with [`downcast_rasterizer`].
pub fn erase_rasterizer(rasterizer: Box<dyn Rasterable + Send + Sync>) -> Box<dyn Any + Send + Sync> {
    Box::new(rasterizer)
}

/// Inverse of [`erase_rasterizer`]. `None` for backends that don't supply a real rasterizer
/// (the default no-op marker).
pub fn downcast_rasterizer(erased: Box<dyn Any + Send + Sync>) -> Option<Box<dyn Rasterable + Send + Sync>> {
    erased.downcast::<Box<dyn Rasterable + Send + Sync>>().ok().map(|b| *b)
}

// ---------------------------------------------------------------------------
// Baked tiles + stage-6 rasterization strategies.
// Callers pick the `RasterStrategy` and own the caches; rasterization lives here.
// ---------------------------------------------------------------------------

use crate::common::texture::TilePixels;
use crate::render::backend::CachedTile;

/// A single rasterized tile with its page-coordinate position, ready to blit. Cloned, it
/// shares its pixels.
#[derive(Clone)]
pub struct BakedTile {
    pub page_x: f64,
    pub page_y: f64,
    /// Owning layer id. Carry-over between renders must key tiles by position *and* layer:
    /// a base layer and a `position: sticky` header both have a tile at `(0,0)`.
    pub layer_id: u64,
    pub width: u32,
    pub height: u32,
    /// Tile pixels - CPU bytes (Cairo/Skia) or an opaque GPU texture id (Vello/wgpu).
    pub pixels: TilePixels,
    /// In-memory byte order of the pixels (CPU variant), set by the rasterizer that produced it.
    pub format: crate::render::backend::PixelFormat,
    /// Group opacity (1.0 = opaque) of this tile's layer, applied by the compositor.
    pub opacity: f32,
    /// How this tile's layer responds to scroll (normal flow vs. `position: fixed`).
    pub anchor: crate::render::backend::TileAnchor,
}

/// Key that uniquely identifies a tile's content for cache lookup.
/// Format: (page_x bits, page_y bits, layer_id, paint-command hash).
pub type TileCacheKey = (u64, u64, u64, u64);

/// A tile's identity folded to one number: position, layer, and painted
/// content. What a process that *keeps* tiles (the broker) sends to a process
/// that *produces* them (a renderer), so the renderer can skip both
/// rasterizing and shipping a tile the other side already holds.
pub fn tile_content_hash(tile: &crate::tiler::Tile) -> u64 {
    let (x, y, layer, content) = tile_cache_key(tile);
    // FNV-1a over the four components, matching the key's own hasher.
    let mut h: u64 = 14695981039346656037;
    for part in [x, y, layer, content] {
        for b in part.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(1099511628211);
        }
    }
    h
}

/// Rasterized tile cache: maps a [`TileCacheKey`] to `(physical_width, physical_height, pixels)`.
/// Carried between renders so unchanged tiles skip rasterization.
pub type TilePixelCache = std::collections::HashMap<TileCacheKey, (u32, u32, TilePixels)>;

/// Compute a stable cache key for a tile: (page_x bits, page_y bits, layer_id, content hash).
/// The content hash covers all paint commands so any visual change produces a different key.
pub fn tile_cache_key(tile: &crate::tiler::Tile) -> TileCacheKey {
    use crate::painter::commands::{
        border::{BorderRadius, BorderStyle},
        brush::Brush,
        gradient::Gradient,
        PaintCommand,
    };

    // Minimal inline FNV-1a hasher - no trait bounds needed on the types being hashed.
    let mut h: u64 = 14695981039346656037;
    macro_rules! fnv {
        ($bytes:expr) => {
            for b in $bytes {
                h ^= *b as u64;
                h = h.wrapping_mul(1099511628211);
            }
        };
    }
    macro_rules! hf32 {
        ($v:expr) => {
            fnv!(&$v.to_bits().to_le_bytes())
        };
    }
    macro_rules! hf64 {
        ($v:expr) => {
            fnv!(&$v.to_bits().to_le_bytes())
        };
    }
    macro_rules! hu64 {
        ($v:expr) => {
            fnv!(&($v as u64).to_le_bytes())
        };
    }
    macro_rules! hbool {
        ($v:expr) => {
            fnv!(&[$v as u8])
        };
    }
    macro_rules! hstr {
        ($s:expr) => {
            fnv!($s.as_bytes());
            fnv!(&[0u8])
        };
    }

    macro_rules! hash_brush {
        ($b:expr) => {
            match $b {
                Brush::Solid(c) => {
                    fnv!(&[0]);
                    hf32!(c.r());
                    hf32!(c.g());
                    hf32!(c.b());
                    hf32!(c.a());
                }
                Brush::Image(m, tiling) => {
                    fnv!(&[1]);
                    hu64!(m.as_u64());
                    match tiling {
                        Some(t) => {
                            hbool!(true);
                            hf32!(t.tile_size.0);
                            hf32!(t.tile_size.1);
                            hf32!(t.position.0);
                            hf32!(t.position.1);
                            hbool!(t.repeat.0);
                            hbool!(t.repeat.1);
                        }
                        None => hbool!(false),
                    }
                }
                Brush::Gradient(Gradient::Linear(g)) => {
                    fnv!(&[2]);
                    hf32!(g.angle_deg);
                    for stop in &g.stops {
                        hf32!(stop.offset);
                        hf32!(stop.color.r());
                        hf32!(stop.color.g());
                        hf32!(stop.color.b());
                        hf32!(stop.color.a());
                    }
                }
            }
        };
    }

    match tile.bgcolor {
        Some((r, g, b, a)) => {
            hbool!(true);
            hf32!(r);
            hf32!(g);
            hf32!(b);
            hf32!(a);
        }
        None => hbool!(false),
    }

    for elem in &tile.elements {
        hu64!(elem.id.as_u64());
        hf64!(elem.rect.x);
        hf64!(elem.rect.y);
        hf64!(elem.rect.width);
        hf64!(elem.rect.height);

        for cmd in &elem.paint_commands {
            match cmd {
                // Scene-only layer-group markers; never present in per-tile commands, so they don't
                // affect a tile's content hash.
                PaintCommand::PushLayer { .. } | PaintCommand::PopLayer => {}
                PaintCommand::PushClip(rect) => {
                    fnv!(&[3u8]);
                    hf64!(rect.x);
                    hf64!(rect.y);
                    hf64!(rect.width);
                    hf64!(rect.height);
                }
                PaintCommand::PopClip => fnv!(&[4u8]),
                PaintCommand::PushTransform(m) => {
                    fnv!(&[5u8]);
                    for v in [m.a, m.b, m.c, m.d, m.e, m.f] {
                        hf64!(v);
                    }
                }
                PaintCommand::PopTransform => fnv!(&[6u8]),
                PaintCommand::Rectangle(r) => {
                    fnv!(&[0u8]);
                    let rect = r.rect();
                    hf64!(rect.x);
                    hf64!(rect.y);
                    hf64!(rect.width);
                    hf64!(rect.height);
                    fnv!(&[r.blend_mode().id()]);
                    match r.background() {
                        None => hbool!(false),
                        Some(b) => {
                            hbool!(true);
                            hash_brush!(b);
                        }
                    }
                    let border = r.border();
                    hf32!(border.width());
                    fnv!(&[match border.style() {
                        BorderStyle::Solid => 1,
                        BorderStyle::Dashed => 2,
                        BorderStyle::Dotted => 3,
                        BorderStyle::Double => 4,
                        BorderStyle::Groove => 5,
                        BorderStyle::Ridge => 6,
                        BorderStyle::Inset => 7,
                        BorderStyle::Outset => 8,
                        BorderStyle::Hidden => 9,
                        BorderStyle::None => 0,
                    }]);
                    for b in border.brushes() {
                        hash_brush!(&b);
                    }
                    if let Some(tr) = border.radius() {
                        hbool!(true);
                        for br in [&tr.top, &tr.right, &tr.bottom, &tr.left] {
                            match br {
                                BorderRadius::Uniform(v) => {
                                    fnv!(&[0]);
                                    hf32!(*v);
                                }
                                BorderRadius::Elliptical { horizontal, vertical } => {
                                    fnv!(&[1]);
                                    hf32!(*horizontal);
                                    hf32!(*vertical);
                                }
                            }
                        }
                    } else {
                        hbool!(false);
                    }
                    let (tl, tr, br, bl) = r.radius_x();
                    hf64!(tl);
                    hf64!(tr);
                    hf64!(br);
                    hf64!(bl);
                    let (tl, tr, br, bl) = r.radius_y();
                    hf64!(tl);
                    hf64!(tr);
                    hf64!(br);
                    hf64!(bl);
                    hu64!(r.shadows().len() as u64);
                    for shadow in r.shadows() {
                        hbool!(shadow.inset);
                        for rounded in [&shadow.shape, &shadow.clip] {
                            hf64!(rounded.rect.x);
                            hf64!(rounded.rect.y);
                            hf64!(rounded.rect.width);
                            hf64!(rounded.rect.height);
                            for radius in &rounded.radii {
                                hf64!(radius.x);
                                hf64!(radius.y);
                            }
                        }
                        hf64!(shadow.sigma);
                        hf32!(shadow.color.r());
                        hf32!(shadow.color.g());
                        hf32!(shadow.color.b());
                        hf32!(shadow.color.a());
                    }
                }
                PaintCommand::Text(t) => {
                    fnv!(&[1u8]);
                    hf64!(t.rect.x);
                    hf64!(t.rect.y);
                    hf64!(t.rect.width);
                    hf64!(t.rect.height);
                    hstr!(&t.text);
                    hstr!(&t.font_info.family);
                    hf64!(t.font_info.size);
                    // `normal` (None) hashes as -1.0, distinct from any real px line-height.
                    hf64!(t.font_info.line_height.unwrap_or(-1.0));
                    hu64!(t.font_info.weight as u64);
                    hu64!(t.font_info.width as u64);
                    hu64!(t.font_info.slant as u64);
                    hbool!(t.font_info.underline);
                    hbool!(t.font_info.line_through);
                    hash_brush!(&t.brush);
                    hu64!(t.shadows.len() as u64);
                    for shadow in t.shadows.iter() {
                        hf64!(shadow.offset_x);
                        hf64!(shadow.offset_y);
                        hf64!(shadow.blur);
                        hf64!(f64::from(shadow.color.r()));
                        hf64!(f64::from(shadow.color.g()));
                        hf64!(f64::from(shadow.color.b()));
                        hf64!(f64::from(shadow.color.a()));
                    }
                    let decoration = &t.decoration;
                    hbool!(decoration.color.is_some());
                    if let Some(color) = &decoration.color {
                        hf32!(color.r());
                        hf32!(color.g());
                        hf32!(color.b());
                        hf32!(color.a());
                    }
                    // The font's own (`None`) hashes as NaN, which no length is.
                    hf32!(decoration.thickness.unwrap_or(f32::NAN));
                    hf32!(decoration.underline_offset.unwrap_or(f32::NAN));
                }
                PaintCommand::Svg(s) => {
                    fnv!(&[2u8]);
                    hu64!(s.media_id.as_u64());
                    let rect = s.rect.rect();
                    hf64!(rect.x);
                    hf64!(rect.y);
                    hf64!(rect.width);
                    hf64!(rect.height);
                }
            }
        }
    }

    // Fold the tile's own dimensions into the content hash: an edge tile whose size changes
    // (e.g. after the page height changes) but whose commands are identical must not reuse a
    // baked texture cut for the old dimensions.
    fnv!(&tile.rect.width.to_bits().to_le_bytes());
    fnv!(&tile.rect.height.to_bits().to_le_bytes());

    (tile.rect.x.to_bits(), tile.rect.y.to_bits(), tile.layer_id.as_u64(), h)
}

/// Sequential per-tile rasterization at `scale`, used by GPU backends (e.g. Vello) whose shared
/// `Mutex<Renderer>` rules out parallelism. No dirty-tile cache, so it returns an empty one.
pub fn rasterize_sequential(
    rasterizer: &(dyn Rasterable + Send + Sync),
    scale: f64,
    layer_ids: &[crate::layering::layer::LayerId],
    tile_list: &mut crate::tiler::TileList,
    full_page_rect: crate::common::geo::Rect,
    media_store: &crate::common::media::MediaStore,
) -> (Vec<BakedTile>, TilePixelCache) {
    use crate::common::texture_store::TextureStore;
    use crate::tiler::TileState;
    use gosub_shared::{timing_start, timing_stop};

    let ts6 = timing_start!(gosub_shared::timing::Timing::PipelineRasterize);
    let mut texture_store = TextureStore::new();

    for &layer_id in layer_ids {
        let tile_ids = tile_list.get_intersecting_tiles(layer_id, full_page_rect);
        for tile_id in tile_ids {
            if let Some(tile) = tile_list.get_tile_mut(tile_id) {
                if tile.state == TileState::Dirty {
                    match rasterizer.rasterize(tile, scale, &mut texture_store, media_store) {
                        Some(texture_id) => {
                            tile.texture_id = Some(texture_id);
                            tile.state = TileState::Ready;
                        }
                        None => tile.state = TileState::Empty,
                    }
                }
            }
        }
    }

    // In layer order, as `rasterize_parallel` returns them: the compositor draws the list as
    // given, so a layer's tiles must come after those of every layer below it. The arena is a
    // HashMap, and taken in its order a layer's tile could land under an opaque tile of the
    // layer beneath and vanish, differently on every pass.
    let rank: std::collections::HashMap<u64, usize> =
        layer_ids.iter().enumerate().map(|(i, id)| (id.as_u64(), i)).collect();
    let mut ready: Vec<&crate::tiler::Tile> = tile_list.arena.values().collect();
    ready.sort_by_key(|tile| rank.get(&tile.layer_id.as_u64()).copied().unwrap_or(usize::MAX));

    let mut tiles: Vec<BakedTile> = Vec::with_capacity(tile_list.arena.len());
    for tile in ready {
        if let (Some(texture_id), true) = (tile.texture_id, tile.state == TileState::Ready) {
            if let Some(tex) = texture_store.get(texture_id) {
                tiles.push(BakedTile {
                    page_x: tile.rect.x,
                    page_y: tile.rect.y,
                    layer_id: tile.layer_id.as_u64(),
                    width: tex.width as u32,
                    height: tex.height as u32,
                    pixels: tex.pixels.clone(),
                    format: tex.format,
                    opacity: tile_list.layer_list.layer_opacity(tile.layer_id),
                    anchor: tile_list.layer_list.layer_anchor(tile.layer_id),
                });
            }
        }
    }

    timing_stop!(ts6);
    (tiles, std::collections::HashMap::new())
}

/// Parallel per-tile rasterization at `scale` with the dirty-tile pixel cache, used by CPU
/// backends (Cairo, Skia) whose rasterizers are `Send + Sync`. Dirty tiles whose content hash
/// still matches `prev_tile_cache` reuse those pixels; the rest go to a rayon worker. The cache
/// holds pixels of one scale: its owner drops it when the scale changes.
#[allow(clippy::too_many_arguments)]
pub fn rasterize_parallel(
    rasterizer: &(dyn Rasterable + Send + Sync),
    scale: f64,
    layer_ids: &[crate::layering::layer::LayerId],
    tile_list: &mut crate::tiler::TileList,
    full_page_rect: crate::common::geo::Rect,
    media_store: &crate::common::media::MediaStore,
    prev_tile_cache: &TilePixelCache,
    timing_label: gosub_shared::timing::Timing,
) -> (Vec<BakedTile>, TilePixelCache) {
    use crate::common::texture_store::TextureStore;
    use crate::render::backend::PixelFormat;
    use crate::tiler::{TileId, TileState};
    use gosub_shared::{timing_start, timing_stop};
    use rayon::prelude::*;

    // Cairo and Skia both emit premultiplied ARGB32 (BGRA byte order).
    let tile_format = PixelFormat::PreMulArgb32;

    let ts6 = timing_start!(timing_label);

    // Phase 1: collect IDs of dirty tiles across all layers.
    let dirty_ids: Vec<TileId> = layer_ids
        .iter()
        .flat_map(|&layer_id| tile_list.get_intersecting_tiles(layer_id, full_page_rect))
        .filter(|&id| tile_list.arena.get(&id).is_some_and(|t| t.state == TileState::Dirty))
        .collect();

    // Phase 2: parallel rasterization, yielding (tile_id, baked tile, new cache entry).
    type CacheEntry = (TileCacheKey, (u32, u32, TilePixels));
    let results: Vec<(TileId, Option<BakedTile>, Option<CacheEntry>)> = dirty_ids
        .par_iter()
        .map(|&tile_id| {
            let Some(tile) = tile_list.arena.get(&tile_id) else {
                return (tile_id, None, None);
            };

            let key = tile_cache_key(tile);

            if let Some(&(w, h, ref data)) = prev_tile_cache.get(&key) {
                let baked = BakedTile {
                    page_x: tile.rect.x,
                    page_y: tile.rect.y,
                    layer_id: tile.layer_id.as_u64(),
                    width: w,
                    height: h,
                    pixels: data.clone(),
                    format: tile_format,
                    opacity: tile_list.layer_list.layer_opacity(tile.layer_id),
                    anchor: tile_list.layer_list.layer_anchor(tile.layer_id),
                };
                return (tile_id, Some(baked), None);
            }

            let mut local_store = TextureStore::new();
            let baked = rasterizer
                .rasterize(tile, scale, &mut local_store, media_store)
                .and_then(|tid| local_store.get(tid))
                .map(|tex| BakedTile {
                    page_x: tile.rect.x,
                    page_y: tile.rect.y,
                    layer_id: tile.layer_id.as_u64(),
                    width: tex.width as u32,
                    height: tex.height as u32,
                    pixels: tex.pixels.clone(),
                    format: tex.format,
                    opacity: tile_list.layer_list.layer_opacity(tile.layer_id),
                    anchor: tile_list.layer_list.layer_anchor(tile.layer_id),
                });

            let cache_entry = baked.as_ref().map(|b| (key, (b.width, b.height, b.pixels.clone())));
            (tile_id, baked, cache_entry)
        })
        .collect();

    // Phase 3: update tile states, gather BakedTiles, and build the new tile cache.
    let mut tiles: Vec<BakedTile> = Vec::with_capacity(results.len());
    let mut new_tile_cache: TilePixelCache = std::collections::HashMap::with_capacity(results.len());

    for (tile_id, baked, cache_entry) in results {
        if let Some(tile) = tile_list.arena.get_mut(&tile_id) {
            match baked {
                Some(b) => {
                    tile.state = TileState::Ready;
                    if let Some(entry) = cache_entry {
                        new_tile_cache.insert(entry.0, entry.1);
                    }
                    tiles.push(b);
                }
                None => {
                    tile.state = TileState::Empty;
                }
            }
        }
    }

    timing_stop!(ts6);
    (tiles, new_tile_cache)
}

/// Build the CPU `CachedTile` list for the zero-copy scroll handle. GPU-resident tiles have no
/// CPU pixel buffer (they're composited by the backend), so they're skipped here.
pub fn cpu_cached_tiles(baked: &[BakedTile]) -> Vec<CachedTile> {
    baked
        .iter()
        .filter_map(|t| match &t.pixels {
            TilePixels::Cpu(d) => Some(CachedTile {
                page_x: t.page_x as f32,
                page_y: t.page_y as f32,
                width: t.width,
                height: t.height,
                data: d.clone(),
                format: t.format,
                opacity: t.opacity,
                anchor: t.anchor,
                // Alpha is the 4th byte in both supported formats ([B,G,R,A] / [R,G,B,A]). Scanned
                // once here (per cache build, not per scroll) so the compositor can fast-path it.
                opaque: d.as_chunks::<4>().0.iter().all(|px| px[3] == 0xFF),
            }),
            TilePixels::Gpu(_) => None,
        })
        .collect()
}

/// Placed GPU tiles for the current page, in page coordinates - handed to a GPU backend's
/// `composite_tiles` step. Empty for CPU backends.
///
/// Page tiles are `tile_size` CSS px square, whatever their size in device px: placed by it,
/// neighbouring tiles share their edges on screen.
pub fn collect_placed_gpu_tiles<'a>(
    baked: impl IntoIterator<Item = &'a BakedTile>,
    tile_size: f64,
) -> Vec<crate::render::backend::PlacedGpuTile> {
    baked
        .into_iter()
        .filter_map(|t| {
            if let TilePixels::Gpu(tile) = &t.pixels {
                Some(crate::render::backend::PlacedGpuTile {
                    page_x: t.page_x as f32,
                    page_y: t.page_y as f32,
                    width: tile_size as f32,
                    height: tile_size as f32,
                    texture_id: tile.id(),
                    opacity: t.opacity,
                    anchor: t.anchor,
                })
            } else {
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn erase_downcast_roundtrip_recovers_rasterizer() {
        let erased = erase_rasterizer(Box::new(NullRasterizer));
        assert!(downcast_rasterizer(erased).is_some());
    }

    #[test]
    fn downcast_of_non_rasterizer_marker_is_none() {
        // The default `RenderBackend::create_rasterizer` returns `Box::new(())`; the engine
        // must treat that as "no rasterizer" rather than panicking.
        let marker: Box<dyn Any + Send + Sync> = Box::new(());
        assert!(downcast_rasterizer(marker).is_none());
    }

    /// A tile whose text gains, loses or changes a shadow is painted again, not served from the
    /// cache.
    #[test]
    fn a_text_shadow_is_part_of_the_tile_key() {
        use crate::common::font::{FontAlignment, FontInfo};
        use crate::common::geo::Rect;
        use crate::layering::layer::LayerId;
        use crate::layouter::LayoutElementId;
        use crate::painter::commands::brush::Brush;
        use crate::painter::commands::color::Color;
        use crate::painter::commands::text::{Text, TextShadow};
        use crate::painter::commands::PaintCommand;
        use crate::tiler::{Tile, TileId, TileState, TiledLayoutElement};
        use gosub_interface::font_system::ShapedText;

        let key = |shadows: Vec<TextShadow>| {
            let font_info = FontInfo {
                family: "sans-serif".to_string(),
                size: 16.0,
                weight: 400,
                width: 100,
                slant: 0,
                line_height: None,
                letter_spacing: 0.0,
                alignment: FontAlignment::Start,
                underline: false,
                line_through: false,
                word_break: gosub_interface::style::WordBreak::Normal,
                overflow_wrap: gosub_interface::style::OverflowWrap::Normal,
            };
            let rect = Rect::new(0.0, 0.0, 100.0, 20.0);
            let text = Text::new(
                rect,
                "Hello",
                &font_info,
                Brush::solid(Color::BLACK),
                100.0,
                Arc::new(ShapedText::empty()),
            )
            .with_shadows(shadows.into());
            tile_cache_key(&Tile {
                id: TileId::new(0),
                layer_id: LayerId::new(0),
                elements: vec![TiledLayoutElement {
                    id: LayoutElementId::new(1),
                    rect,
                    position: crate::common::geo::Coordinate::new(0.0, 0.0),
                    paint_commands: vec![PaintCommand::Text(text)],
                }],
                texture_id: None,
                state: TileState::Dirty,
                rect: Rect::new(0.0, 0.0, 256.0, 256.0),
                bgcolor: None,
            })
        };
        let shadow = |offset_x: f64, blur: f64, color: Color| TextShadow {
            offset_x,
            offset_y: 1.0,
            blur,
            color,
        };
        let none = key(vec![]);
        let one = key(vec![shadow(1.0, 0.0, Color::BLACK)]);
        assert_ne!(none, one);
        assert_ne!(one, key(vec![shadow(2.0, 0.0, Color::BLACK)]));
        assert_ne!(one, key(vec![shadow(1.0, 4.0, Color::BLACK)]));
        assert_ne!(one, key(vec![shadow(1.0, 0.0, Color::RED)]));
        assert_eq!(one, key(vec![shadow(1.0, 0.0, Color::BLACK)]));
    }

    /// A tile whose text changes the colour, thickness or offset of its decorations is painted
    /// again, not served from the cache.
    #[test]
    fn a_text_decoration_is_part_of_the_tile_key() {
        use crate::common::font::{FontAlignment, FontInfo};
        use crate::common::geo::Rect;
        use crate::layering::layer::LayerId;
        use crate::layouter::LayoutElementId;
        use crate::painter::commands::brush::Brush;
        use crate::painter::commands::color::Color;
        use crate::painter::commands::text::{Text, TextDecoration};
        use crate::painter::commands::PaintCommand;
        use crate::tiler::{Tile, TileId, TileState, TiledLayoutElement};
        use gosub_interface::font_system::ShapedText;

        let key = |decoration: TextDecoration| {
            let font_info = FontInfo {
                family: "sans-serif".to_string(),
                size: 16.0,
                weight: 400,
                width: 100,
                slant: 0,
                line_height: None,
                letter_spacing: 0.0,
                alignment: FontAlignment::Start,
                underline: true,
                line_through: false,
                word_break: gosub_interface::style::WordBreak::Normal,
                overflow_wrap: gosub_interface::style::OverflowWrap::Normal,
            };
            let rect = Rect::new(0.0, 0.0, 100.0, 20.0);
            let text = Text::new(
                rect,
                "Hello",
                &font_info,
                Brush::solid(Color::BLACK),
                100.0,
                Arc::new(ShapedText::empty()),
            )
            .with_decoration(decoration);
            tile_cache_key(&Tile {
                id: TileId::new(0),
                layer_id: LayerId::new(0),
                elements: vec![TiledLayoutElement {
                    id: LayoutElementId::new(1),
                    rect,
                    position: crate::common::geo::Coordinate::new(0.0, 0.0),
                    paint_commands: vec![PaintCommand::Text(text)],
                }],
                texture_id: None,
                state: TileState::Dirty,
                rect: Rect::new(0.0, 0.0, 256.0, 256.0),
                bgcolor: None,
            })
        };
        let decoration = |color: Option<Color>, thickness, underline_offset| TextDecoration {
            color,
            thickness,
            underline_offset,
        };
        let auto = key(TextDecoration::default());
        let red = key(decoration(Some(Color::RED), None, None));
        assert_ne!(auto, red);
        assert_ne!(red, key(decoration(Some(Color::BLACK), None, None)));
        assert_ne!(auto, key(decoration(None, Some(3.0), None)));
        assert_ne!(auto, key(decoration(None, None, Some(3.0))));
        assert_ne!(
            key(decoration(None, Some(3.0), None)),
            key(decoration(None, None, Some(3.0)))
        );
        assert_eq!(red, key(decoration(Some(Color::RED), None, None)));
    }
}
