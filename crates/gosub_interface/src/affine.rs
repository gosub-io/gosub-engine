//! A 2D affine transform, as CSS writes one in `matrix(a, b, c, d, e, f)`: a point (x, y) maps
//! to (a x + c y + e, b x + d y + f) (css-transforms-1 §14).

/// The matrix `[a c e; b d f; 0 0 1]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Affine {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub e: f64,
    pub f: f64,
}

impl Affine {
    #[must_use]
    pub const fn new(a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) -> Self {
        Self { a, b, c, d, e, f }
    }

    #[must_use]
    pub const fn translate(x: f64, y: f64) -> Self {
        Self::new(1.0, 0.0, 0.0, 1.0, x, y)
    }

    #[must_use]
    pub const fn scale(x: f64, y: f64) -> Self {
        Self::new(x, 0.0, 0.0, y, 0.0, 0.0)
    }

    /// Clockwise in screen space (y down), as CSS `rotate()` turns.
    #[must_use]
    pub fn rotate(degrees: f64) -> Self {
        let (sin, cos) = degrees.to_radians().sin_cos();
        Self::new(cos, sin, -sin, cos, 0.0, 0.0)
    }

    #[must_use]
    pub fn skew(x_degrees: f64, y_degrees: f64) -> Self {
        Self::new(
            1.0,
            y_degrees.to_radians().tan(),
            x_degrees.to_radians().tan(),
            1.0,
            0.0,
            0.0,
        )
    }

    /// `self` after `then`: a point is mapped by `then` first. CSS lists compose this way, the
    /// rightmost function applying to the point first.
    #[must_use]
    pub fn then(self, then: Affine) -> Self {
        let s = self;
        let t = then;
        Self::new(
            s.a * t.a + s.c * t.b,
            s.b * t.a + s.d * t.b,
            s.a * t.c + s.c * t.d,
            s.b * t.c + s.d * t.d,
            s.a * t.e + s.c * t.f + s.e,
            s.b * t.e + s.d * t.f + s.f,
        )
    }

    #[must_use]
    pub fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (self.a * x + self.c * y + self.e, self.b * x + self.d * y + self.f)
    }

    /// The inverse, or `None` when the transform flattens the plane to a line or a point.
    #[must_use]
    pub fn invert(&self) -> Option<Self> {
        let det = self.a * self.d - self.b * self.c;
        if det == 0.0 || !det.is_finite() {
            return None;
        }
        let (a, b, c, d) = (self.d / det, -self.b / det, -self.c / det, self.a / det);
        let inverse = Self::new(a, b, c, d, -(a * self.e + c * self.f), -(b * self.e + d * self.f));
        // A determinant near zero can leave a finite matrix whose inverse overflows.
        [inverse.a, inverse.b, inverse.c, inverse.d, inverse.e, inverse.f]
            .iter()
            .all(|v| v.is_finite())
            .then_some(inverse)
    }

    /// The bounding box, as (x, y, width, height), of the rect (x, y, width, height) once mapped.
    #[must_use]
    pub fn bounds(&self, x: f64, y: f64, width: f64, height: f64) -> (f64, f64, f64, f64) {
        let corners = [
            self.apply(x, y),
            self.apply(x + width, y),
            self.apply(x, y + height),
            self.apply(x + width, y + height),
        ];
        let (mut left, mut top) = corners[0];
        let (mut right, mut bottom) = corners[0];
        for (cx, cy) in corners {
            left = left.min(cx);
            top = top.min(cy);
            right = right.max(cx);
            bottom = bottom.max(cy);
        }
        (left, top, right - left, bottom - top)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: (f64, f64), b: (f64, f64)) -> bool {
        (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() < 1e-9
    }

    #[test]
    fn the_rightmost_applies_first() {
        // translate(10, 0) rotate(90deg): the point turns about the origin, then moves.
        let m = Affine::translate(10.0, 0.0).then(Affine::rotate(90.0));
        assert!(close(m.apply(1.0, 0.0), (10.0, 1.0)));
    }

    #[test]
    fn invert_undoes_the_transform() {
        let m = Affine::translate(5.0, -3.0)
            .then(Affine::rotate(30.0))
            .then(Affine::scale(2.0, 0.5))
            .then(Affine::skew(10.0, 0.0));
        let inv = m.invert().expect("invertible");
        let (x, y) = m.apply(7.0, 11.0);
        assert!(close(inv.apply(x, y), (7.0, 11.0)));
        assert_eq!(Affine::scale(0.0, 1.0).invert(), None);
    }

    /// A determinant that is not zero but so small its inverse overflows has no usable inverse.
    #[test]
    fn an_inverse_that_overflows_is_none() {
        assert_eq!(Affine::new(1e-160, 0.0, 0.0, 1e-160, 1e200, 0.0).invert(), None);
        assert_eq!(Affine::scale(1e-310, 1.0).invert(), None);
        assert!(Affine::scale(1e-100, 1e-100).invert().is_some());
    }

    #[test]
    fn bounds_of_a_rotated_square() {
        let (x, y, w, h) = Affine::rotate(45.0).bounds(-1.0, -1.0, 2.0, 2.0);
        let r = 2f64.sqrt();
        assert!(close((x, y), (-r, -r)) && close((w, h), (2.0 * r, 2.0 * r)));
    }
}
