use std::cmp::Ordering;

use num_traits::{Float, cast::AsPrimitive};
use thiserror::Error;

use crate::{
    draw::{DrawListBuilder, Rect, Rgba},
    interact::recognizers::Edge,
    render::Skin,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Source {
    pub key: u64,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Band {
    Fade,
    Trim,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handle {
    pub band: Band,
    pub edge: Edge,
}

impl Handle {
    pub(super) const ORDER: [Self; 4] = [
        Self {
            band: Band::Fade,
            edge: Edge::Min,
        },
        Self {
            band: Band::Fade,
            edge: Edge::Max,
        },
        Self {
            band: Band::Trim,
            edge: Edge::Min,
        },
        Self {
            band: Band::Trim,
            edge: Edge::Max,
        },
    ];

    pub(super) const fn index(self) -> usize {
        match self.edge {
            Edge::Min => 0,
            Edge::Max => 1,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match (self.band, self.edge) {
            (Band::Fade, Edge::Min) => "Fade start",
            (Band::Fade, Edge::Max) => "Fade end",
            (Band::Trim, Edge::Min) => "Trim start",
            (Band::Trim, Edge::Max) => "Trim end",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Change {
    pub handle: Handle,
    pub source: Source,
    pub pair: [f64; 2],
}

/// A commit requests acceptance. Only the caller replaces the accepted region.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Edit {
    Preview(Change),
    Commit(Change),
    Cancel(Source, Handle),
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    #[error("invalid grid or snap radius")]
    Grid,
    #[error("invalid source extent")]
    Extent,
    #[error("invalid trim interval")]
    Trim,
    #[error("invalid fade projection")]
    Fade,
    #[error("invalid step")]
    Step,
    #[error("invalid visible interval or cursor")]
    Axis,
    #[error("stale source revision")]
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Axis {
    pub(crate) viewport: [f64; 2],
    pub(super) position: f64,
}

impl Axis {
    /// # Errors
    /// Reject a nonfinite cursor or a nonfinite or empty viewport.
    pub fn new(viewport: [f64; 2], position: f64) -> Result<Self, Error> {
        if !valid(viewport) || !position.is_finite() {
            return Err(Error::Axis);
        }
        Ok(Self { viewport, position })
    }

    pub(super) fn check(self, extent: [f64; 2]) -> Result<(), Error> {
        let [a, b] = extent;
        if !valid(extent) {
            return Err(Error::Extent);
        }
        if self.viewport[0] < a || self.viewport[1] > b || !(a..=b).contains(&self.position) {
            return Err(Error::Axis);
        }
        Ok(())
    }

    #[must_use]
    pub fn cursor(self, bounds: Rect) -> f32 {
        self.x(bounds, self.position)
    }

    pub(super) fn nearest_edge(
        self,
        bounds: Rect,
        x: f32,
        [left, right]: [f64; 2],
        focus: Option<Edge>,
    ) -> Edge {
        if left == right {
            return focus.unwrap_or(Edge::Min);
        }
        let ([a, b], w) = (self.viewport, bounds.w);
        let mut diff = Exact::ZERO;
        diff.add(true, 2., w, a);
        diff.add_disp(true, 2., bounds, x, [a, b]);
        diff.add(false, 1., w, left);
        diff.add(false, 1., w, right);
        match cmp_limbs(&diff.pos, &diff.neg) {
            Ordering::Less => Edge::Min,
            Ordering::Greater => Edge::Max,
            Ordering::Equal => focus.unwrap_or(Edge::Min),
        }
    }

    #[must_use]
    pub fn x(self, bounds: Rect, value: f64) -> f32 {
        let [a, b] = self.viewport;
        let span = b - a;
        let diff = value - a;
        let frac = if diff.is_finite() {
            diff / span
        } else {
            value / span - a / span
        };
        bounds.x + AsPrimitive::<f32>::as_(frac * f64::from(bounds.w))
    }
}

fn valid([a, b]: [f64; 2]) -> bool {
    a < b && (b - a).is_finite()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
    pub source: Source,
    pub extent: [f64; 2],
    pub fade: [f64; 2],
    pub trim: [f64; 2],
    pub step: f64,
}

impl Region {
    pub(super) fn check(self, axis: Axis) -> Result<(), Error> {
        let [a, b] = self.extent;
        axis.check(self.extent)?;
        if !valid(self.trim) || self.trim[0] < a || self.trim[1] > b {
            return Err(Error::Trim);
        }
        if !(self.trim[0] <= self.fade[0]
            && self.fade[0] <= self.fade[1]
            && self.fade[1] <= self.trim[1])
        {
            return Err(Error::Fade);
        }
        if self.step <= 0. || !self.step.is_finite() || !((b - a) / self.step).is_finite() {
            return Err(Error::Step);
        }
        Ok(())
    }

    #[must_use]
    pub const fn pair(self, band: Band) -> [f64; 2] {
        match band {
            Band::Fade => self.fade,
            Band::Trim => self.trim,
        }
    }
}

/// One backdrop and its logical coordinate system.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub axis: Axis,
    pub bounds: Rect,
    pub source: Source,
    pub extent: [f64; 2],
}

impl Frame {
    pub(super) fn paint_cursor(self, list: &mut DrawListBuilder, skin: &Skin) {
        let [a, b] = self.axis.viewport;
        if !(a..=b).contains(&self.axis.position) {
            return;
        }
        self.rule(
            list,
            self.axis.cursor(self.bounds),
            skin.wave.playhead_width,
            skin.rgba(skin.wave.played_color),
        );
    }

    pub(super) fn rule(self, list: &mut DrawListBuilder, cursor: f32, width: f32, color: Rgba) {
        let bounds = self.bounds;

        list.fill_rect(
            Rect {
                x: cursor - width / 2.,
                w: width,
                ..bounds
            },
            color,
        );
    }
}

pub(super) type Limbs = [u64; 44];

/// Products of two f32 and one f64 have decoded exponents down to -1375.
struct Exact {
    pos: Limbs,
    neg: Limbs,
}

impl Exact {
    const ZERO: Self = Self {
        pos: [0; 44],
        neg: [0; 44],
    };

    fn abs(&self) -> Limbs {
        if cmp_limbs(&self.pos, &self.neg).is_lt() {
            sub_limbs(self.neg, &self.pos)
        } else {
            sub_limbs(self.pos, &self.neg)
        }
    }

    fn add(&mut self, positive: bool, a: f32, b: f32, c: f64) {
        if a == 0. || b == 0. || c == 0. {
            return;
        }
        let (am, ae, sa) = a.integer_decode();
        let (bm, be, sb) = b.integer_decode();
        let (cm, ce, sc) = c.integer_decode();
        let bit =
            usize::try_from(i32::from(ae) + i32::from(be) + i32::from(ce) + 1375).unwrap_or(0);
        let prod = u128::from(am) * u128::from(bm) * u128::from(cm);
        let (word, shift) = (bit / 64, bit % 64);
        let same = ((sa > 0) == (sb > 0)) == (sc > 0);
        let sum = if positive == same {
            &mut self.pos
        } else {
            &mut self.neg
        };
        add_u128(sum, word, (prod & u128::from(u64::MAX)) << shift);
        add_u128(sum, word + 1, (prod >> 64) << shift);
    }

    fn add_disp(&mut self, positive: bool, scale: f32, bounds: Rect, x: f32, [a, b]: [f64; 2]) {
        if x == bounds.x {
            return;
        }
        if x == bounds.x + bounds.w {
            self.add(positive, scale, bounds.w, b);
            self.add(!positive, scale, bounds.w, a);
            return;
        }
        for (pos, v) in [(true, b), (false, a)] {
            self.add(positive == pos, scale, x, v);
            self.add(positive != pos, scale, bounds.x, v);
        }
    }

    fn add_prod(&mut self, w1: f32, w2: f32, k: f64, step: f64) {
        if k == 0. {
            return;
        }
        let (m1, e1, _) = w1.integer_decode();
        let (m2, e2, _) = w2.integer_decode();
        let (km, ke, _) = k.integer_decode();
        let (sm, se, _) = step.integer_decode();
        let (kt, st) = (km.trailing_zeros(), sm.trailing_zeros());
        let bit = usize::try_from(
            i32::from(e1)
                + i32::from(e2)
                + i32::from(ke)
                + i32::from(se)
                + i32::try_from(kt + st).unwrap_or(0)
                + 1375,
        )
        .unwrap_or(0);
        let (lo, hi) = (u128::from(m1) * u128::from(m2)).carrying_mul_add(
            u128::from(km >> kt) * u128::from(sm >> st),
            0,
            0,
        );
        let (word, shift) = (bit / 64, bit % 64);
        for (i, limb) in [lo, lo >> 64, hi].into_iter().enumerate() {
            add_u128(
                &mut self.pos,
                word + i,
                (limb & u128::from(u64::MAX)) << shift,
            );
        }
    }
}

fn add_u128(sum: &mut Limbs, word: usize, mut value: u128) {
    if value == 0 {
        return;
    }
    for limb in &mut sum[word..] {
        if value == 0 {
            break;
        }
        value += u128::from(*limb);
        *limb = value.as_();
        value >>= 64;
    }
}

pub(super) fn cmp_limbs(a: &Limbs, b: &Limbs) -> Ordering {
    a.iter().rev().cmp(b.iter().rev())
}

fn double_limbs(mut limbs: Limbs) -> Limbs {
    let mut carry = 0;
    for limb in &mut limbs {
        (*limb, carry) = (*limb << 1 | carry, *limb >> 63);
    }
    limbs
}

fn sub_limbs(mut a: Limbs, b: &Limbs) -> Limbs {
    let mut borrow = false;
    for (x, &y) in a.iter_mut().zip(b) {
        (*x, borrow) = x.borrowing_sub(y, borrow);
    }
    a
}

pub(super) fn distance(x: f32, grid: f32, radius: f32) -> Option<Limbs> {
    if !x.is_finite() || !grid.is_finite() {
        return None;
    }
    let (mut dist, mut rad) = (Exact::ZERO, Exact::ZERO);
    dist.add(true, 1., grid, 1.);
    dist.add(false, 1., x, 1.);
    rad.add(true, 1., radius, 1.);
    let d = dist.abs();
    cmp_limbs(&d, &rad.pos).is_le().then_some(d)
}

pub(super) fn find_max_ticks(limit: f64, fits: impl Fn(f64) -> bool) -> f64 {
    if !fits(1.) {
        return 0.;
    }
    let (mut lo, mut hi) = (1_f64.to_bits(), limit.to_bits());
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if fits(f64::from_bits(mid).floor()) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    f64::from_bits(lo).floor()
}

pub(super) fn next_tick(k: f64) -> f64 {
    (k + 1.).max(k.next_up())
}

#[derive(Clone, Copy)]
pub(super) enum Motion {
    Fixed(f64),
    ExactDrag(Axis, Rect, f32, f64),
    OffsetDrag(Axis, Rect, f32, Axis, Rect, f32),
}

impl Motion {
    /// Round the local grab target once before adding the display origin.
    pub(super) fn target(&self, x: f32, origin: f64) -> f32 {
        let Self::OffsetDrag(axis, area, at, old, bounds, press) = *self else {
            return x;
        };
        let (w, w0, [a, b]) = (area.w, bounds.w, axis.viewport);
        let mut num = Exact::ZERO;
        num.add(true, w, w0, origin);
        num.add(false, w, w0, old.viewport[0]);
        num.add_disp(true, w0, area, at, [a, b]);
        num.add_disp(false, w, bounds, press, old.viewport);
        num.add(true, w0, area.x, b);
        num.add(false, w0, area.x, a);
        let negative = cmp_limbs(&num.pos, &num.neg).is_lt();
        let mag = double_limbs(num.abs());
        let (mut lo, mut hi) = (0, f32::INFINITY.to_bits());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let mut split = Exact::ZERO;
            let next = f32::from_bits(mid + 1);
            let mut add = |v| {
                split.add(true, w0, v, b);
                split.add(false, w0, v, a);
            };
            add(f32::from_bits(mid));
            if next.is_finite() {
                add(next);
            } else {
                add(2_f32.powi(127));
                add(2_f32.powi(127));
            }
            match cmp_limbs(&mag, &split.abs()) {
                Ordering::Less => hi = mid,
                Ordering::Greater => lo = mid + 1,
                Ordering::Equal => {
                    lo = mid + (mid & 1);
                    break;
                }
            }
        }
        let local = f32::from_bits(lo);
        if negative { -local } else { local }
    }

    pub(super) fn round(self, min: f64, max: f64, step: f64) -> f64 {
        let mut num = Exact::ZERO;
        let (w1, w2) = match self {
            Self::Fixed(ticks) => return ticks.clamp(min, max),
            Self::ExactDrag(axis, bounds, x, origin) => {
                num.add(true, 1., bounds.w, axis.viewport[0]);
                num.add(false, 1., bounds.w, origin);
                num.add_disp(true, 1., bounds, x, axis.viewport);
                (1., bounds.w)
            }
            Self::OffsetDrag(axis, bounds, x, old_axis, old_bounds, press_x) => {
                let (w1, w2) = (bounds.w, old_bounds.w);
                num.add(true, w1, w2, axis.viewport[0]);
                num.add(false, w1, w2, old_axis.viewport[0]);
                num.add_disp(true, w2, bounds, x, axis.viewport);
                num.add_disp(false, w1, old_bounds, press_x, old_axis.viewport);
                (w1, w2)
            }
        };
        let (sign, limit, mag) = match cmp_limbs(&num.pos, &num.neg) {
            Ordering::Equal => return 0.,
            Ordering::Greater => (1., max, sub_limbs(num.pos, &num.neg)),
            Ordering::Less => (-1., -min, sub_limbs(num.neg, &num.pos)),
        };
        if limit < 1. {
            return 0.;
        }
        let scaled = |k| {
            let mut e = Exact::ZERO;
            e.add_prod(w1, w2, k, step);
            e.pos
        };
        if cmp_limbs(&mag, &scaled(limit)).is_ge() {
            return sign * limit;
        }
        let k = find_max_ticks(limit, |cand| cmp_limbs(&scaled(cand), &mag).is_le());
        let nxt = next_tick(k).min(limit);
        let mut mid = Exact::ZERO;
        mid.add_prod(w1, w2, k, step);
        mid.add_prod(w1, w2, nxt, step);
        if cmp_limbs(&double_limbs(mag), &mid.pos).is_ge() {
            sign * nxt
        } else {
            sign * k
        }
    }
}
