use std::{cmp::Ordering, f64::consts::TAU};

use kithara_ui_draw::Pt;
use num_bigint::BigInt;
use num_traits::{AsPrimitive, One, Signed, ToPrimitive, Zero, float::FloatCore};
use thiserror::Error;

use self::{
    ExactFraction::{Angular, Vertical},
    Semi::{Backward, Forward, Opposite, Same},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Projection {
    Vertical,
    Angular,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Direction {
    Clockwise,
    Counterclockwise,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Detent {
    pub value: f64,
    pub low: f64,
    pub high: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum CurveError {
    #[error("Curve parameters must be finite")]
    NonFinite,
    #[error("Radius must be positive")]
    Radius,
    #[error("Sweep must be between zero and one turn, exclusive")]
    Sweep,
    #[error("Height must be positive")]
    Height,
    #[error("Range must have a finite positive span")]
    Range,
    #[error("Detent bounds must enclose the value and fit the range")]
    Detent,
    #[error("Curve or projection exceeds the coordinate limits")]
    Extent,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Curve {
    center: Pt,
    radius: f32,
    start: f64,
    sweep: f64,
    sign: f64,
}

fn require(ok: bool, error: CurveError) -> Result<(), CurveError> {
    ok.then_some(()).ok_or(error)
}

impl Curve {
    /// # Errors
    /// Rejects invalid angles, radius or coordinate limits.
    pub fn new(
        center: Pt,
        radius: f32,
        start_turns: f64,
        sweep_turns: f64,
        direction: Direction,
    ) -> Result<Self, CurveError> {
        let finite = [center.x, center.y, radius].into_iter().all(f32::is_finite);
        let angles = start_turns.is_finite() && sweep_turns.is_finite();
        require(finite && angles, CurveError::NonFinite)?;
        require(radius > 0., CurveError::Radius)?;
        require(sweep_turns > 0. && sweep_turns < 1., CurveError::Sweep)?;
        let extent = center.x.abs().max(center.y.abs()) + radius;
        require(extent.is_finite(), CurveError::Extent)?;
        let clockwise = direction == Direction::Clockwise;
        let sign = if clockwise { 1. } else { -1. };
        Ok(Self {
            center,
            radius,
            start: start_turns.fract(),
            sweep: sweep_turns,
            sign,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CurvedScalar {
    curve: Curve,
    projection: Projection,
    top: f32,
    height: f32,
    range: [f64; 2],
    detent: Option<Detent>,
}

#[derive(Clone, Copy)]
pub(super) enum ExactFraction {
    Vertical([f64; 3], f64),
    Angular(Pt, Curve),
}

pub(super) type Sample = (f64, Option<ExactFraction>);

impl CurvedScalar {
    /// # Errors
    /// Rejects invalid projection bounds, range or detent.
    pub fn new(
        curve: Curve,
        projection: Projection,
        top: f32,
        height: f32,
        range: [f64; 2],
        detent: Option<Detent>,
    ) -> Result<Self, CurveError> {
        let [min, max] = range;
        let finite = top.is_finite() && height.is_finite() && range.into_iter().all(f64::is_finite);
        let valid = |d: Detent| [d.low, d.value, d.high].into_iter().all(f64::is_finite);
        require(finite && detent.is_none_or(valid), CurveError::NonFinite)?;
        require(height > 0., CurveError::Height)?;
        require((top + height).is_finite(), CurveError::Extent)?;
        require(min < max && (max - min).is_finite(), CurveError::Range)?;
        if let Some(d) = detent {
            let ordered = [min, d.low, d.value, d.high, max].is_sorted();
            require(ordered, CurveError::Detent)?;
        }
        Ok(Self {
            curve,
            projection,
            top,
            height,
            range,
            detent,
        })
    }

    #[must_use]
    pub fn apply_detent(&self, raw_fraction: f64) -> f64 {
        let f = raw_fraction.clamp(0., 1.);
        let [l, h] = self.range;
        self.snap(f, |b| exact_dot_sign(&[(f, h), (f, -l), (1., l), (1., -b)]))
    }

    fn classify(&self, p: Pt, (previous, ratio): Sample) -> Option<Sample> {
        if !p.x.is_finite() || !p.y.is_finite() {
            return None;
        }
        if self.projection == Projection::Vertical {
            let [h, y, t] = [self.height, p.y, self.top].map(f64::from);
            let [s, e] = two_sum(h, -y);
            let [n, r] = two_sum(s, t);
            let remaining = n + (r + e);
            return Some(if remaining <= 0. {
                (0., None)
            } else if t >= y {
                (1., None)
            } else {
                ((remaining / h).min(1.), Some(Vertical([h, -y, t], h)))
            });
        }
        let c = self.curve;
        if p == c.center {
            return previous
                .is_finite()
                .then_some((previous.clamp(0., 1.), ratio));
        }
        let start = c.at(p, 0., 0.);
        let end = c.at(p, 1., 0.);
        let f = match (start, end) {
            (Same, _) => 0.,
            (_, Same) => 1.,
            _ if in_open_arc(start, end, c.sweep.total_cmp(&0.5)) => {
                return Some((c.raw(p), Some(Angular(p, c))));
            }
            _ => f64::from(c.at(p, 0.5, 0.5) == Backward),
        };
        Some((f, None))
    }

    pub(super) fn drag(&self, p: Pt, last: Sample) -> Option<(Sample, f64)> {
        let (raw, ratio) = self.classify(p, last)?;
        let [l, h] = self.range;
        let value = match ratio {
            Some(Vertical([a, b, c], d)) => self.snap(raw, |v| {
                let terms = [(a, h), (d, -v), (b, h), (b, -l), (c, h), (c, -l)];
                exact_dot_sign(&terms)
            }),
            Some(Angular(at, c)) if c == self.curve => self.snap(raw, |v| c.cmp_bound(at, l, h, v)),
            _ => self.apply_detent(raw),
        };
        Some(((raw, ratio), value))
    }

    #[must_use]
    pub fn handle(&self, fraction: f64) -> Pt {
        let c = self.curve;
        let f = c.sign * fraction.clamp(0., 1.);
        let step = c.sweep * f;
        let [turn, residual] = two_sum(c.start, step);
        let quadrant = (turn * 4.).round();
        let [offset, tail] = two_sum(turn - quadrant * 0.25, residual + c.sweep.mul_add(f, -step));
        let angle = offset * TAU;
        let correction = tail.mul_add(TAU, offset.mul_add(TAU, -angle));
        let radius = f64::from(c.radius);
        let (rise, run) = angle.sin_cos();
        let drop = -2. * (angle * 0.5).sin().powi(2);
        let [x, y] = [c.center.x, c.center.y].map(f64::from);
        let cos = |base: f64, r: f64| r.mul_add(drop, base + r) - r * correction * rise;
        let sin = |base: f64, r: f64| r.mul_add(rise, base) + r * correction * run;
        let (x, y) = match AsPrimitive::<i32>::as_(quadrant).rem_euclid(4) {
            0 => (cos(x, radius), sin(y, radius)),
            1 => (sin(x, -radius), cos(y, radius)),
            2 => (cos(x, -radius), sin(y, -radius)),
            _ => (sin(x, radius), cos(y, -radius)),
        };
        let (x, y) = (x.as_(), y.as_());
        Pt { x, y }
    }

    /// Returns the raw fraction in control-local coordinates.
    #[must_use]
    pub fn project(&self, local: Pt, previous: f64) -> Option<f64> {
        Some(self.classify(local, (previous, None))?.0)
    }

    fn snap(&self, raw: f64, compare: impl Fn(f64) -> Ordering) -> f64 {
        match self.detent {
            Some(d) if !raw.is_nan() && compare(d.low).is_ge() && compare(d.high).is_le() => {
                let [min, max] = self.range;
                ((d.value - min) / (max - min)).clamp(0., 1.)
            }
            _ => raw,
        }
    }
}

fn two_sum(a: f64, b: f64) -> [f64; 2] {
    let sum = a + b;
    let virtual_b = sum - a;
    [sum, (a - (sum - virtual_b)) + (b - virtual_b)]
}

fn split(x: f64) -> (i128, i32) {
    let (m, e, s) = x.integer_decode();
    (i128::from(m) * i128::from(s), i32::from(e))
}

type Dyadic = (BigInt, i32);

fn exact_dot(pairs: &[(f64, f64)]) -> Dyadic {
    let products = pairs
        .iter()
        .map(|&(x, y)| {
            let (a, e) = split(x);
            let (b, f) = split(y);
            (a * b, e + f)
        })
        .filter(|p| p.0 != 0);
    let min = products.clone().map(|p| p.1).min().unwrap_or_default();
    (
        products
            .map(|(m, e)| BigInt::from(m) << e.abs_diff(min))
            .sum(),
        min,
    )
}

fn exact_dot_sign(pairs: &[(f64, f64)]) -> Ordering {
    exact_dot(pairs).0.cmp(&BigInt::zero())
}

fn align((a, e): Dyadic, (b, f): Dyadic) -> (BigInt, BigInt) {
    let n = e.abs_diff(f);
    if e > f { (a << n, b) } else { (a, b << n) }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Semi {
    Same,
    Opposite,
    Forward,
    Backward,
}

fn in_open_arc(a: Semi, b: Semi, half: Ordering) -> bool {
    match half {
        Ordering::Less => a == Forward && b == Backward,
        Ordering::Equal => a == Forward,
        Ordering::Greater => !(b == Forward && a == Backward),
    }
}

impl Curve {
    fn at(self, p: Pt, f: f64, offset: f64) -> Semi {
        let (a, s, o) = (self.start, self.sign * self.sweep, self.sign * offset);
        let terms = [(a, 1.), (s, f), (o, 1.)];
        semi(self, p, a + s * f + o, || {
            align(exact_dot(&terms), (BigInt::one(), 0))
        })
    }

    fn cmp_bound(self, p: Pt, l: f64, h: f64, b: f64) -> Ordering {
        if b == l || b == h {
            return (b == l).cmp(&(b == h));
        }
        let (a, s) = (self.start, self.sign * self.sweep);
        let terms = [(a, h), (a, -l), (s, b), (s, -l)];
        let exact = || align(exact_dot(&terms), exact_dot(&[(h, 1.), (-l, 1.)]));
        let end = semi(self, p, a + s * ((b - l) / (h - l)), exact);
        let t = 2. * self.sweep;
        let half = exact_dot_sign(&[(t, b), (t, -l), (-1., h), (1., l)]);
        match end {
            Same => Ordering::Equal,
            _ if in_open_arc(self.at(p, 0., 0.), end, half) => Ordering::Less,
            _ => Ordering::Greater,
        }
    }

    fn raw(self, p: Pt) -> f64 {
        if self.sweep < 1e-8 {
            let (mut lo, mut hi) = (0., 1.);
            for _ in 0..54 {
                let mid = (lo + hi) * 0.5;
                match self.at(p, mid, 0.) {
                    Same => return mid,
                    Forward => lo = mid,
                    _ => hi = mid,
                }
            }
            return (lo + hi) * 0.5;
        }
        let d = (self.sign * (angle(p, self.center) - self.start)).rem_euclid(1.);
        if d < 0.01 * self.sweep || d > 0.99 * self.sweep {
            match self.at(p, 0.5, 0.) {
                Backward if d > 0.5 => return 0.,
                Forward if d < 0.01 * self.sweep => return 1.,
                _ => {}
            }
        }
        (d / self.sweep).clamp(0., 1.)
    }
}

fn angle(p: Pt, center: Pt) -> f64 {
    let [x, y, h, k] = [p.x, p.y, center.x, center.y].map(f64::from);
    (y - k).atan2(x - h) / TAU
}

fn semi(c: Curve, p: Pt, approx: f64, target: impl FnOnce() -> (BigInt, BigInt)) -> Semi {
    let d = (angle(p, c.center) - approx).rem_euclid(1.);
    let gap = d.rem_euclid(0.5);
    let cw = if gap > 1e-9 && gap < 0.5 - 1e-9 {
        d < 0.5
    } else {
        let (num, den) = target();
        let octants = ((num % &den + &den) % &den) << 3_u8;
        let i = (&octants / &den)
            .to_usize()
            .expect("invariant: one turn has eight octants");
        let r = octants % &den;
        let cos = [1., 1., 0., -1., -1., -1., 0., 1.];
        let (a, b) = (cos[i], cos[(i + 6) % 8]);
        let [x, y, h, k] = [p.x, p.y, c.center.x, c.center.y].map(f64::from);
        let axis = |u, v| exact_dot(&[(x, u), (y, v), (-h, u), (-k, v)]);
        let (x, y) = align(axis(a, b), axis(-b, a));
        let (nx, ny) = (x.is_negative(), y.is_negative());
        if r.is_zero() && y.is_zero() {
            return if nx { Opposite } else { Same };
        }
        if r.is_zero() || nx != ny && !y.is_zero() || y.magnitude() >= x.magnitude() {
            !ny
        } else if y.is_zero() {
            nx
        } else {
            cross_positive(&x.abs(), &y.abs(), &r, &den) != nx
        }
    };
    [Backward, Forward][usize::from(cw == (c.sign > 0.))]
}

fn atan_recip(q: u64, bits: usize) -> BigInt {
    let mut power = (BigInt::one() << bits) / q;
    let mut sum = BigInt::zero();
    let mut n = 1_i64;
    while !power.is_zero() {
        sum += &power / n;
        power /= q * q;
        n = -n - 2 * n.signum();
    }
    sum
}

/// Niven's theorem excludes rational slopes inside the open octant.
fn cross_positive(x: &BigInt, y: &BigInt, r: &BigInt, q: &BigInt) -> bool {
    let mut bits = 128_usize;
    loop {
        let theta = (atan_recip(5, bits) * 4_u8 - atan_recip(239, bits)) * r / q;
        let mut term = BigInt::one() << bits;
        let mut cross = y * &term;
        let mut n = 1_u64;
        while !term.is_zero() {
            term = ((term * &theta) >> bits) / n;
            let coefficient = if n.is_multiple_of(2) { y } else { x };
            let delta = coefficient * &term;
            if matches!(n % 4, 1 | 2) {
                cross -= delta;
            } else {
                cross += delta;
            }
            n += 1;
        }
        if cross.abs() > (x + y) * (16 * bits) {
            return cross.is_positive();
        }
        bits *= 2;
    }
}
