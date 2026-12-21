pub mod backend;
pub mod backends;
pub mod compositor;
pub mod render_context;
pub mod render_list;
pub mod tile_composite;
pub mod viewport;

pub use backend::{
    blend_over_argb_u32, CompositorSink, ErasedSurface, ExternalHandle, GpuPixelFormat, PixelFormat, PresentMode,
    RenderBackend, RgbaImage, SurfaceRect, SurfaceSize, WgpuTextureId,
};
pub use compositor::DefaultCompositor;
pub use render_context::RenderContext;
pub use render_list::{Color, DisplayItem, RenderList};
pub use tile_composite::{argb_u32_to_rgba8, composite_tiles, TileTarget};
pub use viewport::{
    default_raster_scale, display_scale, raster_scale, DevicePixelRatio, Viewport, DEVICE_PIXEL_RATIO,
    MAX_RASTER_SCALE, MIN_RASTER_SCALE,
};
