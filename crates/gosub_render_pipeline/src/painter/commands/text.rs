use crate::common::font::FontInfo;
use crate::common::geo::Rect;
use crate::painter::commands::brush::Brush;
use crate::painter::commands::color::Color;
use crate::painter::commands::shadow::blur_reach;
use gosub_interface::font_system::ShapedText;
use std::sync::Arc;

/// One `text-shadow`, its colour resolved. The lengths are px.
#[derive(Clone, Debug)]
pub struct TextShadow {
    pub offset_x: f64,
    pub offset_y: f64,
    /// The blur radius; the Gaussian's standard deviation is half of it, as for `box-shadow`.
    pub blur: f64,
    pub color: Color,
}

#[derive(Clone, Debug)]
pub struct Text {
    pub rect: Rect,
    pub font_info: FontInfo,
    /// Shared for the same reason as `shaped`: the painter hands each tile a clone.
    pub text: Arc<str>,
    pub brush: Brush,
    /// Word-wrap limit (CSS px) the layouter used. Renderers must prefer this over `rect.width`
    /// to avoid metric-mismatch wrapping.
    pub available_width: f64,
    /// Shaped by the same `FontSystem` instance the layouter measured with, so painted glyphs are
    /// by construction the measured ones. Glyph-based rasterizers paint these runs; engine-native
    /// ones (Pango, Parley, Skia textlayout) re-shape from `text` + `font_info` and ignore this.
    ///
    /// Shared: an element straddling tiles hands the same runs to each of them, and the painter's
    /// shape cache hands them to the next pass as well.
    pub shaped: Arc<ShapedText>,
    /// Painted under the text, glyphs and decorations alike, last first: the first is on top.
    pub shadows: Arc<[TextShadow]>,
}

impl Text {
    pub fn new(
        rect: Rect,
        text: &str,
        font_info: &FontInfo,
        brush: Brush,
        available_width: f64,
        shaped: Arc<ShapedText>,
    ) -> Self {
        Text {
            rect,
            text: Arc::from(text),
            font_info: font_info.clone(),
            brush,
            available_width,
            shaped,
            shadows: Arc::new([]),
        }
    }

    #[must_use]
    pub fn with_shadows(self, shadows: Arc<[TextShadow]>) -> Self {
        Text { shadows, ..self }
    }

    /// Where the glyphs and decorations can land, shadows left out. Glyphs are placed from the
    /// layout box's origin by the shaped text's own positions, so they reach as far as the shaped
    /// text is wide and tall, not as far as the box (a `line-height: 0` box has no height at all),
    /// and a glyph overhangs its line by up to its font size. The box is widened to the shaped
    /// text and padded by the largest font size in it.
    pub fn glyph_box(&self) -> Rect {
        let shaped = &self.shaped;
        let pad = shaped
            .runs
            .iter()
            .map(|run| f64::from(run.font_size))
            .fold(self.font_info.size, f64::max);
        Rect::new(
            self.rect.x - pad,
            self.rect.y - pad,
            self.rect.width.max(f64::from(shaped.width)) + 2.0 * pad,
            self.rect.height.max(f64::from(shaped.height)) + 2.0 * pad,
        )
    }

    /// Where one shadow can land: the glyph box moved by its offset and grown by its blur.
    pub fn shadow_box(&self, shadow: &TextShadow) -> Rect {
        let g = self.glyph_box();
        let reach = blur_reach(shadow.blur / 2.0);
        Rect::new(
            g.x + shadow.offset_x - reach,
            g.y + shadow.offset_y - reach,
            g.width + 2.0 * reach,
            g.height + 2.0 * reach,
        )
    }

    /// Where the command paints anything: the glyph box and every shadow's box.
    pub fn ink_rect(&self) -> Rect {
        self.shadows.iter().fold(self.glyph_box(), |ink, shadow| {
            let r = self.shadow_box(shadow);
            let (x, y) = (ink.x.min(r.x), ink.y.min(r.y));
            let x2 = (ink.x + ink.width).max(r.x + r.width);
            let y2 = (ink.y + ink.height).max(r.y + r.height);
            Rect::new(x, y, x2 - x, y2 - y)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::font::FontAlignment;

    fn text(rect: Rect, shaped: ShapedText, shadows: Vec<TextShadow>) -> Text {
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
        Text::new(
            rect,
            "Hello",
            &font_info,
            Brush::solid(Color::BLACK),
            100.0,
            Arc::new(shaped),
        )
        .with_shadows(shadows.into())
    }

    fn xywh(r: Rect) -> (f64, f64, f64, f64) {
        (r.x, r.y, r.width, r.height)
    }

    /// A box with no height (`line-height: 0`) still has glyphs as tall as the shaped text, and
    /// its shadows are measured from those, not from the box.
    #[test]
    fn ink_is_measured_from_the_glyphs_not_the_box() {
        let shaped = ShapedText {
            width: 50.0,
            height: 20.0,
            ..ShapedText::empty()
        };
        let shadow = TextShadow {
            offset_x: 0.0,
            offset_y: 100.0,
            blur: 4.0,
            color: Color::RED,
        };
        let t = text(Rect::new(10.0, 10.0, 40.0, 0.0), shaped, vec![shadow.clone()]);
        // The shaped 50x20, padded by the 16px font size on each side.
        assert_eq!(xywh(t.glyph_box()), (-6.0, -6.0, 82.0, 52.0));
        // Moved 100px down and grown by the blur's reach, 3 sigma = 6px.
        assert_eq!(xywh(t.shadow_box(&shadow)), (-12.0, 88.0, 94.0, 64.0));
        assert_eq!(xywh(t.ink_rect()), (-12.0, -6.0, 94.0, 158.0));
    }

    #[test]
    fn ink_takes_in_every_shadow() {
        let shadow = |offset_x, offset_y| TextShadow {
            offset_x,
            offset_y,
            blur: 0.0,
            color: Color::RED,
        };
        let rect = Rect::new(0.0, 0.0, 100.0, 20.0);
        let plain = text(rect, ShapedText::empty(), vec![]);
        assert_eq!(xywh(plain.ink_rect()), xywh(plain.glyph_box()));
        let t = text(rect, ShapedText::empty(), vec![shadow(-30.0, 0.0), shadow(0.0, 40.0)]);
        assert_eq!(xywh(t.ink_rect()), (-46.0, -16.0, 162.0, 92.0));
    }
}
