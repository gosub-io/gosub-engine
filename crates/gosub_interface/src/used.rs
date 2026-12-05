//! The used-value stage: what a computed value comes to once layout has decided what it depends
//! on (css-cascade-5 §4.5).
//!
//! The computed style keeps a percentage as a percentage and a `calc()` that mixes one with a
//! length as a sum, because neither has a value before layout knows what it is a percentage of.
//! The functions here finish them. Each takes the basis its property refers to - the containing
//! block, the border box, the font size - since a percentage means something different on each,
//! and nothing here is stored: a used value is worked out where it is read.
//!
//! `currentcolor` is the other value the spec leaves to this stage. On the typed colour fields
//! it is settled when the typed style is built, which gives the same answer: only `color`
//! inherits among them, and the element's own `color` is final by then. A colour read from an
//! untyped value, such as a gradient stop, is resolved through
//! [`CssValue::used_color`](crate::css3::CssValue::used_color).
//!
//! The arithmetic is in `f64`, which is what layout works in.

use crate::affine::Affine;
use crate::style::{
    Anchor, BorderGroup, BoxGroup, LengthPercentage, LengthPercentageAuto, LetterSpacing, TransformFunction,
};

/// A length or percentage in px, a percentage being of `basis`.
#[must_use]
pub fn length(value: LengthPercentage, basis: f64) -> f64 {
    match value {
        LengthPercentage::Px(px) => f64::from(px),
        LengthPercentage::Percent(pct) => basis * f64::from(pct) / 100.0,
        LengthPercentage::Calc { px, percent } => f64::from(px) + basis * f64::from(percent) / 100.0,
    }
}

/// Where an [`Anchor`] puts the start edge of something `extent` long inside a box `box_extent`
/// long. A percentage is of the free space between the two, so it can be negative where the
/// thing placed is the larger.
#[must_use]
pub fn anchor(anchor: Anchor, box_extent: f64, extent: f64) -> f64 {
    let free = box_extent - extent;
    let offset = length(anchor.offset, free);
    if anchor.from_end {
        free - offset
    } else {
        offset
    }
}

/// A length, percentage or `auto` in px; `None` for `auto`.
#[must_use]
pub fn length_auto(value: LengthPercentageAuto, basis: f64) -> Option<f64> {
    match value {
        LengthPercentageAuto::Auto => None,
        LengthPercentageAuto::Px(px) => Some(length(LengthPercentage::Px(px), basis)),
        LengthPercentageAuto::Percent(pct) => Some(length(LengthPercentage::Percent(pct), basis)),
        LengthPercentageAuto::Calc { px, percent } => Some(length(LengthPercentage::Calc { px, percent }, basis)),
    }
}

/// `letter-spacing` in px. A percentage is of the font size (css-text-4 §8.2), and `normal`
/// adds nothing.
#[must_use]
pub fn letter_spacing(value: LetterSpacing, font_size: f64) -> f64 {
    match value {
        LetterSpacing::Normal => 0.0,
        LetterSpacing::Length(length_percentage) => length(length_percentage, font_size),
    }
}

/// One corner's radii: horizontal, then vertical.
pub type CornerRadius = (f64, f64);

/// The four corner radii of a box, top-left, top-right, bottom-right, bottom-left
/// (css-backgrounds-3 §5).
///
/// A percentage is of the box's width for the horizontal radius and of its height for the
/// vertical one, so `50%` on a rectangle is an ellipse. Where two adjacent radii add up to more
/// than the side they share, every radius is scaled down by the same factor until none overlap
/// (§5.5): `border-radius: 9999px`, the usual pill, comes to half the shorter side.
#[must_use]
pub fn border_radii(border: &BorderGroup, width: f64, height: f64) -> [CornerRadius; 4] {
    let corner = |value: LengthPercentage| (length(value, width).max(0.0), length(value, height).max(0.0));
    let radii = [
        corner(border.top_left_radius),
        corner(border.top_right_radius),
        corner(border.bottom_right_radius),
        corner(border.bottom_left_radius),
    ];
    let [tl, tr, br, bl] = radii;
    let fit = |side: f64, sum: f64| if sum > 0.0 { side / sum } else { f64::INFINITY };
    let factor = fit(width, tl.0 + tr.0)
        .min(fit(width, bl.0 + br.0))
        .min(fit(height, tl.1 + bl.1))
        .min(fit(height, tr.1 + br.1));
    if factor < 1.0 {
        radii.map(|(x, y)| (x * factor, y * factor))
    } else {
        radii
    }
}

/// A 4x4 matrix, column by column as `matrix3d()` lists it.
type Matrix4 = [f64; 16];

/// `a` after `b`: a point is mapped by `b` first.
fn multiply(a: &Matrix4, b: &Matrix4) -> Matrix4 {
    let mut out = [0.0; 16];
    for col in 0..4 {
        for row in 0..4 {
            out[col * 4 + row] = (0..4).map(|k| a[k * 4 + row] * b[col * 4 + k]).sum();
        }
    }
    out
}

fn from_affine(m: Affine) -> Matrix4 {
    [
        m.a, m.b, 0.0, 0.0, m.c, m.d, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, m.e, m.f, 0.0, 1.0,
    ]
}

/// One transform function as a 4x4 matrix, for a border box of `width` x `height`.
fn transform_function(function: TransformFunction, width: f64, height: f64) -> Matrix4 {
    let affine = match function {
        TransformFunction::Translate(x, y) => Affine::translate(length(x, width), length(y, height)),
        TransformFunction::Scale(x, y) => Affine::scale(f64::from(x), f64::from(y)),
        TransformFunction::Rotate(degrees) => Affine::rotate(f64::from(degrees)),
        TransformFunction::Skew(x, y) => Affine::skew(f64::from(x), f64::from(y)),
        TransformFunction::Matrix([a, b, c, d, e, f]) => Affine::new(
            f64::from(a),
            f64::from(b),
            f64::from(c),
            f64::from(d),
            f64::from(e),
            f64::from(f),
        ),
        TransformFunction::Translate3d(x, y, z) => {
            let mut m = from_affine(Affine::translate(length(x, width), length(y, height)));
            m[14] = f64::from(z);
            return m;
        }
        TransformFunction::Matrix3d(m) => return m.map(f64::from),
    };
    from_affine(affine)
}

/// The transform of a box whose border box is (x, y, width, height), in the coordinates that box
/// is laid out in: `translate`, `rotate`, `scale`, then the `transform` list, about
/// `transform-origin` (css-transforms-2 §6). Composed in 3D, origin z included, then flattened
/// to the plane by dropping z: 3D rendering itself is not done. `None` when the box has none of them.
#[must_use]
pub fn transform(style: &BoxGroup, (x, y, width, height): (f64, f64, f64, f64)) -> Option<Affine> {
    let list = style.transform.as_deref().unwrap_or_default();
    let functions = [style.translate, style.rotate, style.scale]
        .into_iter()
        .flatten()
        .chain(list.iter().copied());
    let mut matrix: Option<Matrix4> = None;
    for function in functions {
        let m = transform_function(function, width, height);
        matrix = Some(matrix.map_or(m, |matrix| multiply(&matrix, &m)));
    }
    let matrix = matrix?;
    // The origin does not move a pure translation. Going there and back anyway costs the
    // translation its precision against a far origin: `10 - 1e20 + 1e20` is 0.
    if is_translation(&matrix) {
        return Some(flatten(&matrix));
    }
    let (ox, oy, oz) = style.transform_origin;
    let (ox, oy, oz) = (x + length(ox, width), y + length(oy, height), f64::from(oz));
    let to_origin = |x: f64, y: f64, z: f64| {
        let mut m = from_affine(Affine::translate(x, y));
        m[14] = z;
        m
    };
    let m = multiply(&to_origin(ox, oy, oz), &multiply(&matrix, &to_origin(-ox, -oy, -oz)));
    Some(flatten(&m))
}

/// Whether the 4x4 matrix only translates: the identity but for its last column.
fn is_translation(m: &Matrix4) -> bool {
    const IDENTITY: Matrix4 = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];
    m.iter()
        .zip(IDENTITY)
        .enumerate()
        .all(|(i, (value, identity))| matches!(i, 12..=14) || *value == identity)
}

/// The 4x4 matrix on the plane z = 0, dropping the z it maps to. A positive w that is the same
/// all over the plane divides out; one that varies over it is perspective, which is not done.
fn flatten(m: &Matrix4) -> Affine {
    let w = m[15];
    let w = if m[3] == 0.0 && m[7] == 0.0 && w > 0.0 && w.is_finite() {
        w
    } else {
        1.0
    };
    Affine::new(m[0] / w, m[1] / w, m[4] / w, m[5] / w, m[12] / w, m[13] / w)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn border(radius: LengthPercentage) -> BorderGroup {
        BorderGroup {
            top_left_radius: radius,
            top_right_radius: radius,
            bottom_right_radius: radius,
            bottom_left_radius: radius,
            ..(*crate::style::ComputedStyle::default().border).clone()
        }
    }

    #[test]
    fn a_percentage_is_of_its_basis() {
        assert_eq!(length(LengthPercentage::Percent(25.0), 200.0), 50.0);
        assert_eq!(
            length(
                LengthPercentage::Calc {
                    px: 10.0,
                    percent: 50.0
                },
                200.0
            ),
            110.0
        );
        assert_eq!(length_auto(LengthPercentageAuto::Auto, 200.0), None);
        assert_eq!(
            letter_spacing(LetterSpacing::Length(LengthPercentage::Percent(10.0)), 20.0),
            2.0
        );
    }

    /// `50%` on a rectangle is an ellipse, not 50px.
    #[test]
    fn a_percentage_radius_is_of_the_box() {
        let radii = border_radii(&border(LengthPercentage::Percent(50.0)), 200.0, 100.0);
        assert_eq!(radii, [(100.0, 50.0); 4]);
    }

    #[test]
    fn overlapping_radii_scale_down_together() {
        let radii = border_radii(&border(LengthPercentage::Px(9999.0)), 100.0, 30.0);
        assert!(
            radii.iter().all(|&(x, y)| (x - 15.0).abs() < 1e-9 && x == y),
            "{radii:?}"
        );
        // Radii that fit are left alone.
        let radii = border_radii(&border(LengthPercentage::Px(4.0)), 100.0, 30.0);
        assert_eq!(radii, [(4.0, 4.0); 4]);
    }

    fn transformed(functions: &[TransformFunction], origin_x: f32) -> BoxGroup {
        BoxGroup {
            transform: Some(functions.into()),
            transform_origin: (LengthPercentage::Px(origin_x), LengthPercentage::ZERO, 0.0),
            ..(*crate::style::ComputedStyle::default().box_group).clone()
        }
    }

    /// A translation does not depend on the origin, so a far one does not round it away.
    #[test]
    fn a_translation_survives_a_far_origin() {
        let translate = TransformFunction::Translate(LengthPercentage::Px(10.0), LengthPercentage::ZERO);
        let m = transform(&transformed(&[translate], 1e20), (0.0, 0.0, 100.0, 50.0)).expect("a transform");
        assert_eq!(m.apply(0.0, 0.0), (10.0, 0.0));
        // Anything else still turns about the origin.
        let m = transform(
            &transformed(&[TransformFunction::Scale(2.0, 2.0)], 50.0),
            (0.0, 0.0, 100.0, 50.0),
        )
        .expect("a transform");
        assert_eq!(m.apply(50.0, 0.0), (50.0, 0.0));
        assert_eq!(m.apply(0.0, 0.0), (-50.0, 0.0));
    }
}
