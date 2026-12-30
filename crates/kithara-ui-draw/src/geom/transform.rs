use super::point::Pt;

/// A toolkit-neutral affine transform.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transform {
    pub dx: f32,
    pub dy: f32,
    pub xx: f32,
    pub xy: f32,
    pub yx: f32,
    pub yy: f32,
}

impl Transform {
    /// The identity transform.
    pub const IDENTITY: Self = Self {
        xx: 1.0,
        xy: 0.0,
        yx: 0.0,
        yy: 1.0,
        dx: 0.0,
        dy: 0.0,
    };

    /// How far from square a transform's axes can sit and still be treated as
    /// a similarity. Loose enough to survive `sin_cos` on a degree that has no
    /// exact float, tight enough that a deliberate squash is never mistaken
    /// for one.
    const SQUARE: f32 = 1.0e-4;

    /// Sends a point through this transform.
    #[must_use]
    pub const fn apply(self, point: Pt) -> Pt {
        Pt {
            x: self.xx * point.x + self.xy * point.y + self.dx,
            y: self.yx * point.x + self.yy * point.y + self.dy,
        }
    }

    /// Whether this keeps the axes where they are, so an axis-aligned
    /// rectangle stays one.
    #[must_use]
    pub fn is_axis_aligned(self) -> bool {
        self.xy == 0.0 && self.yx == 0.0
    }

    /// Whether this moves nothing, so a caller can skip the work entirely.
    #[must_use]
    pub fn is_identity(self) -> bool {
        self == Self::IDENTITY
    }

    /// Whether every point this lands on came from exactly one point, so a
    /// point on screen names one point of what was drawn.
    ///
    /// A transform that flattens onto a line or a point, or that carries a
    /// non-finite coefficient, has no inverse to answer with.
    #[must_use]
    pub fn is_invertible(self) -> bool {
        self.xx.mul_add(self.yy, -(self.xy * self.yx)).is_normal()
            && [self.dx, self.dy].iter().all(|offset| offset.is_finite())
    }

    /// How much this scales a length: the square root of how much it scales an
    /// area.
    ///
    /// Matches the single similarity factor. For non-uniform scale, it stands
    /// in as pen width because a stroke has only one width.
    #[must_use]
    pub fn length_scale(self) -> f32 {
        self.xx.mul_add(self.yy, -(self.xy * self.yx)).abs().sqrt()
    }

    /// Creates a rotation about the origin, in radians.
    ///
    /// Positive turns clockwise, because y grows downward on a screen.
    #[must_use]
    pub fn rotate(radians: f32) -> Self {
        let (sin, cos) = radians.sin_cos();
        Self {
            xx: cos,
            xy: -sin,
            yx: sin,
            yy: cos,
            dx: 0.0,
            dy: 0.0,
        }
    }

    /// Creates a scale about the origin.
    #[must_use]
    pub const fn scale(factor: Pt) -> Self {
        Self {
            xx: factor.x,
            yy: factor.y,
            ..Self::IDENTITY
        }
    }

    /// The single factor this scales lengths by, when it scales them equally
    /// in every direction.
    ///
    /// A circle stays a circle and a corner radius stays one radius only under
    /// such a transform; anything else has to become an outline.
    #[must_use]
    pub fn similarity(self) -> Option<f32> {
        let scale = self.xx.hypot(self.yx);
        let square = (self.xy.hypot(self.yy) - scale).abs() <= scale * Self::SQUARE
            && self.xx.mul_add(self.xy, self.yx * self.yy).abs() <= scale * scale * Self::SQUARE;
        (square && scale > 0.0).then_some(scale)
    }

    /// Applies this transform, then `next`.
    ///
    /// Written in the order a reader follows a point through, rather than the
    /// order a matrix product is written in: `a.then(b)` is `b * a`.
    #[must_use]
    pub const fn then(self, next: Self) -> Self {
        Self {
            xx: next.xx * self.xx + next.xy * self.yx,
            xy: next.xx * self.xy + next.xy * self.yy,
            yx: next.yx * self.xx + next.yy * self.yx,
            yy: next.yx * self.xy + next.yy * self.yy,
            dx: next.xx * self.dx + next.xy * self.dy + next.dx,
            dy: next.yx * self.dx + next.yy * self.dy + next.dy,
        }
    }

    #[must_use]
    pub const fn translate(offset: Pt) -> Self {
        Self {
            dx: offset.x,
            dy: offset.y,
            ..Self::IDENTITY
        }
    }

    /// Maps a displayed point back into local space.
    #[must_use]
    pub fn unapply(self, point: Pt) -> Option<Pt> {
        if !self.is_invertible() {
            return None;
        }
        let x = point.x - self.dx;
        let y = point.y - self.dy;
        let det = self.xx.mul_add(self.yy, -(self.xy * self.yx));
        Some(Pt {
            x: self.yy.mul_add(x, -(self.xy * y)) / det,
            y: self.xx.mul_add(y, -(self.yx * x)) / det,
        })
    }
}

impl Default for Transform {
    fn default() -> Self {
        Self::IDENTITY
    }
}
