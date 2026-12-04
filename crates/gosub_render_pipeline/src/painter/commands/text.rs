use crate::common::font::FontInfo;
use crate::common::geo::Rect;
use crate::painter::commands::brush::Brush;
use crate::painter::commands::color::Color;
use crate::painter::commands::shadow::blur_reach;
use gosub_interface::font_system::{RunMetrics, ShapedText};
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

/// How the underline and line-through are drawn, from the box they come from. Which of the two
/// are drawn is in `FontInfo`.
#[derive(Clone, Debug, Default)]
pub struct TextDecoration {
    /// `None` draws them with the text's brush.
    pub color: Option<Color>,
    /// In px. `None` takes the font's own thickness.
    pub thickness: Option<f32>,
    /// From the baseline down to the top of the underline, in px. `None` takes the font's own.
    pub underline_offset: Option<f32>,
}

impl TextDecoration {
    /// Where the underline of a run with `metrics` goes: its top, from the baseline, and its
    /// thickness as drawn. A thickness given here is drawn at least one device pixel thick
    /// (`device_px`, in px), the font's at least one px.
    pub fn underline(&self, metrics: &RunMetrics, device_px: f32) -> (f32, f32) {
        let thickness = match self.thickness {
            Some(thickness) => thickness.max(device_px),
            None => metrics.underline_size.max(1.0),
        };
        (self.underline_offset.unwrap_or(metrics.underline_offset), thickness)
    }

    /// The same for the line-through. Another thickness keeps it centred where the font puts it;
    /// `text-underline-offset` does not move it.
    pub fn line_through(&self, metrics: &RunMetrics, device_px: f32) -> (f32, f32) {
        match self.thickness {
            None => (metrics.strikethrough_offset, metrics.strikethrough_size.max(1.0)),
            Some(thickness) => {
                let thickness = thickness.max(device_px);
                let centre = metrics.strikethrough_offset + metrics.strikethrough_size / 2.0;
                (centre - thickness / 2.0, thickness)
            }
        }
    }

    /// How far past its line box the text's lines can paint, at most, at `font_size`. Lines are
    /// placed from the baseline, which is in the box or, when the box is shorter than the shaped
    /// line (`line-height: 0` gives it no height at all), up to a line's height below its top:
    /// less than two font sizes. The font's own metrics are not counted (they were never tiled
    /// for); only a thickness or offset given here is. Where one of the two is the font's, it is
    /// taken as the font size, which no font's metric reaches. The tiler has only the style to go
    /// on; the painters place the lines exactly, see [`Text::glyph_box`].
    pub fn reach(&self, font_size: f32) -> f32 {
        if self.thickness.is_none() && self.underline_offset.is_none() {
            return 0.0;
        }
        let thickness = self.thickness.unwrap_or(font_size).max(1.0);
        let offset = self.underline_offset.unwrap_or(font_size);
        // Below the baseline, above it (a negative offset), or half a line-through either side of
        // its centre. Saturated: two lengths near the largest f32 add up to an infinity.
        let from_baseline = (offset + thickness).max(-offset).max(thickness / 2.0);
        (2.0 * font_size + from_baseline).min(f32::MAX)
    }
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
    /// The colour, thickness and underline offset of the lines `font_info` asks for.
    pub decoration: TextDecoration,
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
            decoration: TextDecoration::default(),
        }
    }

    #[must_use]
    pub fn with_decoration(self, decoration: TextDecoration) -> Self {
        Text { decoration, ..self }
    }

    #[must_use]
    pub fn with_shadows(self, shadows: Arc<[TextShadow]>) -> Self {
        Text { shadows, ..self }
    }

    /// Where the glyphs and decorations can land, shadows left out. Glyphs are placed from the
    /// layout box's origin by the shaped text's own positions, so they reach as far as the shaped
    /// text is wide and tall, not as far as the box (a `line-height: 0` box has no height at all),
    /// and a glyph overhangs its line by up to its font size. The box is widened to the shaped
    /// text and padded by the largest font size in it. A line given its own thickness or offset
    /// can land further out than that, so the lines are added where they are drawn.
    pub fn glyph_box(&self) -> Rect {
        let shaped = &self.shaped;
        let pad = shaped
            .runs
            .iter()
            .map(|run| f64::from(run.font_size))
            .fold(self.font_info.size, f64::max);
        let glyphs = Rect::new(
            self.rect.x - pad,
            self.rect.y - pad,
            self.rect.width.max(f64::from(shaped.width)) + 2.0 * pad,
            self.rect.height.max(f64::from(shaped.height)) + 2.0 * pad,
        );
        self.lines().fold(glyphs, union)
    }

    /// The underline and line-through of each run, where the backends draw them: from the run's
    /// baseline, at least a px thick (no thinner than a device pixel at any scale of 1 or more).
    fn lines(&self) -> impl Iterator<Item = Rect> + '_ {
        let info = &self.font_info;
        self.shaped.runs.iter().flat_map(move |run| {
            let underline = info.underline.then(|| self.decoration.underline(&run.metrics, 1.0));
            let line_through = info
                .line_through
                .then(|| self.decoration.line_through(&run.metrics, 1.0));
            [underline, line_through]
                .into_iter()
                .flatten()
                .map(move |(offset, size)| {
                    Rect::new(
                        self.rect.x + f64::from(run.x),
                        self.rect.y + f64::from(run.baseline + offset),
                        f64::from(run.width),
                        f64::from(size),
                    )
                })
        })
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
        self.shadows
            .iter()
            .fold(self.glyph_box(), |ink, shadow| union(ink, self.shadow_box(shadow)))
    }
}

/// The smallest rect holding both.
fn union(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    let x2 = (a.x + a.width).max(b.x + b.width);
    let y2 = (a.y + a.height).max(b.y + b.height);
    Rect::new(x, y, x2 - x, y2 - y)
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

    const METRICS: RunMetrics = RunMetrics {
        underline_offset: 2.0,
        underline_size: 1.5,
        strikethrough_offset: -6.0,
        strikethrough_size: 1.0,
    };

    #[test]
    fn decorations_take_the_fonts_metrics_by_default() {
        let auto = TextDecoration::default();
        assert_eq!(auto.underline(&METRICS, 1.0), (2.0, 1.5));
        assert_eq!(auto.line_through(&METRICS, 1.0), (-6.0, 1.0));
    }

    #[test]
    fn the_underline_offset_moves_only_the_underline() {
        let below = TextDecoration {
            underline_offset: Some(5.0),
            ..TextDecoration::default()
        };
        assert_eq!(below.underline(&METRICS, 1.0), (5.0, 1.5));
        assert_eq!(below.line_through(&METRICS, 1.0), (-6.0, 1.0));
        let above = TextDecoration {
            underline_offset: Some(-3.0),
            ..TextDecoration::default()
        };
        assert_eq!(above.underline(&METRICS, 1.0), (-3.0, 1.5));
    }

    /// The underline grows down from its offset; the line-through grows both ways from its centre.
    #[test]
    fn the_thickness_applies_to_both_lines() {
        let thick = TextDecoration {
            thickness: Some(4.0),
            underline_offset: Some(1.0),
            ..TextDecoration::default()
        };
        assert_eq!(thick.underline(&METRICS, 1.0), (1.0, 4.0));
        assert_eq!(thick.line_through(&METRICS, 1.0), (-7.5, 4.0));
    }

    /// A line-through thinner than the device pixel it is drawn as stays where the font's is.
    #[test]
    fn a_thin_line_through_keeps_the_fonts_place() {
        let thin = |thickness, device_px| {
            TextDecoration {
                thickness: Some(thickness),
                ..TextDecoration::default()
            }
            .line_through(&METRICS, device_px)
        };
        assert_eq!(thin(0.0, 1.0), (-6.0, 1.0));
        assert_eq!(thin(0.4, 1.0), (-6.0, 1.0));
        assert_eq!(thin(-4.0, 1.0), (-6.0, 1.0));
        // At 2x a device pixel is half a px: 0.5px is drawn as asked, 0.4px as 0.5px.
        assert_eq!(thin(0.5, 0.5), (-5.75, 0.5));
        assert_eq!(thin(0.4, 0.5), (-5.75, 0.5));
    }

    /// A thickness given is drawn at least a device pixel thick; the font's, at least a px, as
    /// it always was.
    #[test]
    fn a_thin_line_is_one_device_pixel() {
        let thin = TextDecoration {
            thickness: Some(0.25),
            ..TextDecoration::default()
        };
        assert_eq!(thin.underline(&METRICS, 0.5), (2.0, 0.5));
        assert_eq!(thin.underline(&METRICS, 1.0), (2.0, 1.0));
        let font = RunMetrics {
            underline_size: 0.4,
            strikethrough_size: 0.4,
            ..METRICS
        };
        let auto = TextDecoration::default();
        assert_eq!(auto.underline(&font, 0.5), (2.0, 1.0));
        assert_eq!(auto.line_through(&font, 0.5), (-6.0, 1.0));
    }

    /// The reach covers every line `underline` and `line_through` can place from a baseline
    /// up to two font sizes below the box top, whichever way the offset points.
    #[test]
    fn the_reach_covers_the_lines() {
        let reach = |thickness, underline_offset| {
            TextDecoration {
                color: None,
                thickness,
                underline_offset,
            }
            .reach(16.0)
        };
        assert_eq!(reach(None, None), 0.0, "the font's lines are not counted");
        // Two font sizes for where the baseline can be, plus the line from the baseline.
        assert_eq!(reach(Some(12.0), Some(8.0)), 52.0);
        assert_eq!(reach(Some(4.0), Some(-40.0)), 72.0);
        assert_eq!(reach(Some(30.0), Some(-2.0)), 60.0);
        assert_eq!(
            reach(None, Some(5.0)),
            53.0,
            "the font's thickness, at most the font size"
        );
        assert_eq!(reach(Some(3.0), None), 51.0, "the font's offset, at most the font size");
        assert_eq!(reach(Some(f32::MAX), Some(f32::MAX)), f32::MAX, "never an infinity");
    }

    /// A line moved or thickened past the glyphs' padding is still in the glyph box, and so in
    /// its shadows' boxes, where the backends draw it; a line not asked for is not.
    #[test]
    fn the_glyph_box_takes_in_the_lines() {
        use gosub_interface::font::{FontBlob, FontStyle};
        use gosub_interface::font_system::{FontStretch, FontWeight, ResolvedFont, ShapedRun};

        let run = ShapedRun {
            font: ResolvedFont {
                family: "sans-serif".to_string(),
                style: FontStyle::Normal,
                weight: FontWeight::default(),
                stretch: FontStretch::default(),
                blob: FontBlob::new(Arc::new(Vec::<u8>::new()), 0),
            },
            font_size: 16.0,
            x: 4.0,
            baseline: 12.0,
            width: 40.0,
            metrics: METRICS,
            glyphs: vec![],
        };
        let shaped = ShapedText {
            runs: vec![run],
            width: 50.0,
            height: 20.0,
            ..ShapedText::empty()
        };
        let lined = |underline, line_through, thickness, underline_offset| {
            let mut t = text(Rect::new(10.0, 10.0, 40.0, 0.0), shaped.clone(), vec![]);
            t.font_info.underline = underline;
            t.font_info.line_through = line_through;
            t.with_decoration(TextDecoration {
                color: None,
                thickness,
                underline_offset,
            })
        };
        // The font's lines are inside the padding: the box of `ink_is_measured_from_the_glyphs_not_the_box`.
        assert_eq!(
            xywh(lined(true, true, None, None).glyph_box()),
            (-6.0, -6.0, 82.0, 52.0)
        );
        // The underline's top 100px below the baseline at 22, 8px thick.
        assert_eq!(
            xywh(lined(true, false, Some(8.0), Some(100.0)).glyph_box()),
            (-6.0, -6.0, 82.0, 136.0)
        );
        // 100px above it.
        assert_eq!(
            xywh(lined(true, false, None, Some(-100.0)).glyph_box()),
            (-6.0, -78.0, 82.0, 124.0)
        );
        // A 200px line-through, centred on the font's at 16.5.
        assert_eq!(
            xywh(lined(false, true, Some(200.0), None).glyph_box()),
            (-6.0, -83.5, 82.0, 200.0)
        );
        assert_eq!(
            xywh(lined(false, false, Some(8.0), Some(100.0)).glyph_box()),
            (-6.0, -6.0, 82.0, 52.0),
            "no lines asked for"
        );

        let shadow = TextShadow {
            offset_x: 0.0,
            offset_y: 10.0,
            blur: 0.0,
            color: Color::RED,
        };
        let t = lined(true, false, Some(8.0), Some(100.0)).with_shadows(vec![shadow.clone()].into());
        assert_eq!(xywh(t.shadow_box(&shadow)), (-6.0, 4.0, 82.0, 136.0));
        assert_eq!(xywh(t.ink_rect()), (-6.0, -6.0, 82.0, 146.0));
    }
}
