use crate::render::backend::{SurfaceRect, SurfaceSize};

/// Process-wide device-pixel ratio, set once by the host display thread (GTK/winit)
/// before rendering begins. A tab draws at it until its host gives it a scale of its own
/// (`TabCommand::SetDisplayScale`), which need not be a whole number.
pub static DEVICE_PIXEL_RATIO: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// The least a tab is rasterized at, in device px per CSS px: a page zoomed out to 25% on a 1x
/// screen.
pub const MIN_RASTER_SCALE: f64 = 0.25;

/// The most a tab is rasterized at. Tile memory grows with the square of the scale; a page shown
/// larger than this is drawn at it and scaled up by the host.
pub const MAX_RASTER_SCALE: f64 = 4.0;

/// `scale` as a tab is rasterized at it: within [`MIN_RASTER_SCALE`]..=[`MAX_RASTER_SCALE`], and
/// 1 when it is not a finite number.
pub fn raster_scale(scale: f64) -> f64 {
    if scale.is_finite() {
        scale.clamp(MIN_RASTER_SCALE, MAX_RASTER_SCALE)
    } else {
        1.0
    }
}

/// `scale` as a tab is shown at it: itself when it is a finite number above 0, else 1. Not held
/// to the raster range: the page sees it as its device pixel ratio, and a page fitted to a
/// screen narrower than its layout is drawn at it times the fit, which may bring it back in.
pub fn display_scale(scale: f64) -> f64 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

/// The scale a tab with none of its own is rasterized at: [`DEVICE_PIXEL_RATIO`].
pub fn default_raster_scale() -> f64 {
    raster_scale(f64::from(
        DEVICE_PIXEL_RATIO.load(std::sync::atomic::Ordering::Relaxed).max(1),
    ))
}

#[derive(Debug, Copy, Clone)]
pub struct DevicePixelRatio(pub f64);

/// Viewport definition for rendering.
///
/// A [`Viewport`] describes the rectangular region of a page that should be
/// rendered, defined by its top-left corner `(x, y)` and pixel `width`/`height`.
#[derive(Clone, Eq, PartialEq, Copy, serde::Serialize, serde::Deserialize)]
pub struct Viewport {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Fallback viewport used when an embedder creates a tab before its window has a real
/// allocation. It must never be zero-sized: a zero width makes the layouter fall back to
/// `MAX_CONTENT` (an unwrapped, arbitrarily wide page) and collapses the painter's page rect
/// to a degenerate zero-width envelope, which rasterizes only the single tile column at x=0.
pub const FALLBACK_VIEWPORT: Viewport = Viewport {
    x: 0,
    y: 0,
    width: 1280,
    height: 800,
};

/// Deliberately NOT `#[derive(Default)]`: a zero-sized viewport is never a usable value here
/// (see [`FALLBACK_VIEWPORT`]), and deriving it made `unwrap_or_default()` silently produce one.
impl Default for Viewport {
    fn default() -> Self {
        FALLBACK_VIEWPORT
    }
}

impl std::fmt::Debug for Viewport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Viewport {{ x: {}, y: {}, width: {}, height: {} }}",
            self.x, self.y, self.width, self.height
        )
    }
}

impl Viewport {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self { x, y, width, height }
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
    }

    pub fn translate(&mut self, x: i32, y: i32) {
        self.x = x;
        self.y = y;
    }

    pub fn aspect_ratio(&self) -> f32 {
        if self.height == 0 {
            0.0
        } else {
            self.width as f32 / self.height as f32
        }
    }

    pub fn as_size(&self) -> SurfaceSize {
        SurfaceSize {
            width: self.width,
            height: self.height,
        }
    }

    pub fn to_surface_rect(self, dpr: DevicePixelRatio) -> SurfaceRect {
        let fx = ((self.x as f64) * dpr.0).round();
        let fy = ((self.y as f64) * dpr.0).round();
        let fw = ((self.width as f64) * dpr.0).round().clamp(1.0, u32::MAX as f64);
        let fh = ((self.height as f64) * dpr.0).round().clamp(1.0, u32::MAX as f64);

        SurfaceRect {
            x: fx as i32,
            y: fy as i32,
            width: fw as u32,
            height: fh as u32,
        }
    }

    pub fn to_surface_size(self, dpr: DevicePixelRatio) -> SurfaceSize {
        let w = ((self.width as f64) * dpr.0).round().clamp(1.0, u32::MAX as f64) as u32;
        let h = ((self.height as f64) * dpr.0).round().clamp(1.0, u32::MAX as f64) as u32;
        SurfaceSize { width: w, height: h }
    }
}

#[cfg(test)]
mod raster_scale_tests {
    use super::*;

    #[test]
    fn a_raster_scale_is_held_to_its_range() {
        assert_eq!(raster_scale(1.5), 1.5);
        assert_eq!(raster_scale(0.1), MIN_RASTER_SCALE);
        assert_eq!(raster_scale(9.0), MAX_RASTER_SCALE);
        assert_eq!(raster_scale(-2.0), MIN_RASTER_SCALE);
        assert_eq!(raster_scale(f64::NAN), 1.0);
        assert_eq!(raster_scale(f64::INFINITY), 1.0);
    }

    #[test]
    fn a_display_scale_is_any_scale_above_0() {
        assert_eq!(display_scale(6.0), 6.0);
        assert_eq!(display_scale(0.1), 0.1);
        assert_eq!(display_scale(0.0), 1.0);
        assert_eq!(display_scale(-2.0), 1.0);
        assert_eq!(display_scale(f64::NAN), 1.0);
        assert_eq!(display_scale(f64::INFINITY), 1.0);
    }
}
