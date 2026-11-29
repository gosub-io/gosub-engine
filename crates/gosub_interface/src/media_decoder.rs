//! Decoding an image somewhere other than here.

use std::fmt;

/// A decoded raster image in the one form that survives a process boundary:
/// dimensions plus tightly packed RGBA8.
#[derive(Clone)]
pub struct RasterImage {
    pub width: u32,
    pub height: u32,
    /// The size it lays out at: larger than `width`x`height` when the decoder
    /// kept fewer pixels than the image has, to bound memory.
    pub intrinsic_width: u32,
    pub intrinsic_height: u32,
    /// What the image gave of its own size, when that is less than a raster's: an SVG without
    /// `width` or `height`. `None` means the intrinsic size is the natural size.
    pub natural: Option<NaturalSize>,
    /// Exactly `width * height * 4` bytes. Callers must verify this rather than
    /// trust it - the producer may be a compromised decoder.
    pub rgba: bytes::Bytes,
}

impl fmt::Debug for RasterImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RasterImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("intrinsic", &(self.intrinsic_width, self.intrinsic_height))
            .field("bytes", &self.rgba.len())
            .finish()
    }
}

/// What an image says about its own size (css-images-3 §4.1). A raster image has a natural
/// width, height and ratio; an SVG may give any of them, or none.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct NaturalSize {
    pub width: Option<f32>,
    pub height: Option<f32>,
    /// Width over height.
    pub ratio: Option<f32>,
}

impl NaturalSize {
    /// The natural size of an image that has both dimensions.
    pub fn of(width: f32, height: f32) -> Self {
        Self {
            width: Some(width),
            height: Some(height),
            ratio: (width > 0.0 && height > 0.0).then_some(width / height),
        }
    }

    /// The concrete size the default sizing algorithm gives when nothing specifies a size
    /// (css-images-3 §5.3), against the `default` object size.
    pub fn concrete(&self, default: (f32, f32)) -> (f32, f32) {
        match (self.width, self.height, self.ratio) {
            (Some(width), Some(height), _) => (width, height),
            (Some(width), None, Some(ratio)) => (width, width / ratio),
            (None, Some(height), Some(ratio)) => (height * ratio, height),
            (Some(width), None, None) => (width, default.1),
            (None, Some(height), None) => (default.0, height),
            // A contain constraint: the largest box of that ratio that fits.
            (None, None, Some(ratio)) if default.0 > default.1 * ratio => (default.1 * ratio, default.1),
            (None, None, Some(ratio)) => (default.0, default.0 / ratio),
            (None, None, None) => default,
        }
    }
}

/// What a decoder made of the input. Vector formats come back rasterized at
/// their intrinsic size: a parsed tree does not cross a process boundary, and
/// the caller must not parse untrusted bytes itself.
#[derive(Debug, Clone)]
pub enum BrokeredDecode {
    Raster(RasterImage),
}

/// Why a decode produced nothing.
#[derive(Debug, Clone)]
pub enum DecodeError {
    /// The bytes are not an image, or not one this decoder understands.
    Unsupported(String),
    /// Decoding was attempted and failed.
    Failed(String),
    /// The decoder did not finish in time and was abandoned. Distinct from
    /// [`Failed`](DecodeError::Failed) because it usually means a hostile or
    /// pathological input rather than a merely malformed one.
    TimedOut,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::Unsupported(why) => write!(f, "unsupported image: {why}"),
            DecodeError::Failed(why) => write!(f, "decode failed: {why}"),
            DecodeError::TimedOut => write!(f, "decode timed out"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Decodes image bytes on the caller's behalf.
pub trait ImageDecoder: Send + Sync + fmt::Debug {
    /// Decode `bytes`. `mime` is a hint from the response and may be absent or
    /// wrong; a decoder is expected to sniff rather than trust it.
    fn decode(&self, mime: Option<&str>, bytes: &[u8]) -> Result<BrokeredDecode, DecodeError>;

    /// The intrinsic size of `bytes` without decoding the pixels, from the
    /// same place `decode` would run: header parsing is decoding too.
    fn dimensions(&self, mime: Option<&str>, bytes: &[u8]) -> Result<(u32, u32), DecodeError>;
}

#[cfg(test)]
mod tests {
    use super::NaturalSize;

    fn size(width: Option<f32>, height: Option<f32>, ratio: Option<f32>) -> NaturalSize {
        NaturalSize { width, height, ratio }
    }

    #[test]
    fn the_default_sizing_algorithm_fills_in_what_the_image_does_not_give() {
        let em = (16.0, 16.0);
        assert_eq!(NaturalSize::of(14.0, 8.0).concrete(em), (14.0, 8.0));
        assert_eq!(size(Some(48.0), None, Some(2.0)).concrete(em), (48.0, 24.0));
        assert_eq!(size(None, Some(10.0), Some(2.0)).concrete(em), (20.0, 10.0));
        assert_eq!(size(Some(20.0), None, None).concrete(em), (20.0, 16.0));
        assert_eq!(size(None, Some(20.0), None).concrete(em), (16.0, 20.0));
        assert_eq!(size(None, None, Some(1.0)).concrete(em), (16.0, 16.0));
        assert_eq!(size(None, None, Some(2.0)).concrete(em), (16.0, 8.0));
        assert_eq!(size(None, None, Some(0.5)).concrete(em), (8.0, 16.0));
        assert_eq!(size(None, None, Some(2.0)).concrete((40.0, 10.0)), (20.0, 10.0));
        assert_eq!(size(None, None, None).concrete(em), (16.0, 16.0));
    }
}
